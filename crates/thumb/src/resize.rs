//! Aspect-preserving separable box/area-averaging downscaler for RGBA8 images.

use crate::{ThumbError, checked_rgba_len};

/// Size at which an image covers a square of `edge` physical pixels, for drawing it there
/// without scaling. Both margins that the square cuts off are whole pixels. Never larger
/// than the image.
pub fn cover_size(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let short = width.min(height);
    if edge == 0 || short <= edge {
        return (width, height);
    }
    let scaled = |side: u32| {
        let side = (u64::from(side) * u64::from(edge)).div_ceil(u64::from(short));
        let side = u32::try_from(side).unwrap_or(u32::MAX);
        side + (side - edge) % 2
    };
    (scaled(width), scaled(height))
}

// Count coverage in integer units. One source pixel spans 'unit' units, one
// destination pixel spans 'total'. Reducing the ratio keeps the sums small.
struct Axis {
    unit: u32,
    total: u32,
}

struct Span {
    start: usize,
    end: usize,
    left: f32,
    right: f32,
}

impl Axis {
    fn new(src: u32, dst: u32) -> Self {
        let (mut a, mut b) = (src, dst);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Self {
            unit: dst / a,
            total: src / a,
        }
    }

    fn span(&self, i: u32) -> Span {
        let unit = u64::from(self.unit);
        let from = u64::from(i) * u64::from(self.total);
        let to = from + u64::from(self.total);
        Span {
            start: (from / unit) as usize,
            end: ((to - 1) / unit) as usize,
            left: (unit - from % unit) as f32,
            right: ((to - 1) % unit + 1) as f32,
        }
    }
}

/// Check two alpha bytes at a time, keeping the color channels out of the reduction.
fn opaque(rgba: &[u8]) -> bool {
    const ALPHA: u64 = 0xff00_0000_ff00_0000;
    let (pairs, tail) = rgba.as_chunks::<8>();
    let bits = pairs
        .iter()
        .fold(u64::MAX, |a, px| a & u64::from_le_bytes(*px));
    bits & ALPHA == ALPHA && (tail.is_empty() || tail[3] == 255)
}

fn vertical_opaque<'a>(read: impl Fn(usize) -> &'a [u8], span: &Span, unit: f32, row: &mut [f32]) {
    let first = read(span.start);
    if span.start == span.end {
        // The height is unchanged.
        for (v, &a) in row.iter_mut().zip(first) {
            *v = f32::from(a);
        }
        return;
    }
    let last = read(span.end);
    // Fuse the common three-row case into one pass over contiguous bytes.
    if span.end - span.start == 2 {
        let middle = read(span.start + 1);
        for (((v, &a), &b), &c) in row.iter_mut().zip(first).zip(middle).zip(last) {
            *v = f32::from(a) * span.left + f32::from(b) * unit + f32::from(c) * span.right;
        }
    } else {
        for ((v, &a), &b) in row.iter_mut().zip(first).zip(last) {
            *v = f32::from(a) * span.left + f32::from(b) * span.right;
        }
        for src in (span.start + 1..span.end).map(read) {
            for (v, &s) in row.iter_mut().zip(src) {
                *v += f32::from(s) * unit;
            }
        }
    }
}

fn vertical_alpha<'a>(read: impl Fn(usize) -> &'a [u8], span: &Span, unit: f32, row: &mut [f32]) {
    row.fill(0.0);
    for i in span.start..=span.end {
        let src = read(i);
        let weight = if i == span.start {
            span.left
        } else if i == span.end {
            span.right
        } else {
            unit
        };
        for (sum, px) in row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0)
        {
            let alpha = f32::from(px[3]) * weight;
            for c in 0..3 {
                sum[c] += f32::from(px[c]) * alpha;
            }
            sum[3] += alpha;
        }
    }
}

fn horizontal(row: &[f32], spans: &[Span], unit: f32, sums: &mut [f32]) {
    let pixels = row.as_chunks::<4>().0;
    for (sum, span) in sums.as_chunks_mut::<4>().0.iter_mut().zip(spans) {
        let first = pixels[span.start];
        let last = pixels[span.end];
        if span.start == span.end {
            *sum = first;
            continue;
        }
        let mut middle = [0.0; 4];
        for p in &pixels[span.start + 1..span.end] {
            for c in 0..4 {
                middle[c] += p[c];
            }
        }
        for c in 0..4 {
            sum[c] = first[c] * span.left + middle[c] * unit + last[c] * span.right;
        }
    }
}

// An opaque sum is an integer in 0..=255*area. For small areas, the exact
// average is either a half-integer or at least 1/(2*area) away from one.
// Adding 256 keeps the biased value in [256, 512), where f32 has 15
// fractional bits. Extracting the integer byte lets LLVM vectorize the
// rounding and packing. Use ordinary division for finer coverage steps.
fn pack_opaque(dst: &mut [u8], sums: &[f32], area: f32) {
    if area <= 8192.0 {
        let scale = area.recip();
        for (p, &s) in dst.iter_mut().zip(sums) {
            *p = ((s * scale + 256.5).to_bits() >> 15) as u8;
        }
    } else {
        for (p, &s) in dst.iter_mut().zip(sums) {
            *p = (f64::from(s) / f64::from(area) + 0.5) as u8;
        }
    }
}

/// Downscales straight RGBA8 to straight RGBA8 by separable area averaging.
/// Accumulate one output row at a time, weighting colors by alpha wherever a
/// source pixel is translucent. Round only once, after both passes.
pub fn downscale_rgba(
    (src_w, src_h): (u32, u32),
    rgba: &[u8],
    (dst_w, dst_h): (u32, u32),
) -> Result<Vec<u8>, ThumbError> {
    let expected = checked_rgba_len(src_w, src_h)?;
    if rgba.len() != expected {
        return Err(ThumbError::BufferSizeMismatch {
            width: src_w,
            height: src_h,
            expected,
            actual: rgba.len(),
        });
    }
    if dst_w == 0 || dst_h == 0 || dst_w > src_w || dst_h > src_h {
        return Err(ThumbError::InvalidDimensions {
            width: dst_w,
            height: dst_h,
        });
    }
    if (dst_w, dst_h) == (src_w, src_h) {
        return Ok(rgba.to_vec());
    }
    let stride = src_w as usize * 4;
    downscale_rows(
        (src_w, src_h),
        |y| &rgba[y * stride..(y + 1) * stride],
        (dst_w, dst_h),
    )
}

/// Apply the same area filter directly to a decoder's possibly padded rows.
pub(super) fn grid_from_rows<'a>(
    size: (u32, u32),
    read: &dyn Fn(usize) -> &'a [u8],
) -> Option<(u32, u32, Vec<u8>)> {
    checked_rgba_len(size.0, size.1).ok()?;
    let target = albumen_model::ThumbTier::Grid.target_size(size.0, size.1);
    if size == target {
        return None;
    }
    let rgba = downscale_rows(size, read, target).ok()?;
    Some((target.0, target.1, rgba))
}

/// Area-filter an opaque JPEG using only one vertical accumulator. A source
/// row can straddle at most two destinations because this only downscales.
pub fn jpeg_region(
    source: &albumen_decode::JpegSource,
    rect: [u32; 4],
    (width, height): (u32, u32),
) -> Result<Vec<u8>, ThumbError> {
    let [left, top, w, h] = rect;
    let (sw, sh) = source.size();
    if width == 0
        || height == 0
        || width > w
        || height > h
        || left >= sw
        || top >= sh
        || w > sw - left
        || h > sh - top
    {
        return Err(ThumbError::InvalidDimensions { width, height });
    }
    let len = checked_rgba_len(width, height)?;
    if (width, height) == (w, h) {
        let mut pixels = Vec::with_capacity(len);
        source.read_rows(rect, |row| pixels.extend_from_slice(row))?;
        return Ok(pixels);
    }
    let x = Axis::new(w, width);
    let y = Axis::new(h, height);
    let spans: Vec<_> = (0..width).map(|i| x.span(i)).collect();
    let mut pixels = vec![0; len];
    let mut row = vec![0.; w as usize * 4];
    let mut sums = vec![0.; width as usize * 4];
    let area = x.total as f32 * y.total as f32;
    let mut filled = 0;
    let mut dest = pixels.chunks_exact_mut(sums.len());
    source.read_rows(rect, |src| {
        let mut remaining = y.unit;
        while remaining > 0 {
            let weight = remaining.min(y.total - filled);
            for (v, &s) in row.iter_mut().zip(src) {
                *v += f32::from(s) * weight as f32;
            }
            remaining -= weight;
            filled += weight;
            if filled == y.total {
                horizontal(&row, &spans, x.unit as f32, &mut sums);
                let dst = dest.next().expect("exactly height rows");
                pack_opaque(dst, &sums, area);
                row.fill(0.);
                filled = 0;
            }
        }
    })?;
    Ok(pixels)
}

/// Area-filter a region without allocating a full-resolution crop.
pub fn region_rgba(
    (w, h): (u32, u32),
    pixels: &[u8],
    [x, y, width, height]: [u32; 4],
    target: (u32, u32),
) -> Result<Vec<u8>, ThumbError> {
    if width == 0
        || height == 0
        || x > w
        || y > h
        || width > w - x
        || height > h - y
        || target.0 == 0
        || target.1 == 0
        || target.0 > width
        || target.1 > height
        || checked_rgba_len(w, h)? != pixels.len()
    {
        return Err(ThumbError::InvalidDimensions { width, height });
    }
    let read = |i: usize| {
        let start = ((y as usize + i) * w as usize + x as usize) * 4;
        &pixels[start..start + width as usize * 4]
    };
    if target == (width, height) {
        let mut data = Vec::with_capacity(checked_rgba_len(width, height)?);
        for row in 0..height {
            data.extend_from_slice(read(row as usize));
        }
        return Ok(data);
    }
    downscale_rows((width, height), read, target)
}

fn downscale_rows<'a>(
    (src_w, src_h): (u32, u32),
    read: impl Fn(usize) -> &'a [u8],
    (dst_w, dst_h): (u32, u32),
) -> Result<Vec<u8>, ThumbError> {
    let x = Axis::new(src_w, dst_w);
    let y = Axis::new(src_h, dst_h);
    let spans: Vec<_> = (0..dst_w).map(|i| x.span(i)).collect();
    let stride = src_w as usize * 4;
    let mut row = vec![0.0; stride];
    let mut sums = vec![0.0; dst_w as usize * 4];
    let mut out = vec![0u8; checked_rgba_len(dst_w, dst_h)?];
    let area = x.total as f32 * y.total as f32;
    for (dy, dst) in out.chunks_exact_mut(sums.len()).enumerate() {
        let sy = y.span(dy as u32);
        if (sy.start..=sy.end).all(|y| opaque(read(y))) {
            vertical_opaque(&read, &sy, y.unit as f32, &mut row);
            horizontal(&row, &spans, x.unit as f32, &mut sums);
            pack_opaque(dst, &sums, area);
        } else {
            vertical_alpha(&read, &sy, y.unit as f32, &mut row);
            horizontal(&row, &spans, x.unit as f32, &mut sums);
            for (px, sum) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(sums.as_chunks::<4>().0)
            {
                if sum[3] > 0.0 {
                    for c in 0..3 {
                        px[c] = (sum[c] / sum[3] + 0.5) as u8;
                    }
                    px[3] = (sum[3] / area + 0.5) as u8;
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_from_padded_rows_matches_packed_pixels_including_alpha() {
        let (width, height) = (529, 397);
        let row_bytes = width as usize * 4;
        let stride = row_bytes + 12;
        let mut padded = vec![0x57; stride * height as usize];
        for (y, row) in padded.chunks_exact_mut(stride).enumerate() {
            for (x, px) in row[..row_bytes]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                let alpha = if y < 123 { 255 } else { (x * y) as u8 };
                px.copy_from_slice(&[x as u8, y as u8, (x ^ y) as u8, alpha]);
            }
        }
        let read = |y: usize| &padded[y * stride..y * stride + row_bytes];
        let packed: Vec<u8> = (0..height as usize).flat_map(read).copied().collect();
        let (w, h, pixels) = grid_from_rows((width, height), &read).expect("resize");
        assert_eq!((w, h), (512, 384));
        let expected = downscale_rgba((width, height), &packed, (w, h)).expect("packed");
        assert!(pixels == expected);
    }

    #[test]
    fn grid_keeps_an_adequate_embedded_image_without_resampling() {
        for size in [(512, 384), (375, 500), (64, 48)] {
            assert!(grid_from_rows(size, &|_| panic!("unexpected resampling")).is_none());
        }
    }

    #[test]
    fn cover_size_leaves_whole_margins() {
        assert_eq!(cover_size(512, 384, 171), (229, 171));
        assert_eq!(cover_size(384, 512, 171), (171, 229));
        assert_eq!(cover_size(500, 375, 342), (456, 342));
        assert_eq!(cover_size(300, 200, 342), (300, 200));
        assert_eq!(cover_size(300, 200, 0), (300, 200));
        for edge in 1..384 {
            let (width, height) = cover_size(512, 384, edge);
            assert_eq!((height, (width - edge) % 2), (edge, 0));
        }
    }

    #[test]
    fn downscale_averages_quadrants_accurately() {
        // 4x2 image: left half red, right half blue.
        let row = [
            [255, 0, 0, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            [0, 0, 255, 255],
        ];
        let src = [row, row].concat().concat();
        let out = downscale_rgba((4, 2), &src, (2, 1)).expect("downscale");
        assert_eq!(out, [255, 0, 0, 255, 0, 0, 255, 255]);
        assert_eq!(downscale_rgba((4, 2), &src, (4, 2)).expect("same"), src);
    }

    #[test]
    fn downscale_extreme_aspect_ratios_and_bad_targets() {
        let tall = downscale_rgba((1, 5000), &[200; 5000 * 4], (1, 320)).expect("1x5000");
        assert_eq!(tall, [200; 320 * 4]);
        let wide = downscale_rgba((5000, 1), &[150; 5000 * 4], (320, 1)).expect("5000x1");
        assert_eq!(wide, [150; 320 * 4]);
        for target in [(0, 4), (5, 4)] {
            let err = downscale_rgba((4, 4), &[0; 4 * 4 * 4], target).expect_err("target");
            assert!(matches!(err, ThumbError::InvalidDimensions { .. }));
        }
    }

    #[test]
    fn opaque_and_translucent_gradients_agree() {
        // A smooth gradient that is not a multiple of the block size on either axis.
        let (width, height) = (1003u32, 701u32);
        let gradient = |alpha: u8| -> Vec<u8> {
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .flat_map(|(x, y)| [(x / 4) as u8, (y / 3) as u8, ((x + y) / 7) as u8, alpha])
                .collect()
        };
        let fast = downscale_rgba((width, height), &gradient(255), (100, 70)).expect("opaque");
        // Alpha 254 forces alpha weighting.
        let exact = downscale_rgba((width, height), &gradient(254), (100, 70)).expect("exact");
        for (fast, exact) in fast.as_chunks::<4>().0.iter().zip(exact.as_chunks::<4>().0) {
            for channel in 0..3 {
                assert!(fast[channel].abs_diff(exact[channel]) <= 1);
            }
        }
    }

    #[test]
    fn opaque_rounding_at_byte_boundaries() {
        for area in [
            1u32, 2, 3, 625, 4096, 8191, 8192, 8193, 16381, 16383, 16384, 16385, 65537,
        ] {
            let sums: Vec<_> = (0..255)
                .flat_map(|v| {
                    let mid = v * area + area / 2;
                    [mid.saturating_sub(1), mid, mid + 1]
                })
                .collect();
            let mut out = vec![0; sums.len()];
            let floats: Vec<_> = sums.iter().map(|&s| s as f32).collect();
            pack_opaque(&mut out, &floats, area as f32);
            for (p, s) in out.into_iter().zip(sums) {
                assert_eq!(u32::from(p), (s + area / 2) / area, "sum={s}, area={area}");
            }
        }
    }

    #[test]
    fn fractional_coverage_matches_direct_area_average() {
        // Independent integer oracle: intersect source and destination rectangles
        // in a common coordinate system, without a separable pass or prefilter.
        let (w, h) = (13u32, 11u32);
        let overlap = |a: u32, b: u32, i: u32, j: u32| {
            ((i + 1) * b)
                .min((j + 1) * a)
                .saturating_sub((i * b).max(j * a))
        };
        for transparent in [false, true] {
            let src: Vec<_> = (0..w * h)
                .flat_map(|i| {
                    let alpha = if transparent && i >= w * 4 {
                        (i * 37) as u8
                    } else {
                        255
                    };
                    [(i * 67) as u8, (i * 83) as u8, (i * 23) as u8, alpha]
                })
                .collect();
            for (dw, dh) in [(12, 10), (6, 5), (4, 3), (2, 1), (1, 1), (w, 4), (3, h)] {
                let out = downscale_rgba((w, h), &src, (dw, dh)).expect("resize");
                for (index, px) in out.as_chunks::<4>().0.iter().enumerate() {
                    let (x, y) = (index as u32 % dw, index as u32 / dw);
                    let mut sum = [0u32; 4];
                    for (i, p) in src.as_chunks::<4>().0.iter().enumerate() {
                        let dx = overlap(w, dw, i as u32 % w, x);
                        let dy = overlap(h, dh, i as u32 / w, y);
                        let weight = dx * dy * u32::from(p[3]);
                        for c in 0..3 {
                            sum[c] += weight * u32::from(p[c]);
                        }
                        sum[3] += weight;
                    }
                    for c in 0..4 {
                        let divisor = if c == 3 { w * h } else { sum[3].max(1) };
                        assert_eq!(u32::from(px[c]), (sum[c] + divisor / 2) / divisor);
                    }
                }
            }
        }
    }

    #[test]
    fn alpha_in_last_pixel_and_fully_transparent_rows() {
        let row = [[255, 0, 0, 255], [255, 0, 0, 255], [0, 255, 0, 0]];
        let src = [row, [[0, 0, 255, 0]; 3]].concat().concat();
        let out = downscale_rgba((3, 2), &src, (1, 2)).expect("alpha");
        assert_eq!(out, [255, 0, 0, 170, 0, 0, 0, 0]);
    }

    #[test]
    fn downscale_premultiplies_semi_transparent_alpha_without_dark_fringe() {
        // 2x1: opaque pure red next to fully transparent black -> red with ~50% alpha, no darkening.
        let src = [255, 0, 0, 255, 0, 0, 0, 0];
        let out = downscale_rgba((2, 1), &src, (1, 1)).expect("premul downscale");
        assert_eq!(out[0], 255, "transparent black must not darken opaque red");
        assert_eq!(out[1], 0);
        assert_eq!(out[2], 0);
        assert_eq!(out[3], 128);

        // 2x1: alpha=200 red + alpha=100 blue -> weighted 2:1 toward red.
        let mixed = [255, 0, 0, 200, 0, 0, 255, 100];
        let mout = downscale_rgba((2, 1), &mixed, (1, 1)).expect("mixed premul");
        assert_eq!(mout[0], 170);
        assert_eq!(mout[1], 0);
        assert_eq!(mout[2], 85);
        assert_eq!(mout[3], 150);
    }
}
