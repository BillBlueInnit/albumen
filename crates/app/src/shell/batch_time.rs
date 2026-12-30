//! Dialog that shifts the capture time of photos (`dialogs.slint`).
#![forbid(unsafe_code)]

use std::path::PathBuf;

use albumen_core_api::batch_time::{TimeShiftItem, shift_items};
use albumen_core_api::model::FileId;
use albumen_core_api::{CoreCommand, LibraryDb};
use slint::{ComponentHandle, ModelRc, VecModel};

use super::{AppShell, with_shell};
use crate::controllers::batch_time::{
    BatchTimeController, TimeShiftEntry, run_apply_time_shift_job, run_undo_time_shift_job,
};
use crate::{AppWindow, TimeShiftDiffItem, TimeShiftState};

impl AppShell {
    fn update_batch_time(&self, change: impl FnOnce(&mut BatchTimeController)) {
        self.update(&self.batch_time, change, Self::sync_batch_time);
    }

    pub(super) fn sync_batch_time(&self, ui: &AppWindow) {
        let Ok(snap) = self.batch_time.try_borrow().map(|b| b.build_ui_snapshot()) else {
            return;
        };
        let rows: Vec<_> = snap
            .preview_rows
            .into_iter()
            .map(|r| TimeShiftDiffItem {
                item_name: r.item_name.into(),
                before_time: r.before_time.into(),
                after_time: r.after_time.into(),
                destination: r.destination_badge.into(),
            })
            .collect();
        let state = ui.global::<TimeShiftState>();
        state.set_open(snap.is_open);
        state.set_forward(snap.shift_positive);
        state.set_hours(snap.hours_text.into());
        state.set_minutes(snap.minutes_text.into());
        state.set_set_zone(snap.reassign_tz);
        state.set_zone(snap.tz_offset_text.into());
        state.set_rows(ModelRc::new(VecModel::from(rows)));
        state.set_error(snap.validation_error.into());
        state.set_can_undo(snap.can_undo);
        state.set_applying(snap.applying);
    }

    /// The inspected photo, once its hash and capture time are known.
    fn time_shift_entry(&self) -> Option<TimeShiftEntry> {
        let metadata = self.metadata.try_borrow().ok()?;
        let target = metadata.active_target()?;
        Some(TimeShiftEntry {
            item_name: target
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            item: TimeShiftItem {
                file_id: FileId(1),
                content_hash: target.content_hash?,
                current_time: metadata.active_dual_time()?,
                format: target.format,
            },
        })
    }

    /// Shifts the photo that is inspected, or all selected ones.
    pub(super) fn open_batch_time(&self) {
        let selected = if self.viewer_item().is_some() {
            Vec::new()
        } else {
            self.selected_ids()
        };
        if selected.len() < 2 {
            self.show_time_shift(self.time_shift_entry().into_iter().collect());
            return;
        }
        let Some(paths) = self.paths.clone() else {
            return;
        };
        self.spawn_task(
            "albumen-time-shift-items",
            move || {
                let library =
                    LibraryDb::open(&paths.library_db_path(), &paths.backups_dir()).ok()?;
                shift_items(&paths.index_db_path(), &library, &selected).ok()
            },
            |shell, items| {
                let entries = items.unwrap_or_default();
                let entries = entries
                    .into_iter()
                    .map(|(item_name, item)| TimeShiftEntry { item_name, item });
                shell.show_time_shift(entries.collect());
            },
        );
    }

    fn show_time_shift(&self, entries: Vec<TimeShiftEntry>) {
        self.update_batch_time(|b| {
            if entries.is_empty() {
                b.open_with_error(
                    self.locale
                        .get()
                        .pick(
                            "This photo is still being read. Try again in a moment.",
                            "照片还在读取中，请稍后再试。",
                        )
                        .to_owned(),
                );
            } else {
                b.open_with_items(entries);
            }
        });
    }

    fn library_files(&self) -> Option<(PathBuf, PathBuf)> {
        let paths = self.paths.as_ref()?;
        Some((paths.library_db_path(), paths.backups_dir()))
    }

    fn apply_time_shift(&self) {
        let Some((library, backups)) = self.library_files() else {
            let message = self
                .locale
                .get()
                .pick("Library database is unavailable.", "图库数据库不可用。");
            self.time_shift_finished(false, |b| b.finish_apply(Err(message.to_owned())));
            return;
        };
        let mut request = None;
        self.update_batch_time(|b| request = b.build_apply_request());
        let Some(request) = request else {
            return;
        };
        let locale = self.locale.get();
        self.spawn_task(
            "albumen-batch-time",
            move || run_apply_time_shift_job(locale, library, backups, request),
            |shell, result| {
                shell.time_shift_finished(result.is_ok(), |b| b.finish_apply(result));
            },
        );
    }

    fn undo_time_shift(&self) {
        let Some((library, backups)) = self.library_files() else {
            return;
        };
        let mut hashes = None;
        self.update_batch_time(|b| hashes = b.begin_undo());
        let Some(hashes) = hashes else {
            return;
        };
        let locale = self.locale.get();
        self.spawn_task(
            "albumen-batch-time-undo",
            move || run_undo_time_shift_job(locale, library, backups, hashes),
            |shell, result| {
                shell.time_shift_finished(result.is_ok(), |b| b.finish_undo(result));
            },
        );
    }

    /// Reports the outcome and rereads the inspected photo if its time changed.
    fn time_shift_finished(
        &self,
        changed: bool,
        finish: impl FnOnce(&mut BatchTimeController) -> String,
    ) {
        let mut toast = None;
        self.update_batch_time(|b| toast = Some(finish(b)));
        if let Some(toast) = toast {
            self.set_status(toast);
        }
        if changed && let Ok(grid) = self.grid.try_borrow() {
            grid.send(CoreCommand::Reload);
        }
        let reload = self
            .metadata
            .try_borrow()
            .ok()
            .filter(|m| changed && !m.has_dirty_edits())
            .and_then(|m| Some(m.active_target()?.path.clone()));
        if let Some(path) = reload {
            self.request_metadata(&path);
        }
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<TimeShiftState>();
    state.on_changed_input(|| {
        with_shell(|shell| {
            shell.with_ui(|shell, ui| {
                let state = ui.global::<TimeShiftState>();
                let (hours, minutes) = (state.get_hours(), state.get_minutes());
                let (zone, set_zone) = (state.get_zone(), state.get_set_zone());
                let forward = state.get_forward();
                shell.update_batch_time(|b| {
                    b.update_params(forward, hours.into(), minutes.into(), set_zone, zone.into());
                });
            });
        });
    });
    state.on_cancel(|| {
        with_shell(|shell| shell.update_batch_time(BatchTimeController::close));
    });
    state.on_apply(|| with_shell(AppShell::apply_time_shift));
    state.on_undo(|| with_shell(AppShell::undo_time_shift));
}
