//! Process startup and shutdown, in the order that keeps cold start fast: forward
//! to a running instance, decode the requested photo, show the window, and only
//! then touch the databases (ADR 0021).
#![forbid(unsafe_code)]

pub(crate) mod cli;
#[cfg(target_os = "linux")]
mod fonts;
mod harness;
pub(crate) mod ipc_client;

use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use albumen_core_api::appearance::ThemeMode;
use albumen_core_api::ipc::SingleInstanceServer;
use albumen_core_api::paths::AppPaths;
use albumen_core_api::settings::load_settings;
use albumen_core_api::viewer::is_video;
use albumen_core_api::{
    CoreHandle, SyntheticConfig, closing, diagnostics, shell_integration, updater,
};
use slint::{CloseRequestResponse, ComponentHandle};

use crate::chrome::{self, AppChrome};
use crate::controllers::grid::GridController;
use crate::controllers::settings::SettingsController;
use crate::controllers::viewer::{SourceRect, ViewerController};
use crate::event_bridge::EventBridge;
use crate::format::UiLocale;
use crate::shell::{self, AppShell, ShellInit, with_shell};
use crate::{AppWindow, Metrics, Theme};
use cli::{CliOptions, RendererChoice, ThemePreset};
use harness::{GridStats, Harness};

pub(crate) const DEFAULT_WINDOW_WIDTH_PX: f64 = 1160.0;
pub(crate) const DEFAULT_WINDOW_HEIGHT_PX: f64 = 760.0;
/// The process is gone at the latest this long after its window.
const CLOSES_WITHIN: Duration = Duration::from_secs(3);
const MIN_WINDOW_SIZE_PX: (f32, f32) = (360.0, 240.0);

pub(crate) fn run() -> ExitCode {
    let started = Instant::now();
    albumen_core_api::return_large_blocks();
    if std::env::args_os().len() > 1 {
        shell_integration::attach_parent_console();
    }
    let opts = match CliOptions::parse() {
        Ok(opts) => opts,
        Err(msg) => {
            eprintln!("albumen: {msg}");
            return ExitCode::FAILURE;
        }
    };
    if opts.help {
        cli::print_usage();
        return ExitCode::SUCCESS;
    }
    if let Some(warning) = &opts.locale_warning {
        eprintln!("albumen: warning: {warning}");
    }
    let paths = match prepare(&opts) {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    // OpenGL on the Macs of our CI mixes up the rows of the window as soon as a photo is shown
    // (ADR 0025). Drawing without it is slower, but known to be right.
    let default = if cfg!(target_os = "macos") {
        RendererChoice::Software
    } else {
        RendererChoice::FemtoVg
    };
    let renderer = opts.renderer.unwrap_or(default).as_str();
    if let Err(err) = slint::BackendSelector::new()
        .renderer_name(renderer.to_owned())
        .select()
    {
        return renderer_failed(
            &opts,
            &format!("failed to select renderer `{renderer}`"),
            &err,
        );
    }
    #[cfg(target_os = "linux")]
    {
        let _ = slint::set_xdg_app_id(albumen_core_api::shell_integration::APP_ID);
        fonts::use_sans_serif();
    }
    let _diagnostics = paths
        .as_ref()
        .filter(|_| opts.is_normal_launch())
        .and_then(|paths| {
            diagnostics::init_diagnostics(&paths.logs_dir(), &paths.crashes_dir(), renderer)
                .inspect_err(|err| eprintln!("albumen: warning: diagnostics init failed: {err}"))
                .ok()
        });
    run_window(&opts, paths, renderer, started)
}

/// Resolves data directories and hands the launch to a running instance if there
/// is one. `Err` carries the exit code when this process has nothing left to do.
fn prepare(opts: &CliOptions) -> Result<Option<AppPaths>, ExitCode> {
    let mut paths = None;
    if opts.is_normal_launch() || opts.smoke_library || opts.bench_motion {
        paths = AppPaths::resolve_from_env(None)
            .inspect_err(|err| eprintln!("albumen: warning: could not resolve app paths: {err}"))
            .ok();
    }
    if opts.smoke_library {
        let portable = paths
            .as_ref()
            .is_some_and(|p| p.is_portable && p.config_path().is_file());
        if !portable || opts.bench_grid || opts.bench_motion || opts.items_explicit {
            eprintln!(
                "albumen: --smoke-library requires a portable fixture with data/config.toml and no synthetic options"
            );
            return Err(ExitCode::FAILURE);
        }
    }
    if !opts.is_normal_launch() {
        return Ok(paths);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Err(err) = updater::cleanup_old_exe(&exe)
    {
        eprintln!("albumen: warning: failed to remove albumen.old: {err}");
    }
    // Forward before opening logs, a window, or SQLite.
    if ipc_client::try_forward_launch(opts.open_file.as_deref()) {
        return Err(ExitCode::SUCCESS);
    }
    // Honor `custom_cache_dir` before logs and crash dumps pick a directory (`arch M-07`).
    if let Some(base) = &paths
        && let Ok(outcome) = load_settings(&base.config_path())
        && let Some(cache) = outcome.settings.custom_cache_dir
        && let Ok(overridden) = AppPaths::resolve_from_env(Some(&cache))
    {
        paths = Some(overridden);
    }
    if let Some(paths) = &paths
        && let Err(err) = paths.ensure_dirs()
    {
        eprintln!("albumen: warning: could not create app directories: {err}");
    }
    Ok(paths)
}

/// Retries with the software renderer unless the user picked one.
fn renderer_failed(opts: &CliOptions, what: &str, err: &slint::PlatformError) -> ExitCode {
    if opts.can_fall_back() {
        return cli::try_reexec_software_fallback(opts, &err.to_string());
    }
    eprintln!("albumen: {what}: {err}");
    ExitCode::FAILURE
}

fn run_window(
    opts: &CliOptions,
    paths: Option<AppPaths>,
    renderer: &'static str,
    started: Instant,
) -> ExitCode {
    // Decode a requested photo first (`< 300 ms` viewer cold start).
    let mut viewer = ViewerController::new(paths.as_ref().map(AppPaths::poison_journal_path));
    viewer.attach_worker(shell::decode_done());
    let startup_photo = opts
        .open_file
        .as_ref()
        .filter(|path| !is_video(path))
        .map(|path| {
            viewer.open_fast(
                path.clone(),
                SourceRect::default(),
                DEFAULT_WINDOW_WIDTH_PX,
                DEFAULT_WINDOW_HEIGHT_PX,
            )
        });

    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(err) => return renderer_failed(opts, "failed to create AppWindow", &err),
    };
    let exe_path = std::env::current_exe().ok();
    let settings = match (&exe_path, &paths) {
        (Some(exe), Some(paths)) => Some(SettingsController::load(exe.clone(), paths.clone())),
        _ => None,
    };
    let locale = apply_locale(opts, &ui, settings.as_ref());
    let chrome = attach_chrome(opts, &ui, settings.as_ref());

    let indexed = opts.uses_library();
    let (core, events) = CoreHandle::start_synthetic(SyntheticConfig {
        item_count: if indexed { 0 } else { opts.items },
        simulated_decode_ms: opts.simulate_decode_ms,
        ..SyntheticConfig::default()
    });
    let min_generation = Arc::new(AtomicU64::new(0));
    let bridge = EventBridge::new(min_generation.clone());
    let grid = GridController::new(&ui, core, locale, min_generation);
    AppShell::install(
        &ui,
        ShellInit {
            grid: grid.clone(),
            bridge: bridge.clone(),
            viewer,
            settings,
            chrome,
            paths: paths.clone(),
            exe_path,
            renderer,
            locale,
        },
    );
    if let Some(result) = startup_photo {
        with_shell(|shell| shell.show_startup_photo(result));
    }
    if opts.is_normal_launch() && paths.is_none() {
        ui.set_status_text(
            locale
                .pick(
                    "The app data folder can’t be determined. Settings and diagnostics are unavailable.",
                    "无法确定应用数据文件夹，设置和诊断导出不可用",
                )
                .into(),
        );
    }
    let event_thread = bridge.forward("albumen-event-bridge", events);
    let join_events = || {
        if let Ok(thread) = event_thread {
            let _ = thread.join();
        }
    };

    if let Err(err) = ui.show() {
        AppShell::close();
        join_events();
        return renderer_failed(opts, "window.show() failed", &err);
    }
    tracing::info!(ms = started.elapsed().as_millis() as u64, "window shown");
    with_shell(|shell| {
        shell.window_shown();
        start_content(opts, shell);
    });
    tracing::info!(ms = started.elapsed().as_millis() as u64, "content started");
    #[cfg(target_os = "macos")]
    follow_finder();
    let ipc = opts.is_normal_launch().then(start_ipc).flatten();
    if opts.is_normal_launch() {
        // Nothing may keep the process longer, not even what still belongs to the window.
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if weak.upgrade().is_some_and(|ui| {
                ui.global::<crate::StorageState>().get_phase() == crate::StoragePhase::Resetting
            }) {
                return CloseRequestResponse::KeepWindowShown;
            }
            closing::exit_within(CLOSES_WITHIN);
            closing::step("window");
            CloseRequestResponse::HideWindow
        });
    }
    let harness = Harness::start(opts, &ui, &grid, started);

    let result = slint::run_event_loop();

    if opts.is_normal_launch() {
        closing::exit_within(CLOSES_WITHIN);
        closing::step("other launches");
    }
    // Stop the IPC server and every worker before a restarted binary can start
    // (`arch C-03`, `arch H-06`).
    let stats = GridStats::capture(&grid);
    // First, so that a launch from now on opens a window of its own.
    if let Some(server) = ipc {
        server.shutdown();
    }
    // A scripted run should show that something hangs instead of hiding it.
    let restart = AppShell::close_within(opts.is_normal_launch().then_some(CLOSES_WITHIN));
    join_events();
    if let Some(exe) = restart
        && let Err(err) = Command::new(exe).spawn()
    {
        eprintln!("albumen: failed to restart after update: {err}");
    }
    if let Err(err) = result {
        eprintln!("albumen: event loop error: {err}");
        return ExitCode::FAILURE;
    }
    harness.finish(opts, &ui, renderer, &stats)
}

/// The Finder does not start the app a second time and does not pass files as arguments.
#[cfg(target_os = "macos")]
fn follow_finder() {
    let _ = albumen_core_api::shell_integration::on_open_files(|files| {
        let _ = slint::invoke_from_event_loop(move || {
            // The viewer goes through the whole folder anyway.
            if let Some(file) = files.into_iter().next() {
                with_shell(|shell| shell.open_path(file));
            }
        });
    });
}

/// Receives files opened by later launches.
fn start_ipc() -> Option<SingleInstanceServer> {
    ipc_client::start_listener(Box::new(|request| {
        let _ = slint::invoke_from_event_loop(move || {
            with_shell(|shell| shell.handle_launch(request));
        });
    }))
    .inspect_err(|err| eprintln!("albumen: warning: single-instance IPC unavailable: {err}"))
    .ok()
}

/// Loads what the window should show now that it is on screen.
fn start_content(opts: &CliOptions, shell: &AppShell) {
    match &opts.open_file {
        Some(path) if is_video(path) => shell.open_path(path.clone()),
        Some(path) => {
            shell.request_metadata(path);
            shell.list_folder(path);
        }
        None => {}
    }
    if opts.uses_library() {
        shell.start_library(opts.is_normal_launch() && opts.open_file.is_none());
    }
    if opts.is_normal_launch() {
        shell.finish_storage_move();
    }
}

fn apply_locale(
    opts: &CliOptions,
    ui: &AppWindow,
    settings: Option<&SettingsController>,
) -> UiLocale {
    let saved = || {
        let tag = settings?.settings().locale.as_deref()?.trim();
        (!tag.is_empty()).then(|| UiLocale::from_tag(tag))
    };
    let locale = opts.locale.or_else(saved).unwrap_or_else(UiLocale::detect);
    chrome::apply_desktop_style(ui, locale);
    chrome::apply_language(ui, locale);
    locale
}

/// Attaches the native frame and applies the theme. Command-line theme options and
/// scripted runs override the desktop and saved settings.
fn attach_chrome(
    opts: &CliOptions,
    ui: &AppWindow,
    settings: Option<&SettingsController>,
) -> std::rc::Rc<AppChrome> {
    let preset = (opts.theme_explicit || !opts.is_normal_launch()).then_some(opts.theme);
    let mode = match (preset, settings) {
        (Some(ThemePreset::Light), _) => ThemeMode::Light,
        (Some(_), _) => ThemeMode::Dark,
        (None, Some(settings)) => shell::theme_mode(settings.settings().theme_mode),
        (None, None) => ThemeMode::FollowSystem,
    };
    let hover = ui.as_weak();
    let chrome = AppChrome::attach(
        ui,
        mode,
        settings.map_or_else(Default::default, |s| s.settings().animations),
        preset.map(|p| p == ThemePreset::HighContrast),
        true,
        Some(MIN_WINDOW_SIZE_PX),
        move |button| {
            if let Some(ui) = hover.upgrade() {
                ui.set_caption_hover(button);
            }
        },
    );
    let theme = ui.global::<Theme>();
    if let Some(preset) = preset {
        theme.set_prefers_dark(preset != ThemePreset::Light);
        theme.set_high_contrast(preset == ThemePreset::HighContrast);
    }
    if opts.reduced_motion {
        ui.global::<Metrics>().set_reduced_motion(true);
    }
    if let Some(settings) = settings {
        theme.set_viewer_background(shell::backdrop_to_slint(
            settings.settings().viewer_background,
        ));
    }
    chrome
}
