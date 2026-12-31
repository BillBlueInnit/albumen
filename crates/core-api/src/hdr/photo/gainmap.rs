//! Shared HDR gain-map metadata, ISO 21496-1 binary decoder, Ultra HDR v1 XMP parser,
//! and fast linear-light reconstruction.
//!
//! Standards referenced:
//! - ISO 21496-1:2025 §6.5–§6.6 (binary metadata syntax & gain-map application math)
//! - Android Ultra HDR Image Format v1.0/v1.1 (`http://ns.adobe.com/hdr-gain-map/1.0/`)
//! - IEC 61966-2-1 (sRGB inverse EOTF)

use albumen_model::Orientation;

use super::color::{
    F16_ONE, f32_to_f16, is_identity_matrix, luma_bt709, mat3_mul, matrix_between, srgb_u8_lut,
};

/// Maximum accepted HDR headroom in stops (`2^16 = 65536×` reference white).
const MAX_HEADROOM_STOPS: f32 = 16.0;
/// Maximum accepted gain range (`gain_map_max - gain_map_min`) in stops.
const MAX_GAIN_SPAN_STOPS: f32 = 32.0;
/// Maximum accepted absolute offset.
const MAX_OFFSET_ABS: f32 = 16.0;
/// Maximum accepted gamma exponent.
const MAX_GAMMA: f32 = 100.0;

/// Per-channel gain-map parameters in base-2 logarithmic units (ISO 21496-1 §6.5).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChannelParams {
    pub(crate) gain_map_min: f32,
    pub(crate) gain_map_max: f32,
    pub(crate) gamma: f32,
    pub(crate) base_offset: f32,
    pub(crate) alternate_offset: f32,
}

/// Validated gain-map parameters shared by ISO 21496-1 and Ultra HDR v1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GainMapParams {
    pub(crate) is_multichannel: bool,
    pub(crate) use_base_colour_space: bool,
    pub(crate) base_hdr_headroom: f32,
    pub(crate) alternate_hdr_headroom: f32,
    pub(crate) channels: [ChannelParams; 3],
}

impl GainMapParams {
    /// Checks all mathematical invariants; returns `false` for contradictory or
    /// out-of-range metadata so callers fall back to SDR without guessing.
    pub(crate) fn is_valid(&self) -> bool {
        if !self.base_hdr_headroom.is_finite()
            || !self.alternate_hdr_headroom.is_finite()
            || self.base_hdr_headroom < 0.0
            || self.alternate_hdr_headroom < 0.0
            || self.base_hdr_headroom > MAX_HEADROOM_STOPS
            || self.alternate_hdr_headroom > MAX_HEADROOM_STOPS
            || (self.alternate_hdr_headroom - self.base_hdr_headroom).abs() < 1e-6
        {
            return false;
        }
        for ch in &self.channels {
            if !ch.gain_map_min.is_finite()
                || !ch.gain_map_max.is_finite()
                || !ch.gamma.is_finite()
                || !ch.base_offset.is_finite()
                || !ch.alternate_offset.is_finite()
                || ch.gamma <= 0.0
                || ch.gamma > MAX_GAMMA
                || ch.gain_map_min.abs() > MAX_GAIN_SPAN_STOPS
                || ch.gain_map_max.abs() > MAX_GAIN_SPAN_STOPS
                || ch.gain_map_max < ch.gain_map_min
                || (ch.gain_map_max - ch.gain_map_min) > MAX_GAIN_SPAN_STOPS
                || ch.base_offset.abs() > MAX_OFFSET_ABS
                || ch.alternate_offset.abs() > MAX_OFFSET_ABS
            {
                return false;
            }
        }
        true
    }

    /// Computes the display headroom interpolation weight `w ∈ [0, 1]`
    /// (ISO 21496-1 §6.6.2).
    #[inline]
    pub(crate) fn weight_for_headroom(&self, headroom: f32) -> f32 {
        let log_h = headroom.log2();
        let w = (log_h - self.base_hdr_headroom)
            / (self.alternate_hdr_headroom - self.base_hdr_headroom);
        w.clamp(0.0, 1.0)
    }

    /// True if all three channels share identical parameters.
    fn uniform_channels(&self) -> bool {
        self.channels[0] == self.channels[1] && self.channels[1] == self.channels[2]
    }
}

/// Parses an ISO 21496-1 binary payload starting at `minimum_version: u16`.
///
/// Format (all multi-byte integers big-endian, ISO 21496-1 §6.5):
/// - `minimum_version: u16` (must be `0`)
/// - `writer_version: u16` (must be `>= minimum_version`)
/// - `flags: u8` (`0x80` = `is_multichannel`, `0x40` = `use_base_colour_space`;
///   reserved bits 5..0 are ignored when `minimum_version == 0`)
/// - `base_hdr_headroom`: `u32` num, `u32` den
/// - `alternate_hdr_headroom`: `u32` num, `u32` den
/// - 1 or 3 channel blocks:
///   - `gain_map_min`: `i32` num, `u32` den
///   - `gain_map_max`: `i32` num, `u32` den
///   - `gain_map_gamma`: `u32` num, `u32` den
///   - `base_offset`: `i32` num, `u32` den
///   - `alternate_offset`: `i32` num, `u32` den
pub(crate) fn parse_iso21496_payload(bytes: &[u8]) -> Option<GainMapParams> {
    let mut r = BeReader::new(bytes);
    let min_ver = r.u16()?;
    let writer_ver = r.u16()?;
    if min_ver != 0 || writer_ver < min_ver {
        return None;
    }
    let flags = r.u8()?;
    let is_multichannel = (flags & 0x80) != 0;
    let use_base_colour_space = (flags & 0x40) != 0;
    let base_hdr_headroom = r.u_rational()?;
    let alternate_hdr_headroom = r.u_rational()?;

    let count = if is_multichannel { 3 } else { 1 };
    let mut channels = [ChannelParams {
        gain_map_min: 0.0,
        gain_map_max: 0.0,
        gamma: 1.0,
        base_offset: 0.0,
        alternate_offset: 0.0,
    }; 3];
    for ch in channels.iter_mut().take(count) {
        *ch = ChannelParams {
            gain_map_min: r.i_rational()?,
            gain_map_max: r.i_rational()?,
            gamma: r.u_rational()?,
            base_offset: r.i_rational()?,
            alternate_offset: r.i_rational()?,
        };
    }
    // Reject unexpected trailing bytes so corrupt/mismatched payloads fail closed.
    if r.remaining() != 0 {
        return None;
    }
    if !is_multichannel {
        channels[1] = channels[0];
        channels[2] = channels[0];
    }
    let params = GainMapParams {
        is_multichannel,
        use_base_colour_space,
        base_hdr_headroom,
        alternate_hdr_headroom,
        channels,
    };
    params.is_valid().then_some(params)
}

/// Parses an ISO 21496-1 `tmap` derived-image-item payload (ISO/IEC 23008-12 /
/// ISO 21496-1 Annex B), which prepends a 1-byte `version` (must be `0`).
pub(crate) fn parse_tmap_payload(bytes: &[u8]) -> Option<GainMapParams> {
    let (&version, rest) = bytes.split_first()?;
    if version != 0 {
        return None;
    }
    parse_iso21496_payload(rest)
}

/// Checks whether a 4-byte ISO 21496-1 version stub (`minimum_version`, `writer_version`)
/// is supported (`minimum_version == 0` and `writer_version >= minimum_version`).
pub(crate) fn is_supported_iso21496_version_stub(bytes: &[u8]) -> bool {
    if bytes.len() != 4 {
        return false;
    }
    let min_ver = u16::from_be_bytes([bytes[0], bytes[1]]);
    let writer_ver = u16::from_be_bytes([bytes[2], bytes[3]]);
    min_ver == 0 && writer_ver >= min_ver
}

/// Outcome of parsing an XMP packet for Android Ultra HDR v1 `hdrgm:*` metadata.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum XmpHdrGmResult {
    /// No `hdrgm` namespace or `Version` present.
    Absent,
    /// Valid Ultra HDR v1 parameters parsed.
    Valid(GainMapParams),
    /// `hdrgm` metadata is present, but unsupported, incomplete, or contradictory.
    Invalid,
}

/// Parses Android Ultra HDR v1 `hdrgm` XMP metadata (`http://ns.adobe.com/hdr-gain-map/1.0/`).
///
/// Defaults match Android Ultra HDR v1 specification:
/// - `GainMapMin`: `0.0`
/// - `Gamma`: `1.0`
/// - `OffsetSDR`: `1/64` (`0.015625`)
/// - `OffsetHDR`: `1/64` (`0.015625`)
/// - `HDRCapacityMin`: `0.0`
/// - `BaseRenditionIsHDR`: `false`
pub(crate) fn parse_ultrahdr_xmp(xmp: &str) -> XmpHdrGmResult {
    const HDRGM_NS: &str = "http://ns.adobe.com/hdr-gain-map/1.0/";
    if !xmp.contains(HDRGM_NS) && !xmp.contains("hdrgm:Version") {
        return XmpHdrGmResult::Absent;
    }
    if !xmp.contains(HDRGM_NS) {
        return XmpHdrGmResult::Invalid;
    }
    let Some(version) = xmp_attr_or_elem_text(xmp, "hdrgm:Version") else {
        return XmpHdrGmResult::Invalid;
    };
    if version.trim() != "1.0" {
        return XmpHdrGmResult::Invalid;
    }

    let base_is_hdr = match xmp_attr_or_elem_text(xmp, "hdrgm:BaseRenditionIsHDR") {
        None => false,
        Some(v) if v.trim().eq_ignore_ascii_case("false") => false,
        Some(v) if v.trim().eq_ignore_ascii_case("true") => true,
        Some(_) => return XmpHdrGmResult::Invalid,
    };

    let Some(gain_max) = xmp_float_vec(xmp, "hdrgm:GainMapMax") else {
        return XmpHdrGmResult::Invalid;
    };
    let gain_min = match xmp_opt_float_vec(xmp, "hdrgm:GainMapMin", 0.0) {
        Some(v) => v,
        None => return XmpHdrGmResult::Invalid,
    };
    let gamma = match xmp_opt_float_vec(xmp, "hdrgm:Gamma", 1.0) {
        Some(v) => v,
        None => return XmpHdrGmResult::Invalid,
    };
    let offset_sdr = match xmp_opt_float_vec(xmp, "hdrgm:OffsetSDR", 1.0 / 64.0) {
        Some(v) => v,
        None => return XmpHdrGmResult::Invalid,
    };
    let offset_hdr = match xmp_opt_float_vec(xmp, "hdrgm:OffsetHDR", 1.0 / 64.0) {
        Some(v) => v,
        None => return XmpHdrGmResult::Invalid,
    };
    let Some(cap_max) = xmp_single_float(xmp, "hdrgm:HDRCapacityMax") else {
        return XmpHdrGmResult::Invalid;
    };
    let cap_min = match xmp_opt_single_float(xmp, "hdrgm:HDRCapacityMin", 0.0) {
        Some(v) => v,
        None => return XmpHdrGmResult::Invalid,
    };

    if cap_max <= cap_min {
        return XmpHdrGmResult::Invalid;
    }

    let is_multichannel = gain_min.len() == 3
        || gain_max.len() == 3
        || gamma.len() == 3
        || offset_sdr.len() == 3
        || offset_hdr.len() == 3;
    let pick = |v: &[f32], i: usize| -> Option<f32> {
        match v.len() {
            1 => Some(v[0]),
            3 => Some(v[i]),
            _ => None,
        }
    };
    let mut channels = [ChannelParams {
        gain_map_min: 0.0,
        gain_map_max: 0.0,
        gamma: 1.0,
        base_offset: 0.0,
        alternate_offset: 0.0,
    }; 3];
    for (i, ch) in channels.iter_mut().enumerate() {
        let (Some(gmin), Some(gmax), Some(gam), Some(osdr), Some(ohdr)) = (
            pick(&gain_min, i),
            pick(&gain_max, i),
            pick(&gamma, i),
            pick(&offset_sdr, i),
            pick(&offset_hdr, i),
        ) else {
            return XmpHdrGmResult::Invalid;
        };
        let (base_offset, alternate_offset) = if base_is_hdr {
            (ohdr, osdr)
        } else {
            (osdr, ohdr)
        };
        *ch = ChannelParams {
            gain_map_min: gmin,
            gain_map_max: gmax,
            gamma: gam,
            base_offset,
            alternate_offset,
        };
    }

    let (base_hdr_headroom, alternate_hdr_headroom) = if base_is_hdr {
        // Contradictory check: HDR-to-SDR gain map cannot have positive max log-gain.
        if channels.iter().any(|c| c.gain_map_max > 0.0) {
            return XmpHdrGmResult::Invalid;
        }
        (cap_max, cap_min)
    } else {
        (cap_min, cap_max)
    };

    let params = GainMapParams {
        is_multichannel,
        use_base_colour_space: true,
        base_hdr_headroom,
        alternate_hdr_headroom,
        channels,
    };
    if params.is_valid() {
        XmpHdrGmResult::Valid(params)
    } else {
        XmpHdrGmResult::Invalid
    }
}

/// Extracts `Item:Length` for the `Item:Semantic="GainMap"` entry in a primary
/// Ultra HDR XMP `Container:Directory`, if present.
pub(crate) fn xmp_gain_map_item_length(xmp: &str) -> Option<u32> {
    let mut rest = xmp;
    while let Some(pos) = rest.find("Container:Item") {
        let after = &rest[pos + "Container:Item".len()..];
        let end = match (after.find("/>"), after.find("</Container:Item>")) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => return None,
        };
        let block = &after[..end];
        rest = &after[end..];
        let semantic = xmp_attr_or_elem_text(block, "Item:Semantic")?;
        if semantic.trim() == "GainMap" {
            let len_str = xmp_attr_or_elem_text(block, "Item:Length")?;
            return len_str.trim().parse::<u32>().ok().filter(|&n| n > 0);
        }
    }
    None
}

/// Checks whether XMP contains a `Item:Semantic="GainMap"` directory entry.
pub(crate) fn xmp_declares_gain_map_item(xmp: &str) -> bool {
    xmp.contains("Item:Semantic=\"GainMap\"") || xmp.contains("Item:Semantic='GainMap'")
}

fn xmp_attr_or_elem_text<'a>(xmp: &'a str, key: &str) -> Option<&'a str> {
    // Attribute form: key="value" or key='value' (require separator before key).
    let mut search = xmp;
    while let Some(pos) = search.find(key) {
        let valid_prefix = pos == 0
            || matches!(
                search.as_bytes()[pos - 1],
                b' ' | b'\t' | b'\r' | b'\n' | b'<'
            );
        let after_key = &search[pos + key.len()..];
        if valid_prefix {
            let trimmed = after_key.trim_start();
            if let Some(after_eq) = trimmed.strip_prefix('=') {
                let val_start = after_eq.trim_start();
                let quote = *val_start.as_bytes().first()?;
                if quote == b'"' || quote == b'\'' {
                    let inner = &val_start[1..];
                    let close = inner.find(quote as char)?;
                    return Some(&inner[..close]);
                }
            }
        }
        search = after_key;
    }
    // Element form: <key>value</key>
    let open = format!("<{key}");
    let close = format!("</{key}>");
    let start = xmp.find(&open)?;
    let after_open = &xmp[start + open.len()..];
    let gt = after_open.find('>')?;
    // Ignore self-closing empty element.
    if after_open[..gt].ends_with('/') {
        return None;
    }
    let body = &after_open[gt + 1..];
    let end = body.find(&close)?;
    Some(&body[..end])
}

fn xmp_single_float(xmp: &str, key: &str) -> Option<f32> {
    let raw = xmp_attr_or_elem_text(xmp, key)?;
    let v = raw.trim().parse::<f32>().ok()?;
    v.is_finite().then_some(v)
}

fn xmp_opt_single_float(xmp: &str, key: &str, default: f32) -> Option<f32> {
    if !xmp.contains(key) {
        return Some(default);
    }
    xmp_single_float(xmp, key)
}

fn xmp_float_vec(xmp: &str, key: &str) -> Option<Vec<f32>> {
    let raw = xmp_attr_or_elem_text(xmp, key)?;
    if raw.contains("<rdf:li>") {
        let mut out = Vec::new();
        let mut rest = raw;
        while let Some(pos) = rest.find("<rdf:li>") {
            let body = &rest[pos + "<rdf:li>".len()..];
            let end = body.find("</rdf:li>")?;
            let v = body[..end].trim().parse::<f32>().ok()?;
            if !v.is_finite() {
                return None;
            }
            out.push(v);
            rest = &body[end + "</rdf:li>".len()..];
        }
        return matches!(out.len(), 1 | 3).then_some(out);
    }
    let v = raw.trim().parse::<f32>().ok()?;
    v.is_finite().then_some(vec![v])
}

fn xmp_opt_float_vec(xmp: &str, key: &str, default: f32) -> Option<Vec<f32>> {
    if !xmp.contains(key) {
        return Some(vec![default]);
    }
    xmp_float_vec(xmp, key)
}

/// Borrowed 8-bit base RGBA image paired with its linear-to-BT.709 matrix.
pub(crate) struct BaseImage<'a> {
    pub(crate) size: (u32, u32),
    pub(crate) rgba: &'a [u8],
    pub(crate) to_bt709: [[f32; 3]; 3],
}

/// Borrowed gain-map image (1-byte gray, 3-byte RGB, or 4-byte RGBA) paired with
/// the application color-space matrix to linear BT.709.
pub(crate) struct GainMapImage<'a> {
    pub(crate) size: (u32, u32),
    pub(crate) data: &'a [u8],
    pub(crate) stride_px: usize,
    pub(crate) apply_to_bt709: [[f32; 3]; 3],
}

/// Applies validated ISO 21496-1 / Ultra HDR v1 gain-map reconstruction to an 8-bit
/// base RGBA buffer and a gain-map buffer, writing oriented IEEE 754 binary16 RGBA
/// pixels (`alpha = 1.0`) directly into the output.
///
/// Returns `(out_width, out_height, pixels_f16, peak)`.
pub(crate) fn apply_gain_map_u8(
    base: BaseImage<'_>,
    gm: GainMapImage<'_>,
    params: &GainMapParams,
    headroom: f32,
    orientation: Orientation,
    cancelled: &dyn Fn() -> bool,
) -> Option<(u32, u32, Vec<u16>, f32)> {
    let (bw, bh) = base.size;
    let (gw, gh) = gm.size;
    let base_rgba = base.rgba;
    let gm_data = gm.data;
    let gm_stride_px = gm.stride_px;
    let base_to_bt709 = base.to_bt709;
    let apply_to_bt709 = gm.apply_to_bt709;
    if bw == 0 || bh == 0 || gw == 0 || gh == 0 {
        return None;
    }
    let base_count = (bw as usize).checked_mul(bh as usize)?;
    if base_rgba.len() != base_count.checked_mul(4)? {
        return None;
    }
    let gm_count = (gw as usize).checked_mul(gh as usize)?;
    if gm_data.len() < gm_count.checked_mul(gm_stride_px)? || !matches!(gm_stride_px, 1 | 3 | 4) {
        return None;
    }
    let base_to_apply = matrix_between(base_to_bt709, apply_to_bt709)?;

    let w = params.weight_for_headroom(headroom);
    let srgb = srgb_u8_lut();
    let ch = params.channels;
    let is_uniform = !params.is_multichannel || params.uniform_channels();
    let gm_single_channel = gm_stride_px == 1 || is_uniform;

    // Precompute exact 256-entry linear multiplier LUTs: exp2(log_gain(g) * w).
    let mult_lut: [[f32; 256]; 3] = std::array::from_fn(|c| {
        let cp = ch[c];
        let inv_gamma = 1.0 / cp.gamma;
        std::array::from_fn(|g| {
            let gn = g as f32 / 255.0;
            let log_gain =
                cp.gain_map_min + (cp.gain_map_max - cp.gain_map_min) * gn.powf(inv_gamma);
            (log_gain * w).exp2()
        })
    });

    let (out_w, out_h) = if orientation.swaps_axes() {
        (bh, bw)
    } else {
        (bw, bh)
    };
    let mut out = vec![0u16; base_count.checked_mul(4)?];

    let same_size = bw == gw && bh == gh;
    let identity_base = is_identity_matrix(base_to_apply);
    let identity_out = is_identity_matrix(apply_to_bt709);
    let identity_orient = orientation == Orientation::IDENTITY;

    // Fast path: identity color matrices, identity orientation, single-channel gain map.
    // Precomputes a fine 1025-entry multiplier LUT so bilinearly interpolated gain-map
    // samples never call `powf`/`exp2` per pixel.
    if identity_base && identity_out && identity_orient && gm_single_channel {
        let lut = &mult_lut[0];
        let cp = ch[0];
        let inv_gamma = 1.0 / cp.gamma;
        let fine_lut: Vec<f32> = if same_size {
            Vec::new()
        } else {
            (0..=1024)
                .map(|i| {
                    let gn = i as f32 / 1024.0;
                    let log_gain =
                        cp.gain_map_min + (cp.gain_map_max - cp.gain_map_min) * gn.powf(inv_gamma);
                    (log_gain * w).exp2()
                })
                .collect()
        };
        let x_map: Vec<(usize, usize, f32)> = if same_size {
            Vec::new()
        } else {
            (0..bw)
                .map(|x| {
                    let gx = ((x as f32 + 0.5) * gw as f32 / bw as f32 - 0.5)
                        .clamp(0.0, (gw - 1) as f32);
                    let x0 = gx.floor() as usize;
                    let x1 = (x0 + 1).min(gw as usize - 1);
                    (x0, x1, gx - x0 as f32)
                })
                .collect()
        };
        let ob = cp.base_offset;
        let oa = cp.alternate_offset;
        let bw_u = bw as usize;
        let gw_u = gw as usize;
        let gh_u = gh as usize;
        let abort = std::sync::atomic::AtomicBool::new(false);
        let process_rows = |y_start: usize,
                            dst_rows: &mut [u16],
                            check_cancel: Option<&dyn Fn() -> bool>|
         -> f32 {
            let mut local_peak = 0.0_f32;
            let row_count = dst_rows.len() / (bw_u * 4);
            for local_y in 0..row_count {
                if (local_y & 63) == 0 {
                    if abort.load(std::sync::atomic::Ordering::Relaxed) {
                        return local_peak;
                    }
                    if let Some(cb) = check_cancel
                        && cb()
                    {
                        abort.store(true, std::sync::atomic::Ordering::Relaxed);
                        return local_peak;
                    }
                }
                let y = y_start + local_y;
                let base_row = &base_rgba[y * bw_u * 4..(y + 1) * bw_u * 4];
                let out_row = &mut dst_rows[local_y * bw_u * 4..(local_y + 1) * bw_u * 4];
                if same_size {
                    let gm_row = &gm_data[y * gw_u * gm_stride_px..(y + 1) * gw_u * gm_stride_px];
                    for (x, dst) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let bp = &base_row[x * 4..x * 4 + 3];
                        let m = lut[usize::from(gm_row[x * gm_stride_px])];
                        let r = ((srgb[usize::from(bp[0])] + ob) * m - oa).max(0.0);
                        let g = ((srgb[usize::from(bp[1])] + ob) * m - oa).max(0.0);
                        let b = ((srgb[usize::from(bp[2])] + ob) * m - oa).max(0.0);
                        let lum = luma_bt709([r, g, b]);
                        if lum.is_finite() && lum > local_peak {
                            local_peak = lum;
                        }
                        dst[0] = f32_to_f16(r);
                        dst[1] = f32_to_f16(g);
                        dst[2] = f32_to_f16(b);
                        dst[3] = F16_ONE;
                    }
                } else {
                    let gy = ((y as f32 + 0.5) * gh as f32 / bh as f32 - 0.5)
                        .clamp(0.0, (gh - 1) as f32);
                    let y0 = gy.floor() as usize;
                    let y1 = (y0 + 1).min(gh_u - 1);
                    let fy = gy - y0 as f32;
                    let gm_r0 = &gm_data[y0 * gw_u * gm_stride_px..(y0 + 1) * gw_u * gm_stride_px];
                    let gm_r1 = &gm_data[y1 * gw_u * gm_stride_px..(y1 + 1) * gw_u * gm_stride_px];
                    for (x, dst) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let (x0, x1, fx) = x_map[x];
                        let p00 = gm_r0[x0 * gm_stride_px];
                        let p10 = gm_r0[x1 * gm_stride_px];
                        let p01 = gm_r1[x0 * gm_stride_px];
                        let p11 = gm_r1[x1 * gm_stride_px];
                        let m = if p00 == p10 && p00 == p01 && p00 == p11 {
                            lut[usize::from(p00)]
                        } else {
                            let top = f32::from(p00) + (f32::from(p10) - f32::from(p00)) * fx;
                            let bot = f32::from(p01) + (f32::from(p11) - f32::from(p01)) * fx;
                            let pos = (top + (bot - top) * fy) * (1024.0 / 255.0);
                            let idx = (pos as usize).min(1023);
                            let frac = pos - idx as f32;
                            fine_lut[idx] + (fine_lut[idx + 1] - fine_lut[idx]) * frac
                        };
                        let bp = &base_row[x * 4..x * 4 + 3];
                        let r = ((srgb[usize::from(bp[0])] + ob) * m - oa).max(0.0);
                        let g = ((srgb[usize::from(bp[1])] + ob) * m - oa).max(0.0);
                        let b = ((srgb[usize::from(bp[2])] + ob) * m - oa).max(0.0);
                        let lum = luma_bt709([r, g, b]);
                        if lum.is_finite() && lum > local_peak {
                            local_peak = lum;
                        }
                        dst[0] = f32_to_f16(r);
                        dst[1] = f32_to_f16(g);
                        dst[2] = f32_to_f16(b);
                        dst[3] = F16_ONE;
                    }
                }
            }
            local_peak
        };

        let workers = if base_count >= 1_000_000 {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
        } else {
            1
        };
        let peak = if workers > 1 {
            let rows_per_chunk = (bh as usize).div_ceil(workers);
            let mut max_peak = 0.0_f32;
            let mut chunks = out.chunks_mut(rows_per_chunk * bw_u * 4);
            let first = chunks.next().unwrap_or(&mut []);
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers - 1);
                for (ci, chunk) in chunks.enumerate() {
                    let y_start = (ci + 1) * rows_per_chunk;
                    handles.push(scope.spawn(move || process_rows(y_start, chunk, None)));
                }
                max_peak = process_rows(0, first, Some(cancelled));
                for h in handles {
                    if let Ok(p) = h.join()
                        && p > max_peak
                    {
                        max_peak = p;
                    }
                }
            });
            max_peak
        } else {
            process_rows(0, &mut out, Some(cancelled))
        };
        if abort.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        return Some((out_w, out_h, out, peak));
    }
    let mut peak = 0.0_f32;

    let inv_gammas = [1.0 / ch[0].gamma, 1.0 / ch[1].gamma, 1.0 / ch[2].gamma];
    let sample_exact_mult = |g_norm: f32, c: usize| -> f32 {
        let cp = ch[c];
        let log_gain =
            cp.gain_map_min + (cp.gain_map_max - cp.gain_map_min) * g_norm.powf(inv_gammas[c]);
        (log_gain * w).exp2()
    };

    for y in 0..bh {
        if (y & 63) == 0 && cancelled() {
            return None;
        }
        // Map base row center to gain-map y coordinate.
        let (gy0, gy1, fy) = if same_size {
            (y as usize, y as usize, 0.0)
        } else {
            let gy = ((y as f32 + 0.5) * gh as f32 / bh as f32 - 0.5).clamp(0.0, (gh - 1) as f32);
            let y0 = gy.floor() as usize;
            let y1 = (y0 + 1).min(gh as usize - 1);
            (y0, y1, gy - y0 as f32)
        };
        for x in 0..bw {
            let bi = (y as usize * bw as usize + x as usize) * 4;
            let base_srgb = [
                srgb[usize::from(base_rgba[bi])],
                srgb[usize::from(base_rgba[bi + 1])],
                srgb[usize::from(base_rgba[bi + 2])],
            ];
            let base_apply = if identity_base {
                base_srgb
            } else {
                mat3_mul(base_to_apply, base_srgb)
            };

            let (gx0, gx1, fx) = if same_size {
                (x as usize, x as usize, 0.0)
            } else {
                let gx =
                    ((x as f32 + 0.5) * gw as f32 / bw as f32 - 0.5).clamp(0.0, (gw - 1) as f32);
                let x0 = gx.floor() as usize;
                let x1 = (x0 + 1).min(gw as usize - 1);
                (x0, x1, gx - x0 as f32)
            };

            let gm_src = GmSampler {
                data: gm_data,
                width: gw as usize,
                stride: gm_stride_px,
            };
            let mult = if gm_single_channel {
                let m0 = sample_gain_u8(
                    &gm_src,
                    (gx0, gy0, gx1, gy1),
                    (fx, fy),
                    0,
                    &mult_lut[0],
                    |gn| sample_exact_mult(gn, 0),
                );
                [m0, m0, m0]
            } else {
                [
                    sample_gain_u8(
                        &gm_src,
                        (gx0, gy0, gx1, gy1),
                        (fx, fy),
                        0,
                        &mult_lut[0],
                        |gn| sample_exact_mult(gn, 0),
                    ),
                    sample_gain_u8(
                        &gm_src,
                        (gx0, gy0, gx1, gy1),
                        (fx, fy),
                        1,
                        &mult_lut[1],
                        |gn| sample_exact_mult(gn, 1),
                    ),
                    sample_gain_u8(
                        &gm_src,
                        (gx0, gy0, gx1, gy1),
                        (fx, fy),
                        2,
                        &mult_lut[2],
                        |gn| sample_exact_mult(gn, 2),
                    ),
                ]
            };

            let mut applied = [0.0_f32; 3];
            for c in 0..3 {
                let v = (base_apply[c] + ch[c].base_offset) * mult[c] - ch[c].alternate_offset;
                applied[c] = if base_apply[c] >= 0.0 { v.max(0.0) } else { v };
            }
            let bt709 = if identity_out {
                applied
            } else {
                mat3_mul(apply_to_bt709, applied)
            };
            let lum = luma_bt709(bt709);
            if lum.is_finite() && lum > peak {
                peak = lum;
            }
            let (dx, dy) = map_oriented_coord(x, y, bw, bh, orientation);
            let oi = (dy as usize * out_w as usize + dx as usize) * 4;
            out[oi] = f32_to_f16(bt709[0]);
            out[oi + 1] = f32_to_f16(bt709[1]);
            out[oi + 2] = f32_to_f16(bt709[2]);
            out[oi + 3] = F16_ONE;
        }
    }
    Some((out_w, out_h, out, peak))
}

struct GmSampler<'a> {
    data: &'a [u8],
    width: usize,
    stride: usize,
}

#[inline]
fn sample_gain_u8(
    gm: &GmSampler<'_>,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (fx, fy): (f32, f32),
    ch_idx: usize,
    lut: &[f32; 256],
    exact: impl FnOnce(f32) -> f32,
) -> f32 {
    let p00 = gm.data[(y0 * gm.width + x0) * gm.stride + ch_idx];
    if x0 == x1 && y0 == y1 {
        return lut[usize::from(p00)];
    }
    let p10 = gm.data[(y0 * gm.width + x1) * gm.stride + ch_idx];
    let p01 = gm.data[(y1 * gm.width + x0) * gm.stride + ch_idx];
    let p11 = gm.data[(y1 * gm.width + x1) * gm.stride + ch_idx];
    // Fast exact path in uniform areas.
    if p00 == p10 && p00 == p01 && p00 == p11 {
        return lut[usize::from(p00)];
    }
    let top = f32::from(p00) + (f32::from(p10) - f32::from(p00)) * fx;
    let bot = f32::from(p01) + (f32::from(p11) - f32::from(p01)) * fx;
    let g = (top + (bot - top) * fy) / 255.0;
    exact(g.clamp(0.0, 1.0))
}

/// Maps source pixel `(x, y)` in `(w, h)` to upright destination coordinates under
/// EXIF `orientation` (`1..=8`, matching TIFF 6.0 / EXIF 2.32 §4.6.4).
#[inline]
pub(crate) fn map_oriented_coord(
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    orientation: Orientation,
) -> (u32, u32) {
    match orientation.as_u8() {
        2 => (w - 1 - x, y),
        3 => (w - 1 - x, h - 1 - y),
        4 => (x, h - 1 - y),
        5 => (y, x),
        6 => (h - 1 - y, x),
        7 => (h - 1 - y, w - 1 - x),
        8 => (y, w - 1 - x),
        _ => (x, y),
    }
}

struct BeReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BeReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }
    fn u8(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
    fn u16(&mut self) -> Option<u16> {
        let s = self.bytes.get(self.pos..self.pos.checked_add(2)?)?;
        self.pos += 2;
        Some(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        let s = self.bytes.get(self.pos..self.pos.checked_add(4)?)?;
        self.pos += 4;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self) -> Option<i32> {
        let s = self.bytes.get(self.pos..self.pos.checked_add(4)?)?;
        self.pos += 4;
        Some(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u_rational(&mut self) -> Option<f32> {
        let num = self.u32()?;
        let den = self.u32()?;
        if den == 0 {
            return None;
        }
        let val = (f64::from(num) / f64::from(den)) as f32;
        val.is_finite().then_some(val)
    }
    fn i_rational(&mut self) -> Option<f32> {
        let num = self.i32()?;
        let den = self.u32()?;
        if den == 0 {
            return None;
        }
        let val = (f64::from(num) / f64::from(den)) as f32;
        val.is_finite().then_some(val)
    }
}
