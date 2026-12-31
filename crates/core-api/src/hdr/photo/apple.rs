//! Apple HEIC HDR gain map metadata (`MakerNote` tags 33 & 48) and reconstruction.
//!
//! References:
//! - Apple Developer Documentation: "Applying Apple HDR effect to your photos"
//!   (auxiliary image `urn:com:apple:photo:2020:aux:hdrgainmap`, MakerNote keys 33 & 48)
//! - ITU-R BT.709-6 §1.2 (transfer function used to encode the 8-bit auxiliary gain map)

#[cfg(any(target_os = "linux", test))]
use albumen_model::Orientation;

#[cfg(any(target_os = "linux", test))]
use super::color::{F16_ONE, f32_to_f16, is_identity_matrix, luma_bt709, mat3_mul, srgb_u8_lut};
#[cfg(any(target_os = "linux", test))]
use super::gainmap::{BaseImage, map_oriented_coord};

pub(crate) const APPLE_GAIN_MAP_URN: &str = "urn:com:apple:photo:2020:aux:hdrgainmap";

#[cfg(any(target_os = "linux", test))]
const APPLE_SIG: &[u8] = b"Apple iOS\0";
#[cfg(any(target_os = "linux", test))]
const BYTE_ORDER_AT: usize = 12;
#[cfg(any(target_os = "linux", test))]
const ENTRIES_AT: usize = 14;
#[cfg(any(target_os = "linux", test))]
const ENTRY_LEN: usize = 12;
#[cfg(any(target_os = "linux", test))]
const TAG_HDR_HEADROOM: u16 = 33; // 0x0021
#[cfg(any(target_os = "linux", test))]
const TAG_HDR_GAIN: u16 = 48; // 0x0030

#[cfg(any(target_os = "linux", test))]
/// Computes Apple HDR native headroom multiplier (`>= 1.0`) from MakerNote tags 33 & 48.
///
/// Exact piecewise formula from Apple's published documentation:
/// - If `maker33 < 1.0`:
///   - `maker48 <= 0.01` -> `stops = -20.0 * maker48 + 1.8`
///   - else -> `stops = -0.101 * maker48 + 1.601`
/// - Else (`maker33 >= 1.0`):
///   - `maker48 <= 0.01` -> `stops = -70.0 * maker48 + 3.0`
///   - else -> `stops = -0.303 * maker48 + 2.303`
/// - `headroom = 2.0_f32.powf(stops.max(0.0))`
pub(crate) fn apple_headroom_from_tags(maker33: f32, maker48: f32) -> Option<f32> {
    if !maker33.is_finite() || !maker48.is_finite() || maker33 < 0.0 || maker48 < 0.0 {
        return None;
    }
    let stops = if maker33 < 1.0 {
        if maker48 <= 0.01 {
            -20.0 * maker48 + 1.8
        } else {
            -0.101 * maker48 + 1.601
        }
    } else if maker48 <= 0.01 {
        -70.0 * maker48 + 3.0
    } else {
        -0.303 * maker48 + 2.303
    };
    if !stops.is_finite() {
        return None;
    }
    let headroom = 2.0_f32.powf(stops.max(0.0));
    (headroom.is_finite() && headroom > 1.0).then_some(headroom)
}

/// Parses MakerNote tags `33` and `48` from a raw `Apple iOS\0` MakerNote buffer.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_apple_makernote_hdr_tags(note: &[u8]) -> Option<(f32, f32)> {
    if !note.starts_with(APPLE_SIG) {
        return None;
    }
    let little = match note.get(BYTE_ORDER_AT..ENTRIES_AT)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let s = note.get(at..at.checked_add(2)?)?;
        Some(if little {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let s = note.get(at..at.checked_add(4)?)?;
        Some(if little {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let i32_at = |at: usize| -> Option<i32> {
        let s = note.get(at..at.checked_add(4)?)?;
        Some(if little {
            i32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            i32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let read_float = |entry_at: usize| -> Option<f32> {
        let field_type = u16_at(entry_at + 2)?;
        let count = u32_at(entry_at + 4)?;
        if count != 1 {
            return None;
        }
        let val = match field_type {
            11 => f32::from_bits(u32_at(entry_at + 8)?), // FLOAT (inline 4 bytes)
            12 => {
                // DOUBLE (8 bytes via offset)
                let off = u32_at(entry_at + 8)? as usize;
                let s = note.get(off..off.checked_add(8)?)?;
                let bits = if little {
                    u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
                } else {
                    u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
                };
                f64::from_bits(bits) as f32
            }
            5 => {
                // RATIONAL (two u32 via offset)
                let off = u32_at(entry_at + 8)? as usize;
                let num = u32_at(off)?;
                let den = u32_at(off.checked_add(4)?)?;
                if den == 0 {
                    return None;
                }
                (f64::from(num) / f64::from(den)) as f32
            }
            10 => {
                // SRATIONAL (two i32 via offset)
                let off = u32_at(entry_at + 8)? as usize;
                let num = i32_at(off)?;
                let den = i32_at(off.checked_add(4)?)?;
                if den == 0 {
                    return None;
                }
                (f64::from(num) / f64::from(den)) as f32
            }
            _ => return None,
        };
        val.is_finite().then_some(val)
    };

    let count = usize::from(u16_at(ENTRIES_AT)?);
    let mut tag33 = None;
    let mut tag48 = None;
    for i in 0..count {
        let at = ENTRIES_AT + 2 + i * ENTRY_LEN;
        if at.checked_add(ENTRY_LEN).is_none_or(|n| n > note.len()) {
            break;
        }
        match u16_at(at)? {
            TAG_HDR_HEADROOM => tag33 = read_float(at),
            TAG_HDR_GAIN => tag48 = read_float(at),
            _ => {}
        }
    }
    Some((tag33?, tag48?))
}

/// Extracts Apple MakerNote tags 33 & 48 from a raw EXIF blob (starting at `Exif\0\0`,
/// a 4-byte HEIF Exif offset prefix, or directly at the TIFF header `II`/`MM`).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn extract_apple_headroom_from_exif(exif: &[u8]) -> Option<f32> {
    let tiff = if let Some(rest) = exif.strip_prefix(b"Exif\0\0") {
        rest
    } else if exif.len() >= 8 && matches!(&exif[4..6], b"II" | b"MM") {
        let off = u32::from_be_bytes([exif[0], exif[1], exif[2], exif[3]]) as usize;
        exif.get(4usize.checked_add(off)?..)?
    } else if exif.starts_with(b"II") || exif.starts_with(b"MM") {
        exif
    } else {
        return None;
    };
    let makernote = find_exif_makernote(tiff)?;
    let (m33, m48) = parse_apple_makernote_hdr_tags(makernote)?;
    apple_headroom_from_tags(m33, m48)
}

#[cfg(any(target_os = "linux", test))]
fn find_exif_makernote(tiff: &[u8]) -> Option<&[u8]> {
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[0..4] {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let s = tiff.get(at..at.checked_add(2)?)?;
        Some(if little {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let s = tiff.get(at..at.checked_add(4)?)?;
        Some(if little {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let ifd0 = u32_at(4)? as usize;
    let exif_ifd = find_tag_u32(ifd0, 0x8769, u16_at, u32_at)? as usize;
    let count = usize::from(u16_at(exif_ifd)?);
    if count > 512 {
        return None;
    }
    for i in 0..count {
        let at = exif_ifd.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        if u16_at(at)? == 0x927C {
            // MakerNote (typically UNDEFINED type 7).
            let len = u32_at(at + 4)? as usize;
            let off = u32_at(at + 8)? as usize;
            return tiff.get(off..off.checked_add(len)?);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn find_tag_u32(
    ifd: usize,
    wanted: u16,
    u16_at: impl Fn(usize) -> Option<u16>,
    u32_at: impl Fn(usize) -> Option<u32>,
) -> Option<u32> {
    let count = usize::from(u16_at(ifd)?);
    if count > 512 {
        return None;
    }
    for i in 0..count {
        let at = ifd.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        if u16_at(at)? == wanted && u16_at(at + 2)? == 4 && u32_at(at + 4)? == 1 {
            return u32_at(at + 8);
        }
    }
    None
}

/// ITU-R BT.709-6 §1.2 inverse OETF applied to an 8-bit Apple auxiliary gain map sample.
#[inline]
#[cfg(any(target_os = "linux", test))]
pub(crate) fn bt709_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v < 0.081 {
        v / 4.5
    } else {
        ((v + 0.099) / 1.099).powf(1.0 / 0.45)
    }
}

#[cfg(any(target_os = "linux", test))]
fn bt709_u8_lut() -> &'static [f32; 256] {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|i| bt709_to_linear(i as f32 / 255.0)))
}

/// Applies Apple's gain-map reconstruction formula:
/// `hdr_rgb = sdr_rgb * (1.0 + (eff_headroom - 1.0) * gainmap)`
/// where `eff_headroom = native_headroom.min(display_headroom)`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn apply_apple_gain_map(
    base: BaseImage<'_>,
    gm_size: (u32, u32),
    gm_gray: &[u8],
    native_headroom: f32,
    display_headroom: f32,
    orientation: Orientation,
    cancelled: &dyn Fn() -> bool,
) -> Option<(u32, u32, Vec<u16>, f32)> {
    let (bw, bh) = base.size;
    let base_rgba = base.rgba;
    let base_to_bt709 = base.to_bt709;
    let (gw, gh) = gm_size;
    if bw == 0 || bh == 0 || gw == 0 || gh == 0 || native_headroom <= 1.0 || display_headroom <= 1.0
    {
        return None;
    }
    let count = (bw as usize).checked_mul(bh as usize)?;
    if base_rgba.len() != count.checked_mul(4)?
        || gm_gray.len() != (gw as usize).checked_mul(gh as usize)?
    {
        return None;
    }
    let eff = native_headroom.min(display_headroom);
    let boost = eff - 1.0;
    let srgb = srgb_u8_lut();
    let gm_lut = bt709_u8_lut();
    let identity_mat = is_identity_matrix(base_to_bt709);
    let (out_w, out_h) = if orientation.swaps_axes() {
        (bh, bw)
    } else {
        (bw, bh)
    };
    let mut out = vec![0u16; count.checked_mul(4)?];
    let mut peak = 0.0_f32;
    let same = bw == gw && bh == gh;

    for y in 0..bh {
        if (y & 63) == 0 && cancelled() {
            return None;
        }
        let (y0, y1, fy) = if same {
            (y as usize, y as usize, 0.0)
        } else {
            let gy = ((y as f32 + 0.5) * gh as f32 / bh as f32 - 0.5).clamp(0.0, (gh - 1) as f32);
            let y0 = gy.floor() as usize;
            let y1 = (y0 + 1).min(gh as usize - 1);
            (y0, y1, gy - y0 as f32)
        };
        for x in 0..bw {
            let bi = (y as usize * bw as usize + x as usize) * 4;
            let lin = [
                srgb[usize::from(base_rgba[bi])],
                srgb[usize::from(base_rgba[bi + 1])],
                srgb[usize::from(base_rgba[bi + 2])],
            ];
            let bt709 = if identity_mat {
                lin
            } else {
                mat3_mul(base_to_bt709, lin)
            };
            let g_lin = if same {
                gm_lut[usize::from(gm_gray[y0 * gw as usize + x as usize])]
            } else {
                let gx =
                    ((x as f32 + 0.5) * gw as f32 / bw as f32 - 0.5).clamp(0.0, (gw - 1) as f32);
                let x0 = gx.floor() as usize;
                let x1 = (x0 + 1).min(gw as usize - 1);
                let fx = gx - x0 as f32;
                let p00 = gm_gray[y0 * gw as usize + x0];
                let p10 = gm_gray[y0 * gw as usize + x1];
                let p01 = gm_gray[y1 * gw as usize + x0];
                let p11 = gm_gray[y1 * gw as usize + x1];
                if p00 == p10 && p00 == p01 && p00 == p11 {
                    gm_lut[usize::from(p00)]
                } else {
                    let top = f32::from(p00) + (f32::from(p10) - f32::from(p00)) * fx;
                    let bot = f32::from(p01) + (f32::from(p11) - f32::from(p01)) * fx;
                    bt709_to_linear((top + (bot - top) * fy) / 255.0)
                }
            };
            let mult = 1.0 + boost * g_lin;
            let rgb = [bt709[0] * mult, bt709[1] * mult, bt709[2] * mult];
            let lum = luma_bt709(rgb);
            if lum.is_finite() && lum > peak {
                peak = lum;
            }
            let (dx, dy) = map_oriented_coord(x, y, bw, bh, orientation);
            let oi = (dy as usize * out_w as usize + dx as usize) * 4;
            out[oi] = f32_to_f16(rgb[0]);
            out[oi + 1] = f32_to_f16(rgb[1]);
            out[oi + 2] = f32_to_f16(rgb[2]);
            out[oi + 3] = F16_ONE;
        }
    }
    Some((out_w, out_h, out, peak))
}
