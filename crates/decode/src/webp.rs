//! Pure-Rust WebP decoder backed by `image-webp` (ADR 0008).

use std::io::{BufRead, BufReader, Cursor, Seek};

use albumen_model::{DecodeErrorKind, ImageFormat, Orientation};
use image_webp::WebPDecoder as RawWebpDecoder;

use crate::{
    DecodeError, DecodeRequest, DecodedImage, Decoder, cap_icc_profile, check_pixel_limit,
    derive_color_hint, open_req_reader, parse_exif_orientation, rgba_from_rgb, validate_rgba_len,
};

const MIN_LIMIT_BYTES: usize = 16 * 1024 * 1024;

/// WebP backend powered by `image-webp` (static and animated frame 0).
#[derive(Debug, Default, Clone, Copy)]
pub struct WebpDecoder;

impl Decoder for WebpDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        fmt == ImageFormat::WebP
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        req.check_guards()?;
        if let Some(bytes) = req.bytes.as_deref() {
            decode_stream(Cursor::new(bytes), req.max_pixels)
        } else {
            let file = open_req_reader(req)?;
            decode_stream(BufReader::new(file), req.max_pixels)
        }
    }
}

fn decode_stream<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
) -> Result<DecodedImage, DecodeError> {
    let mut decoder = RawWebpDecoder::new(reader)
        .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let (width, height) = decoder.dimensions();
    let pixel_count = check_pixel_limit(width, height, max_pixels)?;

    let buf_size = decoder
        .output_buffer_size()
        .ok_or_else(|| DecodeError::pixel_limit(width, height, max_pixels))?;
    let max_rgba = pixel_count.saturating_mul(4);
    if buf_size > max_rgba {
        return Err(DecodeError::pixel_limit(width, height, max_pixels));
    }
    decoder.set_memory_limit(max_rgba.max(MIN_LIMIT_BYTES));

    let icc_profile = cap_icc_profile(decoder.icc_profile().ok().flatten());
    let orientation = decoder
        .exif_metadata()
        .ok()
        .flatten()
        .as_deref()
        .map_or(Orientation::IDENTITY, parse_exif_orientation);

    let mut buf = vec![0u8; buf_size];
    decoder
        .read_image(&mut buf)
        .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let rgba = if decoder.has_alpha() {
        validate_rgba_len(buf, pixel_count, width, height)?
    } else {
        rgba_from_rgb(&buf, pixel_count)?
    };

    let color_hint = derive_color_hint(icc_profile.as_deref(), false);
    Ok(DecodedImage {
        width,
        height,
        source_size: (width, height),
        rgba,
        orientation,
        icc_profile,
        color_hint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_model::ColorSpaceHint;

    fn orientation_exif(val: u16) -> Vec<u8> {
        let mut buf = b"II".to_vec();
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&0x0112u16.to_le_bytes());
        buf.extend_from_slice(&3u16.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&val.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    #[test]
    fn decodes_webp_with_icc_and_exif_orientation() {
        let rgba_in = vec![
            10, 20, 30, 255, 40, 50, 60, 128, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let mut encoded = Vec::new();
        let mut encoder = image_webp::WebPEncoder::new(&mut encoded);
        encoder.set_icc_profile(vec![1, 2, 3, 4]);
        encoder.set_exif_metadata(orientation_exif(6));
        encoder
            .encode(&rgba_in, 2, 2, image_webp::ColorType::Rgba8)
            .unwrap();

        let decoded = WebpDecoder
            .decode(&DecodeRequest::from_bytes(encoded, ImageFormat::WebP, 16))
            .unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(decoded.rgba, rgba_in);
        assert_eq!(decoded.orientation.as_u8(), 6);
        assert_eq!(decoded.icc_profile.as_deref(), Some(&[1u8, 2, 3, 4][..]));
        assert_eq!(decoded.color_hint, ColorSpaceHint::IccEmbedded);
    }

    #[test]
    fn decodes_rgb_webp_and_enforces_max_pixels() {
        let rgb_in = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 12, 34, 56];
        let mut encoded = Vec::new();
        image_webp::WebPEncoder::new(&mut encoded)
            .encode(&rgb_in, 2, 2, image_webp::ColorType::Rgb8)
            .unwrap();

        let decoded = WebpDecoder
            .decode(&DecodeRequest::from_bytes(
                encoded.clone(),
                ImageFormat::WebP,
                4,
            ))
            .unwrap();
        assert_eq!(
            decoded.rgba,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 12, 34, 56, 255
            ]
        );

        let err = WebpDecoder
            .decode(&DecodeRequest::from_bytes(encoded, ImageFormat::WebP, 3))
            .unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::PixelLimitExceeded);
    }

    #[test]
    fn rejects_corrupt_truncated_and_alpha_length_mismatch_webp() {
        let garbage_err = WebpDecoder
            .decode(&DecodeRequest::from_bytes(
                b"not a webp".to_vec(),
                ImageFormat::WebP,
                16,
            ))
            .unwrap_err();
        assert_eq!(garbage_err.kind(), DecodeErrorKind::CorruptData);

        let rgba_in = vec![10u8; 4 * 4 * 4];
        let mut encoded = Vec::new();
        image_webp::WebPEncoder::new(&mut encoded)
            .encode(&rgba_in, 4, 4, image_webp::ColorType::Rgba8)
            .unwrap();
        encoded.truncate(encoded.len() / 2);
        let trunc_err = WebpDecoder
            .decode(&DecodeRequest::from_bytes(encoded, ImageFormat::WebP, 64))
            .unwrap_err();
        assert_eq!(trunc_err.kind(), DecodeErrorKind::CorruptData);

        let len_err = validate_rgba_len(vec![0u8; 15], 4, 2, 2).unwrap_err();
        assert_eq!(len_err.kind(), DecodeErrorKind::CorruptData);
    }
}
