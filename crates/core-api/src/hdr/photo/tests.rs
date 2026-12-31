use std::fs::File;
use std::io::Write;
use std::path::Path;

use albumen_decode::{DecodeRequest, Decoder, JpegDecoder, PngDecoder};
use albumen_jobs::{PoisonJournal, read_unmatched_begins};
use albumen_model::ImageFormat;
use albumen_thumb::encode_srgb_jpeg;

use super::apple::{
    apple_headroom_from_tags, apply_apple_gain_map, bt709_to_linear,
    extract_apple_headroom_from_exif, parse_apple_makernote_hdr_tags,
};
use super::color::{
    BT2020_TO_BT709, Bt2390Eetf, F16_ONE, P3_TO_BT709, REFERENCE_WHITE_NITS, apply_eetf_in_place,
    f16_to_f32, f32_to_f16, hlg_inverse_oetf, hlg_ootf_1000, icc_to_bt709_matrix, luma_bt709,
    mat3_mul, pq_eotf, pq_inverse_eotf, srgb_to_linear,
};
use super::gainmap::{
    BaseImage, XmpHdrGmResult, parse_iso21496_payload, parse_tmap_payload, parse_ultrahdr_xmp,
    xmp_gain_map_item_length,
};
use super::isobmff::parse_isobmff_hdr;
use super::{HDR_POISON_SCOPE, HdrKind, kind, load, load_with_journal};
use crate::viewer::{ViewerError, poison_key};

fn write_bytes(path: &Path, bytes: &[u8]) {
    let mut f = File::create(path).expect("create fixture");
    f.write_all(bytes).expect("write fixture");
    f.sync_all().expect("sync fixture");
}

fn jpeg_segment(marker: u8, body: &[u8]) -> Vec<u8> {
    let len = (body.len() as u16 + 2).to_be_bytes();
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&[0xFF, marker, len[0], len[1]]);
    out.extend_from_slice(body);
    out
}

fn exif_orientation_segment(orientation: u16) -> Vec<u8> {
    let mut body = b"Exif\0\0MM\0*\0\0\0\x08".to_vec();
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&0x0112u16.to_be_bytes());
    body.extend_from_slice(&3u16.to_be_bytes()); // SHORT
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&orientation.to_be_bytes());
    body.extend_from_slice(&[0, 0]);
    body.extend_from_slice(&0u32.to_be_bytes());
    jpeg_segment(0xE1, &body)
}

fn exif_tiff_orientation(orientation: u16) -> Vec<u8> {
    let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&0x0112u16.to_be_bytes());
    tiff.extend_from_slice(&3u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&orientation.to_be_bytes());
    tiff.extend_from_slice(&[0, 0]);
    tiff.extend_from_slice(&0u32.to_be_bytes());
    tiff
}

/// Builds a CIPA DC-007 MPF APP2 segment pointing to a secondary JPEG immediately
/// following `primary_len`.
fn build_mpf_segment(primary_size: usize, secondary_size: usize, rel_offset: usize) -> Vec<u8> {
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM\0*");
    tiff.extend_from_slice(&8u32.to_be_bytes()); // IFD offset
    tiff.extend_from_slice(&3u16.to_be_bytes()); // 3 entries
    // Tag 0xB000 Version "0100"
    tiff.extend_from_slice(&0xB000u16.to_be_bytes());
    tiff.extend_from_slice(&7u16.to_be_bytes());
    tiff.extend_from_slice(&4u32.to_be_bytes());
    tiff.extend_from_slice(b"0100");
    // Tag 0xB001 NumberOfImages = 2
    tiff.extend_from_slice(&0xB001u16.to_be_bytes());
    tiff.extend_from_slice(&4u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&2u32.to_be_bytes());
    // Tag 0xB002 MPEntry (32 bytes at offset 50 = 8 + 2 + 3*12 + 4)
    tiff.extend_from_slice(&0xB002u16.to_be_bytes());
    tiff.extend_from_slice(&7u16.to_be_bytes());
    tiff.extend_from_slice(&32u32.to_be_bytes());
    tiff.extend_from_slice(&50u32.to_be_bytes());
    // Next IFD = 0
    tiff.extend_from_slice(&0u32.to_be_bytes());
    assert_eq!(tiff.len(), 50);
    // Entry 0 (primary)
    tiff.extend_from_slice(&0x0003_0000u32.to_be_bytes());
    tiff.extend_from_slice(&(primary_size as u32).to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());
    // Entry 1 (secondary gain map)
    tiff.extend_from_slice(&0u32.to_be_bytes());
    tiff.extend_from_slice(&(secondary_size as u32).to_be_bytes());
    tiff.extend_from_slice(&(rel_offset as u32).to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());

    let mut body = b"MPF\0".to_vec();
    body.extend_from_slice(&tiff);
    jpeg_segment(0xE2, &body)
}

fn assemble_gain_map_jpeg(
    base_jpeg: &[u8],
    primary_apps: &[Vec<u8>],
    secondary_jpeg: &[u8],
) -> Vec<u8> {
    assert!(base_jpeg.starts_with(&[0xFF, 0xD8]));
    let mut primary = Vec::new();
    primary.extend_from_slice(&[0xFF, 0xD8]);
    let mut mpf_insert_at = primary.len();
    for app in primary_apps {
        primary.extend_from_slice(app);
        mpf_insert_at = primary.len();
    }
    // Dummy MPF segment of fixed length (4 + 4 + 82 = 90 bytes) to compute exact offset.
    let placeholder_mpf = build_mpf_segment(0, 0, 0);
    let mpf_tiff_start = mpf_insert_at + 4 + 4; // marker+len (4) + "MPF\0" (4)
    let total_primary_len = primary.len() + placeholder_mpf.len() + (base_jpeg.len() - 2);
    let rel_offset = total_primary_len - mpf_tiff_start;
    let mpf = build_mpf_segment(total_primary_len, secondary_jpeg.len(), rel_offset);
    assert_eq!(mpf.len(), placeholder_mpf.len());

    primary.extend_from_slice(&mpf);
    primary.extend_from_slice(&base_jpeg[2..]);
    assert_eq!(primary.len(), total_primary_len);
    primary.extend_from_slice(secondary_jpeg);
    primary
}

fn inject_jpeg_apps(jpeg: &[u8], apps: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0xFF, 0xD8]);
    for app in apps {
        out.extend_from_slice(app);
    }
    out.extend_from_slice(&jpeg[2..]);
    out
}

type IsoChannel = (i32, u32, i32, u32, u32, u32, i32, u32, i32, u32);

fn make_iso21496_payload(
    min_ver: u16,
    writer_ver: u16,
    flags: u8,
    base_hr: (u32, u32),
    alt_hr: (u32, u32),
    channels: &[IsoChannel],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&min_ver.to_be_bytes());
    out.extend_from_slice(&writer_ver.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(&base_hr.0.to_be_bytes());
    out.extend_from_slice(&base_hr.1.to_be_bytes());
    out.extend_from_slice(&alt_hr.0.to_be_bytes());
    out.extend_from_slice(&alt_hr.1.to_be_bytes());
    for &(gmin_n, gmin_d, gmax_n, gmax_d, gam_n, gam_d, bo_n, bo_d, ao_n, ao_d) in channels {
        out.extend_from_slice(&gmin_n.to_be_bytes());
        out.extend_from_slice(&gmin_d.to_be_bytes());
        out.extend_from_slice(&gmax_n.to_be_bytes());
        out.extend_from_slice(&gmax_d.to_be_bytes());
        out.extend_from_slice(&gam_n.to_be_bytes());
        out.extend_from_slice(&gam_d.to_be_bytes());
        out.extend_from_slice(&bo_n.to_be_bytes());
        out.extend_from_slice(&bo_d.to_be_bytes());
        out.extend_from_slice(&ao_n.to_be_bytes());
        out.extend_from_slice(&ao_d.to_be_bytes());
    }
    out
}

fn iso21496_app2(payload: &[u8]) -> Vec<u8> {
    let mut body = b"urn:iso:std:iso:ts:21496:-1\0".to_vec();
    body.extend_from_slice(payload);
    jpeg_segment(0xE2, &body)
}

fn xmp_app1(xmp: &str) -> Vec<u8> {
    let mut body = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    body.extend_from_slice(xmp.as_bytes());
    jpeg_segment(0xE1, &body)
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    assert!(data.len() <= u16::MAX as usize);
    let len = data.len() as u16;
    let mut out = Vec::with_capacity(data.len() + 11);
    out.extend_from_slice(&[0x78, 0x01, 0x01]); // zlib header + final stored block
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn encode_png_16(
    width: u32,
    height: u32,
    color: png::ColorType,
    cicp: Option<[u8; 4]>,
    exif: Option<&[u8]>,
    icc: Option<&[u8]>,
    samples: &[u16],
) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Sixteen);
        let mut writer = enc.write_header().expect("png header");
        if let Some(c) = cicp {
            writer
                .write_chunk(png::chunk::ChunkType(*b"cICP"), &c)
                .expect("cICP chunk");
        }
        if let Some(e) = exif {
            writer
                .write_chunk(png::chunk::ChunkType(*b"eXIf"), e)
                .expect("eXIf chunk");
        }
        if let Some(profile) = icc {
            // Valid zlib-compressed iCCP chunk so cICP precedence is tested against a valid chunk.
            let mut body = b"srgb\0\0".to_vec();
            body.extend_from_slice(&zlib_stored(profile));
            writer
                .write_chunk(png::chunk::ChunkType(*b"iCCP"), &body)
                .expect("iCCP chunk");
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|v| v.to_be_bytes()).collect();
        writer.write_image_data(&bytes).expect("png data");
    }
    out
}

fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn make_full_box(kind: &[u8; 4], version: u8, flags: [u8; 3], payload: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(4 + payload.len());
    inner.push(version);
    inner.extend_from_slice(&flags);
    inner.extend_from_slice(payload);
    make_box(kind, &inner)
}

#[test]
fn f16_conversion_handles_special_values_subnormals_and_ties_to_even() {
    assert_eq!(f32_to_f16(0.0), 0x0000);
    assert_eq!(f32_to_f16(-0.0), 0x0000);
    assert_eq!(f32_to_f16(1.0), F16_ONE);
    assert_eq!(f32_to_f16(-1.0), 0xBC00);
    assert_eq!(f32_to_f16(65_504.0), 0x7BFF);
    assert_eq!(f32_to_f16(-65_504.0), 0xFBFF);
    assert_eq!(f32_to_f16(100_000.0), 0x7BFF);
    assert_eq!(f32_to_f16(f32::INFINITY), 0x7BFF);
    assert_eq!(f32_to_f16(f32::NEG_INFINITY), 0xFBFF);
    assert_eq!(f32_to_f16(f32::NAN), 0x0000);

    // Subnormal boundaries and round-to-nearest-even.
    let min_sub = 2.0_f32.powi(-24);
    assert_eq!(f32_to_f16(min_sub), 0x0001);
    assert_eq!(f16_to_f32(0x0001), min_sub);
    assert_eq!(f32_to_f16(2.0_f32.powi(-25)), 0x0000); // exact tie to even (0)
    assert_eq!(f32_to_f16(2.0_f32.powi(-25) * 3.0), 0x0002); // exact tie to even (2)
    assert_eq!(f32_to_f16(2.0_f32.powi(-14)), 0x0400); // smallest normal
    assert_eq!(f32_to_f16(2.0_f32.powi(-14) - 2.0_f32.powi(-25)), 0x0400); // rounds up to normal
    assert_eq!(f32_to_f16(1.0 + 2.0_f32.powi(-11)), 0x3C00); // tie to even
    assert_eq!(f32_to_f16(1.0 + 3.0 * 2.0_f32.powi(-11)), 0x3C02); // tie to even
}

#[test]
fn bt2100_pq_hlg_and_matrices_match_spec() {
    assert!((pq_eotf(0.0) - 0.0).abs() < 1e-6);
    assert!((pq_eotf(1.0) - 10_000.0).abs() < 1e-2);
    let pq_203 = pq_inverse_eotf(REFERENCE_WHITE_NITS);
    assert!((pq_203 - 0.580_69).abs() < 2e-4, "pq_203={pq_203}");
    assert!((pq_eotf(pq_203) - REFERENCE_WHITE_NITS).abs() < 1e-2);

    // HLG reference display (1000 cd/m², γ = 1.2): 0.75 -> ~203 cd/m², 1.0 -> 1000 cd/m².
    let s75 = hlg_inverse_oetf(0.75);
    let hlg_75 = hlg_ootf_1000([s75, s75, s75], [0.2627, 0.6780, 0.0593]);
    assert!((hlg_75[0] - REFERENCE_WHITE_NITS).abs() < 1.5, "{hlg_75:?}");
    let s100 = hlg_inverse_oetf(1.0);
    let hlg_100 = hlg_ootf_1000([s100, s100, s100], [0.2627, 0.6780, 0.0593]);
    assert!((hlg_100[0] - 1000.0).abs() < 1e-2, "{hlg_100:?}");

    // Neutral gray invariant under BT.2020 -> BT.709 and Display-P3 -> BT.709.
    let g2020 = mat3_mul(BT2020_TO_BT709, [1.0, 1.0, 1.0]);
    let gp3 = mat3_mul(P3_TO_BT709, [1.0, 1.0, 1.0]);
    for c in g2020.into_iter().chain(gp3) {
        assert!((c - 1.0).abs() < 1e-5, "{c}");
    }
    // Wide-gamut primary green in BT.2020 produces negative R in extended BT.709.
    let green_2020 = mat3_mul(BT2020_TO_BT709, [0.0, 1.0, 0.0]);
    assert!(green_2020[0] < -0.5);
    // Pure Display-P3 red produces negative G/B in extended BT.709.
    let red_p3 = mat3_mul(P3_TO_BT709, [1.0, 0.0, 0.0]);
    assert!(red_p3[1] < -0.04 && red_p3[2] < -0.01);
}

#[test]
fn bt2390_eetf_passes_through_within_headroom_and_preserves_hue_when_compressing() {
    // Sufficient headroom: untouched bit-for-bit.
    let orig = [[0.5, 0.5, 0.5], [1.0, 1.0, 1.0], [3.0, 1.5, 0.5]];
    let mut fits = orig;
    let peak = apply_eetf_in_place(&mut fits, 4.0);
    assert_eq!(fits, orig);
    assert!((peak - luma_bt709(orig[2])).abs() < 1e-5);

    // Bright content compressed to headroom = 2.0: peak <= 2.0, hue ratio invariant,
    // negative wide-gamut component remains negative and proportional.
    assert!(Bt2390Eetf::new(203.0 * 1.5, 203.0 * 2.0).is_none());
    let mut bright = [
        [0.5, 0.5, 0.5],  // strictly below KS (101.5 nits < ~188 nits): untouched bit-for-bit
        [8.0, 2.0, -0.5], // wide-gamut bright highlight
        [10.0, 10.0, 10.0],
        [1.0, 1.0, 1.0], // diffuse white: compare directly to BT.2390-11 §5.4.1 spline
    ];
    let ratio_rg_before = bright[1][0] / bright[1][1];
    let ratio_bg_before = bright[1][2] / bright[1][1];
    let expected_white = Bt2390Eetf::new(10.0 * 203.0, 2.0 * 203.0)
        .unwrap()
        .map_luminance(1.0);
    let peak_out = apply_eetf_in_place(&mut bright, 2.0);
    assert!(peak_out <= 2.0 + 1e-5, "peak_out={peak_out}");
    assert_eq!(bright[0], [0.5, 0.5, 0.5]);
    assert!(
        (bright[3][0] - expected_white).abs() < 1e-5,
        "diffuse white={:?}",
        bright[3]
    );
    assert!(bright[2][0] <= 2.0 + 1e-4);
    assert!(bright[1][2] < 0.0);
    assert!(((bright[1][0] / bright[1][1]) - ratio_rg_before).abs() < 1e-5);
    assert!(((bright[1][2] / bright[1][1]) - ratio_bg_before).abs() < 1e-5);
}

#[test]
fn headroom_at_or_below_one_returns_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pq.png");
    let png = encode_png_16(
        1,
        1,
        png::ColorType::Rgb,
        Some([9, 16, 0, 1]),
        None,
        None,
        &[38055; 3],
    );
    write_bytes(&path, &png);
    for h in [1.0, 0.99, 0.0, -3.0, f32::NAN, f32::NEG_INFINITY] {
        assert!(
            load(&path, None, h, &|| false).unwrap().is_none(),
            "headroom={h}"
        );
    }
}

#[test]
fn png_pq_and_hlg_cicp_decode_accurately_and_respect_precedence() {
    let dir = tempfile::tempdir().unwrap();
    // 16-bit BT.2020 full-range PQ PNG with 0, 203 nits, 1000 nits, and wide-gamut green.
    let pq_203 = (pq_inverse_eotf(203.0) * 65535.0).round() as u16;
    let pq_1000 = (pq_inverse_eotf(1000.0) * 65535.0).round() as u16;
    let samples = [
        0, 0, 0, 1000, // black, alpha ignored -> 1.0
        pq_203, pq_203, pq_203, 32768, // diffuse white = 1.0
        pq_1000, pq_1000, pq_1000, 50000, // highlight ~4.926
        0, pq_203, 0, 65535, // wide-gamut BT.2020 green -> negative R
    ];
    let pq_path = dir.path().join("pq16.png");
    let pq_bytes = encode_png_16(
        4,
        1,
        png::ColorType::Rgba,
        Some([9, 16, 0, 1]),
        None,
        Some(b"ignored-bogus-icc"),
        &samples,
    );
    write_bytes(&pq_path, &pq_bytes);
    assert_eq!(kind(&pq_path), Some(HdrKind::Pq));

    // Sufficient headroom (6.0): untouched linear values.
    let photo = load(&pq_path, None, 6.0, &|| false).unwrap().unwrap();
    assert_eq!((photo.width, photo.height), (4, 1));
    assert_eq!(photo.full_size, (4, 1));
    let px = |i: usize| -> [f32; 4] {
        [
            f16_to_f32(photo.pixels[i * 4]),
            f16_to_f32(photo.pixels[i * 4 + 1]),
            f16_to_f32(photo.pixels[i * 4 + 2]),
            f16_to_f32(photo.pixels[i * 4 + 3]),
        ]
    };
    assert!(px(0)[0].abs() < 1e-4 && px(0)[3] == 1.0);
    assert!((px(1)[0] - 1.0).abs() < 5e-3 && px(1)[3] == 1.0);
    assert!((px(2)[0] - 1000.0 / 203.0).abs() < 0.02 && px(2)[3] == 1.0);
    assert!(px(3)[0] < -0.5 && px(3)[3] == 1.0);
    assert!((photo.peak - 1000.0 / 203.0).abs() < 0.02);

    // Lower headroom (2.5): BT.2390 compresses peak to <= 2.5.
    let compressed = load(&pq_path, None, 2.5, &|| false).unwrap().unwrap();
    assert!(compressed.peak <= 2.5 + 1e-4);
    assert!(f16_to_f32(compressed.pixels[2 * 4]) <= 2.5 + 1e-2);

    // 16-bit HLG PNG (BT.2020 full-range).
    let hlg_path = dir.path().join("hlg16.png");
    let hlg_bytes = encode_png_16(
        2,
        1,
        png::ColorType::Rgb,
        Some([9, 18, 0, 1]),
        None,
        None,
        &[49_151, 49_151, 49_151, 65_535, 65_535, 65_535],
    );
    write_bytes(&hlg_path, &hlg_bytes);
    assert_eq!(kind(&hlg_path), Some(HdrKind::Hlg));
    let hlg = load(&hlg_path, None, 6.0, &|| false).unwrap().unwrap();
    let h0 = f16_to_f32(hlg.pixels[0]);
    let h1 = f16_to_f32(hlg.pixels[4]);
    assert!((h0 - 1.0).abs() < 0.02, "hlg white={h0}");
    assert!((h1 - 1000.0 / 203.0).abs() < 0.03, "hlg peak={h1}");

    // Limited-range PQ PNG: 16*256=4096 -> 0.0, 235*256=60160 -> 10000 nits.
    let lim_path = dir.path().join("pq_lim.png");
    let lim_bytes = encode_png_16(
        2,
        1,
        png::ColorType::Rgb,
        Some([9, 16, 0, 0]),
        None,
        None,
        &[4096, 4096, 4096, 60160, 60160, 60160],
    );
    write_bytes(&lim_path, &lim_bytes);
    let lim = load(&lim_path, None, 60.0, &|| false).unwrap().unwrap();
    assert!(f16_to_f32(lim.pixels[0]).abs() < 1e-4);
    assert!((f16_to_f32(lim.pixels[4]) - 10_000.0 / 203.0).abs() < 0.1);

    // Invalid/contradictory cICP -> None / Ok(None) (or CorruptData when rejected by PNG parser).
    for (name, bad_cicp) in [
        ("bad_matrix.png", [9, 16, 9, 1]),
        ("unknown_prim.png", [2, 16, 0, 1]),
        ("sdr_cicp.png", [1, 13, 0, 1]),
    ] {
        let p = dir.path().join(name);
        write_bytes(
            &p,
            &encode_png_16(
                1,
                1,
                png::ColorType::Rgb,
                Some(bad_cicp),
                None,
                None,
                &[38055; 3],
            ),
        );
        assert_eq!(kind(&p), None, "{name}");
        assert!(load(&p, None, 4.0, &|| false).unwrap().is_none(), "{name}");
    }
    let bad_range = dir.path().join("bad_range.png");
    write_bytes(
        &bad_range,
        &encode_png_16(
            1,
            1,
            png::ColorType::Rgb,
            Some([9, 16, 0, 2]),
            None,
            None,
            &[38055; 3],
        ),
    );
    assert_eq!(kind(&bad_range), None);
    assert!(matches!(
        load(&bad_range, None, 4.0, &|| false),
        Ok(None) | Err(ViewerError::CorruptData)
    ));
}

#[test]
fn jpeg_ultrahdr_and_iso21496_decode_against_formula_and_handle_headroom() {
    let dir = tempfile::tempdir().unwrap();
    let base_rgba = [180u8, 180, 180, 255].repeat(8 * 8);
    let gm_rgba = [255u8, 255, 255, 255].repeat(4 * 4);
    let base_jpg = encode_srgb_jpeg(8, 8, &base_rgba, 98).unwrap();
    let gm_jpg = encode_srgb_jpeg(4, 4, &gm_rgba, 98).unwrap();

    // Decode exact base/gain-map pixel values from the JPEG codec so compression noise is excluded.
    let dec_base = JpegDecoder
        .decode(&DecodeRequest::from_bytes(
            base_jpg.clone(),
            ImageFormat::Jpeg,
            1000,
        ))
        .unwrap();
    let dec_gm = JpegDecoder
        .decode(&DecodeRequest::from_bytes(
            gm_jpg.clone(),
            ImageFormat::Jpeg,
            1000,
        ))
        .unwrap();
    let base_lin = srgb_to_linear(f32::from(dec_base.rgba[0]) / 255.0);
    let g_norm = f32::from(dec_gm.rgba[0]) / 255.0;

    // 1. Ultra HDR v1 (hdrgm XMP in secondary, Container:Directory in primary).
    let primary_xmp = format!(
        "<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>\
        <rdf:Description xmlns:Container='http://ns.google.com/photos/1.0/container/' xmlns:Item='http://ns.google.com/photos/1.0/container/item/'>\
        <Container:Directory><rdf:Seq><rdf:li><Container:Item Item:Semantic='Primary' Item:Mime='image/jpeg'/></rdf:li>\
        <rdf:li><Container:Item Item:Semantic='GainMap' Item:Mime='image/jpeg' Item:Length='{}'/></rdf:li></rdf:Seq></Container:Directory>\
        </rdf:Description></rdf:RDF></x:xmpmeta>",
        0 // placeholder length replaced below
    );
    let sec_xmp = "<rdf:Description xmlns:hdrgm='http://ns.adobe.com/hdr-gain-map/1.0/' \
        hdrgm:Version='1.0' hdrgm:GainMapMin='0.0' hdrgm:GainMapMax='2.0' \
        hdrgm:Gamma='1.0' hdrgm:OffsetSDR='0.015625' hdrgm:OffsetHDR='0.015625' \
        hdrgm:HDRCapacityMin='0.0' hdrgm:HDRCapacityMax='2.0' hdrgm:BaseRenditionIsHDR='False'/>";
    let sec_jpg = inject_jpeg_apps(&gm_jpg, &[xmp_app1(sec_xmp)]);
    let primary_xmp = primary_xmp.replace(
        "Item:Length='0'",
        &format!("Item:Length='{}'", sec_jpg.len()),
    );
    let uhdr = assemble_gain_map_jpeg(&base_jpg, &[xmp_app1(&primary_xmp)], &sec_jpg);
    let uhdr_path = dir.path().join("ultrahdr.jpg");
    write_bytes(&uhdr_path, &uhdr);
    assert_eq!(kind(&uhdr_path), Some(HdrKind::GainMap));

    for headroom in [1.5_f32, 2.0, 4.0, 8.0] {
        let w = (headroom.log2() / 2.0).clamp(0.0, 1.0);
        let expected = (base_lin + 0.015_625) * (2.0 * g_norm * w).exp2() - 0.015_625;
        let photo = load(&uhdr_path, None, headroom, &|| false)
            .unwrap()
            .unwrap();
        let got = f16_to_f32(photo.pixels[0]);
        assert!(
            (got - expected).abs() < 0.01,
            "headroom={headroom}: got={got} expected={expected}"
        );
        assert_eq!(photo.pixels[3], F16_ONE);
    }

    // 2. ISO 21496-1 (4-byte stub with nonzero writer_version in primary, full payload in secondary).
    let iso_payload = make_iso21496_payload(
        0,
        7,
        0x40, // single-channel, use_base_colour_space = true
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 1, 64, 1, 64)],
    );
    let iso_sec = inject_jpeg_apps(&gm_jpg, &[iso21496_app2(&iso_payload)]);
    let iso_file = assemble_gain_map_jpeg(&base_jpg, &[iso21496_app2(&[0, 0, 0, 7])], &iso_sec);
    let iso_path = dir.path().join("iso.jpg");
    write_bytes(&iso_path, &iso_file);
    assert_eq!(kind(&iso_path), Some(HdrKind::GainMap));
    let iso_photo = load(&iso_path, None, 4.0, &|| false).unwrap().unwrap();
    let expected_full = (base_lin + 0.015_625) * (2.0 * g_norm).exp2() - 0.015_625;
    assert!((f16_to_f32(iso_photo.pixels[0]) - expected_full).abs() < 0.01);

    // 3. Multichannel ISO 21496-1 (distinct R/G/B max boosts).
    let mc_payload = make_iso21496_payload(
        0,
        0,
        0xC0, // is_multichannel = true, use_base_colour_space = true
        (0, 1),
        (2, 1),
        &[
            (0, 1, 1, 1, 1, 1, 0, 1, 0, 1), // R max +1 stop
            (0, 1, 2, 1, 1, 1, 0, 1, 0, 1), // G max +2 stops
            (0, 1, 0, 1, 1, 1, 0, 1, 0, 1), // B max  0 stops
        ],
    );
    let mc_sec = inject_jpeg_apps(&gm_jpg, &[iso21496_app2(&mc_payload)]);
    let mc_file = assemble_gain_map_jpeg(&base_jpg, &[iso21496_app2(&[0, 0, 0, 0])], &mc_sec);
    let mc_path = dir.path().join("iso_mc.jpg");
    write_bytes(&mc_path, &mc_file);
    let mc_photo = load(&mc_path, None, 4.0, &|| false).unwrap().unwrap();
    let (r, g, b) = (
        f16_to_f32(mc_photo.pixels[0]),
        f16_to_f32(mc_photo.pixels[1]),
        f16_to_f32(mc_photo.pixels[2]),
    );
    assert!(g > r && r > b, "mc rgb=({r}, {g}, {b})");
}

#[test]
fn invalid_or_contradictory_gain_map_metadata_returns_none() {
    // Bad ISO 21496-1 binary cases.
    let valid = make_iso21496_payload(
        0,
        0,
        0x40,
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)],
    );
    assert!(parse_iso21496_payload(&valid).is_some());
    assert!(parse_iso21496_payload(&valid[..valid.len() - 1]).is_none());
    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(parse_iso21496_payload(&trailing).is_none());
    // min_version = 1 unsupported
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            1,
            1,
            0x40,
            (0, 1),
            (2, 1),
            &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)]
        ))
        .is_none()
    );
    // zero denominator
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            0,
            0,
            0x40,
            (0, 0),
            (2, 1),
            &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)]
        ))
        .is_none()
    );
    // gamma == 0
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            0,
            0,
            0x40,
            (0, 1),
            (2, 1),
            &[(0, 1, 2, 1, 0, 1, 0, 1, 0, 1)]
        ))
        .is_none()
    );
    // max < min
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            0,
            0,
            0x40,
            (0, 1),
            (2, 1),
            &[(3, 1, 1, 1, 1, 1, 0, 1, 0, 1)]
        ))
        .is_none()
    );
    // base_headroom == alternate_headroom
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            0,
            0,
            0x40,
            (2, 1),
            (2, 1),
            &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)]
        ))
        .is_none()
    );
    // Out-of-bounds gain_map_min/max magnitude (would overflow exp2 to +inf)
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            0,
            0,
            0x40,
            (0, 1),
            (2, 1),
            &[(500, 1, 501, 1, 1, 1, 0, 1, 0, 1)],
        ))
        .is_none()
    );
    assert!(
        parse_iso21496_payload(&make_iso21496_payload(
            0,
            0,
            0x40,
            (0, 1),
            (2, 1),
            &[(-501, 1, -500, 1, 1, 1, 0, 1, 0, 1)],
        ))
        .is_none()
    );
    // Non-self-closing Primary Container:Item followed by self-closing GainMap item.
    let mixed_xmp = "<Container:Directory><rdf:Seq>\
        <rdf:li><Container:Item Item:Semantic='Primary' Item:Mime='image/jpeg'></Container:Item></rdf:li>\
        <rdf:li><Container:Item Item:Semantic='GainMap' Item:Mime='image/jpeg' Item:Length='4321'/></rdf:li>\
        </rdf:Seq></Container:Directory>";
    assert_eq!(xmp_gain_map_item_length(mixed_xmp), Some(4321));
    // tmap wrong version byte
    let mut tmap = vec![1u8];
    tmap.extend_from_slice(&valid);
    assert!(parse_tmap_payload(&tmap).is_none());
    tmap[0] = 0;
    assert!(parse_tmap_payload(&tmap).is_some());

    // Ultra HDR contradictory / missing fields.
    assert_eq!(
        parse_ultrahdr_xmp(
            "<r xmlns:hdrgm='http://ns.adobe.com/hdr-gain-map/1.0/' hdrgm:Version='2.0' hdrgm:GainMapMax='2' hdrgm:HDRCapacityMax='2'/>"
        ),
        XmpHdrGmResult::Invalid
    );
    assert_eq!(
        parse_ultrahdr_xmp(
            "<r xmlns:hdrgm='http://ns.adobe.com/hdr-gain-map/1.0/' hdrgm:Version='1.0' hdrgm:GainMapMax='2' hdrgm:HDRCapacityMax='2' hdrgm:BaseRenditionIsHDR='True'/>"
        ),
        XmpHdrGmResult::Invalid
    );
    assert_eq!(
        parse_ultrahdr_xmp(
            "<r xmlns:hdrgm='http://ns.adobe.com/hdr-gain-map/1.0/' hdrgm:Version='1.0' hdrgm:GainMapMax='2' hdrgm:HDRCapacityMin='2' hdrgm:HDRCapacityMax='1'/>"
        ),
        XmpHdrGmResult::Invalid
    );

    // File-level contradictory metadata in JPEG -> Ok(None).
    let dir = tempfile::tempdir().unwrap();
    let base_jpg = encode_srgb_jpeg(4, 4, &[128; 4 * 4 * 4], 90).unwrap();
    let gm_jpg = encode_srgb_jpeg(4, 4, &[200; 4 * 4 * 4], 90).unwrap();
    let p1 = make_iso21496_payload(
        0,
        0,
        0x40,
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)],
    );
    let p2 = make_iso21496_payload(
        0,
        0,
        0x40,
        (0, 1),
        (3, 1),
        &[(0, 1, 3, 1, 1, 1, 0, 1, 0, 1)],
    );
    let conflict = assemble_gain_map_jpeg(
        &base_jpg,
        &[iso21496_app2(&p1)],
        &inject_jpeg_apps(&gm_jpg, &[iso21496_app2(&p2)]),
    );
    let conflict_path = dir.path().join("conflict.jpg");
    write_bytes(&conflict_path, &conflict);
    assert!(
        load(&conflict_path, None, 4.0, &|| false)
            .unwrap()
            .is_none()
    );

    // Stub-only ISO without full payload in secondary -> Ok(None).
    let stub_only = assemble_gain_map_jpeg(&base_jpg, &[iso21496_app2(&[0, 0, 0, 0])], &gm_jpg);
    let stub_path = dir.path().join("stub_only.jpg");
    write_bytes(&stub_path, &stub_only);
    assert!(load(&stub_path, None, 4.0, &|| false).unwrap().is_none());

    // use_base_colour_space == false without secondary ICC -> Ok(None).
    let no_cs = make_iso21496_payload(
        0,
        0,
        0x00,
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)],
    );
    let no_cs_jpg = assemble_gain_map_jpeg(
        &base_jpg,
        &[iso21496_app2(&[0, 0, 0, 0])],
        &inject_jpeg_apps(&gm_jpg, &[iso21496_app2(&no_cs)]),
    );
    let no_cs_path = dir.path().join("no_cs.jpg");
    write_bytes(&no_cs_path, &no_cs_jpg);
    assert!(load(&no_cs_path, None, 4.0, &|| false).unwrap().is_none());

    // Mismatched XMP Item:Length vs MPF size -> Ok(None).
    let bad_len_xmp = "<x:xmpmeta><rdf:Description xmlns:hdrgm='http://ns.adobe.com/hdr-gain-map/1.0/' hdrgm:Version='1.0' hdrgm:GainMapMax='2' hdrgm:HDRCapacityMax='2'><Container:Item Item:Semantic='GainMap' Item:Length='99999'/></rdf:Description></x:xmpmeta>";
    let bad_len = assemble_gain_map_jpeg(&base_jpg, &[xmp_app1(bad_len_xmp)], &gm_jpg);
    let bad_len_path = dir.path().join("bad_len.jpg");
    write_bytes(&bad_len_path, &bad_len);
    assert!(load(&bad_len_path, None, 4.0, &|| false).unwrap().is_none());

    // Malformed ICC profile -> Err(()), never guessed.
    assert!(icc_to_bt709_matrix(Some(b"not-icc")).is_err());
}

#[test]
fn apple_makernote_tags_and_gain_map_math_match_published_formula() {
    let h_a = apple_headroom_from_tags(0.5, 0.005).unwrap();
    assert!((h_a - 2.0_f32.powf(-20.0 * 0.005 + 1.8)).abs() < 1e-5);
    let h_b = apple_headroom_from_tags(0.5, 0.5).unwrap();
    assert!((h_b - 2.0_f32.powf(-0.101 * 0.5 + 1.601)).abs() < 1e-5);
    let h_c = apple_headroom_from_tags(1.0, 0.005).unwrap();
    assert!((h_c - 2.0_f32.powf(-70.0 * 0.005 + 3.0)).abs() < 1e-5);
    let h_d = apple_headroom_from_tags(1.2, 0.2).unwrap();
    assert!((h_d - 2.0_f32.powf(-0.303 * 0.2 + 2.303)).abs() < 1e-5);
    assert!(apple_headroom_from_tags(1.0, 10.0).is_none()); // stops <= 0 -> headroom <= 1.0
    assert!(apple_headroom_from_tags(f32::NAN, 0.1).is_none());

    // Synthesize MakerNote in both endiannesses wrapped in HEIF 4-byte offset EXIF.
    for little in [true, false] {
        let e16 = |v: u16| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let e32 = |v: u32| {
            if little {
                v.to_le_bytes()
            } else {
                v.to_be_bytes()
            }
        };
        let mut note = b"Apple iOS\0\0\x01".to_vec();
        note.extend_from_slice(if little { b"II" } else { b"MM" });
        note.extend_from_slice(&e16(2));
        for (tag, val) in [(33u16, 1.0_f32), (48u16, 0.005_f32)] {
            note.extend_from_slice(&e16(tag));
            note.extend_from_slice(&e16(11)); // FLOAT
            note.extend_from_slice(&e32(1));
            note.extend_from_slice(&e32(val.to_bits()));
        }
        assert_eq!(parse_apple_makernote_hdr_tags(&note), Some((1.0, 0.005)));

        // Build TIFF wrapper: IFD0 -> ExifIFD (0x8769) -> MakerNote (0x927C).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if little { b"II*\0" } else { b"MM\0*" });
        tiff.extend_from_slice(&e32(8));
        tiff.extend_from_slice(&e16(1)); // IFD0: 1 entry
        tiff.extend_from_slice(&e16(0x8769));
        tiff.extend_from_slice(&e16(4)); // LONG
        tiff.extend_from_slice(&e32(1));
        tiff.extend_from_slice(&e32(26)); // ExifIFD offset
        tiff.extend_from_slice(&e32(0));
        tiff.extend_from_slice(&e16(1)); // ExifIFD: 1 entry
        tiff.extend_from_slice(&e16(0x927C));
        tiff.extend_from_slice(&e16(7)); // UNDEFINED
        tiff.extend_from_slice(&e32(note.len() as u32));
        tiff.extend_from_slice(&e32(44)); // MakerNote offset
        tiff.extend_from_slice(&e32(0));
        assert_eq!(tiff.len(), 44);
        tiff.extend_from_slice(&note);

        let mut heif_exif = 0u32.to_be_bytes().to_vec();
        heif_exif.extend_from_slice(&tiff);
        let got = extract_apple_headroom_from_exif(&heif_exif).unwrap();
        assert!((got - h_c).abs() < 1e-5);
    }

    // Apple reconstruction math check.
    let base_rgba = [255, 128, 0, 255];
    let gm_gray = [128u8];
    let (w, h, out, _) = apply_apple_gain_map(
        BaseImage {
            size: (1, 1),
            rgba: &base_rgba,
            to_bt709: super::color::IDENTITY_3X3,
        },
        (1, 1),
        &gm_gray,
        4.0,
        3.0, // display headroom caps native 4.0 -> 3.0
        albumen_model::Orientation::IDENTITY,
        &|| false,
    )
    .unwrap();
    assert_eq!((w, h), (1, 1));
    let expected_mult = 1.0 + (3.0 - 1.0) * bt709_to_linear(128.0 / 255.0);
    assert!((f16_to_f32(out[0]) - expected_mult).abs() < 5e-3);
    assert!((f16_to_f32(out[1]) - srgb_to_linear(128.0 / 255.0) * expected_mult).abs() < 5e-3);
    assert_eq!(out[3], F16_ONE);
}

#[test]
fn sdr_files_return_none_and_sdr_pixels_are_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let rgba = [
        200u8, 100, 50, 255, 10, 240, 30, 255, 90, 90, 90, 255, 0, 128, 255, 255,
    ];
    let jpg = encode_srgb_jpeg(2, 2, &rgba, 95).unwrap();
    let jpg_path = dir.path().join("sdr.jpg");
    write_bytes(&jpg_path, &jpg);
    assert_eq!(kind(&jpg_path), None);
    assert!(load(&jpg_path, None, 4.0, &|| false).unwrap().is_none());

    let png = encode_png_16(2, 2, png::ColorType::Rgba, None, None, None, &[32768; 16]);
    let png_path = dir.path().join("sdr.png");
    write_bytes(&png_path, &png);
    assert_eq!(kind(&png_path), None);
    assert!(load(&png_path, None, 4.0, &|| false).unwrap().is_none());

    // Sanity check SDR decoders remain intact.
    let sdr_j = JpegDecoder
        .decode(&DecodeRequest::from_bytes(jpg, ImageFormat::Jpeg, 16))
        .unwrap();
    assert_eq!((sdr_j.width, sdr_j.height), (2, 2));
    let sdr_p = PngDecoder
        .decode(&DecodeRequest::from_bytes(png, ImageFormat::Png, 16))
        .unwrap();
    assert_eq!(sdr_p.rgba, vec![128; 16]);
}

#[test]
fn orientation_short_edge_cancellation_and_poison_journal() {
    let dir = tempfile::tempdir().unwrap();

    // 4x2 PQ PNG with EXIF orientation 6 (90° CW -> 2x4 upright), left pixel bright, right dark.
    let bright = (pq_inverse_eotf(1000.0) * 65535.0).round() as u16;
    let mut samples = vec![0u16; 4 * 2 * 3];
    // (x=0, y=0) bright -> rotated 90° CW goes to (dx=1, dy=0).
    samples[0..3].copy_from_slice(&[bright, bright, bright]);
    let png_rot = encode_png_16(
        4,
        2,
        png::ColorType::Rgb,
        Some([9, 16, 0, 1]),
        Some(&exif_tiff_orientation(6)),
        None,
        &samples,
    );
    let rot_path = dir.path().join("rot.png");
    write_bytes(&rot_path, &png_rot);
    let rot = load(&rot_path, None, 6.0, &|| false).unwrap().unwrap();
    assert_eq!((rot.width, rot.height), (2, 4));
    assert_eq!(rot.full_size, (2, 4));
    assert!(f16_to_f32(rot.pixels[4]) > 4.0); // (dx=1, dy=0)
    assert!(f16_to_f32(rot.pixels[0]) < 0.01); // (dx=0, dy=0)

    // short_edge downscale on 16x8 JPEG gain map -> shorter side stays >= 4, full_size stays (16, 8).
    let base = encode_srgb_jpeg(16, 8, &vec![200; 16 * 8 * 4], 90).unwrap();
    let gm = encode_srgb_jpeg(8, 4, &[255; 8 * 4 * 4], 90).unwrap();
    let iso = make_iso21496_payload(
        0,
        0,
        0x40,
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)],
    );
    let gmap_file = assemble_gain_map_jpeg(
        &base,
        &[exif_orientation_segment(6), iso21496_app2(&[0, 0, 0, 0])],
        &inject_jpeg_apps(&gm, &[iso21496_app2(&iso)]),
    );
    let gmap_path = dir.path().join("scaled_rot.jpg");
    write_bytes(&gmap_path, &gmap_file);
    let scaled = load(&gmap_path, Some(4), 4.0, &|| false).unwrap().unwrap();
    assert_eq!(scaled.full_size, (8, 16));
    assert!(scaled.width.min(scaled.height) >= 4);
    assert!(scaled.width < scaled.height);

    // Cancellation returns Ok(None).
    assert!(load(&rot_path, None, 6.0, &|| true).unwrap().is_none());

    // Poison journal: clean run writes matching BEGIN/END (zero unmatched);
    // pre-poisoned file fails with ViewerError::Poisoned before opening.
    let clean_journal = dir.path().join("clean.journal");
    let clean = load_with_journal(&rot_path, None, 6.0, Some(&clean_journal), &|| false).unwrap();
    assert!(clean.is_some());
    assert!(read_unmatched_begins(&clean_journal).unwrap().is_empty());

    let poisoned_journal = dir.path().join("poisoned.journal");
    let key = poison_key(HDR_POISON_SCOPE, &rot_path).unwrap();
    let journal = PoisonJournal::open(&poisoned_journal).unwrap();
    let guard = journal.guard(key).unwrap();
    std::mem::forget(guard); // simulate prior crash leaving unmatched BEGIN
    let err = load_with_journal(&rot_path, None, 6.0, Some(&poisoned_journal), &|| false)
        .expect_err("must reject poisoned file");
    assert!(matches!(err, ViewerError::Poisoned));
}

#[test]
fn isobmff_header_probe_recognizes_pq_hlg_tmap_and_apple_gain_map() {
    let ftyp = make_box(b"ftyp", b"avif\0\0\0\0avifmif1");

    // 1. Primary item with NCLX PQ (transfer 16)
    let pitm = make_full_box(b"pitm", 0, [0; 3], &1u16.to_be_bytes());
    let colr_pq = make_box(b"colr", &[b'n', b'c', b'l', b'x', 0, 9, 0, 16, 0, 9, 0]);
    let ipco = make_box(b"ipco", &colr_pq);
    let ipma = make_full_box(b"ipma", 0, [0; 3], &[0, 0, 0, 1, 0, 1, 1, 1]);
    let iprp = make_box(b"iprp", &[ipco, ipma].concat());
    let meta = make_full_box(b"meta", 0, [0; 3], &[pitm.clone(), iprp].concat());
    let pq_info = parse_isobmff_hdr(&[ftyp.clone(), meta].concat()).unwrap();
    assert_eq!(pq_info.primary_id, Some(1));
    assert_eq!(pq_info.primary_nclx.unwrap().matrix, 9);
    assert!(!pq_info.primary_nclx.unwrap().full_range);
    assert_eq!(pq_info.kind(), Some(HdrKind::Pq));

    // 2. Apple auxC gain map (orphan auxC without ipma link is ignored)
    let mut aux_body = APPLE_GAIN_MAP_URN_BYTES.to_vec();
    aux_body.push(0);
    let auxc = make_full_box(b"auxC", 0, [0; 3], &aux_body);
    let ipco_apple = make_box(b"ipco", &auxc);
    let orphan_meta = make_full_box(
        b"meta",
        0,
        [0; 3],
        &[pitm.clone(), make_box(b"iprp", &ipco_apple)].concat(),
    );
    let orphan_info = parse_isobmff_hdr(&[ftyp.clone(), orphan_meta].concat()).unwrap();
    assert_eq!(orphan_info.kind(), None);

    let ipma_apple = make_full_box(b"ipma", 0, [0; 3], &[0, 0, 0, 1, 0, 2, 1, 1]);
    let iprp_apple = make_box(b"iprp", &[ipco_apple, ipma_apple].concat());
    let meta_apple = make_full_box(b"meta", 0, [0; 3], &[pitm.clone(), iprp_apple].concat());
    let apple_info = parse_isobmff_hdr(&[ftyp.clone(), meta_apple].concat()).unwrap();
    assert_eq!(apple_info.kind(), Some(HdrKind::GainMap));

    // 3. ISO 21496-1 `tmap` derived item stored in `idat`
    let mut tmap_payload = vec![0u8]; // version 0
    tmap_payload.extend_from_slice(&make_iso21496_payload(
        0,
        0,
        0x40,
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 0, 1, 0, 1)],
    ));
    let infe_tmap = make_full_box(b"infe", 2, [0; 3], &[0, 3, 0, 0, b't', b'm', b'a', b'p', 0]);
    let iinf = make_full_box(
        b"iinf",
        0,
        [0; 3],
        &[&1u16.to_be_bytes()[..], &infe_tmap].concat(),
    );
    // iref dimg: item 3 -> [1, 2]
    let dimg = make_box(b"dimg", &[0, 3, 0, 2, 0, 1, 0, 2]);
    let iref = make_full_box(b"iref", 0, [0; 3], &dimg);
    // iloc v1, construction_method=1 (idat), offset_size=4, length_size=4, base_offset_size=0, index_size=0
    let mut iloc_body = vec![0x44, 0x00, 0x00, 0x01];
    iloc_body.extend_from_slice(&3u16.to_be_bytes()); // item_id 3
    iloc_body.extend_from_slice(&1u16.to_be_bytes()); // construction_method = idat
    iloc_body.extend_from_slice(&0u16.to_be_bytes()); // data_ref_idx
    iloc_body.extend_from_slice(&1u16.to_be_bytes()); // extent_count
    iloc_body.extend_from_slice(&0u32.to_be_bytes()); // offset
    iloc_body.extend_from_slice(&(tmap_payload.len() as u32).to_be_bytes());
    let iloc = make_full_box(b"iloc", 1, [0; 3], &iloc_body);
    let idat = make_box(b"idat", &tmap_payload);
    let meta_tmap = make_full_box(b"meta", 0, [0; 3], &[pitm, iinf, iref, iloc, idat].concat());
    let tmap_info = parse_isobmff_hdr(&[ftyp, meta_tmap].concat()).unwrap();
    assert_eq!(tmap_info.kind(), Some(HdrKind::GainMap));
    assert_eq!(tmap_info.tmap_gain_map_id, Some(2));
}

const APPLE_GAIN_MAP_URN_BYTES: &[u8] = b"urn:com:apple:photo:2020:aux:hdrgainmap";

/// Run with `ALBUMEN_HDR_AVIF=/tmp/h20-avif-test cargo test -p albumen-core-api --locked real_avif_pq_and_hlg -- --ignored --nocapture`
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs libheif + avifenc-generated pq.avif and hlg.avif via ALBUMEN_HDR_AVIF"]
fn real_avif_pq_and_hlg() {
    let root =
        std::path::PathBuf::from(std::env::var_os("ALBUMEN_HDR_AVIF").expect("ALBUMEN_HDR_AVIF"));
    let pq_path = root.join("pq.avif");
    let hlg_path = root.join("hlg.avif");
    assert_eq!(kind(&pq_path), Some(HdrKind::Pq));
    assert_eq!(kind(&hlg_path), Some(HdrKind::Hlg));

    let pq = load(&pq_path, None, 60.0, &|| false).unwrap().unwrap();
    assert_eq!((pq.width, pq.height), (64, 16));
    let px = |p: &super::HdrPhoto, x: usize| f16_to_f32(p.pixels[(8 * 64 + x) * 4]);
    assert!(px(&pq, 8) < 0.01, "pq black={}", px(&pq, 8));
    assert!((px(&pq, 24) - 1.0).abs() < 0.08, "pq white={}", px(&pq, 24));
    assert!(
        px(&pq, 40) > 3.5 && px(&pq, 40) < 6.0,
        "pq 1000={}",
        px(&pq, 40)
    );
    assert!(
        (px(&pq, 56) - 10_000.0 / 203.0).abs() < 2.0,
        "pq peak={}",
        px(&pq, 56)
    );
    let pq_cap = load(&pq_path, None, 2.5, &|| false).unwrap().unwrap();
    assert!(pq_cap.peak <= 2.5 + 1e-3, "pq_cap.peak={}", pq_cap.peak);

    let hlg = load(&hlg_path, None, 6.0, &|| false).unwrap().unwrap();
    assert_eq!((hlg.width, hlg.height), (64, 16));
    assert!(px(&hlg, 8) < 0.01, "hlg black={}", px(&hlg, 8));
    assert!(
        (px(&hlg, 40) - 1.0).abs() < 0.08,
        "hlg white={}",
        px(&hlg, 40)
    );
    assert!(
        (px(&hlg, 56) - 1000.0 / 203.0).abs() < 0.2,
        "hlg peak={}",
        px(&hlg, 56)
    );
    let hlg_cap = load(&hlg_path, None, 2.5, &|| false).unwrap().unwrap();
    assert!(hlg_cap.peak <= 2.5 + 1e-3, "hlg_cap.peak={}", hlg_cap.peak);
}

fn read_vm_hwm_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmHWM:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
}

/// Run in `--release` on an idle machine guarded by `.toolchain/measuring`:
/// `cargo test --release -p albumen-core-api --locked bench_12mp_gain_map -- --ignored --nocapture`
#[test]
#[ignore = "12 MP gain-map JPEG release benchmark (time + peak RSS)"]
fn bench_12mp_gain_map() {
    let (w, h) = (4000u32, 3000u32);
    let mut base_rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            base_rgba[i] = ((x * 255) / w) as u8;
            base_rgba[i + 1] = ((y * 255) / h) as u8;
            base_rgba[i + 2] = (((x + y) * 127) / (w + h)) as u8;
            base_rgba[i + 3] = 255;
        }
    }
    let (gw, gh) = (2000u32, 1500u32);
    let mut gm_rgba = vec![0u8; (gw * gh * 4) as usize];
    for y in 0..gh {
        for x in 0..gw {
            let v = ((x * 255) / gw) as u8;
            let i = ((y * gw + x) * 4) as usize;
            gm_rgba[i] = v;
            gm_rgba[i + 1] = v;
            gm_rgba[i + 2] = v;
            gm_rgba[i + 3] = 255;
        }
    }
    let base_jpg = encode_srgb_jpeg(w, h, &base_rgba, 90).unwrap();
    let gm_jpg = encode_srgb_jpeg(gw, gh, &gm_rgba, 85).unwrap();
    drop(base_rgba);
    drop(gm_rgba);
    let iso = make_iso21496_payload(
        0,
        0,
        0x40,
        (0, 1),
        (2, 1),
        &[(0, 1, 2, 1, 1, 1, 1, 64, 1, 64)],
    );
    let file = assemble_gain_map_jpeg(
        &base_jpg,
        &[iso21496_app2(&[0, 0, 0, 0])],
        &inject_jpeg_apps(&gm_jpg, &[iso21496_app2(&iso)]),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench12mp.jpg");
    write_bytes(&path, &file);
    let file_kb = file.len() / 1024;
    drop(file);
    drop(base_jpg);
    drop(gm_jpg);

    let t_kind = std::time::Instant::now();
    assert_eq!(kind(&path), Some(HdrKind::GainMap));
    let kind_ms = t_kind.elapsed().as_secs_f64() * 1000.0;

    for edge in [None, Some(1440u32)] {
        let mut samples = [0.0_f64; 5];
        for s in &mut samples {
            let t0 = std::time::Instant::now();
            let photo = std::hint::black_box(load(&path, edge, 4.0, &|| false).unwrap().unwrap());
            *s = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(photo.full_size, (w, h));
        }
        samples.sort_by(f64::total_cmp);
        let hwm_mib = read_vm_hwm_kib().unwrap_or(0) as f64 / 1024.0;
        eprintln!(
            "12MP gain-map ({file_kb} KiB) kind={kind_ms:.2}ms short_edge={edge:?}: median={:.2}ms range={:.2}..{:.2}ms VmHWM={hwm_mib:.1} MiB",
            samples[2], samples[0], samples[4]
        );
    }
}
