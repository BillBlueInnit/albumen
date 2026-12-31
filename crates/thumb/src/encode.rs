//! Pure-Rust sRGB JPEG thumbnail encoding via `mozjpeg-rs` (ADR 0003, ADR 0010).

use albumen_model::ThumbTier;
use mozjpeg_rs::{Encoder, Preset, Subsampling};

use crate::{ThumbError, checked_rgba_len};

/// Default JPEG quality for grid thumbnails (~320 px).
pub const GRID_JPEG_QUALITY: u8 = 75;
/// Default JPEG quality for preview thumbnails (~1600 px).
pub const PREVIEW_JPEG_QUALITY: u8 = 85;

/// Returns the default JPEG quality for `tier`.
pub const fn quality_for_tier(tier: ThumbTier) -> u8 {
    match tier {
        ThumbTier::Grid => GRID_JPEG_QUALITY,
        ThumbTier::Preview => PREVIEW_JPEG_QUALITY,
    }
}

/// Encodes an sRGB `RGBA8` buffer into JPEG bytes using `mozjpeg-rs`.
///
/// Semi-transparent pixels are composited against white because JPEG has no
/// alpha channel. Opaque pixels (`a == 255`) are copied verbatim.
pub fn encode_srgb_jpeg(
    width: u32,
    height: u32,
    rgba: &[u8],
    quality: u8,
) -> Result<Vec<u8>, ThumbError> {
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }

    let pixel_count = (width as usize) * (height as usize);
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3];
        if a == 255 {
            rgb.extend_from_slice(&px[0..3]);
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            let r = (u16::from(px[0]) * alpha + 255 * inv + 127) / 255;
            let g = (u16::from(px[1]) * alpha + 255 * inv + 127) / 255;
            let b = (u16::from(px[2]) * alpha + 255 * inv + 127) / 255;
            rgb.push(r as u8);
            rgb.push(g as u8);
            rgb.push(b as u8);
        }
    }

    Encoder::new(Preset::BaselineBalanced)
        .quality(quality)
        .subsampling(Subsampling::S420)
        .encode_rgb(&rgb, width, height)
        .map_err(|err| ThumbError::Encode(err.to_string()))
}

/// Encodes an sRGB `RGBA8` image using the default quality for `tier`.
pub fn encode_for_tier(
    width: u32,
    height: u32,
    rgba: &[u8],
    tier: ThumbTier,
) -> Result<Vec<u8>, ThumbError> {
    encode_srgb_jpeg(width, height, rgba, quality_for_tier(tier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_jpeg_with_soi_and_eoi() {
        let w = 16u32;
        let h = 16u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 16) as u8, (y * 16) as u8, 128, 255]);
            }
        }

        let grid = encode_for_tier(w, h, &rgba, ThumbTier::Grid).expect("encode grid");
        let preview = encode_for_tier(w, h, &rgba, ThumbTier::Preview).expect("encode preview");

        assert!(grid.len() > 32);
        assert!(grid.starts_with(&[0xFF, 0xD8]));
        assert!(grid.ends_with(&[0xFF, 0xD9]));
        assert!(preview.starts_with(&[0xFF, 0xD8]));
        assert!(preview.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn transparent_pixels_composite_against_white() {
        let w = 8u32;
        let h = 8u32;
        // Black RGB with alpha == 0 must composite to pure white (not black).
        let rgba = [0u8, 0, 0, 0].repeat((w * h) as usize);
        let jpeg = encode_srgb_jpeg(w, h, &rgba, 95).expect("encode transparent");

        let registry = albumen_decode::DecoderRegistry::default_registry();
        let req =
            albumen_decode::DecodeRequest::from_bytes(jpeg, albumen_model::ImageFormat::Jpeg, 1024);
        let decoded = registry.decode(&req).expect("decode jpeg");
        assert_eq!((decoded.width, decoded.height), (w, h));
        for px in decoded.rgba.as_chunks::<4>().0 {
            assert!(px[0] >= 250 && px[1] >= 250 && px[2] >= 250, "got {px:?}");
            assert_eq!(px[3], 255);
        }
    }
}
