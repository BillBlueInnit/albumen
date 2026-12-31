//! Append-only poison-file crash journal (ADR 0012, ADR 0020).
//!
//! Before invoking a decoder on a file, callers write `BEGIN2 <attempt_id> ...`
//! and call `sync_data()`; on normal return, [`PoisonGuard`] writes
//! `END2 <attempt_id> ...` matching that exact attempt. Only an unrecovered
//! process crash/abort (or unwinding panic) leaves an unmatched `BEGIN2`.
//!
//! User paths and volume keys are hashed with BLAKE3 and never written to disk
//! in raw form (ADR 0020). Callers should ensure single-instance ownership of
//! `cache/` before calling [`compact_journal`] or [`replay_and_compact`], and
//! should persist unmatched keys from [`read_unmatched_begins`] into `index.db`
//! *before* calling [`compact_journal`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
#[cfg(windows)]
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use albumen_model::VolumeId;

use crate::JobsError;

const OP_BEGIN_V1: &str = "BEGIN";
const OP_END_V1: &str = "END";
const OP_BEGIN_V2: &str = "BEGIN2";
const OP_END_V2: &str = "END2";
const HEX_CHARS: &[u8; 16] = b"0123456789abcdef";
const STACK_RECORD_CAP: usize = 256;
#[cfg(windows)]
const RENAME_MAX_ATTEMPTS: usize = 8;
#[cfg(windows)]
const WIN_ERROR_ACCESS_DENIED: i32 = 5;
#[cfg(windows)]
const WIN_ERROR_SHARING_VIOLATION: i32 = 32;

/// Maximum number of bytes read from `poison.journal` during startup replay.
pub const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;

/// Size at which a journal drops the attempts that ended.
const ROTATE_BYTES: u64 = 1024 * 1024;

/// No file takes this long. One that still does when the app is closed may hang its decoder.
const HANGS_AFTER: Duration = Duration::from_secs(30);

/// The journals that are open in this process.
static OPEN: Mutex<Vec<Weak<Mutex<JournalState>>>> = Mutex::new(Vec::new());

static COMPACT_SEQ: AtomicU64 = AtomicU64::new(0);
static HANDLE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Privacy-safe identity key written to `poison.journal`.
///
/// Prefer [`PoisonKey::from_volume_and_path`], which hashes the stable volume
/// key so records survive `index.db` rebuilds even if `VolumeId` rowids change.
/// Neither raw volume keys nor raw relative paths are ever written to disk
/// (ADR 0020).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PoisonKey {
    /// Legacy volume rowid (`VolumeId(0)` for keys built via [`Self::from_volume_and_path`]).
    pub volume_id: VolumeId,
    /// BLAKE3 hash of the stable volume key bytes (`[0; 32]` for legacy v1 keys).
    pub volume_key_hash: [u8; 32],
    /// File length in bytes.
    pub file_size: u64,
    /// File modification timestamp in nanoseconds.
    pub mtime_ns: i64,
    /// BLAKE3 hash of the relative path bytes.
    pub rel_path_hash: [u8; 32],
}

impl PoisonKey {
    /// Constructs a rebuild-stable [`PoisonKey`] by hashing both `volume_key`
    /// and `rel_path` with BLAKE3.
    pub fn from_volume_and_path(
        volume_key: &str,
        rel_path: &str,
        file_size: u64,
        mtime_ns: i64,
    ) -> Self {
        Self {
            volume_id: VolumeId(0),
            volume_key_hash: *blake3::hash(volume_key.as_bytes()).as_bytes(),
            file_size,
            mtime_ns,
            rel_path_hash: *blake3::hash(rel_path.as_bytes()).as_bytes(),
        }
    }

    /// Legacy constructor keyed by ephemeral SQLite `VolumeId` and hashed `rel_path`.
    ///
    /// Prefer [`Self::from_volume_and_path`] for records that must survive
    /// `index.db` rebuilds.
    pub fn from_rel_path(
        volume_id: VolumeId,
        file_size: u64,
        mtime_ns: i64,
        rel_path: &str,
    ) -> Self {
        Self {
            volume_id,
            volume_key_hash: [0u8; 32],
            file_size,
            mtime_ns,
            rel_path_hash: *blake3::hash(rel_path.as_bytes()).as_bytes(),
        }
    }

    /// Formats `volume_key_hash` as 64 lowercase hexadecimal ASCII characters.
    pub fn volume_key_hash_hex(&self) -> String {
        encode_hex(&self.volume_key_hash)
    }

    /// Formats `rel_path_hash` as 64 lowercase hexadecimal ASCII characters.
    pub fn rel_path_hash_hex(&self) -> String {
        encode_hex(&self.rel_path_hash)
    }

    /// Returns `true` if this key was constructed with a hashed stable volume key.
    pub fn has_volume_key_hash(&self) -> bool {
        self.volume_key_hash != [0u8; 32]
    }
}

#[derive(Debug)]
struct JournalState {
    file: File,
    pending_manual: HashMap<PoisonKey, VecDeque<u64>>,
    /// Attempts of this handle that have not ended.
    active: HashMap<u64, (PoisonKey, Instant)>,
    /// Length when the journal was opened. Records of earlier runs are kept until
    /// [`compact_journal`] removes them.
    base_len: u64,
    len: u64,
}

impl JournalState {
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(windows)]
        append_windows(&self.file, bytes)?;
        #[cfg(not(windows))]
        io::Write::write_all(&mut self.file, bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }

    fn forgive(&mut self) -> io::Result<()> {
        let mut records = Vec::new();
        for (&attempt_id, &(key, began)) in &self.active {
            if began.elapsed() < HANGS_AFTER {
                let mut buf = StackBuf::new();
                format_v2_record(&mut buf, OP_END_V2, attempt_id, key);
                records.extend_from_slice(buf.as_bytes());
            }
        }
        self.append(&records)
    }

    /// Drops the records of finished attempts, so that a long scan cannot push an active
    /// one past [`MAX_JOURNAL_BYTES`], where a restart would not find it.
    fn forget_finished(&mut self) -> io::Result<()> {
        self.file.set_len(self.base_len)?;
        self.len = self.base_len;
        let mut records = Vec::new();
        for (&attempt_id, &(key, _)) in &self.active {
            let mut buf = StackBuf::new();
            format_v2_record(&mut buf, OP_BEGIN_V2, attempt_id, key);
            records.extend_from_slice(buf.as_bytes());
        }
        self.append(&records)?;
        self.file.sync_data()
    }
}

/// Rust's Windows append handles lack FILE_WRITE_DATA, which set_len needs
/// during rotation. Use a writable handle and request append on each write.
/// The all-ones offset is Windows' FILE_WRITE_TO_END_OF_FILE sentinel. Seeking
/// first would race a viewer or playback handle writing to the same journal.
#[cfg(windows)]
fn append_windows(file: &File, mut bytes: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !bytes.is_empty() {
        match file.seek_write(bytes, u64::MAX) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Thread-safe handle to an append-only `poison.journal` file.
#[derive(Debug)]
pub struct PoisonJournal {
    path: PathBuf,
    attempt_prefix: u64,
    next_attempt_seq: AtomicU64,
    state: Arc<Mutex<JournalState>>,
}

impl PoisonJournal {
    /// Opens or creates the journal file in append mode, creating parent
    /// directories if needed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JobsError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        #[cfg(windows)]
        options.write(true).truncate(false);
        #[cfg(not(windows))]
        options.append(true);
        let file = options.create(true).open(&path)?;
        let len = file.metadata()?.len();
        let state = Arc::new(Mutex::new(JournalState {
            file,
            pending_manual: HashMap::new(),
            active: HashMap::new(),
            base_len: len,
            len,
        }));
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|journal| journal.strong_count() > 0);
        open.push(Arc::downgrade(&state));
        drop(open);
        Ok(Self {
            path,
            attempt_prefix: build_attempt_prefix(),
            next_attempt_seq: AtomicU64::new(1),
            state,
        })
    }

    /// Returns the filesystem path backing this journal.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Allocates a unique per-attempt ID, appends `BEGIN2`, and calls `sync_data()`.
    pub fn begin_attempt(&self, key: PoisonKey) -> Result<u64, JobsError> {
        let attempt_id = self.alloc_attempt_id();
        self.append_v2_record(OP_BEGIN_V2, attempt_id, key, true)?;
        Ok(attempt_id)
    }

    /// Appends `END2` for a specific `attempt_id` previously returned by
    /// [`Self::begin_attempt`].
    pub fn end_attempt(&self, attempt_id: u64, key: PoisonKey) -> Result<(), JobsError> {
        self.append_v2_record(OP_END_V2, attempt_id, key, false)
    }

    /// Appends `BEGIN2 <attempt_id> ...` and calls `sync_data()`.
    ///
    /// Pairs FIFO with a subsequent [`Self::end`] on this same handle; prefer
    /// [`Self::guard`] or [`Self::begin_attempt`]/[`Self::end_attempt`] for
    /// explicit per-attempt pairing across threads.
    pub fn begin(&self, key: PoisonKey) -> Result<(), JobsError> {
        let attempt_id = self.alloc_attempt_id();
        let mut buf = StackBuf::new();
        format_v2_record(&mut buf, OP_BEGIN_V2, attempt_id, key);
        let mut state = self.state.lock().map_err(|_| JobsError::LockPoisoned)?;
        state.append(buf.as_bytes())?;
        state.file.sync_data()?;
        state.active.insert(attempt_id, (key, Instant::now()));
        state
            .pending_manual
            .entry(key)
            .or_default()
            .push_back(attempt_id);
        Ok(())
    }

    /// Appends `END2` matching the oldest pending [`Self::begin`] for `key` on
    /// this handle.
    pub fn end(&self, key: PoisonKey) -> Result<(), JobsError> {
        let mut state = self.state.lock().map_err(|_| JobsError::LockPoisoned)?;
        let Some(attempt_id) = state
            .pending_manual
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
        else {
            return Ok(());
        };
        if state
            .pending_manual
            .get(&key)
            .is_some_and(VecDeque::is_empty)
        {
            state.pending_manual.remove(&key);
        }
        let mut buf = StackBuf::new();
        format_v2_record(&mut buf, OP_END_V2, attempt_id, key);
        state.active.remove(&attempt_id);
        state.append(buf.as_bytes())?;
        Ok(())
    }

    /// Appends `BEGIN2 <attempt_id> ...` with `sync_data()` and returns an RAII
    /// guard that writes the matching `END2 <attempt_id> ...` on normal drop
    /// (skipped on panic unwind or process crash/abort).
    pub fn guard(&self, key: PoisonKey) -> Result<PoisonGuard<'_>, JobsError> {
        let attempt_id = self.begin_attempt(key)?;
        Ok(PoisonGuard {
            journal: self,
            attempt_id,
            key,
            completed: false,
        })
    }

    /// Like [`Self::guard`] without waiting for the disk. A crash of this process keeps
    /// the record, because the system still writes it. A crash of the whole system may
    /// lose it, so this is for decoders that cannot cause one: ours, in safe Rust.
    pub fn guard_without_sync(&self, key: PoisonKey) -> Result<PoisonGuard<'_>, JobsError> {
        let attempt_id = self.alloc_attempt_id();
        self.append_v2_record(OP_BEGIN_V2, attempt_id, key, false)?;
        Ok(PoisonGuard {
            journal: self,
            attempt_id,
            key,
            completed: false,
        })
    }

    fn alloc_attempt_id(&self) -> u64 {
        let seq = self.next_attempt_seq.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
        self.attempt_prefix | seq
    }

    fn append_v2_record(
        &self,
        op: &str,
        attempt_id: u64,
        key: PoisonKey,
        sync: bool,
    ) -> Result<(), JobsError> {
        let mut buf = StackBuf::new();
        format_v2_record(&mut buf, op, attempt_id, key);
        let mut state = self.state.lock().map_err(|_| JobsError::LockPoisoned)?;
        state.append(buf.as_bytes())?;
        if sync {
            state.file.sync_data()?;
        }
        if op == OP_BEGIN_V2 {
            state.active.insert(attempt_id, (key, Instant::now()));
        } else {
            state.active.remove(&attempt_id);
            if state.len - state.base_len > ROTATE_BYTES {
                state.forget_finished()?;
            }
        }
        Ok(())
    }
}

/// Ends every attempt of this process that began a moment ago. For the time right before the
/// process is ended on purpose, which says nothing about the files it was still decoding.
pub fn forgive_unfinished() {
    let open = std::mem::take(&mut *OPEN.lock().unwrap_or_else(PoisonError::into_inner));
    for journal in open.iter().filter_map(Weak::upgrade) {
        let mut state = journal.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = state.forgive();
    }
}

/// RAII guard for an active decode operation recorded in [`PoisonJournal`].
///
/// Writes `END2 <attempt_id> ...` when dropped normally (including returning
/// `Err`). Calling [`PoisonGuard::finish`] writes `END2` eagerly and surfaces
/// any I/O error. On panic unwind (including panics later caught by
/// `std::panic::catch_unwind`) or process crash/abort, `END2` is intentionally
/// not written so the key is reported by [`read_unmatched_begins`] on next
/// startup.
#[derive(Debug)]
pub struct PoisonGuard<'a> {
    journal: &'a PoisonJournal,
    attempt_id: u64,
    key: PoisonKey,
    completed: bool,
}

impl PoisonGuard<'_> {
    /// Returns the unique attempt ID written for this guard.
    pub fn attempt_id(&self) -> u64 {
        self.attempt_id
    }

    /// Returns the key guarded by this entry.
    pub fn key(&self) -> PoisonKey {
        self.key
    }

    /// Writes the matching `END2` record immediately and returns any I/O error.
    pub fn finish(mut self) -> Result<(), JobsError> {
        self.completed = true;
        self.journal.end_attempt(self.attempt_id, self.key)
    }
}

impl Drop for PoisonGuard<'_> {
    fn drop(&mut self) {
        if !self.completed && !std::thread::panicking() {
            self.completed = true;
            let _ = self.journal.end_attempt(self.attempt_id, self.key);
        }
    }
}

/// Streams `poison.journal` (capped at [`MAX_JOURNAL_BYTES`]) and returns all
/// unmatched `BEGIN`/`BEGIN2` keys (deduplicated in first-seen order) **without**
/// modifying or truncating the file.
///
/// Callers should persist the returned keys into `index.db` first, then invoke
/// [`compact_journal`]. Malformed, non-UTF-8, or truncated trailing lines are
/// ignored gracefully. If `path` does not exist, returns `Ok(Vec::new())`.
pub fn read_unmatched_begins(path: impl AsRef<Path>) -> Result<Vec<PoisonKey>, JobsError> {
    let path = path.as_ref();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(JobsError::Io(err)),
    };

    let mut reader = BufReader::new(file.take(MAX_JOURNAL_BYTES));
    let mut line_buf = Vec::with_capacity(256);
    let mut active_v2: HashSet<(u64, PoisonKey)> = HashSet::new();
    let mut order_v2: Vec<(u64, PoisonKey)> = Vec::new();
    let mut counts_v1: HashMap<PoisonKey, usize> = HashMap::new();
    let mut order_v1: Vec<PoisonKey> = Vec::new();

    loop {
        line_buf.clear();
        let read = reader.read_until(b'\n', &mut line_buf)?;
        if read == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&line_buf) else {
            continue;
        };
        let Some(record) = parse_record(line) else {
            continue;
        };
        match record {
            ParsedRecord::BeginV2(attempt_id, key) => {
                if active_v2.insert((attempt_id, key)) {
                    order_v2.push((attempt_id, key));
                }
            }
            ParsedRecord::EndV2(attempt_id, key) => {
                active_v2.remove(&(attempt_id, key));
            }
            ParsedRecord::BeginV1(key) => {
                let entry = counts_v1.entry(key).or_insert_with(|| {
                    order_v1.push(key);
                    0
                });
                *entry = entry.saturating_add(1);
            }
            ParsedRecord::EndV1(key) => {
                if let Some(count) = counts_v1.get_mut(&key) {
                    if *count <= 1 {
                        counts_v1.remove(&key);
                    } else {
                        *count -= 1;
                    }
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut unmatched = Vec::new();
    for (attempt_id, key) in order_v2 {
        if active_v2.contains(&(attempt_id, key)) && seen.insert(key) {
            unmatched.push(key);
        }
    }
    for key in order_v1 {
        if counts_v1.contains_key(&key) && seen.insert(key) {
            unmatched.push(key);
        }
    }
    Ok(unmatched)
}

/// Safely replaces a non-empty `poison.journal` with an empty file via temp
/// file + `sync_all` + rename (with brief Windows retry/backoff on sharing or
/// access-denied errors).
///
/// Requires single-instance ownership of `cache/` so no other process appends
/// to the replaced handle. If `path` does not exist or is already empty,
/// returns `Ok(())`.
pub fn compact_journal(path: impl AsRef<Path>) -> Result<(), JobsError> {
    let path = path.as_ref();
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(JobsError::Io(err)),
    };
    if meta.len() == 0 {
        return Ok(());
    }
    replace_with_empty_file(path)
}

/// Convenience wrapper combining [`read_unmatched_begins`] and [`compact_journal`].
///
/// Prefer calling [`read_unmatched_begins`], persisting the returned keys into
/// `index.db`, and only then calling [`compact_journal`] so a crash or DB error
/// cannot drop unmatched entries.
pub fn replay_and_compact(path: impl AsRef<Path>) -> Result<Vec<PoisonKey>, JobsError> {
    let path = path.as_ref();
    let unmatched = read_unmatched_begins(path)?;
    compact_journal(path)?;
    Ok(unmatched)
}

enum ParsedRecord {
    BeginV2(u64, PoisonKey),
    EndV2(u64, PoisonKey),
    BeginV1(PoisonKey),
    EndV1(PoisonKey),
}

fn parse_record(line: &str) -> Option<ParsedRecord> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split_ascii_whitespace();
    let op = parts.next()?;
    match op {
        OP_BEGIN_V2 | OP_END_V2 => {
            let attempt_id = parts.next()?.parse::<u64>().ok()?;
            let vol_hash_hex = parts.next()?;
            let file_size = parts.next()?.parse::<u64>().ok()?;
            let mtime_ns = parts.next()?.parse::<i64>().ok()?;
            let path_hash_hex = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let key = PoisonKey {
                volume_id: VolumeId(0),
                volume_key_hash: decode_hex_32(vol_hash_hex)?,
                file_size,
                mtime_ns,
                rel_path_hash: decode_hex_32(path_hash_hex)?,
            };
            Some(if op == OP_BEGIN_V2 {
                ParsedRecord::BeginV2(attempt_id, key)
            } else {
                ParsedRecord::EndV2(attempt_id, key)
            })
        }
        OP_BEGIN_V1 | OP_END_V1 => {
            let vol_raw = parts.next()?.parse::<i64>().ok()?;
            let file_size = parts.next()?.parse::<u64>().ok()?;
            let mtime_ns = parts.next()?.parse::<i64>().ok()?;
            let hash_hex = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let key = PoisonKey {
                volume_id: VolumeId(vol_raw),
                volume_key_hash: [0u8; 32],
                file_size,
                mtime_ns,
                rel_path_hash: decode_hex_32(hash_hex)?,
            };
            Some(if op == OP_BEGIN_V1 {
                ParsedRecord::BeginV1(key)
            } else {
                ParsedRecord::EndV1(key)
            })
        }
        _ => None,
    }
}

struct StackBuf {
    data: [u8; STACK_RECORD_CAP],
    len: usize,
}

impl StackBuf {
    const fn new() -> Self {
        Self {
            data: [0u8; STACK_RECORD_CAP],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if let Some(dst) = self.data.get_mut(self.len..self.len + bytes.len()) {
            dst.copy_from_slice(bytes);
            self.len += bytes.len();
        }
    }

    fn push_u64(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut idx = digits.len();
        if value == 0 {
            self.push_bytes(b"0");
            return;
        }
        while value > 0 {
            idx -= 1;
            digits[idx] = b'0' + (value % 10) as u8;
            value /= 10;
        }
        self.push_bytes(&digits[idx..]);
    }

    fn push_i64(&mut self, value: i64) {
        if value < 0 {
            self.push_bytes(b"-");
            self.push_u64(value.unsigned_abs());
        } else {
            self.push_u64(value.unsigned_abs());
        }
    }

    fn push_hex_32(&mut self, bytes: &[u8; 32]) {
        let mut hex = [0u8; 64];
        for (i, &b) in bytes.iter().enumerate() {
            hex[i * 2] = HEX_CHARS[(b >> 4) as usize];
            hex[i * 2 + 1] = HEX_CHARS[(b & 0x0f) as usize];
        }
        self.push_bytes(&hex);
    }
}

fn format_v2_record(buf: &mut StackBuf, op: &str, attempt_id: u64, key: PoisonKey) {
    buf.push_bytes(op.as_bytes());
    buf.push_bytes(b" ");
    buf.push_u64(attempt_id);
    buf.push_bytes(b" ");
    buf.push_hex_32(&key.volume_key_hash);
    buf.push_bytes(b" ");
    buf.push_u64(key.file_size);
    buf.push_bytes(b" ");
    buf.push_i64(key.mtime_ns);
    buf.push_bytes(b" ");
    buf.push_hex_32(&key.rel_path_hash);
    buf.push_bytes(b"\n");
}

fn encode_hex(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX_CHARS[(b >> 4) as usize] as char);
        out.push(HEX_CHARS[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (dst, &[hi_b, lo_b]) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(hi_b)?;
        let lo = hex_nibble(lo_b)?;
        *dst = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn build_attempt_prefix() -> u64 {
    let handle_seq = HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| d.subsec_nanos() as u64 ^ (d.as_secs() << 12));
    let pid = u64::from(std::process::id());
    let mixed = pid.wrapping_mul(0x9E37_79B1) ^ nanos ^ handle_seq.wrapping_mul(0xBF58_476D);
    mixed << 32
}

fn replace_with_empty_file(path: &Path) -> Result<(), JobsError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let seq = COMPACT_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("poison.journal");
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));

    let create_and_sync = || -> io::Result<()> {
        let tmp_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        tmp_file.sync_all()?;
        Ok(())
    };

    if let Err(err) = create_and_sync() {
        let _ = fs::remove_file(&tmp_path);
        return Err(JobsError::Io(err));
    }

    if let Err(err) = rename_with_retry(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(JobsError::Io(err));
    }

    #[cfg(unix)]
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(())
}

fn rename_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        for attempt in 0..RENAME_MAX_ATTEMPTS {
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err)
                    if attempt + 1 < RENAME_MAX_ATTEMPTS
                        && matches!(
                            err.raw_os_error(),
                            Some(WIN_ERROR_ACCESS_DENIED | WIN_ERROR_SHARING_VIOLATION)
                        ) =>
                {
                    let delay_ms = 5u64 << attempt.min(5);
                    thread::sleep(Duration::from_millis(delay_ms));
                }
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::other("rename retry exhausted"))
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn format_v1_line(op: &str, key: PoisonKey) -> String {
        format!(
            "{op} {} {} {} {}\n",
            key.volume_id.0,
            key.file_size,
            key.mtime_ns,
            encode_hex(&key.rel_path_hash)
        )
    }

    #[test]
    fn replay_missing_journal_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.journal");
        let keys = read_unmatched_begins(&path).unwrap();
        assert!(keys.is_empty());
        compact_journal(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn matched_begin_end_and_guard_leave_no_unmatched_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache").join("poison.journal");
        let journal = PoisonJournal::open(&path).unwrap();

        let k1 = PoisonKey::from_volume_and_path("vol-a", "2025/a.jpg", 1234, 999);
        let k2 = PoisonKey::from_volume_and_path("vol-b", "2025/b.heic", 5678, -42);
        let k3 = PoisonKey::from_volume_and_path("vol-c", "2025/c.png", 910, 12);

        journal.begin(k1).unwrap();
        journal.end(k1).unwrap();

        {
            let guard = journal.guard(k2).unwrap();
            assert_eq!(guard.key(), k2);
            assert_ne!(guard.attempt_id(), 0);
        }

        let guard3 = journal.guard(k3).unwrap();
        guard3.finish().unwrap();

        drop(journal);

        let unmatched = replay_and_compact(&path).unwrap();
        assert!(unmatched.is_empty());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn interleaved_attempts_match_exact_attempt_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let journal = PoisonJournal::open(&path).unwrap();

        let key = PoisonKey::from_volume_and_path("vol-guid-1", "flaky.heic", 4096, 1_700_000_000);
        let a = journal.begin_attempt(key).unwrap();
        let b = journal.begin_attempt(key).unwrap();
        assert_ne!(a, b);

        // Even completing attempt A twice must never mask unmatched attempt B.
        journal.end_attempt(a, key).unwrap();
        journal.end_attempt(a, key).unwrap();
        drop(journal);

        let unmatched = read_unmatched_begins(&path).unwrap();
        assert_eq!(unmatched, vec![key]);
        // File stays intact until compact_journal is called explicitly.
        assert!(fs::metadata(&path).unwrap().len() > 0);

        compact_journal(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn volume_key_hash_is_stable_across_index_rebuild() {
        let key_before_rebuild =
            PoisonKey::from_volume_and_path(r"\\?\Volume{1111}\", "trips/bad.heic", 2048, 55);
        let key_after_rebuild =
            PoisonKey::from_volume_and_path(r"\\?\Volume{1111}\", "trips/bad.heic", 2048, 55);
        let other_volume =
            PoisonKey::from_volume_and_path(r"\\?\Volume{2222}\", "trips/bad.heic", 2048, 55);

        assert_eq!(key_before_rebuild, key_after_rebuild);
        assert_eq!(key_before_rebuild.volume_id, VolumeId(0));
        assert!(key_before_rebuild.has_volume_key_hash());
        assert_ne!(key_before_rebuild, other_volume);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let journal = PoisonJournal::open(&path).unwrap();
        let _ = journal.begin_attempt(key_before_rebuild).unwrap();
        drop(journal);

        assert_eq!(replay_and_compact(&path).unwrap(), vec![key_after_rebuild]);
    }

    #[test]
    fn unmatched_begin_replays_and_compacts_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let journal = PoisonJournal::open(&path).unwrap();

        let ok_key = PoisonKey::from_rel_path(VolumeId(1), 100, 10, "ok.jpg");
        let crash_key_1 = PoisonKey::from_rel_path(VolumeId(1), 200, 20, "bad1.heic");
        let crash_key_2 = PoisonKey::from_rel_path(VolumeId(2), 300, -30, "bad2.mov");

        journal.begin(ok_key).unwrap();
        journal.end(ok_key).unwrap();

        let guard = journal.guard(crash_key_1).unwrap();
        std::mem::forget(guard);

        journal.begin(crash_key_2).unwrap();
        journal.begin(crash_key_2).unwrap();
        journal.end(crash_key_2).unwrap();
        drop(journal);

        let unmatched = replay_and_compact(&path).unwrap();
        assert_eq!(unmatched.len(), 2);
        assert_eq!(unmatched[0].rel_path_hash, crash_key_1.rel_path_hash);
        assert_eq!(unmatched[1].rel_path_hash, crash_key_2.rel_path_hash);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        assert!(read_unmatched_begins(&path).unwrap().is_empty());
    }

    #[test]
    fn only_attempts_that_began_a_moment_ago_are_forgiven() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let journal = PoisonJournal::open(&path).unwrap();
        let key = |name| PoisonKey::from_volume_and_path("volume", name, 1, 1);
        let _slow = journal.guard(key("slow.heic")).unwrap();
        let hangs = journal.guard(key("hangs.heic")).unwrap();
        let began = Instant::now().checked_sub(HANGS_AFTER * 2);
        let mut state = journal.state.lock().unwrap();
        state.active.get_mut(&hangs.attempt_id()).unwrap().1 = began.expect("uptime");
        assert_eq!(read_unmatched_begins(&path).unwrap().len(), 2);
        // Only this one, because other tests in this process have journals as well.
        state.forgive().unwrap();
        drop(state);
        assert_eq!(read_unmatched_begins(&path).unwrap(), [key("hangs.heic")]);
    }

    #[test]
    fn guard_skips_end_on_panic_unwind_even_when_caught() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let journal = PoisonJournal::open(&path).unwrap();
        let key = PoisonKey::from_volume_and_path("vol-x", "panic.webp", 4096, 123_456);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = journal.guard(key).unwrap();
            panic!("simulated decoder panic");
        }));
        assert!(result.is_err());
        drop(journal);

        assert_eq!(read_unmatched_begins(&path).unwrap(), vec![key]);
    }

    #[test]
    fn truncated_malformed_and_legacy_v1_lines_are_handled_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let v1_key = PoisonKey::from_rel_path(VolumeId(4), 777, 888, "legacy.heic");
        let v2_key = PoisonKey::from_volume_and_path("vol-z", "corrupt.heic", 999, -123);

        let mut content = Vec::new();
        content.extend_from_slice(b"BOGUS 1 2 3 deadbeef\n");
        content.extend_from_slice(b"BEGIN2 not_a_num 2 3 4 5\n");
        content.extend_from_slice(b"BEGIN 1 2 3 short_hex\n");
        content.extend_from_slice(&[b'B', b'E', 0xff, 0xfe, b'\n']);
        let mut buf = StackBuf::new();
        format_v2_record(&mut buf, OP_BEGIN_V2, 99, v2_key);
        content.extend_from_slice(buf.as_bytes());
        content.extend_from_slice(format_v1_line(OP_BEGIN_V1, v1_key).as_bytes());
        content.extend_from_slice(b"BEGIN2 9 10 11 12 0123abcd"); // truncated trailing line

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.write_all(&content).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let unmatched = replay_and_compact(&path).unwrap();
        assert_eq!(unmatched, vec![v2_key, v1_key]);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn oversized_journal_is_capped_safely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.journal");
        let before_cap = PoisonKey::from_volume_and_path("vol-cap", "early.heic", 10, 1);
        let after_cap = PoisonKey::from_volume_and_path("vol-cap", "late.heic", 20, 2);

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut buf = StackBuf::new();
        format_v2_record(&mut buf, OP_BEGIN_V2, 1, before_cap);
        file.write_all(buf.as_bytes()).unwrap();

        let filler = vec![b'X'; 64 * 1024];
        let mut written = buf.as_bytes().len() as u64;
        while written <= MAX_JOURNAL_BYTES {
            file.write_all(&filler).unwrap();
            file.write_all(b"\n").unwrap();
            written += filler.len() as u64 + 1;
        }

        let mut late_buf = StackBuf::new();
        format_v2_record(&mut late_buf, OP_BEGIN_V2, 2, after_cap);
        file.write_all(late_buf.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let unmatched = read_unmatched_begins(&path).unwrap();
        assert_eq!(unmatched, vec![before_cap]);
    }

    #[test]
    fn journal_redacts_raw_volume_and_user_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.journal");
        let secret_vol = r"\\SecretNas\FamilyShare\";
        let secret_path = "PrivateTrips/Honeymoon/secret_photo_name_2025.heic";
        let key = PoisonKey::from_volume_and_path(secret_vol, secret_path, 65_536, 1_700_000_000);

        let journal = PoisonJournal::open(&path).unwrap();
        journal.begin(key).unwrap();
        journal.end(key).unwrap();
        drop(journal);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("SecretNas"));
        assert!(!raw.contains("FamilyShare"));
        assert!(!raw.contains("PrivateTrips"));
        assert!(!raw.contains("Honeymoon"));
        assert!(!raw.contains("secret_photo_name_2025"));
        assert!(raw.contains(&key.volume_key_hash_hex()));
        assert!(raw.contains(&key.rel_path_hash_hex()));
    }

    #[test]
    fn stack_buf_formats_extreme_integers_without_allocating() {
        let key = PoisonKey {
            volume_id: VolumeId(0),
            volume_key_hash: [0xaa; 32],
            file_size: u64::MAX,
            mtime_ns: i64::MIN,
            rel_path_hash: [0x55; 32],
        };
        let mut buf = StackBuf::new();
        format_v2_record(&mut buf, OP_BEGIN_V2, u64::MAX, key);
        let text = std::str::from_utf8(buf.as_bytes()).unwrap();
        assert!(text.ends_with('\n'));
        assert!(
            matches!(parse_record(text), Some(ParsedRecord::BeginV2(u64::MAX, parsed)) if parsed == key)
        );
    }

    #[test]
    fn separate_handles_append_without_overwriting_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("poison.journal");
        let scan = PoisonJournal::open(&path).unwrap();
        let viewer = PoisonJournal::open(&path).unwrap();
        let a = PoisonKey::from_volume_and_path("vol", "a.heic", 1, 1);
        let b = PoisonKey::from_volume_and_path("vol", "b.heic", 2, 1);
        let first = scan.guard_without_sync(a).unwrap();
        let second = viewer.guard_without_sync(b).unwrap();
        assert_eq!(read_unmatched_begins(&path).unwrap(), [a, b]);
        first.finish().unwrap();
        assert_eq!(read_unmatched_begins(&path).unwrap(), [b]);
        second.finish().unwrap();
        assert!(read_unmatched_begins(&path).unwrap().is_empty());
    }

    #[test]
    fn long_runs_keep_the_journal_small_without_losing_open_attempts() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("poison.journal");
        let key = |n: u64| PoisonKey::from_volume_and_path("vol", &n.to_string(), n, 1);
        // Left over from an earlier run that crashed.
        PoisonJournal::open(&path)
            .unwrap()
            .begin_attempt(key(1))
            .unwrap();

        let journal = PoisonJournal::open(&path).unwrap();
        let open = journal.guard_without_sync(key(2)).unwrap();
        for n in 10..5_000 {
            journal
                .guard_without_sync(key(n))
                .unwrap()
                .finish()
                .unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() < 2 * ROTATE_BYTES);
        assert_eq!(read_unmatched_begins(&path).unwrap(), [key(1), key(2)]);
        open.finish().unwrap();
        assert_eq!(read_unmatched_begins(&path).unwrap(), [key(1)]);
    }
}
