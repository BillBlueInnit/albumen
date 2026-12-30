//! What the settings show, so that a size can be judged and tried: a strip and one picture for
//! a quick look. They are not photos of the user.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};

use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use super::scenery::{SCENERIES, paint, picture};
use super::viewer::{clear_image, push_source_rect, set_preview};
use super::{AppShell, count_i32, with_shell};
use crate::controllers::viewer::SourceRect;
use crate::{AppWindow, SettingsState, StripItem, ViewerState};

/// Pictures on each side of the one in the middle of the strip.
const REACH: usize = 20;
/// The landscape for the quick look, and its sizes in the settings and in the window.
const LANDSCAPE: usize = 1;
const SMALL: (u32, u32) = (384, 256);
const LARGE: (u32, u32) = (1620, 1080);

#[derive(Default)]
pub(super) struct Sample {
    large: RefCell<Option<Image>>,
    /// Where the quick look has to go back to.
    tile: Cell<Option<SourceRect>>,
}

impl Sample {
    pub(super) fn take_tile(&self) -> Option<SourceRect> {
        self.tile.take()
    }
}

impl AppShell {
    pub(super) fn show_samples(&self, ui: &AppWindow) {
        let state = ui.global::<SettingsState>();
        if state.get_has_sample() {
            return;
        }
        let side = (64. * ui.window().scale_factor()).ceil() as u32;
        let pictures: Vec<Image> = (0..SCENERIES).map(|i| picture(i, side, side)).collect();
        let strip = (0..=2 * REACH).map(|slot| StripItem {
            valid: true,
            at: count_i32(slot) - count_i32(REACH),
            has_image: true,
            image: pictures[(slot * 3 + LANDSCAPE) % SCENERIES].clone(),
            is_video: false,
            label: SharedString::default(),
        });
        state.set_strip(ModelRc::new(VecModel::from_iter(strip)));
        state.set_strip_reach(count_i32(REACH));
        state.set_sample(picture(LANDSCAPE, SMALL.0, SMALL.1));
        state.set_has_sample(true);
        // Large enough for the whole window, which takes a moment.
        self.spawn_task(
            "albumen-sample",
            || paint(LANDSCAPE, LARGE.0, LARGE.1),
            |shell, pixels| {
                shell.with_ui(|shell, ui| {
                    // The settings may have been left again.
                    if ui.global::<SettingsState>().get_has_sample() {
                        shell.sample.large.replace(Some(Image::from_rgba8(pixels)));
                    }
                });
            },
        );
    }

    /// Nothing is kept for a page that is not there.
    pub(super) fn drop_samples(&self, ui: &AppWindow) {
        let state = ui.global::<SettingsState>();
        if state.get_has_sample() {
            state.set_has_sample(false);
            state.set_sample(Image::default());
            state.set_strip(ModelRc::default());
            self.sample.large.take();
        }
    }

    /// The same quick look as in the library. It grows out of `tile`.
    fn look_at_sample(&self, tile: SourceRect) {
        self.with_ui(|shell, ui| {
            let state = ui.global::<ViewerState>();
            let small = ui.global::<SettingsState>().get_sample();
            if state.get_open() || small.size().width == 0 {
                return;
            }
            shell.viewer_clear_timer.stop();
            shell.video.close(ui);
            shell.leave_folder();
            shell.viewer_items.borrow_mut().clear();
            state.set_is_live(false);
            push_source_rect(ui, tile);
            clear_image(ui);
            set_preview(ui, Some(small));
            if let Some(large) = shell.sample.large.borrow().as_ref() {
                state.set_image(large.clone());
                state.set_has_image(true);
            }
            state.set_quick(true);
            state.set_filename(shell.locale.get().pick("Sample photo", "示例照片").into());
            state.set_position(SharedString::default());
            state.set_in_library(false);
            state.set_status(SharedString::default());
            shell.sample.tile.set(Some(tile));
            state.set_open(true);
            shell.sync_client_areas(ui);
        });
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<SettingsState>();
    state.on_look_at_sample(|x, y, width, height| {
        let tile = SourceRect {
            x,
            y,
            width,
            height,
        };
        with_shell(|shell| shell.look_at_sample(tile));
    });
    state.on_end_look(|| with_shell(AppShell::end_quick_view));
}
