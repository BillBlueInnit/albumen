//! EXIF / XMP metadata catalog, validation, and safe-write contract (ADR 0009).
//!
//! `albumen-metadata` is intentionally decoupled from `albumen-scan`,
//! `albumen-db`, and `albumen-platform-win` so it can serve both the Rust app
//! and a future C-ABI wrapper crate (`albumen-metadata-ffi`) as a single source
//! of truth.
//!
//! Writing policy (v1):
//! * Direct in-file write-back is restricted to JPEG, PNG, and WebP.
//! * HEIF / AVIF / GIF are strictly read-only in v1; callers persist edits in
//!   `library.db` or an XMP sidecar.
//! * Callers must execute replacements through [`MetadataHooks`] using the
//!   6-step atomic pipeline (same-dir temp file -> `sync_all` -> read-back
//!   pixel-digest verification -> watcher suppression -> atomic swap -> index
//!   update). Never call `std::fs::write` on user files.
#![forbid(unsafe_code)]

mod apple;
pub mod reader;
pub mod rotate;
pub mod tags;
pub mod time;
pub mod validate;
pub mod writer;
pub mod xmp;

use std::fmt;
use std::path::Path;

pub use albumen_model::ImageFormat;

pub use reader::{
    MetadataSnapshot, detect_format_from_bytes, extract_bitstream_digest, read_bytes_metadata,
    read_embedded_fields, read_file_metadata, read_metadata,
};
pub use rotate::{RotationStep, compose_orientation, invert_orientation, rotate_orientation};
pub use tags::{
    DefinedTag, Editability, EnumOption, FormatMask, FormatWritability, TAG_CATALOG, TagCategory,
    TagDef, TagEditState, TagLocale, TagPartition, TagValue, ValueKind, find_tag_by_id,
    find_tag_by_ifd_path, format_writability, partition_defined_undefined, search_tags,
    search_tags_with_values, tag_edit_state, tags_by_category,
};
pub use validate::{
    ExifDateTime, GpsAxis, GpsCoord, GpsDms, MAX_SAFE_TEXT_BYTES, MAX_SAFE_USER_COMMENT_BYTES,
    Rational, SignedRational, TzOffset, is_heif_or_avif_container, is_jpeg_container,
    is_png_container, is_safe_editable_user_comment, is_webp_container, parse_exif_datetime,
    parse_exposure_compensation, parse_exposure_time, parse_f_number, parse_focal_length,
    parse_gps_altitude, parse_gps_coord, parse_iso, parse_iso_extended, parse_orientation,
    parse_orientation_model, parse_rating, parse_tz_offset, temp_file_name_for,
    validate_same_directory, validate_tag_value, verify_pixel_digest,
};
pub use writer::{
    MetadataEditRequest, MetadataWriteRequest, apply_metadata_edits, apply_metadata_edits_to_bytes,
    bitstream_blake3, write_metadata_changes,
};
pub use xmp::{
    XmpDocument, parse_xmp_packet, read_sidecar, sidecar_path_for, write_sidecar_atomic,
};

/// Stable numeric error code suitable for crossing a C ABI boundary.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetadataErrorCode {
    /// Operation succeeded (reserved for FFI status mapping).
    Ok = 0,
    /// Tag ID or IFD path was not found in [`TAG_CATALOG`].
    UnknownTag = 1,
    /// Tag is derived, structural, or otherwise read-only.
    ReadOnlyTag = 2,
    /// Target container format is read-only in v1 (for example HEIF/AVIF/GIF).
    UnsupportedWriteFormat = 3,
    /// Input value could not be parsed or failed format validation.
    InvalidValue = 4,
    /// Input value parsed cleanly but fell outside allowed bounds.
    OutOfRange = 5,
    /// Tag value exceeds safe editable size or contains non-plain-text data.
    UnsafePayload = 6,
    /// Arithmetic overflow occurred while normalizing a value or rational.
    NumericOverflow = 7,
    /// Read-back verification detected changed image pixel bytes.
    PixelVerificationFailed = 8,
    /// Staging path violates same-directory atomic replacement invariants.
    InvalidStagingPath = 9,
    /// A caller-supplied [`MetadataHooks`] callback returned an error.
    HookFailed = 10,
    /// Invalid file name passed to staging helper.
    InvalidFileName = 11,
    /// Underlying I/O error reported by caller or container reader.
    Io = 12,
    /// Operation refused to avoid opening or hydrating a cloud placeholder (ADR 0007).
    CloudPlaceholderBlocked = 13,
}

impl MetadataErrorCode {
    /// Returns the stable numeric error code for FFI callers.
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Structured error returned by catalog validation and safe-write hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataError {
    code: MetadataErrorCode,
    message: String,
}

impl MetadataError {
    /// Constructs a new [`MetadataError`] from a stable code and message.
    pub fn new(code: MetadataErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Returns the stable C-ABI-friendly error code.
    pub const fn code(&self) -> MetadataErrorCode {
        self.code
    }

    /// Returns a concise human-readable diagnostic message (never containing GPS coordinates).
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "metadata error ({}): {}",
            self.code.as_i32(),
            self.message
        )
    }
}

impl std::error::Error for MetadataError {}

/// Decoupled callback surface connecting `albumen-metadata` to host I/O services.
///
/// Implementations supply:
/// * `before_replace`: registers `target` in the file-watcher self-write
///   suppression table (`albumen-scan`) before replacement occurs.
/// * `replace_atomic`: atomically swaps `staged` onto `target`
///   (`ReplaceFileW` via `albumen-platform-win` on Windows, `rename` elsewhere).
pub trait MetadataHooks {
    /// Invoked immediately after read-back verification and immediately before
    /// swapping `staged` onto `target`.
    fn before_replace(&self, target: &Path) -> Result<(), MetadataError>;

    /// Atomically replaces `target` with `staged`, both in the same directory.
    fn replace_atomic(&self, target: &Path, staged: &Path) -> Result<(), MetadataError>;
}

/// Convenience no-op hooks for unit tests, dry runs, and read-only previews.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMetadataHooks;

impl MetadataHooks for NoopMetadataHooks {
    fn before_replace(&self, _target: &Path) -> Result<(), MetadataError> {
        Ok(())
    }

    fn replace_atomic(&self, _target: &Path, _staged: &Path) -> Result<(), MetadataError> {
        Ok(())
    }
}

/// Returns `true` when `format` supports direct in-file metadata write-back in v1.
pub const fn supports_in_place_write(format: ImageFormat) -> bool {
    FormatMask::from_image_format(format).intersects(FormatMask::V1_WRITABLE)
}

/// Numeric-discriminant wrapper over [`supports_in_place_write`] for C ABI shims
/// (`0 = Unknown, 1 = Jpeg, 2 = Png, 3 = WebP, 4 = Gif, 5 = Heif, 6 = Avif`).
pub const fn supports_in_place_write_code(format_code: u32) -> bool {
    let format = match format_code {
        1 => ImageFormat::Jpeg,
        2 => ImageFormat::Png,
        3 => ImageFormat::WebP,
        4 => ImageFormat::Gif,
        5 => ImageFormat::Heif,
        6 => ImageFormat::Avif,
        _ => ImageFormat::Unknown,
    };
    supports_in_place_write(format)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_distinct_and_non_zero_for_errors() {
        let codes = [
            MetadataErrorCode::UnknownTag,
            MetadataErrorCode::ReadOnlyTag,
            MetadataErrorCode::UnsupportedWriteFormat,
            MetadataErrorCode::InvalidValue,
            MetadataErrorCode::OutOfRange,
            MetadataErrorCode::UnsafePayload,
            MetadataErrorCode::NumericOverflow,
            MetadataErrorCode::PixelVerificationFailed,
            MetadataErrorCode::InvalidStagingPath,
            MetadataErrorCode::HookFailed,
            MetadataErrorCode::InvalidFileName,
            MetadataErrorCode::Io,
            MetadataErrorCode::CloudPlaceholderBlocked,
        ];
        assert_eq!(MetadataErrorCode::Ok.as_i32(), 0);
        for (i, a) in codes.iter().enumerate() {
            assert_ne!(a.as_i32(), 0);
            for b in &codes[i + 1..] {
                assert_ne!(a.as_i32(), b.as_i32());
            }
        }
    }

    #[test]
    fn noop_hooks_succeed_and_format_helper_blocks_heif() {
        let hooks = NoopMetadataHooks;
        let target = Path::new("photo.jpg");
        let staged = Path::new(".photo.jpg.albumen-tmp-1");
        assert!(hooks.before_replace(target).is_ok());
        assert!(hooks.replace_atomic(target, staged).is_ok());

        assert!(supports_in_place_write(ImageFormat::Jpeg));
        assert!(supports_in_place_write(ImageFormat::Png));
        assert!(supports_in_place_write(ImageFormat::WebP));
        assert!(!supports_in_place_write(ImageFormat::Heif));
        assert!(!supports_in_place_write(ImageFormat::Avif));
        assert!(!supports_in_place_write(ImageFormat::Gif));
        assert!(!supports_in_place_write(ImageFormat::Unknown));
    }
}
