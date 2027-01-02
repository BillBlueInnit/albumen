//! Frame times of the animations a person actually sees: opening a photo, turning
//! pages, zooming, the filmstrip, and scrolling the grid.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Timer, TimerMode};

use super::{Grid, quit};
use crate::{AppWindow, GridState, ViewerState};

const STEP: Duration = Duration::from_millis(16);
const PHASE: Duration = Duration::from_millis(900);
const LIMIT_MS: f64 = 16.7;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Open,
    Pages,
    Zoom,
    Strip,
    Bounce,
    Grid,
    Done,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Waiting => "wait",
            Self::Open => "open",
            Self::Pages => "pages",
            Self::Zoom => "zoom",
            Self::Strip => "strip",
            Self::Bounce => "bounce",
            Self::Grid => "grid",
            Self::Done => "done",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Waiting => Self::Open,
            Self::Open => Self::Pages,
            Self::Pages => Self::Zoom,
            Self::Zoom => Self::Strip,
            Self::Strip => Self::Bounce,
            Self::Bounce => Self::Grid,
            Self::Grid | Self::Done => Self::Done,
        }
    }
}

pub(super) struct Log {
    phase: Cell<Phase>,
    since: Cell<Instant>,
    last: Cell<Option<Instant>>,
    samples: RefCell<Vec<(Phase, f64)>>,
}

impl Log {
    pub(super) fn record(&self) {
        let now = Instant::now();
        if let Some(last) = self.last.replace(Some(now)) {
            let ms = now.saturating_duration_since(last).as_secs_f64() * 1000.0;
            self.samples.borrow_mut().push((self.phase.get(), ms));
        }
    }
}

pub(super) struct MotionBench {
    _timer: Timer,
    log: Rc<Log>,
}

impl MotionBench {
    pub(super) fn log() -> Rc<Log> {
        Rc::new(Log {
            phase: Cell::new(Phase::Waiting),
            since: Cell::new(Instant::now()),
            last: Cell::new(None),
            samples: RefCell::new(Vec::new()),
        })
    }

    pub(super) fn start(ui: &AppWindow, grid: Grid, log: Rc<Log>) -> Self {
        let timer = Timer::default();
        let window = ui.as_weak();
        let clock = log.clone();
        let step = Cell::new(0_u32);
        timer.start(TimerMode::Repeated, STEP, move || {
            let Some(ui) = window.upgrade() else {
                quit();
                return;
            };
            let phase = clock.phase.get();
            if phase == Phase::Waiting {
                if grid.borrow().item_count() > 8
                    && grid.borrow().metrics_snapshot().thumbnails_uploaded > 0
                {
                    clock.phase.set(Phase::Open);
                    clock.since.set(Instant::now());
                    ui.global::<GridState>()
                        .invoke_tile_clicked(8, false, false);
                    ui.window().request_redraw();
                }
                return;
            }
            let n = step.get();
            step.set(n + 1);
            match phase {
                Phase::Pages if n % 18 == 1 => ui.global::<ViewerState>().invoke_go(1),
                Phase::Zoom if n % 20 == 1 => {
                    ui.global::<ViewerState>().invoke_zoom_step(n % 40 < 20);
                }
                Phase::Strip if n == 1 => fling(&ui, 16.0),
                Phase::Bounce if n == 1 => {
                    ui.global::<ViewerState>().invoke_go(1);
                }
                Phase::Bounce if n == 8 => fling(&ui, -22.0),
                Phase::Grid if n == 0 => {
                    ui.global::<ViewerState>().invoke_close();
                }
                Phase::Grid if n > 24 => {
                    if let Ok(mut grid) = grid.try_borrow_mut() {
                        grid.on_scroll_by(if n < 40 { 48.0 } else { -48.0 });
                    }
                }
                _ => {}
            }
            // Animations only advance when the window draws. Ask for every picture
            // while a phase is running, so a pause is not counted as a long frame.
            if phase != Phase::Done {
                ui.window().request_redraw();
            }
            if clock.since.get().elapsed() >= PHASE
                && (phase != Phase::Open || ui.global::<ViewerState>().get_has_image() || n > 80)
            {
                let next = phase.next();
                clock.phase.set(next);
                clock.since.set(Instant::now());
                step.set(0);
                if next == Phase::Done {
                    quit();
                }
            }
        });
        Self { _timer: timer, log }
    }

    pub(super) fn report(&self, renderer: &str) {
        eprintln!("albumen bench-motion: renderer={renderer}");
        for phase in [
            Phase::Open,
            Phase::Pages,
            Phase::Zoom,
            Phase::Strip,
            Phase::Bounce,
            Phase::Grid,
        ] {
            let samples: Vec<f64> = self
                .log
                .samples
                .borrow()
                .iter()
                .filter(|(seen, _)| *seen == phase)
                .map(|(_, ms)| *ms)
                .collect();
            let over = samples.iter().filter(|ms| **ms > LIMIT_MS).count();
            let long = samples.iter().filter(|ms| **ms > 33.3).count();
            eprintln!(
                "albumen bench-motion: phase={} frames={} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} max_ms={:.2} over_16_7={} over_33_3={}",
                phase.name(),
                samples.len(),
                percentile(&samples, 50.0),
                percentile(&samples, 95.0),
                percentile(&samples, 99.0),
                samples.iter().copied().fold(0.0, f64::max),
                over,
                long,
            );
        }
    }
}

fn fling(ui: &AppWindow, rate: f32) {
    let state = ui.global::<ViewerState>();
    state.set_fling(rate);
    state.set_fling_count(state.get_fling_count().wrapping_add(1));
}

fn percentile(values: &[f64], pct: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx =
        (((pct / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize).min(sorted.len() - 1);
    sorted[idx]
}
