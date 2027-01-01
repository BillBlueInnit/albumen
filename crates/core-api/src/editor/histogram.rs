//! How bright the pixels of a photo are, as curves for the Info panel. It is only looked at.
#![forbid(unsafe_code)]

/// Points of each curve.
const POINTS: usize = 128;

/// Curves from 0 (black, left) to 1 (white, right), all on the same scale from 0 to 1.
#[derive(Clone, Debug, PartialEq)]
pub struct Histogram {
    pub red: Vec<f32>,
    pub green: Vec<f32>,
    pub blue: Vec<f32>,
    pub luminance: Vec<f32>,
}

/// Counts premultiplied RGBA pixels, which is what the decoders write. Transparent ones are left
/// out, and translucent ones count with the color that they have.
pub fn histogram(bytes: &[u8]) -> Option<Histogram> {
    let mut bins = [[0u32; 256]; 4];
    let pixels = bytes.as_chunks::<4>().0;
    for &[r, g, b, a] in pixels.iter().step_by(pixels.len().div_ceil(400_000).max(1)) {
        if a == 0 {
            continue;
        }
        let a = usize::from(a);
        let [r, g, b] = [r, g, b].map(|v| ((usize::from(v) * 255 + a / 2) / a).min(255));
        let light = (54 * r + 183 * g + 19 * b + 128) / 256;
        for (channel, value) in bins.iter_mut().zip([r, g, b, light]) {
            channel[value] += 1;
        }
    }
    let curves = bins.map(|channel| curve(&channel));
    // The highest point of all channels fits exactly, so no curve is ever cut off.
    let top = curves.iter().flatten().copied().fold(0., f32::max);
    if top <= 0. {
        return None;
    }
    let [red, green, blue, luminance] =
        curves.map(|curve| curve.into_iter().map(|v| v / top).collect());
    Some(Histogram {
        red,
        green,
        blue,
        luminance,
    })
}

/// A photo has gaps and spikes between neighboring values that say nothing about it.
fn curve(bins: &[u32; 256]) -> Vec<f32> {
    let weight = |distance: f32| (-distance * distance / (2. * 2.6 * 2.6)).exp();
    (0..POINTS)
        .map(|point| {
            let at = point as f32 * 255. / (POINTS - 1) as f32;
            let low = (at - 8.).max(0.) as usize;
            let high = ((at + 8.) as usize).min(255);
            let (sum, total) = (low..=high).fold((0., 0.), |(sum, total), bin| {
                let w = weight(bin as f32 - at);
                (sum + bins[bin] as f32 * w, total + w)
            });
            // A black frame or a white wall counts far more pixels than anything else. The root
            // keeps the rest readable without cutting the loud tone off.
            (sum / total).sqrt()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_pixels_do_not_count_and_every_channel_peaks_at_its_value() {
        assert_eq!(histogram(&[255, 0, 0, 0]), None);
        assert_eq!(histogram(&[]), None);
        // The second one is the same color, half transparent.
        for pixel in [[30, 100, 210, 255], [15, 50, 105, 128]] {
            let chart = histogram(&pixel.repeat(64)).unwrap();
            for (curve, value) in [(&chart.red, 30.), (&chart.green, 100.), (&chart.blue, 210.)] {
                assert_eq!(curve.len(), POINTS);
                let peak = curve
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .unwrap()
                    .0;
                assert!((peak as f32 * 255. / 127. - value).abs() <= 3., "{peak}");
                assert!(curve.iter().all(|v| (0. ..=1.).contains(v)));
            }
        }
    }

    #[test]
    fn one_loud_tone_leaves_the_others_visible() {
        let mut bytes = [0, 0, 0, 255].repeat(100_000);
        for value in 60..200 {
            bytes.extend([value, value, value, 255].repeat(100));
        }
        let chart = histogram(&bytes).unwrap();
        assert_eq!(chart.luminance[0], 1.);
        assert!(chart.luminance[64] > 0.05, "{}", chart.luminance[64]);
    }

    #[test]
    fn no_curve_is_cut_off_at_the_top() {
        // Much of one blue, and a slope of everything else.
        let mut bytes = [20, 40, 200, 255].repeat(5_000);
        for value in 0..=255 {
            bytes.extend([value, value / 2, value / 3, 255].repeat(20));
        }
        let chart = histogram(&bytes).unwrap();
        let all = [&chart.red, &chart.green, &chart.blue, &chart.luminance];
        let highest = all
            .iter()
            .flat_map(|curve| curve.iter())
            .filter(|v| **v >= 0.999);
        assert!(
            highest.count() <= 4,
            "one point per channel at most, never a plateau"
        );
    }
}
