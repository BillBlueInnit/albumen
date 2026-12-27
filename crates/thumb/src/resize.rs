//! Aspect-preserving separable box/area-averaging downscaler for RGBA8 images.

use crate::{ThumbError, checked_rgba_len};

/// Computes aspect-preserving target dimensions capped at `max_edge`.
///
/// Never upscales: images already within `max_edge` (or when `max_edge == 0`)
/// are returned unchanged.
pub fn compute_target_size(src_w: u32, src_h: u32, max_edge: u32) -> (u32, u32) {
    if max_edge == 0 || src_w == 0 || src_h == 0 || src_w.max(src_h) <= max_edge {
        return (src_w, src_h);
    }
    if src_w >= src_h {
        let h = ((u64::from(src_h) * u64::from(max_edge)) / u64::from(src_w))
            .max(1)
            .min(u64::from(max_edge)) as u32;
        (max_edge, h)
    } else {
        let w = ((u64::from(src_w) * u64::from(max_edge)) / u64::from(src_h))
            .max(1)
            .min(u64::from(max_edge)) as u32;
        (w, max_edge)
    }
}

struct AxisSpan {
    start: usize,
    end: usize,
    pos0: f64,
    pos1: f64,
    inv_span: f32,
}

fn build_axis_spans(src_len: usize, dst_len: usize) -> Vec<AxisSpan> {
    let scale = src_len as f64 / dst_len as f64;
    let mut spans = Vec::with_capacity(dst_len);
    for d in 0..dst_len {
        let pos0 = d as f64 * scale;
        let pos1 = ((d + 1) as f64 * scale).min(src_len as f64);
        let start = pos0.floor() as usize;
        let end = (pos1.ceil() as usize).min(src_len);
        let inv_span = (1.0 / (pos1 - pos0).max(f64::EPSILON)) as f32;
        spans.push(AxisSpan {
            start,
            end,
            pos0,
            pos1,
            inv_span,
        });
    }
    spans
}

/// Downscales `rgba` proportionally so its longest edge is at most `max_edge`.
///
/// Uses premultiplied-alpha separable area averaging to avoid aliasing shimmer
/// on large downscale ratios and dark fringes around transparent pixels.
pub fn downscale_rgba(
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
    max_edge: u32,
) -> Result<(u32, u32, Vec<u8>), ThumbError> {
    let expected = checked_rgba_len(src_w, src_h)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width: src_w,
            height: src_h,
            expected,
            actual: rgba.len(),
        });
    }
    if max_edge == 0 {
        return Err(ThumbError::InvalidDimensions {
            width: 0,
            height: 0,
        });
    }

    let (dst_w, dst_h) = compute_target_size(src_w, src_h, max_edge);
    if (dst_w, dst_h) == (src_w, src_h) {
        return Ok((src_w, src_h, rgba.to_vec()));
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    let temp_elems =
        dw.checked_mul(sh)
            .and_then(|n| n.checked_mul(4))
            .ok_or(ThumbError::InvalidDimensions {
                width: src_w,
                height: src_h,
            })?;
    let temp_bytes = temp_elems.checked_mul(std::mem::size_of::<f32>()).ok_or(
        ThumbError::InvalidDimensions {
            width: src_w,
            height: src_h,
        },
    )?;
    if temp_bytes > isize::MAX as usize {
        return Err(ThumbError::InvalidDimensions {
            width: src_w,
            height: src_h,
        });
    }
    let acc_elems = dw.checked_mul(4).ok_or(ThumbError::InvalidDimensions {
        width: src_w,
        height: src_h,
    })?;

    // Pass 1: horizontal area average in premultiplied linear-alpha space.
    // Iterates `(sy, dx, sx)` for sequential source and destination row access.
    let mut temp = vec![0.0f32; temp_elems];
    let x_spans = build_axis_spans(sw, dw);
    for sy in 0..sh {
        let src_row_base = sy * sw;
        let dst_row_base = sy * dw;
        for (dx, span) in x_spans.iter().enumerate() {
            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;
            for sx in span.start..span.end {
                let left = span.pos0.max(sx as f64);
                let right = span.pos1.min((sx + 1) as f64);
                let w = (right - left) as f32;
                if w <= 0.0 {
                    continue;
                }
                let idx = (src_row_base + sx) * 4;
                let pa = (rgba[idx + 3] as f32 / 255.0) * w;
                r += rgba[idx] as f32 * pa;
                g += rgba[idx + 1] as f32 * pa;
                b += rgba[idx + 2] as f32 * pa;
                a += pa;
            }
            let out_idx = (dst_row_base + dx) * 4;
            temp[out_idx] = r * span.inv_span;
            temp[out_idx + 1] = g * span.inv_span;
            temp[out_idx + 2] = b * span.inv_span;
            temp[out_idx + 3] = a * span.inv_span;
        }
    }

    // Pass 2: vertical area average and un-premultiply back to RGBA8.
    // Iterates `(dy, sy, dx)` for sequential row reads from `temp`.
    let out_len = checked_rgba_len(dst_w, dst_h)?;
    let mut out = vec![0u8; out_len];
    let mut acc = vec![0.0f32; acc_elems];
    let y_spans = build_axis_spans(sh, dh);
    for (dy, span) in y_spans.iter().enumerate() {
        acc.fill(0.0);
        for sy in span.start..span.end {
            let top = span.pos0.max(sy as f64);
            let bottom = span.pos1.min((sy + 1) as f64);
            let w = (bottom - top) as f32;
            if w <= 0.0 {
                continue;
            }
            let src_row = &temp[sy * acc_elems..(sy + 1) * acc_elems];
            for (dst, &src) in acc.iter_mut().zip(src_row.iter()) {
                *dst += src * w;
            }
        }

        let inv_span = span.inv_span;
        let out_row = &mut out[dy * acc_elems..(dy + 1) * acc_elems];
        for (out_px, acc_px) in out_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(acc.as_chunks::<4>().0.iter())
        {
            let avg_a = (acc_px[3] * inv_span).clamp(0.0, 1.0);
            if avg_a > 1e-6 {
                let unpremul = inv_span / avg_a;
                out_px[0] = (acc_px[0] * unpremul).round().clamp(0.0, 255.0) as u8;
                out_px[1] = (acc_px[1] * unpremul).round().clamp(0.0, 255.0) as u8;
                out_px[2] = (acc_px[2] * unpremul).round().clamp(0.0, 255.0) as u8;
                out_px[3] = (avg_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    Ok((dst_w, dst_h, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_upscale_and_aspect_ratio_preservation() {
        assert_eq!(compute_target_size(200, 100, 320), (200, 100));
        assert_eq!(compute_target_size(4000, 2000, 320), (320, 160));
        assert_eq!(compute_target_size(2000, 4000, 1600), (800, 1600));
        assert_eq!(compute_target_size(5000, 1, 320), (320, 1));

        let small = vec![42u8; 4 * 4 * 4];
        let (w, h, out) = downscale_rgba(4, 4, &small, 320).expect("no upscale");
        assert_eq!((w, h), (4, 4));
        assert_eq!(out, small);
    }

    #[test]
    fn downscale_averages_quadrants_accurately() {
        // 4x2 image: left half red, right half blue.
        let mut src = Vec::with_capacity(4 * 2 * 4);
        for _y in 0..2 {
            for x in 0..4 {
                if x < 2 {
                    src.extend_from_slice(&[255, 0, 0, 255]);
                } else {
                    src.extend_from_slice(&[0, 0, 255, 255]);
                }
            }
        }
        let (w, h, out) = downscale_rgba(4, 2, &src, 2).expect("downscale");
        assert_eq!((w, h), (2, 1));
        assert_eq!(&out[0..4], &[255, 0, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 255, 255]);
    }

    #[test]
    fn downscale_extreme_aspect_ratios_and_zero_max_edge() {
        let tall = vec![200u8; 5000 * 4];
        let (tw, th, tout) = downscale_rgba(1, 5000, &tall, 320).expect("1x5000");
        assert_eq!((tw, th), (1, 320));
        assert_eq!(tout.len(), 320 * 4);
        assert!(tout.iter().all(|&b| b == 200));

        let wide = vec![150u8; 5000 * 4];
        let (ww, wh, wout) = downscale_rgba(5000, 1, &wide, 320).expect("5000x1");
        assert_eq!((ww, wh), (320, 1));
        assert_eq!(wout.len(), 320 * 4);
        assert!(wout.iter().all(|&b| b == 150));

        let err = downscale_rgba(4, 4, &[0u8; 4 * 4 * 4], 0).expect_err("max_edge == 0");
        assert!(matches!(err, ThumbError::InvalidDimensions { .. }));
    }

    #[test]
    fn downscale_premultiplies_semi_transparent_alpha_without_dark_fringe() {
        // 2x1: opaque pure red next to fully transparent black -> red with ~50% alpha, no darkening.
        let src = [255, 0, 0, 255, 0, 0, 0, 0];
        let (w, h, out) = downscale_rgba(2, 1, &src, 1).expect("premul downscale");
        assert_eq!((w, h), (1, 1));
        assert_eq!(out[0], 255, "transparent black must not darken opaque red");
        assert_eq!(out[1], 0);
        assert_eq!(out[2], 0);
        assert_eq!(out[3], 128);

        // 2x1: alpha=200 red + alpha=100 blue -> weighted 2:1 toward red.
        let mixed = [255, 0, 0, 200, 0, 0, 255, 100];
        let (mw, mh, mout) = downscale_rgba(2, 1, &mixed, 1).expect("mixed premul");
        assert_eq!((mw, mh), (1, 1));
        assert_eq!(mout[0], 170);
        assert_eq!(mout[1], 0);
        assert_eq!(mout[2], 85);
        assert_eq!(mout[3], 150);
    }
}
