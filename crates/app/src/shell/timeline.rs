//! Timeline grid input. The grid controller updates its own Slint models.
#![forbid(unsafe_code)]

use albumen_core_api::pointer::scroll_source;
use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::grid::GridController;
use crate::{AppWindow, GridState};

impl AppShell {
    fn update_grid(&self, change: impl FnOnce(&mut GridController)) {
        if let Ok(mut grid) = self.grid.try_borrow_mut() {
            change(&mut grid);
        }
    }

    pub(crate) fn calm_grid(&self) {
        self.update_grid(GridController::calm);
    }
}

fn with_grid(change: impl FnOnce(&mut GridController)) {
    with_shell(|shell| shell.update_grid(change));
}

/// Like [`with_grid`] for input that may change the selection.
fn select(change: impl FnOnce(&mut GridController)) {
    with_shell(|shell| {
        shell.update_grid(change);
        shell.selection_changed();
    });
}

pub(super) fn wire(ui: &AppWindow) {
    let grid = ui.global::<GridState>();
    grid.on_scroll(|delta| with_grid(|g| g.on_scroll(f64::from(delta), scroll_source())));
    grid.on_zoom_wheel(|delta| with_grid(|g| g.on_zoom_wheel(f64::from(delta), scroll_source())));
    grid.on_pinch(|factor| with_grid(|g| g.on_pinch(factor)));
    grid.on_pinch_ended(|| with_grid(GridController::on_pinch_ended));
    grid.on_glide(|| with_grid(GridController::on_glide));
    grid.on_viewport_resized(|w, h| {
        with_shell(|shell| {
            shell.update_grid(|g| g.on_viewport_resized(f64::from(w), f64::from(h)));
            shell.with_ui(|shell, ui| {
                shell.chrome.sync_maximized_state(ui);
                shell.sync_client_areas(ui);
            });
        });
    });
    grid.on_scrub_to(|ratio| {
        with_shell(|shell| {
            if let Ok(mut grid) = shell.grid.try_borrow_mut() {
                grid.on_scrub_to(f64::from(ratio), &shell.grid);
            }
        });
    });
    grid.on_scrub_state_changed(|dragging| with_grid(|g| g.on_scrub_state_changed(dragging)));
    grid.on_tile_clicked(|idx, ctrl, shift| {
        let mut open = None;
        select(|g| open = g.on_tile_clicked(idx, ctrl, shift));
        if let Some(index) = open {
            with_shell(|shell| shell.open_grid_item(index));
        }
    });
    grid.on_tile_pressed(|idx| with_shell(|shell| shell.expect_grid_item(idx)));
    grid.on_quick_view(|idx| {
        with_shell(|shell| {
            let focused = || {
                let grid = shell.grid.try_borrow().ok()?;
                (grid.item_count() > 0).then(|| grid.focused_index())
            };
            if let Some(index) = usize::try_from(idx).ok().or_else(focused) {
                shell.quick_view(index);
            }
        });
    });
    grid.on_quick_view_at(|x, y| {
        with_shell(|shell| {
            let at = shell.grid.try_borrow().ok();
            if let Some(index) = at.and_then(|grid| grid.item_at(x.into(), y.into())) {
                shell.quick_view(index);
            }
        });
    });
    grid.on_end_quick_view(|| with_shell(AppShell::end_quick_view));
    grid.on_prepare_menu(|idx| with_shell(|shell| shell.prepare_menu(idx)));
    grid.on_go_back(|| with_shell(AppShell::go_back));
    grid.on_move_focus(|dx, dy, _, shift| select(|g| g.on_move_focus(dx, dy, shift)));
    grid.on_page_focus(|dir, _, shift| select(|g| g.on_page_focus(dir, shift)));
    grid.on_home_focus(|_, shift| select(|g| g.on_home_focus(shift)));
    grid.on_end_focus(|_, shift| select(|g| g.on_end_focus(shift)));
    grid.on_activate_focused(|| {
        with_shell(|shell| {
            let focused = shell
                .grid
                .try_borrow()
                .ok()
                .filter(|g| g.item_count() > 0)
                .map(|g| g.focused_index());
            if let Some(index) = focused {
                shell.open_grid_item(index);
            }
        });
    });
    grid.on_select_all(|| select(GridController::on_select_all));
    grid.on_clear_selection(|| select(GridController::on_clear_selection));
    grid.on_zoom_density(|delta| with_grid(|g| g.on_zoom_density(delta)));
}
