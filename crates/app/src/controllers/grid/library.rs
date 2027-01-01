//! Following the library while it changes.
//!
//! A scan moves photos to the place where they belong. What the user is looking at, the
//! focus and the selection stay with the same photos.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use albumen_core_api::model::{ByteRange, FileId, VolumeId};
use albumen_core_api::{AlbumSummary, Collection, CoreHandle, FolderSummary, TimelineSection};

use super::*;

/// How many neighbours may take the place of a photo that is gone.
const NEIGHBOURS: usize = 256;

pub(super) fn section_spans(core: &CoreHandle) -> Vec<SectionSpan> {
    core.sections()
        .iter()
        .map(|section| SectionSpan {
            section_index: section.section_index,
            first_item_index: section.first_item_index,
            item_count: section.item_count,
        })
        .collect()
}

impl GridController {
    pub(crate) fn is_library(&self) -> bool {
        self.core.as_ref().is_some_and(CoreHandle::is_library)
    }

    pub(crate) fn local_path(&self, idx: usize) -> Option<PathBuf> {
        self.core.as_ref()?.local_path(idx)
    }

    /// A file of the library, even if it is not part of what is shown.
    pub(crate) fn local_path_of(&self, id: FileId) -> Option<PathBuf> {
        self.core.as_ref()?.local_path_of(id)
    }

    /// The newest photos of an album or folder and how many there are.
    pub(crate) fn peek(&self, collection: Collection, count: usize) -> (Vec<TimelineItem>, usize) {
        let core = self.core.as_ref();
        core.map_or_else(Default::default, |core| core.peek(collection, count))
    }

    /// Files directly in a folder that belong to the library, by their name.
    pub(crate) fn files_in(&self, dir: &Path) -> HashMap<String, FileId> {
        let core = self.core.as_ref();
        core.map_or_else(HashMap::new, |core| core.files_in(dir))
    }

    /// A photo of the library, even if it is not part of what is shown.
    pub(crate) fn library_item(&self, id: FileId) -> Option<TimelineItem> {
        self.core.as_ref()?.item(id)
    }

    /// The newest photos of the whole library, not only of what is shown.
    #[cfg(test)]
    pub(crate) fn newest_items(&self, count: usize) -> Vec<TimelineItem> {
        let core = self.core.as_ref();
        core.map_or_else(Vec::new, |core| core.newest_items(count))
    }

    /// The movie that belongs to a Live Photo: its file, and where it is in it.
    pub(crate) fn live_clip(&self, id: FileId) -> Option<(PathBuf, Option<ByteRange>)> {
        self.core.as_ref()?.live_clip(id)
    }

    pub(crate) fn item_id(&self, idx: usize) -> Option<FileId> {
        self.core.as_ref()?.query_item_ids(idx, 1).pop()
    }

    pub(crate) fn sections(&self) -> Vec<TimelineSection> {
        let core = self.core.as_ref();
        core.map_or_else(Vec::new, |core| core.sections().to_vec())
    }

    /// Year and month of the photos at the top of the view.
    pub(crate) fn visible_month(&self) -> Option<(i16, u8)> {
        let item = self.layout.anchor_at(self.scroll_y)?.item;
        let section = self.layout.section_for_item(item)?.section_index;
        let sections = self.core.as_ref()?.sections();
        let section = sections.get(section as usize)?;
        Some((section.year, section.month))
    }

    /// Scrolls so that the day of a photo begins at the top of the view.
    pub(crate) fn show_from(&mut self, idx: usize) {
        let Some(section) = self.layout.section_for_item(idx) else {
            return;
        };
        let by = section.y_start - self.scroll_y;
        self.on_scroll_by(by);
    }

    pub(crate) fn index_of(&self, id: FileId) -> Option<usize> {
        self.core.as_ref()?.index_of(id)
    }

    pub(crate) fn send(&self, command: CoreCommand) {
        if let Some(core) = &self.core {
            core.send(command);
        }
    }

    /// Shows another library from its beginning. Returns the one before, whose threads end
    /// when it is dropped. That may take a moment.
    pub(crate) fn replace_library(&mut self, core: CoreHandle) -> Option<CoreHandle> {
        let before = self.core.replace(core);
        self.thumb_cache.clear();
        self.start_over(0.0);
        before
    }

    /// Lets go of pictures that nobody has looked at for a while. Those in view stay, also while
    /// another page is shown, and so do those of the timeline while an album is open. Coming back
    /// would show an empty page for a moment otherwise. Only `all` drops them too.
    pub(crate) fn rest(&mut self, all: bool) {
        if !all {
            let known = [&self.visible_ids, &self.prefetch_ids, &self.timeline_ids];
            self.thumb_cache
                .retain(|id, _| known.iter().any(|ids| ids.contains(&id)));
            return;
        }
        self.timeline_ids.clear();
        self.is_resting = true;
        self.cancel_pending();
        self.thumb_cache.clear();
        self.page_cache = Vec::new();
        self.visible_ids.clear();
        self.slot_for_item.clear();
        self.item_for_slot.clear();
        self.item_index_for_slot.clear();
        self.free_slots.clear();
        // The renderer keeps the textures of tiles that exist, even if they are hidden.
        self.tile_pool.clear();
    }

    /// Fills the grid again before it is shown.
    pub(crate) fn wake(&mut self) {
        if std::mem::take(&mut self.is_resting) {
            self.arrive();
            self.sync_viewport(true);
            self.tell_loading();
        }
    }

    /// Shows a part of the library. The timeline is found again where it was left.
    pub(crate) fn open(&mut self, collection: Collection) {
        let Some(core) = &mut self.core else {
            return;
        };
        let to_timeline = collection == Collection::All;
        let was_timeline = *core.collection() == Collection::All;
        if !core.open(collection) {
            return;
        }
        if was_timeline {
            self.timeline_scroll = self.scroll_y;
            self.timeline_ids = std::mem::take(&mut self.visible_ids);
        } else if to_timeline {
            self.timeline_ids.clear();
        }
        self.start_over(if to_timeline {
            self.timeline_scroll
        } else {
            0.0
        });
    }

    fn start_over(&mut self, scroll_y: f64) {
        self.invalidate_slots_for_relayout(true);
        self.page_cache.clear();
        self.selected.clear();
        self.selection_anchor = None;
        self.focused_index = 0;
        self.scroll_y = 0.0;
        self.origin_y = 0.0;
        self.reflow_anchor = None;
        self.arrive();
        self.show_sections();
        if scroll_y > 0.0 {
            self.on_scroll_by(scroll_y);
        }
        self.tell_loading();
    }

    /// Other photos come in together, once most of their pictures are there.
    fn arrive(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let state = ui.global::<GridState>();
            state.set_place(state.get_place().wrapping_add(1));
        }
    }

    pub(super) fn tell_loading(&self) {
        let mut visible = self.visible_ids.iter();
        let is_loading = visible.any(|id| self.in_flight.contains_key(id));
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<GridState>().set_loading(is_loading);
        }
    }

    pub(crate) fn albums(&self) -> Vec<AlbumSummary> {
        self.core.as_ref().map_or_else(Vec::new, CoreHandle::albums)
    }

    pub(crate) fn favorites_count(&self) -> usize {
        self.core.as_ref().map_or(0, |core| core.favorites().0)
    }

    pub(crate) fn highest_rating(&self) -> i8 {
        self.core.as_ref().map_or(0, CoreHandle::highest_rating)
    }

    pub(crate) fn root_folders(&self) -> Vec<FolderSummary> {
        let core = self.core.as_ref();
        core.map_or_else(Vec::new, CoreHandle::root_folders)
    }

    pub(crate) fn subfolders(&self, root: VolumeId, dir: &str) -> Vec<FolderSummary> {
        let core = self.core.as_ref();
        core.map_or_else(Vec::new, |core| core.subfolders(root, dir))
    }

    pub(crate) fn folder_tree(&self) -> Vec<FolderSummary> {
        let core = self.core.as_ref();
        core.map_or_else(Vec::new, CoreHandle::folder_tree)
    }

    pub(crate) fn selected_count(&self) -> usize {
        self.selected.len()
    }

    /// Every selected photo, from the newest to the oldest.
    pub(crate) fn selected_items(&self) -> Vec<TimelineItem> {
        self.selected
            .iter()
            .filter_map(|index| self.item_for_index(index))
            .collect()
    }

    /// Position of the selected photo if there is just one.
    pub(crate) fn only_selected(&self) -> Option<usize> {
        (self.selected_count() == 1).then(|| self.selected.iter().next())?
    }

    pub(crate) fn selected_ids(&self) -> Vec<FileId> {
        let Some(core) = &self.core else {
            return Vec::new();
        };
        self.selected
            .iter()
            .flat_map(|index| core.query_item_ids(index, 1))
            .collect()
    }

    /// Whether every selected photo is a favorite. Looks at some of a large selection.
    pub(crate) fn selection_is_favorite(&self) -> bool {
        let mut some = self.selected.iter().take(2_000);
        some.all(|index| self.is_favorite(index))
    }

    pub(crate) fn are_favorites(&self, items: &[FileId]) -> bool {
        let mut some = items.iter().take(2_000);
        some.all(|&id| {
            self.index_of(id)
                .is_some_and(|index| self.is_favorite(index))
        })
    }

    pub(crate) fn is_favorite(&self, index: usize) -> bool {
        self.item_for_index(index)
            .is_some_and(|item| item.is_favorite)
    }

    /// Photos around `index` that can be opened, in the order in which they are shown.
    pub(crate) fn local_paths_around(&self, index: usize, reach: usize) -> Vec<(FileId, PathBuf)> {
        let Some(core) = &self.core else {
            return Vec::new();
        };
        let start = index.saturating_sub(reach);
        core.query_item_ids(start, 2 * reach + 1)
            .into_iter()
            .zip(start..)
            .filter_map(|(id, index)| Some((id, core.local_path(index)?)))
            .collect()
    }

    /// Shows the newest state of the library in place.
    pub(super) fn refresh_library(&mut self) {
        let Some(core) = &mut self.core else {
            return;
        };
        let scroll = self
            .reflow_anchor
            .or_else(|| self.layout.anchor_at(self.scroll_y))
            // At the top, new photos should come into view.
            .filter(|_| self.scroll_y > 1.0);
        let around = |index: usize| core.query_item_ids(index, NEIGHBOURS);
        let scroll_ids = scroll.map_or_else(Vec::new, |anchor| around(anchor.item));
        // Nothing was chosen yet, so the focus waits at the first photo.
        let untouched = self.focused_index == 0 && self.selected.is_empty();
        let focus_ids = if untouched {
            Vec::new()
        } else {
            around(self.focused_index)
        };
        let selection_anchor = self
            .selection_anchor
            .and_then(|index| core.query_item_ids(index, 1).pop());
        let selected: Vec<FileId> = self
            .selected
            .iter()
            .flat_map(|index| core.query_item_ids(index, 1))
            .collect();

        let Some(change) = core.refresh() else {
            return;
        };
        let find = |ids: &[FileId]| ids.iter().find_map(|&id| core.index_of(id));
        self.reflow_anchor = scroll
            .zip(find(&scroll_ids))
            .map(|(anchor, item)| anchor.moved_to(item));
        self.focused_index = find(&focus_ids).unwrap_or(0);
        self.selection_anchor = selection_anchor.and_then(|id| core.index_of(id));
        self.selected = selected
            .into_iter()
            .filter_map(|id| core.index_of(id))
            .collect();
        self.thumb_cache.retain(|id, picture| {
            if change.changes_picture(id) {
                // It stays until the new one arrives, like a picture of another size.
                picture.target_px = 0;
            }
            change.has_picture(id)
        });

        self.page_cache.clear();
        // Pictures that were missing before may exist now.
        self.cancel_pending();
        self.show_sections();
    }

    /// Lays out the current sections at the remembered scroll position.
    fn show_sections(&mut self) {
        let Some(core) = &self.core else {
            return;
        };
        self.section_spans = section_spans(core);
        let count = core.item_count();
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<GridState>().set_item_count(count_i32(count));
        }
        if self.viewport_width > 0.0 && self.viewport_height > 0.0 {
            let anchor = self.reflow_anchor;
            if anchor.is_none() {
                self.scroll_y = 0.0;
            }
            self.reflow(Reflow::Rearrange);
            // Without an anchor of its own, the view starts at the top again.
            self.reflow_anchor = anchor;
            self.sync_viewport(true);
        }
    }
}
