//! Pure-Rust PNG decoder backed by `png` (ADR 0008).

use std::cell::Cell;
use std::io::{BufRead, BufReader, Cursor, Seek};

use crate::cancel::CancelReader;
use crate::hdr::{HdrEncoding, SourceSamples};
use crate::resize::{
    AreaDownscaler, cover_size, downscale_packed_into, expand_row_8bit, expand_row_16bit_be,
};
use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, Orientation};
use png::{BitDepth, ColorType, Decoder as RawPngDecoder, Limits, Transformations};

use crate::{
    DecodeError, DecodeRequest, DecodedImage, DecodedMeta, Decoder, FnSink, MAX_ICC_BYTES,
    PixelSink, cap_icc_slice, check_pixel_limit, derive_color_hint, open_req_reader,
    parse_exif_orientation,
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
        let edge = req.short_edge;
        let result = self.decode_into(
            req,
            |w, h| edge.map_or((w, h), |e| cover_size(w, h, e)),
            &|| false,
            |w, h, _| vec![0u8; w as usize * h as usize * 4],
        )?;
        match result {
            Some((meta, rgba)) => Ok(meta.with_rgba(rgba)),
            None => Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                "PNG decode unexpectedly cancelled",
            )),
        }
    }

    fn decode_with_resize(
        &self,
        req: &DecodeRequest,
        resize: crate::RgbaResizer,
    ) -> Result<DecodedImage, DecodeError> {
        let mut decoded = self.decode(req)?;
        let row_bytes = decoded.width as usize * 4;
        if let Some((width, height, rgba)) = resize((decoded.width, decoded.height), &|y| {
            &decoded.rgba[y * row_bytes..(y + 1) * row_bytes]
        }) {
            decoded.width = width;
            decoded.height = height;
            decoded.rgba = rgba;
        }
        Ok(decoded)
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

    /// Streams non-interlaced 8-bit/16-bit SDR PNG rows directly into a
    /// downscaled caller-allocated RGBA8 buffer, avoiding full-resolution
    /// intermediate buffers. Falls back to `next_frame` for interlaced or HDR
    /// `cICP` PNGs. Returns `Ok(None)` when `cancelled()` becomes `true`.
    pub fn decode_into<T: AsMut<[u8]>>(
        &self,
        req: &DecodeRequest,
        target_size: impl FnOnce(u32, u32) -> (u32, u32),
        cancelled: &dyn Fn() -> bool,
        alloc: impl FnOnce(u32, u32, Orientation) -> T,
    ) -> Result<Option<(DecodedMeta, T)>, DecodeError> {
        let mut target_once = Some(target_size);
        let mut target_fn = |w, h| target_once.take().map_or((w, h), |f| f(w, h));
        let mut sink = FnSink::new(alloc);
        let Some(meta) = self.decode_into_sink(req, &mut target_fn, cancelled, &mut sink)? else {
            return Ok(None);
        };
        let target = sink.target.ok_or_else(|| {
            DecodeError::new(DecodeErrorKind::CorruptData, "PNG sink did not allocate")
        })?;
        Ok(Some((meta, target)))
    }

    /// Non-generic entry point compiled inside `albumen-decode` (`opt-level = 3`).
    pub fn decode_into_sink(
        &self,
        req: &DecodeRequest,
        target_size: &mut dyn FnMut(u32, u32) -> (u32, u32),
        cancelled: &dyn Fn() -> bool,
        sink: &mut dyn PixelSink,
    ) -> Result<Option<DecodedMeta>, DecodeError> {
        req.check_guards()?;
        if cancelled() {
            return Ok(None);
        }
        let hit = Cell::new(false);
        if let Some(bytes) = req.bytes.as_deref() {
            decode_stream_into(
                CancelReader::new(Cursor::new(bytes), cancelled, &hit),
                req.max_pixels,
                target_size,
                cancelled,
                &hit,
                sink,
            )
        } else {
            let file = open_req_reader(req)?;
            decode_stream_into(
                BufReader::with_capacity(64 * 1024, CancelReader::new(file, cancelled, &hit)),
                req.max_pixels,
                target_size,
                cancelled,
                &hit,
                sink,
            )
        }
    }
}

struct PngMetaHeader {
    width: u32,
    height: u32,
    pixel_count: usize,
    hdr: Option<HdrEncoding>,
    orientation: Orientation,
    icc_profile: Option<Vec<u8>>,
    color_hint: ColorSpaceHint,
    interlaced: bool,
}

fn open_png_reader<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
) -> Result<(png::Reader<R>, PngMetaHeader), DecodeError> {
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

    let png_reader = decoder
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
    let meta = PngMetaHeader {
        width: info.width,
        height: info.height,
        pixel_count,
        hdr,
        orientation,
        icc_profile,
        color_hint,
        interlaced: info.interlaced,
    };
    Ok((png_reader, meta))
}

fn decode_stream<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
) -> Result<SourceSamples, DecodeError> {
    let (mut png_reader, meta) = open_png_reader(reader, max_pixels)?;
    let buf_size = png_reader
        .output_buffer_size()
        .ok_or_else(|| DecodeError::pixel_limit(meta.width, meta.height, max_pixels))?;
    let max_rgba = meta.pixel_count.saturating_mul(8).min(isize::MAX as usize);
    if buf_size > max_rgba {
        return Err(DecodeError::pixel_limit(
            meta.width,
            meta.height,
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
        hdr: meta.hdr,
        orientation: meta.orientation,
        icc_profile: meta.icc_profile,
        color_hint: meta.color_hint,
    })
}

fn clamp_target((src_w, src_h): (u32, u32), (dst_w, dst_h): (u32, u32)) -> (u32, u32) {
    (dst_w.clamp(1, src_w), dst_h.clamp(1, src_h))
}

fn decode_stream_into<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
    target_size: &mut dyn FnMut(u32, u32) -> (u32, u32),
    cancelled: &dyn Fn() -> bool,
    hit: &Cell<bool>,
    sink: &mut dyn PixelSink,
) -> Result<Option<DecodedMeta>, DecodeError> {
    let opened = open_png_reader(reader, max_pixels);
    if hit.get() || cancelled() {
        return Ok(None);
    }
    let (mut png_reader, meta) = opened?;
    let (src_w, src_h) = (meta.width, meta.height);
    let (dst_w, dst_h) = clamp_target((src_w, src_h), target_size(src_w, src_h));

    // Keep the existing frame decoder for interlaced Adam7 streams and HDR cICP tone mapping.
    if meta.interlaced || meta.hdr.is_some() {
        let buf_size = png_reader
            .output_buffer_size()
            .ok_or_else(|| DecodeError::pixel_limit(src_w, src_h, max_pixels))?;
        let max_rgba = meta.pixel_count.saturating_mul(8).min(isize::MAX as usize);
        if buf_size > max_rgba {
            return Err(DecodeError::pixel_limit(src_w, src_h, max_pixels));
        }
        let mut buf = vec![0u8; buf_size];
        let frame_res = png_reader.next_frame(&mut buf);
        if hit.get() || cancelled() {
            return Ok(None);
        }
        let out = frame_res
            .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;
        check_pixel_limit(out.width, out.height, max_pixels)?;
        if out.color_type == ColorType::Indexed {
            return Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                "PNG EXPAND left indexed data",
            ));
        }
        buf.truncate(out.buffer_size());
        let decoded = SourceSamples {
            width: out.width,
            height: out.height,
            bits: out.bit_depth as u8,
            channels: out.color_type.samples(),
            data: buf,
            hdr: meta.hdr,
            orientation: meta.orientation,
            icc_profile: meta.icc_profile,
            color_hint: meta.color_hint,
        }
        .into_sdr()?;
        if cancelled() {
            return Ok(None);
        }
        let dst_bytes = sink
            .alloc(dst_w, dst_h, decoded.orientation)
            .ok_or_else(|| {
                DecodeError::new(
                    DecodeErrorKind::CorruptData,
                    "destination buffer unavailable",
                )
            })?;
        let expected = dst_w as usize * dst_h as usize * 4;
        if dst_bytes.len() < expected {
            return Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                "destination buffer too small",
            ));
        }
        if !downscale_packed_into(
            (decoded.width, decoded.height),
            &decoded.rgba,
            4,
            (dst_w, dst_h),
            dst_bytes,
            cancelled,
        )? {
            return Ok(None);
        }
        return Ok(Some(DecodedMeta {
            width: dst_w,
            height: dst_h,
            source_size: decoded.source_size,
            orientation: decoded.orientation,
            icc_profile: decoded.icc_profile,
            color_hint: decoded.color_hint,
        }));
    }

    let (color_type, bit_depth) = png_reader.output_color_type();
    if color_type == ColorType::Indexed {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            "PNG EXPAND left indexed data",
        ));
    }
    let channels = color_type.samples();
    let is_16bit = match bit_depth {
        BitDepth::Eight => false,
        BitDepth::Sixteen => true,
        other => {
            return Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                format!("unexpected expanded PNG bit depth {other:?}"),
            ));
        }
    };
    let known_opaque = matches!(color_type, ColorType::Rgb | ColorType::Grayscale);
    let expected_row_bytes = (src_w as usize)
        .checked_mul(channels)
        .and_then(|n| n.checked_mul(if is_16bit { 2 } else { 1 }))
        .ok_or_else(|| DecodeError::pixel_limit(src_w, src_h, max_pixels))?;

    let dst_bytes = sink.alloc(dst_w, dst_h, meta.orientation).ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::CorruptData,
            "destination buffer unavailable",
        )
    })?;
    let expected_dst = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| DecodeError::pixel_limit(dst_w, dst_h, max_pixels))?;
    if dst_bytes.len() < expected_dst {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            "destination buffer too small",
        ));
    }

    let mut scaler = AreaDownscaler::new((src_w, src_h), (dst_w, dst_h))?;
    let mut row_buf = if !is_16bit && channels == 4 {
        Vec::new()
    } else {
        vec![255u8; src_w as usize * 4]
    };

    let mut rows_seen = 0u32;
    loop {
        if hit.get() || cancelled() {
            return Ok(None);
        }
        let next = png_reader.next_row();
        if hit.get() || cancelled() {
            return Ok(None);
        }
        let Some(row) =
            next.map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?
        else {
            break;
        };
        if rows_seen >= src_h {
            return Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                "PNG stream produced extra rows",
            ));
        }
        let data = row.data();
        if data.len() != expected_row_bytes {
            return Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                format!(
                    "expected {expected_row_bytes} PNG row bytes, got {}",
                    data.len()
                ),
            ));
        }
        if !is_16bit && channels == 4 {
            scaler.push_rgba_row(data, known_opaque, dst_bytes);
        } else if is_16bit {
            expand_row_16bit_be(data, channels, &mut row_buf);
            scaler.push_rgba_row(&row_buf, known_opaque, dst_bytes);
        } else {
            expand_row_8bit(data, channels, &mut row_buf);
            scaler.push_rgba_row(&row_buf, known_opaque, dst_bytes);
        }
        rows_seen += 1;
    }

    if rows_seen != src_h || scaler.rows_written() != dst_h as usize {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("incomplete PNG stream: {rows_seen}/{src_h} rows"),
        ));
    }

    Ok(Some(DecodedMeta {
        width: dst_w,
        height: dst_h,
        source_size: (src_w, src_h),
        orientation: meta.orientation,
        icc_profile: meta.icc_profile,
        color_hint: meta.color_hint,
    }))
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

    #[test]
    fn streaming_downscale_matches_full_decode_incl_alpha_16bit_and_interlaced() {
        let (w, h) = (16u32, 12u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let a = if x < 4 {
                    0
                } else if x < 8 {
                    128
                } else {
                    255
                };
                let r = if a == 0 { 0 } else { (x * 15) as u8 };
                let g = (y * 20) as u8;
                let b = ((x + y) * 9) as u8;
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        let png_rgba = encode_png(w, h, ColorType::Rgba, &rgba);
        let mut req = DecodeRequest::from_bytes(png_rgba, ImageFormat::Png, 1024);
        let full = PngDecoder.decode(&req).unwrap();
        let mut expected = vec![0u8; 8 * 6 * 4];
        downscale_packed_into((w, h), &full.rgba, 4, (8, 6), &mut expected, &|| false).unwrap();

        let (meta, streamed) = PngDecoder
            .decode_into(
                &req,
                |_, _| (8, 6),
                &|| false,
                |tw, th, _| vec![0u8; tw as usize * th as usize * 4],
            )
            .unwrap()
            .unwrap();
        assert_eq!((meta.width, meta.height, meta.source_size), (8, 6, (w, h)));
        assert_eq!(streamed, expected);

        // Interlaced PNG fallback must also downscale accurately (encode 2x2 Adam7
        // fixture manually: 7 passes over 2x2 pixels, filter byte 0 per non-empty pass).
        let mut info = png::Info::with_size(w, h);
        info.color_type = ColorType::Rgba;
        info.bit_depth = BitDepth::Eight;
        info.srgb = Some(png::SrgbRenderingIntent::Perceptual);
        info.interlaced = true;
        let mut interlaced = Vec::new();
        let encoder = png::Encoder::with_info(&mut interlaced, info).unwrap();
        let mut adam7 = Vec::new();
        const PASSES: [(u32, u32, u32, u32); 7] = [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ];
        for (x0, y0, dx, dy) in PASSES {
            for y in (y0..h).step_by(dy as usize) {
                if x0 < w {
                    adam7.push(0); // filter None
                    for x in (x0..w).step_by(dx as usize) {
                        let off = ((y * w + x) * 4) as usize;
                        adam7.extend_from_slice(&rgba[off..off + 4]);
                    }
                }
            }
        }
        let mut zlib = Vec::with_capacity(adam7.len() + 11);
        zlib.extend_from_slice(&[0x78, 0x01, 0x01]);
        let len = adam7.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&adam7);
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in &adam7 {
            s1 = (s1 + u32::from(b)) % 65_521;
            s2 = (s2 + s1) % 65_521;
        }
        zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
        {
            let mut writer = encoder.write_header().unwrap();
            writer.write_chunk(png::chunk::IDAT, &zlib).unwrap();
        }
        let inter_req = DecodeRequest::from_bytes(interlaced, ImageFormat::Png, 1024);
        let (_, inter_out) = PngDecoder
            .decode_into(
                &inter_req,
                |_, _| (8, 6),
                &|| false,
                |tw, th, _| vec![0u8; tw as usize * th as usize * 4],
            )
            .unwrap()
            .unwrap();
        assert_eq!(inter_out, expected);

        // 16-bit RGBA streaming downscale matches full 16-bit decode.
        let mut rgba16 = Vec::with_capacity(rgba.len() * 2);
        for &b in &rgba {
            rgba16.extend_from_slice(&(u16::from(b) * 257).to_be_bytes());
        }
        let mut png16 = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png16, w, h);
            encoder.set_color(ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Sixteen);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&rgba16).unwrap();
        }
        let req16 = DecodeRequest::from_bytes(png16, ImageFormat::Png, 1024);
        let (_, out16) = PngDecoder
            .decode_into(
                &req16,
                |_, _| (8, 6),
                &|| false,
                |tw, th, _| vec![0u8; tw as usize * th as usize * 4],
            )
            .unwrap()
            .unwrap();
        assert_eq!(out16, expected);

        // Cancellation mid-stream returns Ok(None), never CorruptData.
        let calls = std::cell::Cell::new(0u32);
        req.short_edge = Some(6);
        let cancelled = PngDecoder
            .decode_into(
                &req,
                |_, _| (8, 6),
                &|| {
                    let n = calls.get() + 1;
                    calls.set(n);
                    n >= 4
                },
                |tw, th, _| vec![0u8; tw as usize * th as usize * 4],
            )
            .unwrap();
        assert!(cancelled.is_none());
    }
}
