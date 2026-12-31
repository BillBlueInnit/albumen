//! Colorimetry, transfer functions, BT.2390 EETF, and IEEE 754 binary16 packing.
//!
//! Standards referenced:
//! - ITU-R BT.2100-2 Table 4 (PQ / SMPTE ST 2084 EOTF and inverse EOTF)
//! - ITU-R BT.2100-2 Table 5 (HLG / ARIB STD-B67 inverse OETF and OOTF)
//! - ITU-R BT.2408-7 §2 (HDR Reference White / diffuse white = 203 cd/m²)
//! - ITU-R BT.2390-11 §5.4.1 (EETF roll-off; also BT.2408 Annex 5)
//! - IEC 61966-2-1 (sRGB inverse EOTF)
//! - ITU-R BT.709-6 / BT.2020-2 / SMPTE EG 432-1 (Display P3) linear RGB matrices
//! - ICC.1:2022 §9.2.44 & §10.31 (`XYZType` `rXYZ`/`gXYZ`/`bXYZ` tags)
//! - IEEE 754-2019 §3.6 (binary16 half-precision interchange format)

/// ITU-R BT.2408-7 §2 HDR Reference White (diffuse white) in cd/m².
pub(crate) const REFERENCE_WHITE_NITS: f32 = 203.0;

/// ITU-R BT.2100-2 Table 5 nominal reference HLG display peak luminance in cd/m².
pub(crate) const HLG_REF_PEAK_NITS: f32 = 1000.0;

/// ITU-R BT.2100-2 Table 5 HLG system gamma for a 1000 cd/m² reference display
/// (`γ = 1.2 + 0.42 * log10(Lw / 1000) = 1.2`).
pub(crate) const HLG_SYSTEM_GAMMA_EXP: f32 = 0.2; // γ - 1.0

/// IEEE 754 binary16 bit pattern for `+1.0`.
pub(crate) const F16_ONE: u16 = 0x3C00;

/// Maximum finite IEEE 754 binary16 magnitude (`(2 - 2^-10) * 2^15`).
const F16_MAX_FINITE: f32 = 65_504.0;

// ITU-R BT.2100-2 Table 4 (SMPTE ST 2084) constants.
const PQ_M1: f32 = 2610.0 / 16_384.0;
const PQ_M2: f32 = 2523.0 / 32.0;
const PQ_C1: f32 = 3424.0 / 4096.0;
const PQ_C2: f32 = 2413.0 / 128.0;
const PQ_C3: f32 = 2392.0 / 128.0;
const PQ_PEAK_NITS: f32 = 10_000.0;

// ITU-R BT.2100-2 Table 5 (ARIB STD-B67) constants.
const HLG_A: f32 = 0.178_832_77;
const HLG_B: f32 = 0.284_668_92;
const HLG_C: f32 = 0.559_910_7;

/// BT.709 / sRGB luminance weights (ITU-R BT.709-6 §3.2).
pub(crate) const LUMA_BT709: [f32; 3] = [0.2126, 0.7152, 0.0722];
/// BT.2020 luminance weights (ITU-R BT.2020-2 Table 4).
pub(crate) const LUMA_BT2020: [f32; 3] = [0.2627, 0.6780, 0.0593];
/// Display P3 (D65) luminance weights (derived from SMPTE EG 432-1 primaries & D65).
pub(crate) const LUMA_P3: [f32; 3] = [0.228_974_6, 0.691_738_55, 0.079_286_9];

/// Row-major 3×3 matrix converting linear BT.2020 (D65) to linear BT.709 (D65).
pub(crate) const BT2020_TO_BT709: [[f32; 3]; 3] = [
    [1.660_491, -0.587_641_1, -0.072_849_9],
    [-0.124_550_5, 1.132_899_9, -0.008_349_4],
    [-0.018_150_8, -0.100_578_9, 1.118_729_7],
];

/// Row-major 3×3 matrix converting linear Display P3 (D65) to linear BT.709 (D65).
pub(crate) const P3_TO_BT709: [[f32; 3]; 3] = [
    [1.224_940_1, -0.224_940_1, 0.0],
    [-0.042_056_9, 1.042_056_9, 0.0],
    [-0.019_637_6, -0.078_636_1, 1.098_273_7],
];

/// Identity 3×3 matrix.
pub(crate) const IDENTITY_3X3: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Linear RGB working primaries supported without guessing (ITU-T H.273 Table 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Primaries {
    /// H.273 code 1 (BT.709 / sRGB).
    Bt709,
    /// H.273 code 9 (BT.2020).
    Bt2020,
    /// H.273 code 12 (Display P3 / SMPTE EG 432-1, D65).
    DisplayP3,
}

impl Primaries {
    pub(crate) const fn from_h273(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Bt709),
            9 => Some(Self::Bt2020),
            12 => Some(Self::DisplayP3),
            _ => None,
        }
    }

    pub(crate) const fn luma_weights(self) -> [f32; 3] {
        match self {
            Self::Bt709 => LUMA_BT709,
            Self::Bt2020 => LUMA_BT2020,
            Self::DisplayP3 => LUMA_P3,
        }
    }

    pub(crate) const fn to_bt709_matrix(self) -> [[f32; 3]; 3] {
        match self {
            Self::Bt709 => IDENTITY_3X3,
            Self::Bt2020 => BT2020_TO_BT709,
            Self::DisplayP3 => P3_TO_BT709,
        }
    }
}

#[inline]
pub(crate) fn mat3_mul(m: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

#[inline]
pub(crate) fn luma_bt709(rgb: [f32; 3]) -> f32 {
    LUMA_BT709[0] * rgb[0] + LUMA_BT709[1] * rgb[1] + LUMA_BT709[2] * rgb[2]
}

#[inline]
pub(crate) fn luma_of(weights: [f32; 3], rgb: [f32; 3]) -> f32 {
    weights[0] * rgb[0] + weights[1] * rgb[1] + weights[2] * rgb[2]
}

/// Converts normalized PQ electrical signal `E' ∈ [0, 1]` to display luminance in cd/m².
/// ITU-R BT.2100-2 Table 4 (SMPTE ST 2084 EOTF).
#[inline]
pub(crate) fn pq_eotf(e: f32) -> f32 {
    let e = e.clamp(0.0, 1.0);
    let p = e.powf(1.0 / PQ_M2);
    let num = (p - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * p).max(1e-12);
    PQ_PEAK_NITS * (num / den).powf(1.0 / PQ_M1)
}

/// Converts display luminance `L ∈ [0, 10000]` cd/m² to PQ electrical signal `E' ∈ [0, 1]`.
/// ITU-R BT.2100-2 Table 4 (SMPTE ST 2084 inverse EOTF).
#[inline]
pub(crate) fn pq_inverse_eotf(nits: f32) -> f32 {
    if nits <= 0.0 || !nits.is_finite() {
        return 0.0;
    }
    let y = (nits / PQ_PEAK_NITS).clamp(0.0, 1.0).powf(PQ_M1);
    let num = PQ_C1 + PQ_C2 * y;
    let den = 1.0 + PQ_C3 * y;
    (num / den).powf(PQ_M2)
}

/// Converts normalized HLG signal `E' ∈ [0, 1]` to relative scene linear light `E ∈ [0, 1]`.
/// ITU-R BT.2100-2 Table 5 (inverse OETF).
#[inline]
pub(crate) fn hlg_inverse_oetf(e: f32) -> f32 {
    let e = e.clamp(0.0, 1.0);
    if e <= 0.5 {
        (e * e) / 3.0
    } else {
        (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
    }
}

/// Applies the HLG OOTF for a 1000 cd/m² reference display (`γ = 1.2`) to scene-linear RGB,
/// returning display-referred linear RGB in cd/m² (ITU-R BT.2100-2 Table 5).
#[inline]
pub(crate) fn hlg_ootf_1000(scene_rgb: [f32; 3], luma_weights: [f32; 3]) -> [f32; 3] {
    let ys = luma_of(luma_weights, scene_rgb);
    if ys <= 0.0 {
        return [0.0; 3];
    }
    let scale = HLG_REF_PEAK_NITS * ys.powf(HLG_SYSTEM_GAMMA_EXP);
    [
        scene_rgb[0] * scale,
        scene_rgb[1] * scale,
        scene_rgb[2] * scale,
    ]
}

/// Decodes integer code value `code` of bit depth `bits` into normalized `[0, 1]`.
/// Handles full range and narrow/limited range (ITU-R BT.2100-2 Table 9).
#[inline]
pub(crate) fn code_to_unit(code: u16, bits: u8, full_range: bool) -> f32 {
    let max_code = ((1u32 << bits) - 1) as f32;
    if full_range || bits < 8 {
        (f32::from(code) / max_code).clamp(0.0, 1.0)
    } else {
        let unit = (1u32 << (bits - 8)) as f32;
        ((f32::from(code) - 16.0 * unit) / (219.0 * unit)).clamp(0.0, 1.0)
    }
}

/// IEC 61966-2-1 sRGB inverse EOTF (encoded `v ∈ [0, 1]` -> linear `[0, 1]`).
#[inline]
pub(crate) fn srgb_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Precomputed 8-bit sRGB -> linear LUT.
pub(crate) fn srgb_u8_lut() -> &'static [f32; 256] {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|i| srgb_to_linear(i as f32 / 255.0)))
}

/// ITU-R BT.2390-11 §5.4.1 (BT.2408 Annex 5) EETF in normalized PQ space with `L_B = 0`.
///
/// Compresses highlights smoothly from `E1 ∈ [KS, 1]` down to `max_lum_pq` using a
/// cubic Hermite spline while leaving `E1 < KS` untouched.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bt2390Eetf {
    inv_lw_pq: f32,
    max_lum_pq: f32,
    ks: f32,
    one_minus_ks: f32,
}

impl Bt2390Eetf {
    /// Builds an EETF mapping content peak `content_peak_nits` into `target_peak_nits`
    /// when `content_peak_nits > target_peak_nits`. Returns `None` if `target_peak_nits`
    /// already accommodates the content.
    pub(crate) fn new(content_peak_nits: f32, target_peak_nits: f32) -> Option<Self> {
        if !content_peak_nits.is_finite()
            || !target_peak_nits.is_finite()
            || target_peak_nits <= 0.0
            || content_peak_nits <= target_peak_nits
        {
            return None;
        }
        let lw_pq = pq_inverse_eotf(content_peak_nits);
        if lw_pq <= 0.0 {
            return None;
        }
        let max_lum_pq = (pq_inverse_eotf(target_peak_nits) / lw_pq).clamp(0.0, 1.0);
        // BT.2390-11 §5.4.1: KS = 1.5 * maxLum - 0.5.
        let ks = (1.5 * max_lum_pq - 0.5).clamp(0.0, max_lum_pq);
        let one_minus_ks = 1.0 - ks;
        if one_minus_ks <= 1e-6 {
            return None;
        }
        Some(Self {
            inv_lw_pq: lw_pq,
            max_lum_pq,
            ks,
            one_minus_ks,
        })
    }

    /// Maps linear luminance `y_rel` (in BT.2408 diffuse-white units, `1.0 = 203 cd/m²`)
    /// to compressed linear luminance `<= target_peak_nits / 203.0`.
    #[inline]
    pub(crate) fn map_luminance(self, y_rel: f32) -> f32 {
        if y_rel <= 0.0 {
            return 0.0;
        }
        let y_nits = y_rel * REFERENCE_WHITE_NITS;
        let e1 = (pq_inverse_eotf(y_nits) / self.inv_lw_pq).clamp(0.0, 1.0);
        if e1 < self.ks {
            return y_rel;
        }
        let t = ((e1 - self.ks) / self.one_minus_ks).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        // BT.2390-11 §5.4.1 cubic Hermite spline P[E1].
        let e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * self.ks
            + (t3 - 2.0 * t2 + t) * self.one_minus_ks
            + (-2.0 * t3 + 3.0 * t2) * self.max_lum_pq;
        let mapped_pq = (e2.clamp(0.0, self.max_lum_pq)) * self.inv_lw_pq;
        pq_eotf(mapped_pq) / REFERENCE_WHITE_NITS
    }
}

/// Converts linear BT.709 RGB (in `1.0 = 203 cd/m²`) with uniform luminance compression
/// if content luminance exceeds `headroom`. Preserves hue and negative wide-gamut values.
///
/// Returns the post-mapping luminance peak (in units of `203 cd/m²`).
pub(crate) fn apply_eetf_in_place(rgb: &mut [[f32; 3]], headroom: f32) -> f32 {
    let mut max_y = 0.0_f32;
    for &px in rgb.iter() {
        let y = luma_bt709(px);
        if y.is_finite() && y > max_y {
            max_y = y;
        }
    }
    let Some(eetf) = Bt2390Eetf::new(
        max_y * REFERENCE_WHITE_NITS,
        headroom * REFERENCE_WHITE_NITS,
    ) else {
        return max_y;
    };
    let mut out_peak = 0.0_f32;
    for px in rgb.iter_mut() {
        let y = luma_bt709(*px);
        if y > 0.0 && y.is_finite() {
            let y_out = eetf.map_luminance(y).min(headroom);
            let gain = y_out / y;
            px[0] *= gain;
            px[1] *= gain;
            px[2] *= gain;
            if y_out > out_peak {
                out_peak = y_out;
            }
        }
    }
    out_peak
}

/// Converts an `f32` to IEEE 754-2019 binary16 (`u16` bit pattern) using
/// round-to-nearest-even.
///
/// Display-safe sanitization:
/// - `NaN` maps to `+0.0` (`0x0000`).
/// - `-0.0` normalizes to `+0.0` (`0x0000`).
/// - Magnitudes above `65504.0` (including `±Inf`) clamp to `±65504.0`.
#[inline]
pub(crate) fn f32_to_f16(v: f32) -> u16 {
    if v.is_nan() {
        return 0;
    }
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let abs_bits = bits & 0x7FFF_FFFF;
    if abs_bits == 0 {
        return 0;
    }
    // Clamp overflow and infinities to max finite binary16 (±65504.0).
    if abs_bits >= F16_MAX_FINITE.to_bits() {
        return sign | 0x7BFF;
    }
    let exp = ((abs_bits >> 23) & 0xFF) as i32;
    let mant = abs_bits & 0x007F_FFFF;

    // Unbiased exponent relative to binary16 bias (15 = 127 - 112).
    let half_exp = exp - 112;
    if half_exp <= 0 {
        // Subnormal or underflow in binary16.
        let shift = 1 - half_exp;
        if shift > 24 {
            return 0;
        }
        // Implicit leading 1 bit plus 23 fraction bits.
        let sig = mant | 0x0080_0000;
        let total_shift = shift + 13;
        if total_shift >= 32 {
            return 0;
        }
        let rounded = sig >> total_shift;
        let rem = sig & ((1u32 << total_shift) - 1);
        let half = 1u32 << (total_shift - 1);
        let inc = u32::from(rem > half || (rem == half && (rounded & 1) == 1));
        let mag = (rounded + inc) as u16;
        if mag == 0 { 0 } else { sign | mag }
    } else {
        // Normal binary16 value: round 23-bit mantissa to 10 bits, ties to even.
        let rounded = mant >> 13;
        let rem = mant & 0x1FFF;
        let inc = u32::from(rem > 0x1000 || (rem == 0x1000 && (rounded & 1) == 1));
        let mut h_exp = half_exp as u16;
        let mut h_mant = (rounded + inc) as u16;
        if h_mant == 0x0400 {
            h_mant = 0;
            h_exp += 1;
            if h_exp >= 0x1F {
                return sign | 0x7BFF;
            }
        }
        sign | (h_exp << 10) | h_mant
    }
}

/// Converts IEEE 754-2019 binary16 (`u16` bit pattern) to `f32`.
#[cfg(test)]
#[inline]
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1F);
    let mant = u32::from(bits & 0x03FF);
    if exp == 0 {
        if mant == 0 {
            return f32::from_bits(sign);
        }
        let val = (mant as f32) * (1.0 / (1u32 << 24) as f32);
        return if sign != 0 { -val } else { val };
    }
    if exp == 31 {
        if mant == 0 {
            return f32::from_bits(sign | 0x7F80_0000);
        }
        return f32::NAN;
    }
    let f_exp = (exp + 112) << 23;
    let f_mant = mant << 13;
    f32::from_bits(sign | f_exp | f_mant)
}

/// Attempts to derive a linear-RGB-to-BT.709 matrix from an embedded ICC v2/v4 RGB
/// profile's `rXYZ`, `gXYZ`, `bXYZ` tags (ICC.1:2022 §9.2.44 & §10.31), adapted from
/// ICC PCS D50 to D65 via Bradford chromatic adaptation.
///
/// Returns `Ok(IDENTITY_3X3)` when `icc` is `None`. Returns `Err(())` for non-RGB or
/// malformed ICC profiles so callers never guess.
pub(crate) fn icc_to_bt709_matrix(icc: Option<&[u8]>) -> Result<[[f32; 3]; 3], ()> {
    let Some(data) = icc else {
        return Ok(IDENTITY_3X3);
    };
    if data.len() < 132 || &data[36..40] != b"acsp" {
        return Err(());
    }
    // Color space signature at offset 16..20 must be "RGB ".
    if &data[16..20] != b"RGB " {
        return Err(());
    }
    let tag_count = u32::from_be_bytes(data[128..132].try_into().map_err(|_| ())?) as usize;
    if tag_count > 1024
        || 132usize
            .checked_add(tag_count * 12)
            .is_none_or(|n| n > data.len())
    {
        return Err(());
    }
    let mut r_xyz = None;
    let mut g_xyz = None;
    let mut b_xyz = None;
    for i in 0..tag_count {
        let off = 132 + i * 12;
        let sig = &data[off..off + 4];
        let tag_off =
            u32::from_be_bytes(data[off + 4..off + 8].try_into().map_err(|_| ())?) as usize;
        let tag_len =
            u32::from_be_bytes(data[off + 8..off + 12].try_into().map_err(|_| ())?) as usize;
        if tag_len < 20 || tag_off.checked_add(tag_len).is_none_or(|n| n > data.len()) {
            continue;
        }
        let xyz = || {
            let chunk = &data[tag_off..tag_off + 20];
            if &chunk[0..4] != b"XYZ " {
                return None;
            }
            let fixed = |at: usize| {
                let raw = i32::from_be_bytes(chunk[at..at + 4].try_into().ok()?);
                Some(raw as f32 / 65_536.0)
            };
            Some([fixed(8)?, fixed(12)?, fixed(16)?])
        };
        match sig {
            b"rXYZ" => r_xyz = xyz(),
            b"gXYZ" => g_xyz = xyz(),
            b"bXYZ" => b_xyz = xyz(),
            _ => {}
        }
    }
    let (Some(r), Some(g), Some(b)) = (r_xyz, g_xyz, b_xyz) else {
        return Err(());
    };
    // D50 column matrix [r, g, b] in ICC PCS XYZ.
    let m_d50 = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    // XYZ (D50) -> linear BT.709 (D65) via Bradford D50->D65 + XYZ->sRGB/BT.709.
    const XYZ_D50_TO_BT709: [[f32; 3]; 3] = [
        [3.133_856, -1.616_866_7, -0.490_614_6],
        [-0.978_768_4, 1.916_141_5, 0.033_454_0],
        [0.071_945_3, -0.228_991_4, 1.405_242_7],
    ];
    let out = mat3_mat3(XYZ_D50_TO_BT709, m_d50);
    if out.iter().flatten().any(|v| !v.is_finite()) {
        return Err(());
    }
    // Snap near-identity matrices (e.g. sRGB ICC) to exact identity for speed & precision.
    if is_near_matrix(out, IDENTITY_3X3, 2e-3) {
        Ok(IDENTITY_3X3)
    } else if is_near_matrix(out, P3_TO_BT709, 2e-3) {
        Ok(P3_TO_BT709)
    } else if is_near_matrix(out, BT2020_TO_BT709, 2e-3) {
        Ok(BT2020_TO_BT709)
    } else {
        Ok(out)
    }
}

pub(crate) fn is_identity_matrix(m: [[f32; 3]; 3]) -> bool {
    m == IDENTITY_3X3
}

fn is_near_matrix(a: [[f32; 3]; 3], b: [[f32; 3]; 3], tol: f32) -> bool {
    (0..3).all(|r| (0..3).all(|c| (a[r][c] - b[r][c]).abs() <= tol))
}

fn mat3_mat3(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

/// Checks if `a` and `b` are invertible and returns `b^-1 * a` for changing basis
/// between two linear RGB spaces defined by their `to_bt709` matrices.
pub(crate) fn matrix_between(
    src_to_bt709: [[f32; 3]; 3],
    dst_to_bt709: [[f32; 3]; 3],
) -> Option<[[f32; 3]; 3]> {
    if src_to_bt709 == dst_to_bt709 {
        return Some(IDENTITY_3X3);
    }
    let inv = invert_mat3(dst_to_bt709)?;
    Some(mat3_mat3(inv, src_to_bt709))
}

fn invert_mat3(m: [[f32; 3]; 3]) -> Option<[[f32; 3]; 3]> {
    let c00 = m[1][1] * m[2][2] - m[1][2] * m[2][1];
    let c01 = m[1][2] * m[2][0] - m[1][0] * m[2][2];
    let c02 = m[1][0] * m[2][1] - m[1][1] * m[2][0];
    let det = m[0][0] * c00 + m[0][1] * c01 + m[0][2] * c02;
    if !det.is_finite() || det.abs() < 1e-9 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        [
            c00 * inv,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv,
        ],
        [
            c01 * inv,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv,
        ],
        [
            c02 * inv,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv,
        ],
    ])
}
