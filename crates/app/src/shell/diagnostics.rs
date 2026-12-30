//! Diagnostics export panel.
#![forbid(unsafe_code)]

use albumen_core_api::diag_bundle::export_diagnostic_zip;
use albumen_core_api::shell_integration::open_folder;

use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::diagnostics::DiagnosticsController;
use crate::{AppWindow, DiagnosticsState};

impl AppShell {
    fn update_diag(&self, change: impl FnOnce(&mut DiagnosticsController)) {
        self.update(
            &self.diag,
            |diag| {
                if let Some(diag) = diag {
                    change(diag);
                }
            },
            Self::sync_diag,
        );
    }

    pub(super) fn sync_diag(&self, ui: &AppWindow) {
        let Ok(state) = self
            .diag
            .try_borrow()
            .map(|d| d.as_ref().map(|d| d.state().clone()))
        else {
            return;
        };
        if let Some(state) = state {
            let global = ui.global::<DiagnosticsState>();
            global.set_exporting(state.exporting);
            global.set_status(state.status_message.into());
            global.set_status_is_error(state.status_is_error);
        }
    }

    fn export_diagnostics(&self, include_minidump: bool) {
        let mut request = None;
        self.update_diag(|d| request = d.begin_export(include_minidump));
        if let Some((options, zip)) = request {
            self.spawn_task(
                "albumen-diag-export",
                move || export_diagnostic_zip(&options, &zip).map_err(|e| e.to_string()),
                |shell, result| shell.update_diag(|d| d.finish_export(result)),
            );
        }
    }

    fn open_logs(&self) {
        self.update_diag(|d| {
            if let Err(err) = open_folder(d.logs_dir()) {
                d.set_status_error(format!("Failed to open logs folder: {err}"));
            }
        });
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<DiagnosticsState>();
    state.on_export(|| {
        with_shell(|shell| {
            shell.with_ui(|shell, ui| {
                shell.export_diagnostics(ui.global::<DiagnosticsState>().get_include_dump());
            });
        });
    });
    state.on_open_logs(|| with_shell(AppShell::open_logs));
}
