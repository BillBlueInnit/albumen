//! A display-only density plot. The transparent area lets the Info panel show through.
#![forbid(unsafe_code)]

const WIDTH: usize = 512;
const HEIGHT: usize = 200;

/// Straight RGBA, two samples per intensity bin. All channels share a scale.
pub fn histogram(bytes: &[u8]) -> Vec<u8> {
    let mut bins = [[0u32; 4]; 256];
    let pixels = bytes.as_chunks::<4>().0;
    for &[r, g, b, a] in pixels.iter().step_by(pixels.len().div_ceil(250_000).max(1)) {
        if a == 0 {
            continue;
        }
        let [r, g, b] = [r, g, b].map(usize::from);
        for (i, v) in [r, g, b, (54 * r + 183 * g + 19 * b + 128) / 256]
            .into_iter()
            .enumerate()
        {
            bins[v][i] += 1;
        }
    }
    // A short symmetric filter joins adjacent bins. Square-root scaling keeps
    // midtones visible without lifting every isolated pixel to the top.
    let mut levels = [[0f32; 4]; 256];
    let mut peak = 1f32;
    for (x, row) in levels.iter_mut().enumerate() {
        for (channel, value) in row.iter_mut().enumerate() {
            for (i, weight) in [1., 4., 6., 4., 1.].into_iter().enumerate() {
                *value += bins[(x + i).saturating_sub(2).min(255)][channel] as f32 * weight;
            }
            *value = value.sqrt();
            peak = peak.max(*value);
        }
    }
    let mut out = vec![0; WIDTH * HEIGHT * 4];
    for x in 0..WIDTH {
        let u = (x as f32 * 0.5 - 0.25).max(0.);
        let first = u as usize;
        let next = (first + 1).min(255);
        let heights: [f32; 4] = std::array::from_fn(|c| {
            let left = levels[first][c];
            let right = levels[next][c];
            (left + (right - left) * u.fract()) * (HEIGHT - 5) as f32 / peak
        });
        for y in 0..HEIGHT {
            let h = y as f32 + 0.5;
            let mut rgb = [0f32; 3];
            let mut alpha = 0f32;
            for (c, top) in heights.into_iter().enumerate() {
                if top == 0. || h > top + 1.5 {
                    continue;
                }
                let edge = (1.7 - (h - top).abs()).clamp(0., 1.);
                let fill = if c == 3 { 0.19 } else { 0.48 };
                let strength = fill + edge * (1. - fill);
                let ink = [
                    [255., 74., 92.],
                    [63., 224., 149.],
                    [80., 149., 255.],
                    [224., 227., 235.],
                ][c];
                for (v, ink) in rgb.iter_mut().zip(ink) {
                    *v = (*v + strength * ink).min(255.);
                }
                alpha = alpha.max(strength);
            }
            if alpha > 0. {
                let i = ((HEIGHT - 1 - y) * WIDTH + x) * 4;
                for (v, ink) in out[i..i + 3].iter_mut().zip(rgb) {
                    *v = (ink / alpha).round() as u8;
                }
                out[i + 3] = (alpha * 238.).round() as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transparent_pixels_make_no_trace_and_primary_peaks_are_separate() {
        assert!(histogram(&[255, 0, 0, 0]).iter().all(|b| *b == 0));
        let chart = histogram(&[30, 100, 210, 255]);
        assert_eq!(chart.len(), WIDTH * HEIGHT * 4);
        for (channel, bin) in [30, 100, 210].into_iter().enumerate() {
            let i = ((HEIGHT - 10) * WIDTH + bin * 2) * 4;
            assert!(chart[i + channel] > 215 && chart[i + 3] > 0);
        }
        assert_eq!(chart[3], 0);
    }
}
