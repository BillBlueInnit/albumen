//! What is known about a photo, next to the grid and next to an open photo
//! (`metadata-editor.slint`).
#![forbid(unsafe_code)]

use std::path::Path;

use albumen_core_api::metadata_api::{MetadataFilterMode as ApiFilter, RotationStep};
use albumen_core_api::model::ImageFormat;
use albumen_core_api::{ScanScope, TimelineItem};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{AppShell, count_i32, with_shell};
use crate::controllers::metadata::{
    ActiveMetaTarget, MetaWorkerOutcome, MetadataController, PendingMetaAction,
};
use crate::controllers::photo_info;
use crate::format::{UiLocale, format_count_number};
use crate::{
    AppWindow, InfoLine, MetaState, MetadataFieldItem, MetadataFilterMode, MetadataSectionItem,
};

const fn filter_to_slint(mode: ApiFilter) -> MetadataFilterMode {
    match mode {
        ApiFilter::Populated => MetadataFilterMode::Populated,
        ApiFilter::Modified => MetadataFilterMode::Modified,
        _ => MetadataFilterMode::All,
    }
}

const fn filter_from_slint(mode: MetadataFilterMode) -> ApiFilter {
    match mode {
        MetadataFilterMode::All => ApiFilter::All,
        MetadataFilterMode::Populated => ApiFilter::Populated,
        MetadataFilterMode::Modified => ApiFilter::Modified,
    }
}

/// Changes only the rows that differ, so the field that is being edited keeps the focus.
/// Returns a new model the first time.
fn update_rows<T: Clone + PartialEq + 'static>(
    current: &ModelRc<T>,
    rows: Vec<T>,
) -> Option<ModelRc<T>> {
    let Some(model) = current.as_any().downcast_ref::<VecModel<T>>() else {
        return Some(ModelRc::new(VecModel::from(rows)));
    };
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, row) in rows.into_iter().enumerate() {
        if index == model.row_count() {
            model.push(row);
        } else if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
    None
}

impl AppShell {
    pub(super) fn update_metadata(&self, change: impl FnOnce(&mut MetadataController)) {
        self.update(&self.metadata, change, Self::sync_metadata);
    }

    pub(crate) fn request_metadata(&self, path: &Path) {
        let format = path
            .extension()
            .and_then(|e| e.to_str())
            .map_or(ImageFormat::Unknown, ImageFormat::from_extension);
        self.update_metadata(|m| {
            m.request_load(ActiveMetaTarget {
                path: path.to_path_buf(),
                format,
                content_hash: None,
                is_cloud_placeholder: false,
            });
        });
    }

    /// Asks about unsaved edits first. Returns `true` when `action` has to wait.
    pub(super) fn blocked_by_unsaved_edits(&self, action: PendingMetaAction) -> bool {
        let blocked = self
            .metadata
            .try_borrow_mut()
            .is_ok_and(|mut m| m.intercept_if_dirty(action));
        if blocked {
            self.with_ui(Self::sync_metadata);
        }
        blocked
    }

    fn resume(&self, action: PendingMetaAction) {
        match action {
            PendingMetaAction::CloseViewer => self.close_viewer_unchecked(),
            PendingMetaAction::NavigateViewer(delta) => self.navigate_viewer_unchecked(delta),
            PendingMetaAction::CloseFullEditor => self.with_ui(|_, ui| ui.set_info_open(false)),
        }
    }

    pub(super) fn metadata_done(&self, outcome: MetaWorkerOutcome) {
        let follow = {
            let Ok(mut metadata) = self.metadata.try_borrow_mut() else {
                return;
            };
            metadata.apply_worker_outcome(outcome)
        };
        self.with_ui(Self::sync_metadata);
        if follow.rekeyed.is_some() || follow.rotated_path.is_some() {
            // The file changed, and with it perhaps its place in the timeline.
            self.rescan(self.scope_of_inspected());
        }
        if let Some(path) = follow.rotated_path
            && let Ok(mut viewer) = self.viewer.try_borrow_mut()
            && viewer.current_path() == Some(path.as_path())
        {
            // Preserve zoom/pan without a blank flash after EXIF orientation write.
            let _ = viewer.reload_current_image_preserving_view();
        }
        if let Some(action) = follow.continue_pending {
            self.resume(action);
        }
    }

    pub(super) fn sync_metadata(&self, ui: &AppWindow) {
        let Ok(snap) = self.metadata.try_borrow().map(|m| m.build_ui_snapshot()) else {
            return;
        };
        let sections: Vec<_> = snap
            .sections
            .into_iter()
            .map(|s| MetadataSectionItem {
                key: s.key.into(),
                label: s.label.into(),
                count: count_i32(s.count),
                collapsed: s.collapsed,
                y: s.y,
            })
            .collect();
        let fields: Vec<_> = snap
            .fields
            .into_iter()
            .map(|f| MetadataFieldItem {
                tag_id: f.tag_id.into(),
                label: f.label.into(),
                english_name: f.english_name.into(),
                ifd_path: f.ifd_path.into(),
                category: f.category.into(),
                value: f.value.into(),
                placeholder: f.placeholder.into(),
                is_read_only: f.is_read_only,
                is_dirty: f.is_dirty,
                validation_error: f.validation_error.into(),
                is_enum: f.is_enum,
                column: count_i32(f.column),
                y: f.y,
            })
            .collect();
        let state = ui.global::<MetaState>();
        let many = self.selected_items();
        let is_many = snap.title_label.is_empty() && many.len() > 1;
        let title = if is_many {
            let count = format_count_number(many.len() as u64);
            match self.locale.get() {
                UiLocale::ZhCn => format!("已选择 {count} 项"),
                UiLocale::En => format!("{count} selected"),
            }
        } else {
            snap.title_label
        };
        let lines = if is_many {
            photo_info::describe_many(self.locale.get(), &many)
        } else {
            self.inspected_lines()
        };
        let lines: Vec<_> = lines
            .into_iter()
            .map(|line| InfoLine {
                icon: line.icon.into(),
                title: line.title.into(),
                note: line.note.into(),
            })
            .collect();
        state.set_is_many(is_many);
        state.set_title(title.into());
        if let Some(model) = update_rows(&state.get_lines(), lines) {
            state.set_lines(model);
        }
        state.set_fields_height(snap.fields_height);
        state.set_is_format_read_only(snap.is_format_read_only);
        state.set_sidecar_present(snap.xmp_sidecar_present);
        state.set_write_sidecar(snap.write_xmp_sidecar);
        state.set_unsaved_prompt_open(snap.unsaved_prompt_open);
        state.set_search_query(snap.search_query.into());
        state.set_filter_mode(filter_to_slint(snap.filter_mode));
        if let Some(model) = update_rows(&state.get_sections(), sections) {
            state.set_sections(model);
        }
        if let Some(model) = update_rows(&state.get_fields(), fields) {
            state.set_fields(model);
        }
        state.set_dirty_count(count_i32(snap.dirty_count));
        state.set_has_errors(snap.has_validation_errors);
        state.set_saving(snap.saving);
        state.set_status(snap.status_message.into());
        state.set_status_is_error(snap.status_is_error);
        state.set_has_target(
            self.metadata
                .try_borrow()
                .is_ok_and(|m| m.active_target().is_some()),
        );
    }

    fn inspected_lines(&self) -> Vec<photo_info::Line> {
        let (Ok(metadata), Ok(grid)) = (self.metadata.try_borrow(), self.grid.try_borrow()) else {
            return Vec::new();
        };
        let (Some(target), Some(snapshot)) = (metadata.active_target(), metadata.snapshot()) else {
            return Vec::new();
        };
        let item = self
            .viewer_item()
            .and_then(|id| grid.index_of(id))
            .or_else(|| grid.only_selected())
            .filter(|&index| grid.local_path(index).as_deref() == Some(&*target.path))
            .and_then(|index| grid.item_for_index(index));
        photo_info::describe(self.locale.get(), &target.path, snapshot, item.as_ref())
    }

    /// The selected photos while no single one is open.
    fn selected_items(&self) -> Vec<TimelineItem> {
        if self.viewer_item().is_some() {
            return Vec::new();
        }
        self.grid
            .try_borrow()
            .map(|grid| grid.selected_items())
            .unwrap_or_default()
    }

    fn scope_of_inspected(&self) -> ScanScope {
        let folder = self.metadata.try_borrow().ok().and_then(|m| {
            let folder = m.active_target()?.path.parent()?;
            Some(folder.to_path_buf())
        });
        ScanScope {
            changed: folder.into_iter().collect(),
            ..ScanScope::default()
        }
    }

    /// Shows the selected photo in the info panel, if the panel is open, or a summary of
    /// several.
    /// Edits that were not saved keep the panel on their photo.
    pub(super) fn inspect_selection(&self) {
        let open = self.ui.upgrade().is_some_and(|ui| ui.get_info_open());
        let editing = self
            .metadata
            .try_borrow()
            .is_ok_and(|m| m.has_dirty_edits());
        if !open || editing {
            return;
        }
        let path = self
            .grid
            .try_borrow()
            .ok()
            .and_then(|grid| grid.local_path(grid.only_selected()?));
        match path {
            Some(path) => self.request_metadata(&path),
            None => self.update_metadata(|m| m.clear_target("")),
        }
    }
}

fn with_metadata(change: impl FnOnce(&mut MetadataController)) {
    with_shell(|shell| shell.update_metadata(change));
}

pub(super) fn wire(ui: &AppWindow) {
    ui.on_info_toggled(|open| {
        with_shell(|shell| {
            if open {
                shell.inspect_selection();
            } else if shell.blocked_by_unsaved_edits(PendingMetaAction::CloseFullEditor) {
                shell.with_ui(|_, ui| ui.set_info_open(true));
            }
        });
    });
    let state = ui.global::<MetaState>();
    state.on_search_changed(|query| with_metadata(|m| m.set_search_query(query.into())));
    state.on_filter_changed(|mode| {
        with_metadata(|m| m.set_filter_mode(filter_from_slint(mode)));
    });
    state.on_columns_changed(|columns| {
        with_metadata(|m| m.set_columns(usize::try_from(columns).unwrap_or(1)));
    });
    state.on_toggle_section(|key| with_metadata(|m| m.toggle_section(&key)));
    state.on_field_edited(|tag, value| with_metadata(|m| m.edit_field(&tag, value.into())));
    state.on_reset_field(|tag| with_metadata(|m| m.reset_field(&tag)));
    state.on_set_write_sidecar(|on| with_metadata(|m| m.set_write_xmp_sidecar(on)));
    state.on_rotate_left(|| {
        with_metadata(|m| {
            let _ = m.request_rotate(RotationStep::Ccw90);
        });
    });
    state.on_rotate_right(|| {
        with_metadata(|m| {
            let _ = m.request_rotate(RotationStep::Cw90);
        });
    });
    state.on_shift_time(|| with_shell(AppShell::open_batch_time));
    state.on_save(|| {
        with_metadata(|m| {
            let _ = m.request_save();
        });
    });
    state.on_discard(|| with_metadata(MetadataController::cancel_edits));
    state.on_save_and_continue(|| {
        with_metadata(|m| {
            let _ = m.save_and_continue();
        });
    });
    state.on_discard_and_continue(|| {
        with_shell(|shell| {
            let mut action = None;
            shell.update_metadata(|m| action = m.discard_and_continue());
            if let Some(action) = action {
                shell.resume(action);
            }
        });
    });
    state.on_keep_editing(|| with_metadata(MetadataController::keep_editing));
}
