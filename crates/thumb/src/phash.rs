//! Pure-Rust perceptual hashing (`dHash` / `pHash`) on sRGB RGBA8 thumbnails
//! (`<= 320px`) for visually similar photo clustering (M3).
//!
//! Both hashes operate in BT.709 luminance space with alpha composited over
//! black so fully transparent pixels (`a == 0`) never leak uninitialized RGB
//! values or trigger divisions by zero.

use std::sync::OnceLock;

use crate::{ThumbError, checked_rgba_len};

const DHASH_W: usize = 9;
const DHASH_H: usize = 8;
const PHASH_SIZE: usize = 32;
const PHASH_DCT_DIM: usize = 8;

/// Tolerance preventing 1-ULP floating-point noise on flat solid images from
/// flipping comparison bits.
const FLAT_EPS: f64 = 1e-6;

/// Computes a 64-bit difference hash (`dHash`) from an RGBA8 sRGB image buffer.
///
/// Resamples the image using separable area averaging to `9×8` BT.709 luminance
/// (compositing alpha over black) and encodes row-major horizontal gradients:
/// bit `(y * 8 + x)` is `1` when `lum[y, x] > lum[y, x + 1]`.
pub fn compute_dhash_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<u64, ThumbError> {
    validate_rgba(width, height, rgba)?;
    let grid = resample_luminance::<DHASH_W, DHASH_H>(width as usize, height as usize, rgba);

    let mut hash = 0u64;
    for (y, row) in grid.iter().enumerate() {
        for x in 0..8 {
            if row[x] > row[x + 1] + FLAT_EPS {
                let bit = y * 8 + x;
                hash |= 1u64 << bit;
            }
        }
    }
    Ok(hash)
}

/// Computes a 64-bit DCT perceptual hash (`pHash`) from an RGBA8 sRGB image buffer.
///
/// Resamples the image using separable area averaging to `32×32` BT.709
/// luminance (compositing alpha over black), runs an exact orthonormal separable
/// 2D DCT-II to extract the top-left `8×8` low-frequency block, and thresholds
/// the 63 AC coefficients against their median.
///
/// Bit layout (row-major `idx = u * 8 + v` for `u, v in 0..8`):
/// - Bit `0` (DC term `(0, 0)`) is always `0` so uniform brightness shifts never
///   disturb the hash.
/// - Bits `1..=63` are `1` when `dct[idx] > median(dct[1..64])`.
/// - Flat solid images (all AC magnitudes `<= 1e-6`) return `0`.
pub fn compute_phash_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<u64, ThumbError> {
    validate_rgba(width, height, rgba)?;
    let grid = resample_luminance::<PHASH_SIZE, PHASH_SIZE>(width as usize, height as usize, rgba);
    let cos_table = dct_cosine_table();

    // Separable 2D DCT-II: horizontal pass (32x32 -> 32x8).
    let mut tmp = [[0.0f64; PHASH_DCT_DIM]; PHASH_SIZE];
    for (y, row) in grid.iter().enumerate() {
        for v in 0..PHASH_DCT_DIM {
            let basis = &cos_table[v];
            let mut sum = 0.0f64;
            for x in 0..PHASH_SIZE {
                sum += row[x] * basis[x];
            }
            tmp[y][v] = sum;
        }
    }

    // Vertical pass (32x8 -> 8x8 low-frequency coefficients).
    let mut coeffs = [0.0f64; PHASH_DCT_DIM * PHASH_DCT_DIM];
    for u in 0..PHASH_DCT_DIM {
        let basis = &cos_table[u];
        for v in 0..PHASH_DCT_DIM {
            let mut sum = 0.0f64;
            for y in 0..PHASH_SIZE {
                sum += tmp[y][v] * basis[y];
            }
            coeffs[u * PHASH_DCT_DIM + v] = sum;
        }
    }

    // Exclude DC (index 0) and sort the 63 AC coefficients for the exact median.
    let mut ac = [0.0f64; PHASH_DCT_DIM * PHASH_DCT_DIM - 1];
    ac.copy_from_slice(&coeffs[1..]);
    if ac.iter().all(|c| c.abs() <= FLAT_EPS) {
        return Ok(0);
    }
    ac.sort_unstable_by(f64::total_cmp);
    let median = ac[ac.len() / 2];

    let mut hash = 0u64;
    for (idx, &coeff) in coeffs.iter().enumerate().skip(1) {
        if coeff > median + FLAT_EPS * 1e-3 {
            hash |= 1u64 << idx;
        }
    }
    Ok(hash)
}

/// Returns the Hamming bit distance (`0..=64`) between two 64-bit perceptual hashes.
pub const fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

fn validate_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<(), ThumbError> {
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }
    Ok(())
}

/// Precomputes the orthonormal 1D DCT-II basis rows for `u in 0..8, n in 0..32`.
fn dct_cosine_table() -> &'static [[f64; PHASH_SIZE]; PHASH_DCT_DIM] {
    static TABLE: OnceLock<[[f64; PHASH_SIZE]; PHASH_DCT_DIM]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [[0.0f64; PHASH_SIZE]; PHASH_DCT_DIM];
        let norm_scale = (2.0f64 / PHASH_SIZE as f64).sqrt();
        let dc_scale = (1.0f64 / PHASH_SIZE as f64).sqrt();
        let denom = (2 * PHASH_SIZE) as f64;
        for (u, row) in table.iter_mut().enumerate() {
            let alpha = if u == 0 { dc_scale } else { norm_scale };
            for (n, cell) in row.iter_mut().enumerate() {
                let angle = std::f64::consts::PI * (2 * n + 1) as f64 * u as f64 / denom;
                *cell = alpha * angle.cos();
            }
        }
        table
    })
}

/// BT.709 luminance in `[0.0, 255.0]` with alpha composited over black.
#[inline]
fn rgba_luma(px: &[u8]) -> f64 {
    let alpha = f64::from(px[3]) / 255.0;
    let rgb = 0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
    rgb * alpha
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
    pos0: f64,
    pos1: f64,
    span_len: f64,
}

fn build_spans<const D: usize>(src_len: usize) -> [Span; D] {
    let scale = src_len as f64 / D as f64;
    let mut spans = [Span {
        start: 0,
        end: 1,
        pos0: 0.0,
        pos1: 1.0,
        span_len: 1.0,
    }; D];
    for (d, slot) in spans.iter_mut().enumerate() {
        let pos0 = d as f64 * scale;
        let pos1 = ((d + 1) as f64 * scale).min(src_len as f64);
        let start = (pos0.floor() as usize).min(src_len - 1);
        let end = (pos1.ceil() as usize).clamp(start + 1, src_len);
        let span_len = (pos1 - pos0).max(f64::EPSILON);
        *slot = Span {
            start,
            end,
            pos0,
            pos1,
            span_len,
        };
    }
    spans
}

/// Separable area-averaging luminance resampler with `O(DW * DH)` stack state
/// (zero heap allocations regardless of source image height).
fn resample_luminance<const DW: usize, const DH: usize>(
    sw: usize,
    sh: usize,
    rgba: &[u8],
) -> [[f64; DW]; DH] {
    let x_spans = build_spans::<DW>(sw);
    let y_spans = build_spans::<DH>(sh);
    let mut out = [[0.0f64; DW]; DH];

    for (dy, y_span) in y_spans.iter().enumerate() {
        let mut row_acc = [0.0f64; DW];
        for sy in y_span.start..y_span.end {
            let top = y_span.pos0.max(sy as f64);
            let bottom = y_span.pos1.min((sy + 1) as f64);
            let wy = bottom - top;
            if wy <= 0.0 {
                continue;
            }
            let src_row_base = sy * sw;
            for (dx, x_span) in x_spans.iter().enumerate() {
                let mut h_sum = 0.0f64;
                for sx in x_span.start..x_span.end {
                    let left = x_span.pos0.max(sx as f64);
                    let right = x_span.pos1.min((sx + 1) as f64);
                    let wx = right - left;
                    if wx <= 0.0 {
                        continue;
                    }
                    let idx = (src_row_base + sx) * 4;
                    h_sum += rgba_luma(&rgba[idx..idx + 4]) * wx;
                }
                row_acc[dx] += (h_sum / x_span.span_len) * wy;
            }
        }
        for (dx, val) in row_acc.iter().enumerate() {
            out[dy][dx] = val / y_span.span_len;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            out.extend_from_slice(&px);
        }
        out
    }

    fn make_scene_a(w: u32, h: u32, brightness_delta: i16) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let yf = y as f64 / h.max(1) as f64;
            for x in 0..w {
                let xf = x as f64 / w.max(1) as f64;
                // Distinct asymmetric composition kept within [25, 230] so +/-20 shifts
                // test brightness invariance rather than hard black/white clipping.
                let slope = 25.0 + xf * 140.0 + yf * 25.0;
                let dx = xf - 0.25;
                let dy = yf - 0.28;
                let bump = if dx * dx + dy * dy < 0.03 { 40.0 } else { 0.0 };
                let v = (slope + bump + f64::from(brightness_delta)).clamp(0.0, 255.0) as u8;
                out.extend_from_slice(&[v, v, v, 255]);
            }
        }
        out
    }

    fn make_scene_b(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let yf = y as f64 / h.max(1) as f64;
            for x in 0..w {
                let xf = x as f64 / w.max(1) as f64;
                // Orthogonal multi-band stripes/wave distinct from scene A.
                let wave =
                    ((yf * 9.0).sin() * 0.5 + 0.5) * 140.0 + ((xf * 5.0).cos() * 0.5 + 0.5) * 90.0;
                let v = wave.clamp(0.0, 255.0) as u8;
                out.extend_from_slice(&[v, v, v, 255]);
            }
        }
        out
    }

    fn flip_horizontal(w: u32, h: u32, src: &[u8]) -> Vec<u8> {
        let wu = w as usize;
        let hu = h as usize;
        let mut out = vec![0u8; src.len()];
        for y in 0..hu {
            for x in 0..wu {
                let si = (y * wu + (wu - 1 - x)) * 4;
                let di = (y * wu + x) * 4;
                out[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
        out
    }

    #[test]
    fn hamming_distance_matches_bit_counts() {
        assert_eq!(hamming_distance(0, 0), 0);
        assert_eq!(hamming_distance(0, u64::MAX), 64);
        assert_eq!(hamming_distance(0b1010, 0b1100), 2);
        assert_eq!(hamming_distance(1u64 << 63, 0), 1);
    }

    #[test]
    fn identical_and_solid_images_produce_zero_distance_and_zero_hash() {
        let img = make_scene_a(64, 48, 0);
        let d1 = compute_dhash_rgba(64, 48, &img).expect("dhash 1");
        let d2 = compute_dhash_rgba(64, 48, &img).expect("dhash 2");
        assert_eq!(hamming_distance(d1, d2), 0);

        let p1 = compute_phash_rgba(64, 48, &img).expect("phash 1");
        let p2 = compute_phash_rgba(64, 48, &img).expect("phash 2");
        assert_eq!(hamming_distance(p1, p2), 0);

        for px in [
            [0, 0, 0, 255],
            [128, 128, 128, 255],
            [255, 255, 255, 255],
            [220, 40, 80, 255],
        ] {
            let solid = make_solid(64, 64, px);
            assert_eq!(compute_dhash_rgba(64, 64, &solid).expect("solid dhash"), 0);
            assert_eq!(compute_phash_rgba(64, 64, &solid).expect("solid phash"), 0);
        }
    }

    #[test]
    fn resized_and_brightness_shifted_copies_stay_close() {
        let base = make_scene_a(64, 48, 0);
        let resized = make_scene_a(160, 120, 0);
        let brighter = make_scene_a(64, 48, 20);
        let darker = make_scene_a(64, 48, -20);

        let d_base = compute_dhash_rgba(64, 48, &base).expect("d_base");
        let d_res = compute_dhash_rgba(160, 120, &resized).expect("d_res");
        let d_hi = compute_dhash_rgba(64, 48, &brighter).expect("d_hi");
        let d_lo = compute_dhash_rgba(64, 48, &darker).expect("d_lo");

        assert!(
            hamming_distance(d_base, d_res) <= 4,
            "dhash resize dist={}",
            hamming_distance(d_base, d_res)
        );
        assert!(
            hamming_distance(d_base, d_hi) <= 4,
            "dhash bright dist={}",
            hamming_distance(d_base, d_hi)
        );
        assert!(
            hamming_distance(d_base, d_lo) <= 4,
            "dhash dark dist={}",
            hamming_distance(d_base, d_lo)
        );

        let p_base = compute_phash_rgba(64, 48, &base).expect("p_base");
        let p_res = compute_phash_rgba(160, 120, &resized).expect("p_res");
        let p_hi = compute_phash_rgba(64, 48, &brighter).expect("p_hi");
        let p_lo = compute_phash_rgba(64, 48, &darker).expect("p_lo");

        assert!(
            hamming_distance(p_base, p_res) <= 4,
            "phash resize dist={}",
            hamming_distance(p_base, p_res)
        );
        assert!(
            hamming_distance(p_base, p_hi) <= 4,
            "phash bright dist={}",
            hamming_distance(p_base, p_hi)
        );
        assert!(
            hamming_distance(p_base, p_lo) <= 4,
            "phash dark dist={}",
            hamming_distance(p_base, p_lo)
        );
        // DC bit (0) must always remain unset.
        assert_eq!(p_base & 1, 0);
    }

    #[test]
    fn mirrored_gradient_and_distinct_scene_have_large_distances() {
        let a = make_scene_a(64, 64, 0);
        let a_flip = flip_horizontal(64, 64, &a);
        let b = make_scene_b(64, 64);

        let d_a = compute_dhash_rgba(64, 64, &a).expect("d_a");
        let d_flip = compute_dhash_rgba(64, 64, &a_flip).expect("d_flip");
        let d_b = compute_dhash_rgba(64, 64, &b).expect("d_b");
        assert!(
            hamming_distance(d_a, d_flip) >= 24,
            "dhash mirror dist={}",
            hamming_distance(d_a, d_flip)
        );
        assert!(
            hamming_distance(d_a, d_b) >= 16,
            "dhash distinct dist={}",
            hamming_distance(d_a, d_b)
        );

        let p_a = compute_phash_rgba(64, 64, &a).expect("p_a");
        let p_flip = compute_phash_rgba(64, 64, &a_flip).expect("p_flip");
        let p_b = compute_phash_rgba(64, 64, &b).expect("p_b");
        assert!(
            hamming_distance(p_a, p_flip) >= 16,
            "phash mirror dist={}",
            hamming_distance(p_a, p_flip)
        );
        assert!(
            hamming_distance(p_a, p_b) >= 16,
            "phash distinct dist={}",
            hamming_distance(p_a, p_b)
        );
    }

    #[test]
    fn transparent_alpha_ignores_garbage_rgb_and_extreme_ratios_work() {
        let transparent_black = make_solid(32, 32, [0, 0, 0, 0]);
        let transparent_garbage = make_solid(32, 32, [255, 173, 42, 0]);
        assert_eq!(
            compute_dhash_rgba(32, 32, &transparent_garbage).expect("dhash"),
            compute_dhash_rgba(32, 32, &transparent_black).expect("dhash")
        );
        assert_eq!(
            compute_phash_rgba(32, 32, &transparent_garbage).expect("phash"),
            compute_phash_rgba(32, 32, &transparent_black).expect("phash")
        );

        // Extreme aspect ratios must succeed without panic or OOM.
        let tall = make_solid(1, 500, [100, 150, 200, 255]);
        assert_eq!(compute_dhash_rgba(1, 500, &tall).expect("tall dhash"), 0);
        assert_eq!(compute_phash_rgba(1, 500, &tall).expect("tall phash"), 0);

        let wide = make_solid(500, 1, [100, 150, 200, 255]);
        assert_eq!(compute_dhash_rgba(500, 1, &wide).expect("wide dhash"), 0);
        assert_eq!(compute_phash_rgba(500, 1, &wide).expect("wide phash"), 0);
    }

    #[test]
    fn rejects_invalid_dimensions_and_buffer_mismatch() {
        assert!(matches!(
            compute_dhash_rgba(0, 10, &[]),
            Err(ThumbError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            compute_dhash_rgba(10, 0, &[]),
            Err(ThumbError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            compute_phash_rgba(0, 0, &[]),
            Err(ThumbError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            compute_dhash_rgba(2, 2, &[0u8; 15]),
            Err(ThumbError::BufferSizeMismatch {
                width: 2,
                height: 2,
                expected: 16,
                actual: 15,
            })
        ));
        assert!(matches!(
            compute_phash_rgba(2, 2, &[0u8; 12]),
            Err(ThumbError::BufferSizeMismatch {
                width: 2,
                height: 2,
                expected: 16,
                actual: 12,
            })
        ));
    }
}
