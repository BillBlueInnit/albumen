//! Stable C99 ABI boundary over pure-Rust `albumen-metadata` (ADR 0009, Option A).
//!
//! `crates/metadata` stays `#![forbid(unsafe_code)]`; only this thin FFI shim
//! exposes `extern "C"` functions and raw pointer contracts. Every `unsafe`
//! block carries a `// SAFETY:` comment and no Rust panics may unwind across
//! the C ABI boundary. Error messages never include GPS coordinates (ADR 0020).
#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{CString, c_void};
use std::fmt::Write as _;
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr;
use std::slice;

use albumen_metadata::reader::{MetadataSnapshot, read_file_metadata};
use albumen_metadata::rotate::RotationStep;
use albumen_metadata::writer::{
    MetadataEditRequest, MetadataWriteRequest, apply_metadata_edits, rotate_file_orientation,
};
use albumen_metadata::{
    Editability, FormatMask, ImageFormat, MetadataError, MetadataErrorCode, MetadataHooks,
    TagCategory, TagDef, ValueKind, find_tag_by_id, parse_exposure_time, search_tags,
    supports_in_place_write_code, validate_tag_value,
};

/// Current C ABI version exposed in `include/albumen_metadata.h`.
pub const ALBUMEN_METADATA_ABI_VERSION: u32 = 1;

const MAX_UTF8_ARG_BYTES: usize = 1024 * 1024;
const MAX_EDIT_COUNT: usize = 4096;
const MAX_XMP_PACKET_BYTES: usize = 16 * 1024 * 1024;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

const _: () = {
    assert!(MetadataErrorCode::Ok as i32 == AlbumenMetadataStatus::Ok as i32);
    assert!(MetadataErrorCode::UnknownTag as i32 == AlbumenMetadataStatus::UnknownTag as i32);
    assert!(MetadataErrorCode::ReadOnlyTag as i32 == AlbumenMetadataStatus::ReadOnlyTag as i32);
    assert!(
        MetadataErrorCode::UnsupportedWriteFormat as i32
            == AlbumenMetadataStatus::UnsupportedWriteFormat as i32
    );
    assert!(MetadataErrorCode::InvalidValue as i32 == AlbumenMetadataStatus::InvalidValue as i32);
    assert!(MetadataErrorCode::OutOfRange as i32 == AlbumenMetadataStatus::OutOfRange as i32);
    assert!(MetadataErrorCode::UnsafePayload as i32 == AlbumenMetadataStatus::UnsafePayload as i32);
    assert!(
        MetadataErrorCode::NumericOverflow as i32 == AlbumenMetadataStatus::NumericOverflow as i32
    );
    assert!(
        MetadataErrorCode::PixelVerificationFailed as i32
            == AlbumenMetadataStatus::PixelVerificationFailed as i32
    );
    assert!(
        MetadataErrorCode::InvalidStagingPath as i32
            == AlbumenMetadataStatus::InvalidStagingPath as i32
    );
    assert!(MetadataErrorCode::HookFailed as i32 == AlbumenMetadataStatus::HookFailed as i32);
    assert!(
        MetadataErrorCode::InvalidFileName as i32 == AlbumenMetadataStatus::InvalidFileName as i32
    );
    assert!(MetadataErrorCode::Io as i32 == AlbumenMetadataStatus::Io as i32);
    assert!(
        MetadataErrorCode::CloudPlaceholderBlocked as i32
            == AlbumenMetadataStatus::CloudPlaceholderBlocked as i32
    );

    assert!(TagCategory::DateTime as u32 == 0);
    assert!(TagCategory::Camera as u32 == 1);
    assert!(TagCategory::Lens as u32 == 2);
    assert!(TagCategory::Exposure as u32 == 3);
    assert!(TagCategory::Color as u32 == 4);
    assert!(TagCategory::Image as u32 == 5);
    assert!(TagCategory::Location as u32 == 6);
    assert!(TagCategory::Description as u32 == 7);
    assert!(TagCategory::Organization as u32 == 8);
    assert!(TagCategory::Container as u32 == 9);
    assert!(TagCategory::Composite as u32 == 10);

    assert!(ValueKind::Text as u32 == 0);
    assert!(ValueKind::Rational as u32 == 1);
    assert!(ValueKind::U16 as u32 == 2);
    assert!(ValueKind::U32 as u32 == 3);
    assert!(ValueKind::I32 as u32 == 4);
    assert!(ValueKind::F64 as u32 == 5);
    assert!(ValueKind::DateTime as u32 == 6);
    assert!(ValueKind::Offset as u32 == 7);
    assert!(ValueKind::Enum as u32 == 8);
    assert!(ValueKind::StringList as u32 == 9);
    assert!(ValueKind::GpsCoord as u32 == 10);

    assert!(Editability::ReadWrite as u32 == 0);
    assert!(Editability::ReadOnlyDerived as u32 == 1);
    assert!(Editability::ReadOnlyContainer as u32 == 2);

    assert!(FormatMask::NONE.bits() == 0);
    assert!(FormatMask::JPEG.bits() == 1 << 0);
    assert!(FormatMask::PNG.bits() == 1 << 1);
    assert!(FormatMask::WEBP.bits() == 1 << 2);
    assert!(FormatMask::GIF.bits() == 1 << 3);
    assert!(FormatMask::HEIF.bits() == 1 << 4);
    assert!(FormatMask::AVIF.bits() == 1 << 5);
    assert!(
        FormatMask::V1_WRITABLE.bits()
            == FormatMask::JPEG.bits() | FormatMask::PNG.bits() | FormatMask::WEBP.bits()
    );
};

/// C-ABI status codes mirroring `albumen_metadata::MetadataErrorCode`.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumenMetadataStatus {
    Ok = 0,
    UnknownTag = 1,
    ReadOnlyTag = 2,
    UnsupportedWriteFormat = 3,
    InvalidValue = 4,
    OutOfRange = 5,
    UnsafePayload = 6,
    NumericOverflow = 7,
    PixelVerificationFailed = 8,
    InvalidStagingPath = 9,
    HookFailed = 10,
    InvalidFileName = 11,
    Io = 12,
    CloudPlaceholderBlocked = 13,
    NullPointer = 100,
    InternalPanic = 101,
    NotImplemented = 102,
}

/// C-ABI image container format discriminant mirroring `ImageFormat`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumenImageFormat {
    Unknown = 0,
    Jpeg = 1,
    Png = 2,
    WebP = 3,
    Gif = 4,
    Heif = 5,
    Avif = 6,
}

/// C-ABI dihedral rotation step mirroring `albumen_metadata::rotate::RotationStep`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumenRotationStep {
    Cw90 = 0,
    Ccw90 = 1,
    Rotate180 = 2,
    FlipH = 3,
    FlipV = 4,
}

/// Owned UTF-8 C string allocated by Rust and released via [`albumen_metadata_free_string`].
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AlbumenOwnedString {
    pub ptr: *mut c_char,
}

/// Flat read-only tag definition mirroring `albumen_metadata::TagDef`.
///
/// String slices point into static UTF-8 memory valid for the lifetime of the
/// loaded library and are **not** guaranteed to be NUL-terminated; always honor
/// the accompanying `*_len` byte count.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AlbumenTagDef {
    pub id: *const c_char,
    pub id_len: usize,
    pub ifd_path: *const c_char,
    pub ifd_path_len: usize,
    pub english_name: *const c_char,
    pub english_name_len: usize,
    pub zh_label: *const c_char,
    pub zh_label_len: usize,
    pub en_label: *const c_char,
    pub en_label_len: usize,
    pub category: u32,
    pub is_common: bool,
    pub value_kind: u32,
    pub editability: u32,
    pub writable_formats_mask: u8,
}

/// Borrowed UTF-8 key/value edit pair passed to [`albumen_metadata_apply_edits`].
///
/// Setting `value = NULL` (with `value_len = 0`) removes the tag.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AlbumenEdit {
    pub tag_id: *const u8,
    pub tag_id_len: usize,
    pub value: *const u8,
    pub value_len: usize,
}

/// Host callbacks invoked around atomic metadata replacement (ADR 0009).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AlbumenHooks {
    pub ctx: *mut c_void,
    pub before_replace: Option<extern "C" fn(*mut c_void, *const u8, usize) -> i32>,
    pub replace_atomic:
        Option<extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize) -> i32>,
}

struct FfiHooks {
    ctx: *mut c_void,
    before_replace: extern "C" fn(*mut c_void, *const u8, usize) -> i32,
    replace_atomic: extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize) -> i32,
}

impl MetadataHooks for FfiHooks {
    fn before_replace(&self, target: &Path) -> Result<(), MetadataError> {
        let Some(text) = target.to_str() else {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "target path is not valid UTF-8",
            ));
        };
        let rc = (self.before_replace)(self.ctx, text.as_ptr(), text.len());
        if rc == 0 {
            Ok(())
        } else {
            Err(MetadataError::new(
                MetadataErrorCode::HookFailed,
                format!("before_replace hook returned {rc}"),
            ))
        }
    }

    fn replace_atomic(&self, target: &Path, staged: &Path) -> Result<(), MetadataError> {
        let (Some(target_s), Some(staged_s)) = (target.to_str(), staged.to_str()) else {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "replace_atomic path is not valid UTF-8",
            ));
        };
        let rc = (self.replace_atomic)(
            self.ctx,
            target_s.as_ptr(),
            target_s.len(),
            staged_s.as_ptr(),
            staged_s.len(),
        );
        if rc == 0 {
            Ok(())
        } else {
            Err(MetadataError::new(
                MetadataErrorCode::HookFailed,
                format!("replace_atomic hook returned {rc}"),
            ))
        }
    }
}

/// Returns the C ABI version implemented by this library.
#[unsafe(no_mangle)]
pub extern "C" fn albumen_metadata_abi_version() -> u32 {
    ALBUMEN_METADATA_ABI_VERSION
}

/// Returns the number of tag definitions in `albumen_metadata::TAG_CATALOG`.
#[unsafe(no_mangle)]
pub extern "C" fn albumen_metadata_tag_count() -> usize {
    catch_unwind(|| albumen_metadata::TAG_CATALOG.len()).unwrap_or(0)
}

/// Writes the tag definition at `index` into `*out_def`.
///
/// # Safety
/// `out_def` must either be null (returns `NullPointer`) or point to valid,
/// aligned, writable storage for one `AlbumenTagDef`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_tag_get(
    index: usize,
    out_def: *mut AlbumenTagDef,
) -> i32 {
    if out_def.is_null() {
        return AlbumenMetadataStatus::NullPointer as i32;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let Some(tag) = albumen_metadata::TAG_CATALOG.get(index) else {
            return AlbumenMetadataStatus::OutOfRange as i32;
        };
        let def = tag_def_to_ffi(tag);
        // SAFETY: Caller guarantees `out_def` is non-null, aligned, and writable.
        unsafe { ptr::write(out_def, def) };
        AlbumenMetadataStatus::Ok as i32
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Searches `TAG_CATALOG` (bilingual labels, IFD path, canonical ID, placeholder)
/// and writes matching catalog indices into `out_indices` (up to `capacity`).
///
/// Always writes the total match count into `*out_total`. Passing
/// `out_indices == NULL` with `capacity == 0` queries the match count only.
/// Passing `query_utf8 == NULL` with `query_len == 0` treats the query as empty.
///
/// # Safety
/// * `out_total` must be non-null, aligned, and writable for one `usize`.
/// * If `query_len > 0`, `query_utf8` must be valid for reads of `query_len` bytes.
/// * If `capacity > 0`, `out_indices` must be valid for writes of `capacity` `usize` values.
/// * `out_indices` and `out_total` must not overlap each other or `query_utf8`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_tag_search(
    query_utf8: *const u8,
    query_len: usize,
    common_only: bool,
    out_indices: *mut usize,
    capacity: usize,
    out_total: *mut usize,
) -> i32 {
    if out_total.is_null()
        || (query_len > 0 && query_utf8.is_null())
        || (capacity > 0 && out_indices.is_null())
    {
        return AlbumenMetadataStatus::NullPointer as i32;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // Scope `query` so its shared borrow over `query_utf8` ends before creating
        // mutable slices over output buffers.
        let hits = {
            // SAFETY: Null pointer with `query_len == 0` was permitted and handled as empty.
            let Some(query) = (unsafe { read_utf8_arg(query_utf8, query_len) }) else {
                return AlbumenMetadataStatus::InvalidValue as i32;
            };
            search_tags(query, common_only)
        };
        let total = hits.len();
        // SAFETY: Caller guarantees `out_total` is valid and writable for one `usize`.
        unsafe { ptr::write(out_total, total) };

        let to_copy = total.min(capacity);
        if to_copy > 0 {
            if to_copy > isize::MAX as usize / std::mem::size_of::<usize>() {
                return AlbumenMetadataStatus::OutOfRange as i32;
            }
            // SAFETY: `capacity > 0` ensured `out_indices` is non-null and caller
            // guarantees non-overlapping writable storage for `capacity` `usize` elements.
            let dst = unsafe { slice::from_raw_parts_mut(out_indices, to_copy) };
            for (slot, tag) in dst.iter_mut().zip(hits.iter()) {
                *slot = catalog_index_of(tag);
            }
        }
        AlbumenMetadataStatus::Ok as i32
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Returns `true` when `format` (numeric `AlbumenImageFormat` discriminant)
/// supports direct in-file metadata write-back in v1.
#[unsafe(no_mangle)]
pub extern "C" fn albumen_metadata_supports_write(format: u32) -> bool {
    catch_unwind(|| supports_in_place_write_code(format)).unwrap_or(false)
}

/// Validates `value_utf8` against the catalog tag identified by `tag_id_utf8`.
///
/// On failure, if `out_error` is non-null, writes an owned NUL-terminated UTF-8
/// error message that the caller must release via [`albumen_metadata_free_string`].
///
/// # Safety
/// * If `tag_id_len > 0`, `tag_id_utf8` must be valid for reads of `tag_id_len` bytes.
/// * If `value_len > 0`, `value_utf8` must be valid for reads of `value_len` bytes.
/// * If `out_error` is non-null, it must be valid, aligned, and writable for one `*mut c_char`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_validate_value(
    tag_id_utf8: *const u8,
    tag_id_len: usize,
    value_utf8: *const u8,
    value_len: usize,
    out_error: *mut *mut c_char,
) -> i32 {
    if !out_error.is_null() {
        // SAFETY: Caller guarantees non-null `out_error` is valid and writable.
        unsafe { ptr::write(out_error, ptr::null_mut()) };
    }
    if tag_id_utf8.is_null() || tag_id_len == 0 || (value_len > 0 && value_utf8.is_null()) {
        return AlbumenMetadataStatus::NullPointer as i32;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Non-null pointer and length bounds guaranteed by caller.
        let Some(tag_id) = (unsafe { read_utf8_arg(tag_id_utf8, tag_id_len) }) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "tag id is not valid UTF-8") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        };
        // SAFETY: Non-null (or zero-length) slice guaranteed by caller.
        let Some(value) = (unsafe { read_utf8_arg(value_utf8, value_len) }) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "value is not valid UTF-8") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        };

        let Some(tag) = find_tag_by_id(tag_id) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "unknown tag id") };
            return AlbumenMetadataStatus::UnknownTag as i32;
        };

        match validate_tag_value(tag, value) {
            Ok(()) => AlbumenMetadataStatus::Ok as i32,
            Err(err) => {
                // SAFETY: `out_error` checked before write inside helper.
                unsafe { write_opt_error(out_error, err.message()) };
                err.code().as_i32()
            }
        }
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Parses an exposure time string (for example `"1/125"` or `"0.008"`) into a
/// reduced unsigned rational `(*out_num, *out_den)`.
///
/// Passing `text_utf8 == NULL` with `text_len == 0` treats the input as empty
/// and returns [`AlbumenMetadataStatus::InvalidValue`].
///
/// # Safety
/// * If `text_len > 0`, `text_utf8` must be non-null and valid for reads of `text_len` bytes.
/// * `out_num` and `out_den` must be non-null, aligned, and writable for one `u32` each.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_parse_exposure_time(
    text_utf8: *const u8,
    text_len: usize,
    out_num: *mut u32,
    out_den: *mut u32,
) -> i32 {
    if out_num.is_null() || out_den.is_null() || (text_len > 0 && text_utf8.is_null()) {
        return AlbumenMetadataStatus::NullPointer as i32;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Non-null pointer and byte count guaranteed by caller.
        let Some(text) = (unsafe { read_utf8_arg(text_utf8, text_len) }) else {
            return AlbumenMetadataStatus::InvalidValue as i32;
        };
        match parse_exposure_time(text) {
            Ok(rational) => {
                let reduced = rational.reduced();
                // SAFETY: Caller guarantees both output pointers are valid and writable.
                unsafe {
                    ptr::write(out_num, reduced.num);
                    ptr::write(out_den, reduced.den);
                }
                AlbumenMetadataStatus::Ok as i32
            }
            Err(err) => err.code().as_i32(),
        }
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Reads container metadata from `path_utf8` and serializes a deterministic
/// RFC 8259 JSON snapshot into `*out_json`.
///
/// Refuses cloud placeholders (`is_cloud_placeholder != false`) with
/// [`AlbumenMetadataStatus::CloudPlaceholderBlocked`] (`13`) before opening
/// disk (ADR 0007). Release `*out_json` with [`albumen_metadata_free_string`].
///
/// # Safety
/// * `path_utf8` must be non-null and valid for reads of `path_len` bytes.
/// * `out_json` must be non-null, aligned, and writable for one `*mut c_char`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_read_file_json(
    path_utf8: *const u8,
    path_len: usize,
    is_cloud_placeholder: bool,
    out_json: *mut *mut c_char,
) -> i32 {
    if !out_json.is_null() {
        // SAFETY: Caller guarantees non-null `out_json` is valid and writable.
        unsafe { ptr::write(out_json, ptr::null_mut()) };
    }
    if path_utf8.is_null() || path_len == 0 || out_json.is_null() {
        return AlbumenMetadataStatus::NullPointer as i32;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Non-null pointer and length verified above.
        let Some(path_str) = (unsafe { read_utf8_arg(path_utf8, path_len) }) else {
            return AlbumenMetadataStatus::InvalidValue as i32;
        };
        let snapshot = match read_file_metadata(Path::new(path_str), is_cloud_placeholder) {
            Ok(snap) => snap,
            Err(err) => return err.code().as_i32(),
        };
        let json = encode_snapshot_json(&snapshot);
        let Ok(c_json) = CString::new(json) else {
            return AlbumenMetadataStatus::InternalPanic as i32;
        };
        // SAFETY: Caller guarantees `out_json` is non-null, aligned, and writable.
        unsafe { ptr::write(out_json, c_json.into_raw()) };
        AlbumenMetadataStatus::Ok as i32
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Applies metadata edits and/or an XMP packet through ADR 0009's 6-step
/// verified atomic write pipeline for JPEG, PNG, and WebP.
///
/// * `edit_count == 0` with `edits == NULL` is allowed when `xmp_packet != NULL`.
/// * In each [`AlbumenEdit`], `value == NULL` (with `value_len == 0`) removes the tag.
/// * Both `hooks` and its `before_replace` / `replace_atomic` callbacks must be non-null.
/// * If `out_digest_32` is non-null, receives the verified 32-byte `bitstream_blake3` digest.
///
/// # Safety
/// * `path_utf8` must be non-null and valid for reads of `path_len` bytes.
/// * If `edit_count > 0`, `edits` must be valid for reads of `edit_count` [`AlbumenEdit`] entries
///   and every entry's non-null slice must be valid for reads of its stated length.
/// * If `xmp_packet_len > 0`, `xmp_packet` must be valid for reads of `xmp_packet_len` bytes.
/// * `hooks` must be non-null and valid for reads of one [`AlbumenHooks`].
/// * If `out_digest_32` is non-null, it must be valid for writes of 32 bytes.
/// * If `out_error` is non-null, it must be valid, aligned, and writable for one `*mut c_char`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_apply_edits(
    path_utf8: *const u8,
    path_len: usize,
    format: u32,
    is_cloud_placeholder: bool,
    edits: *const AlbumenEdit,
    edit_count: usize,
    xmp_packet: *const u8,
    xmp_packet_len: usize,
    hooks: *const AlbumenHooks,
    out_digest_32: *mut u8,
    out_error: *mut *mut c_char,
) -> i32 {
    if !out_error.is_null() {
        // SAFETY: Caller guarantees non-null `out_error` is valid and writable.
        unsafe { ptr::write(out_error, ptr::null_mut()) };
    }
    if path_utf8.is_null()
        || path_len == 0
        || (edit_count > 0 && edits.is_null())
        || (xmp_packet_len > 0 && xmp_packet.is_null())
        || hooks.is_null()
    {
        return AlbumenMetadataStatus::NullPointer as i32;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        if is_cloud_placeholder {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe {
                write_opt_error(out_error, "cloud placeholder cannot be opened or modified");
            }
            return AlbumenMetadataStatus::CloudPlaceholderBlocked as i32;
        }
        if edit_count > MAX_EDIT_COUNT {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "edit count exceeds maximum limit") };
            return AlbumenMetadataStatus::OutOfRange as i32;
        }
        if xmp_packet_len > MAX_XMP_PACKET_BYTES {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "XMP packet exceeds maximum limit") };
            return AlbumenMetadataStatus::OutOfRange as i32;
        }
        if edit_count == 0 && xmp_packet.is_null() {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "no edits or XMP packet supplied") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        }

        // SAFETY: Caller guarantees non-null `hooks` is valid for reads.
        let Some(ffi_hooks) = (unsafe { extract_ffi_hooks(hooks) }) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "hooks callbacks must be non-null") };
            return AlbumenMetadataStatus::NullPointer as i32;
        };
        // SAFETY: Non-null pointer and byte length verified above.
        let Some(path_str) = (unsafe { read_utf8_arg(path_utf8, path_len) }) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "path is not valid UTF-8") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        };
        let Some(img_format) = decode_image_format(format) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "unknown image format code") };
            return AlbumenMetadataStatus::UnsupportedWriteFormat as i32;
        };

        let mut parsed_edits = Vec::with_capacity(edit_count);
        if edit_count > 0 {
            // SAFETY: `edit_count > 0` ensured `edits` is non-null and caller guarantees
            // readability of `edit_count` entries.
            let raw_edits = unsafe { slice::from_raw_parts(edits, edit_count) };
            for raw in raw_edits {
                if raw.tag_id.is_null() || raw.tag_id_len == 0 {
                    // SAFETY: `out_error` checked before write inside helper.
                    unsafe { write_opt_error(out_error, "edit tag_id must be non-null") };
                    return AlbumenMetadataStatus::NullPointer as i32;
                }
                if raw.value.is_null() && raw.value_len > 0 {
                    // SAFETY: `out_error` checked before write inside helper.
                    unsafe { write_opt_error(out_error, "null edit value has non-zero length") };
                    return AlbumenMetadataStatus::NullPointer as i32;
                }
                // SAFETY: Caller guarantees tag_id slice is readable for `tag_id_len` bytes.
                let Some(tag_id) = (unsafe { read_utf8_arg(raw.tag_id, raw.tag_id_len) }) else {
                    // SAFETY: `out_error` checked before write inside helper.
                    unsafe { write_opt_error(out_error, "edit tag_id is not valid UTF-8") };
                    return AlbumenMetadataStatus::InvalidValue as i32;
                };
                let value = if raw.value.is_null() {
                    None
                } else {
                    // SAFETY: Caller guarantees non-null value slice is readable for `value_len` bytes.
                    let Some(val_str) = (unsafe { read_utf8_arg(raw.value, raw.value_len) }) else {
                        // SAFETY: `out_error` checked before write inside helper.
                        unsafe { write_opt_error(out_error, "edit value is not valid UTF-8") };
                        return AlbumenMetadataStatus::InvalidValue as i32;
                    };
                    Some(val_str.to_owned())
                };
                parsed_edits.push(MetadataWriteRequest {
                    ifd_path: tag_id.to_owned(),
                    value,
                });
            }
        }

        let xmp_bytes = if xmp_packet.is_null() {
            None
        } else if xmp_packet_len == 0 {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "empty XMP packet is not allowed") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        } else {
            // SAFETY: Non-null pointer and length validated (`<= MAX_XMP_PACKET_BYTES <= isize::MAX`).
            Some(unsafe { slice::from_raw_parts(xmp_packet, xmp_packet_len) }.to_vec())
        };

        let req = MetadataEditRequest {
            edits: parsed_edits,
            xmp_packet: xmp_bytes,
            is_cloud_placeholder,
        };
        match apply_metadata_edits(Path::new(path_str), img_format, &req, &ffi_hooks) {
            Ok(digest) => {
                if !out_digest_32.is_null() {
                    // SAFETY: Caller guarantees non-null `out_digest_32` is writable for 32 bytes.
                    unsafe { ptr::copy_nonoverlapping(digest.as_ptr(), out_digest_32, 32) };
                }
                AlbumenMetadataStatus::Ok as i32
            }
            Err(err) => {
                // SAFETY: `out_error` checked before write inside helper.
                unsafe { write_opt_error(out_error, err.message()) };
                err.code().as_i32()
            }
        }
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Losslessly rotates `target_path` by updating its EXIF `Orientation` tag
/// through the $D_4$ dihedral group and ADR 0009's 6-step atomic writer.
///
/// # Safety
/// * `target_path` must be non-null and valid for reads of `target_path_len` bytes.
/// * `hooks` must be non-null and valid for reads of one [`AlbumenHooks`].
/// * If `out_new_orientation` is non-null, it must be valid for writing one `u8`.
/// * If `out_digest_32` is non-null, it must be valid for writing 32 bytes.
/// * If `out_error` is non-null, it must be valid, aligned, and writable for one `*mut c_char`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_rotate_file(
    target_path: *const u8,
    target_path_len: usize,
    format: u32,
    step: u32,
    is_cloud_placeholder: bool,
    hooks: *const AlbumenHooks,
    out_new_orientation: *mut u8,
    out_digest_32: *mut u8,
    out_error: *mut *mut c_char,
) -> i32 {
    if !out_error.is_null() {
        // SAFETY: Caller guarantees non-null `out_error` is valid and writable.
        unsafe { ptr::write(out_error, ptr::null_mut()) };
    }
    if target_path.is_null() || target_path_len == 0 || hooks.is_null() {
        return AlbumenMetadataStatus::NullPointer as i32;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        if is_cloud_placeholder {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe {
                write_opt_error(out_error, "cloud placeholder cannot be opened or rotated");
            }
            return AlbumenMetadataStatus::CloudPlaceholderBlocked as i32;
        }
        // SAFETY: Caller guarantees non-null `hooks` is valid for reads.
        let Some(ffi_hooks) = (unsafe { extract_ffi_hooks(hooks) }) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "hooks callbacks must be non-null") };
            return AlbumenMetadataStatus::NullPointer as i32;
        };
        // SAFETY: Non-null pointer and length verified above.
        let Some(path_str) = (unsafe { read_utf8_arg(target_path, target_path_len) }) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "path is not valid UTF-8") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        };
        let Some(img_format) = decode_image_format(format) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "unknown image format code") };
            return AlbumenMetadataStatus::UnsupportedWriteFormat as i32;
        };
        if !supports_in_place_write_code(format) {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "format does not support in-place rotation") };
            return AlbumenMetadataStatus::UnsupportedWriteFormat as i32;
        }
        let Some(rot_step) = decode_rotation_step(step) else {
            // SAFETY: `out_error` checked before write inside helper.
            unsafe { write_opt_error(out_error, "unknown rotation step code") };
            return AlbumenMetadataStatus::InvalidValue as i32;
        };

        let path = Path::new(path_str);
        match rotate_file_orientation(path, img_format, rot_step, is_cloud_placeholder, &ffi_hooks)
        {
            Ok((next_orient, digest)) => {
                if !out_new_orientation.is_null() {
                    let orient_u8 = u8::try_from(next_orient).unwrap_or(1);
                    // SAFETY: Caller guarantees non-null pointer is writable for 1 byte.
                    unsafe { ptr::write(out_new_orientation, orient_u8) };
                }
                if !out_digest_32.is_null() {
                    // SAFETY: Caller guarantees non-null `out_digest_32` is writable for 32 bytes.
                    unsafe { ptr::copy_nonoverlapping(digest.as_ptr(), out_digest_32, 32) };
                }
                AlbumenMetadataStatus::Ok as i32
            }
            Err(err) => {
                // SAFETY: `out_error` checked before write inside helper.
                unsafe { write_opt_error(out_error, err.message()) };
                err.code().as_i32()
            }
        }
    }));
    result.unwrap_or(AlbumenMetadataStatus::InternalPanic as i32)
}

/// Returns a static NUL-terminated ASCII description for `status_code`.
#[unsafe(no_mangle)]
pub extern "C" fn albumen_metadata_format_status(status_code: i32) -> *const c_char {
    let text = match status_code {
        0 => c"ok",
        1 => c"unknown tag",
        2 => c"read-only tag",
        3 => c"unsupported write format",
        4 => c"invalid value",
        5 => c"out of range",
        6 => c"unsafe payload",
        7 => c"numeric overflow",
        8 => c"pixel verification failed",
        9 => c"invalid staging path",
        10 => c"hook failed",
        11 => c"invalid file name",
        12 => c"i/o error",
        13 => c"cloud placeholder blocked",
        100 => c"null pointer",
        101 => c"internal panic",
        102 => c"not implemented",
        _ => c"unknown status",
    };
    text.as_ptr()
}

/// Releases a string previously returned by an `albumen_metadata_*` function.
///
/// # Safety
/// `ptr` must either be null or have been returned by this library via
/// `CString::into_raw` and must not be freed more than once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn albumen_metadata_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `ptr` is non-null, originated from
        // `CString::into_raw` in this library, and has not been freed yet.
        unsafe { drop(CString::from_raw(ptr)) };
    }));
}

fn tag_def_to_ffi(tag: &'static TagDef) -> AlbumenTagDef {
    AlbumenTagDef {
        id: tag.id.as_ptr().cast::<c_char>(),
        id_len: tag.id.len(),
        ifd_path: tag.ifd_path.as_ptr().cast::<c_char>(),
        ifd_path_len: tag.ifd_path.len(),
        english_name: tag.english_name.as_ptr().cast::<c_char>(),
        english_name_len: tag.english_name.len(),
        zh_label: tag.zh_label.as_ptr().cast::<c_char>(),
        zh_label_len: tag.zh_label.len(),
        en_label: tag.en_label.as_ptr().cast::<c_char>(),
        en_label_len: tag.en_label.len(),
        category: tag.category as u32,
        is_common: tag.is_common,
        value_kind: tag.value_kind as u32,
        editability: tag.editability as u32,
        writable_formats_mask: tag.writable_formats.bits(),
    }
}

/// # Safety
/// Caller guarantees `hooks` is non-null and valid for reads of one `AlbumenHooks`.
unsafe fn extract_ffi_hooks(hooks: *const AlbumenHooks) -> Option<FfiHooks> {
    // SAFETY: Caller guarantees `hooks` is non-null and valid for reads.
    let raw = unsafe { &*hooks };
    Some(FfiHooks {
        ctx: raw.ctx,
        before_replace: raw.before_replace?,
        replace_atomic: raw.replace_atomic?,
    })
}

const fn decode_image_format(code: u32) -> Option<ImageFormat> {
    match code {
        0 => Some(ImageFormat::Unknown),
        1 => Some(ImageFormat::Jpeg),
        2 => Some(ImageFormat::Png),
        3 => Some(ImageFormat::WebP),
        4 => Some(ImageFormat::Gif),
        5 => Some(ImageFormat::Heif),
        6 => Some(ImageFormat::Avif),
        _ => None,
    }
}

const fn decode_rotation_step(code: u32) -> Option<RotationStep> {
    match code {
        0 => Some(RotationStep::Cw90),
        1 => Some(RotationStep::Ccw90),
        2 => Some(RotationStep::Rotate180),
        3 => Some(RotationStep::FlipH),
        4 => Some(RotationStep::FlipV),
        _ => None,
    }
}

fn encode_snapshot_json(snap: &MetadataSnapshot) -> String {
    let mut out = String::with_capacity(512);
    out.push('{');
    out.push_str("\"format\":");
    write_json_string(&mut out, format_label(snap.format));
    out.push_str(",\"width\":");
    write_opt_u64(&mut out, snap.width.map(u64::from));
    out.push_str(",\"height\":");
    write_opt_u64(&mut out, snap.height.map(u64::from));
    let _ = write!(out, ",\"orientation\":{}", snap.orientation().as_u8());
    out.push_str(",\"bits_per_sample\":");
    write_opt_u64(&mut out, snap.bits_per_sample.map(u64::from));
    out.push_str(",\"color_components\":");
    write_opt_u64(&mut out, snap.color_components.map(u64::from));
    out.push_str(",\"encoding_process\":");
    match snap.encoding_process.as_deref() {
        Some(s) => write_json_string(&mut out, s),
        None => out.push_str("null"),
    }
    out.push_str(",\"image_data_hash\":");
    match snap.image_data_hash.as_ref() {
        Some(hash) => {
            let mut hex = String::with_capacity(64);
            for &b in hash {
                hex.push(HEX_DIGITS[(b >> 4) as usize] as char);
                hex.push(HEX_DIGITS[(b & 0x0f) as usize] as char);
            }
            write_json_string(&mut out, &hex);
        }
        None => out.push_str("null"),
    }
    out.push_str(",\"icc_profile_len\":");
    write_opt_u64(&mut out, snap.icc_profile_len.map(|n| n as u64));
    let _ = write!(out, ",\"has_maker_note\":{}", snap.has_maker_note);
    out.push_str(",\"maker_note_len\":");
    write_opt_u64(&mut out, snap.maker_note_len.map(|n| n as u64));
    out.push_str(",\"exif_little_endian\":");
    match snap.exif_little_endian {
        Some(true) => out.push_str("true"),
        Some(false) => out.push_str("false"),
        None => out.push_str("null"),
    }
    out.push_str(",\"entries\":{");
    for (idx, (tag_id, value)) in snap.entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        write_json_string(&mut out, tag_id);
        out.push_str(":[");
        write_json_string(&mut out, value);
        out.push(']');
    }
    out.push_str("}}");
    out
}

const fn format_label(fmt: ImageFormat) -> &'static str {
    match fmt {
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Png => "png",
        ImageFormat::WebP => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Heif => "heif",
        ImageFormat::Avif => "avif",
        ImageFormat::Unknown => "unknown",
    }
}

fn write_opt_u64(out: &mut String, val: Option<u64>) {
    match val {
        Some(n) => {
            let _ = write!(out, "{n}");
        }
        None => out.push_str("null"),
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn catalog_index_of(tag: &TagDef) -> usize {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    // `TAG_CATALOG` is a `pub const` slice, so distinct compilation units may
    // materialize separate read-only copies; never compare element addresses.
    static INDEX_BY_ID: OnceLock<HashMap<&'static str, usize>> = OnceLock::new();
    let map = INDEX_BY_ID.get_or_init(|| {
        albumen_metadata::TAG_CATALOG
            .iter()
            .enumerate()
            .map(|(idx, cand)| (cand.id, idx))
            .collect()
    });
    map.get(tag.id).copied().unwrap_or(usize::MAX)
}

/// # Safety
/// If `len > 0`, `ptr` must be non-null and valid for reads of `len` bytes.
unsafe fn read_utf8_arg<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if len == 0 {
        return Some("");
    }
    if len > isize::MAX as usize || len > MAX_UTF8_ARG_BYTES {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is valid for reads of `len` bytes and bounds were checked.
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).ok()
}

/// # Safety
/// If `out_error` is non-null, it must be valid, aligned, and writable for one `*mut c_char`.
unsafe fn write_opt_error(out_error: *mut *mut c_char, message: &str) {
    if out_error.is_null() {
        return;
    }
    let clean = message.replace('\0', " ");
    if let Ok(c_str) = CString::new(clean) {
        // SAFETY: Caller guarantees `out_error` is non-null, aligned, and writable.
        unsafe { ptr::write(out_error, c_str.into_raw()) };
    }
}

#[cfg(test)]
mod tests;
