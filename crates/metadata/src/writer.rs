//! Safe, verified, atomic in-place metadata writer for JPEG, PNG, and WebP (ADR 0009).
//!
//! Direct in-file edits are strictly restricted to JPEG, PNG, and WebP. HEIF,
//! AVIF, GIF, and unknown formats are refused with
//! [`MetadataErrorCode::UnsupportedWriteFormat`] before any file is opened or
//! staged. Cloud placeholders are refused before opening disk (ADR 0007).
//!
//! When modifying an existing TIFF/EXIF block, untouched tags, sub-IFDs
//! (`InteropIFD`, `IFD1`), and camera `MakerNote` (`0x927C`) payloads stay at
//! their exact original TIFF-relative byte offsets by updating values in place
//! when they fit and appending grown values or rebuilt IFD tables at the end of
//! the TIFF payload.
//!
//! Error messages never include GPS coordinates (ADR 0020).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use albumen_model::{ImageFormat, Orientation};
use img_parts::jpeg::{Jpeg, JpegSegment, markers};
use img_parts::png::{Png, PngChunk};
use img_parts::riff::{RiffChunk, RiffContent};
use img_parts::webp::{CHUNK_XMP, WebP};
use img_parts::{Bytes, ImageEXIF};

use crate::rotate::{RotationStep, rotate_orientation};
use crate::tags::{Editability, TagDef, find_tag_by_id, find_tag_by_ifd_path};
use crate::validate::{
    GpsAxis, Rational, SignedRational, is_heif_or_avif_container, is_jpeg_container,
    is_png_container, is_safe_editable_user_comment, is_webp_container, parse_exif_datetime,
    parse_exposure_compensation, parse_exposure_time, parse_f_number, parse_focal_length,
    parse_gps_altitude, parse_gps_coord, parse_iso, parse_orientation, parse_tz_offset,
    temp_file_name_for, validate_same_directory, validate_tag_value, verify_pixel_digest,
};
use crate::{MetadataError, MetadataErrorCode, MetadataHooks, supports_in_place_write};

/// Maximum source or staged file size read into memory for atomic metadata edits (`256 MiB`).
pub const MAX_WRITE_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum JPEG EXIF TIFF payload size (`65535 - 2 - len("Exif\0\0")`).
const JPEG_MAX_EXIF_BYTES: usize = 65_535 - 2 - 6;
/// Maximum JPEG APP1 XMP segment payload size (`65535 - 2 - len(prefix)`).
const JPEG_XMP_PREFIX: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const JPEG_MAX_XMP_BYTES: usize = 65_535 - 2 - JPEG_XMP_PREFIX.len();

/// PNG chunk identifiers used for XMP embedding and pixel-bitstream hashing.
const PNG_CHUNK_IHDR: [u8; 4] = *b"IHDR";
const PNG_CHUNK_EXIF: [u8; 4] = *b"eXIf";
const PNG_CHUNK_ITXT: [u8; 4] = *b"iTXt";
const PNG_CHUNK_PLTE: [u8; 4] = *b"PLTE";
const PNG_CHUNK_TRNS: [u8; 4] = *b"tRNS";
const PNG_CHUNK_IDAT: [u8; 4] = *b"IDAT";
const PNG_XMP_KEYWORD: &[u8] = b"XML:com.adobe.xmp\0";

/// WebP chunk identifiers and `VP8X` feature flags.
const WEBP_CHUNK_VP8X: [u8; 4] = *b"VP8X";
const WEBP_CHUNK_ICCP: [u8; 4] = *b"ICCP";
const WEBP_CHUNK_EXIF: [u8; 4] = *b"EXIF";
const WEBP_CHUNK_ALPH: [u8; 4] = *b"ALPH";
const WEBP_CHUNK_ANIM: [u8; 4] = *b"ANIM";
const WEBP_CHUNK_ANMF: [u8; 4] = *b"ANMF";
const WEBP_CHUNK_VP8: [u8; 4] = *b"VP8 ";
const WEBP_CHUNK_VP8L: [u8; 4] = *b"VP8L";
const WEBP_VP8X_ICCP_FLAG: u8 = 0b0010_0000;
const WEBP_VP8X_ALPHA_FLAG: u8 = 0b0001_0000;
const WEBP_VP8X_EXIF_FLAG: u8 = 0b0000_1000;
const WEBP_VP8X_XMP_FLAG: u8 = 0b0000_0100;
const WEBP_VP8X_ANIM_FLAG: u8 = 0b0000_0010;

/// TIFF/EXIF structural constants.
const TIFF_HEADER_LEN: usize = 8;
const TIFF_MAGIC: u16 = 42;
const TIFF_ENTRY_LEN: usize = 12;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_JPEG_INTERCHANGE_FORMAT: u16 = 0x0201;
const TAG_JPEG_INTERCHANGE_FORMAT_LEN: u16 = 0x0202;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_USER_COMMENT: u16 = 0x9286;
const TAG_INTEROP_IFD: u16 = 0xA005;
const TAG_MAKER_NOTE: u16 = 0x927C;
const TAG_GPS_LATITUDE_REF: u16 = 0x0001;
const TAG_GPS_LATITUDE: u16 = 0x0002;
const TAG_GPS_LONGITUDE_REF: u16 = 0x0003;
const TAG_GPS_LONGITUDE: u16 = 0x0004;
const TAG_GPS_ALTITUDE_REF: u16 = 0x0005;
const TAG_GPS_ALTITUDE: u16 = 0x0006;

const MAX_IFD_CHAIN_LEN: usize = 16;

const TIFF_TYPE_BYTE: u16 = 1;
const TIFF_TYPE_ASCII: u16 = 2;
const TIFF_TYPE_SHORT: u16 = 3;
const TIFF_TYPE_LONG: u16 = 4;
const TIFF_TYPE_RATIONAL: u16 = 5;
const TIFF_TYPE_UNDEFINED: u16 = 7;
const TIFF_TYPE_SRATIONAL: u16 = 10;

const MAX_TEMP_CREATE_ATTEMPTS: usize = 64;
const MAX_IFD_ENTRIES: usize = 4096;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Describes a single pending tag edit (`value: None` removes the tag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataWriteRequest {
    /// Canonical IFD path (e.g. `IFD0:Orientation`, `ExifIFD:DateTimeOriginal`)
    /// or catalog tag ID (e.g. `ifd0.orientation`).
    pub ifd_path: String,
    /// New string representation, or `None` to remove the tag.
    pub value: Option<String>,
}

/// Full atomic metadata edit request for [`apply_metadata_edits`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataEditRequest {
    /// Individual tag mutations applied to EXIF IFD0 / ExifIFD / GPS IFD.
    pub edits: Vec<MetadataWriteRequest>,
    /// Optional UTF-8 XMP packet to embed (replaces existing XMP packet).
    pub xmp_packet: Option<Vec<u8>>,
    /// Must reflect the file's non-hydration status (ADR 0007).
    pub is_cloud_placeholder: bool,
}

/// Validates and applies EXIF tag edits through the 6-step verified atomic pipeline.
pub fn write_metadata_changes(
    target: &Path,
    format: ImageFormat,
    requests: &[MetadataWriteRequest],
    hooks: &dyn MetadataHooks,
) -> Result<(), MetadataError> {
    let req = MetadataEditRequest {
        edits: requests.to_vec(),
        xmp_packet: None,
        is_cloud_placeholder: false,
    };
    apply_metadata_edits(target, format, &req, hooks).map(|_| ())
}

/// Executes ADR 0009's 6-step verified atomic metadata write pipeline:
/// 1. Refuse read-only formats and cloud placeholders before opening disk.
/// 2. Read original bytes, compute [`bitstream_blake3`], and transform in memory.
/// 3. Stage bytes in a unique sibling temp file (`create_new(true)`).
/// 4. Flush with `sync_all()`.
/// 5. Re-open staged file, re-parse container, and verify identical pixel digest.
/// 6. Call `hooks.before_replace(target)` then `hooks.replace_atomic(target, staged)`.
///
/// Any failure cleans up the staging file and leaves `target` untouched.
/// Returns the verified compressed pixel-bitstream BLAKE3 digest.
pub fn apply_metadata_edits(
    target: &Path,
    format: ImageFormat,
    req: &MetadataEditRequest,
    hooks: &dyn MetadataHooks,
) -> Result<[u8; 32], MetadataError> {
    ensure_writable_format(format)?;
    if req.is_cloud_placeholder {
        return Err(MetadataError::new(
            MetadataErrorCode::CloudPlaceholderBlocked,
            "refusing to open or modify cloud placeholder file (ADR 0007)",
        ));
    }

    let validated = validate_requests(format, &req.edits)?;
    let orig_bytes = read_file_bytes(target)?;
    ensure_container_matches_format(&orig_bytes, format)?;
    let orig_digest = bitstream_blake3(&orig_bytes, format)?;
    let transformed =
        transform_container_bytes(&orig_bytes, format, &validated, req.xmp_packet.as_deref())?;

    apply_transformed_bytes_atomic(target, format, orig_digest, &transformed, hooks)
}

/// Applies validated EXIF edits and optional XMP packet injection purely in memory.
pub fn apply_metadata_edits_to_bytes(
    bytes: &[u8],
    format: ImageFormat,
    req: &MetadataEditRequest,
) -> Result<Vec<u8>, MetadataError> {
    ensure_writable_format(format)?;
    let validated = validate_requests(format, &req.edits)?;
    ensure_container_matches_format(bytes, format)?;
    transform_container_bytes(bytes, format, &validated, req.xmp_packet.as_deref())
}

/// Computes the BLAKE3 digest of compressed pixel-stream bytes for `format`.
///
/// Metadata containers (JPEG `APP0..APP15`/`COM`, PNG `eXIf`/`iTXt`/`tEXt`/`zTXt`/
/// `iCCP`, WebP `EXIF`/`XMP `/`ICCP`) are excluded so lossless metadata edits
/// preserve an identical digest.
pub fn bitstream_blake3(bytes: &[u8], format: ImageFormat) -> Result<[u8; 32], MetadataError> {
    ensure_container_matches_format(bytes, format)?;
    let mut hasher = blake3::Hasher::new();
    match format {
        ImageFormat::Jpeg => hash_jpeg_bitstream(bytes, &mut hasher)?,
        ImageFormat::Png => hash_png_bitstream(bytes, &mut hasher)?,
        ImageFormat::WebP => hash_webp_bitstream(bytes, &mut hasher)?,
        ImageFormat::Heif | ImageFormat::Avif | ImageFormat::Gif | ImageFormat::Unknown => {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsupportedWriteFormat,
                "pixel bitstream digest extraction supports JPEG, PNG, and WebP in v1",
            ));
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

fn ensure_writable_format(format: ImageFormat) -> Result<(), MetadataError> {
    if !supports_in_place_write(format) {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            "direct in-place metadata writing is restricted to JPEG, PNG, and WebP in v1",
        ));
    }
    Ok(())
}

fn ensure_container_matches_format(bytes: &[u8], format: ImageFormat) -> Result<(), MetadataError> {
    if is_heif_or_avif_container(bytes) {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            "HEIF/AVIF containers are strictly read-only in v1",
        ));
    }
    let ok = match format {
        ImageFormat::Jpeg => is_jpeg_container(bytes),
        ImageFormat::Png => is_png_container(bytes),
        ImageFormat::WebP => is_webp_container(bytes),
        _ => false,
    };
    if !ok {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "file container signature does not match expected format",
        ));
    }
    Ok(())
}

/// Rotates a writable image's EXIF `Orientation` tag by `step` in a single
/// read -> transform -> stage -> verify -> atomic replace pass.
///
/// Refuses read-only formats and cloud placeholders before opening disk.
/// Returns `(new_orientation_tag, verified_bitstream_blake3)`.
pub fn rotate_file_orientation(
    target: &Path,
    format: ImageFormat,
    step: RotationStep,
    is_cloud_placeholder: bool,
    hooks: &dyn MetadataHooks,
) -> Result<(u16, [u8; 32]), MetadataError> {
    ensure_writable_format(format)?;
    if is_cloud_placeholder {
        return Err(MetadataError::new(
            MetadataErrorCode::CloudPlaceholderBlocked,
            "refusing to open or modify cloud placeholder file (ADR 0007)",
        ));
    }

    let orig_bytes = read_file_bytes(target)?;
    ensure_container_matches_format(&orig_bytes, format)?;
    let orig_digest = bitstream_blake3(&orig_bytes, format)?;
    let current = read_container_orientation(&orig_bytes, format)?;
    let next = rotate_orientation(current, step).as_u8();

    let edits = [MetadataWriteRequest {
        ifd_path: "IFD0:Orientation".into(),
        value: Some(next.to_string()),
    }];
    let validated = validate_requests(format, &edits)?;
    let transformed = transform_container_bytes(&orig_bytes, format, &validated, None)?;
    let verified_digest =
        apply_transformed_bytes_atomic(target, format, orig_digest, &transformed, hooks)?;
    Ok((u16::from(next), verified_digest))
}

fn read_container_orientation(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<Orientation, MetadataError> {
    let raw_exif = match format {
        ImageFormat::Jpeg => Jpeg::from_bytes(Bytes::copy_from_slice(bytes))
            .map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "failed to parse JPEG container",
                )
            })?
            .exif(),
        ImageFormat::Png => Png::from_bytes(Bytes::copy_from_slice(bytes))
            .map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "failed to parse PNG container",
                )
            })?
            .exif(),
        ImageFormat::WebP => WebP::from_bytes(Bytes::copy_from_slice(bytes))
            .map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "failed to parse WebP container",
                )
            })?
            .exif(),
        _ => {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsupportedWriteFormat,
                "container format is read-only in v1",
            ));
        }
    };

    let Some(exif_bytes) = raw_exif.filter(|b| !b.is_empty()) else {
        return Ok(Orientation::IDENTITY);
    };
    let endian = parse_tiff_endian(&exif_bytes)?;
    let ifd0_off = endian.read_u32(&exif_bytes, 4)? as usize;
    if ifd0_off < TIFF_HEADER_LEN || ifd0_off >= exif_bytes.len() {
        return Err(truncated_tiff());
    }
    let ifd0 = parse_ifd(&exif_bytes, endian, ifd0_off)?;
    let raw = ifd0
        .entries
        .get(&TAG_ORIENTATION)
        .and_then(|e| extract_entry_u32(e, endian))
        .unwrap_or(1);
    let raw_u8 = u8::try_from(raw).unwrap_or(1);
    Ok(Orientation::from_exif(raw_u8))
}

fn read_file_bytes(path: &Path) -> Result<Vec<u8>, MetadataError> {
    read_file_bytes_limited(path, MAX_WRITE_FILE_BYTES)
}

fn read_file_bytes_limited(path: &Path, max_bytes: u64) -> Result<Vec<u8>, MetadataError> {
    let file = File::open(path).map_err(|err| {
        MetadataError::new(
            MetadataErrorCode::Io,
            format!("failed to open source file: {}", err.kind()),
        )
    })?;
    let limit = max_bytes.saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf).map_err(|err| {
        MetadataError::new(
            MetadataErrorCode::Io,
            format!("failed to read source file: {}", err.kind()),
        )
    })?;
    if buf.len() as u64 > max_bytes {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "file exceeds maximum writable size limit",
        ));
    }
    Ok(buf)
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_unique_staging_file(target: &Path) -> Result<(PathBuf, File), MetadataError> {
    let parent = target.parent().ok_or_else(|| {
        MetadataError::new(
            MetadataErrorCode::InvalidStagingPath,
            "target path has no parent directory",
        )
    })?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let file_name = target.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
        MetadataError::new(
            MetadataErrorCode::InvalidFileName,
            "target path must have a valid UTF-8 file name",
        )
    })?;
    let pid = u64::from(std::process::id());

    for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = (pid << 32) ^ seq;
        let temp_name = temp_file_name_for(file_name, nonce)?;
        let staged = parent.join(temp_name);
        validate_same_directory(target, &staged)?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
        {
            Ok(file) => return Ok((staged, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(MetadataError::new(
                    MetadataErrorCode::Io,
                    format!("failed to create staging file: {}", err.kind()),
                ));
            }
        }
    }

    Err(MetadataError::new(
        MetadataErrorCode::Io,
        "failed to allocate unique staging file name",
    ))
}

fn apply_transformed_bytes_atomic(
    target: &Path,
    format: ImageFormat,
    orig_digest: [u8; 32],
    transformed: &[u8],
    hooks: &dyn MetadataHooks,
) -> Result<[u8; 32], MetadataError> {
    let (staged_path, staged_file) = create_unique_staging_file(target)?;
    // Declare guard before opening/writing scope so the file handle always
    // drops before `TempFileGuard::drop` calls `remove_file` on Windows.
    let mut guard = TempFileGuard::new(staged_path.clone());

    {
        let mut file = staged_file;
        file.write_all(transformed).map_err(|err| {
            MetadataError::new(
                MetadataErrorCode::Io,
                format!("failed to write staging file: {}", err.kind()),
            )
        })?;
        file.sync_all().map_err(|err| {
            MetadataError::new(
                MetadataErrorCode::Io,
                format!("failed to sync staging file: {}", err.kind()),
            )
        })?;
    }

    // Step 4: read back from disk, re-parse container, and verify pixel digest.
    let reloaded = read_file_bytes(&staged_path)?;
    reparse_container(&reloaded, format)?;
    let new_digest = bitstream_blake3(&reloaded, format)?;
    verify_pixel_digest(orig_digest, new_digest)?;

    // Step 5: suppress self-write watcher notifications.
    hooks.before_replace(target)?;

    // Step 6: atomic replace (guard deletes temp file if replace returns Err).
    hooks.replace_atomic(target, &staged_path)?;
    guard.disarm();
    Ok(new_digest)
}

fn reparse_container(bytes: &[u8], format: ImageFormat) -> Result<(), MetadataError> {
    let raw = Bytes::copy_from_slice(bytes);
    match format {
        ImageFormat::Jpeg => Jpeg::from_bytes(raw).map(|_| ()),
        ImageFormat::Png => Png::from_bytes(raw).map(|_| ()),
        ImageFormat::WebP => WebP::from_bytes(raw).map(|_| ()),
        _ => {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsupportedWriteFormat,
                "container format is read-only in v1",
            ));
        }
    }
    .map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::PixelVerificationFailed,
            "staged container failed structural re-parse verification",
        )
    })
}

fn hash_jpeg_bitstream(bytes: &[u8], hasher: &mut blake3::Hasher) -> Result<(), MetadataError> {
    // Also verify structural parsing with img-parts.
    Jpeg::from_bytes(Bytes::copy_from_slice(bytes)).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "failed to parse JPEG container",
        )
    })?;

    if !is_jpeg_container(bytes) {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "invalid JPEG header",
        ));
    }
    hasher.update(b"JPEG");
    let mut pos = 2usize;
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos] != 0xFF {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;

        if marker == markers::EOI {
            hasher.update(&[0xFF, marker]);
            break;
        }
        if matches!(marker, markers::RST0..=markers::RST7 | markers::SOI | 0x01) {
            continue;
        }
        let len_end = pos.checked_add(2).ok_or_else(|| {
            MetadataError::new(
                MetadataErrorCode::NumericOverflow,
                "JPEG segment offset overflow",
            )
        })?;
        let Some(len_slice) = bytes.get(pos..len_end) else {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "truncated JPEG segment length",
            ));
        };
        let seg_len = u16::from_be_bytes([len_slice[0], len_slice[1]]) as usize;
        if seg_len < 2 {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "invalid JPEG segment length",
            ));
        }
        let seg_end = pos.checked_add(seg_len).ok_or_else(|| {
            MetadataError::new(
                MetadataErrorCode::NumericOverflow,
                "JPEG segment offset overflow",
            )
        })?;
        if seg_end > bytes.len() {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "truncated JPEG segment body",
            ));
        }

        if marker == markers::SOS {
            // Hash SOS header and all entropy-coded scan data through EOI verbatim.
            hasher.update(&[0xFF, marker]);
            hasher.update(&bytes[pos..]);
            break;
        }

        let is_metadata = matches!(marker, markers::APP0..=markers::APP15 | markers::COM);
        if !is_metadata {
            hasher.update(&[0xFF, marker]);
            hasher.update(&bytes[pos..seg_end]);
        }
        pos = seg_end;
    }
    Ok(())
}

fn hash_png_bitstream(bytes: &[u8], hasher: &mut blake3::Hasher) -> Result<(), MetadataError> {
    let png = Png::from_bytes(Bytes::copy_from_slice(bytes)).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "failed to parse PNG container",
        )
    })?;
    hasher.update(b"PNG");
    for chunk in png.chunks() {
        let kind = chunk.kind();
        if matches!(
            kind,
            PNG_CHUNK_IHDR | PNG_CHUNK_PLTE | PNG_CHUNK_TRNS | PNG_CHUNK_IDAT
        ) {
            hasher.update(&kind);
            hasher.update(&(chunk.contents().len() as u32).to_be_bytes());
            hasher.update(chunk.contents());
        }
    }
    Ok(())
}

fn hash_webp_bitstream(bytes: &[u8], hasher: &mut blake3::Hasher) -> Result<(), MetadataError> {
    let webp = WebP::from_bytes(Bytes::copy_from_slice(bytes)).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "failed to parse WebP container",
        )
    })?;
    hasher.update(b"WEBP");
    for chunk in webp.chunks() {
        let id = chunk.id();
        let Some(data) = chunk.content().data() else {
            continue;
        };
        // Exclude `VP8X` because adding `EXIF`/`XMP ` promotes simple VP8/VP8L
        // containers into extended VP8X form; pixel dimensions live inside the
        // hashed bitstream chunks themselves.
        if matches!(
            id,
            WEBP_CHUNK_ALPH | WEBP_CHUNK_ANIM | WEBP_CHUNK_ANMF | WEBP_CHUNK_VP8 | WEBP_CHUNK_VP8L
        ) {
            hasher.update(&id);
            hasher.update(&(data.len() as u32).to_le_bytes());
            hasher.update(data);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetIfd {
    Ifd0,
    ExifIfd,
    Gps,
}

#[derive(Debug, Clone)]
struct ValidatedEdit {
    tag: &'static TagDef,
    target_ifd: TargetIfd,
    tag_id: u16,
    value: Option<String>,
}

fn validate_requests(
    format: ImageFormat,
    requests: &[MetadataWriteRequest],
) -> Result<Vec<ValidatedEdit>, MetadataError> {
    let mut out = Vec::with_capacity(requests.len());
    for req in requests {
        let tag = find_tag_by_ifd_path(&req.ifd_path)
            .or_else(|| find_tag_by_id(&req.ifd_path))
            .ok_or_else(|| {
                MetadataError::new(MetadataErrorCode::UnknownTag, "unknown metadata tag")
            })?;
        if tag.editability != Editability::ReadWrite {
            return Err(MetadataError::new(
                MetadataErrorCode::ReadOnlyTag,
                format!("tag `{}` is read-only", tag.id),
            ));
        }
        if !tag.writable_formats.supports(format) {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsupportedWriteFormat,
                format!("tag `{}` is not writable for this format", tag.id),
            ));
        }
        if let Some(ref val) = req.value {
            validate_tag_value(tag, val)?;
        }
        let (target_ifd, tag_id) = exif_target_for_tag(tag)?;
        out.push(ValidatedEdit {
            tag,
            target_ifd,
            tag_id,
            value: req.value.clone(),
        });
    }
    Ok(out)
}

fn exif_target_for_tag(tag: &TagDef) -> Result<(TargetIfd, u16), MetadataError> {
    if matches!(
        tag.id,
        "exif.lens_info" | "gps.time_stamp" | "gps.processing_method"
    ) {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            format!(
                "tag `{}` requires a dedicated typed EXIF encoder; use XMP/sidecar",
                tag.id
            ),
        ));
    }
    let Some(exif_tag_id) = tag.exif_tag_id else {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            format!(
                "tag `{}` has no direct EXIF IFD mapping; use XMP packet injection",
                tag.id
            ),
        ));
    };
    let target_ifd = if tag.ifd_path.starts_with("IFD0:") {
        TargetIfd::Ifd0
    } else if tag.ifd_path.starts_with("ExifIFD:") {
        TargetIfd::ExifIfd
    } else if tag.ifd_path.starts_with("GPS:") {
        TargetIfd::Gps
    } else {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            format!(
                "tag `{}` is not stored in IFD0/ExifIFD/GPS; use XMP packet injection",
                tag.id
            ),
        ));
    };
    Ok((target_ifd, exif_tag_id))
}

fn validate_xmp_packet(xmp_packet: Option<&[u8]>) -> Result<(), MetadataError> {
    let Some(xmp) = xmp_packet else {
        return Ok(());
    };
    if xmp.is_empty() {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "XMP packet cannot be empty",
        ));
    }
    if xmp.len() > crate::xmp::MAX_XMP_BYTES {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "XMP packet exceeds maximum allowed size",
        ));
    }
    crate::xmp::parse_xmp_packet(xmp)?;
    Ok(())
}

fn transform_container_bytes(
    bytes: &[u8],
    format: ImageFormat,
    edits: &[ValidatedEdit],
    xmp_packet: Option<&[u8]>,
) -> Result<Vec<u8>, MetadataError> {
    validate_xmp_packet(xmp_packet)?;
    match format {
        ImageFormat::Jpeg => transform_jpeg(bytes, edits, xmp_packet),
        ImageFormat::Png => transform_png(bytes, edits, xmp_packet),
        ImageFormat::WebP => transform_webp(bytes, edits, xmp_packet),
        _ => Err(MetadataError::new(
            MetadataErrorCode::UnsupportedWriteFormat,
            "container format is read-only in v1",
        )),
    }
}

fn transform_jpeg(
    bytes: &[u8],
    edits: &[ValidatedEdit],
    xmp_packet: Option<&[u8]>,
) -> Result<Vec<u8>, MetadataError> {
    let mut jpeg = Jpeg::from_bytes(Bytes::copy_from_slice(bytes)).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "failed to parse JPEG container",
        )
    })?;

    if !edits.is_empty() {
        let orig_exif = jpeg.exif();
        let new_exif = apply_tiff_edits(orig_exif.as_deref(), edits)?;
        if new_exif.len() > JPEG_MAX_EXIF_BYTES {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsafePayload,
                "updated EXIF segment exceeds JPEG APP1 size limit",
            ));
        }
        jpeg.set_exif(Some(Bytes::from(new_exif)));
    }

    if let Some(xmp) = xmp_packet {
        if xmp.len() > JPEG_MAX_XMP_BYTES {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsafePayload,
                "XMP packet exceeds JPEG APP1 size limit",
            ));
        }
        jpeg.segments_mut().retain(|seg| {
            !(seg.marker() == markers::APP1 && seg.contents().starts_with(JPEG_XMP_PREFIX))
        });
        let mut content = Vec::with_capacity(JPEG_XMP_PREFIX.len() + xmp.len());
        content.extend_from_slice(JPEG_XMP_PREFIX);
        content.extend_from_slice(xmp);
        let seg = JpegSegment::new_with_contents(markers::APP1, Bytes::from(content));
        let insert_pos = jpeg_xmp_insert_pos(jpeg.segments());
        jpeg.segments_mut().insert(insert_pos, seg);
    }

    Ok(jpeg.encoder().bytes().to_vec())
}

fn jpeg_xmp_insert_pos(segments: &[JpegSegment]) -> usize {
    let limit = segments
        .iter()
        .position(|s| {
            matches!(
                s.marker(),
                markers::SOF0..=markers::SOF3
                    | markers::SOF5..=markers::SOF7
                    | markers::SOF9..=markers::SOF11
                    | markers::SOF13..=markers::SOF15
                    | markers::SOS
            )
        })
        .unwrap_or(segments.len());

    // Place right after APP0/APP1 segments, strictly before SOF/SOS.
    let mut pos = 0;
    for (idx, seg) in segments[..limit].iter().enumerate() {
        if matches!(seg.marker(), markers::APP0 | markers::APP1) {
            pos = idx + 1;
        }
    }
    pos.min(limit)
}

fn transform_png(
    bytes: &[u8],
    edits: &[ValidatedEdit],
    xmp_packet: Option<&[u8]>,
) -> Result<Vec<u8>, MetadataError> {
    let mut png = Png::from_bytes(Bytes::copy_from_slice(bytes)).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "failed to parse PNG container",
        )
    })?;

    if !edits.is_empty() {
        let orig_exif = png.exif();
        let new_exif = apply_tiff_edits(orig_exif.as_deref(), edits)?;
        png.set_exif(Some(Bytes::from(new_exif)));
    }

    if let Some(xmp) = xmp_packet {
        png.chunks_mut()
            .retain(|c| !(c.kind() == PNG_CHUNK_ITXT && c.contents().starts_with(PNG_XMP_KEYWORD)));
        let mut payload = Vec::with_capacity(PNG_XMP_KEYWORD.len() + 4 + xmp.len());
        payload.extend_from_slice(PNG_XMP_KEYWORD);
        payload.extend_from_slice(&[0, 0, 0, 0]); // uncompressed, empty lang tag & translated keyword
        payload.extend_from_slice(xmp);
        let chunk = PngChunk::new(PNG_CHUNK_ITXT, Bytes::from(payload));
        let insert_pos = png
            .chunks()
            .iter()
            .position(|c| c.kind() == PNG_CHUNK_EXIF)
            .map(|p| p + 1)
            .or_else(|| {
                png.chunks()
                    .iter()
                    .position(|c| c.kind() == PNG_CHUNK_IHDR)
                    .map(|p| p + 1)
            })
            .unwrap_or(0);
        png.chunks_mut().insert(insert_pos, chunk);
    }

    Ok(png.encoder().bytes().to_vec())
}

fn transform_webp(
    bytes: &[u8],
    edits: &[ValidatedEdit],
    xmp_packet: Option<&[u8]>,
) -> Result<Vec<u8>, MetadataError> {
    let mut webp = WebP::from_bytes(Bytes::copy_from_slice(bytes)).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "failed to parse WebP container",
        )
    })?;

    if !edits.is_empty() {
        let orig_exif = webp.exif();
        let new_exif = apply_tiff_edits(orig_exif.as_deref(), edits)?;
        webp.set_exif(Some(Bytes::from(new_exif)));
    }

    if let Some(xmp) = xmp_packet {
        webp.remove_chunks_by_id(CHUNK_XMP);
        webp.chunks_mut().push(RiffChunk::new(
            CHUNK_XMP,
            RiffContent::Data(Bytes::copy_from_slice(xmp)),
        ));
        ensure_webp_vp8x_xmp_flag(&mut webp);
    }

    Ok(webp.encoder().bytes().to_vec())
}

fn ensure_webp_vp8x_xmp_flag(webp: &mut WebP) {
    let mut flags = WEBP_VP8X_XMP_FLAG;
    if webp.has_chunk(WEBP_CHUNK_ICCP) {
        flags |= WEBP_VP8X_ICCP_FLAG;
    }
    let vp8l_has_alpha = webp
        .chunk_by_id(WEBP_CHUNK_VP8L)
        .and_then(|c| c.content().data())
        .is_some_and(
            |data| matches!(data.get(..5), Some(&[0x2F, _, _, _, last]) if (last & 0x10) != 0),
        );
    if webp.has_chunk(WEBP_CHUNK_ALPH) || vp8l_has_alpha {
        flags |= WEBP_VP8X_ALPHA_FLAG;
    }
    if webp.has_chunk(WEBP_CHUNK_EXIF) {
        flags |= WEBP_VP8X_EXIF_FLAG;
    }
    if webp.has_chunk(WEBP_CHUNK_ANIM) || webp.has_chunk(WEBP_CHUNK_ANMF) {
        flags |= WEBP_VP8X_ANIM_FLAG;
    }

    if let Some(vp8x) = webp
        .chunks_mut()
        .iter_mut()
        .find(|chunk| chunk.id() == WEBP_CHUNK_VP8X)
    {
        if let RiffContent::Data(data) = vp8x.content_mut()
            && !data.is_empty()
        {
            let mut updated = data.to_vec();
            updated[0] |= flags;
            *data = Bytes::from(updated);
        }
        return;
    }

    let Some((width, height)) = webp.dimensions() else {
        return;
    };
    if width == 0 || height == 0 {
        return;
    }
    let w = width - 1;
    let h = height - 1;
    let mut vp8x_data = [0u8; 10];
    vp8x_data[0] = flags;
    vp8x_data[4..7].copy_from_slice(&w.to_le_bytes()[0..3]);
    vp8x_data[7..10].copy_from_slice(&h.to_le_bytes()[0..3]);
    webp.chunks_mut().insert(
        0,
        RiffChunk::new(
            WEBP_CHUNK_VP8X,
            RiffContent::Data(Bytes::copy_from_slice(&vp8x_data)),
        ),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn read_u16(self, buf: &[u8], off: usize) -> Result<u16, MetadataError> {
        let end = off.checked_add(2).ok_or_else(truncated_tiff)?;
        let s = buf.get(off..end).ok_or_else(truncated_tiff)?;
        Ok(match self {
            Self::Little => u16::from_le_bytes([s[0], s[1]]),
            Self::Big => u16::from_be_bytes([s[0], s[1]]),
        })
    }

    fn read_u32(self, buf: &[u8], off: usize) -> Result<u32, MetadataError> {
        let end = off.checked_add(4).ok_or_else(truncated_tiff)?;
        let s = buf.get(off..end).ok_or_else(truncated_tiff)?;
        Ok(match self {
            Self::Little => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            Self::Big => u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
        })
    }

    fn write_u16(self, dst: &mut [u8], off: usize, val: u16) {
        let bytes = match self {
            Self::Little => val.to_le_bytes(),
            Self::Big => val.to_be_bytes(),
        };
        dst[off..off + 2].copy_from_slice(&bytes);
    }

    fn write_u32(self, dst: &mut [u8], off: usize, val: u32) {
        let bytes = match self {
            Self::Little => val.to_le_bytes(),
            Self::Big => val.to_be_bytes(),
        };
        dst[off..off + 4].copy_from_slice(&bytes);
    }

    fn push_u16(self, dst: &mut Vec<u8>, val: u16) {
        match self {
            Self::Little => dst.extend_from_slice(&val.to_le_bytes()),
            Self::Big => dst.extend_from_slice(&val.to_be_bytes()),
        }
    }

    fn push_u32(self, dst: &mut Vec<u8>, val: u32) {
        match self {
            Self::Little => dst.extend_from_slice(&val.to_le_bytes()),
            Self::Big => dst.extend_from_slice(&val.to_be_bytes()),
        }
    }

    fn push_i32(self, dst: &mut Vec<u8>, val: i32) {
        match self {
            Self::Little => dst.extend_from_slice(&val.to_le_bytes()),
            Self::Big => dst.extend_from_slice(&val.to_be_bytes()),
        }
    }
}

fn truncated_tiff() -> MetadataError {
    MetadataError::new(
        MetadataErrorCode::InvalidValue,
        "truncated or corrupt TIFF/EXIF header",
    )
}

#[derive(Debug, Clone, Copy)]
struct RawIfdEntry {
    tag: u16,
    field_type: u16,
    count: u32,
    val_or_off: [u8; 4],
    /// Offset of this 12-byte entry within `buf`, if already persisted.
    entry_file_off: Option<usize>,
}

#[derive(Debug, Clone)]
struct ParsedIfd {
    table_offset: usize,
    table_end: usize,
    entries: BTreeMap<u16, RawIfdEntry>,
    next_ifd_offset: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProtectedSpan {
    owner: Option<(IfdKind, u16)>,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IfdKind {
    Ifd0,
    ExifIfd,
    Gps,
    Interop,
    Extra(usize),
}

fn spans_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn register_ifd_table_span(
    table_spans: &mut Vec<(usize, usize)>,
    start: usize,
    end: usize,
) -> Result<(), MetadataError> {
    if start < TIFF_HEADER_LEN || end <= start {
        return Err(truncated_tiff());
    }
    if table_spans
        .iter()
        .any(|&(s, e)| spans_overlap(start, end, s, e))
    {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "overlapping or cyclic TIFF IFD tables detected",
        ));
    }
    table_spans.push((start, end));
    Ok(())
}

fn collect_ifd_spans(
    buf_len: usize,
    endian: Endian,
    kind: IfdKind,
    ifd: &ParsedIfd,
    spans: &mut Vec<ProtectedSpan>,
) {
    // Protect the entire IFD table itself.
    spans.push(ProtectedSpan {
        owner: None,
        start: ifd.table_offset,
        end: ifd.table_end,
    });

    // Protect every valid out-of-line entry payload so aliased slots, MakerNote,
    // InteropIFD, and IFD1 data are never overwritten by a sibling edit.
    for entry in ifd.entries.values() {
        let Some(elem_len) = tiff_type_byte_len(entry.field_type) else {
            continue;
        };
        let Some(byte_len) = (entry.count as usize).checked_mul(elem_len) else {
            continue;
        };
        if byte_len <= 4 {
            continue;
        }
        let Ok(raw_off) = endian.read_u32(&entry.val_or_off, 0) else {
            continue;
        };
        let start = raw_off as usize;
        let Some(end) = start.checked_add(byte_len) else {
            continue;
        };
        if end > buf_len {
            continue;
        }
        let owner = if entry.tag == TAG_MAKER_NOTE {
            None
        } else {
            Some((kind, entry.tag))
        };
        spans.push(ProtectedSpan { owner, start, end });
    }

    // Protect IFD1 embedded JPEG thumbnail blob if present.
    if let (Some(off_entry), Some(len_entry)) = (
        ifd.entries.get(&TAG_JPEG_INTERCHANGE_FORMAT),
        ifd.entries.get(&TAG_JPEG_INTERCHANGE_FORMAT_LEN),
    ) && let (Some(thumb_off), Some(thumb_len)) = (
        extract_entry_u32(off_entry, endian),
        extract_entry_u32(len_entry, endian),
    ) {
        let start = thumb_off as usize;
        if let Some(end) = start.checked_add(thumb_len as usize)
            && end <= buf_len
        {
            spans.push(ProtectedSpan {
                owner: None,
                start,
                end,
            });
        }
    }
}

fn slot_is_safe_to_reuse(
    protected: &[ProtectedSpan],
    owner: (IfdKind, u16),
    start: usize,
    end: usize,
    buf_len: usize,
) -> bool {
    if start < TIFF_HEADER_LEN || end <= start || end > buf_len {
        return false;
    }
    !protected
        .iter()
        .any(|span| span.owner != Some(owner) && spans_overlap(start, end, span.start, span.end))
}

fn tiff_type_byte_len(field_type: u16) -> Option<usize> {
    match field_type {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 => Some(4),
        5 | 10 | 12 => Some(8),
        _ => None,
    }
}

fn parse_ifd(buf: &[u8], endian: Endian, table_offset: usize) -> Result<ParsedIfd, MetadataError> {
    let count = usize::from(endian.read_u16(buf, table_offset)?);
    if count > MAX_IFD_ENTRIES {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "TIFF IFD entry count exceeds safety limit",
        ));
    }
    let entries_start = table_offset.checked_add(2).ok_or_else(truncated_tiff)?;
    let entries_len = count
        .checked_mul(TIFF_ENTRY_LEN)
        .ok_or_else(truncated_tiff)?;
    let next_off_pos = entries_start
        .checked_add(entries_len)
        .ok_or_else(truncated_tiff)?;
    let next_ifd_offset = endian.read_u32(buf, next_off_pos)?;
    let table_end = next_off_pos.checked_add(4).ok_or_else(truncated_tiff)?;

    let mut entries = BTreeMap::new();
    for i in 0..count {
        let entry_off = entries_start + i * TIFF_ENTRY_LEN;
        let tag = endian.read_u16(buf, entry_off)?;
        let field_type = endian.read_u16(buf, entry_off + 2)?;
        let val_count = endian.read_u32(buf, entry_off + 4)?;
        let mut val_or_off = [0u8; 4];
        val_or_off.copy_from_slice(&buf[entry_off + 8..entry_off + 12]);
        entries.insert(
            tag,
            RawIfdEntry {
                tag,
                field_type,
                count: val_count,
                val_or_off,
                entry_file_off: Some(entry_off),
            },
        );
    }

    Ok(ParsedIfd {
        table_offset,
        table_end,
        entries,
        next_ifd_offset,
    })
}

fn extract_entry_u32(entry: &RawIfdEntry, endian: Endian) -> Option<u32> {
    if entry.count != 1 {
        return None;
    }
    match entry.field_type {
        TIFF_TYPE_LONG => endian.read_u32(&entry.val_or_off, 0).ok(),
        TIFF_TYPE_SHORT => endian.read_u16(&entry.val_or_off, 0).ok().map(u32::from),
        _ => None,
    }
}

fn check_existing_user_comment_safe(
    buf: &[u8],
    endian: Endian,
    exif_ifd: &ParsedIfd,
) -> Result<(), MetadataError> {
    let Some(entry) = exif_ifd.entries.get(&TAG_USER_COMMENT) else {
        return Ok(());
    };
    let Some(elem_len) = tiff_type_byte_len(entry.field_type) else {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "existing UserComment has unknown TIFF type",
        ));
    };
    let byte_len = (entry.count as usize)
        .checked_mul(elem_len)
        .ok_or_else(truncated_tiff)?;
    if byte_len == 0 {
        return Ok(());
    }
    let payload: &[u8] = if byte_len <= 4 {
        &entry.val_or_off[..byte_len]
    } else {
        let payload_off = endian.read_u32(&entry.val_or_off, 0)? as usize;
        let payload_end = payload_off
            .checked_add(byte_len)
            .ok_or_else(truncated_tiff)?;
        buf.get(payload_off..payload_end)
            .ok_or_else(truncated_tiff)?
    };
    if payload.len() < 8 {
        return Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "existing UserComment is truncated or has invalid header",
        ));
    }
    let body = &payload[8..];
    let text = if payload.starts_with(b"ASCII\0\0\0") {
        let trimmed = match body.iter().rposition(|&b| b != 0) {
            Some(last) => &body[..=last],
            None => &[],
        };
        if trimmed.contains(&0) {
            return Err(MetadataError::new(
                MetadataErrorCode::UnsafePayload,
                "existing ASCII UserComment contains interior NUL bytes",
            ));
        }
        std::str::from_utf8(trimmed).ok().map(str::to_owned)
    } else if payload.starts_with(b"UNICODE\0") {
        decode_utf16(body, endian).and_then(|s| {
            let trimmed = s.trim_end_matches('\0');
            if trimmed.contains('\0') {
                None
            } else {
                Some(trimmed.to_owned())
            }
        })
    } else if payload[..8] == [0u8; 8] && body.iter().all(|&b| b == 0) {
        Some(String::new())
    } else {
        None
    };

    match text {
        Some(s) if is_safe_editable_user_comment(&s) => Ok(()),
        _ => Err(MetadataError::new(
            MetadataErrorCode::UnsafePayload,
            "existing UserComment is unsafe to overwrite",
        )),
    }
}

fn decode_utf16(bytes: &[u8], endian: Endian) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| match endian {
            Endian::Little => u16::from_le_bytes(pair),
            Endian::Big => u16::from_be_bytes(pair),
        })
        .collect();
    String::from_utf16(&units).ok()
}

struct EncodedField {
    field_type: u16,
    count: u32,
    bytes: Vec<u8>,
}

enum FieldOp {
    Set(u16, EncodedField),
    Remove(u16),
}

fn apply_tiff_edits(
    orig_exif: Option<&[u8]>,
    edits: &[ValidatedEdit],
) -> Result<Vec<u8>, MetadataError> {
    let (mut buf, endian) = match orig_exif {
        Some(raw) if !raw.is_empty() => {
            let endian = parse_tiff_endian(raw)?;
            let ifd0_off = endian.read_u32(raw, 4)? as usize;
            if ifd0_off < 8 || ifd0_off >= raw.len() {
                return Err(truncated_tiff());
            }
            (raw.to_vec(), endian)
        }
        _ => {
            let mut empty = Vec::with_capacity(64);
            empty.extend_from_slice(b"II\x2A\0");
            empty.extend_from_slice(&8u32.to_le_bytes());
            empty.extend_from_slice(&0u16.to_le_bytes()); // IFD0 entry count = 0
            empty.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
            (empty, Endian::Little)
        }
    };

    let ifd0_off = endian.read_u32(&buf, 4)? as usize;
    let mut table_spans: Vec<(usize, usize)> = Vec::new();
    let mut protected: Vec<ProtectedSpan> = vec![ProtectedSpan {
        owner: None,
        start: 0,
        end: TIFF_HEADER_LEN,
    }];

    let mut ifd0 = parse_ifd(&buf, endian, ifd0_off)?;
    register_ifd_table_span(&mut table_spans, ifd0.table_offset, ifd0.table_end)?;
    collect_ifd_spans(buf.len(), endian, IfdKind::Ifd0, &ifd0, &mut protected);

    let mut exif_ifd = match ifd0
        .entries
        .get(&TAG_EXIF_IFD)
        .and_then(|e| extract_entry_u32(e, endian))
    {
        Some(off) if off > 0 => {
            let table = parse_ifd(&buf, endian, off as usize)?;
            register_ifd_table_span(&mut table_spans, table.table_offset, table.table_end)?;
            collect_ifd_spans(buf.len(), endian, IfdKind::ExifIfd, &table, &mut protected);
            Some(table)
        }
        _ => None,
    };
    if let Some(ref exif_table) = exif_ifd
        && let Some(interop_off) = exif_table
            .entries
            .get(&TAG_INTEROP_IFD)
            .and_then(|e| extract_entry_u32(e, endian))
        && interop_off > 0
        && let Ok(interop_table) = parse_ifd(&buf, endian, interop_off as usize)
    {
        register_ifd_table_span(
            &mut table_spans,
            interop_table.table_offset,
            interop_table.table_end,
        )?;
        collect_ifd_spans(
            buf.len(),
            endian,
            IfdKind::Interop,
            &interop_table,
            &mut protected,
        );
    }

    let mut gps_ifd = match ifd0
        .entries
        .get(&TAG_GPS_IFD)
        .and_then(|e| extract_entry_u32(e, endian))
    {
        Some(off) if off > 0 => {
            let table = parse_ifd(&buf, endian, off as usize)?;
            register_ifd_table_span(&mut table_spans, table.table_offset, table.table_end)?;
            collect_ifd_spans(buf.len(), endian, IfdKind::Gps, &table, &mut protected);
            Some(table)
        }
        _ => None,
    };

    // Walk IFD1+ chain to detect cycles/overlaps and protect thumbnail/sibling spans.
    let mut next_off = ifd0.next_ifd_offset;
    let mut chain_idx = 0usize;
    while next_off != 0 {
        if chain_idx >= MAX_IFD_CHAIN_LEN {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "TIFF IFD chain exceeds safety limit",
            ));
        }
        let table = parse_ifd(&buf, endian, next_off as usize)?;
        register_ifd_table_span(&mut table_spans, table.table_offset, table.table_end)?;
        collect_ifd_spans(
            buf.len(),
            endian,
            IfdKind::Extra(chain_idx),
            &table,
            &mut protected,
        );
        next_off = table.next_ifd_offset;
        chain_idx += 1;
    }

    let mut ifd0_ops: Vec<FieldOp> = Vec::new();
    let mut exif_ops: Vec<FieldOp> = Vec::new();
    let mut gps_ops: Vec<FieldOp> = Vec::new();

    for edit in edits {
        if edit.tag_id == TAG_USER_COMMENT
            && let Some(ref existing_exif) = exif_ifd
        {
            check_existing_user_comment_safe(&buf, endian, existing_exif)?;
        }

        let target_ops = match edit.target_ifd {
            TargetIfd::Ifd0 => &mut ifd0_ops,
            TargetIfd::ExifIfd => &mut exif_ops,
            TargetIfd::Gps => &mut gps_ops,
        };

        let Some(ref raw_val) = edit.value else {
            target_ops.push(FieldOp::Remove(edit.tag_id));
            if edit.target_ifd == TargetIfd::Gps {
                match edit.tag_id {
                    TAG_GPS_LATITUDE => target_ops.push(FieldOp::Remove(TAG_GPS_LATITUDE_REF)),
                    TAG_GPS_LONGITUDE => target_ops.push(FieldOp::Remove(TAG_GPS_LONGITUDE_REF)),
                    TAG_GPS_ALTITUDE => target_ops.push(FieldOp::Remove(TAG_GPS_ALTITUDE_REF)),
                    _ => {}
                }
            }
            continue;
        };

        encode_edit_ops(edit, raw_val, endian, target_ops)?;
    }

    let mut ifd0_struct_changed = false;

    if !exif_ops.is_empty() {
        let has_sets = exif_ops.iter().any(|op| matches!(op, FieldOp::Set(..)));
        let had_exif = exif_ifd.is_some();
        let mut table = exif_ifd.take().unwrap_or(ParsedIfd {
            table_offset: 0,
            table_end: 0,
            entries: BTreeMap::new(),
            next_ifd_offset: 0,
        });
        let struct_changed = apply_ops_to_ifd(
            &mut buf,
            endian,
            IfdKind::ExifIfd,
            &mut table,
            exif_ops,
            &mut protected,
        )?;
        if struct_changed && (has_sets || had_exif) {
            let new_off = append_ifd_table(&mut buf, endian, &table)?;
            if let Some(ptr_entry) = ifd0.entries.get_mut(&TAG_EXIF_IFD) {
                patch_sub_ifd_pointer(&mut buf, endian, ptr_entry, new_off);
            } else {
                let mut val = [0u8; 4];
                endian.write_u32(&mut val, 0, new_off);
                ifd0.entries.insert(
                    TAG_EXIF_IFD,
                    RawIfdEntry {
                        tag: TAG_EXIF_IFD,
                        field_type: TIFF_TYPE_LONG,
                        count: 1,
                        val_or_off: val,
                        entry_file_off: None,
                    },
                );
                ifd0_struct_changed = true;
            }
        }
    }

    if !gps_ops.is_empty() {
        let has_sets = gps_ops.iter().any(|op| matches!(op, FieldOp::Set(..)));
        let had_gps = gps_ifd.is_some();
        let mut table = gps_ifd.take().unwrap_or(ParsedIfd {
            table_offset: 0,
            table_end: 0,
            entries: BTreeMap::new(),
            next_ifd_offset: 0,
        });
        let struct_changed = apply_ops_to_ifd(
            &mut buf,
            endian,
            IfdKind::Gps,
            &mut table,
            gps_ops,
            &mut protected,
        )?;
        if struct_changed && (has_sets || had_gps) {
            let new_off = append_ifd_table(&mut buf, endian, &table)?;
            if let Some(ptr_entry) = ifd0.entries.get_mut(&TAG_GPS_IFD) {
                patch_sub_ifd_pointer(&mut buf, endian, ptr_entry, new_off);
            } else {
                let mut val = [0u8; 4];
                endian.write_u32(&mut val, 0, new_off);
                ifd0.entries.insert(
                    TAG_GPS_IFD,
                    RawIfdEntry {
                        tag: TAG_GPS_IFD,
                        field_type: TIFF_TYPE_LONG,
                        count: 1,
                        val_or_off: val,
                        entry_file_off: None,
                    },
                );
                ifd0_struct_changed = true;
            }
        }
    }

    if !ifd0_ops.is_empty() {
        ifd0_struct_changed |= apply_ops_to_ifd(
            &mut buf,
            endian,
            IfdKind::Ifd0,
            &mut ifd0,
            ifd0_ops,
            &mut protected,
        )?;
    }

    if ifd0_struct_changed {
        let new_ifd0_off = append_ifd_table(&mut buf, endian, &ifd0)?;
        endian.write_u32(&mut buf, 4, new_ifd0_off);
    }

    Ok(buf)
}

fn patch_sub_ifd_pointer(
    buf: &mut [u8],
    endian: Endian,
    ptr_entry: &mut RawIfdEntry,
    new_off: u32,
) {
    let mut val = [0u8; 4];
    endian.write_u32(&mut val, 0, new_off);
    ptr_entry.field_type = TIFF_TYPE_LONG;
    ptr_entry.count = 1;
    ptr_entry.val_or_off = val;
    if let Some(entry_off) = ptr_entry.entry_file_off {
        endian.write_u16(buf, entry_off + 2, TIFF_TYPE_LONG);
        endian.write_u32(buf, entry_off + 4, 1);
        buf[entry_off + 8..entry_off + 12].copy_from_slice(&val);
    }
}

fn parse_tiff_endian(raw: &[u8]) -> Result<Endian, MetadataError> {
    if raw.len() < 8 {
        return Err(truncated_tiff());
    }
    let endian = match &raw[0..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return Err(truncated_tiff()),
    };
    let magic = endian.read_u16(raw, 2)?;
    if magic != TIFF_MAGIC {
        return Err(truncated_tiff());
    }
    Ok(endian)
}

/// Applies field updates in place whenever an entry already exists and fits in
/// its previous inline/out-of-line slot, otherwise appends grown payloads and
/// signals the caller to emit a new sorted IFD table without moving unrelated
/// offsets (preserving `MakerNote`, `InteropIFD`, and `IFD1` byte-for-byte).
fn apply_ops_to_ifd(
    buf: &mut Vec<u8>,
    endian: Endian,
    ifd_kind: IfdKind,
    ifd: &mut ParsedIfd,
    ops: Vec<FieldOp>,
    protected: &mut Vec<ProtectedSpan>,
) -> Result<bool, MetadataError> {
    let mut struct_changed = ifd.table_offset == 0;

    for op in ops {
        match op {
            FieldOp::Remove(tag) => {
                if ifd.entries.remove(&tag).is_some() {
                    struct_changed = true;
                }
            }
            FieldOp::Set(tag, encoded) => {
                let new_val_or_off = write_field_value(
                    buf,
                    endian,
                    (ifd_kind, tag),
                    ifd.entries.get(&tag),
                    &encoded,
                    protected,
                )?;
                if let Some(existing) = ifd.entries.get_mut(&tag) {
                    existing.field_type = encoded.field_type;
                    existing.count = encoded.count;
                    existing.val_or_off = new_val_or_off;
                    if let Some(entry_off) = existing.entry_file_off
                        && !struct_changed
                    {
                        endian.write_u16(buf, entry_off, tag);
                        endian.write_u16(buf, entry_off + 2, encoded.field_type);
                        endian.write_u32(buf, entry_off + 4, encoded.count);
                        buf[entry_off + 8..entry_off + 12].copy_from_slice(&new_val_or_off);
                    } else {
                        struct_changed = true;
                    }
                } else {
                    ifd.entries.insert(
                        tag,
                        RawIfdEntry {
                            tag,
                            field_type: encoded.field_type,
                            count: encoded.count,
                            val_or_off: new_val_or_off,
                            entry_file_off: None,
                        },
                    );
                    struct_changed = true;
                }
            }
        }
    }

    Ok(struct_changed)
}

fn write_field_value(
    buf: &mut Vec<u8>,
    endian: Endian,
    owner: (IfdKind, u16),
    existing: Option<&RawIfdEntry>,
    encoded: &EncodedField,
    protected: &mut Vec<ProtectedSpan>,
) -> Result<[u8; 4], MetadataError> {
    if encoded.bytes.len() <= 4 {
        let mut inline = [0u8; 4];
        inline[..encoded.bytes.len()].copy_from_slice(&encoded.bytes);
        return Ok(inline);
    }

    // Reuse existing out-of-line allocation ONLY when it starts past the TIFF
    // header, fits completely, and is disjoint from every protected/sibling span.
    if let Some(prev) = existing
        && let Some(prev_elem_len) = tiff_type_byte_len(prev.field_type)
        && let Some(prev_byte_len) = (prev.count as usize).checked_mul(prev_elem_len)
        && prev_byte_len > 4
        && encoded.bytes.len() <= prev_byte_len
        && let Ok(prev_off) = endian.read_u32(&prev.val_or_off, 0)
    {
        let start = prev_off as usize;
        if let Some(end) = start.checked_add(prev_byte_len)
            && slot_is_safe_to_reuse(protected, owner, start, end, buf.len())
            && let Some(slot) = buf.get_mut(start..end)
        {
            slot[..encoded.bytes.len()].copy_from_slice(&encoded.bytes);
            slot[encoded.bytes.len()..].fill(0);
            let mut out = [0u8; 4];
            endian.write_u32(&mut out, 0, prev_off);
            return Ok(out);
        }
    }

    align_even(buf);
    let offset = u32::try_from(buf.len()).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::NumericOverflow,
            "TIFF payload exceeds 4 GiB offset limit",
        )
    })?;
    let start = buf.len();
    buf.extend_from_slice(&encoded.bytes);
    let end = buf.len();
    align_even(buf);
    protected.push(ProtectedSpan {
        owner: Some(owner),
        start,
        end,
    });

    let mut out = [0u8; 4];
    endian.write_u32(&mut out, 0, offset);
    Ok(out)
}

fn append_ifd_table(
    buf: &mut Vec<u8>,
    endian: Endian,
    ifd: &ParsedIfd,
) -> Result<u32, MetadataError> {
    align_even(buf);
    let offset = u32::try_from(buf.len()).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::NumericOverflow,
            "TIFF IFD table offset exceeds u32",
        )
    })?;
    let entry_count = u16::try_from(ifd.entries.len()).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::NumericOverflow,
            "TIFF IFD entry count exceeds u16",
        )
    })?;
    endian.push_u16(buf, entry_count);
    for entry in ifd.entries.values() {
        endian.push_u16(buf, entry.tag);
        endian.push_u16(buf, entry.field_type);
        endian.push_u32(buf, entry.count);
        buf.extend_from_slice(&entry.val_or_off);
    }
    endian.push_u32(buf, ifd.next_ifd_offset);
    Ok(offset)
}

fn align_even(buf: &mut Vec<u8>) {
    if !buf.len().is_multiple_of(2) {
        buf.push(0);
    }
}

fn encode_edit_ops(
    edit: &ValidatedEdit,
    raw: &str,
    endian: Endian,
    ops: &mut Vec<FieldOp>,
) -> Result<(), MetadataError> {
    let trimmed = raw.trim();
    match edit.tag.id {
        "ifd0.orientation" => {
            let v = u16::from(parse_orientation(trimmed)?);
            ops.push(FieldOp::Set(edit.tag_id, encode_short(endian, v)));
        }
        "exif.date_time_original" | "exif.create_date" | "ifd0.modify_date" => {
            let dt = parse_exif_datetime(trimmed)?;
            ops.push(FieldOp::Set(edit.tag_id, encode_ascii(&dt.format_exif())));
        }
        "exif.offset_time_original" | "exif.offset_time_digitized" | "exif.offset_time" => {
            let tz = parse_tz_offset(trimmed)?;
            ops.push(FieldOp::Set(edit.tag_id, encode_ascii(&tz.format_exif())));
        }
        "exif.exposure_time" => {
            let r = parse_exposure_time(trimmed)?;
            ops.push(FieldOp::Set(edit.tag_id, encode_rational(endian, r)));
        }
        "exif.f_number" | "exif.max_aperture_value" => {
            let r = parse_f_number(trimmed)?;
            ops.push(FieldOp::Set(edit.tag_id, encode_rational(endian, r)));
        }
        "exif.focal_length" => {
            let r = parse_focal_length(trimmed)?;
            ops.push(FieldOp::Set(edit.tag_id, encode_rational(endian, r)));
        }
        "exif.focal_length_35mm" => {
            let v = trimmed.parse::<u16>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected u16 focal length in 35mm equivalent",
                )
            })?;
            ops.push(FieldOp::Set(edit.tag_id, encode_short(endian, v)));
        }
        "exif.iso" => {
            let v = parse_iso(trimmed)? as u16;
            ops.push(FieldOp::Set(edit.tag_id, encode_short(endian, v)));
        }
        "exif.recommended_exposure_index" => {
            let v = trimmed.parse::<u32>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected u32 recommended exposure index",
                )
            })?;
            ops.push(FieldOp::Set(edit.tag_id, encode_long(endian, v)));
        }
        "exif.exposure_compensation" => {
            let sr = parse_exposure_compensation(trimmed)?;
            ops.push(FieldOp::Set(edit.tag_id, encode_srational(endian, sr)));
        }
        "exif.user_comment" => {
            ops.push(FieldOp::Set(edit.tag_id, encode_user_comment(endian, raw)));
        }
        "gps.latitude" => {
            let coord = parse_gps_coord(trimmed, GpsAxis::Latitude)?;
            let dms = coord.to_dms();
            let ref_str = if dms.is_negative { "S" } else { "N" };
            ops.push(FieldOp::Set(TAG_GPS_LATITUDE_REF, encode_ascii(ref_str)));
            ops.push(FieldOp::Set(
                TAG_GPS_LATITUDE,
                encode_gps_dms_rationals(endian, dms.degrees, dms.minutes, dms.seconds),
            ));
        }
        "gps.longitude" => {
            let coord = parse_gps_coord(trimmed, GpsAxis::Longitude)?;
            let dms = coord.to_dms();
            let ref_str = if dms.is_negative { "W" } else { "E" };
            ops.push(FieldOp::Set(TAG_GPS_LONGITUDE_REF, encode_ascii(ref_str)));
            ops.push(FieldOp::Set(
                TAG_GPS_LONGITUDE,
                encode_gps_dms_rationals(endian, dms.degrees, dms.minutes, dms.seconds),
            ));
        }
        "gps.altitude" => {
            let meters = parse_gps_altitude(trimmed)?;
            let below = u8::from(meters < 0.0);
            let scaled = (meters.abs() * 100.0).round() as u32;
            let rational = Rational {
                num: scaled,
                den: 100,
            }
            .reduced();
            ops.push(FieldOp::Set(
                TAG_GPS_ALTITUDE_REF,
                EncodedField {
                    field_type: TIFF_TYPE_BYTE,
                    count: 1,
                    bytes: vec![below],
                },
            ));
            ops.push(FieldOp::Set(
                TAG_GPS_ALTITUDE,
                encode_rational(endian, rational),
            ));
        }
        "gps.altitude_ref" => {
            let v = trimmed.parse::<u8>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected 0 or 1 for GPS altitude ref",
                )
            })?;
            ops.push(FieldOp::Set(
                TAG_GPS_ALTITUDE_REF,
                EncodedField {
                    field_type: TIFF_TYPE_BYTE,
                    count: 1,
                    bytes: vec![v],
                },
            ));
        }
        _ => match edit.tag.value_kind {
            crate::tags::ValueKind::Text
            | crate::tags::ValueKind::DateTime
            | crate::tags::ValueKind::Offset => {
                ops.push(FieldOp::Set(edit.tag_id, encode_ascii(raw)));
            }
            crate::tags::ValueKind::U16 | crate::tags::ValueKind::Enum => {
                let v = trimmed.parse::<u16>().map_err(|_| {
                    MetadataError::new(
                        MetadataErrorCode::InvalidValue,
                        "expected unsigned 16-bit integer",
                    )
                })?;
                ops.push(FieldOp::Set(edit.tag_id, encode_short(endian, v)));
            }
            crate::tags::ValueKind::U32 => {
                let v = trimmed.parse::<u32>().map_err(|_| {
                    MetadataError::new(
                        MetadataErrorCode::InvalidValue,
                        "expected unsigned 32-bit integer",
                    )
                })?;
                ops.push(FieldOp::Set(edit.tag_id, encode_long(endian, v)));
            }
            crate::tags::ValueKind::Rational => {
                let r = parse_positive_ratio(trimmed)?;
                ops.push(FieldOp::Set(edit.tag_id, encode_rational(endian, r)));
            }
            crate::tags::ValueKind::F64 => {
                let f = trimmed.parse::<f64>().map_err(|_| {
                    MetadataError::new(MetadataErrorCode::InvalidValue, "expected finite number")
                })?;
                if !f.is_finite() || f < 0.0 {
                    return Err(MetadataError::new(
                        MetadataErrorCode::OutOfRange,
                        "expected non-negative finite number",
                    ));
                }
                let scaled = (f * 1000.0).round();
                if scaled > f64::from(u32::MAX) {
                    return Err(MetadataError::new(
                        MetadataErrorCode::NumericOverflow,
                        "value exceeds unsigned rational range",
                    ));
                }
                let r = Rational {
                    num: scaled as u32,
                    den: 1000,
                }
                .reduced();
                ops.push(FieldOp::Set(edit.tag_id, encode_rational(endian, r)));
            }
            _ => {
                return Err(MetadataError::new(
                    MetadataErrorCode::UnsupportedWriteFormat,
                    format!(
                        "tag `{}` encoding is not supported in EXIF writer",
                        edit.tag.id
                    ),
                ));
            }
        },
    }
    Ok(())
}

fn parse_positive_ratio(s: &str) -> Result<Rational, MetadataError> {
    if let Some((n, d)) = s.split_once('/') {
        let num = n.trim().parse::<u32>().map_err(|_| {
            MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "invalid rational numerator",
            )
        })?;
        let den = d.trim().parse::<u32>().map_err(|_| {
            MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "invalid rational denominator",
            )
        })?;
        return Ok(Rational::new(num, den)?.reduced());
    }
    let val = s.parse::<f64>().map_err(|_| {
        MetadataError::new(MetadataErrorCode::InvalidValue, "invalid rational number")
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(MetadataError::new(
            MetadataErrorCode::OutOfRange,
            "unsigned rational must be non-negative and finite",
        ));
    }
    let scaled = (val * 10_000.0).round();
    if scaled > f64::from(u32::MAX) {
        return Err(MetadataError::new(
            MetadataErrorCode::NumericOverflow,
            "rational exceeds u32 range",
        ));
    }
    Ok(Rational {
        num: scaled as u32,
        den: 10_000,
    }
    .reduced())
}

fn encode_ascii(s: &str) -> EncodedField {
    let mut bytes = Vec::with_capacity(s.len() + 1);
    bytes.extend_from_slice(s.as_bytes());
    bytes.push(0);
    EncodedField {
        field_type: TIFF_TYPE_ASCII,
        count: bytes.len() as u32,
        bytes,
    }
}

fn encode_short(endian: Endian, value: u16) -> EncodedField {
    let mut bytes = Vec::with_capacity(2);
    endian.push_u16(&mut bytes, value);
    EncodedField {
        field_type: TIFF_TYPE_SHORT,
        count: 1,
        bytes,
    }
}

fn encode_long(endian: Endian, value: u32) -> EncodedField {
    let mut bytes = Vec::with_capacity(4);
    endian.push_u32(&mut bytes, value);
    EncodedField {
        field_type: TIFF_TYPE_LONG,
        count: 1,
        bytes,
    }
}

fn encode_rational(endian: Endian, value: Rational) -> EncodedField {
    let mut bytes = Vec::with_capacity(8);
    endian.push_u32(&mut bytes, value.num);
    endian.push_u32(&mut bytes, value.den);
    EncodedField {
        field_type: TIFF_TYPE_RATIONAL,
        count: 1,
        bytes,
    }
}

fn encode_srational(endian: Endian, value: SignedRational) -> EncodedField {
    let mut bytes = Vec::with_capacity(8);
    endian.push_i32(&mut bytes, value.num);
    endian.push_u32(&mut bytes, value.den);
    EncodedField {
        field_type: TIFF_TYPE_SRATIONAL,
        count: 1,
        bytes,
    }
}

fn encode_gps_dms_rationals(
    endian: Endian,
    degrees: u32,
    minutes: u32,
    seconds: Rational,
) -> EncodedField {
    let mut bytes = Vec::with_capacity(24);
    endian.push_u32(&mut bytes, degrees);
    endian.push_u32(&mut bytes, 1);
    endian.push_u32(&mut bytes, minutes);
    endian.push_u32(&mut bytes, 1);
    endian.push_u32(&mut bytes, seconds.num);
    endian.push_u32(&mut bytes, seconds.den);
    EncodedField {
        field_type: TIFF_TYPE_RATIONAL,
        count: 3,
        bytes,
    }
}

fn encode_user_comment(endian: Endian, value: &str) -> EncodedField {
    let mut bytes = Vec::with_capacity(8 + value.len() * 2);
    if value.is_ascii() {
        bytes.extend_from_slice(b"ASCII\0\0\0");
        bytes.extend_from_slice(value.as_bytes());
    } else {
        bytes.extend_from_slice(b"UNICODE\0");
        for unit in value.encode_utf16() {
            endian.push_u16(&mut bytes, unit);
        }
    }
    EncodedField {
        field_type: TIFF_TYPE_UNDEFINED,
        count: bytes.len() as u32,
        bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Cursor;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "albumen-meta-writer-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fixture(path: &Path, bytes: &[u8]) {
        let mut f = File::create(path).expect("create fixture");
        f.write_all(bytes).expect("write fixture");
        f.flush().expect("flush fixture");
    }

    struct RecordingHooks {
        before_called: Cell<bool>,
        replace_called: Cell<bool>,
    }

    impl RecordingHooks {
        fn new() -> Self {
            Self {
                before_called: Cell::new(false),
                replace_called: Cell::new(false),
            }
        }
    }

    impl MetadataHooks for RecordingHooks {
        fn before_replace(&self, _target: &Path) -> Result<(), MetadataError> {
            self.before_called.set(true);
            Ok(())
        }

        fn replace_atomic(&self, target: &Path, staged: &Path) -> Result<(), MetadataError> {
            self.replace_called.set(true);
            fs::rename(staged, target).map_err(|err| {
                MetadataError::new(
                    MetadataErrorCode::Io,
                    format!("rename failed: {}", err.kind()),
                )
            })
        }
    }

    fn make_synthetic_jpeg_with_app12_and_app13(makernote: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, 0xD8]); // SOI

        // APP0 JFIF
        let jfif = b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0";
        push_jpeg_seg(&mut out, markers::APP0, jfif);

        // Optional APP1 EXIF with a MakerNote payload whose offset must stay invariant.
        if let Some(note) = makernote {
            let mut tiff = Vec::new();
            tiff.extend_from_slice(b"II\x2A\0");
            tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 @ 8
            // IFD0: 2 entries (Orientation=1, ExifIFD) -> 2 + 24 + 4 = 30 bytes -> ExifIFD @ 38
            tiff.extend_from_slice(&2u16.to_le_bytes());
            push_ifd_entry_le(&mut tiff, 0x0112, TIFF_TYPE_SHORT, 1, &1u16.to_le_bytes());
            push_ifd_entry_le(
                &mut tiff,
                TAG_EXIF_IFD,
                TIFF_TYPE_LONG,
                1,
                &38u32.to_le_bytes(),
            );
            tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
            // ExifIFD @ 38: 1 entry (MakerNote 0x927C) -> 2 + 12 + 4 = 18 bytes -> MakerNote @ 56
            assert_eq!(tiff.len(), 38);
            tiff.extend_from_slice(&1u16.to_le_bytes());
            push_ifd_entry_le(
                &mut tiff,
                0x927C,
                TIFF_TYPE_UNDEFINED,
                note.len() as u32,
                &56u32.to_le_bytes(),
            );
            tiff.extend_from_slice(&0u32.to_le_bytes());
            assert_eq!(tiff.len(), 56);
            tiff.extend_from_slice(note);

            let mut app1 = Vec::from(&b"Exif\0\0"[..]);
            app1.extend_from_slice(&tiff);
            push_jpeg_seg(&mut out, markers::APP1, &app1);
        }

        // Unknown APP12 and APP13 segments that must survive byte-for-byte.
        push_jpeg_seg(&mut out, markers::APP12, b"CUSTOM-APP12-DATA\x01\x02\x03");
        push_jpeg_seg(&mut out, markers::APP13, b"Photoshop 3.0\08BIM-KEEP");

        // Minimal SOF0 (1x1 grayscale) + SOS + dummy entropy + EOI.
        push_jpeg_seg(&mut out, markers::SOF0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]);
        push_jpeg_seg(&mut out, markers::SOS, &[1, 1, 0, 0, 63, 0]);
        out.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0xFF, 0xD9]);
        out
    }

    fn push_jpeg_seg(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
        out.push(0xFF);
        out.push(marker);
        let len = (payload.len() + 2) as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
    }

    fn push_ifd_entry_le(out: &mut Vec<u8>, tag: u16, ty: u16, count: u32, val: &[u8]) {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&ty.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        let mut padded = [0u8; 4];
        padded[..val.len()].copy_from_slice(val);
        out.extend_from_slice(&padded);
    }

    fn make_minimal_png() -> Vec<u8> {
        let ihdr = [
            0, 0, 0, 1, // width 1
            0, 0, 0, 1, // height 1
            8, 2, 0, 0, 0, // 8-bit RGB
        ];
        let idat = [
            0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD,
            0x8D, 0xB0,
        ];
        let mut builder = Vec::new();
        builder.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        push_png_chunk(&mut builder, b"IHDR", &ihdr);
        push_png_chunk(&mut builder, b"IDAT", &idat);
        push_png_chunk(&mut builder, b"IEND", &[]);
        builder
    }

    fn png_crc32(kind: &[u8; 4], data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in kind.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&png_crc32(kind, data).to_be_bytes());
    }

    fn make_minimal_webp_vp8l() -> Vec<u8> {
        // Minimal 1x1 VP8L chunk payload (signature 0x2f + packed 14-bit w-1=0, h-1=0).
        let vp8l = [0x2F, 0x00, 0x00, 0x00, 0x00, 0xAA, 0xBB, 0xCC];
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        let riff_size = (4 + 8 + vp8l.len()) as u32;
        webp.extend_from_slice(&riff_size.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8L");
        webp.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
        webp.extend_from_slice(&vp8l);
        webp
    }

    #[test]
    fn jpeg_round_trip_preserves_unknown_segments_makernote_offset_and_bitstream() {
        let dir = TestDir::new("jpeg");
        let path = dir.path().join("photo.jpg");
        let makernote = b"SONY-MAKERNOTE-INTERNAL-BYTES-012345";
        let orig = make_synthetic_jpeg_with_app12_and_app13(Some(makernote));
        write_fixture(&path, &orig);

        let before_digest = bitstream_blake3(&orig, ImageFormat::Jpeg).expect("orig digest");
        let hooks = RecordingHooks::new();
        let req = MetadataEditRequest {
            edits: vec![
                MetadataWriteRequest {
                    ifd_path: "IFD0:Orientation".into(),
                    value: Some("6".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "ExifIFD:DateTimeOriginal".into(),
                    value: Some("2026:05:01 14:30:00".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "IFD0:Artist".into(),
                    value: Some("Albumen Tester".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "IFD0:Make".into(),
                    value: Some("SONY".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "IFD0:Model".into(),
                    value: Some("ILCE-7M4".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "GPS:GPSLatitude".into(),
                    value: Some("31.2304 N".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "GPS:GPSLongitude".into(),
                    value: Some("121.4737 E".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "GPS:GPSAltitude".into(),
                    value: Some("12.5".into()),
                },
            ],
            xmp_packet: Some(
                b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/></x:xmpmeta>"
                    .to_vec(),
            ),
            is_cloud_placeholder: false,
        };

        let after_digest =
            apply_metadata_edits(&path, ImageFormat::Jpeg, &req, &hooks).expect("apply edits");
        assert_eq!(after_digest, before_digest);
        assert!(hooks.before_called.get());
        assert!(hooks.replace_called.get());

        // Zero leftover temp files.
        let entries: Vec<_> = fs::read_dir(dir.path()).expect("read_dir").collect();
        assert_eq!(entries.len(), 1);

        let updated = fs::read(&path).expect("read updated");
        assert_eq!(
            bitstream_blake3(&updated, ImageFormat::Jpeg).expect("new digest"),
            before_digest
        );

        let jpeg = Jpeg::from_bytes(Bytes::copy_from_slice(&updated)).expect("parse jpeg");
        assert_eq!(
            jpeg.segment_by_marker(markers::APP12)
                .expect("APP12")
                .contents()
                .as_ref(),
            b"CUSTOM-APP12-DATA\x01\x02\x03"
        );
        assert_eq!(
            jpeg.segment_by_marker(markers::APP13)
                .expect("APP13")
                .contents()
                .as_ref(),
            b"Photoshop 3.0\08BIM-KEEP"
        );
        assert!(jpeg.segments().iter().any(|s| {
            s.marker() == markers::APP1
                && s.contents().starts_with(JPEG_XMP_PREFIX)
                && s.contents().ends_with(
                    b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/></x:xmpmeta>",
                )
        }));

        // MakerNote stayed at exact offset 56 byte-for-byte.
        let raw_exif = jpeg.exif().expect("exif");
        assert_eq!(&raw_exif[56..56 + makernote.len()], makernote);

        // Re-read with kamadak-exif to verify TIFF validity & updated values.
        let exif = exif::Reader::new()
            .read_raw(raw_exif.to_vec())
            .expect("kamadak-exif parse");
        assert_eq!(
            exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(6)
        );
        assert_eq!(
            exif.get_field(exif::Tag::Make, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"SONY\"".into())
        );
        assert_eq!(
            exif.get_field(exif::Tag::Model, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"ILCE-7M4\"".into())
        );
        assert_eq!(
            exif.get_field(exif::Tag::Artist, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"Albumen Tester\"".into())
        );
        assert_eq!(
            exif.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("2026-05-01 14:30:00".into())
        );
        assert!(
            exif.get_field(exif::Tag::GPSLatitude, exif::In::PRIMARY)
                .is_some()
        );
        assert!(
            exif.get_field(exif::Tag::GPSLongitude, exif::In::PRIMARY)
                .is_some()
        );
        assert!(
            exif.get_field(exif::Tag::GPSAltitude, exif::In::PRIMARY)
                .is_some()
        );
    }

    #[test]
    fn png_and_webp_round_trips_preserve_pixel_bitstream_digests() {
        let dir = TestDir::new("png-webp");

        // PNG
        let png_path = dir.path().join("sample.png");
        let orig_png = make_minimal_png();
        write_fixture(&png_path, &orig_png);
        let png_digest_before = bitstream_blake3(&orig_png, ImageFormat::Png).expect("png digest");
        let hooks = RecordingHooks::new();
        let png_req = MetadataEditRequest {
            edits: vec![
                MetadataWriteRequest {
                    ifd_path: "IFD0:Make".into(),
                    value: Some("FUJIFILM".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "ExifIFD:ExposureTime".into(),
                    value: Some("1/250".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "ExifIFD:ISO".into(),
                    value: Some("400".into()),
                },
            ],
            xmp_packet: Some(
                b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/></x:xmpmeta>"
                    .to_vec(),
            ),
            is_cloud_placeholder: false,
        };
        let png_digest_after =
            apply_metadata_edits(&png_path, ImageFormat::Png, &png_req, &hooks).expect("png edit");
        assert_eq!(png_digest_after, png_digest_before);

        let updated_png = fs::read(&png_path).expect("read png");
        let parsed_png = Png::from_bytes(Bytes::copy_from_slice(&updated_png)).expect("parse png");
        let exif = exif::Reader::new()
            .read_raw(parsed_png.exif().expect("png exif").to_vec())
            .expect("parse png exif");
        assert_eq!(
            exif.get_field(exif::Tag::Make, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"FUJIFILM\"".into())
        );
        assert!(
            parsed_png.chunks().iter().any(|c| {
                c.kind() == PNG_CHUNK_ITXT && c.contents().starts_with(PNG_XMP_KEYWORD)
            })
        );

        // WebP
        let webp_path = dir.path().join("sample.webp");
        let orig_webp = make_minimal_webp_vp8l();
        write_fixture(&webp_path, &orig_webp);
        let webp_digest_before =
            bitstream_blake3(&orig_webp, ImageFormat::WebP).expect("webp digest");
        let webp_hooks = RecordingHooks::new();
        let webp_req = MetadataEditRequest {
            edits: vec![MetadataWriteRequest {
                ifd_path: "IFD0:Copyright".into(),
                value: Some("CC BY 4.0".into()),
            }],
            xmp_packet: Some(
                b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"/></x:xmpmeta>"
                    .to_vec(),
            ),
            is_cloud_placeholder: false,
        };
        let webp_digest_after =
            apply_metadata_edits(&webp_path, ImageFormat::WebP, &webp_req, &webp_hooks)
                .expect("webp edit");
        assert_eq!(webp_digest_after, webp_digest_before);

        let updated_webp = fs::read(&webp_path).expect("read webp");
        let parsed_webp =
            WebP::from_bytes(Bytes::copy_from_slice(&updated_webp)).expect("parse webp");
        assert!(parsed_webp.has_chunk(CHUNK_XMP));
        let webp_exif = exif::Reader::new()
            .read_raw(parsed_webp.exif().expect("webp exif").to_vec())
            .expect("parse webp exif");
        assert_eq!(
            webp_exif
                .get_field(exif::Tag::Copyright, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"CC BY 4.0\"".into())
        );

        // Read back through Cursor too to satisfy compiler sanity.
        let _ = exif::Reader::new().read_from_container(&mut Cursor::new(updated_png));
    }

    #[test]
    fn heif_avif_gif_and_cloud_placeholders_are_refused_without_staging() {
        let dir = TestDir::new("refused");
        let hooks = RecordingHooks::new();

        for (name, fmt) in [
            ("photo.heic", ImageFormat::Heif),
            ("photo.avif", ImageFormat::Avif),
            ("anim.gif", ImageFormat::Gif),
            ("mystery.bin", ImageFormat::Unknown),
        ] {
            let path = dir.path().join(name);
            let err = write_metadata_changes(&path, fmt, &[], &hooks)
                .expect_err("format must be refused");
            assert_eq!(err.code(), MetadataErrorCode::UnsupportedWriteFormat);
        }

        let cloud_path = dir.path().join("cloud.jpg");
        let cloud_req = MetadataEditRequest {
            edits: vec![],
            xmp_packet: None,
            is_cloud_placeholder: true,
        };
        let err = apply_metadata_edits(&cloud_path, ImageFormat::Jpeg, &cloud_req, &hooks)
            .expect_err("cloud placeholder must be refused");
        assert_eq!(err.code(), MetadataErrorCode::CloudPlaceholderBlocked);
        assert!(!hooks.before_called.get());
        assert!(!hooks.replace_called.get());
        assert_eq!(fs::read_dir(dir.path()).expect("read_dir").count(), 0);
    }

    #[test]
    fn pixel_digest_mismatch_cleans_up_temp_and_leaves_target_untouched() {
        let dir = TestDir::new("mismatch");
        let path = dir.path().join("guard.jpg");
        let orig = make_synthetic_jpeg_with_app12_and_app13(None);
        write_fixture(&path, &orig);
        let orig_digest = bitstream_blake3(&orig, ImageFormat::Jpeg).expect("orig digest");

        // Flip one entropy byte right before EOI.
        let mut corrupted = orig.clone();
        let last_entropy = corrupted.len() - 3;
        corrupted[last_entropy] ^= 0xFF;

        let hooks = RecordingHooks::new();
        let err = apply_transformed_bytes_atomic(
            &path,
            ImageFormat::Jpeg,
            orig_digest,
            &corrupted,
            &hooks,
        )
        .expect_err("corrupted bitstream must fail verification");
        assert_eq!(err.code(), MetadataErrorCode::PixelVerificationFailed);
        assert!(!hooks.before_called.get());
        assert!(!hooks.replace_called.get());

        // Only original file remains; content is byte-identical.
        let entries: Vec<_> = fs::read_dir(dir.path()).expect("read_dir").collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(fs::read(&path).expect("read target"), orig);
    }

    #[test]
    fn gps_validation_errors_never_leak_coordinates() {
        let dir = TestDir::new("gps");
        let path = dir.path().join("gps.jpg");
        let orig = make_synthetic_jpeg_with_app12_and_app13(None);
        write_fixture(&path, &orig);

        let hooks = RecordingHooks::new();
        let req = MetadataEditRequest {
            edits: vec![MetadataWriteRequest {
                ifd_path: "GPS:GPSLatitude".into(),
                value: Some("99.123456 N".into()),
            }],
            xmp_packet: None,
            is_cloud_placeholder: false,
        };
        let err = apply_metadata_edits(&path, ImageFormat::Jpeg, &req, &hooks)
            .expect_err("out of range lat");
        assert!(!err.message().contains("99.123456"));
    }

    #[test]
    fn aliased_and_makernote_overlapping_tiff_slots_append_instead_of_clobbering() {
        // Build TIFF where DateTimeOriginal (0x9003) and CreateDate (0x9004) alias the exact
        // same 20-byte timestamp slot at offset 56, and Artist (0x013B) overlaps MakerNote.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2A\0");
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 @ 8
        // IFD0: 2 entries (Artist=0x013B, ExifIFD=0x8769) -> 30 bytes -> ExifIFD @ 38
        tiff.extend_from_slice(&2u16.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff,
            0x013B,
            TIFF_TYPE_ASCII,
            12,
            &100u32.to_le_bytes(),
        );
        push_ifd_entry_le(
            &mut tiff,
            TAG_EXIF_IFD,
            TIFF_TYPE_LONG,
            1,
            &38u32.to_le_bytes(),
        );
        tiff.extend_from_slice(&0u32.to_le_bytes());
        // ExifIFD @ 38: 3 entries (DateTimeOriginal, CreateDate, MakerNote) -> 2 + 36 + 4 = 42 -> @ 80
        assert_eq!(tiff.len(), 38);
        tiff.extend_from_slice(&3u16.to_le_bytes());
        push_ifd_entry_le(&mut tiff, 0x9003, TIFF_TYPE_ASCII, 20, &80u32.to_le_bytes());
        push_ifd_entry_le(&mut tiff, 0x9004, TIFF_TYPE_ASCII, 20, &80u32.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff,
            TAG_MAKER_NOTE,
            TIFF_TYPE_UNDEFINED,
            12,
            &100u32.to_le_bytes(),
        );
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), 80);
        tiff.extend_from_slice(b"2020:01:02 03:04:05\0");
        assert_eq!(tiff.len(), 100);
        let note = b"MAKERNOTE123";
        tiff.extend_from_slice(note);

        let edits = validate_requests(
            ImageFormat::Jpeg,
            &[
                MetadataWriteRequest {
                    ifd_path: "ExifIFD:DateTimeOriginal".into(),
                    value: Some("2026:07:08 09:10:11".into()),
                },
                MetadataWriteRequest {
                    ifd_path: "IFD0:Artist".into(),
                    value: Some("NewArtist".into()),
                },
            ],
        )
        .expect("validate");
        let updated = apply_tiff_edits(Some(&tiff), &edits).expect("apply");
        // Both MakerNote and original aliased CreateDate slot remain untouched!
        assert_eq!(&updated[80..100], b"2020:01:02 03:04:05\0");
        assert_eq!(&updated[100..112], note);

        let parsed = exif::Reader::new().read_raw(updated).expect("re-parse");
        assert_eq!(
            parsed
                .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("2026-07-08 09:10:11".into())
        );
        assert_eq!(
            parsed
                .get_field(exif::Tag::DateTimeDigitized, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("2020-01-02 03:04:05".into())
        );
        assert_eq!(
            parsed
                .get_field(exif::Tag::Artist, exif::In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("\"NewArtist\"".into())
        );
    }

    #[test]
    fn bounded_read_rejects_oversized_files() {
        let dir = TestDir::new("cap");
        let path = dir.path().join("big.bin");
        write_fixture(&path, &[0u8; 65]);
        assert_eq!(read_file_bytes_limited(&path, 65).expect("exact").len(), 65);
        let err = read_file_bytes_limited(&path, 64).expect_err("over cap");
        assert_eq!(err.code(), MetadataErrorCode::UnsafePayload);
    }

    #[test]
    fn existing_user_comment_rejects_interior_nul_and_short_header() {
        // Short 6-byte UserComment payload.
        let mut tiff_short = Vec::new();
        tiff_short.extend_from_slice(b"II\x2A\0");
        tiff_short.extend_from_slice(&8u32.to_le_bytes());
        tiff_short.extend_from_slice(&1u16.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff_short,
            TAG_EXIF_IFD,
            TIFF_TYPE_LONG,
            1,
            &26u32.to_le_bytes(),
        );
        tiff_short.extend_from_slice(&0u32.to_le_bytes());
        tiff_short.extend_from_slice(&1u16.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff_short,
            TAG_USER_COMMENT,
            TIFF_TYPE_UNDEFINED,
            6,
            &44u32.to_le_bytes(),
        );
        tiff_short.extend_from_slice(&0u32.to_le_bytes());
        tiff_short.extend_from_slice(b"ASCII\0");

        let edits = validate_requests(
            ImageFormat::Jpeg,
            &[MetadataWriteRequest {
                ifd_path: "ExifIFD:UserComment".into(),
                value: Some("Safe note".into()),
            }],
        )
        .expect("validate");
        assert_eq!(
            apply_tiff_edits(Some(&tiff_short), &edits)
                .expect_err("short header")
                .code(),
            MetadataErrorCode::UnsafePayload
        );

        // ASCII UserComment with interior NUL hiding JSON.
        let mut tiff_nul = Vec::new();
        tiff_nul.extend_from_slice(b"II\x2A\0");
        tiff_nul.extend_from_slice(&8u32.to_le_bytes());
        tiff_nul.extend_from_slice(&1u16.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff_nul,
            TAG_EXIF_IFD,
            TIFF_TYPE_LONG,
            1,
            &26u32.to_le_bytes(),
        );
        tiff_nul.extend_from_slice(&0u32.to_le_bytes());
        let body = b"ASCII\0\0\0ok\0{\"k\":1}";
        tiff_nul.extend_from_slice(&1u16.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff_nul,
            TAG_USER_COMMENT,
            TIFF_TYPE_UNDEFINED,
            body.len() as u32,
            &44u32.to_le_bytes(),
        );
        tiff_nul.extend_from_slice(&0u32.to_le_bytes());
        tiff_nul.extend_from_slice(body);
        assert_eq!(
            apply_tiff_edits(Some(&tiff_nul), &edits)
                .expect_err("interior NUL")
                .code(),
            MetadataErrorCode::UnsafePayload
        );
    }

    #[test]
    fn tiff_rejects_cyclic_ifd_and_upgrades_short_sub_ifd_pointer() {
        // Cyclic IFD0 -> IFD1 -> IFD0.
        let mut cyclic = Vec::new();
        cyclic.extend_from_slice(b"II\x2A\0");
        cyclic.extend_from_slice(&8u32.to_le_bytes());
        cyclic.extend_from_slice(&0u16.to_le_bytes());
        cyclic.extend_from_slice(&8u32.to_le_bytes());
        assert_eq!(
            apply_tiff_edits(Some(&cyclic), &[])
                .expect_err("cycle")
                .code(),
            MetadataErrorCode::InvalidValue
        );

        // ExifIFD pointer encoded as SHORT (type 3) relocated past EOF must become LONG (type 4).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2A\0");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        push_ifd_entry_le(
            &mut tiff,
            TAG_EXIF_IFD,
            TIFF_TYPE_SHORT,
            1,
            &26u16.to_le_bytes(),
        );
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), 26);
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let edits = validate_requests(
            ImageFormat::Jpeg,
            &[MetadataWriteRequest {
                ifd_path: "ExifIFD:ISO".into(),
                value: Some("200".into()),
            }],
        )
        .expect("validate");
        let updated = apply_tiff_edits(Some(&tiff), &edits).expect("upgrade pointer");
        // Entry 0 of IFD0 starts at offset 10; field_type is at 12..14.
        let ptr_type = u16::from_le_bytes([updated[12], updated[13]]);
        assert_eq!(ptr_type, TIFF_TYPE_LONG);
        let parsed = exif::Reader::new().read_raw(updated).expect("re-parse");
        assert_eq!(
            parsed
                .get_field(exif::Tag::PhotographicSensitivity, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(200)
        );
    }

    #[test]
    fn xmp_validation_refuses_empty_and_malformed_and_unsupported_typed_exif_tags() {
        let orig = make_synthetic_jpeg_with_app12_and_app13(None);
        for bad_xmp in [&b""[..], &b"<unclosed"[..]] {
            let req = MetadataEditRequest {
                edits: vec![],
                xmp_packet: Some(bad_xmp.to_vec()),
                is_cloud_placeholder: false,
            };
            assert_eq!(
                apply_metadata_edits_to_bytes(&orig, ImageFormat::Jpeg, &req)
                    .expect_err("bad xmp")
                    .code(),
                MetadataErrorCode::InvalidValue
            );
        }

        // Unknown tag message does not echo raw path string.
        let unknown_req = MetadataEditRequest {
            edits: vec![MetadataWriteRequest {
                ifd_path: "SECRET:PATH_TOKEN".into(),
                value: Some("x".into()),
            }],
            xmp_packet: None,
            is_cloud_placeholder: false,
        };
        let err = apply_metadata_edits_to_bytes(&orig, ImageFormat::Jpeg, &unknown_req)
            .expect_err("unknown tag");
        assert_eq!(err.code(), MetadataErrorCode::UnknownTag);
        assert!(!err.message().contains("SECRET:PATH_TOKEN"));

        // Typed-encoder-missing tags are refused instead of written as raw ASCII.
        for ifd_path in [
            "ExifIFD:LensInfo",
            "GPS:GPSTimeStamp",
            "GPS:GPSProcessingMethod",
        ] {
            let req = MetadataEditRequest {
                edits: vec![MetadataWriteRequest {
                    ifd_path: ifd_path.into(),
                    value: Some("12:00:00".into()),
                }],
                xmp_packet: None,
                is_cloud_placeholder: false,
            };
            assert_eq!(
                apply_metadata_edits_to_bytes(&orig, ImageFormat::Jpeg, &req)
                    .expect_err("untyped exif tag")
                    .code(),
                MetadataErrorCode::UnsupportedWriteFormat
            );
        }
    }

    #[test]
    fn rotate_file_orientation_round_trips_and_blocks_cloud_placeholders() {
        let dir = TestDir::new("rotate");
        let path = dir.path().join("rot.jpg");
        let orig = make_synthetic_jpeg_with_app12_and_app13(None);
        write_fixture(&path, &orig);
        let orig_digest = bitstream_blake3(&orig, ImageFormat::Jpeg).expect("digest");
        let hooks = RecordingHooks::new();

        assert_eq!(
            rotate_file_orientation(&path, ImageFormat::Jpeg, RotationStep::Cw90, true, &hooks)
                .expect_err("cloud blocked")
                .code(),
            MetadataErrorCode::CloudPlaceholderBlocked
        );
        assert!(!hooks.before_called.get());

        let (o1, d1) =
            rotate_file_orientation(&path, ImageFormat::Jpeg, RotationStep::Cw90, false, &hooks)
                .expect("cw90");
        assert_eq!(o1, 6);
        assert_eq!(d1, orig_digest);

        let (o2, d2) =
            rotate_file_orientation(&path, ImageFormat::Jpeg, RotationStep::Cw90, false, &hooks)
                .expect("cw90 again");
        assert_eq!(o2, 3);
        assert_eq!(d2, orig_digest);

        let (o3, d3) =
            rotate_file_orientation(&path, ImageFormat::Jpeg, RotationStep::Ccw90, false, &hooks)
                .expect("ccw90");
        assert_eq!(o3, 6);
        assert_eq!(d3, orig_digest);

        let bytes = fs::read(&path).expect("read rotated");
        let jpeg = Jpeg::from_bytes(Bytes::copy_from_slice(&bytes)).expect("parse");
        let exif = exif::Reader::new()
            .read_raw(jpeg.exif().expect("exif").to_vec())
            .expect("parse exif");
        assert_eq!(
            exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(6)
        );
    }
}
