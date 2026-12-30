use super::*;
use img_parts::jpeg::JpegSegment;
use img_parts::png::PngChunk;
use img_parts::riff::{RiffChunk, RiffContent};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn build_sample_tiff() -> Vec<u8> {
    let mut buf = Vec::new();
    let write_u16 = |b: &mut Vec<u8>, v: u16| b.extend_from_slice(&v.to_le_bytes());
    let write_u32 = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());

    // TIFF Header (LE): 8 bytes
    buf.extend_from_slice(b"II");
    write_u16(&mut buf, 42);
    write_u32(&mut buf, 8);

    // IFD0 at offset 8: 4 entries (Make, Orientation, ExifIFD, GPSIFD)
    let ifd0_count = 4u16;
    let ifd0_end = 8 + 2 + usize::from(ifd0_count) * 12 + 4; // 62
    let make_bytes = b"SONY\0";
    let make_off = ifd0_end as u32; // 62
    let exif_ifd_off = (ifd0_end + 8) as u32; // 70 (aligned)

    // ExifIFD: 4 entries (ExposureTime, DateTimeOriginal, MakerNote, ISO)
    let exif_count = 4u16;
    let exif_end = exif_ifd_off as usize + 2 + usize::from(exif_count) * 12 + 4; // 124
    let exp_off = exif_end as u32; // 124 (8 bytes)
    let dt_bytes = b"2026:05:01 14:30:00\0"; // 20 bytes
    let dt_off = exp_off + 8; // 132
    let mn_bytes = b"SONY_MN_DATA_1234"; // 17 bytes
    let mn_off = dt_off + 20; // 152
    let gps_ifd_off = mn_off + 18; // 170

    // GPS IFD: 2 entries (GPSLatitudeRef, GPSLatitude)
    let gps_count = 2u16;
    let gps_end = gps_ifd_off as usize + 2 + usize::from(gps_count) * 12 + 4; // 200
    let lat_off = gps_end as u32; // 200 (24 bytes)

    write_u16(&mut buf, ifd0_count);
    // Make (0x010F), ASCII(2), count 5
    write_u16(&mut buf, 0x010F);
    write_u16(&mut buf, 2);
    write_u32(&mut buf, make_bytes.len() as u32);
    write_u32(&mut buf, make_off);
    // Orientation (0x0112), SHORT(3), count 1, value 6
    write_u16(&mut buf, 0x0112);
    write_u16(&mut buf, 3);
    write_u32(&mut buf, 1);
    write_u16(&mut buf, 6);
    write_u16(&mut buf, 0);
    // ExifIFD pointer (0x8769), LONG(4)
    write_u16(&mut buf, 0x8769);
    write_u16(&mut buf, 4);
    write_u32(&mut buf, 1);
    write_u32(&mut buf, exif_ifd_off);
    // GPSIFD pointer (0x8825), LONG(4)
    write_u16(&mut buf, 0x8825);
    write_u16(&mut buf, 4);
    write_u32(&mut buf, 1);
    write_u32(&mut buf, gps_ifd_off);
    // Next IFD = 0
    write_u32(&mut buf, 0);
    assert_eq!(buf.len(), ifd0_end);

    // Make payload padded to 8 bytes
    buf.extend_from_slice(make_bytes);
    buf.extend_from_slice(&[0, 0, 0]);
    assert_eq!(buf.len(), exif_ifd_off as usize);

    // ExifIFD entries (sorted by tag ID)
    write_u16(&mut buf, exif_count);
    // ExposureTime (0x829A), RATIONAL(5), count 1
    write_u16(&mut buf, 0x829A);
    write_u16(&mut buf, 5);
    write_u32(&mut buf, 1);
    write_u32(&mut buf, exp_off);
    // ISO (0x8827), SHORT(3), count 1, value 400
    write_u16(&mut buf, 0x8827);
    write_u16(&mut buf, 3);
    write_u32(&mut buf, 1);
    write_u16(&mut buf, 400);
    write_u16(&mut buf, 0);
    // DateTimeOriginal (0x9003), ASCII(2), count 20
    write_u16(&mut buf, 0x9003);
    write_u16(&mut buf, 2);
    write_u32(&mut buf, dt_bytes.len() as u32);
    write_u32(&mut buf, dt_off);
    // MakerNote (0x927C), UNDEFINED(7), count 17
    write_u16(&mut buf, 0x927C);
    write_u16(&mut buf, 7);
    write_u32(&mut buf, mn_bytes.len() as u32);
    write_u32(&mut buf, mn_off);
    write_u32(&mut buf, 0);
    assert_eq!(buf.len(), exp_off as usize);

    write_u32(&mut buf, 1);
    write_u32(&mut buf, 125);
    buf.extend_from_slice(dt_bytes);
    buf.extend_from_slice(mn_bytes);
    buf.push(0); // pad to 18 bytes
    assert_eq!(buf.len(), gps_ifd_off as usize);

    // GPS IFD
    write_u16(&mut buf, gps_count);
    // GPSLatitudeRef (0x0001), ASCII(2), count 2, inline "N\0"
    write_u16(&mut buf, 0x0001);
    write_u16(&mut buf, 2);
    write_u32(&mut buf, 2);
    buf.extend_from_slice(b"N\0\0\0");
    // GPSLatitude (0x0002), RATIONAL(5), count 3
    write_u16(&mut buf, 0x0002);
    write_u16(&mut buf, 5);
    write_u32(&mut buf, 3);
    write_u32(&mut buf, lat_off);
    write_u32(&mut buf, 0);
    assert_eq!(buf.len(), lat_off as usize);

    // 35 deg 30 min 0 sec
    write_u32(&mut buf, 35);
    write_u32(&mut buf, 1);
    write_u32(&mut buf, 30);
    write_u32(&mut buf, 1);
    write_u32(&mut buf, 0);
    write_u32(&mut buf, 1);
    buf
}

fn minimal_jpeg_with_exif_and_xmp(tiff: &[u8], xmp: &[u8]) -> Vec<u8> {
    let base: &[u8] = &[
        0xFF, 0xD8, // SOI
        0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x04, 0x03, // SOF0 4x2 3-comp
        0x01, 0x22, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00, // 4:2:0
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, // SOS
        0x3F, 0xFF, 0xD9, // Entropy + EOI
    ];
    let mut jpeg = Jpeg::from_bytes(Bytes::copy_from_slice(base)).expect("parse base jpeg");
    jpeg.set_exif(Some(Bytes::copy_from_slice(tiff)));
    let mut xmp_seg = Vec::from(XMP_JPEG_APP1_HEADER);
    xmp_seg.extend_from_slice(xmp);
    jpeg.segments_mut().insert(
        0,
        JpegSegment::new_with_contents(markers::APP1, Bytes::from(xmp_seg)),
    );
    jpeg.encoder().bytes().to_vec()
}

fn minimal_png_with_exif_and_xmp(tiff: &[u8], xmp: &[u8]) -> Vec<u8> {
    let mut raw = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
    let ihdr_data: [u8; 13] = [
        0, 0, 0, 2, // width = 2
        0, 0, 0, 2, // height = 2
        8, 6, 0, 0, 0, // 8-bit RGBA
    ];
    let crc32_ieee = |kind: &[u8; 4], data: &[u8]| -> u32 {
        let mut crc = !0u32;
        for &b in kind.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    };
    let push_chunk = |out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32_ieee(&kind, data).to_be_bytes());
    };
    push_chunk(&mut raw, *b"IHDR", &ihdr_data);
    push_chunk(
        &mut raw,
        *b"IDAT",
        &[0x78, 0x9C, 0x63, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01],
    );
    push_chunk(&mut raw, *b"IEND", &[]);

    let mut png = Png::from_bytes(Bytes::from(raw)).expect("parse png");
    png.set_exif(Some(Bytes::copy_from_slice(tiff)));
    let mut itxt = Vec::from(XMP_PNG_ITXT_KEYWORD);
    itxt.extend_from_slice(&[0, 0, 0, 0, 0]);
    itxt.extend_from_slice(xmp);
    png.chunks_mut()
        .insert(1, PngChunk::new(*b"iTXt", Bytes::from(itxt)));
    png.encoder().bytes().to_vec()
}

fn minimal_webp_with_exif_and_xmp(tiff: &[u8], xmp: &[u8]) -> Vec<u8> {
    // Minimal lossless VP8L header (width-1=1, height-1=1 -> 2x2) inside RIFF/WEBP.
    let vp8l_payload: [u8; 8] = [0x2F, 0x01, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00];
    let riff_size = 4u32 + 8 + vp8l_payload.len() as u32;
    let mut raw = Vec::new();
    raw.extend_from_slice(b"RIFF");
    raw.extend_from_slice(&riff_size.to_le_bytes());
    raw.extend_from_slice(b"WEBP");
    raw.extend_from_slice(b"VP8L");
    raw.extend_from_slice(&(vp8l_payload.len() as u32).to_le_bytes());
    raw.extend_from_slice(&vp8l_payload);

    let mut webp = WebP::from_bytes(Bytes::from(raw)).expect("build webp");
    webp.set_exif(Some(Bytes::copy_from_slice(tiff)));
    webp.chunks_mut().push(RiffChunk::new(
        *b"XMP ",
        RiffContent::Data(Bytes::copy_from_slice(xmp)),
    ));
    webp.encoder().bytes().to_vec()
}

#[test]
fn reads_jpeg_exif_xmp_derived_tags_and_redacts_gps_in_debug() {
    let tiff = build_sample_tiff();
    let mut xmp = XmpDocument::default();
    xmp.set_property("dc:title", "Kyoto Dusk");
    xmp.set_property("xmp:Rating", "5");
    let xmp_bytes = xmp.serialize_packet().expect("serialize xmp");

    let jpeg_a = minimal_jpeg_with_exif_and_xmp(&tiff, &xmp_bytes);
    let snap = read_bytes_metadata(&jpeg_a, ImageFormat::Unknown).expect("read jpeg");

    assert_eq!(snap.format, ImageFormat::Jpeg);
    assert_eq!(snap.raw_exif.as_deref(), Some(tiff.as_slice()));
    assert!(snap.has_maker_note);
    assert_eq!(snap.maker_note_len, Some(17));
    assert_eq!(snap.exif_little_endian, Some(true));
    assert_eq!(snap.orientation(), Orientation::from_exif(6));
    assert_eq!(snap.get("ifd0.make"), Some("SONY"));
    assert_eq!(
        snap.get("exif.date_time_original"),
        Some("2026:05:01 14:30:00")
    );
    assert_eq!(snap.get("exif.exposure_time"), Some("1/125"));
    assert_eq!(snap.get("exif.iso"), Some("400"));
    assert_eq!(snap.get("xmp.dc.title"), Some("Kyoto Dusk"));
    assert_eq!(snap.get("xmp.xmp.rating"), Some("5"));
    assert_eq!(
        snap.get("file.exif_byte_order"),
        Some("Little-endian (Intel, II)")
    );
    assert_eq!(snap.get("file.bits_per_sample"), Some("8"));
    assert_eq!(snap.get("file.color_components"), Some("3"));
    assert_eq!(
        snap.get("file.ycbcr_sub_sampling"),
        Some("YCbCr4:2:0 (2 2)")
    );
    assert_eq!(snap.get("composite.image_size"), Some("4x2"));
    assert!(snap.get("composite.megapixels").is_some());
    assert_eq!(
        snap.get("composite.image_data_hash").map(str::len),
        Some(64)
    );

    // GPS coordinates are parsed but redacted from Debug.
    assert_eq!(snap.get("gps.latitude"), Some("35.500000"));
    let dbg = format!("{snap:?}");
    assert!(!dbg.contains("35.500000"));
    assert!(dbg.contains("<redacted>"));

    // Modifying metadata must NOT change the compressed bitstream digest.
    let mut xmp2 = XmpDocument::default();
    xmp2.set_property("dc:title", "Different Title");
    let jpeg_b = minimal_jpeg_with_exif_and_xmp(&tiff, &xmp2.serialize_packet().expect("xmp2"));
    let d_a = extract_bitstream_digest(&jpeg_a, ImageFormat::Jpeg).expect("digest a");
    let d_b = extract_bitstream_digest(&jpeg_b, ImageFormat::Jpeg).expect("digest b");
    assert_eq!(d_a, d_b);
    assert_eq!(
        snap.image_data_hash,
        Some(crate::writer::bitstream_blake3(&jpeg_a, ImageFormat::Jpeg).expect("writer jpeg"))
    );
}

#[test]
fn reads_png_and_webp_metadata_and_digests() {
    let tiff = build_sample_tiff();
    let mut xmp = XmpDocument::default();
    xmp.set_property("dc:description", "Test Desc");
    let xmp_bytes = xmp.serialize_packet().expect("xmp");

    let png_bytes = minimal_png_with_exif_and_xmp(&tiff, &xmp_bytes);
    let png_snap = read_bytes_metadata(&png_bytes, ImageFormat::Unknown).expect("read png");
    assert_eq!(png_snap.format, ImageFormat::Png);
    assert_eq!(png_snap.get("ifd0.make"), Some("SONY"));
    assert_eq!(png_snap.get("xmp.dc.description"), Some("Test Desc"));
    assert_eq!(png_snap.get("composite.image_size"), Some("2x2"));
    assert_eq!(
        png_snap.image_data_hash,
        Some(crate::writer::bitstream_blake3(&png_bytes, ImageFormat::Png).expect("writer png"))
    );

    let webp_bytes = minimal_webp_with_exif_and_xmp(&tiff, &xmp_bytes);
    let webp_snap = read_bytes_metadata(&webp_bytes, ImageFormat::Unknown).expect("read webp");
    assert_eq!(webp_snap.format, ImageFormat::WebP);
    assert_eq!(webp_snap.get("ifd0.make"), Some("SONY"));
    assert_eq!(webp_snap.get("xmp.dc.description"), Some("Test Desc"));
    assert_eq!(
        webp_snap.image_data_hash,
        Some(crate::writer::bitstream_blake3(&webp_bytes, ImageFormat::WebP).expect("writer webp"))
    );
}

#[test]
fn image_data_hash_matches_writer_digest_and_skips_readonly_formats() {
    let tiff = build_sample_tiff();
    let xmp_bytes = XmpDocument::default().serialize_packet().expect("xmp");

    for (format, bytes) in [
        (
            ImageFormat::Jpeg,
            minimal_jpeg_with_exif_and_xmp(&tiff, &xmp_bytes),
        ),
        (
            ImageFormat::Png,
            minimal_png_with_exif_and_xmp(&tiff, &xmp_bytes),
        ),
        (
            ImageFormat::WebP,
            minimal_webp_with_exif_and_xmp(&tiff, &xmp_bytes),
        ),
    ] {
        let expected = crate::writer::bitstream_blake3(&bytes, format).expect("writer digest");
        let snap = read_bytes_metadata(&bytes, format).expect("read bytes");
        assert_eq!(snap.image_data_hash, Some(expected), "format {format:?}");
        assert_eq!(
            snap.get("composite.image_data_hash"),
            Some(encode_hex(&expected).as_str()),
            "hex hash for {format:?}"
        );
    }

    for readonly in [
        ImageFormat::Heif,
        ImageFormat::Avif,
        ImageFormat::Gif,
        ImageFormat::Unknown,
    ] {
        let err = extract_bitstream_digest(b"placeholder", readonly)
            .expect_err("readonly format must reject bitstream digest");
        assert_eq!(err.code(), MetadataErrorCode::UnsupportedWriteFormat);
        let snap = read_bytes_metadata(b"placeholder", readonly).expect("graceful read");
        assert_eq!(snap.image_data_hash, None);
        assert_eq!(snap.get("composite.image_data_hash"), None);
    }
}

#[test]
fn refuses_cloud_placeholder_and_handles_corrupt_input_gracefully() {
    let bogus_path = Path::new("Z:\\never-open-cloud\\photo.jpg");
    let err = read_file_metadata(bogus_path, true).expect_err("cloud blocked");
    assert_eq!(err.code(), MetadataErrorCode::CloudPlaceholderBlocked);

    let corrupt = read_bytes_metadata(b"not an image", ImageFormat::Jpeg).expect("graceful");
    assert_eq!(corrupt.format, ImageFormat::Jpeg);
    assert!(corrupt.raw_exif.is_none());
    assert!(corrupt.image_data_hash.is_none());

    let dir = std::env::temp_dir().join(format!(
        "albumen_reader_test_{}_{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("sample.jpg");
    let tiff = build_sample_tiff();
    let bytes = minimal_jpeg_with_exif_and_xmp(&tiff, b"");
    let mut fixture = File::create(&path).expect("create test fixture");
    std::io::Write::write_all(&mut fixture, &bytes).expect("write test fixture");
    drop(fixture);

    let from_disk = read_file_metadata(&path, false).expect("read disk");
    assert_eq!(from_disk.get("ifd0.make"), Some("SONY"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn user_comment_respects_endianness_and_rejects_interior_nul() {
    let mut be_unicode = b"UNICODE\0".to_vec();
    for ch in "京都".encode_utf16() {
        be_unicode.extend_from_slice(&ch.to_be_bytes());
    }
    assert_eq!(
        format_user_comment(&Value::Undefined(be_unicode, 0), false),
        Some("京都".to_owned())
    );

    let mut le_unicode = b"UNICODE\0".to_vec();
    for ch in "Tokyo".encode_utf16() {
        le_unicode.extend_from_slice(&ch.to_le_bytes());
    }
    assert_eq!(
        format_user_comment(&Value::Undefined(le_unicode, 0), true),
        Some("Tokyo".to_owned())
    );

    let spoofed = b"ASCII\0\0\0ok\0{\"ai\":true}".to_vec();
    assert_eq!(
        format_user_comment(&Value::Undefined(spoofed, 0), true),
        None
    );

    let padded = b"ASCII\0\0\0hello\0\0".to_vec();
    assert_eq!(
        format_user_comment(&Value::Undefined(padded, 0), true),
        Some("hello".to_owned())
    );
}

#[test]
fn gps_timestamp_carries_rounded_seconds_and_png_flags_compressed_xmp() {
    let ts = Value::Rational(vec![
        exif::Rational::from((23, 1)),
        exif::Rational::from((59, 1)),
        exif::Rational::from((119, 2)), // 59.5 -> rounds to 60 -> carries to 00:00:00
    ]);
    assert_eq!(format_gps_timestamp(&ts), Some("00:00:00".to_owned()));

    let mut compressed_itxt = Vec::from(XMP_PNG_ITXT_KEYWORD);
    compressed_itxt.extend_from_slice(&[0, 1, 0, 0, 0, 0x78, 0x9C]);
    assert!(matches!(
        extract_png_itxt_xmp(&compressed_itxt),
        PngXmpChunk::Compressed
    ));

    let mut raw_png = minimal_png_with_exif_and_xmp(&build_sample_tiff(), b"");
    let mut png = Png::from_bytes(Bytes::from(std::mem::take(&mut raw_png))).expect("png");
    png.chunks_mut().retain(|c| c.kind() != *b"iTXt");
    png.chunks_mut()
        .insert(1, PngChunk::new(*b"iTXt", Bytes::from(compressed_itxt)));
    let snap = read_bytes_metadata(&png.encoder().bytes(), ImageFormat::Png)
        .expect("read compressed xmp png");
    assert!(snap.has_unreadable_xmp);
    assert!(snap.xmp_packet.is_none());

    // Fallback to EXIF image dimensions when container geometry is absent.
    let mut empty_dim = MetadataSnapshot::default();
    empty_dim
        .entries
        .insert("exif.exif_image_width".to_owned(), "4000".to_owned());
    empty_dim
        .entries
        .insert("exif.exif_image_height".to_owned(), "3000".to_owned());
    populate_composite_entries(&mut empty_dim);
    assert_eq!(empty_dim.width, Some(4000));
    assert_eq!(empty_dim.height, Some(3000));
    assert_eq!(empty_dim.get("composite.image_size"), Some("4000x3000"));
    assert_eq!(empty_dim.get("composite.megapixels"), Some("12.0"));
}

/// A TIFF block with nothing but a `MakerNote`.
fn tiff_with_maker_note(note: &[u8]) -> Vec<u8> {
    let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
    // One entry leads to the Exif directory at 26, whose only entry leads to the note at 44.
    for (tag, kind, count, value) in [
        (0x8769u16, 4u16, 1u32, 26u32),
        (0x927C, 7, note.len() as u32, 44),
    ] {
        tiff.extend(1u16.to_be_bytes());
        tiff.extend(tag.to_be_bytes());
        tiff.extend(kind.to_be_bytes());
        tiff.extend(count.to_be_bytes());
        tiff.extend(value.to_be_bytes());
        tiff.extend(0u32.to_be_bytes());
    }
    assert_eq!(tiff.len(), 44);
    tiff.extend(note);
    tiff
}

#[test]
fn an_iphone_photo_names_the_movie_that_belongs_to_it() {
    use crate::apple::tests::{UUID, note};
    let read = |note: &[u8]| {
        let mut snap = MetadataSnapshot::default();
        populate_from_exif_bytes(&mut snap, tiff_with_maker_note(note));
        assert_eq!(snap.maker_note_len, Some(note.len()));
        snap.live_id
    };
    assert_eq!(read(&note(UUID, false)), LiveId::parse(UUID.as_bytes()));
    assert_eq!(read(b"SONY DSC \0\0\0\0\0\0"), None);
}
