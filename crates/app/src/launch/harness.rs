//! Scripted runs behind `--smoke-test`, `--smoke-resize`, `--smoke-library` and
//! `--bench-grid`. CI relies on their exit codes.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use albumen_core_api::viewer::is_video;
use slint::{ComponentHandle, LogicalSize, RenderingState, Timer, TimerMode};

use crate::controllers::grid::{ControllerMetrics, GridController};
use crate::launch::cli::CliOptions;
use crate::launch::{DEFAULT_WINDOW_HEIGHT_PX, DEFAULT_WINDOW_WIDTH_PX};
use crate::{AppWindow, ViewerState};

mod media;
mod motion;
mod navigation;
mod zoom;

const SMOKE_TEST_HOLD: Duration = Duration::from_millis(200);
const SMOKE_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const BENCH_SETTLE: Duration = Duration::from_millis(500);
const BENCH_IDLE: Duration = Duration::from_secs(2);

type Grid = Rc<RefCell<GridController>>;

fn quit() {
    let _ = slint::quit_event_loop();
}

/// Frames counted by the rendering notifier during each benchmark phase.
#[derive(Default)]
struct FrameLog {
    first: Cell<Option<Instant>>,
    phase: Cell<BenchPhase>,
    scroll: RefCell<Vec<Instant>>,
    settle: Cell<u64>,
    idle: Cell<u64>,
    /// What the benchmark does after each frame, for as long as it moves anything.
    script: RefCell<Option<Rc<dyn Fn()>>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum BenchPhase {
    #[default]
    Waiting,
    Scrolling,
    Settling,
    Idle,
}

impl FrameLog {
    fn record(&self) {
        let now = Instant::now();
        if self.first.get().is_none() {
            self.first.set(Some(now));
        }
        match self.phase.get() {
            BenchPhase::Waiting => {}
            BenchPhase::Scrolling => self.scroll.borrow_mut().push(now),
            BenchPhase::Settling => self.settle.set(self.settle.get() + 1),
            BenchPhase::Idle => self.idle.set(self.idle.get() + 1),
        }
        // Not right here, because the window is still being drawn.
        if let Some(script) = self.script.borrow().clone() {
            Timer::single_shot(Duration::ZERO, move || script());
        }
    }
}

/// A scripted run in progress. Timers stop when this is dropped.
pub(crate) struct Harness {
    started: Instant,
    frames: Rc<FrameLog>,
    notifier_supported: bool,
    resize_passed: Rc<Cell<bool>>,
    smoke_video: bool,
    _smoke: Option<Timer>,
    _bench: Option<BenchDriver>,
    motion: Option<motion::MotionBench>,
}

/// Grid counters read before shutdown clears them.
pub(crate) struct GridStats {
    metrics: ControllerMetrics,
    items: usize,
    first_viewport: Option<Instant>,
}

impl GridStats {
    pub(crate) fn capture(grid: &Grid) -> Self {
        let grid = grid.borrow();
        Self {
            metrics: grid.metrics_snapshot(),
            items: grid.item_count(),
            first_viewport: grid.first_viewport_instant(),
        }
    }
}

impl Harness {
    /// Starts whatever `opts` asks for. A normal launch starts nothing.
    pub(crate) fn start(opts: &CliOptions, ui: &AppWindow, grid: &Grid, started: Instant) -> Self {
        let frames = Rc::new(FrameLog::default());
        let log = frames.clone();
        let bench = opts.bench_grid || opts.bench_motion;
        let motion_log = opts.bench_motion.then(motion::MotionBench::log);
        let motion_frames = motion_log.clone();
        let notifier_supported = (bench || cfg!(windows))
            && ui
                .window()
                .set_rendering_notifier(move |state, _api| {
                    #[cfg(windows)]
                    if matches!(state, RenderingState::RenderingSetup) {
                        albumen_core_api::viewer::observe_texture_limit();
                    }
                    if bench && matches!(state, RenderingState::AfterRendering) {
                        log.record();
                        if let Some(motion) = &motion_frames {
                            motion.record();
                        }
                    }
                })
                .is_ok();
        let resize_passed = Rc::new(Cell::new(!opts.smoke_resize));
        let smoke_video = opts.smoke_test && opts.open_file.as_deref().is_some_and(is_video);
        let smoke = if opts.smoke_resize {
            Some(start_resize_check(ui, resize_passed.clone()))
        } else if opts.smoke_test
            && opts.open_file.is_some()
            && std::env::var_os("ALBUMEN_TEST_MEDIA").is_some()
        {
            Some(media::exercise(ui, smoke_video, resize_passed.clone()))
        } else if smoke_video {
            let ui = ui.as_weak();
            Some(quit_when(started, move || {
                ui.upgrade().is_none_or(|ui| {
                    ui.global::<ViewerState>().get_failed() || video_is_playing(&ui)
                })
            }))
        } else if opts.smoke_test
            && opts.open_file.is_some()
            && let Some(folder) = std::env::var_os("ALBUMEN_TEST_ZOOM")
        {
            Some(zoom::check_zoom(ui, folder.into(), resize_passed.clone()))
        } else if opts.smoke_library
            && let Some(out) = std::env::var_os("ALBUMEN_TEST_NAVIGATION")
        {
            Some(navigation::exercise(
                ui,
                grid.clone(),
                out.into(),
                resize_passed.clone(),
            ))
        } else if opts.smoke_library {
            let grid = grid.clone();
            Some(quit_when(started, move || {
                grid.borrow().metrics_snapshot().thumbnails_uploaded > 0
            }))
        } else if opts.smoke_test {
            let timer = Timer::default();
            timer.start(TimerMode::SingleShot, SMOKE_TEST_HOLD, quit);
            Some(timer)
        } else {
            None
        };
        let bench = opts
            .bench_grid
            .then(|| BenchDriver::start(ui, grid.clone(), frames.clone(), notifier_supported));
        let motion = motion_log.map(|log| motion::MotionBench::start(ui, grid.clone(), log));
        Self {
            started,
            frames,
            notifier_supported,
            resize_passed,
            smoke_video,
            _smoke: smoke,
            _bench: bench,
            motion,
        }
    }

    /// Prints the results and turns a failed check into a failing exit code.
    pub(crate) fn finish(
        self,
        opts: &CliOptions,
        ui: &AppWindow,
        renderer: &str,
        stats: &GridStats,
    ) -> ExitCode {
        if !self.resize_passed.get() {
            eprintln!("albumen: window or media check did not reach its expected state");
            return ExitCode::FAILURE;
        }
        let uploaded = stats.metrics.thumbnails_uploaded;
        if opts.smoke_test {
            if self.smoke_video
                && (ui.global::<ViewerState>().get_failed() || !video_is_playing(ui))
            {
                eprintln!("albumen: video playback did not deliver a frame and advance");
                return ExitCode::FAILURE;
            }
            if opts.smoke_library && (stats.items == 0 || uploaded == 0) {
                eprintln!("albumen: no indexed photo rendered within the smoke test interval");
                return ExitCode::FAILURE;
            }
            eprintln!(
                "albumen {} smoke test: ok (renderer={renderer}, items={}, uploaded={uploaded})",
                albumen_core_api::VERSION,
                stats.items,
            );
        }
        if opts.bench_grid {
            self.report_bench(opts, renderer, stats);
        }
        if let Some(motion) = &self.motion {
            motion.report(renderer);
        }
        ExitCode::SUCCESS
    }

    fn report_bench(&self, opts: &CliOptions, renderer: &str, stats: &GridStats) {
        let deltas = frame_deltas_ms(&self.frames.scroll.borrow());
        let total: f64 = deltas.iter().sum();
        let avg_fps = if total > 0.0 {
            deltas.len() as f64 * 1000.0 / total
        } else {
            0.0
        };
        let first_render = self.frames.first.get();
        let cold_source = if first_render.is_some() {
            "after_render"
        } else {
            "sync_viewport"
        };
        let cold_ms = first_render.or(stats.first_viewport).map_or(-1.0, |t| {
            t.saturating_duration_since(self.started).as_secs_f64() * 1000.0
        });
        let grid = &stats.metrics;
        eprintln!(
            "albumen {} bench-grid: renderer={renderer} items={} notifier={} cold_src={cold_source} cold_viewport_ms={cold_ms:.1} \
             scroll_frames={} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} avg_fps={avg_fps:.1} \
             uploaded={} max_batch={} core_stale_dropped={} ui_stale_dropped={} \
             slots={} header_slots={} cache_len={} cache_mib={:.2} settle_frames={} idle_frames_2s={}",
            albumen_core_api::VERSION,
            opts.items,
            self.notifier_supported,
            deltas.len(),
            percentile(&deltas, 50.0),
            percentile(&deltas, 95.0),
            percentile(&deltas, 99.0),
            grid.thumbnails_uploaded,
            grid.max_upload_batch,
            grid.core_stale_dropped,
            grid.stale_ui_dropped,
            grid.slot_count,
            grid.header_slot_count,
            grid.cache_len,
            grid.cache_used_bytes as f64 / (1024.0 * 1024.0),
            self.frames.settle.get(),
            self.frames.idle.get(),
        );
    }
}

fn video_is_playing(ui: &AppWindow) -> bool {
    ui.global::<ViewerState>().get_has_image() && ui.global::<ViewerState>().get_progress() > 0.
}

/// Ends the event loop once `done` holds or the smoke test runs out of time.
fn quit_when(started: Instant, done: impl Fn() -> bool + 'static) -> Timer {
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, POLL_INTERVAL, move || {
        if done() || started.elapsed() >= SMOKE_TIMEOUT {
            quit();
        }
    });
    timer
}

// Drive only the disposable application window. Give native resize and DPI
// messages time to settle without blocking the Slint event loop.
fn start_resize_check(ui: &AppWindow, passed: Rc<Cell<bool>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut stage = 0;
    let mut ticks = 0;
    timer.start(TimerMode::Repeated, POLL_INTERVAL, move || {
        let Some(ui) = weak.upgrade() else { return };
        let window = ui.window();
        let (width, height) = match stage {
            0 => (
                DEFAULT_WINDOW_WIDTH_PX as f32,
                DEFAULT_WINDOW_HEIGHT_PX as f32,
            ),
            1 => (800., 500.),
            2 => (480., 340.),
            3 | 5 | 7 => (ui.get_layout_width(), ui.get_layout_height()),
            _ => (480., 340.),
        };
        let pane = if width >= 1008. {
            248.
        } else if width >= 641. {
            48.
        } else {
            0.
        };
        let ready = window.is_maximized() == matches!(stage, 3 | 5 | 7)
            && (ui.get_layout_width() - width).abs() <= 1.
            && (ui.get_layout_height() - height).abs() <= 1.
            && ui.get_sidebar_width() == pane;
        #[cfg(windows)]
        let ready = ready && crate::chrome::viewport_matches_client(&ui);
        ticks += 1;
        if !ready {
            if ticks >= 30 {
                eprintln!(
                    "albumen: resize check {stage} timed out at {}x{}, navigation {} instead of {pane}, maximized {}",
                    ui.get_layout_width(),
                    ui.get_layout_height(),
                    ui.get_sidebar_width(),
                    window.is_maximized()
                );
                quit();
            }
            return;
        }
        ticks = 0;
        stage += 1;
        match stage {
            1 => window.set_size(LogicalSize::new(800., 500.)),
            2 => window.set_size(LogicalSize::new(480., 340.)),
            3 | 5 | 7 => window.set_maximized(true),
            4 | 6 | 8 => window.set_maximized(false),
            _ => {
                passed.set(true);
                quit();
            }
        }
    });
    timer
}

/// Scrolls, scrubs, lets the grid settle, then counts frames while idle. Each step follows the
/// frame before it, so the display sets the pace and not a timer.
struct BenchDriver {
    _script: Rc<Timer>,
    _phase_timer: Rc<Timer>,
}

impl BenchDriver {
    /// Pixels per second. A display with more frames shows the same movement in smaller steps.
    const SCROLL_SPEED: f64 = 5_625.0;
    const SCROLLS_FOR: Duration = Duration::from_millis(3_200);
    const SCRUB_TARGETS: [f64; 16] = [
        0.0, 0.25, 0.5, 0.75, 1.0, 0.15, 0.85, 0.35, 0.65, 0.05, 0.95, 0.4, 0.6, 0.2, 0.8, 0.0,
    ];
    /// Without a frame for this long, it goes on anyway. The window may be covered.
    const PATIENCE: Duration = Duration::from_millis(100);
    /// The software renderer does not report its frames.
    const UNTOLD: Duration = Duration::from_millis(16);

    fn start(ui: &AppWindow, grid: Grid, frames: Rc<FrameLog>, is_told: bool) -> Self {
        let script = Rc::new(Timer::default());
        let script_handle = Rc::downgrade(&script);
        let phase_timer = Rc::new(Timer::default());
        let settle_timer = phase_timer.clone();
        let window = ui.as_weak();
        let log = frames.clone();
        let last = Cell::new(None::<Instant>);
        let scrolled = Cell::new(Duration::ZERO);
        let scrubbed = Cell::new(None::<usize>);
        let step = Rc::new(move || {
            let Some(script) = script_handle.upgrade().filter(|script| script.running()) else {
                return;
            };
            let Ok(mut ctrl) = grid.try_borrow_mut() else {
                return;
            };
            if is_told {
                script.restart();
            }
            // Also if nothing changed, because the next step waits for a frame.
            if let Some(ui) = window.upgrade() {
                ui.window().request_redraw();
            }
            let now = Instant::now();
            let time = last.replace(Some(now)).map_or(Self::UNTOLD, |last| {
                now.duration_since(last).min(Duration::from_millis(50))
            });
            if scrolled.get() < Self::SCROLLS_FOR {
                scrolled.set(scrolled.get() + time);
                log.phase.set(BenchPhase::Scrolling);
                ctrl.on_scroll_by(Self::SCROLL_SPEED * time.as_secs_f64());
                return;
            }
            let Some(target) = scrubbed.get() else {
                scrubbed.set(Some(0));
                log.phase.set(BenchPhase::Waiting);
                ctrl.on_scrub_state_changed(true);
                return;
            };
            scrubbed.set(Some(target + 1));
            if let Some(&ratio) = Self::SCRUB_TARGETS.get(target) {
                ctrl.on_scrub_to(ratio, &grid);
            } else {
                // Stop first, or this timer would show up in the idle measurement.
                script.stop();
                log.script.take();
                ctrl.on_scrub_state_changed(false);
                measure_idle(&settle_timer, log.clone());
            }
        });
        let on_time = step.clone();
        script.start(
            TimerMode::Repeated,
            if is_told {
                Self::PATIENCE
            } else {
                Self::UNTOLD
            },
            move || on_time(),
        );
        if is_told {
            frames.script.replace(Some(step));
        }
        Self {
            _script: script,
            _phase_timer: phase_timer,
        }
    }
}

/// Lets the scrollbar fade and the last tiles upload before counting idle frames.
fn measure_idle(timer: &Rc<Timer>, frames: Rc<FrameLog>) {
    frames.phase.set(BenchPhase::Settling);
    let next = Rc::downgrade(timer);
    timer.start(TimerMode::SingleShot, BENCH_SETTLE, move || {
        frames.phase.set(BenchPhase::Idle);
        if let Some(timer) = next.upgrade() {
            timer.start(TimerMode::SingleShot, BENCH_IDLE, quit);
        }
    });
}

fn frame_deltas_ms(timestamps: &[Instant]) -> Vec<f64> {
    let mut deltas = Vec::with_capacity(timestamps.len().saturating_sub(1));
    for pair in timestamps.windows(2) {
        deltas.push(pair[1].saturating_duration_since(pair[0]).as_secs_f64() * 1000.0);
    }
    deltas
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_delta_and_percentile_math() {
        let base = Instant::now();
        let ts = [
            base,
            base + Duration::from_millis(10),
            base + Duration::from_millis(25),
            base + Duration::from_millis(45),
        ];
        let d = frame_deltas_ms(&ts);
        assert_eq!(d.len(), 3);
        assert!((d[0] - 10.0).abs() < 0.01);
        assert!((d[1] - 15.0).abs() < 0.01);
        assert!((d[2] - 20.0).abs() < 0.01);
        assert_eq!(percentile(&[], 95.0), 0.0);
        assert!((percentile(&d, 50.0) - 15.0).abs() < 0.01);
        assert!((percentile(&d, 100.0) - 20.0).abs() < 0.01);
    }
}
