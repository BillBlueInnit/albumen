//! Transparent pixels. Decoders keep color and opacity apart, and the interface draws
//! colors that are already multiplied with their opacity.
#![forbid(unsafe_code)]

/// Pixels that are looked at together, because most of them are opaque.
const RUN: usize = 64;

/// Multiplies every color with its opacity, which is what the interface draws.
pub fn premultiply(rgba: &mut [u8]) {
    each_transparent(rgba, |[r, g, b, a]| {
        let alpha = u16::from(a);
        let part = |color: u8| ((u16::from(color) * alpha + 127) / 255) as u8;
        [part(r), part(g), part(b), a]
    });
}

/// Puts multiplied pixels on white paper, like the stored thumbnails.
pub fn on_white(premultiplied: &mut [u8]) {
    each_transparent(premultiplied, |[r, g, b, a]| {
        let paper = 255 - a;
        let sum = |color: u8| color.saturating_add(paper);
        [sum(r), sum(g), sum(b), 255]
    });
}

fn each_transparent(rgba: &mut [u8], change: impl Fn([u8; 4]) -> [u8; 4]) {
    for run in rgba.chunks_mut(RUN * 4) {
        let pixels = run.as_chunks_mut::<4>().0;
        if pixels.iter().fold(255, |all, pixel| all & pixel[3]) == 255 {
            continue;
        }
        for pixel in pixels {
            *pixel = change(*pixel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_colors_disappear_and_opaque_ones_stay() {
        let mut pixels = vec![[10, 20, 30, 255]; 200];
        // Tools often leave a color below pixels that nobody should see.
        pixels[70] = [255, 0, 255, 0];
        pixels[71] = [200, 100, 0, 128];
        let mut rgba = pixels.concat();
        premultiply(&mut rgba);
        let at = |rgba: &[u8], n: usize| <[u8; 4]>::try_from(&rgba[n * 4..n * 4 + 4]).unwrap();
        assert_eq!(at(&rgba, 70), [0, 0, 0, 0]);
        assert_eq!(at(&rgba, 71), [100, 50, 0, 128]);
        assert_eq!(at(&rgba, 72), pixels[72]);
        on_white(&mut rgba);
        assert_eq!(at(&rgba, 70), [255; 4]);
        assert_eq!(at(&rgba, 71), [227, 177, 127, 255]);
        assert_eq!(at(&rgba, 199), pixels[199]);
    }
}
