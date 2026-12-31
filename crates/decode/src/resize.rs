//! Streaming separable area-averaging downscaler and in-place buffer helpers.
//!
//! Matches `albumen_thumb::resize::downscale_rgba` and `orient::apply_orientation_rgba`
//! while keeping working memory proportional to a single image row instead of a
//! second full-resolution frame.

use albumen_model::{DecodeErrorKind, Orientation};

use crate::DecodeError;

/// Size at which an image covers a square of `edge` physical pixels, leaving
/// whole-pixel margins and never enlarging the image.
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

fn is_opaque_rgba(rgba: &[u8]) -> bool {
    const ALPHA: u64 = 0xff00_0000_ff00_0000;
    let (pairs, tail) = rgba.as_chunks::<8>();
    let bits = pairs
        .iter()
        .fold(u64::MAX, |a, px| a & u64::from_le_bytes(*px));
    bits & ALPHA == ALPHA && (tail.is_empty() || tail[3] == 255)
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

/// Push-based straight-RGBA8 separable area downscaler.
///
/// Uses a single vertical accumulator row (`src_w * 4 * 4` bytes) and weights
/// color channels by alpha whenever any pixel contributing to an output row is
/// translucent, avoiding dark fringes on transparent edges.
#[derive(Debug)]
pub struct AreaDownscaler {
    src_w: usize,
    dst_w: usize,
    dst_h: usize,
    dst_stride: usize,
    same_size: bool,
    x_unit: f32,
    y_unit: u32,
    y_total: u32,
    area: f32,
    spans: Vec<Span>,
    vert: Vec<f32>,
    sums: Vec<f32>,
    filled: u32,
    row_has_alpha: bool,
    out_row: usize,
}

impl std::fmt::Debug for Span {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Span")
            .field("start", &self.start)
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

impl AreaDownscaler {
    /// Creates a downscaler from `src` to `dst` (`dst <= src`, both non-zero).
    pub fn new(
        (src_w, src_h): (u32, u32),
        (dst_w, dst_h): (u32, u32),
    ) -> Result<Self, DecodeError> {
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || dst_w > src_w || dst_h > src_h {
            return Err(DecodeError::new(
                DecodeErrorKind::CorruptData,
                format!("invalid downscale {src_w}x{src_h} -> {dst_w}x{dst_h}"),
            ));
        }
        let dst_stride = (dst_w as usize)
            .checked_mul(4)
            .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "row overflow"))?;
        if (src_w, src_h) == (dst_w, dst_h) {
            return Ok(Self {
                src_w: src_w as usize,
                dst_w: dst_w as usize,
                dst_h: dst_h as usize,
                dst_stride,
                same_size: true,
                x_unit: 1.0,
                y_unit: 1,
                y_total: 1,
                area: 1.0,
                spans: Vec::new(),
                vert: Vec::new(),
                sums: Vec::new(),
                filled: 0,
                row_has_alpha: false,
                out_row: 0,
            });
        }
        let x = Axis::new(src_w, dst_w);
        let y = Axis::new(src_h, dst_h);
        let spans = (0..dst_w).map(|i| x.span(i)).collect();
        Ok(Self {
            src_w: src_w as usize,
            dst_w: dst_w as usize,
            dst_h: dst_h as usize,
            dst_stride,
            same_size: false,
            x_unit: x.unit as f32,
            y_unit: y.unit,
            y_total: y.total,
            area: x.total as f32 * y.total as f32,
            spans,
            vert: vec![0.0; src_w as usize * 4],
            sums: vec![0.0; dst_stride],
            filled: 0,
            row_has_alpha: false,
            out_row: 0,
        })
    }

    /// Feeds one tightly packed straight-RGBA8 source row (`src_w * 4` bytes),
    /// emitting zero or more finished rows into `dst` (`dst_w * dst_h * 4` bytes).
    /// Set `known_opaque` when the source format has no alpha channel.
    pub fn push_rgba_row(&mut self, src: &[u8], known_opaque: bool, dst: &mut [u8]) {
        if self.same_size {
            if self.out_row < self.dst_h {
                let start = self.out_row * self.dst_stride;
                dst[start..start + self.dst_stride].copy_from_slice(&src[..self.dst_stride]);
                self.out_row += 1;
            }
            return;
        }
        let src = &src[..self.src_w * 4];
        let src_has_alpha = !known_opaque && !is_opaque_rgba(src);
        let mut remaining = self.y_unit;
        while remaining > 0 && self.out_row < self.dst_h {
            let weight = remaining.min(self.y_total - self.filled);
            let w_f32 = weight as f32;
            if src_has_alpha && !self.row_has_alpha {
                // Promote previously accumulated opaque weights to alpha-premultiplied sums once.
                let prev_alpha = self.filled as f32 * 255.0;
                for px in self.vert.as_chunks_mut::<4>().0 {
                    px[0] *= 255.0;
                    px[1] *= 255.0;
                    px[2] *= 255.0;
                    px[3] = prev_alpha;
                }
                self.row_has_alpha = true;
            }
            if self.row_has_alpha {
                for (acc, px) in self
                    .vert
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<4>().0)
                {
                    let a = f32::from(px[3]) * w_f32;
                    acc[0] += f32::from(px[0]) * a;
                    acc[1] += f32::from(px[1]) * a;
                    acc[2] += f32::from(px[2]) * a;
                    acc[3] += a;
                }
            } else {
                for (acc, &s) in self.vert.iter_mut().zip(src) {
                    *acc += f32::from(s) * w_f32;
                }
            }
            remaining -= weight;
            self.filled += weight;
            if self.filled == self.y_total {
                let start = self.out_row * self.dst_stride;
                let out_slice = &mut dst[start..start + self.dst_stride];
                horizontal(&self.vert, &self.spans, self.x_unit, &mut self.sums);
                if self.row_has_alpha {
                    for (px, sum) in out_slice
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(self.sums.as_chunks::<4>().0)
                    {
                        if sum[3] > 0.0 {
                            px[0] = (sum[0] / sum[3] + 0.5) as u8;
                            px[1] = (sum[1] / sum[3] + 0.5) as u8;
                            px[2] = (sum[2] / sum[3] + 0.5) as u8;
                            px[3] = (sum[3] / self.area + 0.5) as u8;
                        } else {
                            *px = [0, 0, 0, 0];
                        }
                    }
                } else {
                    pack_opaque(out_slice, &self.sums, self.area);
                }
                self.vert.fill(0.0);
                self.filled = 0;
                self.row_has_alpha = false;
                self.out_row += 1;
            }
        }
    }

    /// Returns the number of output rows written so far.
    pub fn rows_written(&self) -> usize {
        self.out_row
    }

    /// Target width in pixels.
    pub fn dst_width(&self) -> usize {
        self.dst_w
    }
}

/// Downscales a packed 8-bit `L8`, `RGB24`, or `RGBA8` buffer directly into a
/// caller-owned RGBA8 slice (`dst_w * dst_h * 4`), checking `cancelled()` once per row.
/// Returns `Ok(false)` when cancelled.
pub(crate) fn downscale_packed_into(
    (src_w, src_h): (u32, u32),
    src: &[u8],
    channels: usize,
    dst_size: (u32, u32),
    dst: &mut [u8],
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, DecodeError> {
    let pixel_count = crate::check_pixel_limit(src_w, src_h, u64::MAX)?;
    let expected_src = pixel_count
        .checked_mul(channels)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "source overflow"))?;
    if src.len() != expected_src {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {expected_src} bytes, got {}", src.len()),
        ));
    }
    let expected_dst = (dst_size.0 as usize)
        .checked_mul(dst_size.1 as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "target overflow"))?;
    if dst.len() < expected_dst {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            "destination buffer too small",
        ));
    }
    let mut scaler = AreaDownscaler::new((src_w, src_h), dst_size)?;
    let src_stride = src_w as usize * channels;
    let known_opaque = matches!(channels, 1 | 3);
    if channels == 4 {
        for y in 0..src_h as usize {
            if cancelled() {
                return Ok(false);
            }
            scaler.push_rgba_row(&src[y * src_stride..(y + 1) * src_stride], false, dst);
        }
    } else {
        let mut row_buf = vec![255u8; src_w as usize * 4];
        for y in 0..src_h as usize {
            if cancelled() {
                return Ok(false);
            }
            let row = &src[y * src_stride..(y + 1) * src_stride];
            expand_row_8bit(row, channels, &mut row_buf);
            scaler.push_rgba_row(&row_buf, known_opaque, dst);
        }
    }
    Ok(true)
}

/// Expands one 8-bit row of `channels` (`1`, `2`, `3`, or `4`) into `src_w * 4` RGBA8 bytes.
pub(crate) fn expand_row_8bit(src: &[u8], channels: usize, dst: &mut [u8]) {
    match channels {
        1 => {
            for (px, &l) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                *px = [l, l, l, 255];
            }
        }
        2 => {
            for (px, &[l, a]) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<2>().0)
            {
                *px = [l, l, l, a];
            }
        }
        3 => {
            for (px, &[r, g, b]) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0)
            {
                *px = [r, g, b, 255];
            }
        }
        _ => {
            let n = dst.len().min(src.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
    }
}

/// Expands one big-endian 16-bit row into RGBA8 by taking the high byte (`>> 8`),
/// matching `SourceSamples::into_sdr` bit-for-bit.
pub(crate) fn expand_row_16bit_be(src: &[u8], channels: usize, dst: &mut [u8]) {
    match channels {
        1 => {
            for (px, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<2>().0)
            {
                let l = s[0];
                *px = [l, l, l, 255];
            }
        }
        2 => {
            for (px, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                *px = [s[0], s[0], s[0], s[2]];
            }
        }
        3 => {
            for (px, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<6>().0)
            {
                *px = [s[0], s[2], s[4], 255];
            }
        }
        _ => {
            for (px, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<8>().0)
            {
                *px = [s[0], s[2], s[4], s[6]];
            }
        }
    }
}

/// Expands an owned `RGB24` buffer into `RGBA8` in-place from back to front in
/// cache-friendly chunks, avoiding a second full-resolution allocation (via `realloc`/`mremap`).
pub(crate) fn expand_rgb_to_rgba_in_place(
    mut buf: Vec<u8>,
    pixel_count: usize,
) -> Result<Vec<u8>, DecodeError> {
    let expected = pixel_count
        .checked_mul(3)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "RGB buffer overflow"))?;
    let target = pixel_count
        .checked_mul(4)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "RGBA buffer overflow"))?;
    if buf.len() != expected {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {expected} RGB bytes, got {}", buf.len()),
        ));
    }
    buf.resize(target, 255);
    const CHUNK: usize = 64;
    let mut scratch = [0u8; CHUNK * 3];
    let mut end = pixel_count;
    while end > 0 {
        let count = end.min(CHUNK);
        let start = end - count;
        let s = start * 3;
        let d = start * 4;
        scratch[..count * 3].copy_from_slice(&buf[s..s + count * 3]);
        for (px, &[r, g, b]) in buf[d..d + count * 4]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(scratch[..count * 3].as_chunks::<3>().0)
        {
            *px = [r, g, b, 255];
        }
        end = start;
    }
    Ok(buf)
}

/// Expands an owned `L8` buffer into `RGBA8` in-place from back to front in
/// cache-friendly chunks.
pub(crate) fn expand_gray_to_rgba_in_place(
    mut buf: Vec<u8>,
    pixel_count: usize,
) -> Result<Vec<u8>, DecodeError> {
    let target = pixel_count
        .checked_mul(4)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "RGBA buffer overflow"))?;
    if buf.len() != pixel_count {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {pixel_count} gray bytes, got {}", buf.len()),
        ));
    }
    buf.resize(target, 255);
    const CHUNK: usize = 64;
    let mut scratch = [0u8; CHUNK];
    let mut end = pixel_count;
    while end > 0 {
        let count = end.min(CHUNK);
        let start = end - count;
        let d = start * 4;
        scratch[..count].copy_from_slice(&buf[start..end]);
        for (px, &l) in buf[d..d + count * 4]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&scratch[..count])
        {
            *px = [l, l, l, 255];
        }
        end = start;
    }
    Ok(buf)
}

/// Applies EXIF orientation (`1..=8`) to a tightly packed RGBA8 buffer in-place.
///
/// Orientations `1..=4` need zero extra memory. Orientations `5..=8` use a
/// compact `ceil(w * h / 8)`-byte cycle-leader bitset (e.g. 375 KiB for
/// `2000x1500` instead of a second 12 MiB frame).
pub fn orient_in_place(
    width: u32,
    height: u32,
    rgba: &mut [u8],
    orientation: Orientation,
) -> (u32, u32) {
    let orient = Orientation::from_exif(orientation.as_u8()).as_u8();
    let w = width as usize;
    let h = height as usize;
    if orient == 1 || w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return (width, height);
    }
    let pixels = &mut rgba[..w * h * 4].as_chunks_mut::<4>().0;
    match orient {
        2 => {
            for row in pixels.chunks_exact_mut(w) {
                row.reverse();
            }
            (width, height)
        }
        3 => {
            pixels.reverse();
            (width, height)
        }
        4 => {
            for y in 0..h / 2 {
                let (top, bot) = pixels.split_at_mut((h - 1 - y) * w);
                top[y * w..(y + 1) * w].swap_with_slice(&mut bot[..w]);
            }
            (width, height)
        }
        5..=8 => {
            let n = w * h;
            let dst_w = h;
            let mut visited = vec![0u8; n.div_ceil(8)];
            for start in 0..n {
                if (visited[start >> 3] >> (start & 7)) & 1 != 0 {
                    continue;
                }
                let mut cur = start;
                let mut val = pixels[start];
                loop {
                    visited[cur >> 3] |= 1 << (cur & 7);
                    let x = cur % w;
                    let y = cur / w;
                    let (dx, dy) = match orient {
                        5 => (y, x),
                        6 => (h - 1 - y, x),
                        7 => (h - 1 - y, w - 1 - x),
                        _ => (y, w - 1 - x),
                    };
                    let next = dy * dst_w + dx;
                    if next == start {
                        pixels[next] = val;
                        break;
                    }
                    std::mem::swap(&mut pixels[next], &mut val);
                    cur = next;
                }
            }
            (height, width)
        }
        _ => (width, height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_downscale(src_w: u32, src_h: u32, src: &[u8], dst_w: u32, dst_h: u32) -> Vec<u8> {
        let mut out = vec![0u8; dst_w as usize * dst_h as usize * 4];
        assert!(
            downscale_packed_into((src_w, src_h), src, 4, (dst_w, dst_h), &mut out, &|| false)
                .unwrap()
        );
        out
    }

    #[test]
    fn streaming_downscaler_matches_direct_area_oracle_with_and_without_alpha() {
        let (w, h) = (13u32, 11u32);
        let overlap = |a: u32, b: u32, i: u32, j: u32| {
            ((i + 1) * b)
                .min((j + 1) * a)
                .saturating_sub((i * b).max(j * a))
        };
        for transparent in [false, true] {
            let src: Vec<u8> = (0..w * h)
                .flat_map(|i| {
                    let alpha = if transparent && i >= w * 4 {
                        (i * 37) as u8
                    } else {
                        255
                    };
                    [(i * 67) as u8, (i * 83) as u8, (i * 23) as u8, alpha]
                })
                .collect();
            for (dw, dh) in [
                (12, 10),
                (6, 5),
                (4, 3),
                (2, 1),
                (1, 1),
                (w, 4),
                (3, h),
                (w, h),
            ] {
                let out = run_downscale(w, h, &src, dw, dh);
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
                        assert_eq!(
                            u32::from(px[c]),
                            (sum[c] + divisor / 2) / divisor,
                            "transparent={transparent} {dw}x{dh} px={index} ch={c}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn streaming_downscaler_preserves_transparent_edges_without_dark_fringe() {
        let src = [255, 0, 0, 255, 0, 0, 0, 0];
        let out = run_downscale(2, 1, &src, 1, 1);
        assert_eq!(out, [255, 0, 0, 128]);
    }

    #[test]
    fn orient_in_place_matches_all_eight_exif_tags() {
        let make = || -> Vec<u8> {
            [1u8, 2, 3, 4, 5, 6]
                .into_iter()
                .flat_map(|r| [r, r + 10, r + 20, 255])
                .collect()
        };
        let cases: &[(u8, u32, u32, &[u8])] = &[
            (1, 3, 2, &[1, 2, 3, 4, 5, 6]),
            (2, 3, 2, &[3, 2, 1, 6, 5, 4]),
            (3, 3, 2, &[6, 5, 4, 3, 2, 1]),
            (4, 3, 2, &[4, 5, 6, 1, 2, 3]),
            (5, 2, 3, &[1, 4, 2, 5, 3, 6]),
            (6, 2, 3, &[4, 1, 5, 2, 6, 3]),
            (7, 2, 3, &[6, 3, 5, 2, 4, 1]),
            (8, 2, 3, &[3, 6, 2, 5, 1, 4]),
        ];
        for &(tag, exp_w, exp_h, exp_r) in cases {
            let mut buf = make();
            let (w, h) = orient_in_place(3, 2, &mut buf, Orientation::from_exif(tag));
            assert_eq!((w, h), (exp_w, exp_h), "tag {tag}");
            let r: Vec<u8> = buf.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
            assert_eq!(r, exp_r, "tag {tag}");
        }
    }

    #[test]
    fn expand_rgb_and_gray_in_place_match_exact_pixels() {
        let rgb = vec![10u8, 20, 30, 40, 50, 60, 70, 80, 90];
        let rgba = expand_rgb_to_rgba_in_place(rgb, 3).unwrap();
        assert_eq!(
            rgba,
            vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255]
        );

        let gray = vec![11u8, 22, 33];
        let grgba = expand_gray_to_rgba_in_place(gray, 3).unwrap();
        assert_eq!(
            grgba,
            vec![11, 11, 11, 255, 22, 22, 22, 255, 33, 33, 33, 255]
        );
    }
}
