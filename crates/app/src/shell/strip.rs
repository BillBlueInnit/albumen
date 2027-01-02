//! The row of small pictures below an open photo (`filmstrip.slint`).
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use albumen_core_api::model::FileId;
use albumen_core_api::viewer::is_video;
use albumen_core_api::{CoreCommand, PREVIEW_GENERATION, STRIP_GENERATION, ThumbnailPixels};
#[cfg(test)]
use albumen_core_api::{TimelineItem, model::MediaKind};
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
const PREVIEW_REACH: usize = 8;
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
    /// Origin in the viewer's frozen sequence. Small numbers stay precise.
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

    /// The picture may be there the next time it is needed.
    pub(super) fn picture_failed(&self, id: FileId) {
        self.asked.borrow_mut().remove(&id);
    }

    /// Another library takes the place of the one that was asked for pictures.
    pub(super) fn forget_library(&self) {
        self.start_over();
        self.asked.borrow_mut().clear();
        self.pictures.borrow_mut().clear();
        self.forget_previews();
    }

    /// Keeps only the pictures that are shown.
    pub(super) fn rest(&self) {
        let slots = self.slots.borrow();
        let mut pictures = self.pictures.borrow_mut();
        pictures.retain(|&id, _| slots.contains(&Some(id)));
    }

    /// Lets go of the large pictures.
    pub(super) fn forget_previews(&self) {
        self.previews.borrow_mut().clear();
    }
}

/// One of the photos in the strip.
struct Picture {
    id: FileId,
    is_video: bool,
    label: String,
}

#[cfg(test)]
impl From<TimelineItem> for Picture {
    fn from(item: TimelineItem) -> Self {
        Self {
            id: item.id,
            is_video: item.kind == MediaKind::Video,
            label: item.filename,
        }
    }
}

/// Position that slot `slot` shows while `current` is open.
fn position_of(slot: usize, current: usize, count: usize) -> Option<usize> {
    let first = current.saturating_sub(REACH);
    let position = first + (slot + SLOTS - first % SLOTS) % SLOTS;
    (position < count && position <= current + REACH).then_some(position)
}

impl AppShell {
    /// The newest photos, to test how pictures get into the strip.
    #[cfg(test)]
    pub(crate) fn show_newest_strip(&self) {
        self.with_ui(|shell, ui| {
            let grid = shell.grid.borrow();
            let newest = grid.newest_items(SLOTS);
            let middle = newest.len() / 2;
            shell.strip.start_over();
            shell.show_strip(ui, &grid, middle, newest.len(), |at| {
                newest.get(at).cloned().map(Picture::from)
            });
        });
    }

    /// A refreshed grid can have a different order and include offline rows.
    /// Both library and folder sessions use the same sequence as the arrow keys.
    pub(super) fn fill_strip(&self, ui: &AppWindow, grid: &GridController) {
        let place = self
            .viewer
            .try_borrow()
            .map(|viewer| (viewer.current_index(), viewer.sibling_count()));
        let Ok((current, count)) = place else { return };
        if count < 2 || ui.global::<ViewerState>().get_strip_size() == 0 {
            return ui.global::<ViewerState>().set_has_strip(false);
        }
        self.show_strip(ui, grid, current, count, |at| {
            let (id, path) = self.picture_near(at)?;
            let label = path.file_name()?.to_string_lossy().into_owned();
            Some(Picture {
                id,
                is_video: is_video(&path),
                label,
            })
        });
    }

    fn show_strip(
        &self,
        ui: &AppWindow,
        grid: &GridController,
        current: usize,
        count: usize,
        picture_at: impl Fn(usize) -> Option<Picture>,
    ) {
        let state = ui.global::<ViewerState>();
        let strip = &self.strip;
        if strip.base.get().is_none() {
            state.set_strip(ModelRc::from(strip.model.clone()));
        }
        state.set_strip_glides(strip.base.get().is_some());
        let base = strip.base.get().unwrap_or(current);
        strip.base.set(Some(base));
        let offset = |position: usize| count_i32(position) - count_i32(base);

        let mut wanted = Vec::new();
        for slot in 0..SLOTS {
            let position = position_of(slot, current, count);
            let item = position.and_then(|position| Some((position, picture_at(position)?)));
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
                        is_video: item.is_video,
                        label: item.label.as_str().into(),
                    }
                });
            strip.slots.borrow_mut()[slot] = item.map(|(_, item)| item.id);
            if strip.model.row_data(slot).as_ref() != Some(&row) {
                strip.model.set_row_data(slot, row);
            }
        }
        state.set_strip_place(offset(current));
        state.set_strip_first(offset(0));
        state.set_strip_last(offset(count.saturating_sub(1)));
        state.set_has_strip(count > 1);

        let mut asked = strip.asked.borrow_mut();
        // Keep pictures that are still on the way. Replacing the request on every
        // step cancelled thumbnails the strip still needed, so a long drag stayed blank.
        let mut fresh: Vec<_> = wanted
            .into_iter()
            .filter(|(_, id)| !asked.contains(id))
            .collect();
        if !fresh.is_empty() {
            fresh.sort_unstable();
            asked.extend(fresh.iter().map(|&(_, id)| id));
            grid.send(CoreCommand::LoadPictures {
                items: fresh.into_iter().map(|(_, id)| id).collect(),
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
        strip.asked.borrow_mut().remove(&id);
    }

    /// Loads stand-ins for the photo at `current` and those next to it, the closest first.
    pub(super) fn load_previews(&self, current: usize, id_at: impl Fn(usize) -> Option<FileId>) {
        let Ok(grid) = self.grid.try_borrow() else {
            return;
        };
        let first = current.saturating_sub(PREVIEW_REACH);
        let mut near: Vec<(usize, FileId)> = (first..=current + PREVIEW_REACH)
            .filter_map(|position| Some((position.abs_diff(current), id_at(position)?)))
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
            // A later page must not cancel the preview the current turn is waiting for.
            grid.send(CoreCommand::LoadPictures {
                items,
                px: PREVIEW_PX,
                generation: PREVIEW_GENERATION,
            });
        }
    }

    pub(super) fn preview_loaded(&self, pixels: &ThumbnailPixels) {
        let open = self.viewer.try_borrow().ok().and_then(|viewer| {
            let path = viewer.is_open().then(|| viewer.current_path())??;
            self.picture_id(path)
        });
        let Some(open) = open else {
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
            let viewer = self.viewer.try_borrow().ok()?;
            viewer.siblings().get(position)?;
            position.checked_signed_diff(viewer.current_index())
        })
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.on_open_from_strip(|at| with_shell(|shell| shell.open_from_strip(at)));
    state.on_skim_to(|at| with_shell(|shell| shell.skim_to(at)));
    state.on_touchpad_coasting(albumen_core_api::pointer::touchpad_coasting);
    state.on_touchpad_held(albumen_core_api::pointer::touchpad_held);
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
