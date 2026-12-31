//! Pure-Rust JPEG decoding (ADR 0008): `zune-jpeg` for full images, `jpeg-decoder` for
//! thumbnails because it can decode at a fraction of the size.

use std::io::{BufReader, Seek};
use std::sync::Mutex;

use albumen_model::{DecodeErrorKind, ImageFormat, Orientation};
use zune_jpeg::zune_core::bytestream::{ZByteReaderTrait, ZCursor};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::{JpegDecoder as ZuneJpegDecoder, JpegScale, ScanlineReadStatus, ScanlineStatus};

use crate::{
    DecodeError, DecodeRequest, DecodedImage, Decoder, MAX_ICC_BYTES, cap_icc_profile,
    check_pixel_limit, derive_color_hint, open_req_reader, parse_exif_orientation, rgba_from_gray,
    rgba_from_gray_alpha, rgba_from_rgb, validate_rgba_len,
};

const MAX_JPEG_SCANS: usize = 100;

/// JPEG backend powered by `zune-jpeg`.
#[derive(Debug, Default, Clone, Copy)]
pub struct JpegDecoder;

impl Decoder for JpegDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        fmt == ImageFormat::Jpeg
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        req.check_guards()?;
        if let (Some(bytes), Some(edge)) = (req.bytes.as_deref(), req.short_edge)
            && let Some(image) = decode_scaled(bytes, edge, req.max_pixels)?
        {
            return Ok(image);
        }
        if let Some(bytes) = req.bytes.as_deref() {
            decode_stream(ZCursor::new(bytes), req.max_pixels)
        } else {
            let file = open_req_reader(req)?;
            decode_stream(BufReader::new(file), req.max_pixels)
        }
    }
}

/// Decodes at the smallest of 1/8, 1/4 or 1/2 size whose shorter side is still at least
/// `edge` pixels long. This needs a fraction of the memory and leaves almost nothing to scale down afterwards.
///
/// Returns `None` when the full decoder has to do it: the image is already small, or
/// it uses a variant that this one does not handle.
fn decode_scaled(
    bytes: &[u8],
    edge: u32,
    max_pixels: u64,
) -> Result<Option<DecodedImage>, DecodeError> {
    let mut decoder = jpeg_decoder::Decoder::new(bytes);
    if decoder.read_info().is_err() {
        return Ok(None);
    }
    let Some(info) = decoder.info() else {
        return Ok(None);
    };
    let source_size = (u32::from(info.width), u32::from(info.height));
    check_pixel_limit(source_size.0, source_size.1, max_pixels)?;
    let short_edge = source_size.0.min(source_size.1);
    if edge == 0 || short_edge < edge.saturating_mul(2) {
        return Ok(None);
    }
    // The library stops as soon as one side is large enough, so ask for the shape of
    // this image instead of a square.
    let fit = |side: u32| {
        let side = (u64::from(side) * u64::from(edge)).div_ceil(u64::from(short_edge));
        u16::try_from(side.max(1)).unwrap_or(u16::MAX)
    };
    let Ok((width, height)) = decoder.scale(fit(source_size.0), fit(source_size.1)) else {
        return Ok(None);
    };
    let Ok(pixels) = decoder.decode() else {
        return Ok(None);
    };
    let (width, height) = (u32::from(width), u32::from(height));
    let pixel_count = check_pixel_limit(width, height, max_pixels)?;
    let rgba = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => rgba_from_rgb(&pixels, pixel_count)?,
        jpeg_decoder::PixelFormat::L8 => rgba_from_gray(&pixels, pixel_count)?,
        _ => return Ok(None),
    };
    let icc_profile = cap_icc_profile(decoder.icc_profile());
    Ok(Some(DecodedImage {
        width,
        height,
        source_size,
        rgba,
        orientation: decoder
            .exif_data()
            .map_or(Orientation::IDENTITY, parse_exif_orientation),
        color_hint: derive_color_hint(icc_profile.as_deref(), false),
        icc_profile,
    }))
}

fn options() -> DecoderOptions {
    DecoderOptions::new_fast()
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        // Reject truncated scans instead of silently filling missing pixels with 128.
        .set_strict_mode(true)
        .jpeg_set_max_scans(MAX_JPEG_SCANS)
        .jpeg_set_max_metadata_size(MAX_ICC_BYTES)
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
}

/// A checked, local JPEG kept open across pans. No decoded frame is cached.
/// Sequential JPEG needs the entropy stream preceding the selected rows.
/// Progressive files may also require the codec's coefficient buffer.
#[derive(Debug)]
pub struct JpegSource {
    file: Mutex<std::fs::File>,
    size: (u32, u32),
    orientation: Orientation,
    icc: Option<Vec<u8>>,
}

fn corrupt(message: impl ToString) -> DecodeError {
    DecodeError::new(DecodeErrorKind::CorruptData, message.to_string())
}

impl JpegSource {
    pub fn open(req: &DecodeRequest) -> Result<Self, DecodeError> {
        req.check_guards()?;
        if req.bytes.is_some() || req.format != ImageFormat::Jpeg {
            return Err(corrupt("expected a local JPEG"));
        }
        let file = open_req_reader(req)?;
        let mut decoder = ZuneJpegDecoder::new_with_options(BufReader::new(&file), options());
        decoder.decode_headers().map_err(corrupt)?;
        let info = decoder
            .info()
            .ok_or_else(|| corrupt("missing JPEG header"))?;
        let size = (u32::from(info.width), u32::from(info.height));
        check_pixel_limit(size.0, size.1, req.max_pixels)?;
        let orientation = info
            .exif_data
            .as_deref()
            .map_or(Orientation::IDENTITY, parse_exif_orientation);
        let icc = cap_icc_profile(decoder.icc_profile());
        drop(decoder);
        Ok(Self {
            file: Mutex::new(file),
            size,
            orientation,
            icc,
        })
    }

    pub fn orientation(&self) -> Orientation {
        self.orientation
    }
    pub fn icc_profile(&self) -> Option<&[u8]> {
        self.icc.as_deref()
    }
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Visit only the requested columns of each selected, unrotated RGBA row.
    /// Stop at the lower edge unless the caller requested the entire image.
    pub fn read_rows(
        &self,
        [x, y, w, h]: [u32; 4],
        mut visit: impl FnMut(&[u8]),
    ) -> Result<(), DecodeError> {
        let (width, height) = self.size;
        if w == 0 || h == 0 || x >= width || y >= height || w > width - x || h > height - y {
            return Err(corrupt("invalid JPEG region"));
        }
        let mut file = self
            .file
            .lock()
            .map_err(|_| corrupt("JPEG reader unavailable"))?;
        file.rewind().map_err(DecodeError::io)?;
        let mut decoder = ZuneJpegDecoder::new_with_options(BufReader::new(&*file), options());
        let mut lines = decoder.scanline_output();
        let stride = width as usize * 4;
        if lines.start().map_err(corrupt)? != ScanlineStatus::Ready
            || lines.output_height() != Some(height as usize)
            || lines.output_row_bytes() != Some(stride)
        {
            return Err(corrupt("invalid or changed JPEG dimensions"));
        }
        let start = y as usize;
        while lines.output_scanline() < start {
            let remaining = start - lines.output_scanline();
            if !matches!(lines.skip_scanlines(remaining).map_err(corrupt)?,ScanlineReadStatus::RowsProcessed{rows} if rows>0)
            {
                return Err(corrupt("truncated JPEG before region"));
            }
        }
        let end = (y + h) as usize;
        let mut stripe = vec![0; stride * 16];
        let columns = x as usize * 4..(x + w) as usize * 4;
        while lines.output_scanline() < end {
            let len = (end - lines.output_scanline()).min(16) * stride;
            match lines
                .read_scanlines(&mut stripe[..len], stride)
                .map_err(corrupt)?
            {
                ScanlineReadStatus::RowsProcessed { rows } if rows > 0 => {
                    for row in stripe[..rows * stride].chunks_exact(stride) {
                        visit(&row[columns.clone()]);
                    }
                }
                _ => return Err(corrupt("truncated JPEG region")),
            }
        }
        if end == height as usize && lines.finish().map_err(corrupt)? != ScanlineStatus::Complete {
            return Err(corrupt("incomplete JPEG scan"));
        }
        Ok(())
    }
}

fn decode_stream<R: ZByteReaderTrait>(
    reader: R,
    max_pixels: u64,
) -> Result<DecodedImage, DecodeError> {
    decode_buffer(reader, max_pixels, 0, Vec::new())
}

impl JpegDecoder {
    /// Decode an upright packed JPEG into a worker-owned buffer. Reject oversized
    /// coded dimensions before attempting any reduced decode.
    pub fn thumbnail(
        bytes: &[u8],
        max_pixels: u64,
        edge: u32,
        scratch: Vec<u8>,
    ) -> Result<DecodedImage, DecodeError> {
        decode_buffer(ZCursor::new(bytes), max_pixels, edge, scratch)
    }
}

fn decode_buffer<R: ZByteReaderTrait>(
    reader: R,
    max_pixels: u64,
    edge: u32,
    mut scratch: Vec<u8>,
) -> Result<DecodedImage, DecodeError> {
    let mut decoder = ZuneJpegDecoder::new_with_options(reader, options());

    decoder
        .decode_headers()
        .map_err(|err| DecodeError::new(DecodeErrorKind::CorruptData, err.to_string()))?;

    let info = decoder.info().ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::CorruptData,
            "JPEG header decoding produced no image info",
        )
    })?;

    let width = u32::from(info.width);
    let height = u32::from(info.height);
    let pixel_count = check_pixel_limit(width, height, max_pixels)?;

    let orientation = info
        .exif_data
        .as_deref()
        .map_or(Orientation::IDENTITY, parse_exif_orientation);
    let icc_profile = cap_icc_profile(decoder.icc_profile());
    let output_colorspace = decoder.output_colorspace().ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::CorruptData,
            "JPEG header decoding produced no output colorspace",
        )
    })?;

    let source_size = (width, height);
    let (width, height, rgba) = if edge > 0 && output_colorspace == ColorSpace::RGBA {
        let short = width.min(height);
        let scale = if short >= edge.saturating_mul(4) {
            Some(JpegScale::Quarter)
        } else if short >= edge.saturating_mul(2) {
            Some(JpegScale::Half)
        } else {
            None
        };
        if let Some(scale) = scale
            && let Some((w, h)) = decoder.scaled_dimensions(scale)
        {
            scratch.resize(w * h * 4, 0);
            decoder
                .decode_scaled_into(scale, &mut scratch)
                .map_err(corrupt)?;
            (w as u32, h as u32, scratch)
        } else {
            scratch.resize(pixel_count * 4, 0);
            decoder.decode_into(&mut scratch).map_err(corrupt)?;
            (width, height, scratch)
        }
    } else {
        let pixels = decoder.decode().map_err(corrupt)?;
        (
            width,
            height,
            pixels_to_rgba(output_colorspace, pixels, pixel_count, width, height)?,
        )
    };

    let color_hint = derive_color_hint(icc_profile.as_deref(), false);
    Ok(DecodedImage {
        width,
        height,
        source_size,
        rgba,
        orientation,
        icc_profile,
        color_hint,
    })
}

fn pixels_to_rgba(
    colorspace: ColorSpace,
    pixels: Vec<u8>,
    pixel_count: usize,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, DecodeError> {
    match colorspace {
        ColorSpace::RGBA => validate_rgba_len(pixels, pixel_count, width, height),
        ColorSpace::RGB => rgba_from_rgb(&pixels, pixel_count),
        ColorSpace::Luma => rgba_from_gray(&pixels, pixel_count),
        ColorSpace::LumaA => rgba_from_gray_alpha(&pixels, pixel_count),
        ColorSpace::CMYK => rgba_from_cmyk(&pixels, pixel_count),
        other => Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("unsupported JPEG output colorspace {other:?} for {width}x{height}"),
        )),
    }
}

fn rgba_from_cmyk(cmyk: &[u8], pixel_count: usize) -> Result<Vec<u8>, DecodeError> {
    let expected = pixel_count
        .checked_mul(4)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "CMYK buffer overflow"))?;
    if cmyk.len() != expected {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {expected} CMYK bytes, got {}", cmyk.len()),
        ));
    }
    let mut rgba = Vec::with_capacity(expected);
    for &[c, m, y, k] in cmyk.as_chunks::<4>().0 {
        let inv_k = u16::from(255 - k);
        let r = ((u16::from(255 - c) * inv_k) / 255) as u8;
        let g = ((u16::from(255 - m) * inv_k) / 255) as u8;
        let b = ((u16::from(255 - y) * inv_k) / 255) as u8;
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    Ok(rgba)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Minimal valid 1x1 grayscale baseline JFIF JPEG.
    pub(crate) const TINY_JPEG_1X1: &[u8] = &[
        0xFF, 0xD8, // SOI
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00, // APP0 JFIF
        0xFF, 0xDB, 0x00, 0x43, 0x00, // DQT table 0 (64x 1)
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, //
        0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, // SOF0
        0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // DHT DC 0
        0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // DHT AC 0
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, // SOS
        0x3F, // DC=0, AC=EOB, padded with 1s
        0xFF, 0xD9, // EOI
    ];

    #[test]
    fn checked_rows_enforce_guards_and_reject_truncation() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("gray.jpg");
        let mut req = DecodeRequest::from_path(path.clone(), ImageFormat::Jpeg, 0);
        req.is_cloud_placeholder = true;
        assert_eq!(
            JpegSource::open(&req).unwrap_err().kind(),
            DecodeErrorKind::CloudPlaceholderBlocked
        );
        req.is_cloud_placeholder = false;
        std::fs::File::create(&path)
            .unwrap()
            .write_all(TINY_JPEG_1X1)
            .unwrap();
        assert_eq!(
            JpegSource::open(&req).unwrap_err().kind(),
            DecodeErrorKind::PixelLimitExceeded
        );
        req.max_pixels = 1;
        let source = JpegSource::open(&req).unwrap();
        assert!(
            source
                .read_rows([1, 0, 1, 1], |_| panic!("invalid region"))
                .is_err()
        );
        let mut actual = Vec::new();
        source
            .read_rows([0, 0, 1, 1], |row| actual.extend_from_slice(row))
            .unwrap();
        assert_eq!(actual, JpegDecoder.decode(&req).unwrap().rgba);
        drop(source);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&TINY_JPEG_1X1[..TINY_JPEG_1X1.len() - 3])
            .unwrap();
        assert!(
            JpegSource::open(&req)
                .and_then(|s| s.read_rows([0, 0, 1, 1], |_| {}))
                .is_err()
        );
    }

    #[test]
    fn decodes_minimal_jpeg_and_enforces_pixel_limit() {
        let req = DecodeRequest::from_bytes(TINY_JPEG_1X1.to_vec(), ImageFormat::Jpeg, 16);
        let img = JpegDecoder.decode(&req).unwrap();
        assert_eq!(img.width, 1);
        assert_eq!(img.height, 1);
        assert_eq!(img.rgba.len(), 4);
        assert_eq!(img.rgba[3], 255);
        assert_eq!(img.orientation, Orientation::IDENTITY);

        let too_small = DecodeRequest::from_bytes(TINY_JPEG_1X1.to_vec(), ImageFormat::Jpeg, 0);
        let err = JpegDecoder.decode(&too_small).unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::PixelLimitExceeded);
    }

    /// Minimal valid 1x1 3-component baseline YCbCr JFIF JPEG with non-gray chroma.
    ///
    /// DC DHT has 1 symbol `0x08` (8-bit diff): Y=0x80 (+128 -> ~255),
    /// Cb=0x00 (-255 -> 0), Cr=0xFF (+255 -> red), each followed by AC EOB (`0`).
    /// Bitstream: `0_10000000_0` `0_00000000_0` `0_11111111_0` + 2 padding `1`s.
    const COLOR_JPEG_1X1: &[u8] = &[
        0xFF, 0xD8, // SOI
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00, // APP0 JFIF
        0xFF, 0xDB, 0x00, 0x43, 0x00, // DQT table 0 (64x 1)
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, //
        0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x01, 0x00, 0x01, 0x03, // SOF0 (3 components)
        0x01, 0x11, 0x00, // Y
        0x02, 0x11, 0x00, // Cb
        0x03, 0x11, 0x00, // Cr
        0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, // DHT DC 0 (1 symbol: cat 8)
        0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // DHT AC 0 (EOB)
        0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x00, 0x3F,
        0x00, // SOS
        0x40, 0x00, 0x07, 0xFB, // 0_10000000_0 0_00000000_0 0_11111111_0 11
        0xFF, 0xD9, // EOI
    ];

    #[test]
    fn decodes_color_rgb_jpeg() {
        let req = DecodeRequest::from_bytes(COLOR_JPEG_1X1.to_vec(), ImageFormat::Jpeg, 16);
        let img = JpegDecoder.decode(&req).unwrap();
        assert_eq!((img.width, img.height), (1, 1));
        assert_eq!(img.rgba.len(), 4);
        assert_eq!(img.rgba[3], 255);
        assert!(
            img.rgba[0] > img.rgba[1],
            "expected red-dominant pixel, got {:?}",
            img.rgba
        );
        assert!(
            img.rgba[0] > img.rgba[2],
            "expected red-dominant pixel, got {:?}",
            img.rgba
        );
    }

    #[test]
    fn rejects_corrupt_and_truncated_jpeg_cleanly() {
        let req = DecodeRequest::from_bytes(b"not a jpeg".to_vec(), ImageFormat::Jpeg, 1024);
        let err = JpegDecoder.decode(&req).unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::CorruptData);

        // Valid headers followed by truncated body (cuts off right after SOS header).
        let truncated = COLOR_JPEG_1X1[..COLOR_JPEG_1X1.len() - 6].to_vec();
        let req_trunc = DecodeRequest::from_bytes(truncated, ImageFormat::Jpeg, 1024);
        let err_trunc = JpegDecoder.decode(&req_trunc).unwrap_err();
        assert_eq!(err_trunc.kind(), DecodeErrorKind::CorruptData);
    }

    #[test]
    fn dispatches_explicit_output_colorspace_and_converts_cmyk() {
        assert_eq!(
            pixels_to_rgba(ColorSpace::RGBA, vec![1, 2, 3, 4], 1, 1, 1).unwrap(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            pixels_to_rgba(ColorSpace::RGB, vec![10, 20, 30], 1, 1, 1).unwrap(),
            vec![10, 20, 30, 255]
        );
        assert_eq!(
            pixels_to_rgba(ColorSpace::Luma, vec![42], 1, 1, 1).unwrap(),
            vec![42, 42, 42, 255]
        );
        assert_eq!(
            pixels_to_rgba(ColorSpace::LumaA, vec![42, 128], 1, 1, 1).unwrap(),
            vec![42, 42, 42, 128]
        );
        // CMYK: pure cyan (255, 0, 0, 0) -> (0, 255, 255, 255); black (0, 0, 0, 255) -> (0, 0, 0, 255).
        assert_eq!(
            pixels_to_rgba(ColorSpace::CMYK, vec![255, 0, 0, 0, 0, 0, 0, 255], 2, 2, 1).unwrap(),
            vec![0, 255, 255, 255, 0, 0, 0, 255]
        );
        // Unsupported / unmapped 4-channel colorspace (YCCK) must be rejected, not read as RGBA.
        let err_ycck = pixels_to_rgba(ColorSpace::YCCK, vec![1, 2, 3, 4], 1, 1, 1).unwrap_err();
        assert_eq!(err_ycck.kind(), DecodeErrorKind::CorruptData);
        let err_len = pixels_to_rgba(ColorSpace::RGBA, vec![1, 2, 3], 1, 1, 1).unwrap_err();
        assert_eq!(err_len.kind(), DecodeErrorKind::CorruptData);
    }
}
