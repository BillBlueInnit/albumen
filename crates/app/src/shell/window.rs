//! Window frame, title bar hit areas and top-level view switching.
#![forbid(unsafe_code)]

use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::chrome::{AppChrome, CAPTION_BUTTON_WIDTH_PX, TITLEBAR_HEIGHT_PX, TitleBarClientRect};
use crate::ipc_client::LaunchRequest;
use crate::{AppWindow, ViewerState};

impl AppShell {
    /// Refreshes native `WM_NCHITTEST` client areas directly from the exact
    /// spans reported by `AppWindow` (`UX-01` / `arch C-01`).
    pub(super) fn sync_client_areas(&self, ui: &AppWindow) {
        let fullscreen = ui.window().is_fullscreen();
        ui.set_is_fullscreen(fullscreen);
        ui.global::<ViewerState>().set_fullscreen(fullscreen);
        ui.global::<ViewerState>()
            .set_caption_inset(if cfg!(windows) && !fullscreen {
                3.0 * CAPTION_BUTTON_WIDTH_PX
            } else {
                0.0
            });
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
    ui.on_client_areas_changed(|| {
        with_shell(|shell| shell.with_ui(AppShell::sync_client_areas));
    });
}
