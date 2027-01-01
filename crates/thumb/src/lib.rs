//! Thumbnail pipeline (ADR 0010, ADR 0014, ADR 0021).
//!
//! Pipeline stages:
//! decode -> downscale -> apply EXIF orientation
//! -> apply embedded ICC and convert to sRGB (`moxcms`, pure Rust)
//! -> encode sRGB JPEG (`mozjpeg-rs`)
//! -> append to ~256 MiB pack files (`grid-0001.pack`, `prev-0001.pack`).
//!
//! Reads use safe zero-`unsafe` positioned I/O (`FileExt::seek_read` on Windows,
//! `FileExt::read_at` on Unix) backed by the OS page cache.
#![forbid(unsafe_code)]

pub mod alpha;
pub mod cache;
pub mod cloud;
pub mod color;
pub mod encode;
pub mod orient;
pub mod pack;
pub mod phash;
pub mod resize;

use std::io;

use albumen_decode::{DecodeError, DecodeRequest, DecodedImage, DecoderRegistry};
use albumen_model::{ColorSpaceHint, Orientation, PackId, ThumbTier};
use thiserror::Error;

pub use alpha::{on_white, premultiply};
pub use cache::ByteLruCache;
pub use cloud::{
    CloudThumbOutcome, fetch_cached_cloud_thumbnail, fetch_cached_cloud_thumbnail_with,
};
pub use color::{ColorConvertOutcome, MAX_ICC_BYTES, to_srgb_rgba};
pub use encode::{GRID_JPEG_QUALITY, PREVIEW_JPEG_QUALITY, encode_for_tier, encode_srgb_jpeg};
pub use orient::{apply_orientation_rgba, apply_orientation_rgba_owned};
pub use pack::{
    DEFAULT_MAX_PACK_BYTES, FRAME_HEADER_LEN, MAX_PACK_PAYLOAD_BYTES, PACK_HEADER_LEN, PACK_MAGIC,
    PACK_VERSION, PackReader, PackRecordIter, PackRecordMeta, PackWriter, crc32_ieee,
    encode_frame_bytes, list_packs, pack_filename, scan_pack_records,
};
pub use phash::{compute_dhash_rgba, compute_phash_rgba, hamming_distance};
pub use resize::{cover_size, downscale_rgba};

/// Errors produced by thumbnail processing and pack file I/O.
#[derive(Debug, Error)]
pub enum ThumbError {
    /// Input dimensions were zero or overflowed buffer calculations.
    #[error("invalid image dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    /// Pixel buffer byte length did not match `width * height * 4`.
    #[error("pixel buffer length mismatch for {width}x{height}: expected {expected}, got {actual}")]
    BufferSizeMismatch {
        width: u32,
        height: u32,
        expected: usize,
        actual: usize,
    },
    /// JPEG encoding failed.
    #[error("JPEG encoding failed: {0}")]
    Encode(String),
    /// Pack file header was invalid or mismatched expected version/tier.
    #[error("invalid pack file header: {0}")]
    InvalidPackHeader(String),
    /// Pack record frame failed length or CRC-32 validation.
    #[error("corrupt pack record in pack {pack_id:?} at offset {offset}: {reason}")]
    CorruptRecord {
        pack_id: PackId,
        offset: u64,
        reason: String,
    },
    /// Record payload exceeded the maximum permitted pack payload size.
    #[error("pack payload size {0} exceeds maximum allowed bytes")]
    PayloadTooLarge(usize),
    /// Underlying decoding error.
    #[error(transparent)]
    Decode(#[from] DecodeError),
    /// Underlying filesystem error.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Internal mutex was poisoned.
    #[error("internal lock poisoned")]
    LockPoisoned,
    /// Platform does not expose safe positioned reads.
    #[error("positioned pack reads are unsupported on this platform")]
    UnsupportedPlatform,
}

/// Result of converting an RGBA8 image into an encoded thumbnail payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltThumbnail {
    /// Output tier (`Grid` or `Preview`).
    pub tier: ThumbTier,
    /// Encoded image width after orientation and downscaling.
    pub width: u32,
    /// Encoded image height after orientation and downscaling.
    pub height: u32,
    /// Size of the original file, before orientation.
    pub source_size: (u32, u32),
    /// Whether embedded ICC conversion succeeded, was skipped, or fell back.
    pub color_outcome: ColorConvertOutcome,
    /// 64-bit difference hash (`dHash`) computed on the oriented sRGB thumbnail.
    pub dhash: u64,
    /// Encoded sRGB JPEG bytes ready to append to a pack file.
    pub jpeg_bytes: Vec<u8>,
}

/// Runs the in-memory thumbnail pipeline on an owned [`albumen_decode::DecodedImage`]
/// without copying the RGBA buffer.
pub fn build_thumbnail_from_decoded(
    decoded: DecodedImage,
    tier: ThumbTier,
) -> Result<BuiltThumbnail, ThumbError> {
    let source_size = decoded.source_size;
    let built = build_thumbnail_from_rgba(
        decoded.width,
        decoded.height,
        decoded.rgba,
        decoded.icc_profile.as_deref(),
        decoded.color_hint,
        decoded.orientation,
        tier,
    )?;
    Ok(BuiltThumbnail {
        source_size,
        ..built
    })
}

/// Turns a decoded photo upright and into sRGB, just large enough to cover a square of
/// `edge` pixels.
pub fn upright_cover(image: DecodedImage, edge: u32) -> Result<(u32, u32, Vec<u8>), ThumbError> {
    let size = (image.width, image.height);
    let target = cover_size(size.0, size.1, edge);
    let scaled = if target == size {
        image.rgba
    } else {
        downscale_rgba(size, &image.rgba, target)?
    };
    let (width, height, mut rgba) =
        apply_orientation_rgba_owned(target.0, target.1, scaled, image.orientation)?;
    to_srgb_rgba(&mut rgba, image.icc_profile.as_deref(), image.color_hint);
    Ok((width, height, rgba))
}

/// Decodes `req` through `registry` and builds a ready-to-pack JPEG thumbnail.
///
/// Honors all decoder guards (ADR 0007 cloud placeholder rejection and pixel
/// limits) before allocating or processing pixels.
pub fn decode_and_build_thumbnail(
    registry: &DecoderRegistry,
    req: &DecodeRequest,
    tier: ThumbTier,
) -> Result<BuiltThumbnail, ThumbError> {
    let decoded = match tier {
        ThumbTier::Grid => registry.decode_with_resize(req, resize::grid_from_rows)?,
        ThumbTier::Preview => registry.decode(req)?,
    };
    build_thumbnail_from_decoded(decoded, tier)
}

/// Runs the in-memory thumbnail pipeline (downscale, orientation, `ICC -> sRGB`,
/// JPEG encode) on an already-decoded RGBA8 buffer.
pub fn build_thumbnail_from_rgba(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    icc_profile: Option<&[u8]>,
    color_hint: ColorSpaceHint,
    orientation: Orientation,
    tier: ThumbTier,
) -> Result<BuiltThumbnail, ThumbError> {
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }

    let (scaled_w, scaled_h) = tier.target_size(width, height);
    let scaled = if (scaled_w, scaled_h) == (width, height) {
        rgba
    } else {
        downscale_rgba((width, height), &rgba, (scaled_w, scaled_h))?
    };
    let (out_w, out_h, mut oriented) =
        apply_orientation_rgba_owned(scaled_w, scaled_h, scaled, orientation)?;
    // Small RGB profiles travel with the source-encoded JPEG. Large or
    // unsupported profiles use the normalised fallback. dHash is always sRGB.
    let tagged = icc_profile.filter(|p| p.len() <= 32 * 1024).filter(|p| {
        moxcms::ColorProfile::new_from_slice(p)
            .is_ok_and(|profile| profile.color_space == moxcms::DataColorSpace::Rgb)
    });
    let original = tagged.map(|_| oriented.clone());
    let color_outcome = to_srgb_rgba(&mut oriented, icc_profile, color_hint);
    let dhash = compute_dhash_rgba(out_w, out_h, &oriented).unwrap_or(0);
    let jpeg_bytes = if let (Some(icc), Some(raw), ColorConvertOutcome::Converted) =
        (tagged, original, color_outcome)
    {
        let mut jpeg = encode_for_tier(out_w, out_h, &raw, tier)?;
        let len = ((icc.len() + 16) as u16).to_be_bytes();
        let marker = [&[0xff, 0xe2][..], &len, b"ICC_PROFILE\0\x01\x01", icc].concat();
        jpeg.splice(2..2, marker);
        jpeg
    } else {
        encode_for_tier(out_w, out_h, &oriented, tier)?
    };

    Ok(BuiltThumbnail {
        tier,
        width: out_w,
        height: out_h,
        source_size: (width, height),
        color_outcome,
        dhash,
        jpeg_bytes,
    })
}

pub(crate) fn checked_rgba_len(width: u32, height: u32) -> Result<usize, ThumbError> {
    if width == 0 || height == 0 {
        return Err(ThumbError::InvalidDimensions { width, height });
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(ThumbError::InvalidDimensions { width, height })?;
    let bytes = pixels
        .checked_mul(4)
        .ok_or(ThumbError::InvalidDimensions { width, height })?;
    usize::try_from(bytes).map_err(|_| ThumbError::InvalidDimensions { width, height })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Use a large HEIC or AVIF with no embedded thumbnail or one below the
    /// grid threshold, e.g. `heif-enc -t 320 -o grid.heic input.png`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs libheif and a local ALBUMEN_HEIF_GRID_FIXTURE"]
    fn heif_grid_matches_owned_decode() {
        let path = std::path::PathBuf::from(
            std::env::var_os("ALBUMEN_HEIF_GRID_FIXTURE").expect("fixture path"),
        );
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .expect("extension");
        let format = albumen_model::ImageFormat::from_extension(ext);
        let bytes = std::fs::read(path).expect("fixture");
        let mut req = DecodeRequest::from_bytes(bytes, format, 100_000_000);
        req.short_edge = Some(ThumbTier::GRID_DECODE_EDGE);
        let registry = DecoderRegistry::default_registry();
        let full = registry.decode(&req).expect("owned decode");
        let size = full.source_size;
        assert_eq!((full.width, full.height), size);
        let target = ThumbTier::Grid.target_size(size.0, size.1);
        assert_ne!(target, size);
        let expected = build_thumbnail_from_decoded(full, ThumbTier::Grid).expect("owned grid");
        let small = registry
            .decode_with_resize(&req, resize::grid_from_rows)
            .expect("resize during decode");
        assert_eq!(small.source_size, size);
        assert_eq!((small.width, small.height), target);
        let actual = build_thumbnail_from_decoded(small, ThumbTier::Grid).expect("resized grid");
        assert_eq!(actual.dhash, expected.dhash);
        assert_eq!(actual.color_outcome, expected.color_outcome);
        assert!(actual.jpeg_bytes == expected.jpeg_bytes);
    }

    #[test]
    fn build_thumbnail_end_to_end_pipeline() {
        let width = 64u32;
        let height = 32u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[(x * 4) as u8, (y * 8) as u8, 128, 255]);
            }
        }

        let thumb = build_thumbnail_from_rgba(
            width,
            height,
            rgba,
            None,
            ColorSpaceHint::Srgb,
            Orientation::from_exif(6),
            ThumbTier::Grid,
        )
        .expect("build thumbnail");

        // Orientation 6 swaps axes (64x32 -> 32x64), already within 320 px grid max edge.
        assert_eq!(thumb.tier, ThumbTier::Grid);
        assert_eq!(thumb.width, 32);
        assert_eq!(thumb.height, 64);
        assert_eq!(thumb.color_outcome, ColorConvertOutcome::Unchanged);
        assert_ne!(
            thumb.dhash, 0,
            "gradient thumbnail should yield non-zero dHash"
        );
        assert!(thumb.jpeg_bytes.starts_with(&[0xFF, 0xD8]));
        assert!(thumb.jpeg_bytes.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn decode_and_build_blocks_cloud_placeholders() {
        let registry = DecoderRegistry::default_registry();
        let req = DecodeRequest {
            path: Some(std::path::PathBuf::from(r"C:\nonexistent\cloud.jpg")),
            bytes: None,
            format: albumen_model::ImageFormat::Jpeg,
            short_edge: Some(320),
            max_pixels: 100_000,
            is_cloud_placeholder: true,
        };
        let err = decode_and_build_thumbnail(&registry, &req, ThumbTier::Grid)
            .expect_err("placeholder must be rejected");
        assert!(matches!(
            err,
            ThumbError::Decode(d) if d.kind() == albumen_model::DecodeErrorKind::CloudPlaceholderBlocked
        ));
    }

    /// A PNG in PQ with one gray, 203 cd/m² and brighter from left to right.
    fn hdr_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 800, 600);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Sixteen);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_chunk(png::chunk::ChunkType(*b"cICP"), &[9, 16, 0, 1])
            .unwrap();
        let row: Vec<u8> = (0..800_u32)
            .flat_map(|x| ((38_055 + x * 20) as u16).to_be_bytes().repeat(3))
            .collect();
        writer.write_image_data(&row.repeat(600)).unwrap();
        drop(writer);
        bytes
    }

    /// The colors of a thumbnail as they are seen, in four parts.
    fn looks(thumb: &BuiltThumbnail) -> [[u8; 3]; 4] {
        let request = DecodeRequest::from_bytes(
            thumb.jpeg_bytes.clone(),
            albumen_model::ImageFormat::Jpeg,
            4_000_000,
        );
        let mut image = DecoderRegistry::default_registry()
            .decode(&request)
            .expect("thumbnail");
        to_srgb_rgba(
            &mut image.rgba,
            image.icc_profile.as_deref(),
            image.color_hint,
        );
        let (w, h) = (image.width as usize, image.height as usize);
        [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(right, low)| {
            let mut sum = [0_usize; 3];
            for y in 0..h / 2 {
                for x in 0..w / 2 {
                    let at = ((y + low * h / 2) * w + x + right * w / 2) * 4;
                    for (sum, value) in sum.iter_mut().zip(&image.rgba[at..]) {
                        *sum += usize::from(*value);
                    }
                }
            }
            sum.map(|sum| (sum / (w / 2 * (h / 2))) as u8)
        })
    }

    /// Libraries keep their thumbnails until [`ThumbTier::RECIPE`] changes. If this fails because
    /// photos are meant to look different from now on, count it up and note the new values here.
    #[test]
    fn thumbnails_look_like_their_recipe() {
        const PLAIN: [[u8; 3]; 4] = [
            [200, 49, 49],
            [200, 49, 149],
            [199, 149, 49],
            [199, 149, 149],
        ];
        const TURNED: [[u8; 3]; 4] = [
            [199, 149, 49],
            [200, 49, 49],
            [199, 149, 149],
            [200, 49, 149],
        ];
        const WIDE: [[u8; 3]; 4] = [
            [217, 31, 39],
            [217, 31, 152],
            [208, 146, 26],
            [208, 146, 147],
        ];
        const HDR: [[u8; 3]; 4] = [
            [242, 242, 242],
            [251, 251, 251],
            [242, 242, 242],
            [251, 251, 251],
        ];
        let photo = |hint, icc: Option<&[u8]>, exif| {
            let pixel = |x: u32, y: u32| [200, (y / 3) as u8, (x / 4) as u8, 255];
            let rgba = (0..600).flat_map(|y| (0..800).flat_map(move |x| pixel(x, y)));
            let orientation = Orientation::from_exif(exif);
            let rgba = rgba.collect();
            build_thumbnail_from_rgba(800, 600, rgba, icc, hint, orientation, ThumbTier::Grid)
                .expect("thumbnail")
        };
        let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
        let mut request =
            DecodeRequest::from_bytes(hdr_png(), albumen_model::ImageFormat::Png, 4_000_000);
        request.short_edge = Some(ThumbTier::GRID_DECODE_EDGE);
        let registry = DecoderRegistry::default_registry();
        let hdr = decode_and_build_thumbnail(&registry, &request, ThumbTier::Grid).unwrap();
        let expected = [
            ("plain", photo(ColorSpaceHint::Srgb, None, 1), PLAIN),
            ("turned", photo(ColorSpaceHint::Srgb, None, 6), TURNED),
            ("wide", photo(ColorSpaceHint::DisplayP3, None, 1), WIDE),
            (
                "profile",
                photo(ColorSpaceHint::IccEmbedded, Some(&p3), 1),
                WIDE,
            ),
            ("hdr", hdr, HDR),
        ];
        for (name, thumb, wanted) in expected {
            let found = looks(&thumb);
            let is_same = found
                .iter()
                .flatten()
                .zip(wanted.iter().flatten())
                .all(|(found, wanted)| found.abs_diff(*wanted) <= 2);
            assert!(is_same, "{name}: {found:?} instead of {wanted:?}");
        }
    }

    #[test]
    fn build_thumbnail_downscales_before_orient_and_color_convert() {
        let width = 1280u32;
        let height = 768u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let alpha = if x < width / 2 { 128 } else { 255 };
                rgba.extend_from_slice(&[200, (y % 256) as u8, 40, alpha]);
            }
        }

        let thumb = build_thumbnail_from_rgba(
            width,
            height,
            rgba,
            None,
            ColorSpaceHint::DisplayP3,
            Orientation::from_exif(6),
            ThumbTier::Grid,
        )
        .expect("build resized thumbnail");

        assert_eq!((thumb.width, thumb.height), (384, 640));
        assert_eq!(thumb.color_outcome, ColorConvertOutcome::Converted);
        assert!(thumb.jpeg_bytes.starts_with(&[0xFF, 0xD8]));
        assert!(thumb.jpeg_bytes.ends_with(&[0xFF, 0xD9]));
    }
}
