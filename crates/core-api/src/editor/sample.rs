//! Takes the kept part out of a photo. Whatever the user did to the frame, this happens once.
#![forbid(unsafe_code)]

use super::{Frame, Pixels, invalid};
use albumen_thumb::apply_orientation_rgba_owned;
use std::io;
use std::num::NonZero;

/// Where the pixels of the result lie on the photo: the first one, and the steps to the next
/// one to the right and below.
struct Walk {
    first: [f64; 2],
    right: [f64; 2],
    down: [f64; 2],
}

/// Weights of four neighbors (Catmull-Rom), which keeps edges as sharp as they were.
fn cubic(t: f32) -> [f32; 4] {
    let (t2, t3) = (t * t, t * t * t);
    [
        -0.5 * t + t2 - 0.5 * t3,
        1. - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2. * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    ]
}

impl Pixels {
    /// Color weighted by opacity, so that nothing shows through from transparent pixels.
    fn blend(&self, x: f64, y: f64, weights: impl Fn(f32) -> [f32; 4]) -> [u8; 4] {
        let (left, top) = (x.floor(), y.floor());
        let (across, along) = (weights((x - left) as f32), weights((y - top) as f32));
        let last = [i64::from(self.size.0) - 1, i64::from(self.size.1) - 1];
        let columns: [usize; 4] =
            std::array::from_fn(|i| (left as i64 + i as i64 - 1).clamp(0, last[0]) as usize * 4);
        let mut sum = [0f32; 4];
        for (j, wy) in along.into_iter().enumerate() {
            if wy == 0. {
                continue;
            }
            let row =
                (top as i64 + j as i64 - 1).clamp(0, last[1]) as usize * self.size.0 as usize * 4;
            for (column, wx) in columns.into_iter().zip(across) {
                let at = row + column;
                let Some(&[r, g, b, a]) = self.bytes[at..].first_chunk::<4>() else {
                    continue;
                };
                let weight = wx * wy * f32::from(a);
                sum[0] += f32::from(r) * weight;
                sum[1] += f32::from(g) * weight;
                sum[2] += f32::from(b) * weight;
                sum[3] += weight;
            }
        }
        let alpha = sum[3].clamp(0., 255.).round();
        if alpha == 0. {
            return [0; 4];
        }
        let [r, g, b] = [sum[0], sum[1], sum[2]].map(|v| (v / sum[3]).round() as u8);
        [r, g, b, alpha as u8]
    }

    /// Walks over the photo and takes one pixel per step. `outside` is transparent.
    fn sample(&self, size: (u32, u32), walk: &Walk, sharp: bool) -> Self {
        let mut bytes = vec![0; size.0 as usize * size.1 as usize * 4];
        let row_len = size.0 as usize * 4;
        let workers = std::thread::available_parallelism().map_or(1, NonZero::get);
        let rows = (size.1 as usize).div_ceil(workers).max(16);
        let limit = [f64::from(self.size.0), f64::from(self.size.1)];
        std::thread::scope(|scope| {
            for (part, chunk) in bytes.chunks_mut(rows * row_len).enumerate() {
                scope.spawn(move || {
                    for (j, line) in chunk.chunks_mut(row_len).enumerate() {
                        let j = (part * rows + j) as f64;
                        for (i, pixel) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            let i = i as f64;
                            let x = walk.first[0] + i * walk.right[0] + j * walk.down[0];
                            let y = walk.first[1] + i * walk.right[1] + j * walk.down[1];
                            // Half a pixel of tolerance for the edge itself.
                            if x < -1. || y < -1. || x > limit[0] || y > limit[1] {
                                continue;
                            }
                            *pixel = if sharp {
                                self.blend(x, y, cubic)
                            } else {
                                self.blend(x, y, |t| [0., 1. - t, t, 0.])
                            };
                        }
                    }
                });
            }
        });
        Self { size, bytes }
    }

    /// The kept part at its own size, or made larger or smaller to `size`.
    pub(super) fn keep(self, frame: &Frame, size: (u32, u32)) -> io::Result<Self> {
        let (width, height) = frame.size();
        let mut kept = if frame.angle() == 0. {
            self.cut(frame)?
        } else {
            let rect = frame.rect();
            let at = |i: f64, j: f64| {
                let [x, y] = frame.photo_at([
                    rect.center[0] + ((i + 0.5) / f64::from(width) - 0.5) * rect.size[0],
                    rect.center[1] + ((j + 0.5) / f64::from(height) - 0.5) * rect.size[1],
                ]);
                [x - 0.5, y - 0.5]
            };
            self.sample((width, height), &walk(at), true)
        };
        let (width, height) = kept.size;
        kept.resize([0, 0, width, height], size)?;
        Ok(kept)
    }

    /// Without an angle, every pixel stays exactly as it was.
    fn cut(self, frame: &Frame) -> io::Result<Self> {
        let rect = frame.rect();
        let corner = |x: f64, y: f64| {
            frame.photo_at([
                rect.center[0] + x * rect.size[0],
                rect.center[1] + y * rect.size[1],
            ])
        };
        let (a, b) = (corner(-0.5, -0.5), corner(0.5, 0.5));
        let (kept_w, kept_h) = frame.size();
        let (w, h) = if frame.turns() % 2 == 1 {
            (kept_h, kept_w)
        } else {
            (kept_w, kept_h)
        };
        let (w, h) = (w.min(self.size.0), h.min(self.size.1));
        let x = (a[0].min(b[0]).round().max(0.) as u32).min(self.size.0 - w);
        let y = (a[1].min(b[1]).round().max(0.) as u32).min(self.size.1 - h);
        let bytes = if (w, h) == self.size {
            self.bytes
        } else {
            let stride = self.size.0 as usize * 4;
            let rows = self.bytes.chunks(stride).skip(y as usize).take(h as usize);
            let from = x as usize * 4;
            rows.flat_map(|row| &row[from..from + w as usize * 4])
                .copied()
                .collect()
        };
        let turn = albumen_model::Orientation::from_exif([1, 6, 3, 8][usize::from(frame.turns())]);
        let (w, h, bytes) =
            apply_orientation_rgba_owned(w, h, bytes, turn).map_err(|_| invalid())?;
        Ok(Self {
            size: (w, h),
            bytes,
        })
    }

    /// The whole photo as it lies behind the frame, for renderers that cannot turn a picture.
    /// Returns it with its size in pixels of the original, and transparent around it.
    pub(super) fn turned(&self, frame: &Frame, most: u32) -> (Self, [f64; 2]) {
        let frame = &frame.on(self.size);
        let corners = [[0., 0.], [1., 0.], [0., 1.], [1., 1.]];
        // The corners of the photo, seen from its middle.
        let (sin, cos) = (f64::from(frame.turns()) * 90. + frame.angle())
            .to_radians()
            .sin_cos();
        let [w, h] = [f64::from(self.size.0), f64::from(self.size.1)];
        let reach = corners.iter().fold([0f64; 2], |far, [x, y]| {
            let (x, y) = ((x - 0.5) * w, (y - 0.5) * h);
            [
                far[0].max((x * cos - y * sin).abs()),
                far[1].max((x * sin + y * cos).abs()),
            ]
        });
        let full = reach.map(|v| (v * 2.).max(1.));
        let shrink = (f64::from(most) / full[0].max(full[1])).min(1.);
        let size = full.map(|v| (v * shrink - 1e-6).ceil().max(1.) as u32);
        let at = |i: f64, j: f64| {
            let [x, y] = frame.photo_at([
                (i + 0.5) / shrink - f64::from(size[0]) / shrink / 2.,
                (j + 0.5) / shrink - f64::from(size[1]) / shrink / 2.,
            ]);
            [x - 0.5, y - 0.5]
        };
        let picture = self.sample((size[0], size[1]), &walk(at), false);
        (picture, size.map(|v| f64::from(v) / shrink))
    }
}

fn walk(at: impl Fn(f64, f64) -> [f64; 2]) -> Walk {
    let first = at(0., 0.);
    let step = |to: [f64; 2]| [to[0] - first[0], to[1] - first[1]];
    Walk {
        first,
        right: step(at(1., 0.)),
        down: step(at(0., 1.)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Grip;
    use super::*;

    fn numbered(w: u32, h: u32) -> Pixels {
        Pixels {
            size: (w, h),
            bytes: (0..w * h).flat_map(|n| [n as u8, 0, 0, 255]).collect(),
        }
    }

    fn reds(p: &Pixels) -> Vec<u8> {
        p.bytes.iter().step_by(4).copied().collect()
    }

    #[test]
    fn turns_and_cuts_keep_every_pixel() {
        let photo = numbered(3, 2);
        let mut frame = Frame::whole((3, 2));
        frame.turn(true);
        let turned = photo.clone().keep(&frame, frame.size()).unwrap();
        assert_eq!(turned.size, (2, 3));
        assert_eq!(reds(&turned), [3, 0, 4, 1, 5, 2]);
        frame.turn(false);
        assert_eq!(
            photo.clone().keep(&frame, (3, 2)).unwrap().bytes,
            photo.bytes
        );
        // The right two columns, upside down.
        frame.pull(frame.rect(), Grip { x: -1, y: 0 }, [1., 0.]);
        frame.turn(true);
        frame.turn(true);
        assert_eq!(reds(&photo.keep(&frame, (2, 2)).unwrap()), [5, 4, 2, 1]);
    }

    #[test]
    fn an_angle_never_shows_hidden_color_or_the_outside() {
        for angle in [-45., -7.5, 0.5, 45.] {
            let mut photo = Pixels {
                size: (60, 40),
                bytes: [0, 120, 35, 255].repeat(60 * 40),
            };
            // A transparent pixel in the middle hides red.
            let hidden = (20 * 60 + 30) * 4;
            photo.bytes[hidden..hidden + 4].copy_from_slice(&[255, 0, 0, 0]);
            let mut frame = Frame::whole((60, 40));
            frame.straighten(angle);
            let size = frame.size();
            let kept = photo.keep(&frame, size).unwrap();
            assert_eq!(kept.size, size);
            for [r, _, _, _] in kept.bytes.as_chunks::<4>().0 {
                assert_eq!(*r, 0, "{angle}");
            }
            let clear = kept.bytes.as_chunks::<4>().0.iter().filter(|p| p[3] < 200);
            assert!(clear.count() < 6, "{angle}: only the hidden pixel is clear");
        }
    }

    #[test]
    fn a_flat_area_stays_flat_at_an_angle() {
        let photo = Pixels {
            size: (64, 64),
            bytes: [90, 91, 92, 255].repeat(64 * 64),
        };
        let mut frame = Frame::whole((64, 64));
        frame.straighten(13.);
        let kept = photo.keep(&frame, (32, 32)).unwrap();
        assert!(
            kept.bytes
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [90, 91, 92, 255])
        );
    }

    #[test]
    fn the_turned_photo_reaches_to_its_corners() {
        let photo = numbered(40, 20);
        let mut frame = Frame::whole((400, 200));
        let (picture, size) = photo.turned(&frame, 4096);
        assert_eq!((picture.size, size), ((40, 20), [40., 20.]));
        assert_eq!(picture.bytes, photo.bytes);
        frame.turn(true);
        assert_eq!(photo.turned(&frame, 4096).0.size, (20, 40));
        frame.straighten(45.);
        let (picture, _) = photo.turned(&frame, 4096);
        assert_eq!(picture.size, (43, 43));
        assert_eq!(picture.bytes[3], 0, "around the photo it is clear");
        assert_eq!(photo.turned(&frame, 20).0.size, (20, 20));
    }
}
