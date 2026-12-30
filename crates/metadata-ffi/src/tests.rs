#![deny(unsafe_op_in_unsafe_fn)]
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
        unsafe { albumen_metadata_parse_exposure_time(b"0.008".as_ptr(), 5, &mut num, &mut den) },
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
            albumen_metadata_parse_exposure_time(b"1/2".as_ptr(), usize::MAX, &mut num, &mut den)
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
            albumen_metadata_read_file_json(path_str.as_ptr(), path_str.len(), false, &mut json_ptr)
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
            albumen_metadata_read_file_json(missing.as_ptr(), missing.len(), true, &mut json_ptr)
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
            albumen_metadata_read_file_json(bad_utf8.as_ptr(), bad_utf8.len(), false, &mut json_ptr)
        },
        AlbumenMetadataStatus::InvalidValue as i32
    );
}
