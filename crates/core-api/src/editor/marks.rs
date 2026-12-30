//! What is drawn on a photo. Places are kept relative to the original, so a mark stays where
//! it was when the frame changes, and is as sharp in the saved photo as that allows.
#![forbid(unsafe_code)]

use super::{Pixels, Point};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Line {
        points: Arc<[Point]>,
        /// In pixels of the original.
        width: f32,
        color: [u8; 3],
    },
    /// Covers the area between four corners for good.
    Cover([Point; 4]),
}

/// How far a cover goes beyond its corners, in pixels of the original. A pixel of a turned
/// photo is mixed from two neighbors in every direction, and none of them may be uncovered.
const REACH: f32 = 3.5;

/// Rounds the corners that a hand and a coarse pointer leave.
pub fn smooth(points: &[Point]) -> Vec<Point> {
    let mut line = points.to_vec();
    if points.len() < 3 {
        return line;
    }
    for _ in 0..2 {
        let mut next = Vec::with_capacity(line.len() * 2);
        next.extend(line.first());
        for pair in line.windows(2) {
            let mix = |t: f32| [0, 1].map(|i| pair[0][i] + (pair[1][i] - pair[0][i]) * t);
            next.extend([mix(0.25), mix(0.75)]);
        }
        next.extend(line.last());
        line = next;
    }
    line
}

impl Mark {
    pub(super) fn valid(&self) -> bool {
        let ok = |p: &Point| p.iter().all(|v| (-0.01..=1.01).contains(v));
        match self {
            Self::Line { points, width, .. } => {
                !points.is_empty()
                    && points.len() <= 65_536
                    && width.is_finite()
                    && *width > 0.
                    && points.iter().all(ok)
            }
            Self::Cover(corners) => corners.iter().all(ok),
        }
    }

    /// `scale` is the size of `on` relative to the original.
    pub(super) fn draw(&self, on: &mut Pixels, scale: f32) {
        match self {
            Self::Line {
                points,
                width,
                color,
            } => on.line(&smooth(points), (width * scale / 2.).max(0.5), *color),
            Self::Cover(corners) => on.cover(*corners, (REACH * scale).max(1.)),
        }
    }
}

impl Pixels {
    fn at(&self, [x, y]: Point) -> Point {
        [x * self.size.0 as f32, y * self.size.1 as f32]
    }

    /// Pixels between `from` and `to` on one axis, with `margin` around them.
    fn span(from: f32, to: f32, margin: f32, len: u32) -> std::ops::Range<usize> {
        let low = (from.min(to) - margin).floor().clamp(0., len as f32) as usize;
        let high = (from.max(to) + margin).ceil().clamp(0., len as f32) as usize;
        low..high.max(low)
    }

    fn line(&mut self, points: &[Point], radius: f32, color: [u8; 3]) {
        let line: Vec<Point> = points.iter().map(|p| self.at(*p)).collect();
        let edge = |axis: usize, pick: fn(f32, f32) -> f32| {
            line.iter().map(|p| p[axis]).reduce(pick).unwrap_or(0.)
        };
        let margin = radius + 1.;
        let columns = Self::span(edge(0, f32::min), edge(0, f32::max), margin, self.size.0);
        let rows = Self::span(edge(1, f32::min), edge(1, f32::max), margin, self.size.1);
        // One layer for the whole line, or its soft edge would add up where pieces overlap.
        let mut layer = vec![0u8; columns.len() * rows.len()];
        let single = [line[0], line[0]];
        let pieces = if line.len() == 1 { &single[..] } else { &line };
        for piece in pieces.windows(2) {
            let (a, b) = (piece[0], piece[1]);
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let length = (dx * dx + dy * dy).max(1e-9);
            for y in Self::span(a[1], b[1], margin, self.size.1) {
                for x in Self::span(a[0], b[0], margin, self.size.0) {
                    let (px, py) = (x as f32 + 0.5 - a[0], y as f32 + 0.5 - a[1]);
                    let t = ((px * dx + py * dy) / length).clamp(0., 1.);
                    let away = (px - t * dx).hypot(py - t * dy);
                    let cover = ((radius + 0.5 - away).clamp(0., 1.) * 255.) as u8;
                    let at = (y - rows.start) * columns.len() + x - columns.start;
                    layer[at] = layer[at].max(cover);
                }
            }
        }
        let stride = self.size.0 as usize;
        for (row, y) in layer.chunks(columns.len().max(1)).zip(rows) {
            for (cover, x) in row.iter().zip(columns.clone()) {
                if *cover == 0 {
                    continue;
                }
                let at = (y * stride + x) * 4;
                let opacity = f32::from(*cover) / 255.;
                let below = f32::from(self.bytes[at + 3]) / 255. * (1. - opacity);
                let alpha = opacity + below;
                for (value, ink) in self.bytes[at..at + 3].iter_mut().zip(color) {
                    let mixed = f32::from(ink) * opacity + f32::from(*value) * below;
                    *value = (mixed / alpha).round() as u8;
                }
                self.bytes[at + 3] = (alpha * 255.).round() as u8;
            }
        }
    }

    /// Black without a soft edge, and `margin` larger than asked for on every side.
    fn cover(&mut self, corners: [Point; 4], margin: f32) {
        let mut area = corners.map(|p| self.at(p));
        // Around their middle, so the area has no gap in whatever order the corners come.
        let middle = [0, 1].map(|axis| area.iter().map(|p| p[axis]).sum::<f32>() / 4.);
        let angle = |p: &Point| (p[1] - middle[1]).atan2(p[0] - middle[0]);
        area.sort_by(|a, b| angle(a).total_cmp(&angle(b)));
        let edge = |axis: usize, pick: fn(f32, f32) -> f32| {
            area.iter().map(|p| p[axis]).reduce(pick).unwrap_or(0.)
        };
        let columns = Self::span(edge(0, f32::min), edge(0, f32::max), margin, self.size.0);
        let rows = Self::span(edge(1, f32::min), edge(1, f32::max), margin, self.size.1);
        let stride = self.size.0 as usize;
        for y in rows {
            for x in columns.clone() {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let inside = (0..4).all(|i| {
                    let (a, b) = (area[i], area[(i + 1) % 4]);
                    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
                    dx * (py - a[1]) - dy * (px - a[0]) >= -margin * dx.hypot(dy)
                });
                if inside {
                    let at = (y * stride + x) * 4;
                    self.bytes[at..at + 4].copy_from_slice(&[0, 0, 0, 255]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(size: (u32, u32)) -> Pixels {
        Pixels {
            size,
            bytes: vec![255; size.0 as usize * size.1 as usize * 4],
        }
    }

    #[test]
    fn a_line_has_its_color_and_a_soft_edge_of_one_pixel() {
        let mut p = white((40, 20));
        let mark = Mark::Line {
            points: [[0.25, 0.5], [0.75, 0.5]].into(),
            width: 6.,
            color: [200, 10, 20],
        };
        assert!(mark.valid());
        mark.draw(&mut p, 1.);
        let at = |x: usize, y: usize| p.bytes[(y * 40 + x) * 4..][..4].to_vec();
        assert_eq!(at(20, 10), [200, 10, 20, 255]);
        assert_eq!(at(20, 2), [255; 4]);
        assert_eq!(at(2, 10), [255; 4]);
        assert!(p.bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }

    #[test]
    fn a_dot_and_a_line_at_the_edge_are_no_trouble() {
        let mut p = white((9, 9));
        for points in [vec![[0., 0.]], vec![[1., 1.], [1., 1.]], vec![[0.5, 1.]]] {
            let mark = Mark::Line {
                points: points.into(),
                width: 0.1,
                color: [0; 3],
            };
            mark.draw(&mut p, 0.01);
        }
        assert_eq!(p.bytes[3], 255);
    }

    #[test]
    fn a_turned_cover_leaves_nothing_inside() {
        for corners in [
            [[0.5, 0.1], [0.9, 0.5], [0.5, 0.9], [0.1, 0.5]],
            [[0.1, 0.5], [0.5, 0.9], [0.9, 0.5], [0.5, 0.1]],
        ] {
            let mut p = white((100, 100));
            Mark::Cover(corners).draw(&mut p, 1.);
            for y in 0..100usize {
                for x in 0..100usize {
                    let away = (x as f32 + 0.5 - 50.).abs() + (y as f32 + 0.5 - 50.).abs();
                    let red = p.bytes[(y * 100 + x) * 4];
                    if away <= 40. {
                        assert_eq!(red, 0, "{x} {y}");
                    } else if away > 40. + 2. * REACH {
                        assert_eq!(red, 255, "{x} {y}");
                    }
                }
            }
        }
    }

    #[test]
    fn smoothing_keeps_both_ends() {
        let line = [[0., 0.], [0.5, 1.], [1., 0.]];
        let soft = smooth(&line);
        assert_eq!((soft[0], soft[soft.len() - 1]), (line[0], line[2]));
        assert!(soft.iter().all(|p| p[1] < 0.9), "the tip is round");
    }
}
