//! Albumen desktop app entry point (M1 full shell wiring).
//!
//! Keep `--smoke-test`: CI runs it to prove the app starts, initializes the
//! renderer (or software fallback), binds 100,000 synthetic items, and exits 0.
#![deny(unsafe_code)]

mod albums_controller;
mod batch_time_controller;
mod chrome;
mod cloud_ui;
mod dedupe_controller;
mod diag_ui;
mod folders_controller;
mod format;
mod grid_controller;
mod grid_layout;
mod ipc_client;
mod metadata_controller;
mod search_controller;
mod settings_controller;
#[cfg(test)]
mod shell_tests;
mod thumb_cache;
mod video_controller;
mod viewer_controller;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use albumen_core_api::appearance::ThemeMode;
use albumen_core_api::batch_time::TimeShiftItem;
use albumen_core_api::cloud::{CloudHydrationController, HydrationState};
use albumen_core_api::diag_bundle::export_diagnostic_zip;
use albumen_core_api::diagnostics;
use albumen_core_api::library::LibraryQueryHandle;
use albumen_core_api::metadata_api::{
    MetadataFilterMode as ApiMetaFilter, RotationStep, TagLocale,
};
use albumen_core_api::model::{FileId, ImageFormat};
use albumen_core_api::paths::AppPaths;
use albumen_core_api::settings::{
    ThemeModeSetting, UpdateChannel, ViewerBackdropSetting, load_settings,
};
use albumen_core_api::updater;
use albumen_core_api::viewer::is_video;
use albumen_core_api::{CoreEvent, CoreHandle, SelfWriteSuppressor, SyntheticConfig};
use slint::{
    ComponentHandle, Image, ModelRc, RenderingState, SetRenderingNotifierError, SharedString,
    Timer, TimerMode, VecModel,
};

use crate::albums_controller::{AlbumsController, AlbumsWorkerOutcome};
use crate::batch_time_controller::{
    BatchTimeController, TimeShiftEntry, run_apply_time_shift_job, run_undo_time_shift_job,
};
use crate::chrome::{AppChrome, CAPTION_BUTTON_WIDTH_PX, TITLEBAR_HEIGHT_PX, TitleBarClientRect};
use crate::cloud_ui::{HydrationUiPhase, map_hydration_state};
use crate::dedupe_controller::{DedupeController, DedupeTabMode, DedupeWorkerOutcome};
use crate::diag_ui::DiagnosticsController;
use crate::folders_controller::FoldersController;
use crate::format::UiLocale;
use crate::grid_controller::GridController;
use crate::ipc_client::LaunchCommand;
use crate::metadata_controller::{
    ActiveMetaTarget, MetaWorkerOutcome, MetadataController, PendingMetaAction,
};
use crate::search_controller::{SearchController, SearchFilterInputs, SearchWorkerOutcome};
use crate::settings_controller::{SettingsController, SettingsSection, UpdateUiState};
use crate::viewer_controller::{
    NavigateAction, SourceRect, ViewerController, WorkerResult, format_viewer_error,
};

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
const VIEWER_EXIT_CLEAR_MS: u64 = 320;
const VIEWER_NAV_RESET_MS: u64 = 16;
const VIEWER_NAV_OFFSET_PX: f32 = 24.0;
const DEFAULT_WINDOW_WIDTH_PX: f64 = 1080.0;
const DEFAULT_WINDOW_HEIGHT_PX: f64 = 680.0;

thread_local! {
    static ACTIVE_CONTROLLER: RefCell<Option<Rc<RefCell<GridController>>>> = const { RefCell::new(None) };
    static ACTIVE_SHELL: RefCell<Option<Rc<AppShellState>>> = const { RefCell::new(None) };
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

fn with_shell<F: FnOnce(&AppShellState)>(f: F) {
    ACTIVE_SHELL.with(|slot| {
        if let Ok(guard) = slot.try_borrow()
            && let Some(rc) = guard.as_ref()
        {
            f(rc);
        }
    });
}

struct FoldersSnapshot {
    roots: Vec<FolderRootItem>,
    breadcrumbs: Vec<FolderCrumbItem>,
    rows: Vec<FolderRowItem>,
    is_offline: bool,
    status_error: Option<String>,
}

struct SettingsSnapshot {
    section: i32,
    data_dir: String,
    cache_dir: String,
    is_portable: bool,
    read_only: bool,
    config_warning: String,
    theme_mode_index: i32,
    viewer_backdrop_index: i32,
    check_updates_on_startup: bool,
    update_channel_index: i32,
    shell_supported: bool,
    shell_enabled: bool,
    stale_warning: String,
    library_roots: Vec<SharedString>,
    update_checking: bool,
    update_confirm_visible: bool,
    update_ready: bool,
    update_status: String,
    update_version: String,
    update_notes: String,
}

struct DiagSnapshot {
    include_minidump: bool,
    exporting: bool,
    status_text: String,
    status_is_error: bool,
}

struct ViewerUiSnapshot {
    source_rect: SourceRect,
    filename: String,
    position_label: String,
    info_open: bool,
    image_rect: (f32, f32, f32, f32),
    info_summary: String,
}

struct AppShellState {
    bridge: Arc<BridgeQueue>,
    indexing: Cell<bool>,
    reload_pending: Cell<bool>,
    library_bridge: RefCell<Option<JoinHandle<()>>>,
    ui: slint::Weak<AppWindow>,
    grid: Rc<RefCell<GridController>>,
    viewer: RefCell<ViewerController>,
    video: video_controller::VideoController,
    active_viewer_grid_index: Cell<Option<usize>>,
    viewer_clear_timer: RefCell<Option<Timer>>,
    viewer_nav_timer: RefCell<Option<Timer>>,
    folders: RefCell<FoldersController>,
    library: RefCell<Option<LibraryQueryHandle>>,
    settings: RefCell<Option<SettingsController>>,
    chrome: Rc<AppChrome>,
    diag: RefCell<Option<DiagnosticsController>>,
    hydration: RefCell<CloudHydrationController>,
    metadata: RefCell<MetadataController>,
    albums: RefCell<AlbumsController>,
    batch_time: RefCell<BatchTimeController>,
    search: RefCell<SearchController>,
    dedupe: RefCell<DedupeController>,
    library_db_path: Option<PathBuf>,
    backups_dir: Option<PathBuf>,
    bg_tasks: RefCell<Vec<JoinHandle<()>>>,
    restart_after_exit: Cell<bool>,
    exe_path: Option<PathBuf>,
    locale: UiLocale,
}

impl AppShellState {
    fn reload_library(&self) {
        if self.indexing.get() {
            self.reload_pending.set(true);
            return;
        }
        let Some((paths, roots)) = self.settings.borrow().as_ref().map(|ctrl| {
            let paths = ctrl.paths();
            (
                albumen_core_api::EnginePaths::new(paths.data_dir.clone(), paths.cache_dir.clone()),
                ctrl.settings().library_roots.clone(),
            )
        }) else {
            return;
        };
        let (core, rx) = CoreHandle::start_library(paths, roots);
        self.indexing.set(true);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_indexing(true);
        }
        self.grid.borrow_mut().replace_library(core);
        if let Some(old) = self.library_bridge.borrow_mut().take() {
            let _ = old.join();
        }
        let queue = self.bridge.clone();
        let result = thread::Builder::new()
            .name("albumen-library-bridge".into())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    if !queue.push_and_maybe_schedule(event) {
                        break;
                    }
                }
            });
        match result {
            Ok(handle) => *self.library_bridge.borrow_mut() = Some(handle),
            Err(_) => {
                self.bridge
                    .push_and_maybe_schedule(CoreEvent::LibraryFailed);
            }
        }
    }

    fn library_finished(&self) {
        self.indexing.set(false);
        if self.reload_pending.replace(false) {
            self.reload_library();
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.set_indexing(false);
        let Some(index) = self
            .settings
            .borrow()
            .as_ref()
            .map(|c| c.paths().index_db_path())
        else {
            return;
        };
        if let Ok(lib) = LibraryQueryHandle::open_index(&index) {
            let _ = self.folders.borrow_mut().refresh(&lib);
            *self.library.borrow_mut() = Some(lib);
            self.sync_folders(&ui);
        }
        self.search.borrow_mut().refresh();
        self.sync_search(&ui, false);
        if ui.get_dedupe_open() {
            self.dedupe.borrow_mut().request_scan();
            self.sync_dedupe(&ui);
        }
    }

    fn track_bg_task(&self, handle: JoinHandle<()>) {
        if let Ok(mut tasks) = self.bg_tasks.try_borrow_mut() {
            tasks.retain(|h| !h.is_finished());
            tasks.push(handle);
        }
    }

    fn join_bg_tasks(&self) {
        let handles: Vec<JoinHandle<()>> = self
            .bg_tasks
            .try_borrow_mut()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default();
        for h in handles {
            let _ = h.join();
        }
    }

    /// Refreshes native `WM_NCHITTEST` client areas directly from the exact
    /// spans reported by `AppWindow` (`UX-01` / `arch C-01`).
    fn sync_client_areas(&self, ui: &AppWindow) {
        let is_fs = ui.window().is_fullscreen();
        ui.set_is_fullscreen(is_fs);
        let right_inset = if cfg!(windows) && !is_fs {
            3.0 * CAPTION_BUTTON_WIDTH_PX
        } else {
            0.0
        };
        ui.set_viewer_top_bar_right_inset(right_inset);
        apply_client_area_spans(
            &self.chrome,
            ui.get_titlebar_client_left_x(),
            ui.get_titlebar_client_left_w(),
            ui.get_titlebar_client_right_x(),
            ui.get_titlebar_client_right_w(),
        );
    }

    fn sync_folders(&self, ui: &AppWindow) {
        let snapshot = {
            let Ok(folders) = self.folders.try_borrow() else {
                return;
            };
            let state = folders.state();
            // Store the row index in `volume_id` so full 64-bit `VolumeId` is never truncated (`arch M-06`).
            let roots = state
                .roots
                .iter()
                .enumerate()
                .map(|(idx, r)| FolderRootItem {
                    volume_id: idx.min(i32::MAX as usize) as i32,
                    label: SharedString::from(r.label.as_str()),
                    is_offline: !r.is_online,
                    selected: state.current_volume == Some(r.volume_id),
                })
                .collect();
            let breadcrumbs = state
                .breadcrumbs
                .iter()
                .map(|c| FolderCrumbItem {
                    label: SharedString::from(c.label.as_str()),
                    rel_dir: SharedString::from(c.rel_dir.as_str()),
                })
                .collect();
            let rows = state
                .subdirs
                .iter()
                .map(|f| FolderRowItem {
                    name: SharedString::from(f.name.as_str()),
                    rel_dir: SharedString::from(f.rel_dir.as_str()),
                    file_count: f.direct_file_count.min(i32::MAX as u64) as i32,
                    is_offline: f.is_offline,
                })
                .collect();
            FoldersSnapshot {
                roots,
                breadcrumbs,
                rows,
                is_offline: state.is_offline,
                status_error: state.status_error.clone(),
            }
        };

        ui.set_folder_roots(ModelRc::new(VecModel::from(snapshot.roots)));
        ui.set_folder_breadcrumbs(ModelRc::new(VecModel::from(snapshot.breadcrumbs)));
        ui.set_folder_rows(ModelRc::new(VecModel::from(snapshot.rows)));
        ui.set_folder_root_offline(snapshot.is_offline);
        if let Some(err) = snapshot.status_error {
            ui.set_status_text(SharedString::from(err));
        }
    }

    fn sync_settings(&self, ui: &AppWindow) {
        let snapshot = {
            let Ok(guard) = self.settings.try_borrow() else {
                return;
            };
            let Some(ctrl) = guard.as_ref() else {
                drop(guard);
                ui.set_app_version(SharedString::from(albumen_core_api::VERSION));
                ui.set_shell_integration_supported(cfg!(windows));
                return;
            };

            let s = ctrl.settings();
            let paths = ctrl.paths();
            let shell_status = ctrl.shell_status();
            let stale_warning = shell_status
                .stale_registered_exe
                .as_ref()
                .map(|_| match self.locale {
                    UiLocale::ZhCn => {
                        "检测到旧路径的文件关联，请重新注册以更新到当前位置。".to_string()
                    }
                    UiLocale::En => {
                        "Existing file association points to a moved executable; re-register to update."
                            .to_string()
                    }
                })
                .unwrap_or_default();

            let (
                update_checking,
                update_confirm_visible,
                update_ready,
                update_status,
                update_version,
                update_notes,
            ) = match ctrl.update_state() {
                UpdateUiState::Idle => (
                    false,
                    false,
                    false,
                    String::new(),
                    String::new(),
                    String::new(),
                ),
                UpdateUiState::Checking => (
                    true,
                    false,
                    false,
                    match self.locale {
                        UiLocale::ZhCn => "正在检查更新…".to_string(),
                        UiLocale::En => "Checking for updates…".to_string(),
                    },
                    String::new(),
                    String::new(),
                ),
                UpdateUiState::UpToDate => (
                    false,
                    false,
                    false,
                    match self.locale {
                        UiLocale::ZhCn => "已是最新版本。".to_string(),
                        UiLocale::En => "You are up to date.".to_string(),
                    },
                    String::new(),
                    String::new(),
                ),
                UpdateUiState::ConfirmAvailable {
                    version,
                    release_notes,
                    asset_name,
                    size_bytes,
                } => {
                    let size_mb = *size_bytes as f64 / 1_000_000.0;
                    (
                        false,
                        true,
                        false,
                        format!("{asset_name} ({size_mb:.1} MB)"),
                        format!("v{version}"),
                        release_notes.clone(),
                    )
                }
                UpdateUiState::Downloading { version } => (
                    true,
                    false,
                    false,
                    match self.locale {
                        UiLocale::ZhCn => format!("正在下载并校验 v{version}…"),
                        UiLocale::En => format!("Downloading and verifying v{version}…"),
                    },
                    String::new(),
                    String::new(),
                ),
                UpdateUiState::ReadyToRestart { version } => (
                    false,
                    false,
                    true,
                    match self.locale {
                        UiLocale::ZhCn => format!("v{version} 已准备就绪，重启以完成更新。"),
                        UiLocale::En => {
                            format!("v{version} is staged. Restart to finish updating.")
                        }
                    },
                    String::new(),
                    String::new(),
                ),
                UpdateUiState::Error(msg) => (
                    false,
                    false,
                    false,
                    msg.clone(),
                    String::new(),
                    String::new(),
                ),
            };

            SettingsSnapshot {
                section: section_to_index(ctrl.active_section()),
                data_dir: match self.locale {
                    UiLocale::ZhCn => format!("数据目录  {}", paths.data_dir.display()),
                    UiLocale::En => format!("Data  {}", paths.data_dir.display()),
                },
                cache_dir: match self.locale {
                    UiLocale::ZhCn => format!("缓存目录  {}", paths.cache_dir.display()),
                    UiLocale::En => format!("Cache  {}", paths.cache_dir.display()),
                },
                is_portable: paths.is_portable,
                read_only: ctrl.is_read_only(),
                config_warning: ctrl.status_message().unwrap_or("").to_string(),
                theme_mode_index: theme_setting_to_index(s.theme_mode),
                viewer_backdrop_index: backdrop_setting_to_index(s.viewer_background),
                check_updates_on_startup: s.check_updates_on_startup,
                update_channel_index: update_channel_to_index(s.update_channel),
                shell_supported: shell_status.supported,
                shell_enabled: s.shell_integration_enabled,
                stale_warning,
                library_roots: s
                    .library_roots
                    .iter()
                    .map(|p| SharedString::from(p.to_string_lossy().as_ref()))
                    .collect(),
                update_checking,
                update_confirm_visible,
                update_ready,
                update_status,
                update_version,
                update_notes,
            }
        };

        ui.set_settings_active_section(snapshot.section);
        ui.set_app_version(SharedString::from(albumen_core_api::VERSION));
        ui.set_data_dir_label(SharedString::from(snapshot.data_dir));
        ui.set_cache_dir_label(SharedString::from(snapshot.cache_dir));
        ui.set_is_portable(snapshot.is_portable);
        ui.set_read_only_config(snapshot.read_only);
        ui.set_config_warning_text(SharedString::from(snapshot.config_warning));
        ui.set_theme_mode_index(snapshot.theme_mode_index);
        ui.set_viewer_backdrop_index(snapshot.viewer_backdrop_index);
        ui.set_check_updates_on_startup(snapshot.check_updates_on_startup);
        ui.set_update_channel_index(snapshot.update_channel_index);
        ui.set_shell_integration_supported(snapshot.shell_supported);
        ui.set_shell_integration_enabled(snapshot.shell_enabled);
        ui.set_stale_exe_warning(SharedString::from(snapshot.stale_warning));
        ui.set_library_roots(ModelRc::new(VecModel::from(snapshot.library_roots)));
        ui.set_update_checking(snapshot.update_checking);
        ui.set_update_confirm_visible(snapshot.update_confirm_visible);
        ui.set_update_ready_to_restart(snapshot.update_ready);
        ui.set_update_status_text(SharedString::from(snapshot.update_status));
        ui.set_update_available_version(SharedString::from(snapshot.update_version));
        ui.set_update_release_notes(SharedString::from(snapshot.update_notes));
    }

    fn sync_diag(&self, ui: &AppWindow) {
        let snapshot = {
            let Ok(guard) = self.diag.try_borrow() else {
                return;
            };
            let Some(ctrl) = guard.as_ref() else {
                return;
            };
            let st = ctrl.state();
            DiagSnapshot {
                include_minidump: st.include_minidump,
                exporting: st.exporting,
                status_text: st.status_message.clone(),
                status_is_error: st.status_is_error,
            }
        };

        ui.set_diag_include_minidump(snapshot.include_minidump);
        ui.set_diag_exporting(snapshot.exporting);
        ui.set_diag_status_text(SharedString::from(snapshot.status_text));
        ui.set_diag_status_is_error(snapshot.status_is_error);
    }

    fn sync_hydration(&self, ui: &AppWindow) {
        let vm = {
            let Ok(guard) = self.hydration.try_borrow() else {
                return;
            };
            map_hydration_state(guard.state())
        };
        let phase = match vm.phase {
            HydrationUiPhase::Hidden => HydrationOverlayPhase::Hidden,
            HydrationUiPhase::Confirm => HydrationOverlayPhase::Confirm,
            HydrationUiPhase::Downloading => HydrationOverlayPhase::Downloading,
            HydrationUiPhase::Ready => HydrationOverlayPhase::Ready,
            HydrationUiPhase::Failed => HydrationOverlayPhase::Failed,
            HydrationUiPhase::Cancelled => HydrationOverlayPhase::Cancelled,
        };
        ui.set_hydration_shown(vm.visible);
        ui.set_hydration_phase(phase);
        ui.set_hydration_size_label(SharedString::from(vm.size_label));
        ui.set_hydration_has_progress(vm.has_progress);
        ui.set_hydration_progress_pct(vm.progress_pct);
        ui.set_hydration_error_reason(SharedString::from(vm.error_reason));
    }

    fn cancel_exit_clear_timer(&self) {
        if let Ok(mut slot) = self.viewer_clear_timer.try_borrow_mut()
            && let Some(t) = slot.take()
        {
            t.stop();
        }
    }

    fn trigger_nav_slide(&self, ui: &AppWindow, delta: isize) {
        if ui.global::<Metrics>().get_reduced_motion() || delta == 0 {
            ui.set_viewer_nav_offset_x(0.0);
            return;
        }
        let offset = if delta > 0 {
            VIEWER_NAV_OFFSET_PX
        } else {
            -VIEWER_NAV_OFFSET_PX
        };
        ui.set_viewer_nav_offset_x(offset);

        let weak = ui.as_weak();
        let timer = Timer::default();
        timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(VIEWER_NAV_RESET_MS),
            move || {
                if let Some(w) = weak.upgrade() {
                    w.set_viewer_nav_offset_x(0.0);
                }
            },
        );
        if let Ok(mut slot) = self.viewer_nav_timer.try_borrow_mut() {
            *slot = Some(timer);
        }
    }

    fn open_grid_item_in_viewer(&self, idx: usize) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let content_top = ui.get_content_top();
        let (rect, filename, live, path) = if let Ok(grid) = self.grid.try_borrow() {
            let r = grid.item_screen_rect(idx).map_or_else(
                SourceRect::default,
                |(x, y, width, height)| SourceRect {
                    x: x + ui.get_sidebar_width(),
                    y: y + content_top,
                    width,
                    height,
                },
            );
            (
                r,
                grid.item_filename(idx),
                grid.is_library(),
                grid.local_path(idx),
            )
        } else {
            return;
        };
        let Some(filename) = filename else {
            return;
        };
        if live {
            if let Some(path) = path {
                self.open_path_in_viewer_async(path, rect);
                self.active_viewer_grid_index.set(Some(idx));
            } else {
                ui.set_status_text(
                    match self.locale {
                        UiLocale::ZhCn => "该项目当前无法在本地打开。",
                        UiLocale::En => "This item is unavailable locally.",
                    }
                    .into(),
                );
            }
            return;
        }
        self.cancel_exit_clear_timer();
        self.video.close(&ui);
        self.active_viewer_grid_index.set(Some(idx));
        ui.set_viewer_source_x(rect.x);
        ui.set_viewer_source_y(rect.y);
        ui.set_viewer_source_w(rect.width);
        ui.set_viewer_source_h(rect.height);
        ui.set_viewer_has_image(false);
        ui.set_viewer_image(Image::default());
        ui.set_viewer_filename(SharedString::from(filename));
        ui.set_viewer_position_label(SharedString::default());
        ui.set_viewer_status_message(SharedString::from(match self.locale {
            UiLocale::ZhCn => "合成预览项目（无本地文件）",
            UiLocale::En => "Synthetic preview item (no file on disk)",
        }));
        ui.set_viewer_open(true);
        self.sync_client_areas(&ui);
        if let Ok(mut meta) = self.metadata.try_borrow_mut() {
            meta.clear_target(match self.locale {
                UiLocale::ZhCn => "合成预览项目 — 打开本地照片以编辑元数据。",
                UiLocale::En => "Synthetic preview item — open a local photo to edit metadata.",
            });
        }
        self.sync_metadata(&ui);
    }

    fn sync_metadata(&self, ui: &AppWindow) {
        let snap = {
            let Ok(meta) = self.metadata.try_borrow() else {
                return;
            };
            meta.build_ui_snapshot()
        };
        let sections: Vec<MetadataSectionItem> = snap
            .sections
            .into_iter()
            .map(|s| MetadataSectionItem {
                key: SharedString::from(s.key),
                label: SharedString::from(s.label),
                count: s.count.min(i32::MAX as usize) as i32,
                collapsed: s.collapsed,
            })
            .collect();
        let fields: Vec<MetadataFieldItem> = snap
            .fields
            .into_iter()
            .map(|f| MetadataFieldItem {
                tag_id: SharedString::from(f.tag_id),
                label: SharedString::from(f.label),
                english_name: SharedString::from(f.english_name),
                ifd_path: SharedString::from(f.ifd_path),
                category: SharedString::from(f.category),
                value: SharedString::from(f.value),
                placeholder: SharedString::from(f.placeholder),
                is_read_only: f.is_read_only,
                is_dirty: f.is_dirty,
                validation_error: SharedString::from(f.validation_error),
                is_enum: f.is_enum,
            })
            .collect();
        ui.set_meta_title_label(SharedString::from(snap.title_label));
        ui.set_meta_is_format_read_only(snap.is_format_read_only);
        ui.set_meta_xmp_sidecar_present(snap.xmp_sidecar_present);
        ui.set_meta_write_xmp_sidecar(snap.write_xmp_sidecar);
        ui.set_meta_unsaved_prompt_open(snap.unsaved_prompt_open);
        ui.set_meta_search_query(SharedString::from(snap.search_query));
        ui.set_meta_filter_mode(api_meta_filter_to_slint(snap.filter_mode));
        ui.set_meta_sections(ModelRc::new(VecModel::from(sections)));
        ui.set_meta_fields(ModelRc::new(VecModel::from(fields)));
        ui.set_meta_dirty_count(snap.dirty_count.min(i32::MAX as usize) as i32);
        ui.set_meta_has_validation_errors(snap.has_validation_errors);
        ui.set_meta_saving(snap.saving);
        ui.set_meta_status_message(SharedString::from(snap.status_message));
        ui.set_meta_status_is_error(snap.status_is_error);
    }

    fn sync_albums(&self, ui: &AppWindow) {
        let snap = {
            let Ok(albums) = self.albums.try_borrow() else {
                return;
            };
            albums.build_ui_snapshot()
        };
        let items: Vec<AlbumItem> = snap
            .albums
            .into_iter()
            .map(|a| AlbumItem {
                id: a.id,
                name: SharedString::from(a.name),
                item_count: a.item_count,
                is_favorites: a.is_favorites,
                has_cover: false,
                cover_image: Image::default(),
            })
            .collect();
        let tiles: Vec<AlbumPreviewTile> = snap
            .preview_tiles
            .into_iter()
            .map(|t| AlbumPreviewTile {
                index: t.index,
                has_image: false,
                image: Image::default(),
                label: SharedString::from(t.label),
                selected: t.selected,
            })
            .collect();
        ui.set_album_items(ModelRc::new(VecModel::from(items)));
        ui.set_album_selected_id(snap.selected_album_id);
        ui.set_album_selected_name(SharedString::from(snap.selected_album_name));
        ui.set_album_selected_count(snap.selected_album_count);
        ui.set_album_selected_is_favorites(snap.selected_is_favorites);
        ui.set_album_favorites_count(snap.favorites_count);
        ui.set_album_selected_item_count(snap.selected_item_count);
        ui.set_album_preview_tiles(ModelRc::new(VecModel::from(tiles)));
        ui.set_album_confirm_target_label(SharedString::from(snap.confirm_target_label));
        ui.set_album_status_message(SharedString::from(snap.status_message));
        ui.set_album_status_is_error(snap.status_is_error);
    }

    fn sync_batch_time(&self, ui: &AppWindow) {
        let snap = {
            let Ok(bt) = self.batch_time.try_borrow() else {
                return;
            };
            bt.build_ui_snapshot()
        };
        let rows: Vec<TimeShiftDiffItem> = snap
            .preview_rows
            .into_iter()
            .map(|r| TimeShiftDiffItem {
                file_id: r.file_id,
                item_name: SharedString::from(r.item_name),
                before_time: SharedString::from(r.before_time),
                after_time: SharedString::from(r.after_time),
                destination_badge: SharedString::from(r.destination_badge),
                is_read_only: r.is_read_only,
            })
            .collect();
        ui.set_batch_time_open(snap.is_open);
        ui.set_batch_time_positive(snap.shift_positive);
        ui.set_batch_time_hours(SharedString::from(snap.hours_text));
        ui.set_batch_time_minutes(SharedString::from(snap.minutes_text));
        ui.set_batch_time_reassign_tz(snap.reassign_tz);
        ui.set_batch_time_tz_offset(SharedString::from(snap.tz_offset_text));
        ui.set_batch_time_preview_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_batch_time_validation_error(SharedString::from(snap.validation_error));
        ui.set_batch_time_can_undo(snap.can_undo);
        ui.set_batch_time_applying(snap.applying);
    }

    fn request_metadata_for_path(&self, path: &Path) {
        let format = infer_image_format(path);
        if let Ok(mut meta) = self.metadata.try_borrow_mut() {
            meta.request_load(ActiveMetaTarget {
                path: path.to_path_buf(),
                format,
                content_hash: None,
                is_cloud_placeholder: false,
            });
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_metadata(&ui);
        }
    }

    fn execute_pending_meta_action(&self, action: PendingMetaAction) {
        match action {
            PendingMetaAction::CloseViewer => self.close_viewer_unchecked(),
            PendingMetaAction::NavigateViewer(delta) => self.navigate_viewer_unchecked(delta),
            PendingMetaAction::CloseFullEditor => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_metadata_editor_open(false);
                    self.sync_client_areas(&ui);
                }
            }
        }
    }

    fn handle_metadata_worker_outcome(&self, outcome: MetaWorkerOutcome) {
        let follow = {
            let Ok(mut meta) = self.metadata.try_borrow_mut() else {
                return;
            };
            meta.apply_worker_outcome(outcome)
        };
        if let Some((old_hash, new_hash)) = follow.rekeyed
            && let Ok(mut albums) = self.albums.try_borrow_mut()
        {
            albums.notify_rekeyed(old_hash, new_hash);
            albums.request_refresh();
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_metadata(&ui);
            if follow.rekeyed.is_some() {
                self.sync_albums(&ui);
            }
            if let Some(path) = follow.rotated_path
                && let Ok(mut vc) = self.viewer.try_borrow_mut()
                && vc.current_path() == Some(path.as_path())
            {
                // Preserve zoom/pan without a blank flash after EXIF orientation write.
                let _ = vc.reload_current_image_preserving_view();
            }
        }
        if let Some(action) = follow.continue_pending {
            self.execute_pending_meta_action(action);
        }
    }

    fn handle_albums_worker_outcome(&self, outcome: AlbumsWorkerOutcome) {
        let recycled = {
            let Ok(mut albums) = self.albums.try_borrow_mut() else {
                return;
            };
            albums.apply_worker_outcome(outcome)
        };
        if !recycled.is_empty() {
            self.evict_recycled_paths(&recycled);
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_albums(&ui);
        }
    }

    fn evict_recycled_paths(&self, recycled: &[PathBuf]) {
        if recycled.is_empty() {
            return;
        }
        if self.grid.borrow().is_library() {
            self.reload_library();
        }
        if let Ok(mut search) = self.search.try_borrow_mut() {
            search.evict_paths(recycled);
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_search(&ui, false);
        }
        let removed_current = self
            .viewer
            .try_borrow_mut()
            .ok()
            .is_some_and(|mut vc| vc.evict_paths(recycled));
        if removed_current {
            self.close_viewer_unchecked();
        }
        let cleared_meta = {
            let Ok(mut meta) = self.metadata.try_borrow_mut() else {
                return;
            };
            let matches = meta
                .active_target()
                .is_some_and(|t| recycled.contains(&t.path));
            if matches {
                meta.clear_target(match self.locale {
                    UiLocale::ZhCn => "该照片已移至回收站。",
                    UiLocale::En => "This photo was moved to the Recycle Bin.",
                });
            }
            matches
        };
        if cleared_meta && let Some(ui) = self.ui.upgrade() {
            self.sync_metadata(&ui);
        }
    }

    fn sync_search(&self, ui: &AppWindow, sync_inputs: bool) {
        let snap = {
            let Ok(search) = self.search.try_borrow() else {
                return;
            };
            search.build_ui_snapshot()
        };
        if sync_inputs {
            ui.set_search_query(SharedString::from(snap.inputs.query));
            ui.set_search_date_from(SharedString::from(snap.inputs.date_from));
            ui.set_search_date_to(SharedString::from(snap.inputs.date_to));
            ui.set_search_camera_make(SharedString::from(snap.inputs.camera_make));
            ui.set_search_camera_model(SharedString::from(snap.inputs.camera_model));
            ui.set_search_lens_model(SharedString::from(snap.inputs.lens_model));
            ui.set_search_folder_prefix(SharedString::from(snap.inputs.folder_prefix));
            ui.set_search_min_rating(snap.inputs.min_rating);
            ui.set_search_media_kind_index(snap.inputs.media_kind_index);
            ui.set_search_time_confidence_index(snap.inputs.time_confidence_index);
            ui.set_search_include_offline(snap.inputs.include_offline);
        }
        let results: Vec<SearchResultTile> = snap
            .results
            .into_iter()
            .map(|r| SearchResultTile {
                index: r.index,
                file_id: r.index,
                file_name: SharedString::from(r.file_name),
                folder_label: SharedString::from(r.folder_label),
                date_label: SharedString::from(r.date_label),
                camera_label: SharedString::from(r.camera_label),
                rating: r.rating,
                is_offline: r.is_offline,
                is_cloud: r.is_cloud,
                has_thumb: false,
                thumb: Image::default(),
            })
            .collect();
        ui.set_search_active_filter_count(snap.active_filter_count);
        ui.set_search_total_count(snap.total_count);
        ui.set_search_searching(snap.searching);
        ui.set_search_status_message(SharedString::from(snap.status_message));
        ui.set_search_status_is_error(snap.status_is_error);
        ui.set_search_results(ModelRc::new(VecModel::from(results)));
        ui.set_search_has_more(snap.has_more);
    }

    fn sync_dedupe(&self, ui: &AppWindow) {
        let snap = {
            let Ok(dedupe) = self.dedupe.try_borrow() else {
                return;
            };
            dedupe.build_ui_snapshot()
        };
        let groups: Vec<DedupeGroupItem> = snap
            .groups
            .into_iter()
            .map(|g| {
                let members: Vec<DedupeMemberItem> = g
                    .members
                    .into_iter()
                    .map(|m| DedupeMemberItem {
                        group_index: m.group_index,
                        member_index: m.member_index,
                        file_id: m.member_index,
                        file_name: SharedString::from(m.file_name),
                        folder_label: SharedString::from(m.folder_label),
                        dims_label: SharedString::from(m.dims_label),
                        size_label: SharedString::from(m.size_label),
                        date_label: SharedString::from(m.date_label),
                        distance: m.distance,
                        is_kept: m.is_kept,
                        is_selected: m.is_selected,
                        is_cloud: m.is_cloud,
                        is_offline: m.is_offline,
                        can_recycle: m.can_recycle,
                        has_thumb: false,
                        thumb: Image::default(),
                    })
                    .collect();
                DedupeGroupItem {
                    index: g.index,
                    title: SharedString::from(g.title),
                    summary: SharedString::from(g.summary),
                    reclaimable_label: SharedString::from(g.reclaimable_label),
                    members: ModelRc::new(VecModel::from(members)),
                }
            })
            .collect();
        ui.set_dedupe_mode(match snap.mode {
            DedupeTabMode::Exact => DedupeMode::Exact,
            DedupeTabMode::Similar => DedupeMode::Similar,
        });
        ui.set_dedupe_threshold(snap.threshold);
        ui.set_dedupe_include_offline(snap.include_offline);
        ui.set_dedupe_scanning(snap.scanning);
        ui.set_dedupe_total_groups(snap.total_groups);
        ui.set_dedupe_selected_recycle_count(snap.selected_recycle_count);
        ui.set_dedupe_total_reclaimable_label(SharedString::from(snap.total_reclaimable_label));
        ui.set_dedupe_confirm_target_label(SharedString::from(snap.confirm_target_label));
        ui.set_dedupe_status_message(SharedString::from(snap.status_message));
        ui.set_dedupe_status_is_error(snap.status_is_error);
        ui.set_dedupe_groups(ModelRc::new(VecModel::from(groups)));
    }

    fn handle_search_worker_outcome(&self, outcome: SearchWorkerOutcome) {
        let open_path = {
            let Ok(mut search) = self.search.try_borrow_mut() else {
                return;
            };
            search.apply_worker_outcome(outcome)
        };
        if let Some(ui) = self.ui.upgrade() {
            self.sync_search(&ui, false);
        }
        if let Some(path) = open_path {
            self.open_path_in_viewer_async(path, SourceRect::default());
        }
    }

    fn handle_dedupe_worker_outcome(&self, outcome: DedupeWorkerOutcome) {
        let (preview_path, recycled_paths) = {
            let Ok(mut dedupe) = self.dedupe.try_borrow_mut() else {
                return;
            };
            dedupe.apply_worker_outcome(outcome)
        };
        if !recycled_paths.is_empty() {
            self.evict_recycled_paths(&recycled_paths);
            if let Ok(mut albums) = self.albums.try_borrow_mut() {
                albums.request_refresh();
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_dedupe(&ui);
            if !recycled_paths.is_empty() {
                self.sync_albums(&ui);
            }
        }
        if let Some(path) = preview_path {
            self.open_path_in_viewer_async(path, SourceRect::default());
        }
    }

    fn open_batch_time_for_active(&self) {
        let missing_msg = match self.locale {
            UiLocale::ZhCn => "请先等待照片元数据与哈希加载完成，再调整拍摄时间。",
            UiLocale::En => {
                "Wait for photo metadata and hash to finish loading before shifting time."
            }
        };
        let entry = self.metadata.try_borrow().ok().and_then(|meta| {
            let target = meta.active_target()?;
            let hash = target.content_hash?;
            let current_time = meta.active_dual_time()?;
            let item_name = target
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Some(TimeShiftEntry {
                item_name,
                item: TimeShiftItem {
                    file_id: FileId(1),
                    content_hash: hash,
                    current_time,
                    format: target.format,
                },
            })
        });
        if let Ok(mut bt) = self.batch_time.try_borrow_mut() {
            if let Some(entry) = entry {
                bt.open_with_items(vec![entry]);
            } else {
                bt.open_with_error(missing_msg.to_owned());
            }
        }
        if let Some(ui) = self.ui.upgrade() {
            self.sync_batch_time(&ui);
        }
    }

    fn open_path_in_viewer_async(&self, path: PathBuf, source_rect: SourceRect) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        self.cancel_exit_clear_timer();
        let size = ui.window().size().to_logical(ui.window().scale_factor());
        let vw = f64::from(size.width).max(1.0);
        let vh = f64::from(size.height).max(1.0);

        let snap = {
            let Ok(mut vc) = self.viewer.try_borrow_mut() else {
                return;
            };
            vc.begin_open_async(path.clone(), source_rect, vw, vh);
            viewer_snapshot(&vc, Some(&path))
        };
        self.active_viewer_grid_index.set(None);

        push_viewer_snapshot(&ui, &snap);
        ui.set_viewer_image(Image::default());
        ui.set_viewer_has_image(false);
        ui.set_viewer_status_message(SharedString::from(match self.locale {
            UiLocale::ZhCn => "正在加载…",
            UiLocale::En => "Loading…",
        }));
        ui.set_viewer_open(true);
        self.sync_client_areas(&ui);
        self.activate_viewer_path(&ui, &path);
        ui.window().set_minimized(false);
        let _ = ui.show();
    }

    fn activate_viewer_path(&self, ui: &AppWindow, path: &Path) {
        if is_video(path) {
            if let Ok(mut meta) = self.metadata.try_borrow_mut() {
                meta.clear_target("");
            }
            self.sync_metadata(ui);
            self.video.open(ui, path);
        } else {
            self.video.close(ui);
            self.request_metadata_for_path(path);
        }
    }

    fn handle_viewer_worker_result(&self, res: WorkerResult) {
        let outcome = {
            let Ok(mut vc) = self.viewer.try_borrow_mut() else {
                return;
            };
            let result = vc.apply_worker_result(res);
            result.map(|r| (viewer_snapshot(&vc, None), r))
        };
        let Some((snap, img_res)) = outcome else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        apply_viewer_snapshot_result(&ui, &snap, img_res, self.locale);
    }

    fn navigate_viewer(&self, delta: isize) {
        if let Ok(mut meta) = self.metadata.try_borrow_mut()
            && meta.intercept_if_dirty(PendingMetaAction::NavigateViewer(delta))
        {
            drop(meta);
            if let Some(ui) = self.ui.upgrade() {
                self.sync_metadata(&ui);
            }
            return;
        }
        self.navigate_viewer_unchecked(delta);
    }

    fn navigate_viewer_unchecked(&self, delta: isize) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let (action, snap, next_path) = {
            let Ok(mut vc) = self.viewer.try_borrow_mut() else {
                return;
            };
            let action = vc.navigate_async(delta);
            (
                action,
                viewer_snapshot(&vc, None),
                vc.current_path().map(Path::to_path_buf),
            )
        };

        match action {
            NavigateAction::NoChange => {}
            NavigateAction::Ready(image) => {
                self.trigger_nav_slide(&ui, delta);
                apply_viewer_snapshot_result(&ui, &snap, Ok(image), self.locale);
                if let Some(p) = next_path {
                    self.activate_viewer_path(&ui, &p);
                }
            }
            NavigateAction::Loading => {
                self.trigger_nav_slide(&ui, delta);
                if ui.get_viewer_video() || next_path.as_deref().is_some_and(is_video) {
                    ui.set_viewer_has_image(false);
                    ui.set_viewer_image(Image::default());
                }
                push_viewer_snapshot(&ui, &snap);
                ui.set_viewer_status_message(SharedString::from(match self.locale {
                    UiLocale::ZhCn => "正在加载…",
                    UiLocale::En => "Loading…",
                }));
                if let Some(p) = next_path {
                    self.activate_viewer_path(&ui, &p);
                }
            }
        }
    }

    fn close_viewer(&self) {
        if let Ok(mut meta) = self.metadata.try_borrow_mut()
            && meta.intercept_if_dirty(PendingMetaAction::CloseViewer)
        {
            drop(meta);
            if let Some(ui) = self.ui.upgrade() {
                self.sync_metadata(&ui);
            }
            return;
        }
        self.close_viewer_unchecked();
    }

    fn close_viewer_unchecked(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let content_top = ui.get_content_top();
        let updated_rect = self.active_viewer_grid_index.take().and_then(|idx| {
            let mut grid = self.grid.try_borrow_mut().ok()?;
            grid.ensure_item_visible(idx);
            let (x, y, width, height) = grid.item_screen_rect(idx)?;
            Some(SourceRect {
                x: x + ui.get_sidebar_width(),
                y: y + content_top,
                width,
                height,
            })
        });
        let target = {
            let Ok(mut vc) = self.viewer.try_borrow_mut() else {
                return;
            };
            vc.close(updated_rect)
        };
        ui.set_viewer_source_x(target.x);
        ui.set_viewer_source_y(target.y);
        ui.set_viewer_source_w(target.width);
        ui.set_viewer_source_h(target.height);
        ui.set_viewer_open(false);
        self.video.close(&ui);
        ui.set_viewer_status_message(SharedString::default());
        self.sync_client_areas(&ui);

        // Keep the current texture alive while the reverse `spring(0)` Container Transform
        // fades out (`arch M-04`), then release it to stay well within the RAM budget.
        self.cancel_exit_clear_timer();
        let weak = ui.as_weak();
        let timer = Timer::default();
        timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(VIEWER_EXIT_CLEAR_MS),
            move || {
                if let Some(w) = weak.upgrade() {
                    w.set_viewer_has_image(false);
                    w.set_viewer_image(Image::default());
                }
            },
        );
        if let Ok(mut slot) = self.viewer_clear_timer.try_borrow_mut() {
            *slot = Some(timer);
        }
    }
}

fn infer_image_format(path: &Path) -> ImageFormat {
    path.extension()
        .and_then(|e| e.to_str())
        .map_or(ImageFormat::Unknown, ImageFormat::from_extension)
}

const fn api_meta_filter_to_slint(mode: ApiMetaFilter) -> MetadataFilterMode {
    match mode {
        ApiMetaFilter::All => MetadataFilterMode::All,
        ApiMetaFilter::Common => MetadataFilterMode::Common,
        ApiMetaFilter::Populated => MetadataFilterMode::Populated,
        ApiMetaFilter::Empty => MetadataFilterMode::Empty,
        ApiMetaFilter::Modified => MetadataFilterMode::Modified,
    }
}

const fn slint_meta_filter_to_api(mode: MetadataFilterMode) -> ApiMetaFilter {
    match mode {
        MetadataFilterMode::All => ApiMetaFilter::All,
        MetadataFilterMode::Common => ApiMetaFilter::Common,
        MetadataFilterMode::Populated => ApiMetaFilter::Populated,
        MetadataFilterMode::Empty => ApiMetaFilter::Empty,
        MetadataFilterMode::Modified => ApiMetaFilter::Modified,
    }
}

fn apply_client_area_spans(
    chrome: &AppChrome,
    left_x: f32,
    left_w: f32,
    right_x: f32,
    right_w: f32,
) {
    let mut rects = Vec::with_capacity(2);
    if left_w > 0.0 {
        rects.push(TitleBarClientRect {
            x: left_x,
            y: 0.0,
            width: left_w,
            height: TITLEBAR_HEIGHT_PX,
        });
    }
    if right_w > 0.0 {
        rects.push(TitleBarClientRect {
            x: right_x,
            y: 0.0,
            width: right_w,
            height: TITLEBAR_HEIGHT_PX,
        });
    }
    chrome.set_client_areas(&rects);
}

fn viewer_snapshot(vc: &ViewerController, fallback_path: Option<&Path>) -> ViewerUiSnapshot {
    let filename = vc
        .current_path()
        .or(fallback_path)
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let count = vc.sibling_count();
    let position_label = if count > 0 {
        format!("{} / {count}", vc.current_index() + 1)
    } else {
        String::new()
    };
    let (x, y, w, h) = vc.viewport().image_rect();
    let summary = format!(
        "{:.0} × {:.0} px · {:.0}%",
        vc.viewport().image_width,
        vc.viewport().image_height,
        vc.viewport().zoom * 100.0
    );
    ViewerUiSnapshot {
        source_rect: vc.source_rect(),
        filename,
        position_label,
        info_open: vc.info_open(),
        image_rect: (x as f32, y as f32, w as f32, h as f32),
        info_summary: summary,
    }
}

fn push_viewer_snapshot(ui: &AppWindow, snap: &ViewerUiSnapshot) {
    ui.set_viewer_source_x(snap.source_rect.x);
    ui.set_viewer_source_y(snap.source_rect.y);
    ui.set_viewer_source_w(snap.source_rect.width);
    ui.set_viewer_source_h(snap.source_rect.height);
    ui.set_viewer_filename(SharedString::from(snap.filename.as_str()));
    ui.set_viewer_position_label(SharedString::from(snap.position_label.as_str()));
    ui.set_viewer_info_open(snap.info_open);
    ui.set_viewer_image_x(snap.image_rect.0);
    ui.set_viewer_image_y(snap.image_rect.1);
    ui.set_viewer_image_w(snap.image_rect.2);
    ui.set_viewer_image_h(snap.image_rect.3);
    ui.set_viewer_info_summary(SharedString::from(snap.info_summary.as_str()));
}

fn apply_viewer_snapshot_result(
    ui: &AppWindow,
    snap: &ViewerUiSnapshot,
    result: Result<Image, albumen_core_api::viewer::ViewerError>,
    locale: UiLocale,
) {
    push_viewer_snapshot(ui, snap);
    match result {
        Ok(image) => {
            ui.set_viewer_image(image);
            ui.set_viewer_has_image(true);
            ui.set_viewer_status_message(SharedString::default());
        }
        Err(err) => {
            ui.set_viewer_image(Image::default());
            ui.set_viewer_has_image(false);
            ui.set_viewer_status_message(SharedString::from(format_viewer_error(locale, &err)));
        }
    }
    ui.set_viewer_open(true);
}

#[cfg(windows)]
fn resolve_explorer_exe() -> Option<PathBuf> {
    let sys_root = std::env::var_os("SystemRoot").map(PathBuf::from)?;
    let candidate = sys_root.join("explorer.exe");
    if candidate.is_absolute() && candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

const fn section_to_index(section: SettingsSection) -> i32 {
    match section {
        SettingsSection::General => 0,
        SettingsSection::Appearance => 1,
        SettingsSection::Folders => 2,
        SettingsSection::SystemIntegration => 3,
        SettingsSection::Updates => 4,
        SettingsSection::About => 5,
    }
}

const fn index_to_section(idx: i32) -> SettingsSection {
    match idx {
        1 => SettingsSection::Appearance,
        2 => SettingsSection::Folders,
        3 => SettingsSection::SystemIntegration,
        4 => SettingsSection::Updates,
        5 => SettingsSection::About,
        _ => SettingsSection::General,
    }
}

const fn theme_setting_to_index(mode: ThemeModeSetting) -> i32 {
    match mode {
        ThemeModeSetting::FollowSystem => 0,
        ThemeModeSetting::Light => 1,
        ThemeModeSetting::Dark => 2,
    }
}

const fn index_to_theme_setting(idx: i32) -> ThemeModeSetting {
    match idx {
        1 => ThemeModeSetting::Light,
        2 => ThemeModeSetting::Dark,
        _ => ThemeModeSetting::FollowSystem,
    }
}

const fn theme_setting_to_mode(mode: ThemeModeSetting) -> ThemeMode {
    match mode {
        ThemeModeSetting::FollowSystem => ThemeMode::FollowSystem,
        ThemeModeSetting::Light => ThemeMode::Light,
        ThemeModeSetting::Dark => ThemeMode::Dark,
    }
}

const fn backdrop_setting_to_index(b: ViewerBackdropSetting) -> i32 {
    match b {
        ViewerBackdropSetting::Dark => 0,
        ViewerBackdropSetting::Black => 1,
        ViewerBackdropSetting::Grey => 2,
        ViewerBackdropSetting::FollowTheme => 3,
    }
}

const fn index_to_backdrop_setting(idx: i32) -> ViewerBackdropSetting {
    match idx {
        1 => ViewerBackdropSetting::Black,
        2 => ViewerBackdropSetting::Grey,
        3 => ViewerBackdropSetting::FollowTheme,
        _ => ViewerBackdropSetting::Dark,
    }
}

const fn backdrop_setting_to_slint(b: ViewerBackdropSetting) -> ViewerBackground {
    match b {
        ViewerBackdropSetting::Dark => ViewerBackground::Dark,
        ViewerBackdropSetting::Black => ViewerBackground::Black,
        ViewerBackdropSetting::Grey => ViewerBackground::Grey,
        ViewerBackdropSetting::FollowTheme => ViewerBackground::FollowTheme,
    }
}

const fn update_channel_to_index(c: UpdateChannel) -> i32 {
    match c {
        UpdateChannel::Stable => 0,
        UpdateChannel::Beta => 1,
    }
}

const fn index_to_update_channel(idx: i32) -> UpdateChannel {
    match idx {
        1 => UpdateChannel::Beta,
        _ => UpdateChannel::Stable,
    }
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
            CoreEvent::LibraryLoaded { .. } | CoreEvent::LibraryFailed => u64::MAX,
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
            let loaded = batch.iter().any(|ev| {
                matches!(
                    ev,
                    CoreEvent::LibraryLoaded { .. } | CoreEvent::LibraryFailed
                )
            });
            with_controller(|c| c.apply_events(batch));
            if loaded {
                with_shell(AppShellState::library_finished);
            }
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
    smoke_resize: bool,
    smoke_library: bool,
    bench_grid: bool,
    renderer: Option<RendererChoice>,
    fallback_attempted: bool,
    items: usize,
    simulate_decode_ms: u16,
    theme: ThemePreset,
    theme_explicit: bool,
    reduced_motion: bool,
    locale: Option<UiLocale>,
    locale_warning: Option<String>,
    open_file: Option<PathBuf>,
    raw_args: Vec<String>,
}

impl CliOptions {
    fn parse_from(raw_args: Vec<String>) -> Result<Self, String> {
        let mut opts = Self {
            help: false,
            smoke_test: false,
            smoke_resize: false,
            smoke_library: false,
            bench_grid: false,
            renderer: None,
            fallback_attempted: false,
            items: 100_000,
            simulate_decode_ms: 0,
            theme: ThemePreset::Dark,
            theme_explicit: false,
            reduced_motion: false,
            locale: None,
            locale_warning: None,
            open_file: None,
            raw_args: raw_args.clone(),
        };

        let mut i = 0;
        while i < raw_args.len() {
            let arg = raw_args[i].as_str();
            match arg {
                "-h" | "--help" => opts.help = true,
                "--smoke-test" => opts.smoke_test = true,
                "--smoke-resize" => {
                    opts.smoke_test = true;
                    opts.smoke_resize = true;
                }
                "--smoke-library" => {
                    opts.smoke_test = true;
                    opts.smoke_library = true;
                }
                "--bench-grid" => opts.bench_grid = true,
                "--fallback-attempted" => opts.fallback_attempted = true,
                "--high-contrast" => {
                    opts.theme = ThemePreset::HighContrast;
                    opts.theme_explicit = true;
                }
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
                    opts.theme_explicit = true;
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
                other if !other.starts_with('-') => {
                    if opts.open_file.is_none() {
                        // Resolve relative videos before IPC, while the caller's
                        // working directory is still available.
                        let path = PathBuf::from(other);
                        opts.open_file = Some(if is_video(&path) && path.is_relative() {
                            std::path::absolute(path).map_err(|_| "invalid video path")?
                        } else {
                            path
                        });
                    } else {
                        return Err(format!("unexpected extra argument `{other}`"));
                    }
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            i += 1;
        }
        if opts.smoke_resize && (opts.bench_grid || opts.smoke_library || opts.open_file.is_some())
        {
            return Err("--smoke-resize requires the synthetic grid without a file".into());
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
         Usage: albumen [OPTIONS] [FILE]\n\
         \n\
         Options:\n\
           -h, --help                     Show this help message and exit\n\
               --smoke-test               Check synthetic grid or playback of a supplied video\n\
               --smoke-resize             Verify initial size, responsive layout and maximize/restore\n\
               --smoke-library            Verify a portable test library renders cached photos\n\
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

fn apply_cli_theme_preset(ui: &AppWindow, preset: ThemePreset) {
    let theme = ui.global::<Theme>();
    match preset {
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

    let is_normal_launch = !opts.smoke_test && !opts.bench_grid;
    let exe_path = std::env::current_exe().ok();
    let mut app_paths = if is_normal_launch || opts.smoke_library {
        match AppPaths::resolve_from_env(None) {
            Ok(paths) => Some(paths),
            Err(err) => {
                eprintln!("albumen: warning: could not resolve app paths: {err}");
                None
            }
        }
    } else {
        None
    };

    if opts.smoke_library
        && (opts.bench_grid
            || opts.raw_args.iter().any(|a| a == "--items")
            || !app_paths
                .as_ref()
                .is_some_and(|paths| paths.is_portable && paths.config_path().is_file()))
    {
        eprintln!(
            "albumen: --smoke-library requires a portable fixture with data/config.toml and no synthetic options"
        );
        return ExitCode::FAILURE;
    }
    if is_normal_launch {
        if let Some(exe) = exe_path.as_deref()
            && let Err(err) = updater::cleanup_old_exe(exe)
        {
            eprintln!("albumen: warning: failed to remove albumen.old: {err}");
        }
        // Single-instance forwarding runs before opening logs, window, or SQLite.
        if ipc_client::try_forward_launch(opts.open_file.as_deref()) {
            return ExitCode::SUCCESS;
        }
        // Honor `custom_cache_dir` from `config.toml` before initializing logs/crashes (`arch M-07`).
        if let Some(ref base_paths) = app_paths
            && let Ok(outcome) = load_settings(&base_paths.config_path())
            && let Some(custom_cache) = outcome.settings.custom_cache_dir
            && let Ok(overridden) = AppPaths::resolve_from_env(Some(&custom_cache))
        {
            app_paths = Some(overridden);
        }
        if let Some(paths) = app_paths.as_ref()
            && let Err(err) = paths.ensure_dirs()
        {
            eprintln!("albumen: warning: could not create app directories: {err}");
        }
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

    let _diag_guard = if is_normal_launch && let Some(paths) = app_paths.as_ref() {
        match diagnostics::init_diagnostics(
            &paths.logs_dir(),
            &paths.crashes_dir(),
            active_renderer.as_str(),
        ) {
            Ok(guard) => Some(guard),
            Err(err) => {
                eprintln!("albumen: warning: diagnostics init failed: {err}");
                None
            }
        }
    } else {
        None
    };

    // Fast-path single-image open BEFORE touching SQLite (`< 300 ms` viewer cold start).
    let poison_journal = app_paths.as_ref().map(AppPaths::poison_journal_path);
    let mut viewer_ctrl_init = ViewerController::new(poison_journal.clone());
    viewer_ctrl_init.attach_worker(Arc::new(|res| {
        let _ = slint::invoke_from_event_loop(move || {
            with_shell(|sh| sh.handle_viewer_worker_result(res));
        });
    }));
    let startup_file_path = opts.open_file.clone();
    let startup_viewer_open = opts
        .open_file
        .as_ref()
        .filter(|p| !is_video(p))
        .map(|path| {
            let res = viewer_ctrl_init.open_fast(
                path.clone(),
                SourceRect::default(),
                DEFAULT_WINDOW_WIDTH_PX,
                DEFAULT_WINDOW_HEIGHT_PX,
            );
            (path.clone(), res)
        });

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

    let settings_ctrl = match (
        is_normal_launch || opts.smoke_library,
        exe_path.clone(),
        app_paths.clone(),
    ) {
        (true, Some(exe), Some(paths)) => Some(SettingsController::load(exe, paths)),
        _ => None,
    };

    let locale = opts
        .locale
        .or_else(|| {
            settings_ctrl
                .as_ref()?
                .settings()
                .locale
                .as_deref()
                .filter(|tag| !tag.trim().is_empty())
                .map(UiLocale::from_tag)
        })
        .unwrap_or_else(UiLocale::detect);
    chrome::apply_desktop_style(&ui, locale);
    if let Err(err) = slint::select_bundled_translation(locale.translation_id()) {
        eprintln!(
            "albumen: warning: could not select translation `{}`: {err:?}",
            locale.translation_id()
        );
    }

    let cli_theme_overridden = opts.theme_explicit || !is_normal_launch;
    let initial_mode = if cli_theme_overridden {
        match opts.theme {
            ThemePreset::Light => ThemeMode::Light,
            ThemePreset::Dark | ThemePreset::HighContrast => ThemeMode::Dark,
        }
    } else if let Some(sc) = settings_ctrl.as_ref() {
        theme_setting_to_mode(sc.settings().theme_mode)
    } else {
        ThemeMode::FollowSystem
    };
    let initial_hc_override = if cli_theme_overridden {
        Some(opts.theme == ThemePreset::HighContrast)
    } else {
        None
    };

    let weak_hover = ui.as_weak();
    let app_chrome = AppChrome::attach(
        &ui,
        initial_mode,
        initial_hc_override,
        true,
        Some((360.0, 240.0)),
        move |hover_code| {
            if let Some(w) = weak_hover.upgrade() {
                w.set_caption_hover(hover_code);
            }
        },
    );

    if cli_theme_overridden {
        apply_cli_theme_preset(&ui, opts.theme);
    }
    if opts.reduced_motion {
        ui.global::<Metrics>().set_reduced_motion(true);
    }
    if let Some(sc) = settings_ctrl.as_ref() {
        ui.global::<Theme>()
            .set_viewer_background(backdrop_setting_to_slint(sc.settings().viewer_background));
    }

    if let Some((path, res)) = startup_viewer_open {
        let snap = viewer_snapshot(&viewer_ctrl_init, Some(&path));
        apply_viewer_snapshot_result(&ui, &snap, res, locale);
    }

    let live_mode = opts.smoke_library
        || (is_normal_launch && !opts.raw_args.iter().any(|arg| arg == "--items"));
    ui.set_library_enabled(live_mode && settings_ctrl.is_some());
    let config = SyntheticConfig {
        item_count: if live_mode { 0 } else { opts.items },
        simulated_decode_ms: opts.simulate_decode_ms,
        ..SyntheticConfig::default()
    };
    let (core, event_rx) = CoreHandle::start_synthetic(config);
    let min_generation = Arc::new(AtomicU64::new(0));
    let bridge_queue = Arc::new(BridgeQueue::new(Arc::clone(&min_generation)));
    let controller = GridController::new(&ui, core, locale, min_generation);

    let diag_ctrl = app_paths.as_ref().map(|paths| {
        DiagnosticsController::new(
            paths.logs_dir(),
            paths.crashes_dir(),
            Some(paths.config_path()),
            active_renderer.as_str(),
        )
    });

    let library_db_path = app_paths.as_ref().map(AppPaths::library_db_path);
    let backups_dir = app_paths.as_ref().map(AppPaths::backups_dir);
    let index_db_path = app_paths.as_ref().map(AppPaths::index_db_path);
    let tag_locale = match locale {
        UiLocale::ZhCn => TagLocale::ZhCn,
        UiLocale::En => TagLocale::En,
    };
    let suppressor = Arc::new(SelfWriteSuppressor::new());
    let mut meta_ctrl_init = MetadataController::new(tag_locale);
    meta_ctrl_init.configure_worker(
        library_db_path.clone(),
        backups_dir.clone(),
        suppressor,
        Arc::new(|outcome| {
            let _ = slint::invoke_from_event_loop(move || {
                with_shell(|sh| sh.handle_metadata_worker_outcome(outcome));
            });
        }),
    );

    let mut albums_ctrl_init = AlbumsController::new(
        locale,
        library_db_path.clone(),
        backups_dir.clone(),
        index_db_path.clone(),
    );
    albums_ctrl_init.configure_worker(Arc::new(|outcome| {
        let _ = slint::invoke_from_event_loop(move || {
            with_shell(|sh| sh.handle_albums_worker_outcome(outcome));
        });
    }));

    let mut search_ctrl_init = SearchController::new(locale);
    search_ctrl_init.configure_worker(
        index_db_path.clone(),
        Arc::new(|outcome| {
            let _ = slint::invoke_from_event_loop(move || {
                with_shell(|sh| sh.handle_search_worker_outcome(outcome));
            });
        }),
    );

    let mut dedupe_ctrl_init = DedupeController::new(locale, index_db_path);
    dedupe_ctrl_init.configure_worker(Arc::new(|outcome| {
        let _ = slint::invoke_from_event_loop(move || {
            with_shell(|sh| sh.handle_dedupe_worker_outcome(outcome));
        });
    }));

    let shell = Rc::new(AppShellState {
        bridge: bridge_queue.clone(),
        indexing: Cell::new(false),
        reload_pending: Cell::new(false),
        library_bridge: RefCell::new(None),
        ui: ui.as_weak(),
        grid: controller.clone(),
        viewer: RefCell::new(viewer_ctrl_init),
        video: video_controller::VideoController::new(poison_journal),
        active_viewer_grid_index: Cell::new(None),
        viewer_clear_timer: RefCell::new(None),
        viewer_nav_timer: RefCell::new(None),
        folders: RefCell::new(FoldersController::new()),
        library: RefCell::new(None),
        settings: RefCell::new(settings_ctrl),
        chrome: app_chrome.clone(),
        diag: RefCell::new(diag_ctrl),
        hydration: RefCell::new(CloudHydrationController::new()),
        metadata: RefCell::new(meta_ctrl_init),
        albums: RefCell::new(albums_ctrl_init),
        batch_time: RefCell::new(BatchTimeController::new(locale)),
        search: RefCell::new(search_ctrl_init),
        dedupe: RefCell::new(dedupe_ctrl_init),
        library_db_path,
        backups_dir,
        bg_tasks: RefCell::new(Vec::new()),
        restart_after_exit: Cell::new(false),
        exe_path,
        locale,
    });

    ACTIVE_CONTROLLER.with(|slot| {
        *slot.borrow_mut() = Some(controller.clone());
    });
    ACTIVE_SHELL.with(|slot| {
        *slot.borrow_mut() = Some(shell.clone());
    });

    shell.sync_folders(&ui);
    shell.sync_settings(&ui);
    shell.sync_diag(&ui);
    shell.sync_hydration(&ui);
    shell.sync_metadata(&ui);
    shell.sync_albums(&ui);
    shell.sync_batch_time(&ui);
    shell.sync_search(&ui, true);
    shell.sync_dedupe(&ui);
    shell.sync_client_areas(&ui);
    app_chrome.sync_maximized_state(&ui);
    if is_normal_launch && app_paths.is_none() {
        ui.set_status_text(SharedString::from(match locale {
            UiLocale::ZhCn => "无法确定应用数据目录，设置和诊断导出已禁用。",
            UiLocale::En => "App data directory unavailable; settings and diagnostics disabled.",
        }));
    }
    wire_callbacks(&ui, &controller, &shell);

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
        shell.join_bg_tasks();
        if let Ok(mut dedupe) = shell.dedupe.try_borrow_mut() {
            dedupe.shutdown();
        }
        if let Ok(mut search) = shell.search.try_borrow_mut() {
            search.shutdown();
        }
        if let Ok(mut albums) = shell.albums.try_borrow_mut() {
            albums.shutdown();
        }
        if let Ok(mut meta) = shell.metadata.try_borrow_mut() {
            meta.shutdown();
        }
        if let Ok(mut vc) = shell.viewer.try_borrow_mut() {
            vc.shutdown();
        }
        app_chrome.detach();
        ACTIVE_SHELL.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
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

    let _ = app_chrome.try_attach_native_theme(&ui);
    app_chrome.sync_maximized_state(&ui);
    shell.sync_client_areas(&ui);
    if let Some(ref p) = startup_file_path {
        if is_video(p) {
            shell.open_path_in_viewer_async(p.clone(), SourceRect::default());
        } else {
            shell.request_metadata_for_path(p);
        }
    }

    // Defer all library IO until the window is visible.
    if live_mode
        && shell
            .settings
            .borrow()
            .as_ref()
            .is_some_and(|ctrl| !ctrl.settings().library_roots.is_empty())
    {
        shell.reload_library();
    } else if is_normal_launch
        && let Some(paths) = app_paths.as_ref()
        && paths.index_db_path().is_file()
    {
        match LibraryQueryHandle::open_index(&paths.index_db_path()) {
            Ok(lib) => {
                if let Ok(mut folders) = shell.folders.try_borrow_mut()
                    && let Err(err) = folders.refresh(&lib)
                {
                    eprintln!("albumen: warning: could not load folders: {err}");
                }
                if let Ok(mut slot) = shell.library.try_borrow_mut() {
                    *slot = Some(lib);
                }
                shell.sync_folders(&ui);
            }
            Err(err) => {
                if let Ok(mut folders) = shell.folders.try_borrow_mut() {
                    folders.set_error(format!("Could not open index.db: {err}"));
                }
                shell.sync_folders(&ui);
            }
        }
    }

    let ipc_server = if is_normal_launch {
        match ipc_client::start_listener(Box::new(|cmd| {
            let _ = slint::invoke_from_event_loop(move || {
                with_shell(|sh| match cmd {
                    LaunchCommand::OpenPath(path) => {
                        sh.open_path_in_viewer_async(path, SourceRect::default());
                    }
                    LaunchCommand::FocusWindow => {
                        if let Some(w) = sh.ui.upgrade() {
                            w.window().set_minimized(false);
                            let _ = w.show();
                        }
                    }
                });
            });
        })) {
            Ok(srv) => Some(srv),
            Err(err) => {
                eprintln!("albumen: warning: single-instance IPC unavailable: {err}");
                None
            }
        }
    } else {
        None
    };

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

    let smoke_video = opts.smoke_test && startup_file_path.as_deref().is_some_and(is_video);
    let resize_passed = Rc::new(Cell::new(!opts.smoke_resize));
    let _smoke_timer = if opts.smoke_resize {
        Some(start_resize_check(&ui, resize_passed.clone()))
    } else if smoke_video {
        let t = Timer::default();
        let window = ui.as_weak();
        t.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if window.upgrade().is_none_or(|w| {
                w.get_video_failed() || (w.get_viewer_has_image() && w.get_video_progress() > 0.)
            }) || start_instant.elapsed() >= Duration::from_secs(20)
            {
                let _ = slint::quit_event_loop();
            }
        });
        Some(t)
    } else if opts.smoke_library {
        let t = Timer::default();
        let grid = controller.clone();
        t.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if grid.borrow().metrics_snapshot().thumbnails_uploaded > 0
                || start_instant.elapsed() >= Duration::from_secs(20)
            {
                let _ = slint::quit_event_loop();
            }
        });
        Some(t)
    } else if opts.smoke_test {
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
    let displayed_items = controller.borrow().item_count();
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

    let should_restart = shell.restart_after_exit.get();
    let restart_exe = shell.exe_path.clone();

    // Tear down IPC, active workers, viewer worker, chrome, shell, and grid BEFORE spawning
    // a restarted binary (`arch C-03`, `arch H-06`).
    if let Some(srv) = ipc_server {
        srv.shutdown();
    }
    shell.join_bg_tasks();
    shell.cancel_exit_clear_timer();
    if let Ok(mut dedupe) = shell.dedupe.try_borrow_mut() {
        dedupe.shutdown();
    }
    if let Ok(mut search) = shell.search.try_borrow_mut() {
        search.shutdown();
    }
    if let Ok(mut albums) = shell.albums.try_borrow_mut() {
        albums.shutdown();
    }
    if let Ok(mut meta) = shell.metadata.try_borrow_mut() {
        meta.shutdown();
    }
    if let Ok(mut vc) = shell.viewer.try_borrow_mut() {
        vc.shutdown();
    }
    shell.video.shutdown();
    app_chrome.detach();
    drop(shell);
    ACTIVE_SHELL.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
    ACTIVE_CONTROLLER.with(|slot| {
        if let Some(rc) = slot.borrow_mut().take() {
            rc.borrow_mut().shutdown();
        }
    });
    if let Ok(h) = bridge_handle {
        let _ = h.join();
    }

    if should_restart
        && let Some(exe) = restart_exe.as_deref()
        && let Err(err) = Command::new(exe).spawn()
    {
        eprintln!("albumen: failed to restart after update: {err}");
    }

    if let Err(err) = run_res {
        eprintln!("albumen: event loop error: {err}");
        return ExitCode::FAILURE;
    }
    if !resize_passed.get() {
        eprintln!("albumen: window failed to reach its expected layout");
        return ExitCode::FAILURE;
    }

    if opts.smoke_test {
        if smoke_video
            && (ui.get_video_failed()
                || !ui.get_viewer_has_image()
                || ui.get_video_progress() <= 0.)
        {
            eprintln!("albumen: video playback did not deliver a frame and advance");
            return ExitCode::FAILURE;
        }
        if opts.smoke_library && (displayed_items == 0 || stats.thumbnails_uploaded == 0) {
            eprintln!("albumen: no indexed photo rendered within the smoke test interval");
            return ExitCode::FAILURE;
        }
        eprintln!(
            "albumen {} smoke test: ok (renderer={}, items={}, uploaded={})",
            albumen_core_api::VERSION,
            active_renderer.as_str(),
            displayed_items,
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

// Drive only the disposable application window. Give native resize and DPI
// messages time to settle without blocking the Slint event loop.
fn start_resize_check(ui: &AppWindow, passed: Rc<Cell<bool>>) -> Timer {
    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut stage = 0;
    let mut ticks = 0;
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(ui) = weak.upgrade() else { return };
        let window = ui.window();
        let (width, height) = match stage {
            0 => (
                DEFAULT_WINDOW_WIDTH_PX as f32,
                DEFAULT_WINDOW_HEIGHT_PX as f32,
            ),
            1 => (800., 500.),
            2 => (480., 340.),
            3 => (ui.get_layout_width(), ui.get_layout_height()),
            _ => (480., 340.),
        };
        let pane = if width >= 1008. {
            232.
        } else if width >= 641. {
            48.
        } else {
            0.
        };
        let ready = window.is_maximized() == (stage == 3)
            && (ui.get_layout_width() - width).abs() <= 1.
            && (ui.get_layout_height() - height).abs() <= 1.
            && ui.get_sidebar_width() == pane;
        #[cfg(windows)]
        let ready = ready && chrome::viewport_matches_client(&ui);
        ticks += 1;
        if !ready {
            if ticks >= 30 {
                eprintln!(
                    "albumen: resize check {stage} timed out at {}x{}",
                    ui.get_layout_width(),
                    ui.get_layout_height()
                );
                let _ = slint::quit_event_loop();
            }
            return;
        }
        ticks = 0;
        stage += 1;
        match stage {
            1 => window.set_size(slint::LogicalSize::new(800., 500.)),
            2 => window.set_size(slint::LogicalSize::new(480., 340.)),
            3 => window.set_maximized(true),
            4 => window.set_maximized(false),
            _ => {
                passed.set(true);
                let _ = slint::quit_event_loop();
            }
        }
    });
    timer
}

fn wire_callbacks(
    ui: &AppWindow,
    controller: &Rc<RefCell<GridController>>,
    shell: &Rc<AppShellState>,
) {
    // Timeline grid callbacks.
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
        let sh = shell.clone();
        ui.on_viewport_resized(move |w, h| {
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_viewport_resized(f64::from(w), f64::from(h));
            }
            if let Some(win) = sh.ui.upgrade() {
                sh.chrome.sync_maximized_state(&win);
                sh.sync_client_areas(&win);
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
        let sh = shell.clone();
        ui.on_tile_double_clicked(move |idx| {
            if idx < 0 {
                return;
            }
            let count = c.try_borrow().map(|ctrl| ctrl.item_count()).unwrap_or(0);
            if (idx as usize) >= count {
                return;
            }
            if let Ok(mut ctrl) = c.try_borrow_mut() {
                ctrl.on_tile_double_clicked(idx);
            }
            sh.open_grid_item_in_viewer(idx as usize);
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
        let sh = shell.clone();
        ui.on_activate_focused(move || {
            let idx = c.try_borrow().ok().and_then(|ctrl| {
                if ctrl.item_count() == 0 {
                    None
                } else {
                    Some(ctrl.focused_index())
                }
            });
            let Some(i) = idx else {
                return;
            };
            sh.open_grid_item_in_viewer(i);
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
        let sh = shell.clone();
        ui.on_toggle_high_contrast(move || {
            if let Some(w) = sh.ui.upgrade() {
                let _ = sh.chrome.toggle_high_contrast(&w);
            }
        });
    }

    // View switcher & Folders callbacks.
    {
        let sh = shell.clone();
        ui.on_view_selected(move |view| {
            if let Some(w) = sh.ui.upgrade() {
                match view {
                    AppView::Folders => {
                        if let Ok(lib_guard) = sh.library.try_borrow()
                            && let Some(lib) = lib_guard.as_ref()
                            && let Ok(mut folders) = sh.folders.try_borrow_mut()
                        {
                            let _ = folders.refresh(lib);
                        }
                        sh.sync_folders(&w);
                    }
                    AppView::Settings => {
                        sh.sync_settings(&w);
                        sh.sync_diag(&w);
                    }
                    AppView::Timeline => {}
                }
                sh.sync_client_areas(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_folder_select_root(move |root_idx| {
            if root_idx < 0 {
                return;
            }
            let vol = sh
                .folders
                .try_borrow()
                .ok()
                .and_then(|f| f.volume_id_at(root_idx as usize));
            let Some(vol) = vol else {
                return;
            };
            if let Ok(lib_guard) = sh.library.try_borrow()
                && let Some(lib) = lib_guard.as_ref()
                && let Ok(mut folders) = sh.folders.try_borrow_mut()
            {
                let _ = folders.select_root(vol, lib);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_folders(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_folder_open(move |rel_dir| {
            if let Ok(lib_guard) = sh.library.try_borrow()
                && let Some(lib) = lib_guard.as_ref()
                && let Ok(mut folders) = sh.folders.try_borrow_mut()
            {
                let _ = folders.navigate_to(rel_dir.as_str(), lib);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_folders(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_folder_navigate_breadcrumb(move |rel_dir| {
            if let Ok(lib_guard) = sh.library.try_borrow()
                && let Some(lib) = lib_guard.as_ref()
                && let Ok(mut folders) = sh.folders.try_borrow_mut()
            {
                let _ = folders.navigate_to(rel_dir.as_str(), lib);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_folders(&w);
            }
        });
    }

    // Settings callbacks (manual-confirm updater runs on tracked std threads).
    {
        let sh = shell.clone();
        ui.on_settings_select_section(move |idx| {
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                ctrl.set_active_section(index_to_section(idx));
            }
            if let Some(w) = sh.ui.upgrade() {
                w.set_settings_active_section(idx);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_set_theme_mode(move |idx| {
            let setting = index_to_theme_setting(idx);
            let saved = if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                ctrl.set_theme_mode(setting).is_ok()
            } else {
                false
            };
            if let Some(w) = sh.ui.upgrade() {
                if saved {
                    sh.chrome.set_theme_mode(&w, theme_setting_to_mode(setting));
                }
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_set_viewer_backdrop(move |idx| {
            let setting = index_to_backdrop_setting(idx);
            let saved = if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                ctrl.set_viewer_backdrop(setting).is_ok()
            } else {
                false
            };
            if let Some(w) = sh.ui.upgrade() {
                if saved {
                    w.global::<Theme>()
                        .set_viewer_background(backdrop_setting_to_slint(setting));
                }
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_toggle_startup_update_check(move || {
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                let next = !ctrl.settings().check_updates_on_startup;
                let _ = ctrl.set_check_updates_on_startup(next);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_set_update_channel(move |idx| {
            let ch = index_to_update_channel(idx);
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                let _ = ctrl.set_update_channel(ch);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_add_folder(move || {
            let Some(w) = sh.ui.upgrade() else {
                return;
            };
            let hwnd = chrome::extract_win32_hwnd(w.window()).unwrap_or_default();
            let result = albumen_core_api::shell_integration::pick_library_folder(hwnd);
            let added = match result {
                Ok(None) => return,
                Ok(Some(root)) => sh
                    .settings
                    .borrow_mut()
                    .as_mut()
                    .is_some_and(|ctrl| ctrl.add_library_root(root).is_ok()),
                Err(_) => false,
            };
            if added {
                sh.reload_library();
            } else if let Some(ctrl) = sh.settings.borrow_mut().as_mut() {
                let message = match sh.locale {
                    UiLocale::ZhCn => "无法添加图库文件夹。",
                    UiLocale::En => "Could not add the library folder.",
                };
                ctrl.set_status_message(Some(message.into()));
                w.set_status_text(message.into());
            }
            sh.sync_settings(&w);
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_remove_folder(move |idx| {
            if idx >= 0
                && let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
                && let Some(root) = ctrl.settings().library_roots.get(idx as usize).cloned()
            {
                let removed = ctrl.remove_library_root(&root).is_ok();
                drop(guard);
                if removed {
                    sh.reload_library();
                }
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_enable_shell_integration(move || {
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                let _ = ctrl.enable_shell_integration(false);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_remove_shell_integration(move || {
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                let _ = ctrl.remove_shell_integration();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_open_default_apps(move || {
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                let _ = ctrl.launch_default_apps();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_check_updates_now(move || {
            let channel = {
                let Ok(mut guard) = sh.settings.try_borrow_mut() else {
                    return;
                };
                let Some(ctrl) = guard.as_mut() else {
                    return;
                };
                if !ctrl.mark_update_checking() {
                    return;
                }
                ctrl.settings().update_channel
            };
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
            if let Ok(handle) = thread::Builder::new()
                .name("albumen-update-check".to_string())
                .spawn(move || {
                    let result = updater::check_for_update(albumen_core_api::VERSION, channel)
                        .map_err(|e| e.to_string());
                    let _ = slint::invoke_from_event_loop(move || {
                        with_shell(|s| {
                            if let Ok(mut guard) = s.settings.try_borrow_mut()
                                && let Some(ctrl) = guard.as_mut()
                            {
                                ctrl.apply_update_check(result);
                            }
                            if let Some(w) = s.ui.upgrade() {
                                s.sync_settings(&w);
                            }
                        });
                    });
                })
            {
                sh.track_bg_task(handle);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_confirm_update_download(move || {
            let Some(target_exe) = sh.exe_path.clone() else {
                if let Ok(mut guard) = sh.settings.try_borrow_mut()
                    && let Some(ctrl) = guard.as_mut()
                {
                    ctrl.apply_download_error("Could not resolve executable path".to_string());
                }
                if let Some(w) = sh.ui.upgrade() {
                    sh.sync_settings(&w);
                }
                return;
            };
            let (release, cache_dir) = {
                let Ok(mut guard) = sh.settings.try_borrow_mut() else {
                    return;
                };
                let Some(ctrl) = guard.as_mut() else {
                    return;
                };
                let Some(rel) = ctrl.confirm_download_update() else {
                    return;
                };
                (rel, ctrl.paths().cache_dir.clone())
            };
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
            if let Ok(handle) = thread::Builder::new()
                .name("albumen-update-download".to_string())
                .spawn(move || {
                    let updates_dir = cache_dir.join("updates");
                    let dest_zip = updates_dir.join(&release.asset_name);
                    // Extract next to `target_exe` so rename is same-volume (`arch H-03`).
                    let sibling_staging = target_exe
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(format!(".albumen-update-{}", std::process::id()));
                    let res = updater::download_and_verify_update(&release, &dest_zip)
                        .and_then(|zip| {
                            updater::extract_albumen_exe_safe(
                                &zip,
                                &sibling_staging,
                                updater::MAX_EXTRACTED_EXE_BYTES,
                            )
                        })
                        .and_then(|staged| updater::stage_replace_exe(&staged, &target_exe))
                        .map(|_| release.version.clone())
                        .map_err(|e| e.to_string());
                    let _ = std::fs::remove_dir_all(&sibling_staging);
                    let _ = slint::invoke_from_event_loop(move || {
                        with_shell(|s| {
                            if let Ok(mut guard) = s.settings.try_borrow_mut()
                                && let Some(ctrl) = guard.as_mut()
                            {
                                match res {
                                    Ok(ver) => ctrl.mark_update_ready(ver),
                                    Err(msg) => ctrl.apply_download_error(msg),
                                }
                            }
                            if let Some(w) = s.ui.upgrade() {
                                s.sync_settings(&w);
                            }
                        });
                    });
                })
            {
                sh.track_bg_task(handle);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_dismiss_update_prompt(move || {
            if let Ok(mut guard) = sh.settings.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                ctrl.dismiss_update_prompt();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_settings(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_settings_restart_to_apply_update(move || {
            // Do NOT spawn while `ipc_server` is still running (`arch C-03`).
            sh.restart_after_exit.set(true);
            let _ = slint::quit_event_loop();
        });
    }

    // Diagnostics panel callbacks.
    {
        let sh = shell.clone();
        ui.on_diag_toggle_include_minidump(move |inc| {
            if let Ok(mut guard) = sh.diag.try_borrow_mut()
                && let Some(ctrl) = guard.as_mut()
            {
                ctrl.set_include_minidump(inc);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_diag(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_diag_export_requested(move |inc| {
            let Some((opts, dest_zip)) = sh
                .diag
                .try_borrow_mut()
                .ok()
                .and_then(|mut g| g.as_mut()?.begin_export(inc))
            else {
                return;
            };
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_diag(&w);
            }
            if let Ok(handle) = thread::Builder::new()
                .name("albumen-diag-export".to_string())
                .spawn(move || {
                    let result = export_diagnostic_zip(&opts, &dest_zip).map_err(|e| e.to_string());
                    let _ = slint::invoke_from_event_loop(move || {
                        with_shell(|s| {
                            if let Ok(mut guard) = s.diag.try_borrow_mut()
                                && let Some(ctrl) = guard.as_mut()
                            {
                                ctrl.finish_export(result);
                            }
                            if let Some(w) = s.ui.upgrade() {
                                s.sync_diag(&w);
                            }
                        });
                    });
                })
            {
                sh.track_bg_task(handle);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_diag_open_logs_requested(move || {
            let logs_dir = sh
                .diag
                .try_borrow()
                .ok()
                .and_then(|g| g.as_ref().map(|c| c.logs_dir().to_path_buf()));
            let Some(logs_dir) = logs_dir else {
                return;
            };
            #[cfg(windows)]
            {
                let res = match resolve_explorer_exe() {
                    Some(explorer) => Command::new(explorer)
                        .arg(&logs_dir)
                        .spawn()
                        .map(|_| ())
                        .map_err(|e| format!("Failed to open logs folder: {e}")),
                    None => Err("Could not locate SystemRoot\\explorer.exe".to_string()),
                };
                if let Err(msg) = res {
                    if let Ok(mut guard) = sh.diag.try_borrow_mut()
                        && let Some(ctrl) = guard.as_mut()
                    {
                        ctrl.set_status_error(msg);
                    }
                    if let Some(w) = sh.ui.upgrade() {
                        sh.sync_diag(&w);
                    }
                }
            }
            #[cfg(not(windows))]
            {
                let _ = logs_dir;
                if let Ok(mut guard) = sh.diag.try_borrow_mut()
                    && let Some(ctrl) = guard.as_mut()
                {
                    ctrl.set_status_error("Opening logs folder is Windows-only.".to_string());
                }
                if let Some(w) = sh.ui.upgrade() {
                    sh.sync_diag(&w);
                }
            }
        });
    }

    // Borderless title bar client-area sync (`UX-01` / `arch C-01`).
    {
        let sh = shell.clone();
        ui.on_titlebar_client_rects_changed(move |left_x, left_w, right_x, right_w| {
            apply_client_area_spans(&sh.chrome, left_x, left_w, right_x, right_w);
        });
    }

    // Quick Viewer callbacks.
    video_controller::wire_callbacks(ui);
    {
        let sh = shell.clone();
        ui.on_viewer_close_requested(move || {
            sh.close_viewer();
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_navigate_prev(move || {
            sh.navigate_viewer(-1);
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_navigate_next(move || {
            sh.navigate_viewer(1);
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_toggle_fullscreen(move || {
            if let Some(w) = sh.ui.upgrade() {
                let win = w.window();
                win.set_fullscreen(!win.is_fullscreen());
                sh.sync_client_areas(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_toggle_info(move || {
            let info_open = sh
                .viewer
                .try_borrow_mut()
                .ok()
                .map(|mut vc| vc.toggle_info());
            if let Some(open) = info_open
                && let Some(w) = sh.ui.upgrade()
            {
                w.set_viewer_info_open(open);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_fit_to_window(move || {
            let snap = sh.viewer.try_borrow_mut().ok().map(|mut vc| {
                vc.fit_to_window();
                viewer_snapshot(&vc, None)
            });
            if let Some(snap) = snap
                && let Some(w) = sh.ui.upgrade()
            {
                push_viewer_snapshot(&w, &snap);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_actual_pixels(move || {
            let snap = sh.viewer.try_borrow_mut().ok().map(|mut vc| {
                vc.actual_pixels_1to1();
                viewer_snapshot(&vc, None)
            });
            if let Some(snap) = snap
                && let Some(w) = sh.ui.upgrade()
            {
                push_viewer_snapshot(&w, &snap);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_zoom_by(move |factor, cx, cy| {
            let snap = sh.viewer.try_borrow_mut().ok().map(|mut vc| {
                vc.zoom_at_cursor(f64::from(factor), f64::from(cx), f64::from(cy));
                viewer_snapshot(&vc, None)
            });
            if let Some(snap) = snap
                && let Some(w) = sh.ui.upgrade()
            {
                push_viewer_snapshot(&w, &snap);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_pan_by(move |dx, dy| {
            let snap = sh.viewer.try_borrow_mut().ok().map(|mut vc| {
                vc.pan_by(f64::from(dx), f64::from(dy));
                viewer_snapshot(&vc, None)
            });
            if let Some(snap) = snap
                && let Some(w) = sh.ui.upgrade()
            {
                push_viewer_snapshot(&w, &snap);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_viewer_viewport_resized(move |vw, vh| {
            let snap = sh.viewer.try_borrow_mut().ok().map(|mut vc| {
                vc.set_viewport_size(f64::from(vw), f64::from(vh));
                viewer_snapshot(&vc, None)
            });
            if let Some(snap) = snap
                && let Some(w) = sh.ui.upgrade()
            {
                push_viewer_snapshot(&w, &snap);
            }
        });
    }

    // Cloud hydration overlay callbacks (M1 WP2, ADR 0007).
    {
        let sh = shell.clone();
        ui.on_hydration_confirm_download(move || {
            if let Ok(mut guard) = sh.hydration.try_borrow_mut()
                && let HydrationState::ConfirmRequired { file_id, .. } = *guard.state()
            {
                let _ = guard.confirm_download(file_id);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_hydration(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_hydration_cancel_download(move || {
            if let Ok(mut guard) = sh.hydration.try_borrow_mut() {
                let _ = guard.cancel();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_hydration(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_hydration_dismiss(move || {
            if let Ok(mut guard) = sh.hydration.try_borrow_mut() {
                guard.dismiss();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_hydration(&w);
            }
        });
    }

    // M2 Albums view callbacks (`albums-view.slint`).
    {
        let sh = shell.clone();
        ui.on_albums_view_selected(move |open| {
            if open && let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.request_refresh();
            }
            if let Some(w) = sh.ui.upgrade() {
                if open {
                    sh.sync_albums(&w);
                }
                sh.sync_client_areas(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_select_favorites(move || {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.select_favorites();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_select(move |token| {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.select_album_by_token(token);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_create_submitted(move |name| {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.create_album(name.as_str());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_rename_submitted(move |token, new_name| {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.rename_album_by_token(token, new_name.as_str());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_delete_requested(move |token| {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.delete_album_by_token(token);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_preview_tile_clicked(move |idx| {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.toggle_preview_tile(idx);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_remove_selected(move || {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.remove_selected_from_album();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_album_move_selected_to_recycle_bin(move || {
            if let Ok(mut albums) = sh.albums.try_borrow_mut() {
                albums.move_selected_to_recycle_bin();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_albums(&w);
            }
        });
    }

    // M2 Metadata Editor callbacks (`metadata-editor.slint`, shared with viewer drawer).
    {
        let sh = shell.clone();
        ui.on_metadata_editor_toggled(move |open| {
            if !open
                && let Ok(mut meta) = sh.metadata.try_borrow_mut()
                && meta.intercept_if_dirty(PendingMetaAction::CloseFullEditor)
            {
                drop(meta);
                if let Some(w) = sh.ui.upgrade() {
                    w.set_metadata_editor_open(true);
                    sh.sync_metadata(&w);
                    sh.sync_client_areas(&w);
                }
                return;
            }
            if let Some(w) = sh.ui.upgrade() {
                if open {
                    sh.sync_metadata(&w);
                }
                sh.sync_client_areas(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_search_changed(move |q| {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.set_search_query(q.to_string());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_filter_changed(move |mode| {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.set_filter_mode(slint_meta_filter_to_api(mode));
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_toggle_section(move |key| {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.toggle_section(key.as_str());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_field_edited(move |tag_id, value| {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.edit_field(tag_id.as_str(), value.to_string());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_reset_field(move |tag_id| {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.reset_field(tag_id.as_str());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_toggle_xmp_sidecar(move |enabled| {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.set_write_xmp_sidecar(enabled);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_rotate_left(move || {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                let _ = meta.request_rotate(RotationStep::Ccw90);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_rotate_right(move || {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                let _ = meta.request_rotate(RotationStep::Cw90);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_batch_requested(move || {
            sh.open_batch_time_for_active();
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_time_shift_requested(move || {
            sh.open_batch_time_for_active();
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_save_requested(move || {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                let _ = meta.request_save();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_cancel_requested(move || {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.cancel_edits();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_save_and_continue(move || {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                let _ = meta.save_and_continue();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_discard_and_continue(move || {
            let action = sh
                .metadata
                .try_borrow_mut()
                .ok()
                .and_then(|mut meta| meta.discard_and_continue());
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
            if let Some(action) = action {
                sh.execute_pending_meta_action(action);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_meta_keep_editing(move || {
            if let Ok(mut meta) = sh.metadata.try_borrow_mut() {
                meta.keep_editing();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_metadata(&w);
            }
        });
    }

    // M2 Batch Time Shift dialog callbacks (`batch-time-dialog.slint`).
    {
        let sh = shell.clone();
        ui.on_batch_time_params_changed(move |pos, hrs, mins, reassign_tz, tz| {
            if let Ok(mut bt) = sh.batch_time.try_borrow_mut() {
                bt.update_params(
                    pos,
                    hrs.to_string(),
                    mins.to_string(),
                    reassign_tz,
                    tz.to_string(),
                );
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_batch_time(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_batch_time_cancel_requested(move || {
            if let Ok(mut bt) = sh.batch_time.try_borrow_mut() {
                bt.close();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_batch_time(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_batch_time_apply_requested(move || {
            let (Some(db_path), Some(bk_dir)) =
                (sh.library_db_path.clone(), sh.backups_dir.clone())
            else {
                let msg = match sh.locale {
                    UiLocale::ZhCn => "图库数据库不可用。",
                    UiLocale::En => "Library database is unavailable.",
                };
                let toast = sh
                    .batch_time
                    .try_borrow_mut()
                    .ok()
                    .map(|mut bt| bt.finish_apply(Err(msg.to_owned())));
                if let Some(w) = sh.ui.upgrade() {
                    sh.sync_batch_time(&w);
                    if let Some(t) = toast {
                        w.set_status_text(SharedString::from(t));
                    }
                }
                return;
            };
            let req = sh
                .batch_time
                .try_borrow_mut()
                .ok()
                .and_then(|mut bt| bt.build_apply_request());
            let Some(req) = req else {
                return;
            };
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_batch_time(&w);
            }
            let locale = sh.locale;
            if let Ok(handle) = thread::Builder::new()
                .name("albumen-batch-time".to_string())
                .spawn(move || {
                    let result = run_apply_time_shift_job(locale, db_path, bk_dir, req);
                    let ok = result.is_ok();
                    let _ = slint::invoke_from_event_loop(move || {
                        with_shell(|s| {
                            let toast = s
                                .batch_time
                                .try_borrow_mut()
                                .ok()
                                .map(|mut bt| bt.finish_apply(result));
                            if let Some(w) = s.ui.upgrade() {
                                s.sync_batch_time(&w);
                                if let Some(t) = toast {
                                    w.set_status_text(SharedString::from(t));
                                }
                            }
                            if ok
                                && let Ok(meta) = s.metadata.try_borrow()
                                && !meta.has_dirty_edits()
                                && let Some(target) = meta.active_target().cloned()
                            {
                                drop(meta);
                                s.request_metadata_for_path(&target.path);
                            }
                        });
                    });
                })
            {
                sh.track_bg_task(handle);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_batch_time_undo_requested(move || {
            let (Some(db_path), Some(bk_dir)) =
                (sh.library_db_path.clone(), sh.backups_dir.clone())
            else {
                return;
            };
            let hashes = sh
                .batch_time
                .try_borrow_mut()
                .ok()
                .and_then(|mut bt| bt.begin_undo());
            let Some(hashes) = hashes else {
                return;
            };
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_batch_time(&w);
            }
            let locale = sh.locale;
            if let Ok(handle) = thread::Builder::new()
                .name("albumen-batch-time-undo".to_string())
                .spawn(move || {
                    let result = run_undo_time_shift_job(locale, db_path, bk_dir, hashes);
                    let ok = result.is_ok();
                    let _ = slint::invoke_from_event_loop(move || {
                        with_shell(|s| {
                            let toast = s
                                .batch_time
                                .try_borrow_mut()
                                .ok()
                                .map(|mut bt| bt.finish_undo(result));
                            if let Some(w) = s.ui.upgrade() {
                                s.sync_batch_time(&w);
                                if let Some(t) = toast {
                                    w.set_status_text(SharedString::from(t));
                                }
                            }
                            if ok
                                && let Ok(meta) = s.metadata.try_borrow()
                                && !meta.has_dirty_edits()
                                && let Some(target) = meta.active_target().cloned()
                            {
                                drop(meta);
                                s.request_metadata_for_path(&target.path);
                            }
                        });
                    });
                })
            {
                sh.track_bg_task(handle);
            }
        });
    }

    // M3 Instant Search view callbacks (`search-view.slint`).
    {
        let sh = shell.clone();
        ui.on_search_view_selected(move |open| {
            if open && let Ok(mut search) = sh.search.try_borrow_mut() {
                search.on_view_opened();
            }
            if let Some(w) = sh.ui.upgrade() {
                if open {
                    sh.sync_search(&w, false);
                }
                sh.sync_client_areas(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_search_query_changed(move |q| {
            if let Ok(mut search) = sh.search.try_borrow_mut() {
                search.set_query_text(q.to_string());
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_search(&w, false);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_search_filters_changed(move || {
            let Some(w) = sh.ui.upgrade() else {
                return;
            };
            let inputs = SearchFilterInputs {
                query: w.get_search_query().to_string(),
                date_from: w.get_search_date_from().to_string(),
                date_to: w.get_search_date_to().to_string(),
                camera_make: w.get_search_camera_make().to_string(),
                camera_model: w.get_search_camera_model().to_string(),
                lens_model: w.get_search_lens_model().to_string(),
                folder_prefix: w.get_search_folder_prefix().to_string(),
                min_rating: w.get_search_min_rating(),
                media_kind_index: w.get_search_media_kind_index(),
                time_confidence_index: w.get_search_time_confidence_index(),
                include_offline: w.get_search_include_offline(),
            };
            if let Ok(mut search) = sh.search.try_borrow_mut() {
                search.update_filters(inputs);
            }
            sh.sync_search(&w, false);
        });
    }
    {
        let sh = shell.clone();
        ui.on_search_clear_filters(move || {
            if let Ok(mut search) = sh.search.try_borrow_mut() {
                search.clear_filters();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_search(&w, true);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_search_result_clicked(move |idx| {
            if let Ok(mut search) = sh.search.try_borrow_mut() {
                search.request_open_result(idx);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_search(&w, false);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_search_load_more(move || {
            if let Ok(mut search) = sh.search.try_borrow_mut() {
                search.load_more();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_search(&w, false);
            }
        });
    }

    // M3 Duplicates & Visually Similar view callbacks (`dedupe-view.slint`).
    {
        let sh = shell.clone();
        ui.on_dedupe_view_selected(move |open| {
            if let Some(w) = sh.ui.upgrade() {
                if open {
                    sh.sync_dedupe(&w);
                }
                sh.sync_client_areas(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_mode_changed(move |mode| {
            let tab = match mode {
                DedupeMode::Exact => DedupeTabMode::Exact,
                DedupeMode::Similar => DedupeTabMode::Similar,
            };
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.set_mode(tab);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_threshold_changed(move |t| {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.set_threshold(t);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_include_offline_changed(move |on| {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.set_include_offline(on);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_scan_requested(move || {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.request_scan();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_keep_member_clicked(move |g, m| {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.keep_member_clicked(g, m);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_toggle_recycle_clicked(move |g, m| {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.toggle_recycle_clicked(g, m);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_auto_select_duplicates(move || {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.auto_select_duplicates();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_clear_selection(move || {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.clear_selection();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_recycle_selected_confirmed(move || {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.request_recycle_selected();
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
            }
        });
    }
    {
        let sh = shell.clone();
        ui.on_dedupe_member_preview_clicked(move |g, m| {
            if let Ok(mut dedupe) = sh.dedupe.try_borrow_mut() {
                dedupe.request_preview(g, m);
            }
            if let Some(w) = sh.ui.upgrade() {
                sh.sync_dedupe(&w);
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
        assert!(opts.theme_explicit);
        assert!(opts.reduced_motion);
        assert_eq!(opts.locale, Some(UiLocale::ZhCn));
        assert!(opts.locale_warning.is_none());
        assert!(opts.open_file.is_none());
    }

    #[test]
    fn cli_parse_accepts_single_positional_file_and_rejects_bad_flags() {
        let with_file =
            CliOptions::parse_from(args(&["--theme", "dark", r"C:\Photos\shot.jpg"])).unwrap();
        assert_eq!(
            with_file.open_file,
            Some(PathBuf::from(r"C:\Photos\shot.jpg"))
        );
        assert!(CliOptions::parse_from(args(&["a.jpg", "b.jpg"])).is_err());
        let movie = CliOptions::parse_from(args(&["--smoke-test", "clip.MP4"])).unwrap();
        assert!(
            movie
                .open_file
                .is_some_and(|p| p.is_absolute() && is_video(&p))
        );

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
