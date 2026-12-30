//! Dialog that writes the same information into many photos (`batch-info.slint`).
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use albumen_core_api::batch_info::{
    InfoEdit, InfoItem, InfoOutcome, InfoProblem, InfoUndo, InfoWriter, info_items,
};
use albumen_core_api::metadata_api::PlatformMetadataHooks;
use albumen_core_api::model::FileId;
use albumen_core_api::{LibraryDb, ScanScope, SelfWriteSuppressor};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{AppShell, with_shell};
use crate::format::UiLocale;
use crate::{AppWindow, BatchInfoPhase, BatchInfoState};

/// The progress is not drawn more often than this.
const PROGRESS_STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub(super) struct BatchInfo {
    items: RefCell<Vec<InfoItem>>,
    undo: RefCell<Vec<InfoUndo>>,
    stop: RefCell<Arc<AtomicBool>>,
    is_undoing: Cell<bool>,
}

enum Work {
    Apply(Vec<InfoItem>, InfoEdit),
    Undo(Vec<InfoUndo>),
}

impl AppShell {
    /// Asks for the information that all of these photos should get.
    pub(super) fn edit_info_of(&self, ids: Vec<FileId>) {
        let Some(paths) = self.paths.clone().filter(|_| !ids.is_empty()) else {
            return;
        };
        self.spawn_task(
            "albumen-info-items",
            move || {
                let items = info_items(&paths.index_db_path(), &ids).unwrap_or_default();
                let undo = LibraryDb::open(&paths.library_db_path(), &paths.backups_dir())
                    .ok()
                    .and_then(|db| albumen_core_api::batch_info::previous_batch(&db).ok());
                (items, undo)
            },
            |shell, (items, undo)| {
                if let Some(undo) = undo
                    && shell.batch_info.undo.borrow().is_empty()
                {
                    shell.batch_info.undo.replace(undo);
                }
                if items.is_empty() {
                    return;
                }
                let count = items.len();
                shell.batch_info.items.replace(items);
                shell.with_ui(|shell, ui| {
                    let state = ui.global::<BatchInfoState>();
                    state.set_title(shell.count_text(
                        count,
                        ("Edit Info of {} Photo", "Edit Info of {} Photos"),
                        "编辑 {} 张照片的信息",
                    ));
                    for clear in [
                        BatchInfoState::set_description,
                        BatchInfoState::set_author,
                        BatchInfoState::set_copyright,
                        BatchInfoState::set_keywords,
                    ] {
                        clear(&state, SharedString::default());
                    }
                    state.set_can_undo(!shell.batch_info.undo.borrow().is_empty());
                    state.set_phase(BatchInfoPhase::Edit);
                    shell.check_info(ui);
                });
            },
        );
    }

    fn count_text(&self, count: usize, en: (&str, &str), zh: &str) -> SharedString {
        let pattern = match self.locale.get() {
            UiLocale::ZhCn => zh,
            UiLocale::En if count == 1 => en.0,
            UiLocale::En => en.1,
        };
        pattern.replace("{}", &count.to_string()).into()
    }

    fn check_info(&self, ui: &AppWindow) {
        let edit = info_edit(ui);
        let is_valid = edit.invalid_field().is_none();
        let state = ui.global::<BatchInfoState>();
        state.set_can_apply(is_valid && !edit.is_empty());
        state.set_error(if is_valid {
            SharedString::default()
        } else {
            self.locale
                .get()
                .pick(
                    "A photo cannot store a text like this.",
                    "照片无法保存这样的文字。",
                )
                .into()
        });
    }

    fn change_info(&self, work: Work) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        let (total, is_undo) = match &work {
            Work::Apply(items, _) => (items.len(), false),
            Work::Undo(changes) => (changes.len(), true),
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.batch_info.stop.replace(stop.clone());
        self.batch_info.is_undoing.set(is_undo);
        self.with_ui(|shell, ui| {
            let state = ui.global::<BatchInfoState>();
            state.set_title(
                shell
                    .locale
                    .get()
                    .pick("Writing into the photos…", "正在写入照片…")
                    .into(),
            );
            state.set_can_stop(!is_undo);
            state.set_phase(BatchInfoPhase::Working);
            shell.show_info_progress(0, total);
        });
        self.spawn_task(
            "albumen-batch-info",
            move || {
                let library = LibraryDb::open(&paths.library_db_path(), &paths.backups_dir());
                let mut library = library.ok()?;
                let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
                let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                let mut writer = InfoWriter {
                    library: &mut library,
                    hooks: &hooks,
                    now_ms: i64::try_from(now.as_millis()).ok()?,
                    stop: &stop,
                };
                let mut shown = Instant::now();
                let mut on_progress = |done: usize| {
                    if shown.elapsed() >= PROGRESS_STEP {
                        shown = Instant::now();
                        let _ = slint::invoke_from_event_loop(move || {
                            with_shell(|shell| shell.show_info_progress(done, total));
                        });
                    }
                };
                Some(match work {
                    Work::Apply(items, edit) => writer.apply(items, &edit, &mut on_progress),
                    Work::Undo(changes) => writer.undo(changes, &mut on_progress),
                })
            },
            Self::info_changed,
        );
    }

    fn show_info_progress(&self, done: usize, total: usize) {
        self.with_ui(|_, ui| {
            let state = ui.global::<BatchInfoState>();
            state.set_progress(done as f32 / total.max(1) as f32);
            state.set_status(format!("{done} / {total}").into());
        });
    }

    fn info_changed(&self, outcome: Option<InfoOutcome>) {
        let Some(outcome) = outcome else {
            self.close_info();
            self.set_status(
                self.locale
                    .get()
                    .pick("Library database is unavailable.", "图库数据库不可用。"),
            );
            return;
        };
        let mut scope = ScanScope::default();
        for path in outcome.changed_paths() {
            scope.changed.insert(path.to_path_buf());
            scope.changed.extend(path.parent().map(PathBuf::from));
        }
        let count = outcome.changed.len();
        if count > 0 {
            self.rescan(scope);
        }
        let is_undo = self.batch_info.is_undoing.get();
        let title = if is_undo {
            self.count_text(
                count,
                ("Restored {} photo.", "Restored {} photos."),
                "已恢复 {} 张照片。",
            )
        } else {
            self.count_text(
                count,
                ("Changed {} photo.", "Changed {} photos."),
                "已更新 {} 张照片。",
            )
        };
        if is_undo || count > 0 {
            let undo = if is_undo {
                outcome.retry
            } else {
                outcome.changed
            };
            self.batch_info.undo.replace(undo);
        }
        self.reload_inspected();
        if outcome.failed.is_empty() {
            self.close_info();
            self.set_status(title);
            return;
        }
        let problems = self.problem_lines(&outcome.failed);
        let left_out = self.count_text(
            outcome.failed.len(),
            ("{} file needs attention", "{} files need attention"),
            "{} 个文件需要查看",
        );
        self.with_ui(|shell, ui| {
            let state = ui.global::<BatchInfoState>();
            state.set_title(title);
            state.set_status(left_out);
            state.set_problems(ModelRc::new(VecModel::from(problems)));
            state.set_can_undo(!shell.batch_info.undo.borrow().is_empty());
            state.set_phase(BatchInfoPhase::Done);
        });
    }

    fn problem_lines(&self, failed: &[(PathBuf, InfoProblem)]) -> Vec<SharedString> {
        failed
            .iter()
            .map(|(path, problem)| {
                let reason = match problem {
                    InfoProblem::Stopped => self
                        .locale
                        .get()
                        .pick("Stopped before this file", "已停止，尚未处理"),
                    InfoProblem::Conflict => self.locale.get().pick(
                        "Changed since the previous operation. Skipped",
                        "文件或资料已更改，已跳过",
                    ),
                    InfoProblem::Partial => self.locale.get().pick(
                        "Photo written. Could not finish all updates",
                        "照片已写入，部分更新未完成",
                    ),
                    InfoProblem::InCloud => self
                        .locale
                        .get()
                        .pick("Has to be downloaded first", "需要先下载到本机"),
                    InfoProblem::Video => self
                        .locale
                        .get()
                        .pick("Videos cannot be changed", "视频不支持修改"),
                    InfoProblem::Missing => self.locale.get().pick("Not found", "找不到文件"),
                    InfoProblem::Locked => self.locale.get().pick(
                        "Write-protected or in use by another app",
                        "文件只读，或正被其他应用使用",
                    ),
                    InfoProblem::Unsupported => self.locale.get().pick(
                        "Damaged or cannot be changed safely",
                        "文件已损坏，或无法安全修改",
                    ),
                    InfoProblem::Library => self
                        .locale
                        .get()
                        .pick("The library could not be saved", "图库无法保存"),
                };
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                format!("{name} — {reason}").into()
            })
            .collect()
    }

    /// Reads the photo in the info panel again, unless something is being typed there.
    fn reload_inspected(&self) {
        let path = self.metadata.try_borrow().ok().and_then(|metadata| {
            let target = metadata.active_target()?;
            (!metadata.has_dirty_edits()).then(|| target.path.clone())
        });
        if let Some(path) = path {
            self.request_metadata(&path);
        }
    }

    fn close_info(&self) {
        self.batch_info.items.take();
        self.with_ui(|_, ui| {
            ui.global::<BatchInfoState>()
                .set_phase(BatchInfoPhase::None);
        });
    }

    /// The photo that is being written is finished, and no other one is started.
    pub(super) fn stop_info(&self) {
        self.batch_info.stop.borrow().store(true, Ordering::Release);
    }
}

fn info_edit(ui: &AppWindow) -> InfoEdit {
    let state = ui.global::<BatchInfoState>();
    InfoEdit {
        description: state.get_description().into(),
        author: state.get_author().into(),
        copyright: state.get_copyright().into(),
        keywords: state.get_keywords().into(),
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<BatchInfoState>();
    state.on_edited(|| with_shell(|shell| shell.with_ui(AppShell::check_info)));
    state.on_apply(|| {
        with_shell(|shell| {
            let edit = shell.ui.upgrade().map(|ui| info_edit(&ui));
            if let Some(edit) = edit {
                let items = shell.batch_info.items.take();
                shell.change_info(Work::Apply(items, edit));
            }
        });
    });
    state.on_undo(|| {
        with_shell(|shell| {
            let changes = shell.batch_info.undo.borrow().clone();
            shell.change_info(Work::Undo(changes));
        });
    });
    state.on_dismiss(|| {
        with_shell(|shell| {
            let ui = shell.ui.upgrade();
            let phase = ui.map(|ui| ui.global::<BatchInfoState>().get_phase());
            if phase == Some(BatchInfoPhase::Working) {
                shell.stop_info();
            } else {
                shell.close_info();
            }
        });
    });
}
