//! UI-thread composition root. [`AppShell`] owns one controller per feature and
//! connects them to the Slint window.
//!
//! Each submodule covers one feature with three parts: `wire` registers its Slint
//! callbacks, `sync_*` pushes controller state to the window, and `*_done` receives
//! worker results. Callbacks reach the shell through [`with_shell`], so the window
//! never holds a reference that would keep the controllers alive.
#![forbid(unsafe_code)]

mod album_look;
mod batch_info;
mod batch_time;
mod browse;
mod dedupe;
mod diagnostics;
pub(crate) mod editor;
mod folders;
mod hydration;
mod library;
mod metadata;
mod peek;
mod periods;
mod sample;
mod scenery;
mod search;
mod settings;
mod storage;
mod strip;
mod timeline;
mod touchpad;
mod video;
mod viewer;
mod viewer_folder;
mod window;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use albumen_core_api::SelfWriteSuppressor;
use albumen_core_api::cloud::CloudHydrationController;
use albumen_core_api::metadata_api::TagLocale;
use albumen_core_api::model::FileId;
use albumen_core_api::paths::AppPaths;
use albumen_core_api::{closing, updater};
use slint::{SharedString, Timer};

use crate::AppWindow;
use crate::chrome::AppChrome;
use crate::controllers::batch_time::BatchTimeController;
use crate::controllers::dedupe::DedupeController;
use crate::controllers::diagnostics::DiagnosticsController;
use crate::controllers::grid::GridController;
use crate::controllers::metadata::MetadataController;
use crate::controllers::search::SearchController;
use crate::controllers::settings::SettingsController;
use crate::controllers::video::VideoController;
use crate::controllers::viewer::ViewerController;
use crate::event_bridge::EventBridge;
use crate::format::UiLocale;

#[cfg(test)]
pub(crate) use editor::plot;
pub(crate) use settings::{backdrop_to_slint, theme_mode};
pub(crate) use viewer::decode_done;

thread_local! {
    static ACTIVE_SHELL: RefCell<Option<Rc<AppShell>>> = const { RefCell::new(None) };
}

/// Runs `f` with the live shell. Does nothing before startup, after shutdown, or
/// on any thread other than the UI thread.
pub(crate) fn with_shell(f: impl FnOnce(&AppShell)) {
    let shell = ACTIVE_SHELL.with(|slot| slot.try_borrow().ok()?.clone());
    if let Some(shell) = shell {
        f(&shell);
    }
}

fn tag_locale(locale: UiLocale) -> TagLocale {
    match locale {
        UiLocale::ZhCn => TagLocale::ZhCn,
        UiLocale::En => TagLocale::En,
    }
}

/// Builds the callback a worker uses to hand its result to the UI thread.
fn on_ui<T: Send + 'static>(done: fn(&AppShell, T)) -> Arc<dyn Fn(T) + Send + Sync> {
    Arc::new(move |result| {
        let _ = slint::invoke_from_event_loop(move || with_shell(|shell| done(shell, result)));
    })
}

/// Everything startup resolved before the feature controllers exist.
pub(crate) struct ShellInit {
    pub grid: Rc<RefCell<GridController>>,
    pub bridge: Arc<EventBridge>,
    pub viewer: ViewerController,
    pub settings: Option<SettingsController>,
    pub chrome: Rc<AppChrome>,
    pub paths: Option<AppPaths>,
    pub exe_path: Option<PathBuf>,
    pub renderer: &'static str,
    pub locale: UiLocale,
}

pub(crate) struct AppShell {
    ui: slint::Weak<AppWindow>,
    locale: Cell<UiLocale>,
    paths: Option<AppPaths>,
    exe_path: Option<PathBuf>,
    chrome: Rc<AppChrome>,
    restart_after_exit: Cell<bool>,
    picking_folder: Cell<bool>,
    index_candidate: RefCell<Option<PathBuf>>,

    grid: Rc<RefCell<GridController>>,
    bridge: Arc<EventBridge>,
    library_events: RefCell<Option<JoinHandle<()>>>,
    scan: RefCell<library::ScanReport>,
    browse: browse::Browse,
    folders: folders::Folders,
    periods: periods::PeriodView,

    viewer: RefCell<ViewerController>,
    video: VideoController,
    /// Photos of the library that the open viewer can go to.
    viewer_items: RefCell<HashMap<PathBuf, FileId>>,
    /// Where the open photo is from, unless that is the library.
    viewer_folder: RefCell<Option<viewer_folder::OpenFolder>>,
    /// The open Live Photo starts to move as soon as it is there.
    plays_when_shown: Cell<bool>,
    strip: strip::Strip,
    sample: sample::Sample,
    look: album_look::Look,
    peek: peek::Peek,
    viewer_clear_timer: Timer,
    viewer_nav_timer: Timer,
    viewer_reduce_timer: Timer,
    monitor_timer: Timer,
    skim: viewer::Skim,
    gestures: RefCell<viewer::Gestures>,
    swipe_timer: Timer,
    touchpad: touchpad::Touchpad,

    settings: RefCell<Option<SettingsController>>,
    diag: RefCell<Option<DiagnosticsController>>,
    hydration: RefCell<CloudHydrationController>,
    metadata: RefCell<MetadataController>,
    batch_time: RefCell<BatchTimeController>,
    editor: editor::Session,
    batch_info: batch_info::BatchInfo,
    search: RefCell<SearchController>,
    dedupe: RefCell<DedupeController>,
    dedupe_rows: RefCell<dedupe::Rows>,

    tasks: RefCell<Vec<JoinHandle<()>>>,
}

impl AppShell {
    /// Creates the controllers, registers every callback and pushes initial state.
    /// No worker thread starts until its feature is first used.
    pub(crate) fn install(ui: &AppWindow, init: ShellInit) {
        let ShellInit {
            grid,
            bridge,
            viewer,
            settings,
            chrome,
            paths,
            exe_path,
            renderer,
            locale,
        } = init;
        let library_db = paths.as_ref().map(AppPaths::library_db_path);
        let backups = paths.as_ref().map(AppPaths::backups_dir);
        let index_db = paths.as_ref().map(AppPaths::index_db_path);
        let journal = paths.as_ref().map(AppPaths::poison_journal_path);

        let mut metadata = MetadataController::new(tag_locale(locale));
        metadata.configure_worker(
            library_db,
            backups,
            Arc::new(SelfWriteSuppressor::new()),
            on_ui(Self::metadata_done),
        );
        let mut search = SearchController::new(locale, index_db.clone());
        search.configure_worker(on_ui(Self::search_done));
        let mut dedupe = DedupeController::new(locale, index_db);
        dedupe.configure_worker(on_ui(Self::dedupe_done));
        let diag = paths.as_ref().map(|paths| {
            DiagnosticsController::new(
                paths.logs_dir(),
                paths.crashes_dir(),
                Some(paths.config_path()),
                renderer,
            )
        });

        ACTIVE_SHELL.set(Some(Rc::new(Self {
            ui: slint::ComponentHandle::as_weak(ui),
            locale: Cell::new(locale),
            paths,
            exe_path,
            chrome,
            restart_after_exit: Cell::new(false),
            picking_folder: Cell::new(false),
            index_candidate: RefCell::default(),
            grid,
            bridge,
            library_events: RefCell::new(None),
            scan: RefCell::default(),
            browse: browse::Browse::default(),
            folders: folders::Folders::default(),
            periods: periods::PeriodView::default(),
            viewer: RefCell::new(viewer),
            video: VideoController::new(journal, video::wake_ui),
            viewer_items: RefCell::default(),
            viewer_folder: RefCell::default(),
            plays_when_shown: Cell::default(),
            strip: strip::Strip::default(),
            sample: sample::Sample::default(),
            look: album_look::Look::default(),
            peek: peek::Peek::default(),
            viewer_clear_timer: Timer::default(),
            viewer_nav_timer: Timer::default(),
            viewer_reduce_timer: Timer::default(),
            monitor_timer: Timer::default(),
            skim: viewer::Skim::default(),
            gestures: RefCell::default(),
            swipe_timer: Timer::default(),
            touchpad: touchpad::Touchpad::default(),
            settings: RefCell::new(settings),
            diag: RefCell::new(diag),
            hydration: RefCell::new(CloudHydrationController::new()),
            metadata: RefCell::new(metadata),
            batch_time: RefCell::new(BatchTimeController::new(locale)),
            editor: editor::Session::default(),
            batch_info: batch_info::BatchInfo::default(),
            search: RefCell::new(search),
            dedupe: RefCell::new(dedupe),
            dedupe_rows: RefCell::default(),
            tasks: RefCell::new(Vec::new()),
        })));
        with_shell(|shell| {
            shell.set_software_rendering(renderer == "software");
            slint::ComponentHandle::global::<crate::Metrics>(ui)
                .set_software(renderer == "software");
            shell.sync_all(ui);
        });
        wire(ui);
        with_shell(|shell| {
            let last = std::cell::Cell::new(None);
            let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            shell.monitor_timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(600),
                move || {
                    with_shell(|shell| {
                        shell.with_ui(|shell, ui| {
                            use slint::ComponentHandle;
                            use std::sync::atomic::Ordering;
                            if ui.window().is_minimized() || busy.load(Ordering::Acquire) {
                                return;
                            }
                            let pos = ui.window().position();
                            let size = ui.window().size();
                            let center = (
                                pos.x.saturating_add((size.width / 2) as i32),
                                pos.y.saturating_add((size.height / 2) as i32),
                            );
                            if last.replace(Some(center)) == Some(center) {
                                return;
                            }
                            let hwnd =
                                crate::chrome::extract_win32_hwnd(ui.window()).unwrap_or_default();
                            busy.store(true, Ordering::Release);
                            let finished = busy.clone();
                            shell.look_up(
                                "albumen-color",
                                move || {
                                    albumen_core_api::appearance::update_monitor(
                                        hwnd, center.0, center.1,
                                    )
                                },
                                move |shell, changed| {
                                    finished.store(false, Ordering::Release);
                                    if changed {
                                        shell.monitor_changed();
                                    }
                                },
                            );
                        })
                    });
                },
            );
        });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Self::follow_desktop_appearance();
    }

    /// Everything on screen changes to another language at once.
    pub(super) fn change_language(&self, locale: UiLocale) {
        if self.locale.replace(locale) == locale {
            return;
        }
        self.with_ui(|shell, ui| {
            crate::chrome::apply_language(ui, locale);
            if let Ok(mut grid) = shell.grid.try_borrow_mut() {
                grid.set_locale(locale);
            }
            shell.batch_time.borrow_mut().set_locale(locale);
            shell.dedupe.borrow_mut().set_locale(locale);
            shell.metadata.borrow_mut().set_locale(tag_locale(locale));
            shell.search.borrow_mut().set_locale(locale);
            shell.sync_all(ui);
        });
        self.show_place();
    }

    fn sync_all(&self, ui: &AppWindow) {
        self.sync_settings(ui);
        self.sync_scan();
        self.sync_diag(ui);
        self.sync_hydration(ui);
        self.sync_metadata(ui);
        self.sync_batch_time(ui);
        self.sync_search(ui);
        self.sync_dedupe(ui);
        self.sync_client_areas(ui);
        self.chrome.sync_maximized_state(ui);
    }

    /// Stops every worker and detaches the shell. Returns the executable to start
    /// next when the user asked to restart into an update.
    pub(crate) fn close() -> Option<PathBuf> {
        Self::close_within(None)
    }

    /// Like [`Self::close`], but the process ends after `limit` even if something hangs. Only what
    /// the user has asked to be written may take longer.
    pub(crate) fn close_within(limit: Option<Duration>) -> Option<PathBuf> {
        let shell = ACTIVE_SHELL.take()?;
        // It uses the connection of the window, which is still open.
        shell.touchpad.stop();
        shell.swipe_timer.stop();
        shell.viewer_clear_timer.stop();
        shell.viewer_nav_timer.stop();
        shell.viewer_reduce_timer.stop();
        shell.monitor_timer.stop();
        shell.skim.stop();
        shell.peek.stop();
        shell.browse.stop();
        shell.stop_info();
        for task in shell.tasks.take() {
            let _ = task.join();
        }
        shell.metadata.borrow_mut().shutdown();
        updater::stop();
        if let Some(limit) = limit {
            closing::exit_within(limit);
        }
        closing::step("duplicates");
        shell.dedupe.borrow_mut().shutdown();
        closing::step("search");
        shell.search.borrow_mut().shutdown();
        closing::step("decoder");
        shell.viewer.borrow_mut().shutdown();
        closing::step("video");
        shell.video.shutdown();
        closing::step("window frame");
        shell.chrome.detach();
        closing::step("library");
        shell.grid.borrow_mut().shutdown();
        if let Some(events) = shell.library_events.take() {
            let _ = events.join();
        }
        closing::step("the rest");
        shell
            .restart_after_exit
            .get()
            .then(|| shell.exe_path.clone())
            .flatten()
    }

    /// Changes one controller, then pushes its state to the window. The borrow ends
    /// first because Slint setters can call back into the shell.
    fn update<C>(
        &self,
        controller: &RefCell<C>,
        change: impl FnOnce(&mut C),
        sync: impl FnOnce(&Self, &AppWindow),
    ) {
        if let Ok(mut controller) = controller.try_borrow_mut() {
            change(&mut controller);
        }
        self.with_ui(sync);
    }

    fn with_ui(&self, f: impl FnOnce(&Self, &AppWindow)) {
        if let Some(ui) = self.ui.upgrade() {
            f(self, &ui);
        }
    }

    fn set_status(&self, text: impl Into<SharedString>) {
        self.with_ui(|_, ui| ui.set_status_text(text.into()));
    }

    /// Runs `work` on its own thread and `done` with its result on the UI thread. It writes
    /// something, so [`Self::close`] waits until it is done.
    fn spawn_task<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&Self, T) + Send + 'static,
    ) {
        if let Some(task) = start_task(name, work, done) {
            let mut tasks = self.tasks.borrow_mut();
            tasks.retain(|t| !t.is_finished());
            tasks.push(task);
        }
    }

    /// The same for work that only finds something out or asks another program. It can wait for a
    /// network or a drive that does not answer, so nobody waits for it when the app closes.
    fn look_up<T: Send + 'static>(
        &self,
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&Self, T) + Send + 'static,
    ) {
        drop(start_task(name, work, done));
    }
}

fn start_task<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&AppShell, T) + Send + 'static,
) -> Option<JoinHandle<()>> {
    let run = move || {
        let result = work();
        let _ = slint::invoke_from_event_loop(move || with_shell(|shell| done(shell, result)));
    };
    thread::Builder::new().name(name.to_owned()).spawn(run).ok()
}

fn wire(ui: &AppWindow) {
    window::wire(ui);
    timeline::wire(ui);
    browse::wire(ui);
    folders::wire(ui);
    periods::wire(ui);
    peek::wire(ui);
    settings::wire(ui);
    storage::wire(ui);
    batch_info::wire(ui);
    editor::wire(ui);
    diagnostics::wire(ui);
    strip::wire(ui);
    viewer::wire(ui);
    video::wire(ui);
    hydration::wire(ui);
    metadata::wire(ui);
    batch_time::wire(ui);
    search::wire(ui);
    dedupe::wire(ui);
}

/// Slint `int` properties are 32-bit.
fn count_i32(count: usize) -> i32 {
    i32::try_from(count).unwrap_or(i32::MAX)
}
