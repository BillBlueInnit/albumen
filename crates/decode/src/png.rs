//! Pure-Rust PNG decoder backed by `png` (ADR 0008).

use std::io::{BufRead, BufReader, Cursor, Seek};

use crate::hdr::{HdrEncoding, SourceSamples};
use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, Orientation};
use png::{ColorType, Decoder as RawPngDecoder, Limits, Transformations};

use crate::{
    DecodeError, DecodeRequest, DecodedImage, Decoder, MAX_ICC_BYTES, cap_icc_slice,
    check_pixel_limit, derive_color_hint, open_req_reader, parse_exif_orientation,
};

const INITIAL_HEADER_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const MIN_REFINED_LIMIT_BYTES: usize = MAX_ICC_BYTES + 1024 * 1024;

/// PNG backend powered by `png`.
#[derive(Debug, Default, Clone, Copy)]
pub struct PngDecoder;

impl Decoder for PngDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        fmt == ImageFormat::Png
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        self.decode_samples(req)?.into_sdr()
    }
}

impl PngDecoder {
    /// Preserve 16-bit PNG samples and cICP until a presentation path is chosen.
    pub fn decode_samples(&self, req: &DecodeRequest) -> Result<SourceSamples, DecodeError> {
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
) -> Result<SourceSamples, DecodeError> {
    let mut decoder = RawPngDecoder::new_with_limits(
        reader,
        Limits {
            bytes: INITIAL_HEADER_LIMIT_BYTES,
        },
    );
    decoder.set_transformations(Transformations::EXPAND);

    let header = decoder
        .read_header_info()
        .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;
    let pixel_count = check_pixel_limit(header.width, header.height, max_pixels)?;

    // Tighten metadata/scratch memory limits after reading IHDR while keeping
    // headroom for valid embedded ICC profiles up to `MAX_ICC_BYTES`.
    let byte_limit = pixel_count
        .saturating_mul(4)
        .saturating_add(1024 * 1024)
        .clamp(MIN_REFINED_LIMIT_BYTES, INITIAL_HEADER_LIMIT_BYTES);
    decoder.set_limits(Limits { bytes: byte_limit });

    let mut png_reader = decoder
        .read_info()
        .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let info = png_reader.info();
    let icc_profile = cap_icc_slice(info.icc_profile.as_deref());
    let cicp = info
        .coding_independent_code_points
        .filter(|c| c.matrix_coefficients == 0);
    let hdr = cicp.and_then(|c| {
        HdrEncoding::from_codes(
            c.color_primaries,
            c.transfer_function,
            c.is_video_full_range_image,
        )
    });
    let (color_hint, icc_profile) = match cicp {
        Some(c)
            if c.transfer_function == 13
                && c.is_video_full_range_image
                && matches!(c.color_primaries, 1 | 12) =>
        {
            (
                if c.color_primaries == 12 {
                    ColorSpaceHint::DisplayP3
                } else {
                    ColorSpaceHint::Srgb
                },
                None,
            )
        }
        _ => (
            derive_color_hint(icc_profile.as_deref(), info.srgb.is_some()),
            icc_profile,
        ),
    };
    let orientation = info
        .exif_metadata
        .as_deref()
        .map_or(Orientation::IDENTITY, parse_exif_orientation);

    let buf_size = png_reader
        .output_buffer_size()
        .ok_or_else(|| DecodeError::pixel_limit(info.width, info.height, max_pixels))?;
    let max_rgba = pixel_count.saturating_mul(8).min(isize::MAX as usize);
    if buf_size > max_rgba {
        return Err(DecodeError::pixel_limit(
            info.width,
            info.height,
            max_pixels,
        ));
    }

    let mut buf = vec![0u8; buf_size];
    let out = png_reader
        .next_frame(&mut buf)
        .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    check_pixel_limit(out.width, out.height, max_pixels)?;
    if out.color_type == ColorType::Indexed {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            "PNG EXPAND left indexed data",
        ));
    }
    buf.truncate(out.buffer_size());
    Ok(SourceSamples {
        width: out.width,
        height: out.height,
        bits: out.bit_depth as u8,
        channels: out.color_type.samples(),
        data: buf,
        hdr,
        orientation,
        icc_profile,
        color_hint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_model::ColorSpaceHint;

    fn encode_png(width: u32, height: u32, color: ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn decodes_rgba_rgb_and_grayscale_png() {
        let rgba_in = [
            255, 0, 0, 200, 0, 255, 0, 255, 0, 0, 255, 128, 10, 20, 30, 40,
        ];
        let png_rgba = encode_png(2, 2, ColorType::Rgba, &rgba_in);
        let decoded = PngDecoder
            .decode(&DecodeRequest::from_bytes(png_rgba, ImageFormat::Png, 16))
            .unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(decoded.rgba, rgba_in);
        assert_eq!(decoded.color_hint, ColorSpaceHint::Srgb);

        let rgb_in = [1, 2, 3, 4, 5, 6];
        let png_rgb = encode_png(2, 1, ColorType::Rgb, &rgb_in);
        let decoded_rgb = PngDecoder
            .decode(&DecodeRequest::from_bytes(png_rgb, ImageFormat::Png, 16))
            .unwrap();
        assert_eq!(decoded_rgb.rgba, vec![1, 2, 3, 255, 4, 5, 6, 255]);

        let gray_in = [10, 200];
        let png_gray = encode_png(1, 2, ColorType::Grayscale, &gray_in);
        let decoded_gray = PngDecoder
            .decode(&DecodeRequest::from_bytes(png_gray, ImageFormat::Png, 16))
            .unwrap();
        assert_eq!(decoded_gray.rgba, vec![10, 10, 10, 255, 200, 200, 200, 255]);
    }

    #[test]
    fn enforces_max_pixels_limit() {
        let data = vec![0u8; 4 * 4 * 4];
        let bytes = encode_png(4, 4, ColorType::Rgba, &data);
        let err = PngDecoder
            .decode(&DecodeRequest::from_bytes(bytes, ImageFormat::Png, 8))
            .unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::PixelLimitExceeded);
    }

    #[test]
    fn decodes_indexed_trns_16bit_and_grayscale_alpha_png() {
        // Indexed + tRNS -> expanded RGBA preserving per-palette alpha.
        let mut trns_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut trns_bytes, 2, 1);
            encoder.set_color(ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_palette(vec![255, 0, 0, 0, 0, 255]);
            encoder.set_trns(vec![0, 128]);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0, 1]).unwrap();
        }
        let decoded_trns = PngDecoder
            .decode(&DecodeRequest::from_bytes(trns_bytes, ImageFormat::Png, 16))
            .unwrap();
        assert_eq!(decoded_trns.rgba, vec![255, 0, 0, 0, 0, 0, 255, 128]);

        // 16-bit RGBA -> stripped to 8-bit RGBA.
        let mut bit16_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bit16_bytes, 1, 1);
            encoder.set_color(ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[0xFF, 0x00, 0x80, 0x00, 0x10, 0x00, 0xC0, 0x00])
                .unwrap();
        }
        let decoded_16 = PngDecoder
            .decode(&DecodeRequest::from_bytes(
                bit16_bytes,
                ImageFormat::Png,
                16,
            ))
            .unwrap();
        assert_eq!(decoded_16.rgba, vec![0xFF, 0x80, 0x10, 0xC0]);

        // GrayscaleAlpha -> [l, l, l, a].
        let ga_bytes = encode_png(2, 1, ColorType::GrayscaleAlpha, &[50, 200, 220, 0]);
        let decoded_ga = PngDecoder
            .decode(&DecodeRequest::from_bytes(ga_bytes, ImageFormat::Png, 16))
            .unwrap();
        assert_eq!(decoded_ga.rgba, vec![50, 50, 50, 200, 220, 220, 220, 0]);
    }

    #[test]
    fn rejects_truncated_idat_png() {
        let data = vec![0xAAu8; 4 * 4 * 4];
        let mut bytes = encode_png(4, 4, ColorType::Rgba, &data);
        // Strip IEND and trailing IDAT bytes so zlib stream is truncated.
        bytes.truncate(bytes.len().saturating_sub(18));
        let err = PngDecoder
            .decode(&DecodeRequest::from_bytes(bytes, ImageFormat::Png, 64))
            .unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::CorruptData);
    }
}
