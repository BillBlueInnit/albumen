use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use albumen_model::ContentHash;

use crate::{ScanError, redact_path_tag};

/// Files at or below this size are hashed completely; larger files use
/// deterministic head + middle + tail sampling plus byte length (ADR 0010).
pub const FULL_HASH_THRESHOLD: u64 = 16 * 1024 * 1024;

/// Size of each sampled window (64 KiB) for files exceeding [`FULL_HASH_THRESHOLD`].
pub const SAMPLE_CHUNK_BYTES: usize = 64 * 1024;

thread_local! {
    static HASH_SCRATCH_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; SAMPLE_CHUNK_BYTES]);
}

/// Computes the two-level BLAKE3 [`ContentHash`] for a local file, reusing a
/// thread-local scratch buffer to avoid per-file heap allocation churn.
///
/// Immediately returns [`ScanError::CloudPlaceholderBlocked`] (with a redacted
/// path tag per ADR 0020) when `is_cloud_placeholder` is `true`, before touching
/// the filesystem (ADR 0007).
///
/// The `file_size` parameter is retained as a caller hint for API compatibility;
/// the opened handle's `metadata()?.len()` is authoritative when selecting full
/// versus sampled hashing.
pub fn compute_content_hash(
    path: &Path,
    file_size: u64,
    is_cloud_placeholder: bool,
) -> Result<ContentHash, ScanError> {
    if is_cloud_placeholder {
        return Err(ScanError::CloudPlaceholderBlocked(redact_path_tag(path)));
    }

    HASH_SCRATCH_BUF.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.len() != SAMPLE_CHUNK_BYTES {
            guard.resize(SAMPLE_CHUNK_BYTES, 0);
        }
        let buf: &mut [u8; SAMPLE_CHUNK_BYTES] = guard
            .as_mut_slice()
            .try_into()
            .map_err(|_| io::Error::other("hash scratch buffer length mismatch"))?;
        compute_content_hash_with_buf(path, file_size, false, buf)
    })
}

/// Computes the two-level BLAKE3 [`ContentHash`] using a caller-supplied
/// scratch buffer of [`SAMPLE_CHUNK_BYTES`] bytes.
///
/// Immediately returns [`ScanError::CloudPlaceholderBlocked`] (with a redacted
/// path tag per ADR 0020) when `is_cloud_placeholder` is `true`, before touching
/// the filesystem (ADR 0007).
///
/// The `file_size` parameter is retained as a caller hint for API compatibility;
/// the opened handle's `metadata()?.len()` is authoritative when selecting full
/// versus sampled hashing. On Windows, opens via
/// `albumen_platform_win::fs::open_local_readonly_no_recall` (supporting paths
/// longer than `MAX_PATH` and closing the scan-to-hash cloud/symlink TOCTOU
/// window, SAFE-02).
pub fn compute_content_hash_with_buf(
    path: &Path,
    _file_size: u64,
    is_cloud_placeholder: bool,
    buf: &mut [u8; SAMPLE_CHUNK_BYTES],
) -> Result<ContentHash, ScanError> {
    if is_cloud_placeholder {
        return Err(ScanError::CloudPlaceholderBlocked(redact_path_tag(path)));
    }

    let mut file = open_local(path)?;

    let actual_size = file.metadata()?.len();
    if actual_size > FULL_HASH_THRESHOLD {
        return hash_sampled_reader(&mut file, actual_size, buf);
    }

    let mut hasher = blake3::Hasher::new();
    let mut total_read = 0u64;
    loop {
        // Read at most one byte past FULL_HASH_THRESHOLD to detect concurrent
        // growth without streaming a multi-GiB file.
        let remaining_cap = (FULL_HASH_THRESHOLD + 1).saturating_sub(total_read);
        let max_to_read = (buf.len() as u64).min(remaining_cap) as usize;
        if max_to_read == 0 {
            break;
        }
        let n = file.read(&mut buf[..max_to_read])?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > FULL_HASH_THRESHOLD {
            let grown_size = file.metadata()?.len();
            if grown_size > FULL_HASH_THRESHOLD {
                return hash_sampled_reader(&mut file, grown_size, buf);
            }
            return Err(ScanError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "file grew past full-hash threshold during hashing",
            )));
        }
        hasher.update(&buf[..n]);
    }

    Ok(ContentHash(*hasher.finalize().as_bytes()))
}

/// Opens a file for reading without downloading it. On Windows this also closes the gap
/// between listing a folder and opening its files (SAFE-02).
pub fn open_local(path: &Path) -> Result<File, ScanError> {
    #[cfg(windows)]
    return match albumen_platform_win::fs::open_local_readonly_no_recall(path) {
        Ok(file) => Ok(file),
        // `open_local_readonly_no_recall` uses `io::Error::new(Unsupported, ..)`
        // (no raw OS error) when the opened handle has cloud/offline attributes.
        Err(err) if err.kind() == io::ErrorKind::Unsupported && err.raw_os_error().is_none() => {
            Err(ScanError::CloudPlaceholderBlocked(redact_path_tag(path)))
        }
        Err(err) => Err(ScanError::Io(err)),
    };
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || meta.st_flags() & 0x4000_0000 != 0 {
            return Err(ScanError::CloudPlaceholderBlocked(redact_path_tag(path)));
        }
    }
    #[cfg(not(windows))]
    Ok(File::open(path)?)
}

/// Reads a whole local file, so that hashing, metadata and decoding share one read.
/// Returns `None` if it has more than `max_len` bytes.
pub fn read_local_file(path: &Path, max_len: u64) -> Result<Option<Vec<u8>>, ScanError> {
    let file = open_local(path)?;
    let len = file.metadata()?.len();
    if len > max_len {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0).saturating_add(1));
    file.take(max_len.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max_len).then_some(bytes))
}

/// The [`compute_content_hash`] of a file with exactly these bytes.
pub fn hash_bytes(bytes: &[u8]) -> ContentHash {
    let len = bytes.len() as u64;
    if len <= FULL_HASH_THRESHOLD {
        return ContentHash(*blake3::hash(bytes).as_bytes());
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&len.to_le_bytes());
    let middle = (bytes.len() / 2).saturating_sub(SAMPLE_CHUNK_BYTES / 2);
    for start in [0, middle, bytes.len() - SAMPLE_CHUNK_BYTES] {
        hasher.update(&bytes[start..start + SAMPLE_CHUNK_BYTES]);
    }
    ContentHash(*hasher.finalize().as_bytes())
}

pub(crate) fn hash_sampled_reader<R: Read + Seek>(
    reader: &mut R,
    file_size: u64,
    buf: &mut [u8; SAMPLE_CHUNK_BYTES],
) -> Result<ContentHash, ScanError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&file_size.to_le_bytes());
    let chunk_u64 = SAMPLE_CHUNK_BYTES as u64;
    let mid_offset = (file_size / 2).saturating_sub(chunk_u64 / 2);
    let tail_offset = file_size.saturating_sub(chunk_u64);

    for offset in [0u64, mid_offset, tail_offset] {
        reader.seek(SeekFrom::Start(offset))?;
        let n = read_up_to(reader, buf)?;
        if n < buf.len() {
            return Err(ScanError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file truncated during sampled content hash",
            )));
        }
        hasher.update(&buf[..n]);
    }

    Ok(ContentHash(*hasher.finalize().as_bytes()))
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashing_in_memory_matches_hashing_the_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let threshold = usize::try_from(FULL_HASH_THRESHOLD).expect("size");
        for len in [0, 1, threshold, threshold + 1, threshold + 12_345] {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 31 / 7) as u8).collect();
            let path = tmp.path().join(len.to_string());
            std::io::Write::write_all(&mut File::create(&path).expect("create"), &bytes)
                .expect("write");
            let read = read_local_file(&path, len as u64)
                .expect("read")
                .expect("fits");
            assert_eq!(read, bytes);
            assert_eq!(
                hash_bytes(&read),
                compute_content_hash(&path, len as u64, false).expect("hash")
            );
        }
        let small = tmp.path().join("1");
        assert!(read_local_file(&small, 0).expect("read").is_none());
    }
}
