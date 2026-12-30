//! The row of small pictures below an open photo (`filmstrip.slint`).
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use albumen_core_api::model::{FileId, MediaKind};
use albumen_core_api::{CoreCommand, STRIP_GENERATION, ThumbnailPixels};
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

pub(super) struct Strip {
    model: Rc<VecModel<StripItem>>,
    /// What each slot shows.
    slots: RefCell<Vec<Option<FileId>>>,
    pictures: RefCell<HashMap<FileId, Image>>,
    asked: RefCell<HashSet<FileId>>,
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
            base: Cell::new(None),
        }
    }
}

impl Strip {
    /// The next photo is not reached by moving, so the strip does not glide to it.
    pub(super) fn start_over(&self) {
        self.base.set(None);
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
                    if picture.is_none() && strip.asked.borrow_mut().insert(item.id) {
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
        state.set_has_strip(count > 1);

        if !wanted.is_empty() {
            wanted.sort_unstable();
            grid.send(CoreCommand::LoadPictures {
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
            strip
                .asked
                .borrow_mut()
                .retain(|&id| pictures.contains_key(&id) || slots.contains(&Some(id)));
        }
        pictures.insert(id, image);
    }

    /// Opens the photo at `at`, counted like the pictures in the strip.
    fn open_from_strip(&self, at: i32) {
        let distance = self.strip.base.get().and_then(|base| {
            let position = base.checked_add_signed(isize::try_from(at).ok()?)?;
            let path = self.grid.try_borrow().ok()?.local_path(position)?;
            self.viewer.try_borrow().ok()?.distance_to(&path)
        });
        if let Some(distance) = distance {
            self.navigate_viewer(distance);
        }
    }
}

pub(super) fn wire(ui: &AppWindow) {
    ui.global::<ViewerState>()
        .on_open_from_strip(|at| with_shell(|shell| shell.open_from_strip(at)));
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
