//! Pure-Rust GIF decoder (frame 0 composited to RGBA) backed by `gif` (ADR 0008).

use std::cell::Cell;
use std::io::{BufReader, Cursor, Read};
use std::num::NonZeroU64;

use albumen_model::{DecodeErrorKind, ImageFormat, Orientation};
use gif::{ColorOutput, DecodeOptions, MemoryLimit};

use crate::cancel::CancelReader;
use crate::resize::{AreaDownscaler, cover_size};
use crate::{
    DecodeError, DecodeRequest, DecodedImage, DecodedMeta, Decoder, FnSink, PixelSink,
    cap_icc_slice, check_pixel_limit, derive_color_hint, open_req_reader,
};

const GIF_MEMORY_HEADROOM_BYTES: u64 = 1024 * 1024;

/// GIF backend powered by `gif` (decodes frame 0 onto an RGBA canvas).
#[derive(Debug, Default, Clone, Copy)]
pub struct GifDecoder;

impl Decoder for GifDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        fmt == ImageFormat::Gif
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        let edge = req.short_edge;
        let out = self.decode_into(
            req,
            |w, h| edge.map_or((w, h), |e| cover_size(w, h, e)),
            &|| false,
            |w, h, _| vec![0u8; w as usize * h as usize * 4],
        )?;
        match out {
            Some((meta, rgba)) => Ok(meta.with_rgba(rgba)),
            None => Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                "GIF decode unexpectedly cancelled",
            )),
        }
    }
}

impl GifDecoder {
    /// Decodes frame 0 directly into a downscaled caller-owned RGBA8 buffer,
    /// compositing subframes row-by-row into the downscaler so no second
    /// full-resolution canvas allocation is needed when scaling down.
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
            DecodeError::new(DecodeErrorKind::CorruptData, "GIF sink did not allocate")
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

fn decode_stream_into<R: Read>(
    reader: R,
    max_pixels: u64,
    target_size: &mut dyn FnMut(u32, u32) -> (u32, u32),
    cancelled: &dyn Fn() -> bool,
    hit: &Cell<bool>,
    sink: &mut dyn PixelSink,
) -> Result<Option<DecodedMeta>, DecodeError> {
    let mut options = DecodeOptions::new();
    options.set_color_output(ColorOutput::RGBA);
    let mem_bytes = max_pixels
        .saturating_mul(4)
        .saturating_add(GIF_MEMORY_HEADROOM_BYTES);
    if let Some(limit) = NonZeroU64::new(mem_bytes) {
        options.set_memory_limit(MemoryLimit::Bytes(limit));
    }

    let info_res = options.read_info(reader);
    if hit.get() || cancelled() {
        return Ok(None);
    }
    let mut decoder =
        info_res.map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let canvas_w = u32::from(decoder.width());
    let canvas_h = u32::from(decoder.height());
    let _canvas_pixels = check_pixel_limit(canvas_w, canvas_h, max_pixels)?;

    let icc_profile = cap_icc_slice(decoder.icc_profile());

    let (frame_w, frame_h, frame_left, frame_top) = {
        let frame_res = decoder.next_frame_info();
        if hit.get() || cancelled() {
            return Ok(None);
        }
        let frame_info = frame_res
            .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?
            .ok_or_else(|| {
                DecodeError::new(DecodeErrorKind::CorruptData, "GIF contains no image frames")
            })?;
        (
            u32::from(frame_info.width),
            u32::from(frame_info.height),
            u32::from(frame_info.left),
            u32::from(frame_info.top),
        )
    };

    if frame_left >= canvas_w || frame_top >= canvas_h {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!(
                "GIF frame origin ({frame_left}, {frame_top}) lies outside canvas {canvas_w}x{canvas_h}"
            ),
        ));
    }

    let frame_pixels = check_pixel_limit(frame_w, frame_h, max_pixels)?;
    let mut frame_buf = vec![0u8; frame_pixels * 4];
    let read_res = decoder.read_into_buffer(&mut frame_buf);
    if hit.get() || cancelled() {
        return Ok(None);
    }
    read_res.map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let (dst_w, dst_h) = target_size(canvas_w, canvas_h);
    let dst_w = dst_w.clamp(1, canvas_w);
    let dst_h = dst_h.clamp(1, canvas_h);
    let dst = sink
        .alloc(dst_w, dst_h, Orientation::IDENTITY)
        .ok_or_else(|| {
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

    let full_frame =
        frame_left == 0 && frame_top == 0 && frame_w == canvas_w && frame_h == canvas_h;
    if full_frame && (dst_w, dst_h) == (canvas_w, canvas_h) {
        dst[..expected_dst].copy_from_slice(&frame_buf);
    } else if full_frame {
        let mut scaler = AreaDownscaler::new((canvas_w, canvas_h), (dst_w, dst_h))?;
        let stride = canvas_w as usize * 4;
        for y in 0..canvas_h as usize {
            if cancelled() {
                return Ok(None);
            }
            scaler.push_rgba_row(&frame_buf[y * stride..(y + 1) * stride], false, dst);
        }
    } else {
        // Composite subframe rows virtually into the downscaler to skip allocating a full canvas.
        let copy_w = frame_w.min(canvas_w - frame_left) as usize;
        let copy_h = frame_h.min(canvas_h - frame_top) as usize;
        let src_stride = frame_w as usize * 4;
        let canvas_stride = canvas_w as usize * 4;
        let dst_x_off = frame_left as usize * 4;
        let byte_len = copy_w * 4;
        let mut row_buf = vec![0u8; canvas_stride];
        let mut scaler = AreaDownscaler::new((canvas_w, canvas_h), (dst_w, dst_h))?;
        for y in 0..canvas_h as usize {
            if cancelled() {
                return Ok(None);
            }
            let in_sub = y >= frame_top as usize && y < frame_top as usize + copy_h;
            if in_sub {
                let src_y = y - frame_top as usize;
                let src_start = src_y * src_stride;
                row_buf[dst_x_off..dst_x_off + byte_len]
                    .copy_from_slice(&frame_buf[src_start..src_start + byte_len]);
                scaler.push_rgba_row(&row_buf, false, dst);
            } else {
                if y == frame_top as usize + copy_h {
                    row_buf.fill(0);
                }
                scaler.push_rgba_row(&row_buf, false, dst);
            }
        }
    }

    let color_hint = derive_color_hint(icc_profile.as_deref(), false);
    Ok(Some(DecodedMeta {
        width: dst_w,
        height: dst_h,
        source_size: (canvas_w, canvas_h),
        orientation: Orientation::IDENTITY,
        icc_profile,
        color_hint,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn encode_gif(
        canvas_w: u16,
        canvas_h: u16,
        left: u16,
        top: u16,
        frame_w: u16,
        frame_h: u16,
        indices: &[u8],
    ) -> Vec<u8> {
        let palette = [255, 0, 0, 0, 255, 0];
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, canvas_w, canvas_h, &palette).unwrap();
            let frame = gif::Frame {
                left,
                top,
                width: frame_w,
                height: frame_h,
                buffer: Cow::Borrowed(indices),
                ..gif::Frame::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
        out
    }

    #[test]
    fn decodes_full_and_subframe_gif_onto_rgba_canvas() {
        let full = encode_gif(2, 2, 0, 0, 2, 2, &[0, 1, 1, 0]);
        let decoded = GifDecoder
            .decode(&DecodeRequest::from_bytes(full, ImageFormat::Gif, 16))
            .unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(
            decoded.rgba,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255
            ]
        );

        let sub = encode_gif(2, 2, 1, 1, 1, 1, &[1]);
        let decoded_sub = GifDecoder
            .decode(&DecodeRequest::from_bytes(sub, ImageFormat::Gif, 16))
            .unwrap();
        assert_eq!(
            decoded_sub.rgba,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 255]
        );
    }

    #[test]
    fn enforces_max_pixels_limit() {
        let gif_bytes = encode_gif(4, 4, 0, 0, 4, 4, &[0; 16]);
        let err = GifDecoder
            .decode(&DecodeRequest::from_bytes(gif_bytes, ImageFormat::Gif, 8))
            .unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::PixelLimitExceeded);
    }

    #[test]
    fn decodes_transparent_pixels_and_tiny_max_pixels_with_full_palette() {
        let mut palette = Vec::with_capacity(256 * 3);
        for i in 0..=255u8 {
            palette.extend_from_slice(&[i, 255 - i, 128]);
        }
        let mut out = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut out, 2, 1, &palette).unwrap();
            let frame = gif::Frame {
                width: 2,
                height: 1,
                transparent: Some(0),
                buffer: Cow::Borrowed(&[0, 1]),
                ..gif::Frame::default()
            };
            encoder.write_frame(&frame).unwrap();
        }

        // max_pixels=2 (8 bytes raw RGBA) must still succeed with a 256-color palette thanks to headroom.
        let decoded = GifDecoder
            .decode(&DecodeRequest::from_bytes(out, ImageFormat::Gif, 2))
            .unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(&decoded.rgba[0..4], &[0, 255, 128, 0]);
        assert_eq!(&decoded.rgba[4..8], &[1, 254, 128, 255]);
    }

    #[test]
    fn rejects_out_of_bounds_subframe() {
        let oob_x = encode_gif(2, 2, 2, 0, 1, 1, &[1]);
        let err_x = GifDecoder
            .decode(&DecodeRequest::from_bytes(oob_x, ImageFormat::Gif, 16))
            .unwrap_err();
        assert_eq!(err_x.kind(), DecodeErrorKind::CorruptData);

        let oob_y = encode_gif(2, 2, 0, 2, 1, 1, &[1]);
        let err_y = GifDecoder
            .decode(&DecodeRequest::from_bytes(oob_y, ImageFormat::Gif, 16))
            .unwrap_err();
        assert_eq!(err_y.kind(), DecodeErrorKind::CorruptData);
    }

    #[test]
    fn downscales_subframe_gif_without_full_canvas_and_honors_cancellation() {
        let sub = encode_gif(4, 4, 2, 2, 2, 2, &[1, 1, 1, 1]);
        let req = DecodeRequest::from_bytes(sub, ImageFormat::Gif, 16);
        let (meta, out) = GifDecoder
            .decode_into(
                &req,
                |_, _| (2, 2),
                &|| false,
                |w, h, _| vec![0u8; w as usize * h as usize * 4],
            )
            .unwrap()
            .unwrap();
        assert_eq!((meta.width, meta.height, meta.source_size), (2, 2, (4, 4)));
        assert_eq!(
            out,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 255]
        );

        let cancelled = GifDecoder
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
