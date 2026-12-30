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
    /// Puts a mosaic over the area between four corners, which go around it.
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

/// How far a cover goes beyond its corners on a copy that is `scale` times as large.
pub(super) fn reach(scale: f32) -> f32 {
    (REACH * scale).max(1.)
}

pub(super) fn covers(marks: &[Mark]) -> Vec<[Point; 4]> {
    let corners = |mark: &Mark| match mark {
        Mark::Cover(corners) => Some(*corners),
        Mark::Line { .. } => None,
    };
    marks.iter().filter_map(corners).collect()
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

    /// `scale` is the size of `on` relative to the original, and `covers` is what may not be
    /// looked at.
    pub(super) fn draw(&self, on: &mut Pixels, scale: f32, covers: &[[Point; 4]]) {
        match self {
            Self::Line {
                points,
                width,
                color,
            } => on.line(&smooth(points), (width * scale / 2.).max(0.5), *color),
            Self::Cover(corners) => on.cover(corners, reach(scale), covers),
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

    /// Without a soft edge, and `margin` larger than asked for on every side.
    fn cover(&mut self, corners: &[Point; 4], margin: f32, covers: &[[Point; 4]]) {
        let area = Area::new(corners, self.size, margin);
        let squares = mosaic(self.size, &self.bytes, corners, margin, covers);
        let (columns, rows) = area.bounds(self.size);
        let stride = self.size.0 as usize;
        for y in rows {
            for x in columns.clone() {
                let at = [x as f32 + 0.5, y as f32 + 0.5];
                if area.holds(at) {
                    let color = squares.bytes.as_chunks::<4>().0[area.square(at, squares.size)];
                    self.bytes[(y * stride + x) * 4..][..4].copy_from_slice(&color);
                }
            }
        }
    }
}

/// A covered area in the pixels of one copy of the photo.
struct Area {
    /// In an order that goes around, so there is no gap in whatever order they were given.
    around: [Point; 4],
    margin: f32,
    /// The first corner with the margin, and the ways from there to its neighbors.
    start: Point,
    across: Point,
    down: Point,
}

fn length([x, y]: Point) -> f32 {
    x.hypot(y)
}

impl Area {
    fn new(corners: &[Point; 4], size: (u32, u32), margin: f32) -> Self {
        let corners = corners.map(|[x, y]| [x * size.0 as f32, y * size.1 as f32]);
        let mut around = corners;
        let middle = [0, 1].map(|axis| corners.iter().map(|p| p[axis]).sum::<f32>() / 4.);
        let angle = |p: &Point| (p[1] - middle[1]).atan2(p[0] - middle[0]);
        around.sort_by(|a, b| angle(a).total_cmp(&angle(b)));
        let way = |to: Point| [to[0] - corners[0][0], to[1] - corners[0][1]];
        let unit = |v: Point, or: Point| match length(v) {
            l if l > 1e-6 => v.map(|v| v / l),
            _ => or,
        };
        let (across, down) = (way(corners[1]), way(corners[3]));
        let (right, below) = (unit(across, [1., 0.]), unit(down, [0., 1.]));
        let wider = |v: Point, by: Point| [0, 1].map(|i| v[i] + 2. * margin * by[i]);
        Self {
            around,
            margin,
            start: [0, 1].map(|i| corners[0][i] - margin * (right[i] + below[i])),
            across: wider(across, right),
            down: wider(down, below),
        }
    }

    fn holds(&self, [x, y]: Point) -> bool {
        (0..4).all(|i| {
            let (a, b) = (self.around[i], self.around[(i + 1) % 4]);
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            dx * (y - a[1]) - dy * (x - a[0]) >= -self.margin * dx.hypot(dy)
        })
    }

    fn bounds(&self, size: (u32, u32)) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let edge = |axis: usize, pick: fn(f32, f32) -> f32| {
            let places = self.around.iter().map(|p| p[axis]);
            places.reduce(pick).unwrap_or(0.)
        };
        (
            Pixels::span(edge(0, f32::min), edge(0, f32::max), self.margin, size.0),
            Pixels::span(edge(1, f32::min), edge(1, f32::max), self.margin, size.1),
        )
    }

    /// How many squares fit. The margin does not count, because its share of the area is not the
    /// same on every copy of a photo.
    fn squares(&self, size: (u32, u32)) -> (u32, u32) {
        let [width, height] = [self.across, self.down].map(|v| length(v) - 2. * self.margin);
        let side = (size.0.min(size.1) as f32 / 36.).min(width.min(height) / 4.);
        let fit = |length: f32| (length / side.max(1e-3)).round().clamp(1., 512.) as u32;
        (fit(width), fit(height))
    }

    /// The square that a place lies in, row by row.
    fn square(&self, [x, y]: Point, (columns, rows): (u32, u32)) -> usize {
        let from = [x - self.start[0], y - self.start[1]];
        let along = |way: Point, count: u32| {
            let share = (from[0] * way[0] + from[1] * way[1]) / (way[0].powi(2) + way[1].powi(2));
            (share * count as f32).clamp(0., count as f32 - 1.) as usize
        };
        along(self.down, rows) * columns as usize + along(self.across, columns)
    }
}

/// The squares that hide an area, one pixel each. A usual mosaic is made of averages of what it
/// hides, and letters and numbers can be found again by trying which ones give the same
/// averages. These squares take their colors from what stays visible around the area, and
/// differ by a fixed pattern. Nothing that is hidden, here or by another cover, is read.
pub(super) fn mosaic(
    size: (u32, u32),
    bytes: &[u8],
    corners: &[Point; 4],
    margin: f32,
    covers: &[[Point; 4]],
) -> Pixels {
    let area = Area::new(corners, size, margin);
    let hidden: Vec<Area> = covers
        .iter()
        .map(|corners| Area::new(corners, size, margin))
        .collect();
    let (columns, rows) = area.squares(size);
    // The color next to the area, where `along` is a share of one of its sides.
    let beside = |along: f32, side: usize| -> Option<[f32; 3]> {
        const STEPS: usize = 6;
        let (way, out, count, far) = match side {
            0 => (area.across, area.down, columns, false),
            1 => (area.across, area.down, columns, true),
            2 => (area.down, area.across, rows, false),
            _ => (area.down, area.across, rows, true),
        };
        let long = length(out).max(1e-6);
        let deep = (length(way) / count as f32).max(2.);
        let (mut sum, mut seen) = ([0f32; 3], 0f32);
        for i in 0..STEPS * STEPS {
            let share = |i: usize| (i as f32 + 0.5) / STEPS as f32;
            let t = along + (share(i % STEPS) - 0.5) / count as f32;
            // A pixel and a half away, no pixel is touched that reaches into the area.
            let away = (1.5 + share(i / STEPS) * deep) / long;
            let away = if far { 1. + away } else { -away };
            let at = [0, 1].map(|i| (area.start[i] + way[i] * t + out[i] * away).floor());
            if at[0] < 0. || at[1] < 0. || at[0] >= size.0 as f32 || at[1] >= size.1 as f32 {
                continue;
            }
            let middle = at.map(|v| v + 0.5);
            if area.holds(middle) || hidden.iter().any(|other| other.holds(middle)) {
                continue;
            }
            let first = (at[1] as usize * size.0 as usize + at[0] as usize) * 4;
            let alpha = f32::from(bytes[first + 3]) / 255.;
            for (sum, value) in sum.iter_mut().zip(&bytes[first..first + 3]) {
                *sum += f32::from(*value) * alpha + 255. * (1. - alpha);
            }
            seen += 1.;
        }
        (seen > 0.).then(|| sum.map(|v| v / seen))
    };
    let side = |side: usize, count: u32| -> Vec<Option<[f32; 3]>> {
        let middle = |i: u32| (i as f32 + 0.5) / count as f32;
        (0..count).map(|i| beside(middle(i), side)).collect()
    };
    let sides = [
        side(0, columns),
        side(1, columns),
        side(2, rows),
        side(3, rows),
    ];
    let around: Vec<[f32; 3]> = sides.iter().flatten().flatten().copied().collect();

    let mut squares = Vec::with_capacity(columns as usize * rows as usize * 4);
    for row in 0..rows {
        for column in 0..columns {
            let near = [
                (sides[0][column as usize], row),
                (sides[1][column as usize], rows - 1 - row),
                (sides[2][row as usize], column),
                (sides[3][row as usize], columns - 1 - column),
            ];
            let (mut color, mut sum) = ([0f32; 3], 0f32);
            let mut mix = |with: [f32; 3], weight: f32| {
                for (value, with) in color.iter_mut().zip(with) {
                    *value += with * weight;
                }
                sum += weight;
            };
            for (beside, away) in near {
                if let Some(beside) = beside {
                    mix(beside, 1. / (away as f32 + 1.));
                }
            }
            if let Some(last) = around.len().checked_sub(1) {
                // One from anywhere around it, or the squares would only be a soft gradient.
                let pick = (chance(column, row, 1) * last as f32).round() as usize;
                mix(around[pick], 0.25);
            } else {
                mix([128.; 3], 1.);
            }
            let shade = (chance(column, row, 2) - 0.5) * 52.;
            for value in color {
                // Away from black and white, where a shade could not be seen.
                let value = value / sum * 0.84 + 128. * 0.16 + shade;
                squares.push(value.round().clamp(0., 255.) as u8);
            }
            squares.push(255);
        }
    }
    Pixels {
        size: (columns, rows),
        bytes: squares,
    }
}

/// From 0 to 1, and always the same for one square.
fn chance(column: u32, row: u32, kind: u32) -> f32 {
    let mut n = column.wrapping_mul(0x9e37_79b1)
        ^ row.wrapping_mul(0x85eb_ca77)
        ^ kind.wrapping_mul(0xc2b2_ae3d);
    n = (n ^ (n >> 15)).wrapping_mul(0x2c1b_3c6d);
    n = (n ^ (n >> 12)).wrapping_mul(0x297a_2d39);
    (n ^ (n >> 15)) as f32 / u32::MAX as f32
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
        mark.draw(&mut p, 1., &[]);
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
            mark.draw(&mut p, 0.01, &[]);
        }
        assert_eq!(p.bytes[3], 255);
    }

    /// A photo of many colors, with other ones where `other` says so.
    fn colorful(size: (u32, u32), other: impl Fn(Point) -> bool) -> Pixels {
        let mut p = white(size);
        for (i, pixel) in p.bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i as u32 % size.0, i as u32 / size.0);
            let color = [(x * 5) as u8, (y * 7) as u8, (x * y) as u8, 255];
            *pixel = if other([x as f32 + 0.5, y as f32 + 0.5]) {
                [!color[0], !color[1], !color[2], 255]
            } else {
                color
            };
        }
        p
    }

    #[test]
    fn the_mosaic_tells_nothing_about_what_it_hides() {
        // The second one has corners in an order that crosses itself.
        for corners in [
            [[0.5, 0.1], [0.9, 0.5], [0.5, 0.9], [0.1, 0.5]],
            [[0.5, 0.1], [0.5, 0.9], [0.9, 0.5], [0.1, 0.5]],
            [[0.2, 0.3], [0.6, 0.3], [0.6, 0.5], [0.2, 0.5]],
            [[0., 0.], [1., 0.], [1., 1.], [0., 1.]],
        ] {
            let area = Area::new(&corners, (100, 100), REACH);
            let mut plain = colorful((100, 100), |_| false);
            let mut other = colorful((100, 100), |p| area.holds(p));
            assert_ne!(plain.bytes, other.bytes);
            for p in [&mut plain, &mut other] {
                Mark::Cover(corners).draw(p, 1., &[corners]);
            }
            assert!(plain.bytes == other.bytes, "{corners:?}");
        }
    }

    #[test]
    fn a_mosaic_does_not_show_what_the_one_next_to_it_hides() {
        let left = [[0.1, 0.2], [0.5, 0.2], [0.5, 0.8], [0.1, 0.8]];
        let right = [[0.52, 0.2], [0.9, 0.2], [0.9, 0.8], [0.52, 0.8]];
        let areas = [left, right].map(|c| Area::new(&c, (100, 100), REACH));
        let mut plain = colorful((100, 100), |_| false);
        let mut other = colorful((100, 100), |p| areas.iter().any(|a| a.holds(p)));
        for p in [&mut plain, &mut other] {
            let marks = [Mark::Cover(left), Mark::Cover(right)];
            for mark in &marks {
                mark.draw(p, 1., &covers(&marks));
            }
        }
        assert!(plain.bytes == other.bytes);
    }

    #[test]
    fn a_mosaic_has_squares_in_the_colors_around_it() {
        let corners = [[0.2, 0.2], [0.8, 0.2], [0.8, 0.8], [0.2, 0.8]];
        let mut p = white((360, 240));
        for pixel in p.bytes.as_chunks_mut::<4>().0 {
            *pixel = [200, 90, 40, 255];
        }
        let squares = mosaic(p.size, &p.bytes, &corners, REACH, &[corners]);
        assert!(
            squares.size.0 >= 20 && squares.size.1 >= 15,
            "{:?}",
            squares.size
        );
        let mut shades = squares.bytes.as_chunks::<4>().0.to_vec();
        assert!(
            shades
                .iter()
                .all(|c| c[0] > c[1] && c[1] > c[2] && c[3] == 255)
        );
        shades.sort_unstable();
        shades.dedup();
        assert!(shades.len() > 20, "they differ");
        // The smaller copy on the screen has the same squares as the saved photo.
        let small = Pixels {
            size: (90, 60),
            bytes: [200, 90, 40, 255].repeat(90 * 60),
        };
        let shown = mosaic(small.size, &small.bytes, &corners, reach(0.25), &[corners]);
        assert_eq!(shown.size, squares.size);
        assert!(shown.bytes == squares.bytes);
    }

    #[test]
    fn smoothing_keeps_both_ends() {
        let line = [[0., 0.], [0.5, 1.], [1., 0.]];
        let soft = smooth(&line);
        assert_eq!((soft[0], soft[soft.len() - 1]), (line[0], line[2]));
        assert!(soft.iter().all(|p| p[1] < 0.9), "the tip is round");
    }
}
