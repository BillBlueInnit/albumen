//! The photo in the settings that a quick look can be tried on.
#![forbid(unsafe_code)]

use std::cell::Cell;

use albumen_core_api::model::{FileId, MediaKind};
use albumen_core_api::{CoreCommand, PREVIEW_GENERATION, ThumbnailPixels};
use slint::{ComponentHandle, Image};

use super::{AppShell, with_shell};
use crate::controllers::grid::GridController;
use crate::controllers::viewer::SourceRect;
use crate::{AppWindow, SettingsState};

/// Among how many of the newest photos one is looked for that can be opened.
const NEWEST: usize = 60;
/// Shorter side of the picture.
const PICTURE_PX: u16 = 384;

#[derive(Default)]
pub(super) struct Sample(Cell<Option<FileId>>);

impl AppShell {
    /// Takes the newest photo whose file is there.
    pub(super) fn show_sample(&self, ui: &AppWindow, grid: &GridController) {
        let newest = grid.newest_items(NEWEST).into_iter().find(|item| {
            item.kind != MediaKind::Video
                && !item.is_offline
                && !item.is_cloud_placeholder
                && grid.local_path_of(item.id).is_some()
        });
        let id = newest.map(|item| item.id);
        let state = ui.global::<SettingsState>();
        if self.sample.0.replace(id) == id && (id.is_none() || state.get_has_sample()) {
            return;
        }
        state.set_has_sample(false);
        state.set_sample(Image::default());
        if let Some(id) = id {
            grid.send(CoreCommand::ReplacePictures {
                items: vec![id],
                px: PICTURE_PX,
                generation: PREVIEW_GENERATION,
            });
        }
    }

    pub(super) fn sample_loaded(&self, pixels: &ThumbnailPixels, image: &Image) {
        if self.sample.0.get() == Some(pixels.item_id) {
            self.with_ui(|_, ui| {
                let state = ui.global::<SettingsState>();
                state.set_sample(image.clone());
                state.set_has_sample(true);
            });
        }
    }

    /// The same quick look as in the library. It grows out of `tile`.
    fn look_at_sample(&self, tile: SourceRect) {
        let path = self.sample.0.get().and_then(|id| {
            let grid = self.grid.try_borrow().ok()?;
            Some((id, grid.local_path_of(id)?))
        });
        if let Some((id, path)) = path
            && let Some(ui) = self.ui.upgrade()
        {
            let picture = ui.global::<SettingsState>().get_sample();
            self.look_at(id, path, tile, picture);
        }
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
