//! Pure-Rust WebP decoder backed by `image-webp` (ADR 0008).

use std::cell::Cell;
use std::io::{BufRead, BufReader, Cursor, Seek};

use albumen_model::{DecodeErrorKind, ImageFormat, Orientation};
use image_webp::WebPDecoder as RawWebpDecoder;

use crate::cancel::CancelReader;
use crate::resize::{
    cover_size, downscale_packed_into, expand_rgb_to_rgba_in_place, expand_row_8bit,
};
use crate::{
    DecodeError, DecodeRequest, DecodedImage, DecodedMeta, Decoder, FnSink, PixelSink,
    cap_icc_profile, check_pixel_limit, derive_color_hint, open_req_reader, parse_exif_orientation,
    validate_rgba_len,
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
        let hit = Cell::new(false);
        let edge = req.short_edge;
        let out = if let Some(bytes) = req.bytes.as_deref() {
            decode_stream_owned(
                CancelReader::new(Cursor::new(bytes), &|| false, &hit),
                req.max_pixels,
                edge,
            )?
        } else {
            let file = open_req_reader(req)?;
            decode_stream_owned(
                BufReader::with_capacity(64 * 1024, CancelReader::new(file, &|| false, &hit)),
                req.max_pixels,
                edge,
            )?
        };
        Ok(out)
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

impl WebpDecoder {
    /// Decodes a WebP image directly into a caller-owned downscaled RGBA8 buffer,
    /// downscaling straight from RGB or RGBA without allocating a second
    /// full-resolution RGBA buffer. Returns `Ok(None)` when `cancelled()` fires.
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
            DecodeError::new(DecodeErrorKind::CorruptData, "WebP sink did not allocate")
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

struct WebpRaw {
    width: u32,
    height: u32,
    pixel_count: usize,
    has_alpha: bool,
    orientation: Orientation,
    icc_profile: Option<Vec<u8>>,
    buf: Vec<u8>,
}

fn decode_raw<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
    cancelled: &dyn Fn() -> bool,
    hit: &Cell<bool>,
) -> Result<Option<WebpRaw>, DecodeError> {
    let created = RawWebpDecoder::new(reader);
    if hit.get() || cancelled() {
        return Ok(None);
    }
    let mut decoder =
        created.map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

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
    if hit.get() || cancelled() {
        return Ok(None);
    }

    let mut buf = vec![0u8; buf_size];
    let read_res = decoder.read_image(&mut buf);
    if hit.get() || cancelled() {
        return Ok(None);
    }
    read_res.map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let has_alpha = decoder.has_alpha();
    let expected = pixel_count
        .checked_mul(if has_alpha { 4 } else { 3 })
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "WebP buffer overflow"))?;
    if buf.len() != expected {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!(
                "expected {expected} WebP bytes for {width}x{height}, got {}",
                buf.len()
            ),
        ));
    }
    Ok(Some(WebpRaw {
        width,
        height,
        pixel_count,
        has_alpha,
        orientation,
        icc_profile,
        buf,
    }))
}

fn decode_stream_owned<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
    edge: Option<u32>,
) -> Result<DecodedImage, DecodeError> {
    let hit = Cell::new(false);
    let raw = decode_raw(reader, max_pixels, &|| false, &hit)?.ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::CorruptData,
            "WebP decode unexpectedly cancelled",
        )
    })?;
    let (dst_w, dst_h) = edge.map_or((raw.width, raw.height), |e| {
        cover_size(raw.width, raw.height, e)
    });
    let channels = if raw.has_alpha { 4 } else { 3 };
    let (width, height, rgba) = if (dst_w, dst_h) == (raw.width, raw.height) {
        let rgba = if raw.has_alpha {
            validate_rgba_len(raw.buf, raw.pixel_count, raw.width, raw.height)?
        } else {
            expand_rgb_to_rgba_in_place(raw.buf, raw.pixel_count)?
        };
        (raw.width, raw.height, rgba)
    } else {
        let mut out = vec![0u8; dst_w as usize * dst_h as usize * 4];
        downscale_packed_into(
            (raw.width, raw.height),
            &raw.buf,
            channels,
            (dst_w, dst_h),
            &mut out,
            &|| false,
        )?;
        (dst_w, dst_h, out)
    };
    let color_hint = derive_color_hint(raw.icc_profile.as_deref(), false);
    Ok(DecodedImage {
        width,
        height,
        source_size: (raw.width, raw.height),
        rgba,
        orientation: raw.orientation,
        icc_profile: raw.icc_profile,
        color_hint,
    })
}

fn decode_stream_into<R: BufRead + Seek>(
    reader: R,
    max_pixels: u64,
    target_size: &mut dyn FnMut(u32, u32) -> (u32, u32),
    cancelled: &dyn Fn() -> bool,
    hit: &Cell<bool>,
    sink: &mut dyn PixelSink,
) -> Result<Option<DecodedMeta>, DecodeError> {
    let Some(raw) = decode_raw(reader, max_pixels, cancelled, hit)? else {
        return Ok(None);
    };
    let (dst_w, dst_h) = target_size(raw.width, raw.height);
    let dst_w = dst_w.clamp(1, raw.width);
    let dst_h = dst_h.clamp(1, raw.height);
    let channels = if raw.has_alpha { 4 } else { 3 };
    let dst = sink.alloc(dst_w, dst_h, raw.orientation).ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::CorruptData,
            "destination buffer unavailable",
        )
    })?;
    let expected_dst = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| DecodeError::pixel_limit(dst_w, dst_h, max_pixels))?;
    if dst.len() < expected_dst {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            "destination buffer too small",
        ));
    }
    if (dst_w, dst_h) == (raw.width, raw.height) {
        expand_row_8bit(&raw.buf, channels, &mut dst[..expected_dst]);
    } else if !downscale_packed_into(
        (raw.width, raw.height),
        &raw.buf,
        channels,
        (dst_w, dst_h),
        dst,
        cancelled,
    )? {
        return Ok(None);
    }
    let color_hint = derive_color_hint(raw.icc_profile.as_deref(), false);
    Ok(Some(DecodedMeta {
        width: dst_w,
        height: dst_h,
        source_size: (raw.width, raw.height),
        orientation: raw.orientation,
        icc_profile: raw.icc_profile,
        color_hint,
    }))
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

    #[test]
    fn downscales_opaque_and_alpha_webp_and_honors_cancellation() {
        let mut rgba = Vec::with_capacity(8 * 8 * 4);
        for y in 0..8u32 {
            for x in 0..8u32 {
                let a = if x < 4 { 255 } else { 0 };
                let r = if x < 4 { 240 } else { 0 };
                let b = if y < 4 { 20 } else { 200 };
                rgba.extend_from_slice(&[r, 0, b, a]);
            }
        }
        let mut encoded = Vec::new();
        image_webp::WebPEncoder::new(&mut encoded)
            .encode(&rgba, 8, 8, image_webp::ColorType::Rgba8)
            .unwrap();
        let req = DecodeRequest::from_bytes(encoded, ImageFormat::WebP, 64);
        let (meta, out) = WebpDecoder
            .decode_into(
                &req,
                |_, _| (2, 2),
                &|| false,
                |w, h, _| vec![0u8; w as usize * h as usize * 4],
            )
            .unwrap()
            .unwrap();
        assert_eq!((meta.width, meta.height, meta.source_size), (2, 2, (8, 8)));
        assert_eq!(&out[0..4], &[240, 0, 20, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 0]);
        assert_eq!(&out[8..12], &[240, 0, 200, 255]);
        assert_eq!(&out[12..16], &[0, 0, 0, 0]);

        let cancelled = WebpDecoder
            .decode_into(
                &req,
                |_, _| (2, 2),
                &|| true,
                |w, h, _| vec![0u8; w as usize * h as usize * 4],
            )
            .unwrap();
        assert!(cancelled.is_none());
    }
}
