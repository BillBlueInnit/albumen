//! Cloud download confirmation overlay (M1 WP2, ADR 0007).
#![forbid(unsafe_code)]

use albumen_core_api::cloud::{CloudHydrationController, HydrationState};
use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::cloud::{HydrationUiPhase, map_hydration_state};
use crate::{AppWindow, CloudState, HydrationOverlayPhase};

impl AppShell {
    fn update_hydration(&self, change: impl FnOnce(&mut CloudHydrationController)) {
        self.update(&self.hydration, change, Self::sync_hydration);
    }

    pub(super) fn sync_hydration(&self, ui: &AppWindow) {
        let Ok(view) = self
            .hydration
            .try_borrow()
            .map(|h| map_hydration_state(h.state()))
        else {
            return;
        };
        let state = ui.global::<CloudState>();
        state.set_phase(match view.phase {
            _ if !view.visible => HydrationOverlayPhase::Hidden,
            HydrationUiPhase::Hidden => HydrationOverlayPhase::Hidden,
            HydrationUiPhase::Confirm => HydrationOverlayPhase::Confirm,
            HydrationUiPhase::Downloading => HydrationOverlayPhase::Downloading,
            HydrationUiPhase::Ready => HydrationOverlayPhase::Ready,
            HydrationUiPhase::Failed => HydrationOverlayPhase::Failed,
            HydrationUiPhase::Cancelled => HydrationOverlayPhase::Cancelled,
        });
        state.set_size_label(view.size_label.into());
        state.set_has_progress(view.has_progress);
        state.set_percent(view.progress_pct);
        state.set_error(view.error_reason.into());
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<CloudState>();
    state.on_download(|| {
        with_shell(|shell| {
            shell.update_hydration(|h| {
                if let HydrationState::ConfirmRequired { file_id, .. } = *h.state() {
                    let _ = h.confirm_download(file_id);
                }
            });
        });
    });
    state.on_cancel(|| {
        with_shell(|shell| {
            shell.update_hydration(|h| {
                let _ = h.cancel();
            });
        });
    });
    state.on_dismiss(|| with_shell(|shell| shell.update_hydration(|h| h.dismiss())));
}
