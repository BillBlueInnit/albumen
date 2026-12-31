//! Window frame, title bar hit areas and top-level view switching.
#![forbid(unsafe_code)]

use std::cell::Cell;

use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::chrome::{AppChrome, TITLEBAR_HEIGHT_PX, TitleBarClientRect};
use crate::controllers::viewer::ViewerController;
use crate::launch::ipc_client::LaunchRequest;
use crate::{AppWindow, ViewerState};

/// The screen whose colors are used.
#[derive(Default)]
pub(super) struct Screen {
    /// Middle of the window when it was looked for.
    center: Cell<Option<(i32, i32)>>,
    is_looking: Cell<bool>,
}

impl AppShell {
    /// The window is on another screen, or that has other settings.
    pub(crate) fn screen_changed(&self) {
        self.screen.center.set(None);
        self.check_screen();
        self.light_again();
    }

    /// Decodes for the colors of another screen if the window was moved there. Windows tells when
    /// that happens. Elsewhere, whoever moves a window comes back to it with the pointer.
    fn check_screen(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let window = ui.window();
        if window.is_minimized() || self.screen.is_looking.get() {
            return;
        }
        let (place, size) = (window.position(), window.size());
        let center = (
            place.x.saturating_add((size.width / 2) as i32),
            place.y.saturating_add((size.height / 2) as i32),
        );
        if self.screen.center.replace(Some(center)) == Some(center) {
            return;
        }
        let hwnd = crate::chrome::extract_win32_hwnd(window).unwrap_or_default();
        self.screen.is_looking.set(true);
        self.look_up(
            "albumen-color",
            move || albumen_core_api::appearance::update_monitor(hwnd, center.0, center.1),
            |shell, changed| {
                shell.screen.is_looking.set(false);
                if changed {
                    shell.monitor_changed();
                }
                // It may have moved on in the meantime.
                shell.check_screen();
            },
        );
    }

    /// Refreshes native `WM_NCHITTEST` client areas directly from the exact
    /// spans reported by `AppWindow` (`UX-01` / `arch C-01`).
    pub(super) fn sync_client_areas(&self, ui: &AppWindow) {
        let fullscreen = ui.window().is_fullscreen();
        ui.global::<ViewerState>().set_fullscreen(fullscreen);
        self.chrome.set_fullscreen(fullscreen);
        set_client_areas(
            &self.chrome,
            [
                (ui.get_client_left_x(), ui.get_client_left_w()),
                (ui.get_client_right_x(), ui.get_client_right_w()),
            ],
        );
    }

    /// Finishes the native frame once the window is on screen.
    pub(crate) fn window_shown(&self) {
        self.with_ui(|shell, ui| {
            let _ = shell.chrome.try_attach_native_theme(ui);
            shell.chrome.sync_maximized_state(ui);
            shell.sync_client_areas(ui);
        });
        self.update_viewport(false, ViewerController::window_ready);
        self.listen_to_touchpad();
        self.check_screen();
    }

    /// Handles a file or focus request forwarded by a second launch.
    pub(crate) fn handle_launch(&self, request: LaunchRequest) {
        match request.path {
            Some(path) => self.open_path(path),
            None => self.with_ui(|_, ui| {
                ui.window().set_minimized(false);
                let _ = ui.show();
            }),
        }
        #[cfg(target_os = "linux")]
        if let Some(token) = request.activation_token {
            self.with_ui(|_, ui| {
                let handle = ui.window().window_handle();
                albumen_core_api::ipc::activate_window(&handle, &handle, &token);
            });
        }
    }

    /// The system tells neither about its colors nor when the window is there, so both are
    /// looked at. That costs nothing that could be measured.
    #[cfg(target_os = "macos")]
    pub(super) fn follow_desktop_appearance() {
        use albumen_core_api::appearance::{query_os_appearance, use_unified_title_bar};

        const WINDOW: std::time::Duration = std::time::Duration::from_millis(10);
        const COLORS: std::time::Duration = std::time::Duration::from_secs(2);
        thread_local! {
            static TIMERS: [slint::Timer; 2] = std::array::from_fn(|_| slint::Timer::default());
        }
        TIMERS.with(|[window, colors]| {
            window.start(slint::TimerMode::Repeated, WINDOW, || {
                let mut is_done = false;
                with_shell(|shell| {
                    shell.with_ui(|_, ui| {
                        is_done = use_unified_title_bar(&ui.window().window_handle())
                    });
                });
                if is_done {
                    TIMERS.with(|[window, _]| window.stop());
                }
            });
            let mut last = query_os_appearance();
            colors.start(slint::TimerMode::Repeated, COLORS, move || {
                let now = query_os_appearance();
                if now != last {
                    last = now;
                    with_shell(|shell| {
                        shell.with_ui(|shell, ui| shell.chrome.apply_os_appearance(ui, now));
                    });
                }
            });
        });
    }

    /// Follows the desktop when its color scheme, contrast or accent changes.
    #[cfg(target_os = "linux")]
    pub(super) fn follow_desktop_appearance() {
        albumen_core_api::appearance::on_desktop_change(|appearance| {
            let _ = slint::invoke_from_event_loop(move || {
                with_shell(|shell| {
                    shell.with_ui(|shell, ui| shell.chrome.apply_os_appearance(ui, appearance));
                });
            });
        });
    }
}

fn set_client_areas(chrome: &AppChrome, spans: [(f32, f32); 2]) {
    let rects: Vec<_> = spans
        .into_iter()
        .filter(|&(_, width)| width > 0.0)
        .map(|(x, width)| TitleBarClientRect {
            x,
            y: 0.0,
            width,
            height: TITLEBAR_HEIGHT_PX,
        })
        .collect();
    chrome.set_client_areas(&rects);
}

pub(super) fn wire(ui: &AppWindow) {
    ui.on_pointer_came(|| with_shell(AppShell::check_screen));
    ui.on_client_areas_changed(|| {
        with_shell(|shell| shell.with_ui(AppShell::sync_client_areas));
    });
}
