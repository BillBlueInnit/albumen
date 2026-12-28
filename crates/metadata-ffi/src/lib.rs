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
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::fs::{self, File};
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "albumen_meta_ffi_{label}_{}_{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self { path: dir }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct HookState {
        before_calls: usize,
        replace_calls: usize,
        fail_before: bool,
    }

    extern "C" fn test_before_replace(ctx: *mut c_void, target: *const u8, len: usize) -> i32 {
        assert!(!ctx.is_null() && !target.is_null() && len > 0);
        // SAFETY: Test passes `&mut HookState` as `ctx`.
        let state = unsafe { &mut *ctx.cast::<HookState>() };
        state.before_calls += 1;
        if state.fail_before { -7 } else { 0 }
    }

    extern "C" fn test_replace_atomic(
        ctx: *mut c_void,
        target: *const u8,
        target_len: usize,
        staged: *const u8,
        staged_len: usize,
    ) -> i32 {
        assert!(!ctx.is_null() && !target.is_null() && !staged.is_null());
        // SAFETY: Test passes `&mut HookState` as `ctx` and Rust passes valid UTF-8 slices.
        let state = unsafe { &mut *ctx.cast::<HookState>() };
        // SAFETY: Rust caller passes readable UTF-8 byte slices.
        let target_s = unsafe { read_utf8_arg(target, target_len) }.expect("valid target utf8");
        // SAFETY: Rust caller passes readable UTF-8 byte slices.
        let staged_s = unsafe { read_utf8_arg(staged, staged_len) }.expect("valid staged utf8");
        state.replace_calls += 1;
        let t_path = Path::new(target_s);
        let s_path = Path::new(staged_s);
        if t_path.exists() {
            let _ = fs::remove_file(t_path);
        }
        if fs::rename(s_path, t_path).is_ok() {
            0
        } else {
            -9
        }
    }

    fn write_bytes_file(path: &Path, bytes: &[u8]) {
        let mut file = File::create(path).expect("create test file");
        file.write_all(bytes).expect("write test bytes");
        file.sync_all().expect("sync test bytes");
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
        let mut inline = [0u8; 4];
        let copy_len = val.len().min(4);
        inline[..copy_len].copy_from_slice(&val[..copy_len]);
        out.extend_from_slice(&inline);
    }

    fn make_minimal_jpeg(orientation: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, 0xD8]); // SOI
        push_jpeg_seg(&mut out, 0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0");

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2A\0");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        push_ifd_entry_le(&mut tiff, 0x0112, 3, 1, &orientation.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        let mut app1 = Vec::from(&b"Exif\0\0"[..]);
        app1.extend_from_slice(&tiff);
        push_jpeg_seg(&mut out, 0xE1, &app1);

        push_jpeg_seg(&mut out, 0xEC, b"CUSTOM-APP12-DATA\x01\x02\x03");
        push_jpeg_seg(&mut out, 0xED, b"Photoshop 3.0\08BIM-KEEP");
        push_jpeg_seg(&mut out, 0xC0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]);
        push_jpeg_seg(&mut out, 0xDA, &[1, 1, 0, 0, 63, 0]);
        out.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0xFF, 0xD9]);
        out
    }

    fn take_owned_string(ptr: *mut c_char) -> String {
        assert!(!ptr.is_null());
        // SAFETY: `ptr` was returned by this library via `CString::into_raw`.
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .expect("owned string utf8")
            .to_owned();
        // SAFETY: Frees pointer exactly once via library allocator.
        unsafe { albumen_metadata_free_string(ptr) };
        text
    }

    #[test]
    fn abi_basics_and_struct_layouts_are_stable() {
        assert_eq!(albumen_metadata_abi_version(), 1);
        assert!(albumen_metadata_tag_count() >= 100);
        assert!(albumen_metadata_supports_write(
            AlbumenImageFormat::Jpeg as u32
        ));
        assert!(albumen_metadata_supports_write(
            AlbumenImageFormat::Png as u32
        ));
        assert!(albumen_metadata_supports_write(
            AlbumenImageFormat::WebP as u32
        ));
        assert!(!albumen_metadata_supports_write(
            AlbumenImageFormat::Gif as u32
        ));
        assert!(!albumen_metadata_supports_write(
            AlbumenImageFormat::Heif as u32
        ));
        assert!(!albumen_metadata_supports_write(
            AlbumenImageFormat::Avif as u32
        ));
        assert_eq!(
            std::mem::size_of::<AlbumenOwnedString>(),
            std::mem::size_of::<*mut c_char>()
        );
        assert_eq!(
            // SAFETY: Static C string returned for every status code.
            unsafe { CStr::from_ptr(albumen_metadata_format_status(0)) }
                .to_str()
                .expect("ascii status"),
            "ok"
        );
        assert_eq!(
            // SAFETY: Static C string returned for status code 13.
            unsafe { CStr::from_ptr(albumen_metadata_format_status(13)) }
                .to_str()
                .expect("ascii status"),
            "cloud placeholder blocked"
        );
    }

    #[test]
    fn tag_get_and_bounds_and_null_guards() {
        let mut def = AlbumenTagDef {
            id: ptr::null(),
            id_len: 0,
            ifd_path: ptr::null(),
            ifd_path_len: 0,
            english_name: ptr::null(),
            english_name_len: 0,
            zh_label: ptr::null(),
            zh_label_len: 0,
            en_label: ptr::null(),
            en_label_len: 0,
            category: 0,
            is_common: false,
            value_kind: 0,
            editability: 0,
            writable_formats_mask: 0,
        };
        assert_eq!(
            // SAFETY: Passing null tests null guard.
            unsafe { albumen_metadata_tag_get(0, ptr::null_mut()) },
            AlbumenMetadataStatus::NullPointer as i32
        );
        assert_eq!(
            // SAFETY: `def` is valid writable stack storage.
            unsafe { albumen_metadata_tag_get(0, &mut def) },
            AlbumenMetadataStatus::Ok as i32
        );
        assert!(!def.id.is_null() && def.id_len > 0);
        let count = albumen_metadata_tag_count();
        assert_eq!(
            // SAFETY: `def` is valid writable stack storage.
            unsafe { albumen_metadata_tag_get(count, &mut def) },
            AlbumenMetadataStatus::OutOfRange as i32
        );
        // SAFETY: Freeing null is explicitly documented as a no-op.
        unsafe { albumen_metadata_free_string(ptr::null_mut()) };
    }

    #[test]
    fn tag_search_matches_zh_en_and_common_only() {
        let mut total = 0usize;
        assert_eq!(
            // SAFETY: Query is null with zero length; `out_indices` null with zero capacity.
            unsafe {
                albumen_metadata_tag_search(ptr::null(), 0, true, ptr::null_mut(), 0, &mut total)
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert!(total > 0 && total < albumen_metadata_tag_count());

        let q = "镜头制造商";
        let mut indices = [0usize; 8];
        let mut zh_total = 0usize;
        assert_eq!(
            // SAFETY: Both buffers are valid for their passed lengths.
            unsafe {
                albumen_metadata_tag_search(
                    q.as_ptr(),
                    q.len(),
                    false,
                    indices.as_mut_ptr(),
                    indices.len(),
                    &mut zh_total,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert!(zh_total >= 1);
        let mut hit = AlbumenTagDef {
            id: ptr::null(),
            id_len: 0,
            ifd_path: ptr::null(),
            ifd_path_len: 0,
            english_name: ptr::null(),
            english_name_len: 0,
            zh_label: ptr::null(),
            zh_label_len: 0,
            en_label: ptr::null(),
            en_label_len: 0,
            category: 0,
            is_common: false,
            value_kind: 0,
            editability: 0,
            writable_formats_mask: 0,
        };
        assert_eq!(
            // SAFETY: `hit` is valid writable stack storage.
            unsafe { albumen_metadata_tag_get(indices[0], &mut hit) },
            AlbumenMetadataStatus::Ok as i32
        );
        // SAFETY: Library guarantees static UTF-8 slice valid for `hit.id_len` bytes.
        let hit_id = unsafe { read_utf8_arg(hit.id.cast::<u8>(), hit.id_len) }.expect("utf8 id");
        assert_eq!(hit_id, "exif.lens_make");
    }

    #[test]
    fn validate_value_and_exposure_time_parsing_round_trip() {
        let mut err: *mut c_char = ptr::null_mut();
        let tag_id = b"exif.iso";
        assert_eq!(
            // SAFETY: Valid input buffers and writable `err` pointer.
            unsafe {
                albumen_metadata_validate_value(
                    tag_id.as_ptr(),
                    tag_id.len(),
                    b"400".as_ptr(),
                    3,
                    &mut err,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert!(err.is_null());

        assert_eq!(
            // SAFETY: Valid input buffers and writable `err` pointer.
            unsafe {
                albumen_metadata_validate_value(
                    tag_id.as_ptr(),
                    tag_id.len(),
                    b"999999".as_ptr(),
                    6,
                    &mut err,
                )
            },
            AlbumenMetadataStatus::OutOfRange as i32
        );
        assert!(!take_owned_string(err).is_empty());

        let (mut num, mut den) = (0u32, 0u32);
        assert_eq!(
            // SAFETY: Valid UTF-8 slice and writable output pointers.
            unsafe {
                albumen_metadata_parse_exposure_time(b"0.008".as_ptr(), 5, &mut num, &mut den)
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert_eq!((num, den), (1, 125));

        assert_eq!(
            // SAFETY: Null pointer with zero length is treated as empty input.
            unsafe { albumen_metadata_parse_exposure_time(ptr::null(), 0, &mut num, &mut den) },
            AlbumenMetadataStatus::InvalidValue as i32
        );
        assert_eq!(
            // SAFETY: Rejects oversized length before creating slice.
            unsafe {
                albumen_metadata_parse_exposure_time(
                    b"1/2".as_ptr(),
                    usize::MAX,
                    &mut num,
                    &mut den,
                )
            },
            AlbumenMetadataStatus::InvalidValue as i32
        );
    }

    #[test]
    fn read_edit_rotate_remove_and_digest_round_trip_on_jpeg() {
        let dir = TempDirGuard::new("roundtrip");
        let path = dir.join("sample.jpg");
        let orig_jpeg = make_minimal_jpeg(1);
        write_bytes_file(&path, &orig_jpeg);
        let expected_writer_digest =
            albumen_metadata::writer::bitstream_blake3(&orig_jpeg, ImageFormat::Jpeg)
                .expect("writer bitstream digest");
        let path_str = path.to_str().expect("utf8 path");

        let mut json_ptr: *mut c_char = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid UTF-8 path buffer and writable `json_ptr`.
            unsafe {
                albumen_metadata_read_file_json(
                    path_str.as_ptr(),
                    path_str.len(),
                    false,
                    &mut json_ptr,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        let json0 = take_owned_string(json_ptr);
        assert!(json0.contains("\"format\":\"jpeg\""), "json0={json0}");
        assert!(json0.contains("\"width\":1"), "json0={json0}");
        assert!(json0.contains("\"height\":1"), "json0={json0}");
        assert!(json0.contains("\"orientation\":1"), "json0={json0}");
        assert!(json0.contains("\"entries\":{"), "json0={json0}");
        let reader_hash0 = json0
            .split("\"image_data_hash\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("reader image_data_hash field")
            .to_owned();
        assert_eq!(reader_hash0.len(), 64);

        let mut state = HookState {
            before_calls: 0,
            replace_calls: 0,
            fail_before: false,
        };
        let hooks = AlbumenHooks {
            ctx: (&mut state as *mut HookState).cast::<c_void>(),
            before_replace: Some(test_before_replace),
            replace_atomic: Some(test_replace_atomic),
        };
        let edits = [
            AlbumenEdit {
                tag_id: b"IFD0:Artist".as_ptr(),
                tag_id_len: b"IFD0:Artist".len(),
                value: b"Alice Zhang".as_ptr(),
                value_len: b"Alice Zhang".len(),
            },
            AlbumenEdit {
                tag_id: b"IFD0:Orientation".as_ptr(),
                tag_id_len: b"IFD0:Orientation".len(),
                value: b"3".as_ptr(),
                value_len: 1,
            },
        ];
        let xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"/></x:xmpmeta><?xpacket end="w"?>"#;
        let mut digest_edit = [0u8; 32];
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let rc =
            // SAFETY: All slices, hooks, digest buffer, and error pointer are valid.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    edits.as_ptr(),
                    edits.len(),
                    xmp.as_ptr(),
                    xmp.len(),
                    &hooks,
                    digest_edit.as_mut_ptr(),
                    &mut err_ptr,
                )
            };
        assert_eq!(rc, AlbumenMetadataStatus::Ok as i32);
        assert!(err_ptr.is_null());
        assert_eq!((state.before_calls, state.replace_calls), (1, 1));
        assert_eq!(digest_edit, expected_writer_digest);
        assert_eq!(
            reader_hash0,
            digest_edit
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "reader image_data_hash and writer bitstream digest must match"
        );

        let mut json_ptr1: *mut c_char = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid UTF-8 path buffer and writable `json_ptr1`.
            unsafe {
                albumen_metadata_read_file_json(
                    path_str.as_ptr(),
                    path_str.len(),
                    false,
                    &mut json_ptr1,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        let json1 = take_owned_string(json_ptr1);
        assert!(json1.contains("\"orientation\":3"), "json1={json1}");
        assert!(
            json1.contains("\"ifd0.artist\":[\"Alice Zhang\"]"),
            "json1={json1}"
        );
        assert!(
            json1.contains(&format!("\"image_data_hash\":\"{reader_hash0}\"")),
            "reader image_data_hash must stay invariant across edit"
        );

        // Rotate 90 CW from orientation 3 -> 8 in D4.
        let mut new_orient = 0u8;
        let mut digest_rot = [0u8; 32];
        assert_eq!(
            // SAFETY: Valid path, hooks, orientation output, digest buffer, and error pointer.
            unsafe {
                albumen_metadata_rotate_file(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    AlbumenRotationStep::Cw90 as u32,
                    false,
                    &hooks,
                    &mut new_orient,
                    digest_rot.as_mut_ptr(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert!(err_ptr.is_null());
        assert_eq!(new_orient, 8);
        assert_eq!(digest_rot, digest_edit);
        assert_eq!((state.before_calls, state.replace_calls), (2, 2));

        // Remove IFD0:Artist via NULL value pointer.
        let remove_edit = [AlbumenEdit {
            tag_id: b"IFD0:Artist".as_ptr(),
            tag_id_len: b"IFD0:Artist".len(),
            value: ptr::null(),
            value_len: 0,
        }];
        assert_eq!(
            // SAFETY: Valid remove edit and buffers.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    remove_edit.as_ptr(),
                    remove_edit.len(),
                    ptr::null(),
                    0,
                    &hooks,
                    digest_rot.as_mut_ptr(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert_eq!(digest_rot, digest_edit);

        let mut json_ptr2: *mut c_char = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid UTF-8 path buffer and writable `json_ptr2`.
            unsafe {
                albumen_metadata_read_file_json(
                    path_str.as_ptr(),
                    path_str.len(),
                    false,
                    &mut json_ptr2,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        let json2 = take_owned_string(json_ptr2);
        assert!(json2.contains("\"orientation\":8"), "json2={json2}");
        assert!(
            !json2.contains("Alice Zhang"),
            "artist should be removed: {json2}"
        );

        // XMP-only update with edit_count == 0 and edits == NULL is permitted.
        assert_eq!(
            // SAFETY: Valid XMP slice and hooks; `edits` intentionally null with count 0.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    ptr::null(),
                    0,
                    xmp.as_ptr(),
                    xmp.len(),
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::Ok as i32
        );
        assert_eq!((state.before_calls, state.replace_calls), (4, 4));
    }

    #[test]
    fn cloud_placeholder_refused_with_code_13_without_opening_disk() {
        let missing = "Z:/nonexistent/cloud_placeholder_item.jpg";
        let mut state = HookState {
            before_calls: 0,
            replace_calls: 0,
            fail_before: false,
        };
        let hooks = AlbumenHooks {
            ctx: (&mut state as *mut HookState).cast::<c_void>(),
            before_replace: Some(test_before_replace),
            replace_atomic: Some(test_replace_atomic),
        };
        let edit = AlbumenEdit {
            tag_id: b"IFD0:Artist".as_ptr(),
            tag_id_len: b"IFD0:Artist".len(),
            value: b"Nobody".as_ptr(),
            value_len: b"Nobody".len(),
        };
        let mut json_ptr: *mut c_char = ptr::null_mut();
        let mut err_ptr: *mut c_char = ptr::null_mut();

        assert_eq!(
            // SAFETY: Valid UTF-8 path and writable `json_ptr`.
            unsafe {
                albumen_metadata_read_file_json(
                    missing.as_ptr(),
                    missing.len(),
                    true,
                    &mut json_ptr,
                )
            },
            AlbumenMetadataStatus::CloudPlaceholderBlocked as i32
        );
        assert!(json_ptr.is_null());

        assert_eq!(
            // SAFETY: Valid edit slice and hooks; format intentionally HEIF to confirm cloud guard runs first.
            unsafe {
                albumen_metadata_apply_edits(
                    missing.as_ptr(),
                    missing.len(),
                    AlbumenImageFormat::Heif as u32,
                    true,
                    &edit,
                    1,
                    ptr::null(),
                    0,
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::CloudPlaceholderBlocked as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid path and hooks.
            unsafe {
                albumen_metadata_rotate_file(
                    missing.as_ptr(),
                    missing.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    AlbumenRotationStep::Cw90 as u32,
                    true,
                    &hooks,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::CloudPlaceholderBlocked as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());
        assert_eq!((state.before_calls, state.replace_calls), (0, 0));
    }

    #[test]
    fn null_guards_unsupported_format_and_hook_failure() {
        let dir = TempDirGuard::new("errors");
        let path = dir.join("guard.jpg");
        write_bytes_file(&path, &make_minimal_jpeg(1));
        let path_str = path.to_str().expect("utf8 path");

        let mut json_ptr: *mut c_char = ptr::null_mut();
        assert_eq!(
            // SAFETY: Tests null path guard.
            unsafe { albumen_metadata_read_file_json(ptr::null(), 0, false, &mut json_ptr) },
            AlbumenMetadataStatus::NullPointer as i32
        );
        assert_eq!(
            // SAFETY: Tests null `out_json` guard.
            unsafe {
                albumen_metadata_read_file_json(
                    path_str.as_ptr(),
                    path_str.len(),
                    false,
                    ptr::null_mut(),
                )
            },
            AlbumenMetadataStatus::NullPointer as i32
        );

        let mut state = HookState {
            before_calls: 0,
            replace_calls: 0,
            fail_before: true,
        };
        let bad_hooks = AlbumenHooks {
            ctx: ptr::null_mut(),
            before_replace: None,
            replace_atomic: Some(test_replace_atomic),
        };
        let edit = AlbumenEdit {
            tag_id: b"IFD0:Artist".as_ptr(),
            tag_id_len: b"IFD0:Artist".len(),
            value: b"Test".as_ptr(),
            value_len: 4,
        };
        let mut err_ptr: *mut c_char = ptr::null_mut();
        assert_eq!(
            // SAFETY: Tests missing callback guard.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    &edit,
                    1,
                    ptr::null(),
                    0,
                    &bad_hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::NullPointer as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        let hooks = AlbumenHooks {
            ctx: (&mut state as *mut HookState).cast::<c_void>(),
            before_replace: Some(test_before_replace),
            replace_atomic: Some(test_replace_atomic),
        };
        let bad_remove = AlbumenEdit {
            tag_id: b"IFD0:Artist".as_ptr(),
            tag_id_len: b"IFD0:Artist".len(),
            value: ptr::null(),
            value_len: 5,
        };
        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Tests null value with non-zero length guard.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    &bad_remove,
                    1,
                    ptr::null(),
                    0,
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::NullPointer as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        // Unsupported HEIF format refused.
        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid buffers.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Heif as u32,
                    false,
                    &edit,
                    1,
                    ptr::null(),
                    0,
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::UnsupportedWriteFormat as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        // Empty edit + null XMP refused.
        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid buffers.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    ptr::null(),
                    0,
                    ptr::null(),
                    0,
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::InvalidValue as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        // Non-null empty XMP packet refused (arch M-09).
        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid non-null pointer with zero length.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    ptr::null(),
                    0,
                    b"".as_ptr(),
                    0,
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::InvalidValue as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        // Hook error propagates cleanly without replacing target.
        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid buffers; hook intentionally returns -7.
            unsafe {
                albumen_metadata_apply_edits(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    false,
                    &edit,
                    1,
                    ptr::null(),
                    0,
                    &hooks,
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::HookFailed as i32
        );
        assert!(take_owned_string(err_ptr).contains("-7"));
        assert_eq!((state.before_calls, state.replace_calls), (1, 0));

        // Invalid rotation step refused.
        err_ptr = ptr::null_mut();
        assert_eq!(
            // SAFETY: Valid buffers.
            unsafe {
                albumen_metadata_rotate_file(
                    path_str.as_ptr(),
                    path_str.len(),
                    AlbumenImageFormat::Jpeg as u32,
                    99,
                    false,
                    &hooks,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut err_ptr,
                )
            },
            AlbumenMetadataStatus::InvalidValue as i32
        );
        assert!(!take_owned_string(err_ptr).is_empty());

        // Invalid UTF-8 path refused.
        let bad_utf8 = [0xFFu8, 0xFEu8];
        assert_eq!(
            // SAFETY: Valid byte slice containing invalid UTF-8.
            unsafe {
                albumen_metadata_read_file_json(
                    bad_utf8.as_ptr(),
                    bad_utf8.len(),
                    false,
                    &mut json_ptr,
                )
            },
            AlbumenMetadataStatus::InvalidValue as i32
        );
    }
}
