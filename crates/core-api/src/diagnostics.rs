//! Zero-telemetry rolling redacted local logs and panic/crash setup (ADR 0020).
//!
//! Privacy rules enforced unconditionally:
//! * Zero analytics or phone-home network calls.
//! * Windows drive paths (`C:\Users\...\file.jpg`) and UNC paths
//!   (`\\server\share\...`) are replaced with deterministic SHA-256 prefixes
//!   (preserving only a short safe file extension where appropriate).
//! * GPS coordinates and GPS metadata keys are stripped from every log record.
//! * Logs roll automatically at `5 × 2 MiB` inside `cache/logs/`.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Default log filename inside `cache/logs/`.
pub const LOG_FILE_NAME: &str = "albumen.log";
/// Maximum number of rolling log files kept on disk (active file + rotated backups).
pub const MAX_LOG_FILES: usize = 5;
/// Maximum byte size of each rolling log file (`2 MiB`).
pub const MAX_LOG_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Errors returned by diagnostics initialization and diagnostic bundle export.
#[derive(Debug, Error)]
pub enum DiagnosticsError {
    /// Filesystem I/O failure (messages omit raw user paths).
    #[error("diagnostics i/o error: {0}")]
    Io(#[from] io::Error),
    /// Archive serialization error while creating a diagnostic zip.
    #[error("diagnostic archive error: {0}")]
    Zip(String),
    /// JSON serialization error for `environment.json`.
    #[error("diagnostic json error: {0}")]
    Json(String),
    /// Internal mutex was poisoned.
    #[error("diagnostics lock poisoned")]
    LockPoisoned,
}

/// Privacy-safe runtime environment summary bundled into `environment.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvironmentSummary {
    pub app_version: String,
    pub os: String,
    pub os_major: u32,
    pub os_minor: u32,
    pub os_build: u32,
    pub arch: String,
    pub cpu_count: usize,
    pub available_codecs: Vec<String>,
    pub renderer: String,
}

impl EnvironmentSummary {
    /// Collects non-PII host, version, codec, and renderer metadata.
    pub fn collect(renderer: &str) -> Self {
        #[cfg(windows)]
        let build = albumen_platform_win::crash::os_build_info();
        #[cfg(not(windows))]
        let build = (0u32, 0u32, 0u32, std::env::consts::ARCH);

        #[cfg(windows)]
        let (os_major, os_minor, os_build, arch) =
            (build.major, build.minor, build.build, build.arch.to_owned());
        #[cfg(not(windows))]
        let (os_major, os_minor, os_build, arch) = (build.0, build.1, build.2, build.3.to_owned());

        let cpu_count = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);

        #[cfg_attr(
            not(any(windows, target_os = "linux")),
            expect(unused_mut, reason = "only these systems add codecs")
        )]
        let mut available_codecs = vec![
            "jpeg (zune-jpeg)".to_owned(),
            "png (png)".to_owned(),
            "webp (image-webp)".to_owned(),
            "gif (gif)".to_owned(),
        ];
        #[cfg(windows)]
        available_codecs.push("heif/avif (wic-os-codec)".to_owned());
        #[cfg(target_os = "linux")]
        if albumen_platform_linux::heif::is_available() {
            available_codecs.push("heif/avif (system libheif)".to_owned());
        }

        Self {
            app_version: crate::VERSION.to_owned(),
            os: std::env::consts::OS.to_owned(),
            os_major,
            os_minor,
            os_build,
            arch,
            cpu_count,
            available_codecs,
            renderer: renderer.to_owned(),
        }
    }
}

/// Handle kept alive for the application session after [`init_diagnostics`].
#[derive(Debug)]
pub struct DiagnosticsGuard {
    logs_dir: PathBuf,
    crashes_dir: PathBuf,
    crash_handler_installed: bool,
    pruned_old_dumps: usize,
}

impl DiagnosticsGuard {
    /// Returns the active logs directory.
    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    /// Returns the active crash minidumps directory.
    pub fn crashes_dir(&self) -> &Path {
        &self.crashes_dir
    }

    /// Returns `true` if the native Windows SEH minidump filter was installed.
    pub fn crash_handler_installed(&self) -> bool {
        self.crash_handler_installed
    }

    /// Returns how many stale minidumps were pruned on startup.
    pub fn pruned_old_dumps(&self) -> usize {
        self.pruned_old_dumps
    }
}

/// Initializes rolling redacted `tracing` logs, a redacted panic hook, and
/// (on Windows) native SEH minidump capture into `crashes_dir`.
pub fn init_diagnostics(
    logs_dir: &Path,
    crashes_dir: &Path,
    renderer: &str,
) -> Result<DiagnosticsGuard, DiagnosticsError> {
    let writer =
        RollingLogWriter::open(logs_dir, LOG_FILE_NAME, MAX_LOG_FILES, MAX_LOG_FILE_BYTES)?;
    // Only a level, such as `RUST_LOG=debug`. Filters for single modules would bring a whole
    // regex engine with them.
    let level = std::env::var("RUST_LOG").ok();
    let level = level.and_then(|level| level.trim().parse().ok());

    let _ = tracing_subscriber::fmt()
        .with_max_level(level.unwrap_or(LevelFilter::INFO))
        .with_ansi(false)
        .with_target(true)
        .with_writer(writer)
        .try_init();

    install_redacted_panic_hook();

    #[cfg(windows)]
    let (crash_handler_installed, pruned_old_dumps) = {
        let status = albumen_platform_win::crash::install_crash_handler(crashes_dir)?;
        (status.installed, status.pruned_old_dumps)
    };
    #[cfg(not(windows))]
    let (crash_handler_installed, pruned_old_dumps) = {
        fs::create_dir_all(crashes_dir)?;
        (false, 0usize)
    };

    tracing::info!(
        version = crate::VERSION,
        renderer = renderer,
        crash_handler = crash_handler_installed,
        "diagnostics initialized (zero telemetry)"
    );

    Ok(DiagnosticsGuard {
        logs_dir: logs_dir.to_path_buf(),
        crashes_dir: crashes_dir.to_path_buf(),
        crash_handler_installed,
        pruned_old_dumps,
    })
}

fn install_redacted_panic_hook() {
    static PANIC_HOOK_ONCE: std::sync::Once = std::sync::Once::new();
    PANIC_HOOK_ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                *s
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.as_str()
            } else {
                "<non-string panic payload>"
            };
            let redacted_msg = redact_log_text(payload);
            let (line, col) = info
                .location()
                .map_or((0, 0), |loc| (loc.line(), loc.column()));
            tracing::error!(line, col, message = %redacted_msg, "panic captured");
            #[cfg(debug_assertions)]
            previous(info);
            #[cfg(not(debug_assertions))]
            {
                let _ = previous;
                let _ = writeln!(
                    io::stderr(),
                    "albumen panic: {redacted_msg} (line {line}:{col})"
                );
            }
        }));
    });
}

#[derive(Debug)]
struct RollingInner {
    dir: PathBuf,
    base_name: String,
    max_files: usize,
    max_file_bytes: u64,
    active_file: File,
    active_len: u64,
}

impl RollingInner {
    fn active_path(&self) -> PathBuf {
        self.dir.join(&self.base_name)
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{index}", self.base_name))
    }

    fn rotate_if_needed(&mut self, incoming_bytes: u64) -> io::Result<()> {
        if self.active_len == 0
            || self.active_len.saturating_add(incoming_bytes) <= self.max_file_bytes
        {
            return Ok(());
        }
        self.rotate()
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Flush current handle before rotating on Windows.
        self.active_file.flush()?;
        let max_index = self.max_files.saturating_sub(1);

        if max_index > 0 {
            let oldest = self.rotated_path(max_index);
            let _ = fs::remove_file(&oldest);

            for idx in (1..max_index).rev() {
                let src = self.rotated_path(idx);
                let dst = self.rotated_path(idx + 1);
                if src.exists() {
                    let _ = fs::rename(&src, &dst);
                }
            }
            let active = self.active_path();
            if active.exists() {
                let _ = fs::rename(&active, self.rotated_path(1));
            }
        }

        // Replace with a fresh file (re-creates active file even if max_files == 1).
        let fresh = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(self.active_path())?;
        self.active_file = fresh;
        self.active_len = 0;
        Ok(())
    }

    fn write_redacted(&mut self, buf: &[u8]) -> io::Result<()> {
        let text = String::from_utf8_lossy(buf);
        let redacted = redact_log_text(&text);
        let bytes = redacted.as_bytes();
        self.rotate_if_needed(bytes.len() as u64)?;
        self.active_file.write_all(bytes)?;
        self.active_len = self.active_len.saturating_add(bytes.len() as u64);
        Ok(())
    }
}

/// Thread-safe, size-capped rolling log writer that redacts paths and GPS data.
#[derive(Debug, Clone)]
pub struct RollingLogWriter {
    inner: Arc<Mutex<RollingInner>>,
}

impl RollingLogWriter {
    /// Opens or creates a rolling log set inside `dir`.
    pub fn open(
        dir: &Path,
        base_name: &str,
        max_files: usize,
        max_file_bytes: u64,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let active_path = dir.join(base_name);
        let active_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)?;
        let active_len = active_file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            inner: Arc::new(Mutex::new(RollingInner {
                dir: dir.to_path_buf(),
                base_name: base_name.to_owned(),
                max_files: max_files.max(1),
                max_file_bytes: max_file_bytes.max(1),
                active_file,
                active_len,
            })),
        })
    }
}

/// Per-event writer guard returned by [`RollingLogWriter`].
#[derive(Debug)]
pub struct RollingWriterGuard<'a> {
    inner: &'a Mutex<RollingInner>,
}

impl Write for RollingWriterGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.write_redacted(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.active_file.flush()
    }
}

impl<'a> MakeWriter<'a> for RollingLogWriter {
    type Writer = RollingWriterGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RollingWriterGuard { inner: &self.inner }
    }
}

/// Reads recent log files (`albumen.log`, `.1`, ...) up to `max_total_bytes`,
/// defensively re-redacting every file before returning.
pub fn read_recent_logs(
    logs_dir: &Path,
    max_total_bytes: usize,
) -> Result<Vec<(String, String)>, DiagnosticsError> {
    let mut results = Vec::new();
    let mut remaining = max_total_bytes;

    for idx in 0..MAX_LOG_FILES {
        if remaining == 0 {
            break;
        }
        let name = if idx == 0 {
            LOG_FILE_NAME.to_owned()
        } else {
            format!("{LOG_FILE_NAME}.{idx}")
        };
        let path = logs_dir.join(&name);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(DiagnosticsError::Io(err)),
        };

        let mut buf = Vec::new();
        file.take(remaining as u64).read_to_end(&mut buf)?;
        if buf.is_empty() {
            continue;
        }
        remaining = remaining.saturating_sub(buf.len());
        let text = redact_log_text(&String::from_utf8_lossy(&buf));
        results.push((name, text));
    }

    Ok(results)
}

/// Redacts Windows drive paths, UNC paths, and GPS coordinates from arbitrary log text.
pub fn redact_log_text(input: &str) -> String {
    let after_paths = redact_paths(input);
    redact_gps(&after_paths)
}

pub(crate) fn short_sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for &byte in digest.iter().take(8) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn redact_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        // `file:///` URI prefix — drop prefix before checking drive/POSIX path.
        if i + 8 <= bytes.len()
            && bytes[i..i + 8].eq_ignore_ascii_case(b"file:///")
            && is_path_boundary_before(bytes, i)
        {
            let quote = opening_quote_before(bytes, i);
            let target_start = if i + 10 < bytes.len()
                && bytes[i + 8].is_ascii_alphabetic()
                && bytes[i + 9] == b':'
                && (bytes[i + 10] == b'/' || bytes[i + 10] == b'\\')
            {
                i + 8
            } else {
                i + 7
            };
            let end = scan_path_end(bytes, target_start, quote);
            let raw = &input[target_start..end];
            let hash = short_sha256_hex(raw);
            let ext = safe_short_extension(raw);
            let _ = write!(out, "<path:{hash}>{ext}");
            i = end;
            continue;
        }

        // UNC path: `\\server\share\...`
        if i + 2 < bytes.len()
            && bytes[i] == b'\\'
            && bytes[i + 1] == b'\\'
            && is_unc_start_char(bytes[i + 2])
            && is_path_boundary_before(bytes, i)
        {
            let quote = opening_quote_before(bytes, i);
            let end = scan_path_end(bytes, i + 2, quote);
            let raw = &input[i..end];
            let hash = short_sha256_hex(raw);
            let ext = safe_short_extension(raw);
            let _ = write!(out, "<unc:{hash}>{ext}");
            i = end;
            continue;
        }

        // Windows drive path: `C:\...` or `C:/...`
        if i + 2 < bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            && is_path_boundary_before(bytes, i)
        {
            let quote = opening_quote_before(bytes, i);
            let end = scan_path_end(bytes, i + 3, quote);
            let raw = &input[i..end];
            let hash = short_sha256_hex(raw);
            let ext = safe_short_extension(raw);
            let _ = write!(out, "<path:{hash}>{ext}");
            i = end;
            continue;
        }

        // POSIX home path: `/Users/...` or `/home/...`
        if bytes[i] == b'/' && is_path_boundary_before(bytes, i) && is_posix_user_path(&bytes[i..])
        {
            let quote = opening_quote_before(bytes, i);
            let end = scan_path_end(bytes, i + 1, quote);
            let raw = &input[i..end];
            let hash = short_sha256_hex(raw);
            let ext = safe_short_extension(raw);
            let _ = write!(out, "<path:{hash}>{ext}");
            i = end;
            continue;
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_posix_user_path(slice: &[u8]) -> bool {
    (slice.len() > 7 && slice[..7].eq_ignore_ascii_case(b"/Users/"))
        || (slice.len() > 6 && slice[..6].eq_ignore_ascii_case(b"/home/"))
}

fn opening_quote_before(bytes: &[u8], idx: usize) -> Option<u8> {
    if idx == 0 {
        return None;
    }
    let prev = bytes[idx - 1];
    if matches!(prev, b'"' | b'\'' | b'`') {
        Some(prev)
    } else {
        None
    }
}

fn is_unc_start_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'?' || b == b'.' || b == b'-' || b == b'_'
}

fn is_path_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    prev.is_ascii_whitespace()
        || matches!(
            prev,
            b'"' | b'\''
                | b'`'
                | b'='
                | b'('
                | b'['
                | b'{'
                | b'<'
                | b','
                | b';'
                | b':'
                | b'/'
                | b'|'
                | b'&'
                | b'~'
                | b'?'
                | b'!'
        )
}

fn scan_path_end(bytes: &[u8], start: usize, quote: Option<u8>) -> usize {
    if let Some(q) = quote {
        let mut end = start;
        while end < bytes.len() {
            let b = bytes[end];
            if b == q || b == b'\r' || b == b'\n' {
                break;
            }
            end += 1;
        }
        return end;
    }

    let mut end = start;
    while end < bytes.len() {
        let b = bytes[end];
        if matches!(
            b,
            b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'>' | b'\r' | b'\n'
        ) {
            break;
        }
        if b == b' ' || b == b'\t' {
            // Look ahead to the next whitespace-delimited token; keep consuming
            // spaces inside path segments (e.g. `Alice Smith\My Photos\shot.jpg`)
            // and stop before a subsequent `key=val`/`key:` field or trailing prose
            // once the current segment already ends with a file extension.
            let mut next = end;
            while next < bytes.len() && (bytes[next] == b' ' || bytes[next] == b'\t') {
                next += 1;
            }
            if next >= bytes.len() {
                break;
            }
            let mut tok_end = next;
            while tok_end < bytes.len()
                && !bytes[tok_end].is_ascii_whitespace()
                && !matches!(
                    bytes[tok_end],
                    b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'>'
                )
            {
                tok_end += 1;
            }
            let token = &bytes[next..tok_end];
            let starts_new_field = token.contains(&b'=')
                || (token.ends_with(b":") && !token.contains(&b'\\') && !token.contains(&b'/'));
            let cur_has_ext = std::str::from_utf8(&bytes[start..end])
                .is_ok_and(|s| !safe_short_extension(s).is_empty());
            let next_has_sep = token.contains(&b'\\') || token.contains(&b'/');
            if token.is_empty() || starts_new_field || (cur_has_ext && !next_has_sep) {
                break;
            }
            end = tok_end;
            continue;
        }
        end += 1;
    }
    end
}

fn safe_short_extension(raw_path: &str) -> String {
    let trimmed = raw_path.trim_end_matches(['\\', '/']);
    let file_part = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let Some((_, ext)) = file_part.rsplit_once('.') else {
        return String::new();
    };
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        format!(".{}", ext.to_ascii_lowercase())
    } else {
        String::new()
    }
}

fn redact_gps(input: &str) -> String {
    const GPS_KEYS: &[&str] = &[
        "gps_latitude",
        "gps_longitude",
        "gps_altitude",
        "gps_position",
        "gps_coords",
        "gps_coord",
        "gpslatitude",
        "gpslongitude",
        "gpsaltitude",
        "gpsposition",
        "gpscoords",
        "gpscoord",
        "gps_lat",
        "gps_lon",
        "gps_lng",
        "geo_lat",
        "geo_lon",
        "exif_lat",
        "exif_lon",
        "coordinates",
        "coordinate",
        "coords",
        "coord",
        "latitude",
        "longitude",
        "lat",
        "lon",
        "lng",
        "gps",
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let matched_key = if is_key_boundary_before(bytes, i) {
            match_gps_key(bytes, i, GPS_KEYS)
        } else {
            None
        };

        if let Some((key_end, val_start_raw, allow_pair_comma)) = matched_key {
            let mut val_start = val_start_raw;
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            let val_end = scan_gps_value_end(bytes, val_start, allow_pair_comma);
            if val_end > val_start {
                out.push_str(&input[i..key_end]);
                out.push_str(&input[key_end..val_start]);
                out.push_str("<redacted-gps>");
                i = val_end;
                continue;
            }
        }

        if is_key_boundary_before(bytes, i)
            && matches!(bytes[i], b'+' | b'-' | b'0'..=b'9')
            && let Some(coord_end) = match_standalone_degree_coord(bytes, i)
        {
            out.push_str("<redacted-gps>");
            i = coord_end;
            continue;
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn match_gps_key(bytes: &[u8], i: usize, keys: &[&str]) -> Option<(usize, usize, bool)> {
    // Compare strictly on byte slices so multibyte UTF-8 never panics.
    if let Some((key_end, allow_pair)) = keys.iter().find_map(|&key| {
        let end = i + key.len();
        if end < bytes.len() && bytes[i..end].eq_ignore_ascii_case(key.as_bytes()) {
            let allow_pair = key.contains("gps")
                || key.contains("coord")
                || key.contains("geo")
                || key.contains("pos");
            Some((end, allow_pair))
        } else {
            None
        }
    }) && let Some(val_start) = skip_key_separator(bytes, key_end)
    {
        return Some((key_end, val_start, allow_pair));
    }

    // Match arbitrary `gps_*` / `geo_*` prefixed field names.
    if i + 4 < bytes.len()
        && (bytes[i..i + 4].eq_ignore_ascii_case(b"gps_")
            || bytes[i..i + 4].eq_ignore_ascii_case(b"geo_"))
    {
        let mut end = i + 4;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if let Some(val_start) = skip_key_separator(bytes, end) {
            return Some((end, val_start, true));
        }
    }

    None
}

fn skip_key_separator(bytes: &[u8], key_end: usize) -> Option<usize> {
    let mut j = key_end;
    while j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
        j += 1;
    }
    while j < bytes.len() && bytes[j] == b' ' {
        j += 1;
    }
    if j < bytes.len() && (bytes[j] == b'=' || bytes[j] == b':') {
        Some(j + 1)
    } else {
        None
    }
}

fn match_standalone_degree_coord(bytes: &[u8], start: usize) -> Option<usize> {
    let first_end = scan_single_degree_coord(bytes, start)?;
    // Collapse `37.7749° N, 122.4194° W` into one placeholder when paired.
    let mut p = first_end;
    while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b',') {
        p += 1;
    }
    if let Some(second_end) = scan_single_degree_coord(bytes, p) {
        Some(second_end)
    } else {
        Some(first_end)
    }
}

fn scan_single_degree_coord(bytes: &[u8], start: usize) -> Option<usize> {
    let mut end = start;
    if end < bytes.len() && matches!(bytes[end], b'+' | b'-') {
        end += 1;
    }
    let digits_start = end;
    while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
        end += 1;
    }
    if end == digits_start {
        return None;
    }
    while end < bytes.len() && bytes[end] == b' ' {
        end += 1;
    }
    // UTF-8 degree sign `°` is `[0xC2, 0xB0]`.
    if end + 1 >= bytes.len() || bytes[end] != 0xC2 || bytes[end + 1] != 0xB0 {
        return None;
    }
    end += 2;
    let mut hemi_pos = end;
    while hemi_pos < bytes.len() && bytes[hemi_pos] == b' ' {
        hemi_pos += 1;
    }
    if hemi_pos < bytes.len()
        && matches!(
            bytes[hemi_pos],
            b'N' | b'S' | b'E' | b'W' | b'n' | b's' | b'e' | b'w'
        )
        && bytes
            .get(hemi_pos + 1)
            .is_none_or(|&next| !next.is_ascii_alphabetic())
    {
        end = hemi_pos + 1;
    }
    Some(end)
}

fn is_key_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn scan_gps_value_end(bytes: &[u8], start: usize, allow_pair_comma: bool) -> usize {
    let mut end = start;
    let mut saw_digit = false;
    let mut allow_comma = allow_pair_comma;
    let mut open_delimiter: Option<u8> = None;

    if end + 5 < bytes.len() && bytes[end..end + 5].eq_ignore_ascii_case(b"Some(") {
        end += 5;
        open_delimiter = Some(b')');
    } else if bytes.get(end) == Some(&b'(') {
        end += 1;
        open_delimiter = Some(b')');
    } else if bytes.get(end) == Some(&b'[') {
        end += 1;
        open_delimiter = Some(b']');
        allow_comma = true;
    }

    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_digit() {
            saw_digit = true;
            end += 1;
            continue;
        }
        if let Some(close) = open_delimiter {
            if b == close {
                end += 1;
                break;
            }
            if b == b',' {
                end += 1;
                continue;
            }
        } else if b == b')' || b == b']' {
            break;
        }
        if end + 3 <= bytes.len()
            && (bytes[end..end + 3].eq_ignore_ascii_case(b"deg")
                || bytes[end..end + 3].eq_ignore_ascii_case(b"min")
                || bytes[end..end + 3].eq_ignore_ascii_case(b"sec"))
        {
            end += 3;
            continue;
        }
        let is_hemisphere = matches!(b, b'N' | b'S' | b'E' | b'W' | b'n' | b's' | b'e' | b'w')
            && bytes
                .get(end + 1)
                .is_none_or(|&next| !next.is_ascii_alphabetic());
        let is_coord_char = matches!(b, b'+' | b'-' | b'.' | b'/' | b'\'' | b'"' | b' ')
            || is_hemisphere
            || (allow_comma && b == b',');
        // Allow UTF-8 degree sign `°` (0xC2 0xB0) as part of DMS.
        if b == 0xC2 && end + 1 < bytes.len() && bytes[end + 1] == 0xB0 {
            end += 2;
            continue;
        }
        if is_coord_char {
            end += 1;
            continue;
        }
        break;
    }
    if saw_digit {
        while end > start && bytes[end - 1] == b' ' {
            end -= 1;
        }
        end
    } else {
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_windows_drive_and_unc_paths_preserving_extension_only() {
        let line = r#"failed path="C:\Users\Alice\Pictures\2025\secret_vacation.heic" fallback=\\NAS\Family\private\shot.JPG"#;
        let out = redact_log_text(line);
        assert!(!out.contains("Alice"));
        assert!(!out.contains("secret_vacation"));
        assert!(!out.contains("NAS"));
        assert!(!out.contains("Family"));
        assert!(!out.contains("private"));
        assert!(!out.contains("shot."));
        assert!(out.contains("<path:"));
        assert!(out.contains(".heic"));
        assert!(out.contains("<unc:"));
        assert!(out.contains(".jpg"));
    }

    #[test]
    fn redacts_gps_coordinates_and_preserves_non_sensitive_fields() {
        let line = "item_id=42 GPSLatitude=37.7749N GPSLongitude=-122.4194 lon: 139.6917 gps: (35.6895, 139.6917) width=4000";
        let out = redact_log_text(line);
        assert!(out.contains("item_id=42"));
        assert!(out.contains("width=4000"));
        assert!(!out.contains("37.7749"));
        assert!(!out.contains("122.4194"));
        assert!(!out.contains("139.6917"));
        assert!(!out.contains("35.6895"));
        assert!(out.contains("<redacted-gps>"));
    }

    #[test]
    fn rolling_log_writer_caps_to_five_files_and_redacts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = RollingLogWriter::open(dir.path(), LOG_FILE_NAME, MAX_LOG_FILES, 128)
            .expect("open writer");

        for i in 0..20 {
            let mut g = writer.make_writer();
            writeln!(g, "event={i} path=C:\\Users\\Bob\\img_{i}.jpg lat=31.23").expect("write");
            g.flush().expect("flush");
        }

        let files: Vec<String> = fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert!(files.len() <= MAX_LOG_FILES, "got files: {files:?}");

        let recent = read_recent_logs(dir.path(), 64 * 1024).expect("read_recent_logs");
        assert!(!recent.is_empty());
        for (_, text) in recent {
            assert!(!text.contains("Bob"));
            assert!(!text.contains("img_"));
            assert!(!text.contains("31.23"));
        }
    }

    #[test]
    fn redact_gps_handles_multibyte_utf8_without_panicking() {
        for sample in ["laé", "la中文", "gp📷", "prefix laé=1.0 gp📷=2.0 中文"] {
            let _ = redact_log_text(sample);
        }
    }

    #[test]
    fn redacts_paths_with_spaces_backticks_file_uris_and_posix_homes() {
        let samples = [
            (
                r#"path="C:\Users\Alice Smith\Pictures\Vacation 2025\secret shot.heic""#,
                &["Alice", "Smith", "Vacation", "secret shot"][..],
                ".heic",
            ),
            (
                r"opening C:\Users\Alice Smith\My Photos\shot.jpg width=4000",
                &["Alice", "Smith", "My Photos", "shot."][..],
                ".jpg",
            ),
            (
                r"unc=\\NAS\Family Share\Trip 2025\img.png ok=1",
                &["NAS", "Family", "Share", "Trip 2025", "img."][..],
                ".png",
            ),
            (
                r"failed to open `C:\Users\Alice\a.jpg`",
                &["Alice", "a.jpg"][..],
                ".jpg",
            ),
            (
                "uri=file:///C:/Users/Alice/photo.webp done",
                &["Alice", "photo.webp"][..],
                ".webp",
            ),
            (
                "posix=/Users/alice/Pictures/trip.png done",
                &["alice", "Pictures", "trip.png"][..],
                ".png",
            ),
            (
                "posix=/home/bob/shots/pic.gif done",
                &["bob", "shots", "pic.gif"][..],
                ".gif",
            ),
        ];

        for (input, forbidden, expected_ext) in samples {
            let out = redact_log_text(input);
            for term in forbidden {
                assert!(!out.contains(term), "leaked `{term}` in `{out}`");
            }
            assert!(
                out.contains(expected_ext),
                "missing `{expected_ext}` in `{out}`"
            );
        }
        assert!(
            redact_log_text(r"opening C:\Users\Alice Smith\My Photos\shot.jpg width=4000")
                .contains("width=4000")
        );
    }

    #[test]
    fn redacts_extended_gps_keys_rationals_dms_and_standalone_degrees() {
        let cases = [
            "gps_latitude=37.7749 gps_longitude=-122.4194 gps_altitude=12",
            "geo_lat=1.234 exif_lon=-5.678 gps_custom_point=(9.1, 10.2)",
            "lat=Some(37.7749) coords=(35.6895, 139.6917)",
            "GPSLatitude=[37/1, 46/1, 296/10]",
            "GPSLatitude: 37/1 46/1 2960/100",
            r#"GPSLatitude: 37 deg 46' 29.6" N"#,
            "37.7749° N, 122.4194° W",
        ];
        for case in cases {
            let out = redact_log_text(case);
            assert!(
                out.contains("<redacted-gps>"),
                "did not redact `{case}` -> `{out}`"
            );
            for leaked in [
                "37.7749", "122.4194", "1.234", "5.678", "9.1", "10.2", "35.6895", "139.6917",
                "2960/100", "296/10", "29.6",
            ] {
                assert!(!out.contains(leaked), "leaked `{leaked}` in `{out}`");
            }
        }
        assert_eq!(
            redact_log_text("item_id=42 width=4000"),
            "item_id=42 width=4000"
        );
    }
}
