//! PNG `cICP` header probing and 8/16-bit HDR decoding (PQ / HLG).
//!
//! Standards referenced:
//! - W3C PNG Third Edition §11.3.2.1 (`cICP` chunk takes precedence over `iCCP`, `sRGB`, `gAMA`, `cHRM`)
//! - ITU-T H.273 Table 2/3/4 (`color_primaries`, `transfer_characteristics`, `matrix_coefficients`)
//! - ITU-R BT.2100-2 Tables 4 & 5 (PQ / HLG), BT.2408-7 §2 (203 cd/m²), BT.2390-11 §5.4.1 (EETF)

use std::io::{BufRead, Read, Seek};

use albumen_decode::parse_exif_orientation;
use albumen_model::Orientation;
use png::{ColorType, Decoder as RawPngDecoder, Limits, Transformations};

use super::color::{
    F16_ONE, Primaries, REFERENCE_WHITE_NITS, apply_eetf_in_place, code_to_unit, f32_to_f16,
    hlg_inverse_oetf, hlg_ootf_1000, mat3_mul, pq_eotf,
};
use super::gainmap::map_oriented_coord;
use super::{HdrKind, HdrPhoto};
use crate::viewer::{DEFAULT_VIEWER_MAX_PIXELS, ViewerError};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_PNG_HEADER_MEMORY: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PngTransfer {
    Pq,
    Hlg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PngCicp {
    pub(crate) primaries: Primaries,
    pub(crate) transfer: PngTransfer,
    pub(crate) full_range: bool,
}

impl PngCicp {
    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 4 {
            return None;
        }
        // Only RGB identity coding (matrix_coefficients == 0) is valid in PNG cICP.
        if bytes[2] != 0 {
            return None;
        }
        let primaries = Primaries::from_h273(bytes[0])?;
        let transfer = match bytes[1] {
            16 => PngTransfer::Pq,
            18 => PngTransfer::Hlg,
            _ => return None,
        };
        let full_range = match bytes[3] {
            0 => false,
            1 => true,
            _ => return None,
        };
        Some(Self {
            primaries,
            transfer,
            full_range,
        })
    }

    pub(crate) fn kind(self) -> HdrKind {
        match self.transfer {
            PngTransfer::Pq => HdrKind::Pq,
            PngTransfer::Hlg => HdrKind::Hlg,
        }
    }
}

/// Fast chunk-header probe for `hdr::kind()`. Stops immediately at `IDAT` or `IEND`.
pub(crate) fn probe_png_kind<R: Read>(mut reader: R) -> Option<HdrKind> {
    let mut sig = [0u8; 8];
    reader.read_exact(&mut sig).ok()?;
    if &sig != PNG_SIG {
        return None;
    }
    let mut seen_cicp = None;
    let mut chunk_hdr = [0u8; 8];
    for _ in 0..4096 {
        if reader.read_exact(&mut chunk_hdr).is_err() {
            return None;
        }
        let len = u32::from_be_bytes([chunk_hdr[0], chunk_hdr[1], chunk_hdr[2], chunk_hdr[3]]);
        let kind = &chunk_hdr[4..8];
        if kind == b"IDAT" || kind == b"IEND" {
            return seen_cicp.map(PngCicp::kind);
        }
        if kind == b"cICP" {
            if len != 4 || seen_cicp.is_some() {
                return None;
            }
            let mut body = [0u8; 4];
            reader.read_exact(&mut body).ok()?;
            // Invalid or non-HDR cICP wins over everything else -> SDR (`None`).
            seen_cicp = Some(PngCicp::from_bytes(&body)?);
            let mut crc = [0u8; 4];
            reader.read_exact(&mut crc).ok()?;
        } else {
            let skip = u64::from(len).checked_add(4)?;
            let copied =
                std::io::copy(&mut reader.by_ref().take(skip), &mut std::io::sink()).ok()?;
            if copied != skip {
                return None;
            }
        }
    }
    None
}

/// Decodes a `cICP` PQ or HLG PNG (8-bit or 16-bit) directly into linear BT.709 binary16 RGBA.
///
/// Returns `Ok(None)` if the PNG has no valid HDR `cICP` chunk (or if cancelled).
pub(crate) fn decode_png_hdr<R: BufRead + Seek>(
    mut reader: R,
    short_edge: Option<u32>,
    headroom: f32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    // Probe `cICP` first so SDR PNGs and invalid/unsupported `cICP` chunks return
    // `Ok(None)` quickly without failing inside the PNG decoder's strict cICP check.
    if probe_png_kind(&mut reader).is_none() {
        return Ok(None);
    }
    reader
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|e| ViewerError::Io(e.to_string()))?;
    let mut decoder = RawPngDecoder::new_with_limits(
        reader,
        Limits {
            bytes: MAX_PNG_HEADER_MEMORY,
        },
    );
    decoder.set_transformations(Transformations::EXPAND);
    let header = decoder
        .read_header_info()
        .map_err(|_| ViewerError::CorruptData)?;
    let (w, h) = (header.width, header.height);
    if w == 0 || h == 0 {
        return Err(ViewerError::CorruptData);
    }
    if u64::from(w) * u64::from(h) > DEFAULT_VIEWER_MAX_PIXELS {
        return Err(ViewerError::PixelLimitExceeded);
    }
    let mut png_reader = decoder.read_info().map_err(|_| ViewerError::CorruptData)?;
    let info = png_reader.info();
    let Some(raw_cicp) = info.coding_independent_code_points else {
        return Ok(None);
    };
    let cicp_bytes = [
        raw_cicp.color_primaries,
        raw_cicp.transfer_function,
        raw_cicp.matrix_coefficients,
        u8::from(raw_cicp.is_video_full_range_image),
    ];
    let Some(cicp) = PngCicp::from_bytes(&cicp_bytes) else {
        return Ok(None);
    };
    let orientation = info
        .exif_metadata
        .as_deref()
        .map_or(Orientation::IDENTITY, parse_exif_orientation);
    let full_size = if orientation.swaps_axes() {
        (h, w)
    } else {
        (w, h)
    };

    if cancelled() {
        return Ok(None);
    }

    let buf_size = png_reader
        .output_buffer_size()
        .ok_or(ViewerError::PixelLimitExceeded)?;
    let max_buf = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(8))
        .ok_or(ViewerError::PixelLimitExceeded)?;
    if buf_size > max_buf {
        return Err(ViewerError::PixelLimitExceeded);
    }
    let mut buf = vec![0u8; buf_size];
    let out = png_reader
        .next_frame(&mut buf)
        .map_err(|_| ViewerError::CorruptData)?;
    if cancelled() {
        return Ok(None);
    }
    if out.color_type == ColorType::Indexed {
        return Err(ViewerError::CorruptData);
    }
    let bits = out.bit_depth as u8;
    if !matches!(bits, 8 | 16) {
        return Err(ViewerError::CorruptData);
    }
    let channels = out.color_type.samples();
    let sample_bytes = if bits == 16 { 2 } else { 1 };
    let expected = (out.width as usize)
        .checked_mul(out.height as usize)
        .and_then(|n| n.checked_mul(channels))
        .and_then(|n| n.checked_mul(sample_bytes))
        .ok_or(ViewerError::CorruptData)?;
    buf.truncate(out.buffer_size());
    if buf.len() != expected {
        return Err(ViewerError::CorruptData);
    }

    let Some(mut linear) = decode_samples_to_linear_bt709(
        &buf,
        (out.width, out.height),
        channels,
        bits,
        cicp,
        cancelled,
    ) else {
        return Ok(None);
    };
    let (lw, lh) = match short_edge.filter(|&e| e > 0 && e < out.width.min(out.height)) {
        Some(edge) => {
            let short = out.width.min(out.height);
            let dst_w =
                ((u64::from(out.width) * u64::from(edge)).div_ceil(u64::from(short))) as u32;
            let dst_h =
                ((u64::from(out.height) * u64::from(edge)).div_ceil(u64::from(short))) as u32;
            linear = downscale_linear_rgb(&linear, (out.width, out.height), (dst_w, dst_h));
            (dst_w, dst_h)
        }
        None => (out.width, out.height),
    };
    if cancelled() {
        return Ok(None);
    }
    let peak = apply_eetf_in_place(&mut linear, headroom);
    let (width, height, pixels) = pack_oriented_f16(&linear, (lw, lh), orientation);
    Ok(Some(HdrPhoto {
        width,
        height,
        full_size,
        pixels,
        peak,
    }))
}

/// Converts packed big-endian integer PQ/HLG samples (8/10/12/16-bit) to linear BT.709 RGB
/// normalized to BT.2408 diffuse white (`1.0 = 203 cd/m²`).
pub(crate) fn decode_samples_to_linear_bt709(
    data: &[u8],
    size: (u32, u32),
    channels: usize,
    bits: u8,
    cicp: PngCicp,
    cancelled: &dyn Fn() -> bool,
) -> Option<Vec<[f32; 3]>> {
    let (w, h) = size;
    let count = (w as usize).checked_mul(h as usize)?;
    let bytes_per_sample = if bits > 8 { 2 } else { 1 };
    let px_bytes = channels.checked_mul(bytes_per_sample)?;
    if data.len() != count.checked_mul(px_bytes)? {
        return None;
    }
    let levels = 1usize << bits;
    let max_idx = levels - 1;
    let eotf_lut: Vec<f32> = (0..levels)
        .map(|code| {
            let v = code_to_unit(code as u16, bits, cicp.full_range);
            match cicp.transfer {
                PngTransfer::Pq => pq_eotf(v) / REFERENCE_WHITE_NITS,
                PngTransfer::Hlg => hlg_inverse_oetf(v),
            }
        })
        .collect();
    let weights = cicp.primaries.luma_weights();
    let mat = cicp.primaries.to_bt709_matrix();
    let identity = cicp.primaries == Primaries::Bt709;
    let mut out = Vec::with_capacity(count);
    let read_code = |px: &[u8], ch: usize| -> usize {
        if bytes_per_sample == 1 {
            usize::from(px[ch])
        } else {
            usize::from(u16::from_be_bytes([px[ch * 2], px[ch * 2 + 1]])).min(max_idx)
        }
    };
    for y in 0..h as usize {
        if (y & 63) == 0 && cancelled() {
            return None;
        }
        let row = &data[y * w as usize * px_bytes..(y + 1) * w as usize * px_bytes];
        for x in 0..w as usize {
            let px = &row[x * px_bytes..(x + 1) * px_bytes];
            let (r_i, g_i, b_i) = if channels <= 2 {
                let g = read_code(px, 0);
                (g, g, g)
            } else {
                (read_code(px, 0), read_code(px, 1), read_code(px, 2))
            };
            let src_rgb = match cicp.transfer {
                PngTransfer::Pq => [eotf_lut[r_i], eotf_lut[g_i], eotf_lut[b_i]],
                PngTransfer::Hlg => {
                    let scene = [eotf_lut[r_i], eotf_lut[g_i], eotf_lut[b_i]];
                    let nits = hlg_ootf_1000(scene, weights);
                    [
                        nits[0] / REFERENCE_WHITE_NITS,
                        nits[1] / REFERENCE_WHITE_NITS,
                        nits[2] / REFERENCE_WHITE_NITS,
                    ]
                }
            };
            let bt709 = if identity {
                src_rgb
            } else {
                mat3_mul(mat, src_rgb)
            };
            out.push(bt709);
        }
    }
    Some(out)
}

/// Area-average downscale in linear light (preserves negative wide-gamut values and energy).
pub(crate) fn downscale_linear_rgb(
    src: &[[f32; 3]],
    (sw, sh): (u32, u32),
    (dw, dh): (u32, u32),
) -> Vec<[f32; 3]> {
    if (sw, sh) == (dw, dh) {
        return src.to_vec();
    }
    let mut out = Vec::with_capacity(dw as usize * dh as usize);
    for dy in 0..dh {
        let y0 = (u64::from(dy) * u64::from(sh) / u64::from(dh)) as usize;
        let y1 = (u64::from(dy + 1) * u64::from(sh)).div_ceil(u64::from(dh)) as usize;
        let y1 = y1.max(y0 + 1).min(sh as usize);
        for dx in 0..dw {
            let x0 = (u64::from(dx) * u64::from(sw) / u64::from(dw)) as usize;
            let x1 = (u64::from(dx + 1) * u64::from(sw)).div_ceil(u64::from(dw)) as usize;
            let x1 = x1.max(x0 + 1).min(sw as usize);
            let mut sum = [0.0_f32; 3];
            let mut cnt = 0u32;
            for y in y0..y1 {
                let row = y * sw as usize;
                for x in x0..x1 {
                    let p = src[row + x];
                    sum[0] += p[0];
                    sum[1] += p[1];
                    sum[2] += p[2];
                    cnt += 1;
                }
            }
            let inv = 1.0 / cnt.max(1) as f32;
            out.push([sum[0] * inv, sum[1] * inv, sum[2] * inv]);
        }
    }
    out
}

/// Packs linear BT.709 RGB into oriented IEEE 754 binary16 RGBA (`alpha = 1.0`).
pub(crate) fn pack_oriented_f16(
    rgb: &[[f32; 3]],
    (w, h): (u32, u32),
    orientation: Orientation,
) -> (u32, u32, Vec<u16>) {
    let (out_w, out_h) = if orientation.swaps_axes() {
        (h, w)
    } else {
        (w, h)
    };
    let mut out = vec![0u16; w as usize * h as usize * 4];
    for y in 0..h {
        for x in 0..w {
            let p = rgb[y as usize * w as usize + x as usize];
            let (dx, dy) = map_oriented_coord(x, y, w, h, orientation);
            let oi = (dy as usize * out_w as usize + dx as usize) * 4;
            out[oi] = f32_to_f16(p[0]);
            out[oi + 1] = f32_to_f16(p[1]);
            out[oi + 2] = f32_to_f16(p[2]);
            out[oi + 3] = F16_ONE;
        }
    }
    (out_w, out_h, out)
}
