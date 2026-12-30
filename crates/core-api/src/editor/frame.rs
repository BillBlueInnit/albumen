//! The part of a photo that is kept: quarter turns, an angle and a rectangle.
//!
//! Nothing here touches pixels. A frame can be changed as often as the user likes, and the
//! photo is sampled once, when it is saved. Lengths are pixels of the original. The origin is
//! the middle of the photo, `x` points right and `y` down on the screen. The rectangle is
//! always upright, the photo turns behind it.
#![forbid(unsafe_code)]

/// What the pointer holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grip {
    /// -1 for the left edge, 1 for the right one, 0 for neither.
    pub x: i8,
    /// -1 for the upper edge, 1 for the lower one, 0 for neither.
    pub y: i8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub center: [f64; 2],
    pub size: [f64; 2],
}

impl Rect {
    fn scaled(self, by: f64) -> Self {
        Self {
            center: self.center.map(|v| v * by),
            size: self.size.map(|v| v * by),
        }
    }

    fn corners(self) -> [[f64; 2]; 4] {
        [[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]].map(|[x, y]| {
            [
                self.center[0] + x * self.size[0],
                self.center[1] + y * self.size[1],
            ]
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    photo: [f64; 2],
    /// Quarter turns to the right, 0 to 3.
    turns: u8,
    /// Degrees to the right on top of them, -45 to 45.
    angle: f64,
    /// What the user chose. `rect` is as much of it as the photo can fill at this angle, so
    /// going back to a smaller angle brings the rest back.
    wish: Rect,
}

/// How little of a side can be kept.
const LEAST: f64 = 0.03;

fn turned([x, y]: [f64; 2], degrees: f64) -> [f64; 2] {
    let (sin, cos) = degrees.to_radians().sin_cos();
    [x * cos - y * sin, x * sin + y * cos]
}

impl Frame {
    pub fn whole((width, height): (u32, u32)) -> Self {
        let photo = [f64::from(width), f64::from(height)];
        Self {
            photo,
            turns: 0,
            angle: 0.,
            wish: Rect {
                center: [0., 0.],
                size: photo,
            },
        }
    }

    pub const fn turns(&self) -> u8 {
        self.turns
    }

    pub const fn angle(&self) -> f64 {
        self.angle
    }

    /// Size of the photo after the quarter turns.
    fn sides(&self) -> [f64; 2] {
        let [w, h] = self.photo;
        if self.turns % 2 == 1 { [h, w] } else { [w, h] }
    }

    /// How often the photo would have to be larger to reach every corner of `rect`.
    fn missing(&self, rect: Rect) -> f64 {
        let [w, h] = self.sides();
        rect.corners().into_iter().fold(0., |most: f64, corner| {
            let [x, y] = turned(corner, -self.angle);
            most.max(x.abs() * 2. / w).max(y.abs() * 2. / h)
        })
    }

    /// The upright rectangle that is kept. It never reaches beyond the photo.
    pub fn rect(&self) -> Rect {
        let missing = self.missing(self.wish);
        if missing > 1. {
            self.wish.scaled(1. / missing)
        } else {
            self.wish
        }
    }

    /// Size of the result in whole pixels, before it is made larger or smaller.
    pub fn size(&self) -> (u32, u32) {
        let [w, h] = self.rect().size.map(|v| v.round().max(1.) as u32);
        (w, h)
    }

    pub fn turn(&mut self, clockwise: bool) {
        let mut wish = self.rect();
        // A choice that was cut down by the angle stays as it is.
        if self.missing(self.wish) > 1. {
            wish = self.wish;
        }
        let by = if clockwise { 90. } else { -90. };
        self.turns = (self.turns + if clockwise { 1 } else { 3 }) % 4;
        let [x, y] = turned(wish.center, by);
        self.wish = Rect {
            // Halves are exact in binary, so four turns lead back to the same place.
            center: [(x * 2.).round() / 2., (y * 2.).round() / 2.],
            size: [wish.size[1], wish.size[0]],
        };
    }

    pub fn straighten(&mut self, degrees: f64) {
        if degrees.is_finite() {
            self.angle = degrees.clamp(-45., 45.);
        }
    }

    /// Moves the held edges of `start`, the rectangle at the beginning of the drag, by `delta`.
    /// Without an edge, the photo moves behind the rectangle.
    pub fn pull(&mut self, start: Rect, grip: Grip, delta: [f64; 2]) {
        if !delta.iter().all(|v| v.is_finite()) {
            return;
        }
        let sides = self.sides();
        let mut rect = start;
        // One direction after the other, so the rectangle slides along the edge of the photo
        // instead of getting stuck there.
        for axis in [0, 1] {
            let held = f64::from([grip.x, grip.y][axis]);
            let mut target = rect;
            if grip == (Grip { x: 0, y: 0 }) {
                target.center[axis] = start.center[axis] - delta[axis];
            } else if held != 0. {
                let least = (sides[axis] * LEAST).max(1.).min(start.size[axis]);
                let size = (start.size[axis] + held * delta[axis]).max(least);
                target.size[axis] = size;
                target.center[axis] = start.center[axis] + held * (size - start.size[axis]) / 2.;
            }
            rect = self.furthest(rect, target);
        }
        self.wish = rect;
    }

    /// Goes from `from`, which lies on the photo, as far towards `to` as the photo reaches.
    fn furthest(&self, from: Rect, to: Rect) -> Rect {
        let between = |t: f64| {
            let mix =
                |a: [f64; 2], b: [f64; 2]| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            Rect {
                center: mix(from.center, to.center),
                size: mix(from.size, to.size),
            }
        };
        let fits = |rect| self.missing(rect) <= 1. + 1e-9;
        if fits(to) {
            return to;
        }
        let (mut low, mut high) = (0., 1.);
        for _ in 0..40 {
            let middle = (low + high) / 2.;
            if fits(between(middle)) {
                low = middle;
            } else {
                high = middle;
            }
        }
        between(low)
    }

    /// From the middle of the photo as it is seen to pixels of the original file.
    pub(super) fn photo_at(&self, point: [f64; 2]) -> [f64; 2] {
        let [mut x, mut y] = turned(point, -self.angle);
        for _ in 0..self.turns {
            (x, y) = (y, -x);
        }
        [x + self.photo[0] / 2., y + self.photo[1] / 2.]
    }

    /// A place in the result, from 0 to 1 in both directions, as a place on the original photo.
    pub fn place(&self, [x, y]: [f32; 2]) -> [f32; 2] {
        let rect = self.rect();
        let at = [
            rect.center[0] + (f64::from(x) - 0.5) * rect.size[0],
            rect.center[1] + (f64::from(y) - 0.5) * rect.size[1],
        ];
        let [px, py] = self.photo_at(at);
        [(px / self.photo[0]) as f32, (py / self.photo[1]) as f32]
    }

    /// The same frame on a smaller or larger copy of the photo.
    pub(super) fn on(&self, (width, height): (u32, u32)) -> Self {
        let photo = [f64::from(width), f64::from(height)];
        let by = photo[0].max(photo[1]) / self.photo[0].max(self.photo[1]);
        Self {
            photo,
            wish: self.wish.scaled(by),
            ..*self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inside(frame: &Frame) {
        assert!(frame.missing(frame.rect()) <= 1. + 1e-6, "{frame:?}");
    }

    #[test]
    fn four_turns_lead_back_and_a_turn_swaps_the_sides() {
        let mut frame = Frame::whole((301, 200));
        let first = frame;
        frame.turn(true);
        assert_eq!(frame.size(), (200, 301));
        // The upper left corner of the result was the lower left one of the photo.
        assert_eq!(frame.place([0., 0.]), [0., 1.]);
        frame.turn(false);
        assert_eq!(frame, first);
        for _ in 0..4 {
            frame.turn(true);
        }
        assert_eq!(frame, first);
    }

    #[test]
    fn every_angle_fills_the_frame_and_going_back_restores_it() {
        let mut frame = Frame::whole((4000, 3000));
        for angle in [-45., -10., 0.1, 7., 45.] {
            frame.straighten(angle);
            inside(&frame);
            let (w, h) = frame.size();
            assert!(w < 4000 && h < 3000 && w > 1500, "{angle}: {w} x {h}");
        }
        frame.straighten(0.);
        assert_eq!(frame.size(), (4000, 3000));
        frame.straighten(f64::NAN);
        assert_eq!(frame.angle(), 0.);
    }

    #[test]
    fn edges_stop_at_the_photo_and_keep_a_least_size() {
        let mut frame = Frame::whole((1000, 800));
        let start = frame.rect();
        frame.pull(start, Grip { x: 1, y: 1 }, [500., 300.]);
        assert_eq!(frame.size(), (1000, 800));
        frame.pull(start, Grip { x: -1, y: 0 }, [250., 999.]);
        assert_eq!(frame.size(), (750, 800));
        assert_eq!(frame.rect().center, [125., 0.]);
        frame.pull(start, Grip { x: 1, y: 1 }, [-5000., -5000.]);
        assert_eq!(frame.size(), (30, 24));
        inside(&frame);
        for angle in [-31., 12., 45.] {
            frame = Frame::whole((1000, 800));
            frame.straighten(angle);
            for (x, y) in [(1, 1), (-1, 1), (0, -1), (1, 0), (0, 0)] {
                for delta in [[400., -90.], [-400., 300.], [30., 900.]] {
                    let start = frame.rect();
                    frame.pull(start, Grip { x, y }, delta);
                    inside(&frame);
                }
            }
        }
    }

    #[test]
    fn the_photo_moves_with_the_pointer() {
        let mut frame = Frame::whole((1000, 800));
        frame.pull(frame.rect(), Grip { x: 1, y: 0 }, [-400., 0.]);
        let held = frame.place([0.5, 0.5]);
        frame.pull(frame.rect(), Grip { x: 0, y: 0 }, [-100., 0.]);
        assert_eq!(frame.size(), (600, 800));
        let now = frame.place([0.5, 0.5]);
        assert!((now[0] - held[0] - 0.1).abs() < 1e-6, "{held:?} {now:?}");
        // It stops at its own edge.
        frame.pull(frame.rect(), Grip { x: 0, y: 0 }, [-9000., 0.]);
        assert!((frame.place([1., 0.])[0] - 1.).abs() < 1e-6);
    }

    #[test]
    fn places_follow_the_angle() {
        let mut frame = Frame::whole((1000, 1000));
        frame.straighten(45.);
        let [x, y] = frame.place([0.5, 0.]);
        // Up on the screen is up and left on a photo that is turned to the right.
        assert!(x < 0.5 && y < 0.5 && (x - y).abs() < 1e-5, "{x} {y}");
    }
}
