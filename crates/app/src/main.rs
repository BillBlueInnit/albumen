//! Albumen desktop app entry point (M0 Gate 1: Slint 100k Virtualized Grid).
//!
//! Keep `--smoke-test`: CI runs it to prove the app starts, initializes the
//! renderer (or software fallback), binds 100,000 synthetic items, and exits 0.
#![deny(unsafe_code)]

mod format;
mod grid_controller;
mod grid_layout;
mod thumb_cache;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::process::{Command, ExitCode};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use albumen_core_api::{CoreEvent, CoreHandle, SyntheticConfig};
use slint::{ComponentHandle, RenderingState, SetRenderingNotifierError, Timer, TimerMode};

use crate::format::UiLocale;
use crate::grid_controller::GridController;

#[allow(
    unsafe_code,
    unreachable_pub,
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::todo,
    reason = "Slint 1.19 generated code (ItemTreeVTable_static! emits #[allow(unsafe_code)])"
)]
mod slint_ui {
    slint::include_modules!();
}

use slint_ui::*;

const MAX_CLI_ITEMS: usize = 10_000_000;
const MAX_BRIDGE_QUEUE_LEN: usize = 64;
const MAX_DRAIN_PER_TICK: usize = 16;
const SMOKE_TEST_HOLD_MS: u64 = 200;
const BENCH_SETTLE_MS: u64 = 500;

thread_local! {
    static ACTIVE_CONTROLLER: RefCell<Option<Rc<RefCell<GridController>>>> = const { RefCell::new(None) };
}

fn with_controller<F: FnOnce(&mut GridController)>(f: F) {
    ACTIVE_CONTROLLER.with(|slot| {
        if let Ok(guard) = slot.try_borrow()
            && let Some(rc) = guard.as_ref()
            && let Ok(mut ctrl) = rc.try_borrow_mut()
        {
            f(&mut ctrl);
        }
    });
}

/// Coalesced event bridge ensuring at most ONE `invoke_from_event_loop` wakeup
/// is queued on the Slint STA loop at a time, while dropping stale events before
/// touching the UI thread (`PERF-02`).
#[derive(Debug)]
struct BridgeQueue {
    scheduled: AtomicBool,
    min_generation: Arc<AtomicU64>,
    queue: Mutex<VecDeque<CoreEvent>>,
}

impl BridgeQueue {
    fn new(min_generation: Arc<AtomicU64>) -> Self {
        Self {
            scheduled: AtomicBool::new(false),
            min_generation,
            queue: Mutex::new(VecDeque::with_capacity(MAX_BRIDGE_QUEUE_LEN)),
        }
    }

    fn event_generation(ev: &CoreEvent) -> u64 {
        match ev {
            CoreEvent::ThumbnailReady(px) => px.generation,
            CoreEvent::ThumbnailFailed { generation, .. } => *generation,
        }
    }

    fn push_and_maybe_schedule(self: &Arc<Self>, ev: CoreEvent) -> bool {
        let min_gen = self.min_generation.load(Ordering::Acquire);
        if Self::event_generation(&ev) < min_gen {
            return true;
        }
        if let Ok(mut q) = self.queue.lock() {
            q.retain(|item| Self::event_generation(item) >= min_gen);
            while q.len() >= MAX_BRIDGE_QUEUE_LEN {
                q.pop_front();
            }
            q.push_back(ev);
        } else {
            return false;
        }

        if self
            .scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let bq = Arc::clone(self);
            if slint::invoke_from_event_loop(move || {
                bq.drain_on_ui_thread();
            })
            .is_err()
            {
                self.scheduled.store(false, Ordering::Release);
                return false;
            }
        }
        true
    }

    fn drain_on_ui_thread(self: &Arc<Self>) {
        let min_gen = self.min_generation.load(Ordering::Acquire);
        let mut batch = Vec::with_capacity(MAX_DRAIN_PER_TICK);
        let has_more = if let Ok(mut q) = self.queue.lock() {
            while batch.len() < MAX_DRAIN_PER_TICK {
                let Some(ev) = q.pop_front() else {
                    break;
                };
                if Self::event_generation(&ev) >= min_gen {
                    batch.push(ev);
                }
            }
            !q.is_empty()
        } else {
            false
        };

        if !batch.is_empty() {
            with_controller(|c| c.apply_events(batch));
        }

        if has_more {
            let bq = Arc::clone(self);
            if slint::invoke_from_event_loop(move || {
                bq.drain_on_ui_thread();
            })
            .is_err()
            {
                self.scheduled.store(false, Ordering::Release);
            }
        } else {
            self.scheduled.store(false, Ordering::Release);
            // Re-check in case an item arrived just before releasing `scheduled`.
            let need_reschedule = self.queue.lock().is_ok_and(|q| !q.is_empty());
            if need_reschedule
                && self
                    .scheduled
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let bq = Arc::clone(self);
                if slint::invoke_from_event_loop(move || {
                    bq.drain_on_ui_thread();
                })
                .is_err()
                {
                    self.scheduled.store(false, Ordering::Release);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendererChoice {
    FemtoVg,
    Software,
}

impl RendererChoice {
    const fn as_str(self) -> &'static str {
        match self {
            Self::FemtoVg => "femtovg",
            Self::Software => "software",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThemePreset {
    Light,
    Dark,
    HighContrast,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    help: bool,
    smoke_test: bool,
    bench_grid: bool,
    renderer: Option<RendererChoice>,
    fallback_attempted: bool,
    items: usize,
    simulate_decode_ms: u16,
    theme: ThemePreset,
    reduced_motion: bool,
    locale: Option<UiLocale>,
    locale_warning: Option<String>,
    raw_args: Vec<String>,
}

impl CliOptions {
    fn parse_from(raw_args: Vec<String>) -> Result<Self, String> {
        let mut opts = Self {
            help: false,
            smoke_test: false,
            bench_grid: false,
            renderer: None,
            fallback_attempted: false,
            items: 100_000,
            simulate_decode_ms: 0,
            theme: ThemePreset::Dark,
            reduced_motion: false,
            locale: None,
            locale_warning: None,
            raw_args: raw_args.clone(),
        };

        let mut i = 0;
        while i < raw_args.len() {
            let arg = raw_args[i].as_str();
            match arg {
                "-h" | "--help" => opts.help = true,
                "--smoke-test" => opts.smoke_test = true,
                "--bench-grid" => opts.bench_grid = true,
                "--fallback-attempted" => opts.fallback_attempted = true,
                "--high-contrast" => opts.theme = ThemePreset::HighContrast,
                "--reduced-motion" => opts.reduced_motion = true,
                "--renderer" => {
                    let val = take_flag_value(&raw_args, &mut i, "--renderer")?;
                    opts.renderer = Some(match val {
                        "femtovg" => RendererChoice::FemtoVg,
                        "software" => RendererChoice::Software,
                        other => return Err(format!("unknown renderer `{other}`")),
                    });
                }
                "--items" => {
                    let val = take_flag_value(&raw_args, &mut i, "--items")?;
                    let parsed = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --items value `{val}`"))?;
                    if parsed > MAX_CLI_ITEMS {
                        return Err(format!(
                            "--items value `{parsed}` exceeds maximum {MAX_CLI_ITEMS}"
                        ));
                    }
                    opts.items = parsed;
                }
                "--simulate-decode-ms" => {
                    let val = take_flag_value(&raw_args, &mut i, "--simulate-decode-ms")?;
                    opts.simulate_decode_ms = val
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --simulate-decode-ms value `{val}`"))?;
                }
                "--theme" => {
                    let val = take_flag_value(&raw_args, &mut i, "--theme")?;
                    opts.theme = match val {
                        "light" => ThemePreset::Light,
                        "dark" => ThemePreset::Dark,
                        "hc" | "high-contrast" => ThemePreset::HighContrast,
                        other => return Err(format!("unknown --theme value `{other}`")),
                    };
                }
                "--locale" => {
                    let val = take_flag_value(&raw_args, &mut i, "--locale")?;
                    let lower = val.trim().to_ascii_lowercase();
                    if !lower.starts_with("en") && !lower.starts_with("zh") {
                        opts.locale_warning = Some(format!(
                            "unrecognized --locale `{val}`; falling back to `en`"
                        ));
                    }
                    opts.locale = Some(UiLocale::from_tag(val));
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            i += 1;
        }
        Ok(opts)
    }

    fn parse() -> Result<Self, String> {
        Self::parse_from(std::env::args().skip(1).collect())
    }
}

fn take_flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    let next = args
        .get(*i + 1)
        .map(String::as_str)
        .filter(|v| !v.starts_with("--"))
        .ok_or_else(|| format!("missing value for {flag}"))?;
    *i += 1;
    Ok(next)
}

fn print_usage() {
    eprintln!(
        "albumen {}\n\
         Usage: albumen [OPTIONS]\n\
         \n\
         Options:\n\
           -h, --help                     Show this help message and exit\n\
               --smoke-test               Open window, render synthetic grid, exit 0\n\
               --bench-grid               Run scripted 100k scroll/scrub/idle benchmark\n\
               --renderer <femtovg|software>  Force Slint renderer backend\n\
               --items <N>                Synthetic item count (max {MAX_CLI_ITEMS})\n\
               --simulate-decode-ms <M>   Synthetic per-thumbnail decode delay (ms)\n\
               --theme <light|dark|hc>    Initial color theme preset\n\
               --high-contrast            Shorthand for --theme hc\n\
               --reduced-motion           Set Metrics.reduced-motion = true\n\
               --locale <en|zh_CN>        Override UI locale",
        albumen_core_api::VERSION
    );
}

fn try_reexec_software_fallback(opts: &CliOptions, reason: &str) -> ExitCode {
    eprintln!("albumen: renderer init failed ({reason}); retrying with --renderer software");
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("albumen: failed to resolve current executable for software fallback");
        return ExitCode::FAILURE;
    };
    let mut cmd = Command::new(exe);
    for arg in &opts.raw_args {
        cmd.arg(arg);
    }
    cmd.arg("--renderer").arg("software");
    cmd.arg("--fallback-attempted");
    match cmd.status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            eprintln!("albumen: software fallback exited with {status}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("albumen: failed to launch software fallback: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let start_instant = Instant::now();
    let opts = match CliOptions::parse() {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("albumen: {msg}");
            return ExitCode::FAILURE;
        }
    };
    if opts.help {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if let Some(warn) = &opts.locale_warning {
        eprintln!("albumen: warning: {warn}");
    }

    let active_renderer = opts.renderer.unwrap_or(RendererChoice::FemtoVg);
    if let Err(err) = slint::BackendSelector::new()
        .renderer_name(active_renderer.as_str().to_string())
        .select()
    {
        if !opts.fallback_attempted && opts.renderer.is_none() {
            return try_reexec_software_fallback(&opts, &err.to_string());
        }
        eprintln!(
            "albumen: failed to select renderer `{}`: {err}",
            active_renderer.as_str()
        );
        return ExitCode::FAILURE;
    }

    let ui = match AppWindow::new() {
        Ok(w) => w,
        Err(err) => {
            if !opts.fallback_attempted && opts.renderer.is_none() {
                return try_reexec_software_fallback(&opts, &err.to_string());
            }
            eprintln!("albumen: failed to create AppWindow: {err}");
            return ExitCode::FAILURE;
        }
    };

    let locale = opts.locale.unwrap_or_else(UiLocale::detect);
    if let Err(err) = slint::select_bundled_translation(locale.translation_id()) {
        eprintln!(
            "albumen: warning: could not select translation `{}`: {err:?}",
            locale.translation_id()
        );
    }

    {
        let theme = ui.global::<Theme>();
        match opts.theme {
            ThemePreset::Light => {
                theme.set_dark(false);
                theme.set_high_contrast(false);
            }
            ThemePreset::Dark => {
                theme.set_dark(true);
                theme.set_high_contrast(false);
            }
            ThemePreset::HighContrast => {
                theme.set_dark(true);
                theme.set_high_contrast(true);
            }
        }
        if opts.reduced_motion {
            ui.global::<Metrics>().set_reduced_motion(true);
        }
    }

    let config = SyntheticConfig {
        item_count: opts.items,
        simulated_decode_ms: opts.simulate_decode_ms,
        ..SyntheticConfig::default()
    };
    let (core, event_rx) = CoreHandle::start_synthetic(config);
    let min_generation = Arc::new(AtomicU64::new(0));
    let bridge_queue = Arc::new(BridgeQueue::new(Arc::clone(&min_generation)));
    let controller = GridController::new(&ui, core, locale, min_generation);

    ACTIVE_CONTROLLER.with(|slot| {
        *slot.borrow_mut() = Some(controller.clone());
    });

    wire_callbacks(&ui, &controller);

    let bq_thread = Arc::clone(&bridge_queue);
    let bridge_handle = thread::Builder::new()
        .name("albumen-event-bridge".to_string())
        .spawn(move || {
            while let Ok(ev) = event_rx.recv() {
                if !bq_thread.push_and_maybe_schedule(ev) {
                    break;
                }
            }
        });

    if let Err(err) = ui.show() {
        ACTIVE_CONTROLLER.with(|slot| {
            if let Some(rc) = slot.borrow_mut().take() {
                rc.borrow_mut().shutdown();
            }
        });
        if let Ok(h) = bridge_handle {
            let _ = h.join();
        }
        if !opts.fallback_attempted && opts.renderer.is_none() {
            return try_reexec_software_fallback(&opts, &err.to_string());
        }
        eprintln!("albumen: window.show() failed: {err}");
        return ExitCode::FAILURE;
    }

    let frame_times: Rc<RefCell<Vec<Instant>>> = Rc::new(RefCell::new(Vec::new()));
    let recording_frames = Rc::new(RefCell::new(false));
    let settle_frame_count = Rc::new(RefCell::new(0_u64));
    let counting_settle_frames = Rc::new(RefCell::new(false));
    let idle_frame_count = Rc::new(RefCell::new(0_u64));
    let counting_idle_frames = Rc::new(RefCell::new(false));
    let first_rendered_instant: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));

    let notifier_supported = if opts.bench_grid {
        let ft = frame_times.clone();
        let rec = recording_frames.clone();
        let settle_c = settle_frame_count.clone();
        let settle_on = counting_settle_frames.clone();
        let idle_c = idle_frame_count.clone();
        let idle_on = counting_idle_frames.clone();
        let first_r = first_rendered_instant.clone();
        match ui.window().set_rendering_notifier(move |state, _api| {
            if matches!(state, RenderingState::AfterRendering) {
                let mut fr = first_r.borrow_mut();
                if fr.is_none() {
                    *fr = Some(Instant::now());
                }
                drop(fr);
                if *rec.borrow() {
                    ft.borrow_mut().push(Instant::now());
                }
                if *settle_on.borrow() {
                    *settle_c.borrow_mut() += 1;
                }
                if *idle_on.borrow() {
                    *idle_c.borrow_mut() += 1;
                }
            }
        }) {
            Ok(()) => true,
            Err(SetRenderingNotifierError::Unsupported) => false,
            Err(_) => false,
        }
    } else {
        false
    };

    let _smoke_timer = if opts.smoke_test {
        let t = Timer::default();
        t.start(
            TimerMode::SingleShot,
            Duration::from_millis(SMOKE_TEST_HOLD_MS),
            || {
                let _ = slint::quit_event_loop();
            },
        );
        Some(t)
    } else {
        None
    };

    let _bench_timer = if opts.bench_grid {
        Some(start_bench_driver(
            controller.clone(),
            recording_frames.clone(),
            counting_settle_frames.clone(),
            counting_idle_frames.clone(),
        ))
    } else {
        None
    };

    let run_res = slint::run_event_loop();

    let stats = controller.borrow().metrics_snapshot();
    let cold_instant = first_rendered_instant
        .borrow()
        .or_else(|| controller.borrow().first_viewport_instant());
    let cold_source = if first_rendered_instant.borrow().is_some() {
        "after_render"
    } else {
        "sync_viewport"
    };
    let cold_vp_ms =
        cold_instant.map(|t| t.saturating_duration_since(start_instant).as_secs_f64() * 1000.0);

    ACTIVE_CONTROLLER.with(|slot| {
        if let Some(rc) = slot.borrow_mut().take() {
            rc.borrow_mut().shutdown();
        }
    });
    if let Ok(h) = bridge_handle {
        let _ = h.join();
    }

    if let Err(err) = run_res {
        eprintln!("albumen: event loop error: {err}");
        return ExitCode::FAILURE;
    }

    if opts.smoke_test {
        eprintln!(
            "albumen {} smoke test: ok (renderer={}, items={}, uploaded={})",
            albumen_core_api::VERSION,
            active_renderer.as_str(),
            opts.items,
            stats.thumbnails_uploaded
        );
    }

    if opts.bench_grid {
        let deltas_ms = compute_frame_deltas_ms(&frame_times.borrow());
        let p50 = percentile(&deltas_ms, 50.0);
        let p95 = percentile(&deltas_ms, 95.0);
        let p99 = percentile(&deltas_ms, 99.0);
        let avg_fps = if deltas_ms.is_empty() {
            0.0
        } else {
            let sum: f64 = deltas_ms.iter().sum();
            if sum > 0.0 {
                (deltas_ms.len() as f64) * 1000.0 / sum
            } else {
                0.0
            }
        };
        let cache_mib = stats.cache_used_bytes as f64 / (1024.0 * 1024.0);
        eprintln!(
            "albumen {} bench-grid: renderer={} items={} notifier={} cold_src={} cold_viewport_ms={:.1} \
             scroll_frames={} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} avg_fps={:.1} \
             uploaded={} max_batch={} core_stale_dropped={} ui_stale_dropped={} \
             slots={} header_slots={} cache_len={} cache_mib={:.2} settle_frames={} idle_frames_2s={}",
            albumen_core_api::VERSION,
            active_renderer.as_str(),
            opts.items,
            notifier_supported,
            cold_source,
            cold_vp_ms.unwrap_or(-1.0),
            deltas_ms.len(),
            p50,
            p95,
            p99,
            avg_fps,
            stats.thumbnails_uploaded,
            stats.max_upload_batch,
            stats.core_stale_dropped,
            stats.stale_ui_dropped,
            stats.slot_count,
            stats.header_slot_count,
            stats.cache_len,
            cache_mib,
            *settle_frame_count.borrow(),
            *idle_frame_count.borrow(),
        );
    }

    ExitCode::SUCCESS
}

fn wire_callbacks(ui: &AppWindow, controller: &Rc<RefCell<GridController>>) {
    {
        let c = controller.clone();
        ui.on_scroll_by(move |delta| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_scroll_by(f64::from(delta));
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_viewport_resized(move |w, h| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_viewport_resized(f64::from(w), f64::from(h));
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_scrub_to(move |ratio| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_scrub_to(f64::from(ratio), &c);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_scrub_state_changed(move |dragging| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_scrub_state_changed(dragging);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_tile_clicked(move |idx, ctrl_mod, shift_mod| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_tile_clicked(idx, ctrl_mod, shift_mod);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_tile_double_clicked(move |idx| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_tile_double_clicked(idx);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_move_focus(move |dx, dy, ctrl_mod, shift_mod| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_move_focus(dx, dy, ctrl_mod, shift_mod);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_page_focus(move |dir, ctrl_mod, shift_mod| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_page_focus(dir, ctrl_mod, shift_mod);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_home_focus(move |ctrl_mod, shift_mod| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_home_focus(ctrl_mod, shift_mod);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_end_focus(move |ctrl_mod, shift_mod| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_end_focus(ctrl_mod, shift_mod);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_activate_focused(move || {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_activate_focused();
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_toggle_select_focused(move || {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_toggle_select_focused();
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_clear_selection(move || {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_clear_selection();
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_zoom_density(move |delta| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_zoom_density(delta);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_dark_mode(move || {
            if let Some(w) = weak.upgrade() {
                let theme = w.global::<Theme>();
                theme.set_dark(!theme.get_dark());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_toggle_high_contrast(move || {
            if let Some(w) = weak.upgrade() {
                let theme = w.global::<Theme>();
                theme.set_high_contrast(!theme.get_high_contrast());
            }
        });
    }
}

struct BenchDriver {
    _step_timer: Rc<Timer>,
    _settle_timer: Rc<RefCell<Option<Timer>>>,
    _exit_timer: Rc<RefCell<Option<Timer>>>,
}

fn start_bench_driver(
    controller: Rc<RefCell<GridController>>,
    recording_frames: Rc<RefCell<bool>>,
    counting_settle_frames: Rc<RefCell<bool>>,
    counting_idle_frames: Rc<RefCell<bool>>,
) -> BenchDriver {
    let step_timer = Rc::new(Timer::default());
    let settle_timer: Rc<RefCell<Option<Timer>>> = Rc::new(RefCell::new(None));
    let exit_timer: Rc<RefCell<Option<Timer>>> = Rc::new(RefCell::new(None));
    let phase = Rc::new(RefCell::new(0_u32));
    let scrub_targets: [f64; 16] = [
        0.0, 0.25, 0.5, 0.75, 1.0, 0.15, 0.85, 0.35, 0.65, 0.05, 0.95, 0.4, 0.6, 0.2, 0.8, 0.0,
    ];

    let c = controller;
    let rec = recording_frames;
    let settle_on = counting_settle_frames;
    let idle_on = counting_idle_frames;
    let settle_t = settle_timer.clone();
    let exit_t = exit_timer.clone();
    let step_t_weak = Rc::downgrade(&step_timer);

    step_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
        let mut p = phase.borrow_mut();
        let step = *p;
        *p += 1;
        drop(p);

        if step == 0 {
            *rec.borrow_mut() = true;
        }
        if step < 200 {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_scroll_by(90.0);
            }
        } else if step == 200 {
            *rec.borrow_mut() = false;
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_scrub_state_changed(true);
            }
        } else if step <= 200 + scrub_targets.len() as u32 {
            let idx = (step - 201) as usize;
            if let Some(&ratio) = scrub_targets.get(idx)
                && let Ok(mut ctrl) = c.try_borrow_mut()
            {
                ctrl.on_scrub_to(ratio, &c);
            }
        } else if step == 201 + scrub_targets.len() as u32 {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_scrub_state_changed(false);
            }
            if let Some(st) = step_t_weak.upgrade() {
                st.stop();
            }
            // Wait 500 ms settle (250 ms scrollbar fade + final tile uploads) before
            // starting the 2 s quiet idle frame count (#96).
            *settle_on.borrow_mut() = true;
            let st_settle = Timer::default();
            let settle_flag = settle_on.clone();
            let idle_flag = idle_on.clone();
            let exit_slot = exit_t.clone();
            st_settle.start(
                TimerMode::SingleShot,
                Duration::from_millis(BENCH_SETTLE_MS),
                move || {
                    *settle_flag.borrow_mut() = false;
                    *idle_flag.borrow_mut() = true;
                    let idle_done_flag = idle_flag.clone();
                    let t_exit = Timer::default();
                    t_exit.start(TimerMode::SingleShot, Duration::from_secs(2), move || {
                        *idle_done_flag.borrow_mut() = false;
                        let _ = slint::quit_event_loop();
                    });
                    *exit_slot.borrow_mut() = Some(t_exit);
                },
            );
            *settle_t.borrow_mut() = Some(st_settle);
        }
    });

    BenchDriver {
        _step_timer: step_timer,
        _settle_timer: settle_timer,
        _exit_timer: exit_timer,
    }
}

fn compute_frame_deltas_ms(timestamps: &[Instant]) -> Vec<f64> {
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

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn cli_parse_valid_flags_and_help() {
        let h = CliOptions::parse_from(args(&["--help"])).unwrap();
        assert!(h.help);

        let opts = CliOptions::parse_from(args(&[
            "--bench-grid",
            "--renderer",
            "software",
            "--items",
            "250",
            "--simulate-decode-ms",
            "4",
            "--theme",
            "hc",
            "--reduced-motion",
            "--locale",
            "zh_CN",
        ]))
        .unwrap();
        assert!(opts.bench_grid);
        assert_eq!(opts.renderer, Some(RendererChoice::Software));
        assert_eq!(opts.items, 250);
        assert_eq!(opts.simulate_decode_ms, 4);
        assert_eq!(opts.theme, ThemePreset::HighContrast);
        assert!(opts.reduced_motion);
        assert_eq!(opts.locale, Some(UiLocale::ZhCn));
        assert!(opts.locale_warning.is_none());
    }

    #[test]
    fn cli_parse_rejects_bad_values_and_warns_unknown_locale() {
        assert!(CliOptions::parse_from(args(&["--renderer", "--items", "10"])).is_err());
        assert!(CliOptions::parse_from(args(&["--items", "99999999"])).is_err());
        assert!(CliOptions::parse_from(args(&["--theme", "neon"])).is_err());
        assert!(CliOptions::parse_from(args(&["--bogus"])).is_err());

        let warn = CliOptions::parse_from(args(&["--locale", "xx-YY"])).unwrap();
        assert!(warn.locale_warning.is_some());
        assert_eq!(warn.locale, Some(UiLocale::En));
    }

    #[test]
    fn frame_delta_and_percentile_math() {
        let base = Instant::now();
        let ts = [
            base,
            base + Duration::from_millis(10),
            base + Duration::from_millis(25),
            base + Duration::from_millis(45),
        ];
        let d = compute_frame_deltas_ms(&ts);
        assert_eq!(d.len(), 3);
        assert!((d[0] - 10.0).abs() < 0.01);
        assert!((d[1] - 15.0).abs() < 0.01);
        assert!((d[2] - 20.0).abs() < 0.01);
        assert_eq!(percentile(&[], 95.0), 0.0);
        assert!((percentile(&d, 50.0) - 15.0).abs() < 0.01);
        assert!((percentile(&d, 100.0) - 20.0).abs() < 0.01);
    }
}
