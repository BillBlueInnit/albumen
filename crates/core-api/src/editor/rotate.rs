//! Inverse mapping with alpha-aware bilinear sampling for the straighten ruler.
#![forbid(unsafe_code)]

use super::Pixels;

impl Pixels {
    pub(super) fn straighten(&mut self, degrees: f32) {
        if degrees == 0. {
            return;
        }
        let (width, height) = self.size;
        let (w, h) = (width as f32, height as f32);
        let (sin, cos) = degrees.to_radians().sin_cos();
        // Match the live transform. Scale only enough to cover every corner.
        let scale = cos + sin.abs() * (w / h).max(h / w);
        let (dx, dy) = (cos / scale, sin / scale);
        let (cx, cy) = ((w - 1.) * 0.5, (h - 1.) * 0.5);
        let mut result = vec![0; self.bytes.len()];
        for (n, dest) in result.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (n % width as usize) as f32 - cx;
            let y = (n / width as usize) as f32 - cy;
            let u = (cx + dx * x + dy * y).clamp(0., w - 1.);
            let v = (cy - dy * x + dx * y).clamp(0., h - 1.);
            let (x0, y0) = (u as u32, v as u32);
            let (x1, y1) = ((x0 + 1).min(width - 1), (y0 + 1).min(height - 1));
            let (a, b) = (u.fract(), v.fract());
            let mut rgb = [0f32; 3];
            let mut alpha = 0f32;
            for (x, y, weight) in [
                (x0, y0, (1. - a) * (1. - b)),
                (x1, y0, a * (1. - b)),
                (x0, y1, (1. - a) * b),
                (x1, y1, a * b),
            ] {
                let i = (y as usize * width as usize + x as usize) * 4;
                let contribution = weight * f32::from(self.bytes[i + 3]);
                alpha += contribution;
                for (value, sample) in rgb.iter_mut().zip(&self.bytes[i..i + 3]) {
                    *value += f32::from(*sample) * contribution;
                }
            }
            dest[3] = alpha.round() as u8;
            if dest[3] != 0 {
                for (v, c) in dest[..3].iter_mut().zip(rgb) {
                    *v = (c / alpha).round() as u8;
                }
            }
        }
        self.bytes = result;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Change;
    #[test]
    fn turns_swap_axes_and_straightening_never_exposes_hidden_rgb() {
        let mut p = Pixels {
            size: (3, 2),
            bytes: (1..=6).flat_map(|n| [n, 0, 0, 255]).collect(),
        };
        let original = p.bytes.clone();
        p.apply(&Change::QuarterTurn { clockwise: true }, (2, 3))
            .unwrap();
        assert_eq!(p.size, (2, 3));
        assert_eq!(
            p.bytes.iter().step_by(4).copied().collect::<Vec<_>>(),
            [4, 1, 5, 2, 6, 3]
        );
        p.apply(&Change::QuarterTurn { clockwise: false }, (3, 2))
            .unwrap();
        assert_eq!(p.bytes, original);
        for angle in [-45., -7.5, 0.5, 45.] {
            p.bytes = [0, 120, 35, 255].repeat(6);
            p.bytes[..4].copy_from_slice(&[255, 0, 0, 0]);
            p.straighten(angle);
            assert!(p.bytes.chunks_exact(4).all(|v| v[0] == 0));
        }
        assert!(!Change::Straighten(f32::NAN).valid());
        assert!(!Change::Straighten(46.).valid());
    }
}
