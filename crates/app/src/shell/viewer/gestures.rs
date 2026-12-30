//! Translate scroll deltas to single steps. No timer can keep paging after input stops.
#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Gestures {
    last: Option<Instant>,
    speed: f32,
    distance: f32,
    stepped: Option<Instant>,
    pinch: Option<Instant>,
    precise: Option<Instant>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Input {
    Ignore,
    Page(i32),
    Zoom(f32, bool),
}

impl Gestures {
    const PAUSE: Duration = Duration::from_millis(160);

    pub(super) fn pinched(&mut self, now: Instant) {
        *self = Self {
            pinch: Some(now),
            ..Self::default()
        };
    }

    pub(super) fn input(&mut self, x: f32, y: f32, control: bool, now: Instant) -> Input {
        if !x.is_finite() || !y.is_finite() {
            return Input::Ignore;
        }
        // Windows also delivers pinch as Ctrl+wheel. Use the amount, never the
        // sign alone. Avoid starting a new zoom animation on every sample.
        if control && y != 0. {
            self.pinched(now);
            return Input::Zoom(1.15_f32.powf((y / 60.).clamp(-2., 2.)), false);
        }
        let recent =
            |last: Option<Instant>| last.is_some_and(|t| now.duration_since(t) < Self::PAUSE);
        if recent(self.pinch) {
            return Input::Ignore;
        }
        if x.abs() > y.abs() * 1.35 && x != 0. {
            self.precise = Some(now);
            return self.horizontal(-x, now);
        }
        // Slint expresses a line-wheel detent as 60 logical pixels. Ignore
        // continuous vertical scrolling and its tail, including diagonal noise.
        if x != 0. || y == 0. || (y / 60.).fract() != 0. {
            self.precise = Some(now);
            return Input::Ignore;
        }
        if recent(self.precise) {
            return Input::Ignore;
        }
        Input::Zoom(1.15_f32.powf(y.signum()), true)
    }

    fn horizontal(&mut self, dx: f32, now: Instant) -> Input {
        let elapsed = self.last.replace(now).map(|last| now.duration_since(last));
        let first = self.speed * dx < 0. || elapsed.is_none_or(|dt| dt >= Self::PAUSE);
        if first {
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
        if self.distance.abs() < 96.
            || self
                .stepped
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(62))
        {
            return Input::Ignore;
        }
        self.stepped = Some(now);
        self.distance -= dx.signum() * 96.;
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
            assert_eq!(g.input(0., dy, false, start), Input::Ignore);
        }
        assert!(
            matches!(g.input(0., 4., true, start), Input::Zoom(f, false) if f > 1. && f < 1.02)
        );
        assert_eq!(g.input(0., -60., false, start), Input::Ignore);
        assert_eq!(g.input(120., 0., false, start), Input::Ignore);
        let later = start + Duration::from_millis(250);
        assert_eq!(g.input(0., 60., false, later), Input::Zoom(1.15, true));
    }

    #[test]
    fn horizontal_swipes_accelerate_and_reverse_without_a_tail() {
        let steps = |ms| {
            let mut g = Gestures::default();
            let start = Instant::now();
            (0..48_u64)
                .filter(|i| {
                    matches!(
                        g.input(-10., 0.5, false, start + Duration::from_millis(ms * i)),
                        Input::Page(1)
                    )
                })
                .count()
        };
        assert_eq!(steps(50), 5);
        assert!(steps(10) > steps(50));
        let mut g = Gestures::default();
        let now = Instant::now();
        assert_eq!(g.input(-70., 0., false, now), Input::Ignore);
        assert_eq!(g.input(20., 0., false, now), Input::Ignore);
        assert_eq!(g.input(100., 0., false, now), Input::Page(-1));
        assert_eq!(g.input(-100., 0., false, now), Input::Page(1));
    }
}
