//! Append-only thumbnail pack files with CRC-32 validation and safe positioned
//! reads (`FileExt::seek_read` on Windows, `FileExt::read_at` on Unix; ADR 0010).
//!
//! File layout:
//! - **File header (16 bytes):** `b"ABPK"` + `version: u8 = 1` + `tier: u8` + `reserved: [u8; 10]`
//! - **Record frame:** `content_hash: [u8; 32]` + `tier: u8` + `reserved: [u8; 3]`
//!   + `payload_len: u32 (LE)` + `crc32: u32 (LE)` + `payload: [u8; payload_len]`
//!
//! [`ThumbLocation::offset`] points to the start of the record frame, and
//! [`ThumbLocation::len`] stores `payload_len`.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use albumen_model::{ContentHash, PackId, ThumbLocation, ThumbTier};

use crate::ThumbError;

/// Pack file magic bytes (`b"ABPK"`).
pub const PACK_MAGIC: [u8; 4] = *b"ABPK";
/// Pack file format version.
pub const PACK_VERSION: u8 = 1;
/// Byte length of the pack file header.
pub const PACK_HEADER_LEN: usize = 16;
/// Byte length of each record frame header (before the payload bytes).
pub const FRAME_HEADER_LEN: usize = ThumbLocation::HEADER_LEN;
/// Default maximum pack file size before rotating (`256 MiB`).
pub const DEFAULT_MAX_PACK_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum permitted payload byte length for a single pack record (`16 MiB`).
pub const MAX_PACK_PAYLOAD_BYTES: u32 = 16 * 1024 * 1024;

/// Precomputed IEEE 802.3 CRC-32 lookup table.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes the IEEE 802.3 CRC-32 checksum of `bytes`.
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

/// Returns the canonical filename for a pack file (e.g. `grid-0001.pack`).
pub fn pack_filename(tier: ThumbTier, pack_id: PackId) -> String {
    format!("{}-{:04}.pack", tier.prefix(), pack_id.0)
}

const fn tier_to_byte(tier: ThumbTier) -> u8 {
    match tier {
        ThumbTier::Grid => 0,
        ThumbTier::Preview => 1,
    }
}

const fn byte_to_tier(byte: u8) -> Option<ThumbTier> {
    match byte {
        0 => Some(ThumbTier::Grid),
        1 => Some(ThumbTier::Preview),
        _ => None,
    }
}

fn encode_pack_header(tier: ThumbTier) -> [u8; PACK_HEADER_LEN] {
    let mut hdr = [0u8; PACK_HEADER_LEN];
    hdr[0..4].copy_from_slice(&PACK_MAGIC);
    hdr[4] = PACK_VERSION;
    hdr[5] = tier_to_byte(tier);
    hdr
}

fn parse_pack_header(hdr: &[u8; PACK_HEADER_LEN]) -> Result<ThumbTier, ThumbError> {
    if hdr[0..4] != PACK_MAGIC {
        return Err(ThumbError::InvalidPackHeader("bad magic bytes".into()));
    }
    if hdr[4] != PACK_VERSION {
        return Err(ThumbError::InvalidPackHeader(format!(
            "unsupported pack version {}",
            hdr[4]
        )));
    }
    byte_to_tier(hdr[5])
        .ok_or_else(|| ThumbError::InvalidPackHeader(format!("unknown tier byte {}", hdr[5])))
}

fn parse_pack_id_from_path(path: &Path, tier: ThumbTier) -> Option<PackId> {
    let name = path.file_name()?.to_str()?;
    let prefix = format!("{}-", tier.prefix());
    let rest = name.strip_prefix(&prefix)?.strip_suffix(".pack")?;
    if rest.len() < 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = rest.parse::<u32>().ok()?;
    Some(PackId(id))
}

/// Encodes a single record frame (44-byte header with IEEE CRC-32 followed by
/// `payload`) into one contiguous buffer.
///
/// Computing frames before locking [`PackWriter`] keeps CRC-32 work out of the
/// writer mutex critical section.
pub fn encode_frame_bytes(
    tier: ThumbTier,
    content_hash: ContentHash,
    payload: &[u8],
) -> Result<Vec<u8>, ThumbError> {
    let payload_len =
        u32::try_from(payload.len()).map_err(|_| ThumbError::PayloadTooLarge(payload.len()))?;
    if payload_len > MAX_PACK_PAYLOAD_BYTES {
        return Err(ThumbError::PayloadTooLarge(payload.len()));
    }
    let crc = crc32_ieee(payload);
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    let mut frame_hdr = [0u8; FRAME_HEADER_LEN];
    frame_hdr[0..32].copy_from_slice(&content_hash.0);
    frame_hdr[32] = tier_to_byte(tier);
    frame_hdr[36..40].copy_from_slice(&payload_len.to_le_bytes());
    frame_hdr[40..44].copy_from_slice(&crc.to_le_bytes());
    frame.extend_from_slice(&frame_hdr);
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// The pack files of `tier` in `dir` and their sizes in bytes.
pub fn list_packs(dir: &Path, tier: ThumbTier) -> io::Result<Vec<(PackId, u64)>> {
    let mut packs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(id) = parse_pack_id_from_path(&entry.path(), tier) {
            packs.push((id, entry.metadata()?.len()));
        }
    }
    packs.sort_unstable();
    Ok(packs)
}

/// Metadata recovered for a single valid record during [`scan_pack_records`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackRecordMeta {
    pub content_hash: ContentHash,
    pub tier: ThumbTier,
    pub location: ThumbLocation,
}

/// Rotating append-only writer for a single thumbnail tier (`Grid` or `Preview`).
#[derive(Debug)]
pub struct PackWriter {
    dir: PathBuf,
    tier: ThumbTier,
    max_pack_bytes: u64,
    current_pack_id: PackId,
    current_offset: u64,
    file: File,
}

impl PackWriter {
    /// Opens the latest pack file for `tier` inside `dir` (creating `dir` and
    /// pack `0001` if absent). Rotates to the next `PackId` whenever appending
    /// a frame would exceed `max_pack_bytes`.
    pub fn open(
        dir: impl AsRef<Path>,
        tier: ThumbTier,
        max_pack_bytes: u64,
    ) -> Result<Self, ThumbError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let mut max_id: Option<PackId> = None;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if let Some(id) = parse_pack_id_from_path(&entry.path(), tier) {
                max_id = Some(match max_id {
                    Some(cur) if cur >= id => cur,
                    _ => id,
                });
            }
        }

        let start_pack_id = max_id.unwrap_or(PackId(1));
        let (pack_id, file, offset) = open_or_init_pack(&dir, tier, start_pack_id)?;
        Ok(Self {
            dir,
            tier,
            max_pack_bytes: max_pack_bytes.max(PACK_HEADER_LEN as u64),
            current_pack_id: pack_id,
            current_offset: offset,
            file,
        })
    }

    /// Appends one thumbnail payload framed with `content_hash` and CRC-32.
    pub fn append(
        &mut self,
        content_hash: ContentHash,
        payload: &[u8],
    ) -> Result<ThumbLocation, ThumbError> {
        let frame = encode_frame_bytes(self.tier, content_hash, payload)?;
        self.append_encoded(&frame)
    }

    /// Appends a pre-encoded record frame created by [`encode_frame_bytes`].
    ///
    /// On write failure, truncates and rewinds the active pack file back to its
    /// pre-append offset so [`Self::current_offset`] remains synchronized.
    pub fn append_encoded(&mut self, frame: &[u8]) -> Result<ThumbLocation, ThumbError> {
        if frame.len() < FRAME_HEADER_LEN {
            return Err(ThumbError::CorruptRecord {
                pack_id: self.current_pack_id,
                offset: self.current_offset,
                reason: "encoded frame shorter than header".into(),
            });
        }
        let found_tier = byte_to_tier(frame[32]);
        if found_tier != Some(self.tier) {
            return Err(ThumbError::CorruptRecord {
                pack_id: self.current_pack_id,
                offset: self.current_offset,
                reason: format!("tier mismatch (byte {})", frame[32]),
            });
        }
        let payload_len = u32::from_le_bytes([frame[36], frame[37], frame[38], frame[39]]);
        if payload_len > MAX_PACK_PAYLOAD_BYTES {
            return Err(ThumbError::PayloadTooLarge(payload_len as usize));
        }
        let frame_len = FRAME_HEADER_LEN as u64 + u64::from(payload_len);
        if frame.len() as u64 != frame_len {
            return Err(ThumbError::CorruptRecord {
                pack_id: self.current_pack_id,
                offset: self.current_offset,
                reason: format!(
                    "encoded frame length mismatch: expected {frame_len}, got {}",
                    frame.len()
                ),
            });
        }

        if self.current_offset > PACK_HEADER_LEN as u64
            && self.current_offset.saturating_add(frame_len) > self.max_pack_bytes
        {
            self.rotate()?;
        }

        let offset = self.current_offset;
        let next_offset =
            write_frame_with_rollback(&mut self.file, offset, frame, |f, buf| f.write_all(buf))?;
        self.current_offset = next_offset;

        Ok(ThumbLocation {
            pack_id: self.current_pack_id,
            offset,
            len: payload_len,
        })
    }

    /// Flushes OS buffers for the active pack file.
    pub fn flush(&mut self) -> Result<(), ThumbError> {
        self.file.flush()?;
        Ok(())
    }

    /// Flushes and data-syncs (`fdatasync` / `FlushFileBuffers`) the active pack file.
    pub fn sync_data(&mut self) -> Result<(), ThumbError> {
        self.file.flush()?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Flushes and fsyncs the active pack file to durable storage.
    pub fn sync(&mut self) -> Result<(), ThumbError> {
        self.file.flush()?;
        self.file.sync_all()?;
        Ok(())
    }

    /// Returns the currently active pack ID.
    pub const fn current_pack_id(&self) -> PackId {
        self.current_pack_id
    }

    /// Returns the byte offset where the next frame will be appended.
    pub const fn current_offset(&self) -> u64 {
        self.current_offset
    }

    /// Appends to a new pack file from now on.
    pub fn rotate(&mut self) -> Result<(), ThumbError> {
        self.start_after(self.current_pack_id)
    }

    /// Appends to a new pack file with a higher number than this and all others.
    pub fn start_after(&mut self, last: PackId) -> Result<(), ThumbError> {
        self.file.flush()?;
        self.file.sync_data()?;
        let next_id = PackId(
            self.current_pack_id
                .max(last)
                .0
                .checked_add(1)
                .ok_or_else(|| io::Error::other("PackId exhausted"))?,
        );
        let (actual_id, file, offset) = open_or_init_pack(&self.dir, self.tier, next_id)?;
        self.file = file;
        self.current_pack_id = actual_id;
        self.current_offset = offset;
        Ok(())
    }
}

fn write_frame_with_rollback(
    file: &mut File,
    offset: u64,
    frame: &[u8],
    write_fn: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<u64, ThumbError> {
    let next_offset = offset
        .checked_add(frame.len() as u64)
        .ok_or_else(|| io::Error::other("pack file offset overflow"))?;
    if let Err(err) = write_fn(file, frame) {
        let _ = file.set_len(offset);
        let _ = file.seek(SeekFrom::Start(offset));
        return Err(ThumbError::Io(err));
    }
    Ok(next_offset)
}

fn open_or_init_pack(
    dir: &Path,
    tier: ThumbTier,
    start_pack_id: PackId,
) -> Result<(PackId, File, u64), ThumbError> {
    let mut pack_id = start_pack_id;
    loop {
        let path = dir.join(pack_filename(tier, pack_id));
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;

        let len = file.metadata()?.len();
        if len == 0 {
            let hdr = encode_pack_header(tier);
            if let Err(err) = file.write_all(&hdr) {
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
                return Err(ThumbError::Io(err));
            }
            file.flush()?;
            file.sync_data()?;
            // On Unix, the name of a new file is only safe once its folder is.
            #[cfg(unix)]
            File::open(dir)?.sync_all()?;
            return Ok((pack_id, file, PACK_HEADER_LEN as u64));
        }

        let header_valid = if len >= PACK_HEADER_LEN as u64 && file.seek(SeekFrom::Start(0)).is_ok()
        {
            let mut hdr = [0u8; PACK_HEADER_LEN];
            file.read_exact(&mut hdr).is_ok()
                && parse_pack_header(&hdr).is_ok_and(|found_tier| found_tier == tier)
        } else {
            false
        };

        if !header_valid {
            drop(file);
            pack_id = PackId(
                pack_id
                    .0
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("PackId exhausted"))?,
            );
            continue;
        }

        file.seek(SeekFrom::End(0))?;
        return Ok((pack_id, file, len));
    }
}

/// Concurrent safe reader for pack files of a single tier, caching open `File`
/// handles per [`PackId`] and validating CRC-32 checksums on every read.
#[derive(Debug)]
pub struct PackReader {
    dir: PathBuf,
    tier: ThumbTier,
    handles: Mutex<HashMap<PackId, Arc<File>>>,
}

impl PackReader {
    /// Creates a reader backed by pack files inside `dir`.
    pub fn new(dir: impl AsRef<Path>, tier: ThumbTier) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            tier,
            handles: Mutex::new(HashMap::new()),
        }
    }

    /// Reads and CRC-32 validates the payload referenced by `loc`.
    pub fn read(&self, loc: ThumbLocation) -> Result<Vec<u8>, ThumbError> {
        let mut frame = Vec::new();
        self.read_into(loc, &mut frame)?;
        frame.copy_within(FRAME_HEADER_LEN.., 0);
        frame.truncate(loc.len as usize);
        Ok(frame)
    }

    /// Validate a record in reusable storage and borrow just its JPEG payload.
    pub fn read_into<'a>(
        &self,
        loc: ThumbLocation,
        frame: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], ThumbError> {
        if loc.len > MAX_PACK_PAYLOAD_BYTES {
            return Err(ThumbError::CorruptRecord {
                pack_id: loc.pack_id,
                offset: loc.offset,
                reason: format!(
                    "payload length {} exceeds limit {MAX_PACK_PAYLOAD_BYTES}",
                    loc.len
                ),
            });
        }
        let frame_len_u64 = (FRAME_HEADER_LEN as u64)
            .checked_add(u64::from(loc.len))
            .ok_or_else(|| ThumbError::CorruptRecord {
                pack_id: loc.pack_id,
                offset: loc.offset,
                reason: "frame length overflow".into(),
            })?;
        let frame_end =
            loc.offset
                .checked_add(frame_len_u64)
                .ok_or_else(|| ThumbError::CorruptRecord {
                    pack_id: loc.pack_id,
                    offset: loc.offset,
                    reason: "frame end offset overflow".into(),
                })?;
        let frame_len = usize::try_from(frame_len_u64).map_err(|_| ThumbError::CorruptRecord {
            pack_id: loc.pack_id,
            offset: loc.offset,
            reason: "frame length overflow".into(),
        })?;

        let file = self.handle_for(loc.pack_id)?;
        let file_len = file.metadata()?.len();
        if frame_end > file_len {
            return Err(ThumbError::CorruptRecord {
                pack_id: loc.pack_id,
                offset: loc.offset,
                reason: format!("truncated record: end {frame_end} exceeds file length {file_len}"),
            });
        }

        frame.resize(frame_len, 0);
        read_exact_at(&file, loc.offset, frame).map_err(|err| {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                ThumbError::CorruptRecord {
                    pack_id: loc.pack_id,
                    offset: loc.offset,
                    reason: "truncated record".into(),
                }
            } else {
                ThumbError::Io(err)
            }
        })?;

        let found_tier = byte_to_tier(frame[32]);
        if found_tier != Some(self.tier) {
            return Err(ThumbError::CorruptRecord {
                pack_id: loc.pack_id,
                offset: loc.offset,
                reason: format!("tier mismatch (byte {})", frame[32]),
            });
        }
        let stored_len = u32::from_le_bytes([frame[36], frame[37], frame[38], frame[39]]);
        if stored_len != loc.len {
            return Err(ThumbError::CorruptRecord {
                pack_id: loc.pack_id,
                offset: loc.offset,
                reason: format!("length mismatch: expected {}, stored {stored_len}", loc.len),
            });
        }
        let stored_crc = u32::from_le_bytes([frame[40], frame[41], frame[42], frame[43]]);
        let actual_crc = crc32_ieee(&frame[FRAME_HEADER_LEN..]);
        if actual_crc != stored_crc {
            return Err(ThumbError::CorruptRecord {
                pack_id: loc.pack_id,
                offset: loc.offset,
                reason: format!(
                    "CRC-32 mismatch: expected 0x{stored_crc:08X}, got 0x{actual_crc:08X}"
                ),
            });
        }
        Ok(&frame[FRAME_HEADER_LEN..])
    }

    /// Closes pack files that were deleted, which take up space for as long as they are open.
    pub fn close(&self, deleted: &[PackId]) {
        if let Ok(mut handles) = self.handles.lock() {
            handles.retain(|id, _| !deleted.contains(id));
        }
    }

    fn handle_for(&self, pack_id: PackId) -> Result<Arc<File>, ThumbError> {
        {
            let guard = self.handles.lock().map_err(|_| ThumbError::LockPoisoned)?;
            if let Some(existing) = guard.get(&pack_id) {
                return Ok(Arc::clone(existing));
            }
        }

        let path = self.dir.join(pack_filename(self.tier, pack_id));
        let file = File::open(path)?;
        let mut hdr = [0u8; PACK_HEADER_LEN];
        read_exact_at(&file, 0, &mut hdr)?;
        let found_tier = parse_pack_header(&hdr)?;
        if found_tier != self.tier {
            return Err(ThumbError::InvalidPackHeader(format!(
                "expected tier {:?}, found {found_tier:?}",
                self.tier
            )));
        }

        let arc = Arc::new(file);
        let mut guard = self.handles.lock().map_err(|_| ThumbError::LockPoisoned)?;
        let entry = guard.entry(pack_id).or_insert_with(|| Arc::clone(&arc));
        Ok(Arc::clone(entry))
    }
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF during seek_read",
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF during read_at",
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn read_exact_at(_file: &File, _offset: u64, _buf: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "positioned reads are unsupported on this platform",
    ))
}

/// Iterator over records inside a pack file for `index.db` rebuild recovery.
#[derive(Debug)]
pub struct PackRecordIter {
    reader: BufReader<File>,
    pack_id: PackId,
    tier: ThumbTier,
    offset: u64,
    file_len: u64,
    done: bool,
}

/// Opens `path`, validates its 16-byte header, and returns an iterator yielding
/// each record's metadata after verifying frame framing and CRC-32.
pub fn scan_pack_records(path: impl AsRef<Path>) -> Result<PackRecordIter, ThumbError> {
    let path = path.as_ref();
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut hdr = [0u8; PACK_HEADER_LEN];
    reader.read_exact(&mut hdr)?;
    let tier = parse_pack_header(&hdr)?;
    let pack_id = parse_pack_id_from_path(path, tier).unwrap_or(PackId(0));

    Ok(PackRecordIter {
        reader,
        pack_id,
        tier,
        offset: PACK_HEADER_LEN as u64,
        file_len,
        done: false,
    })
}

impl Iterator for PackRecordIter {
    type Item = Result<PackRecordMeta, ThumbError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        let mut frame_hdr = [0u8; FRAME_HEADER_LEN];
        match read_header_or_eof(&mut self.reader, &mut frame_hdr) {
            Ok(true) => {}
            Ok(false) => {
                self.done = true;
                return None;
            }
            Err(err) => {
                self.done = true;
                return Some(Err(ThumbError::CorruptRecord {
                    pack_id: self.pack_id,
                    offset: self.offset,
                    reason: format!("truncated frame header: {err}"),
                }));
            }
        }

        let record_offset = self.offset;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&frame_hdr[0..32]);
        let found_tier = byte_to_tier(frame_hdr[32]);
        if found_tier != Some(self.tier) {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: format!("tier mismatch (byte {})", frame_hdr[32]),
            }));
        }
        let payload_len =
            u32::from_le_bytes([frame_hdr[36], frame_hdr[37], frame_hdr[38], frame_hdr[39]]);
        let stored_crc =
            u32::from_le_bytes([frame_hdr[40], frame_hdr[41], frame_hdr[42], frame_hdr[43]]);

        if payload_len > MAX_PACK_PAYLOAD_BYTES {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: format!(
                    "payload length {payload_len} exceeds limit {MAX_PACK_PAYLOAD_BYTES}"
                ),
            }));
        }
        let Some(frame_len_u64) = (FRAME_HEADER_LEN as u64).checked_add(u64::from(payload_len))
        else {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: "frame length overflow".into(),
            }));
        };
        let Some(record_end) = record_offset.checked_add(frame_len_u64) else {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: "frame end offset overflow".into(),
            }));
        };
        if record_end > self.file_len {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: format!(
                    "truncated payload: end {record_end} exceeds file length {}",
                    self.file_len
                ),
            }));
        }
        let Ok(payload_usize) = usize::try_from(payload_len) else {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: "payload length overflow".into(),
            }));
        };

        let mut payload = vec![0u8; payload_usize];
        if let Err(err) = self.reader.read_exact(&mut payload) {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: format!("truncated payload: {err}"),
            }));
        }
        let actual_crc = crc32_ieee(&payload);
        if actual_crc != stored_crc {
            self.done = true;
            return Some(Err(ThumbError::CorruptRecord {
                pack_id: self.pack_id,
                offset: record_offset,
                reason: format!(
                    "CRC-32 mismatch: expected 0x{stored_crc:08X}, got 0x{actual_crc:08X}"
                ),
            }));
        }

        self.offset = self
            .offset
            .saturating_add(FRAME_HEADER_LEN as u64 + u64::from(payload_len));
        Some(Ok(PackRecordMeta {
            content_hash: ContentHash(hash),
            tier: self.tier,
            location: ThumbLocation {
                pack_id: self.pack_id,
                offset: record_offset,
                len: payload_len,
            },
        }))
    }
}

fn read_header_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut read_total = 0;
    while read_total < buf.len() {
        let n = reader.read(&mut buf[read_total..])?;
        if n == 0 {
            if read_total == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "partial frame header at EOF",
            ));
        }
        read_total += n;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(seed: u8) -> ContentHash {
        ContentHash([seed; 32])
    }

    #[test]
    fn crc32_matches_standard_test_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn pack_append_read_rotate_and_scan_records() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Small cap forces rotation after the first record.
        let max_bytes = (PACK_HEADER_LEN + FRAME_HEADER_LEN + 10) as u64;
        let mut writer = PackWriter::open(tmp.path(), ThumbTier::Grid, max_bytes).expect("open");

        let p1 = b"first-thumb".to_vec();
        let p2 = b"second-thumb-bytes".to_vec();
        let loc1 = writer.append(hash(1), &p1).expect("append 1");
        let loc2 = writer.append(hash(2), &p2).expect("append 2");
        writer.sync().expect("sync");

        assert_eq!(loc1.pack_id, PackId(1));
        assert_eq!(loc2.pack_id, PackId(2));

        let reader = PackReader::new(tmp.path(), ThumbTier::Grid);
        assert_eq!(reader.read(loc1).expect("read 1"), p1);
        assert_eq!(reader.read(loc2).expect("read 2"), p2);

        let mut frame = Vec::new();
        assert_eq!(reader.read_into(loc2, &mut frame).expect("large"), p2);
        let capacity = frame.capacity();
        assert_eq!(reader.read_into(loc1, &mut frame).expect("small"), p1);
        assert_eq!(frame.capacity(), capacity);

        let pack1 = tmp.path().join(pack_filename(ThumbTier::Grid, PackId(1)));
        let recs: Vec<_> = scan_pack_records(&pack1)
            .expect("scan")
            .collect::<Result<_, _>>()
            .expect("valid records");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].content_hash, hash(1));
        assert_eq!(recs[0].location, loc1);
        assert_eq!(recs[0].tier, ThumbTier::Grid);
    }

    #[test]
    fn pack_detects_crc_corruption_on_read_and_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut writer =
            PackWriter::open(tmp.path(), ThumbTier::Preview, DEFAULT_MAX_PACK_BYTES).expect("open");
        let loc = writer.append(hash(9), b"integrity-check").expect("append");
        writer.flush().expect("flush");
        drop(writer);

        let path = tmp
            .path()
            .join(pack_filename(ThumbTier::Preview, loc.pack_id));
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open pack");
        let flip_pos = loc.offset + FRAME_HEADER_LEN as u64;
        let mut byte = [0u8; 1];
        f.seek(SeekFrom::Start(flip_pos)).expect("seek");
        f.read_exact(&mut byte).expect("read byte");
        byte[0] ^= 0xFF;
        f.seek(SeekFrom::Start(flip_pos)).expect("seek back");
        f.write_all(&byte).expect("write corrupt byte");
        f.flush().expect("flush");
        drop(f);

        let reader = PackReader::new(tmp.path(), ThumbTier::Preview);
        assert!(matches!(
            reader.read(loc),
            Err(ThumbError::CorruptRecord { .. })
        ));

        let mut iter = scan_pack_records(&path).expect("scan");
        assert!(matches!(
            iter.next(),
            Some(Err(ThumbError::CorruptRecord { .. }))
        ));
        assert!(iter.next().is_none());
    }

    #[test]
    fn pack_rejects_u32_max_and_oversized_payload_without_oom() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(pack_filename(ThumbTier::Grid, PackId(1)));
        let mut f = File::create(&path).expect("create");
        f.write_all(&encode_pack_header(ThumbTier::Grid))
            .expect("hdr");
        let mut frame_hdr = [0u8; FRAME_HEADER_LEN];
        frame_hdr[0..32].copy_from_slice(&hash(7).0);
        frame_hdr[32] = tier_to_byte(ThumbTier::Grid);
        frame_hdr[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
        f.write_all(&frame_hdr).expect("frame hdr");
        f.flush().expect("flush");
        drop(f);

        let mut iter = scan_pack_records(&path).expect("scan");
        assert!(matches!(
            iter.next(),
            Some(Err(ThumbError::CorruptRecord { .. }))
        ));
        assert!(iter.next().is_none());

        let reader = PackReader::new(tmp.path(), ThumbTier::Grid);
        let loc = ThumbLocation {
            pack_id: PackId(1),
            offset: PACK_HEADER_LEN as u64,
            len: u32::MAX,
        };
        assert!(matches!(
            reader.read(loc),
            Err(ThumbError::CorruptRecord { .. })
        ));

        let oversized_len = MAX_PACK_PAYLOAD_BYTES + 1;
        let loc_over = ThumbLocation {
            pack_id: PackId(1),
            offset: PACK_HEADER_LEN as u64,
            len: oversized_len,
        };
        assert!(matches!(
            reader.read(loc_over),
            Err(ThumbError::CorruptRecord { .. })
        ));

        let mut writer =
            PackWriter::open(tmp.path(), ThumbTier::Preview, DEFAULT_MAX_PACK_BYTES).expect("open");
        let oversized = vec![0u8; oversized_len as usize];
        assert!(matches!(
            writer.append(hash(1), &oversized),
            Err(ThumbError::PayloadTooLarge(_))
        ));
        assert!(matches!(
            encode_frame_bytes(ThumbTier::Preview, hash(1), &oversized),
            Err(ThumbError::PayloadTooLarge(_))
        ));
    }

    #[test]
    fn pack_open_rotates_past_torn_and_invalid_headers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Torn 5-byte header in pack 0001.
        let p1 = tmp.path().join(pack_filename(ThumbTier::Grid, PackId(1)));
        let mut f1 = File::create(&p1).expect("create torn");
        f1.write_all(b"ABPK\x01").expect("write torn");
        drop(f1);

        // Wrong tier header in pack 0002.
        let p2 = tmp.path().join(pack_filename(ThumbTier::Grid, PackId(2)));
        let mut f2 = File::create(&p2).expect("create wrong tier");
        f2.write_all(&encode_pack_header(ThumbTier::Preview))
            .expect("write preview hdr");
        drop(f2);

        let mut writer =
            PackWriter::open(tmp.path(), ThumbTier::Grid, DEFAULT_MAX_PACK_BYTES).expect("open");
        assert_eq!(writer.current_pack_id(), PackId(3));
        assert_eq!(writer.current_offset(), PACK_HEADER_LEN as u64);

        let frame = encode_frame_bytes(ThumbTier::Grid, hash(5), b"recovered").expect("encode");
        let loc = writer.append_encoded(&frame).expect("append_encoded");
        writer.sync_data().expect("sync_data");
        assert_eq!(loc.pack_id, PackId(3));

        let reader = PackReader::new(tmp.path(), ThumbTier::Grid);
        assert_eq!(reader.read(loc).expect("read"), b"recovered");
    }

    #[test]
    fn pack_partial_write_rolls_back_and_truncated_tail_detected() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(pack_filename(ThumbTier::Grid, PackId(1)));
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .expect("open");
        f.write_all(&encode_pack_header(ThumbTier::Grid))
            .expect("hdr");
        let base_offset = PACK_HEADER_LEN as u64;
        let frame = encode_frame_bytes(ThumbTier::Grid, hash(2), b"payload-ok").expect("encode");
        let err = write_frame_with_rollback(&mut f, base_offset, &frame, |file, buf| {
            // Simulate partial header write followed by disk-full error.
            file.write_all(&buf[..12])?;
            Err(io::Error::new(io::ErrorKind::WriteZero, "disk full"))
        })
        .expect_err("simulated write failure");
        assert!(matches!(err, ThumbError::Io(_)));
        assert_eq!(f.metadata().expect("meta").len(), base_offset);
        assert_eq!(f.stream_position().expect("pos"), base_offset);

        let next =
            write_frame_with_rollback(&mut f, base_offset, &frame, |file, buf| file.write_all(buf))
                .expect("subsequent write");
        assert_eq!(next, base_offset + frame.len() as u64);

        // Append a truncated frame header after the valid record.
        f.write_all(&frame[..10]).expect("torn tail hdr");
        f.flush().expect("flush");
        drop(f);

        let mut iter = scan_pack_records(&path).expect("scan");
        let first = iter.next().expect("first").expect("valid record");
        assert_eq!(first.location.offset, base_offset);
        assert!(matches!(
            iter.next(),
            Some(Err(ThumbError::CorruptRecord { .. }))
        ));
        assert!(iter.next().is_none());

        // Truncated payload within MAX_PACK_PAYLOAD_BYTES is caught before allocation.
        let path2 = tmp.path().join(pack_filename(ThumbTier::Grid, PackId(2)));
        let mut f2 = File::create(&path2).expect("create p2");
        f2.write_all(&encode_pack_header(ThumbTier::Grid))
            .expect("hdr");
        let mut hdr = [0u8; FRAME_HEADER_LEN];
        hdr[0..32].copy_from_slice(&hash(3).0);
        hdr[32] = tier_to_byte(ThumbTier::Grid);
        hdr[36..40].copy_from_slice(&1024u32.to_le_bytes());
        f2.write_all(&hdr).expect("hdr");
        f2.write_all(&[0u8; 16]).expect("short payload");
        drop(f2);

        let mut iter2 = scan_pack_records(&path2).expect("scan2");
        assert!(matches!(
            iter2.next(),
            Some(Err(ThumbError::CorruptRecord { .. }))
        ));
        let reader = PackReader::new(tmp.path(), ThumbTier::Grid);
        assert!(matches!(
            reader.read(ThumbLocation {
                pack_id: PackId(2),
                offset: PACK_HEADER_LEN as u64,
                len: 1024,
            }),
            Err(ThumbError::CorruptRecord { .. })
        ));
    }

    #[test]
    fn parse_pack_id_rejects_non_canonical_names() {
        assert_eq!(
            parse_pack_id_from_path(Path::new("grid-1.pack"), ThumbTier::Grid),
            None
        );
        assert_eq!(
            parse_pack_id_from_path(Path::new("grid-001.pack"), ThumbTier::Grid),
            None
        );
        assert_eq!(
            parse_pack_id_from_path(Path::new("grid-+001.pack"), ThumbTier::Grid),
            None
        );
        assert_eq!(
            parse_pack_id_from_path(Path::new("grid-00a1.pack"), ThumbTier::Grid),
            None
        );
        assert_eq!(
            parse_pack_id_from_path(Path::new("grid-0001.pack"), ThumbTier::Grid),
            Some(PackId(1))
        );
        assert_eq!(
            parse_pack_id_from_path(Path::new("grid-10000.pack"), ThumbTier::Grid),
            Some(PackId(10000))
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let non_canon = tmp.path().join("grid-1.pack");
        File::create(&non_canon).expect("create non-canonical");
        let writer =
            PackWriter::open(tmp.path(), ThumbTier::Grid, DEFAULT_MAX_PACK_BYTES).expect("open");
        assert_eq!(writer.current_pack_id(), PackId(1));
        assert!(tmp.path().join("grid-0001.pack").exists());
    }
}
