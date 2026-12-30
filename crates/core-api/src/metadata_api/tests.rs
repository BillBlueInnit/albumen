#![forbid(unsafe_code)]
use std::fs::File;
use std::io::Write;

use albumen_metadata::NoopMetadataHooks;
use tempfile::TempDir;

use super::*;

fn build_minimal_jpeg() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0xFF, 0xD8]); // SOI
    out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
    out.extend_from_slice(b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00");
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
    out.extend_from_slice(&[16u8; 64]);
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x0C, 0x00, 0x10, 0x01]);
    out.extend_from_slice(&[0x01, 0x11, 0x00]);
    out.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x00]);
    out.extend_from_slice(&[0u8; 16]);
    out.push(0x00);
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
    out.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

fn build_minimal_heif() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&20u32.to_be_bytes());
    out.extend_from_slice(b"ftypheic");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(b"heic");
    out
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    let mut f = File::create(path).expect("create file");
    f.write_all(bytes).expect("write bytes");
    f.sync_all().expect("sync_all");
}

#[test]
fn search_and_filter_covers_all_modes() {
    let vals = [
        TagValue {
            tag_id: "ifd0.artist",
            value: "Alice",
        },
        TagValue {
            tag_id: "ifd0.make",
            value: "Fujifilm",
        },
    ];
    let mut modified = BTreeSet::new();
    modified.insert("ifd0.artist".to_owned());

    let populated =
        MetadataService::search_and_filter("", MetadataFilterMode::Populated, &vals, &modified);
    assert_eq!(populated.len(), 2);

    let only_modified =
        MetadataService::search_and_filter("", MetadataFilterMode::Modified, &vals, &modified);
    assert_eq!(only_modified.len(), 1);
    assert_eq!(only_modified[0].id, "ifd0.artist");

    let by_val =
        MetadataService::search_and_filter("fujifilm", MetadataFilterMode::All, &vals, &modified);
    assert!(by_val.iter().any(|t| t.id == "ifd0.make"));

    let empty = MetadataService::search_and_filter("", MetadataFilterMode::Empty, &vals, &modified);
    assert!(!empty.iter().any(|t| t.id == "ifd0.artist"));
    assert_eq!(
        empty.len() + populated.len(),
        MetadataService::catalog().len()
    );
}

#[test]
fn jpeg_edit_rekeys_library_updates_existing_sidecar_and_clears_stale_orientation() {
    let tmp = TempDir::new().unwrap();
    let mut lib = LibraryDb::open(
        &tmp.path().join("data/library.db"),
        &tmp.path().join("backups"),
    )
    .unwrap();
    let jpg_path = tmp.path().join("photo.jpg");
    let raw_jpg = build_minimal_jpeg();
    write_bytes(&jpg_path, &raw_jpg);
    let old_hash = compute_content_hash(&jpg_path, raw_jpg.len() as u64, false).unwrap();

    lib.set_favorite(old_hash, true, 100).unwrap();
    lib.upsert_override(old_hash, "ifd0.orientation", r#""8""#, None, 100)
        .unwrap();

    let suppressor = Arc::new(SelfWriteSuppressor::new());
    let hooks = PlatformMetadataHooks::new(Arc::clone(&suppressor));

    let initial = MetadataService::load_snapshot(
        &jpg_path,
        ImageFormat::Jpeg,
        Some(old_hash),
        false,
        TagLocale::En,
        Some(&lib),
    )
    .unwrap();
    let orig_digest = initial.image_data_hash;

    // First edit creates sidecar + updates file + re-keys library.db.
    let edits = [
        MetadataEdit {
            tag_id: "ifd0.artist".to_owned(),
            value: Some("Alice".to_owned()),
            prev_value: None,
        },
        MetadataEdit {
            tag_id: "xmp.dc.title".to_owned(),
            value: Some("Kyoto Dusk".to_owned()),
            prev_value: None,
        },
    ];
    let (dest, new_hash_opt) = MetadataService::apply_edits_with_rekey(
        &ApplyEditsRequest {
            target: &jpg_path,
            format: ImageFormat::Jpeg,
            is_cloud_placeholder: false,
            content_hash: Some(old_hash),
            edits: &edits,
            write_xmp_sidecar: true,
            now_ms: 1000,
        },
        &mut lib,
        &hooks,
    )
    .unwrap();
    assert_eq!(dest, WriteDestination::InPlaceFile);
    let new_hash = new_hash_opt.unwrap();
    assert_ne!(new_hash, old_hash);
    assert!(lib.is_favorite(new_hash).unwrap());
    assert!(suppressor.is_suppressed(&jpg_path));

    // Second edit without explicit write_xmp_sidecar must still update existing sidecar!
    let update_title = [MetadataEdit {
        tag_id: "xmp.dc.title".to_owned(),
        value: Some("Kyoto Night".to_owned()),
        prev_value: None,
    }];
    let (_, h2) = MetadataService::apply_edits_with_rekey(
        &ApplyEditsRequest {
            target: &jpg_path,
            format: ImageFormat::Jpeg,
            is_cloud_placeholder: false,
            content_hash: Some(new_hash),
            edits: &update_title,
            write_xmp_sidecar: false,
            now_ms: 1005,
        },
        &mut lib,
        &hooks,
    )
    .unwrap();
    let h2 = h2.unwrap();
    let sidecar_doc = read_sidecar(&jpg_path, false).unwrap().unwrap();
    assert_eq!(sidecar_doc.property("dc:title"), Some("Kyoto Night"));

    // Rotate on writable JPEG reads file base (1 -> 6) and clears stale DB override ("8").
    let (rotated, rot_dest, h3) = MetadataService::rotate_item_with_rekey(
        &jpg_path,
        Some(h2),
        ImageFormat::Jpeg,
        RotationStep::Cw90,
        false,
        1010,
        &mut lib,
        &hooks,
    )
    .unwrap();
    assert_eq!(rotated, Orientation::from_exif(6));
    assert_eq!(rot_dest, WriteDestination::InPlaceFile);
    let h3 = h3.unwrap();
    assert!(
        lib.list_overrides(h3)
            .unwrap()
            .iter()
            .all(|r| r.field_key != "ifd0.orientation")
    );

    let after = MetadataService::load_snapshot(
        &jpg_path,
        ImageFormat::Jpeg,
        Some(h3),
        false,
        TagLocale::En,
        Some(&lib),
    )
    .unwrap();
    assert_eq!(after.image_data_hash, orig_digest);
    assert_eq!(after.orientation, Orientation::from_exif(6));
    assert_eq!(
        after
            .fields
            .iter()
            .find(|f| f.tag_id == "xmp.dc.title")
            .unwrap()
            .value,
        "Kyoto Night"
    );
}

#[test]
fn rejects_clearing_readonly_tags_and_writes_tombstone_for_readonly_container() {
    let tmp = TempDir::new().unwrap();
    let mut lib = LibraryDb::open(
        &tmp.path().join("data/library.db"),
        &tmp.path().join("backups"),
    )
    .unwrap();
    let hash = ContentHash([7u8; 32]);
    let path = tmp.path().join("shot.heic");
    let original = build_minimal_heif();
    write_bytes(&path, &original);
    let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));

    // Clearing a read-only derived tag must fail cleanly.
    let ro_err = MetadataService::apply_edits(
        &ApplyEditsRequest {
            target: &path,
            format: ImageFormat::Heif,
            is_cloud_placeholder: false,
            content_hash: Some(hash),
            edits: &[MetadataEdit {
                tag_id: "composite.image_size".to_owned(),
                value: None,
                prev_value: None,
            }],
            write_xmp_sidecar: false,
            now_ms: 150,
        },
        &mut lib,
        &hooks,
    )
    .unwrap_err();
    assert!(matches!(
        ro_err,
        MetadataApiError::Metadata {
            code: MetadataErrorCode::ReadOnlyTag,
            ..
        }
    ));

    // Write sidecar value, then clear via tombstone -> load_snapshot must stay empty.
    let dest = MetadataService::apply_edits(
        &ApplyEditsRequest {
            target: &path,
            format: ImageFormat::Heif,
            is_cloud_placeholder: false,
            content_hash: Some(hash),
            edits: &[MetadataEdit {
                tag_id: "xmp.dc.title".to_owned(),
                value: Some("Alpine Dawn".to_owned()),
                prev_value: None,
            }],
            write_xmp_sidecar: true,
            now_ms: 200,
        },
        &mut lib,
        &hooks,
    )
    .unwrap();
    assert_eq!(
        dest,
        WriteDestination::LibraryOverride {
            sidecar_written: true
        }
    );
    assert_eq!(fs::read(&path).unwrap(), original);

    MetadataService::apply_edits(
        &ApplyEditsRequest {
            target: &path,
            format: ImageFormat::Heif,
            is_cloud_placeholder: false,
            content_hash: Some(hash),
            edits: &[MetadataEdit {
                tag_id: "xmp.dc.title".to_owned(),
                value: None,
                prev_value: Some("Alpine Dawn".to_owned()),
            }],
            write_xmp_sidecar: false,
            now_ms: 250,
        },
        &mut lib,
        &hooks,
    )
    .unwrap();

    let loaded = MetadataService::load_snapshot(
        &path,
        ImageFormat::Heif,
        Some(hash),
        false,
        TagLocale::En,
        Some(&lib),
    )
    .unwrap();
    let title = loaded
        .fields
        .iter()
        .find(|f| f.tag_id == "xmp.dc.title")
        .unwrap();
    assert_eq!(title.value, "");
    assert!(title.is_modified);
    assert_eq!(title.source, MetadataValueSource::LibraryOverride);
}

#[test]
fn refuses_cloud_placeholders_and_compressed_unreadable_xmp() {
    let tmp = TempDir::new().unwrap();
    let mut lib = LibraryDb::open(
        &tmp.path().join("data/library.db"),
        &tmp.path().join("backups"),
    )
    .unwrap();
    let hash = ContentHash([11u8; 32]);
    let missing_cloud = Path::new(r"Z:\never-open-cloud\private.jpg");

    assert!(matches!(
        MetadataService::load_snapshot(
            missing_cloud,
            ImageFormat::Jpeg,
            Some(hash),
            true,
            TagLocale::En,
            Some(&lib),
        ),
        Err(MetadataApiError::CloudPlaceholderBlocked)
    ));
    assert!(matches!(
        MetadataService::apply_edits(
            &ApplyEditsRequest {
                target: missing_cloud,
                format: ImageFormat::Jpeg,
                is_cloud_placeholder: true,
                content_hash: Some(hash),
                edits: &[],
                write_xmp_sidecar: true,
                now_ms: 100,
            },
            &mut lib,
            &NoopMetadataHooks,
        ),
        Err(MetadataApiError::CloudPlaceholderBlocked)
    ));
    assert!(matches!(
        MetadataService::rotate_item(
            missing_cloud,
            Some(hash),
            ImageFormat::Jpeg,
            RotationStep::Cw90,
            true,
            100,
            &mut lib,
            &NoopMetadataHooks,
        ),
        Err(MetadataApiError::CloudPlaceholderBlocked)
    ));

    // Compressed PNG iTXt XMP chunk (with valid IEEE CRC-32) -> must set
    // has_unreadable_xmp and refuse overwrite.
    let crc32_ieee = |kind: &[u8; 4], data: &[u8]| -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in kind.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    };
    let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
    let mut push_chunk = |kind: [u8; 4], data: &[u8]| {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        png.extend_from_slice(&kind);
        png.extend_from_slice(data);
        png.extend_from_slice(&crc32_ieee(&kind, data).to_be_bytes());
    };
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&1u32.to_be_bytes());
    ihdr[4..8].copy_from_slice(&1u32.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 2;
    push_chunk(*b"IHDR", &ihdr);
    let mut itxt = b"XML:com.adobe.xmp\0".to_vec();
    itxt.extend_from_slice(&[1, 0, 0, 0]); // compression_flag = 1
    itxt.extend_from_slice(b"\x78\x9c\x03\x00\x00\x00\x00\x01");
    push_chunk(*b"iTXt", &itxt);
    push_chunk(
        *b"IDAT",
        &[0x08, 0x1d, 0x01, 0x04, 0x00, 0xfb, 0xff, 0, 0, 0, 0],
    );
    push_chunk(*b"IEND", &[]);

    let png_path = tmp.path().join("compressed_xmp.png");
    write_bytes(&png_path, &png);
    let err = MetadataService::apply_edits(
        &ApplyEditsRequest {
            target: &png_path,
            format: ImageFormat::Png,
            is_cloud_placeholder: false,
            content_hash: None,
            edits: &[MetadataEdit {
                tag_id: "xmp.dc.title".to_owned(),
                value: Some("Should Fail".to_owned()),
                prev_value: None,
            }],
            write_xmp_sidecar: false,
            now_ms: 300,
        },
        &mut lib,
        &NoopMetadataHooks,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        MetadataApiError::Metadata {
            code: MetadataErrorCode::UnsupportedWriteFormat,
            ..
        }
    ));
}

#[test]
fn macos_dataless_flag_matches_only_uf_dataless_bit() {
    assert!(!is_macos_dataless_flags(0));
    assert!(!is_macos_dataless_flags(0x0000_0002));
    assert!(is_macos_dataless_flags(0x4000_0000));
    assert!(is_macos_dataless_flags(0x4000_0002));
}
