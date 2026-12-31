//! Translate scroll deltas to single steps. No timer can keep paging after input stops.
#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use albumen_core_api::pointer::ScrollSource;

/// What Slint reports for one notch of a wheel.
const NOTCH: f32 = 60.;

#[derive(Default)]
pub(crate) struct Gestures {
    last: Option<Instant>,
    speed: f32,
    distance: f32,
    /// How far they had gone when they turned back. The photo stays below them, but this does
    /// not have to be made up for before the other way counts.
    carried: f32,
    stepped: Option<Instant>,
    pinch: Option<Instant>,
    precise: Option<Instant>,
    /// Parts of a notch of the wheel, over the small pictures.
    turned: f32,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Input {
    Ignore,
    Page(i32),
    Zoom(f32, bool),
}

/// What fingers that leave the touchpad set off.
#[derive(Debug, PartialEq)]
pub(crate) enum Release {
    Stay,
    /// A short flick: the next photo.
    Step(i32),
    /// Photos per second to start with. They fly past and slow down.
    Fling(f32),
}

impl Gestures {
    pub(crate) const PAUSE: Duration = Duration::from_millis(160);
    /// How far fingers go for the next photo when they are slow.
    const STEP: f32 = 96.;
    /// How much of that the photo follows them.
    const FOLLOWS: f32 = 0.4;

    pub(crate) fn pinched(&mut self, now: Instant) {
        *self = Self {
            pinch: Some(now),
            ..Self::default()
        };
    }

    /// How far a flick goes. Slow fingers look at one photo after the other and set nothing
    /// off. From there, twice the speed goes more than twice as far.
    pub(crate) fn release(&self, now: Instant) -> Release {
        // Pixels per second at which photos begin to fly, and what it takes for one more.
        const FLIES: f32 = 450.;
        const PER_PHOTO: f32 = 650.;
        const MOST: f32 = 45.;
        // The strip loses 3.4 % of its speed in 16 ms, so it goes this many seconds' worth.
        const LASTS: f32 = 0.47;
        let is_moving = self
            .last
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(60));
        if !is_moving {
            return Release::Stay;
        }
        let sign = self.speed.signum();
        let speed = self.speed.abs();
        let photos = ((speed - FLIES).max(0.) / PER_PHOTO).powf(1.4).min(MOST);
        if photos >= 1. {
            Release::Fling(sign * photos / LASTS)
        } else if speed > 250. && self.stepped.is_none() && self.distance.abs() > 14. {
            Release::Step(sign as i32)
        } else {
            Release::Stay
        }
    }

    /// There is no photo in the direction that [`Self::input`] has just returned. The photo stays
    /// pulled as far as it is. Counted as a step, it would jerk back again and again while the
    /// fingers go on.
    pub(crate) fn refused(&mut self, by: i32) {
        if self.last.is_some() {
            self.distance += by as f32 * Self::STEP;
        }
    }

    /// The fingers have left. What they did for the next photo is forgotten.
    pub(crate) fn lifted(&mut self) {
        self.last = None;
        self.distance = 0.;
        self.carried = 0.;
        self.speed = 0.;
    }

    /// How far the photo has moved with the fingers, so that a swipe is felt from the start.
    pub(crate) fn offset(&self) -> f32 {
        if self.last.is_some() {
            -(self.distance + self.carried) * Self::FOLLOWS
        } else {
            0.
        }
    }

    pub(crate) fn input(
        &mut self,
        x: f32,
        y: f32,
        control: bool,
        source: ScrollSource,
        now: Instant,
    ) -> Input {
        if !x.is_finite() || !y.is_finite() {
            return Input::Ignore;
        }
        let is_whole = y != 0. && (y / NOTCH).fract() == 0.;
        if control && y != 0. {
            self.pinched(now);
            let turns_wheel =
                source == ScrollSource::Wheel || (source == ScrollSource::Unknown && is_whole);
            return if turns_wheel {
                Input::Zoom(1.15_f32.powf((y / NOTCH).clamp(-3., 3.)), true)
            } else {
                // Windows delivers a pinch as the wheel with Ctrl. Twice the size is about two
                // thirds of a notch. It follows the fingers, so nothing is animated.
                Input::Zoom((y / NOTCH).clamp(-0.7, 0.7).exp(), false)
            };
        }
        let recent =
            |last: Option<Instant>| last.is_some_and(|t| now.duration_since(t) < Self::PAUSE);
        if recent(self.pinch) {
            return Input::Ignore;
        }
        let is_across = x != 0. && x.abs() > y.abs() * 1.35;
        match source {
            ScrollSource::Wheel if y.abs() >= x.abs() => {
                return Input::Zoom(1.15_f32.powf((y / NOTCH).clamp(-3., 3.)), true);
            }
            ScrollSource::Wheel => return self.tilted(-x),
            // A swipe that has begun goes on, although a hand moves in a curve.
            ScrollSource::Touchpad if x != 0. && (is_across || recent(self.last)) => {
                return self.horizontal(-x, now);
            }
            ScrollSource::Touchpad => return Input::Ignore,
            ScrollSource::Unknown => {}
        }
        if is_across {
            self.precise = Some(now);
            return self.horizontal(-x, now);
        }
        // Without knowing more, a whole notch is a wheel. Ignore continuous vertical scrolling
        // and its tail, including diagonal noise.
        if x != 0. || !is_whole {
            self.precise = Some(now);
            return Input::Ignore;
        }
        if recent(self.precise) {
            return Input::Ignore;
        }
        Input::Zoom(1.15_f32.powf(y.signum()), true)
    }

    /// Over the small pictures, a notch goes to the next one. A fine wheel reports parts.
    pub(crate) fn turned(&mut self, y: f32) -> i32 {
        if self.turned * y < 0. {
            self.turned = 0.;
        }
        self.turned += y;
        if self.turned.abs() < NOTCH * 0.99 {
            return 0;
        }
        self.turned = 0.;
        if y > 0. { -1 } else { 1 }
    }

    /// A wheel that can be pushed to the side turns one photo per notch.
    fn tilted(&mut self, dx: f32) -> Input {
        if self.distance * dx < 0. {
            self.distance = 0.;
        }
        self.distance += dx;
        if self.distance.abs() < NOTCH {
            return Input::Ignore;
        }
        self.distance = 0.;
        Input::Page(if dx > 0. { 1 } else { -1 })
    }

    fn horizontal(&mut self, dx: f32, now: Instant) -> Input {
        let elapsed = self.last.replace(now).map(|last| now.duration_since(last));
        let is_new = elapsed.is_none_or(|dt| dt >= Self::PAUSE);
        let first = is_new || self.speed * dx < 0.;
        if first {
            self.carried = if is_new {
                0.
            } else {
                self.carried + self.distance
            };
            self.distance = 0.;
            self.speed = 0.;
            self.stepped = None;
        }
        let dt = elapsed.map_or(0.016, |dt| dt.as_secs_f32().clamp(0.004, 0.05));
        // Smooth over about 50 ms. Slow swipes need 96 px. At speed the
        // distance falls to 40 px and throughput is capped at 16 photos/s.
        self.speed += (dx / dt - self.speed) * (1. - (-dt / 0.05).exp());
        let t = ((self.speed.abs() - 300.) / 1300.).clamp(0., 1.);
        let gain = if first {
            1.
        } else {
            1. + 1.4 * t * t * (3. - 2. * t)
        };
        self.distance = (self.distance + dx * gain).clamp(-144., 144.);
        if self.distance.abs() < Self::STEP
            || self
                .stepped
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(62))
        {
            return Input::Ignore;
        }
        self.stepped = Some(now);
        self.carried = 0.;
        self.distance -= dx.signum() * Self::STEP;
        Input::Page(if dx > 0. { 1 } else { -1 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_scroll_is_quiet_and_pinch_owns_the_gesture() {
        let mut g = Gestures::default();
        let start = Instant::now();
        for dy in [0.25, 2., -1., 10., 60.] {
            assert_eq!(
                g.input(0., dy, false, ScrollSource::Unknown, start),
                Input::Ignore
            );
        }
        assert!(
            matches!(g.input(0., 4., true, ScrollSource::Unknown, start), Input::Zoom(f, false) if f > 1.05 && f < 1.09)
        );
        assert_eq!(
            g.input(0., -60., false, ScrollSource::Unknown, start),
            Input::Ignore
        );
        assert_eq!(
            g.input(120., 0., false, ScrollSource::Unknown, start),
            Input::Ignore
        );
        let later = start + Duration::from_millis(250);
        assert_eq!(
            g.input(0., 60., false, ScrollSource::Unknown, later),
            Input::Zoom(1.15, true)
        );
    }

    #[test]
    fn horizontal_swipes_accelerate_and_reverse_without_a_tail() {
        let steps = |ms| {
            let mut g = Gestures::default();
            let start = Instant::now();
            (0..48_u64)
                .filter(|i| {
                    matches!(
                        g.input(
                            -10.,
                            0.5,
                            false,
                            ScrollSource::Unknown,
                            start + Duration::from_millis(ms * i)
                        ),
                        Input::Page(1)
                    )
                })
                .count()
        };
        assert_eq!(steps(50), 5);
        assert!(steps(10) > steps(50));
        let mut g = Gestures::default();
        let now = Instant::now();
        assert_eq!(
            g.input(-70., 0., false, ScrollSource::Unknown, now),
            Input::Ignore
        );
        assert_eq!(
            g.input(20., 0., false, ScrollSource::Unknown, now),
            Input::Ignore
        );
        assert_eq!(
            g.input(100., 0., false, ScrollSource::Unknown, now),
            Input::Page(-1)
        );
        assert_eq!(
            g.input(-100., 0., false, ScrollSource::Unknown, now),
            Input::Page(1)
        );
    }

    #[test]
    fn a_known_wheel_zooms_with_every_step_and_known_fingers_never_do() {
        let now = Instant::now();
        let zoom = |y: f32| Gestures::default().input(0., y, false, ScrollSource::Wheel, now);
        assert_eq!(zoom(60.), Input::Zoom(1.15, true));
        // Mice with a fine wheel send parts of a notch.
        assert!(matches!(zoom(7.5), Input::Zoom(f, true) if f > 1.01 && f < 1.03));
        for y in [60., -60., 120., 7.5] {
            let input = Gestures::default().input(0., y, false, ScrollSource::Touchpad, now);
            assert_eq!(input, Input::Ignore, "{y}");
        }
        let mut fine = Gestures::default();
        let steps: Vec<_> = (0..16).map(|_| fine.turned(-7.5)).collect();
        assert_eq!(steps.iter().sum::<i32>(), 2, "eight parts are a notch");
        assert_eq!(fine.turned(60.), -1);
        let mut tilt = Gestures::default();
        let side = |tilt: &mut Gestures| tilt.input(-30., 0., false, ScrollSource::Wheel, now);
        assert_eq!(side(&mut tilt), Input::Ignore);
        assert_eq!(side(&mut tilt), Input::Page(1));
    }

    #[test]
    fn a_pinch_follows_the_fingers_and_ctrl_with_a_wheel_goes_in_steps() {
        let now = Instant::now();
        let mut fingers = Gestures::default();
        let mut size = 1.;
        for _ in 0..10 {
            let input = fingers.input(0., 4.2, true, ScrollSource::Touchpad, now);
            let Input::Zoom(factor, false) = input else {
                panic!("{input:?}");
            };
            size *= factor;
        }
        assert!((size - 2.).abs() < 0.05, "{size}");
        let wheel = Gestures::default().input(0., 60., true, ScrollSource::Wheel, now);
        assert_eq!(wheel, Input::Zoom(1.15, true));
    }

    #[test]
    fn the_photo_follows_a_swipe_in_a_curve_and_lets_go() {
        let start = Instant::now();
        let mut g = Gestures::default();
        assert_eq!(g.offset(), 0.);
        let mut swipe = |x, y, ms| {
            let now = start + Duration::from_millis(ms);
            let input = g.input(x, y, false, ScrollSource::Touchpad, now);
            (input, g.offset())
        };
        let (input, offset) = swipe(-20., 2., 0);
        assert_eq!(
            (input, offset),
            (Input::Ignore, -8.),
            "to the left, like the fingers"
        );
        // Mostly downwards now, and still the same swipe.
        let (_, further) = swipe(-10., 14., 16);
        assert!(further < offset);
        g.lifted();
        assert_eq!(g.offset(), 0.);
        // By itself, the same movement is none.
        let input = g.input(-10., 14., false, ScrollSource::Touchpad, start);
        assert_eq!((input, g.offset()), (Input::Ignore, 0.));
    }

    #[test]
    fn a_swipe_past_the_last_photo_holds_still_until_it_turns_back() {
        let start = Instant::now();
        let mut g = Gestures::default();
        let mut swipe = |x, step: u64, has_next: bool| {
            let now = start + Duration::from_millis(16 * step);
            let input = g.input(x, 0., false, ScrollSource::Touchpad, now);
            if let Input::Page(by) = input
                && !has_next
            {
                g.refused(by);
            }
            (input, g.offset())
        };
        let mut pulled = 0_f32;
        for step in 0..60 {
            let (_, offset) = swipe(-12., step, false);
            assert!(offset <= pulled, "it jerks back: {pulled} -> {offset}");
            pulled = offset;
        }
        // Back over the way that the photo has moved, and then the photo before comes.
        let turned = (60..90).map(|step| swipe(12., step, true).0);
        let pages: Vec<_> = turned.filter(|input| *input != Input::Ignore).collect();
        assert_eq!(pages.first(), Some(&Input::Page(-1)), "{pages:?}");
    }

    #[test]
    fn a_flick_flies_as_far_as_it_is_fast_and_slow_fingers_set_nothing_off() {
        let start = Instant::now();
        // Fingers that move at one speed for a while and leave.
        let release = |pixels_per_second: f32, for_ms: u64, wait: u64| {
            let mut g = Gestures::default();
            let mut at = 0;
            while at <= for_ms {
                let now = start + Duration::from_millis(at);
                g.input(
                    -pixels_per_second * 0.008,
                    0.,
                    false,
                    ScrollSource::Touchpad,
                    now,
                );
                at += 8;
            }
            g.release(start + Duration::from_millis(at - 8 + wait))
        };
        assert_eq!(release(150., 400, 8), Release::Stay);
        assert_eq!(release(600., 72, 8), Release::Step(1), "short and quick");
        assert_eq!(release(600., 400, 8), Release::Stay, "it went on already");
        let rate = |speed| match release(speed, 240, 8) {
            Release::Fling(rate) => rate,
            other => panic!("{speed}: {other:?}"),
        };
        let photos = |speed: f32| rate(speed) * 0.47;
        assert!((1. ..2.).contains(&photos(1300.)));
        assert!(photos(2600.) > 3. * photos(1300.), "twice as fast");
        assert!(photos(20_000.) <= 45.);
        assert_eq!(
            release(3000., 240, 90),
            Release::Stay,
            "stopped before leaving"
        );
        assert_eq!(Gestures::default().release(start), Release::Stay);
        let mut back = Gestures::default();
        for i in 0..30 {
            let now = start + Duration::from_millis(i * 8);
            back.input(24., 0., false, ScrollSource::Touchpad, now);
        }
        let release = back.release(start + Duration::from_millis(240));
        assert!(matches!(release, Release::Fling(rate) if rate < 0.));
    }
}
