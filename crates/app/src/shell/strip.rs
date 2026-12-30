//! The row of small pictures below an open photo (`filmstrip.slint`).
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use albumen_core_api::model::{FileId, MediaKind};
use albumen_core_api::{CoreCommand, PREVIEW_GENERATION, STRIP_GENERATION, ThumbnailPixels};
use slint::{ComponentHandle, Image, Model, ModelRc, VecModel};

use super::{AppShell, count_i32, with_shell};
use crate::controllers::grid::{GridController, image_from_pixels};
use crate::{AppWindow, StripItem, ViewerState};

/// Pictures on each side of the open photo. More than fit, so that none is missing while
/// the strip glides.
const REACH: usize = 20;
/// Every picture keeps its slot while it is near, so it moves instead of being replaced.
const SLOTS: usize = 2 * REACH + 1;
/// Size of the open photo's picture, the largest one.
const PICTURE_SIZE: f32 = 64.0;
/// Less than 5 MB of pictures.
const MAX_PICTURES: usize = 200;
/// Shorter side of a stored thumbnail, which shows a passing photo well enough.
const PREVIEW_PX: u16 = 384;
/// Previews on each side of the open photo that are loaded ahead.
const PREVIEW_REACH: usize = 3;
/// About 10 MB of previews.
const MAX_PREVIEWS: usize = 12;

pub(super) struct Strip {
    model: Rc<VecModel<StripItem>>,
    /// What each slot shows.
    slots: RefCell<Vec<Option<FileId>>>,
    pictures: RefCell<HashMap<FileId, Image>>,
    /// What was asked for last. Everything else that was still waiting is forgotten.
    asked: RefCell<HashSet<FileId>>,
    /// Stand-ins for the photos around the open one, larger than those in the strip.
    previews: RefCell<HashMap<FileId, Image>>,
    /// Position in the library that counts as zero. Small numbers stay precise.
    base: Cell<Option<usize>>,
}

impl Default for Strip {
    fn default() -> Self {
        Self {
            model: Rc::new(VecModel::from(vec![StripItem::default(); SLOTS])),
            slots: RefCell::new(vec![None; SLOTS]),
            pictures: RefCell::default(),
            asked: RefCell::default(),
            previews: RefCell::default(),
            base: Cell::new(None),
        }
    }
}

impl Strip {
    /// The next photo is not reached by moving, so the strip does not glide to it.
    pub(super) fn start_over(&self) {
        self.base.set(None);
    }

    /// The best picture there is of a photo that has not been decoded.
    pub(super) fn stand_in(&self, id: FileId) -> Option<Image> {
        let preview = self.previews.borrow().get(&id).cloned();
        preview.or_else(|| self.pictures.borrow().get(&id).cloned())
    }

    /// Lets go of the large pictures.
    pub(super) fn forget_previews(&self) {
        self.previews.borrow_mut().clear();
    }
}

/// Position that slot `slot` shows while `current` is open.
fn position_of(slot: usize, current: usize, count: usize) -> Option<usize> {
    let first = current.saturating_sub(REACH);
    let position = first + (slot + SLOTS - first % SLOTS) % SLOTS;
    (position < count && position <= current + REACH).then_some(position)
}

impl AppShell {
    /// Shows the newest photos, so that the settings page can show what a size looks like.
    pub(super) fn preview_strip(&self, ui: &AppWindow) {
        if let Ok(grid) = self.grid.try_borrow() {
            self.strip.start_over();
            self.fill_strip(ui, &grid, (grid.item_count() / 2).min(REACH));
        }
    }

    pub(super) fn fill_strip(&self, ui: &AppWindow, grid: &GridController, current: usize) {
        let state = ui.global::<ViewerState>();
        let strip = &self.strip;
        if strip.base.get().is_none() {
            state.set_strip(ModelRc::from(strip.model.clone()));
        }
        state.set_strip_glides(strip.base.get().is_some());
        let base = strip.base.get().unwrap_or(current);
        strip.base.set(Some(base));
        let offset = |position: usize| count_i32(position) - count_i32(base);

        let count = grid.item_count();
        let mut wanted = Vec::new();
        for slot in 0..SLOTS {
            let position = position_of(slot, current, count);
            let item =
                position.and_then(|position| Some((position, grid.item_for_index(position)?)));
            let row = item
                .as_ref()
                .map_or_else(StripItem::default, |(position, item)| {
                    let picture = strip.pictures.borrow().get(&item.id).cloned();
                    if picture.is_none() {
                        wanted.push((position.abs_diff(current), item.id));
                    }
                    StripItem {
                        valid: true,
                        at: offset(*position),
                        has_image: picture.is_some(),
                        image: picture.unwrap_or_default(),
                        is_video: item.kind == MediaKind::Video,
                        label: item.filename.as_str().into(),
                    }
                });
            strip.slots.borrow_mut()[slot] = item.map(|(_, item)| item.id);
            if strip.model.row_data(slot).as_ref() != Some(&row) {
                strip.model.set_row_data(slot, row);
            }
        }
        state.set_strip_place(offset(current));
        let (before, after) = self
            .viewer
            .try_borrow()
            .map_or((0, 0), |viewer| viewer.siblings_around());
        state.set_strip_first(offset(current.saturating_sub(before)));
        state.set_strip_last(offset((current + after).min(count.saturating_sub(1))));
        state.set_has_strip(count > 1);

        let mut asked = strip.asked.borrow_mut();
        if wanted.iter().any(|(_, id)| !asked.contains(id)) {
            wanted.sort_unstable();
            *asked = wanted.iter().map(|&(_, id)| id).collect();
            grid.send(CoreCommand::ReplacePictures {
                items: wanted.into_iter().map(|(_, id)| id).collect(),
                px: (PICTURE_SIZE * ui.window().scale_factor()).ceil() as u16,
                generation: STRIP_GENERATION,
            });
        }
    }

    pub(super) fn strip_picture_loaded(&self, pixels: &ThumbnailPixels) {
        let strip = &self.strip;
        let Some(image) = image_from_pixels(pixels) else {
            return;
        };
        let id = pixels.item_id;
        let slot = strip
            .slots
            .borrow()
            .iter()
            .position(|&shown| shown == Some(id));
        if let Some(slot) = slot
            && let Some(mut row) = strip.model.row_data(slot)
        {
            row.image = image.clone();
            row.has_image = true;
            strip.model.set_row_data(slot, row);
        }
        let mut pictures = strip.pictures.borrow_mut();
        if pictures.len() >= MAX_PICTURES {
            let slots = strip.slots.borrow();
            pictures.retain(|&id, _| slots.contains(&Some(id)));
        }
        pictures.insert(id, image);
    }

    /// Loads stand-ins for the photo at `current` and those next to it, the closest first.
    pub(super) fn load_previews(&self, current: usize) {
        let Ok(grid) = self.grid.try_borrow() else {
            return;
        };
        let first = current.saturating_sub(PREVIEW_REACH);
        let mut near: Vec<(usize, FileId)> = (first..=current + PREVIEW_REACH)
            .filter_map(|position| Some((position.abs_diff(current), grid.item_id(position)?)))
            .collect();
        near.sort_unstable();
        let mut previews = self.strip.previews.borrow_mut();
        if previews.len() > MAX_PREVIEWS - near.len() {
            previews.retain(|id, _| near.iter().any(|(_, near)| near == id));
        }
        let items: Vec<FileId> = near.into_iter().map(|(_, id)| id).collect();
        let items: Vec<FileId> = items
            .into_iter()
            .filter(|id| !previews.contains_key(id))
            .collect();
        if !items.is_empty() {
            grid.send(CoreCommand::ReplacePictures {
                items,
                px: PREVIEW_PX,
                generation: PREVIEW_GENERATION,
            });
        }
    }

    pub(super) fn preview_loaded(&self, pixels: &ThumbnailPixels) {
        let Some(open) = self.viewer_item() else {
            return;
        };
        let Some(image) = image_from_pixels(pixels) else {
            return;
        };
        if open == pixels.item_id {
            self.with_ui(|_, ui| super::viewer::show_stand_in(ui, &image));
        }
        let mut previews = self.strip.previews.borrow_mut();
        previews.insert(pixels.item_id, image);
    }

    /// Opens the photo at `at`, counted like the pictures in the strip.
    fn open_from_strip(&self, at: i32) {
        if let Some(distance) = self.distance_in_strip(at) {
            self.navigate_viewer(distance);
        }
    }

    /// The strip is pulled along, and the photo at `at` is in the middle now.
    fn skim_to(&self, at: i32) {
        if let Some(distance) = self.distance_in_strip(at) {
            self.skim_viewer(distance);
        }
    }

    fn distance_in_strip(&self, at: i32) -> Option<isize> {
        self.strip.base.get().and_then(|base| {
            let position = base.checked_add_signed(isize::try_from(at).ok()?)?;
            let path = self.grid.try_borrow().ok()?.local_path(position)?;
            self.viewer.try_borrow().ok()?.distance_to(&path)
        })
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.on_open_from_strip(|at| with_shell(|shell| shell.open_from_strip(at)));
    state.on_skim_to(|at| with_shell(|shell| shell.skim_to(at)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photos_keep_their_slot_while_the_strip_moves() {
        let slots = |current: usize, count: usize| -> Vec<Option<usize>> {
            (0..SLOTS)
                .map(|slot| position_of(slot, current, count))
                .collect()
        };
        for current in [0, 5, 20, 21, 100, 999] {
            let mut shown: Vec<usize> = slots(current, 1_000).into_iter().flatten().collect();
            shown.sort_unstable();
            let expected: Vec<usize> =
                (current.saturating_sub(REACH)..=(current + REACH).min(999)).collect();
            assert_eq!(shown, expected, "{current}");
        }
        let (before, after) = (slots(100, 1_000), slots(101, 1_000));
        let changed = before.iter().zip(&after).filter(|(a, b)| a != b).count();
        assert_eq!(changed, 1);
        assert_eq!(slots(0, 1).into_iter().flatten().count(), 1);
    }
}
