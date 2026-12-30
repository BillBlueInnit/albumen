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
        0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
        0xB0,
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
        parsed_png
            .chunks()
            .iter()
            .any(|c| { c.kind() == PNG_CHUNK_ITXT && c.contents().starts_with(PNG_XMP_KEYWORD) })
    );

    // WebP
    let webp_path = dir.path().join("sample.webp");
    let orig_webp = make_minimal_webp_vp8l();
    write_fixture(&webp_path, &orig_webp);
    let webp_digest_before = bitstream_blake3(&orig_webp, ImageFormat::WebP).expect("webp digest");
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
    let parsed_webp = WebP::from_bytes(Bytes::copy_from_slice(&updated_webp)).expect("parse webp");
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
        let err =
            write_metadata_changes(&path, fmt, &[], &hooks).expect_err("format must be refused");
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
    let err =
        apply_transformed_bytes_atomic(&path, ImageFormat::Jpeg, orig_digest, &corrupted, &hooks)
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
    let err =
        apply_metadata_edits(&path, ImageFormat::Jpeg, &req, &hooks).expect_err("out of range lat");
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
