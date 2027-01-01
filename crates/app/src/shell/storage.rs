//! Where the app keeps its data, and what of it can be cleared (`storage.slint`).
#![forbid(unsafe_code)]

use albumen_core_api::shell_integration::{open_folder, open_url};
use albumen_core_api::storage::{
    Leftovers, StorageError, cache_bytes, can_move_to, clear_cache, finish_move, move_storage,
};
use albumen_core_api::{CoreHandle, REPOSITORY, SyntheticConfig};
use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::dedupe::format_bytes_si;
use crate::format::UiLocale;
use crate::{AppWindow, StoragePhase, StorageState};

impl AppShell {
    /// Shows the mode and how much the cache takes up. Counting can take a moment.
    pub(super) fn sync_storage(&self, ui: &AppWindow) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        let state = ui.global::<StorageState>();
        state.set_is_portable(paths.is_portable);
        state.set_place(shown(&paths.data_dir));
        state.set_unused_place(paths.unused_data.as_deref().map(shown).unwrap_or_default());
        self.look_up(
            "albumen-storage-info",
            move || {
                let other = paths.other_mode();
                let can_switch = other.as_ref().is_some_and(can_move_to);
                (cache_bytes(&paths), can_switch)
            },
            |shell, (bytes, can_switch)| {
                shell.with_ui(|_, ui| {
                    let state = ui.global::<StorageState>();
                    state.set_cache_size(format_bytes_si(bytes).into());
                    state.set_can_switch(can_switch);
                });
            },
        );
    }

    /// Ends everything that uses the databases. What is returned has to run on another
    /// thread, because a scan needs a moment to stop. After it, nobody writes to them.
    fn release_library(&self) -> impl FnOnce() + Send + use<> {
        let (empty, _) = CoreHandle::start_synthetic(SyntheticConfig {
            item_count: 0,
            ..SyntheticConfig::default()
        });
        let core = self.grid.borrow_mut().replace_library(empty);
        self.strip.forget_library();
        self.search.borrow_mut().shutdown();
        self.dedupe.borrow_mut().shutdown();
        self.metadata.borrow_mut().shutdown();
        self.show_changed_library();
        let events = self.library_events.take();
        let bridge = self.bridge.clone();
        move || {
            if let Some(core) = core {
                core.release();
            }
            if let Some(events) = events {
                let _ = events.join();
            }
            bridge.forget_library();
        }
    }

    fn show_storage_phase(&self, phase: StoragePhase) {
        self.with_ui(|_, ui| ui.global::<StorageState>().set_phase(phase));
    }

    fn storage_failed(&self, message: &str) {
        self.with_ui(|_, ui| ui.global::<StorageState>().set_error(message.into()));
        self.show_storage_phase(StoragePhase::Failed);
        if self.has_library_roots() {
            self.configure_library();
        }
    }

    fn reset_app(&self) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<StorageState>();
        if state.get_phase() != StoragePhase::AskReset
            || self
                .settings
                .borrow()
                .as_ref()
                .is_none_or(|s| s.is_read_only())
        {
            return;
        }
        self.show_storage_phase(StoragePhase::Resetting);
        self.skim.stop();
        self.viewer.borrow_mut().shutdown();
        self.video.shutdown();
        let release = self.release_library();
        let pending = self.tasks.take();
        self.spawn_task("albumen-reset", move || {
            release();
            for task in pending {
                if task.join().is_err() { return false; }
            }
            albumen_core_api::storage::reset_app(&paths).is_ok()
        }, |shell, reset| {
            if reset {
                shell.restart_after_exit.set(false);
                let _ = slint::quit_event_loop();
            } else {
                shell.viewer.borrow_mut().attach_worker(super::viewer::decode_done());
                shell.storage_failed(shell.locale.get().pick(
                    "Reset couldn’t finish. Check that the app’s files are writable and aren’t in use, then try again.",
                    "未能完成重置。请确认应用数据可写且未被占用，然后重试。"));
            }
        });
    }

    fn clear_cache(&self) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        if self
            .ui
            .upgrade()
            .is_none_or(|ui| ui.global::<StorageState>().get_phase() != StoragePhase::AskClear)
        {
            return;
        }
        self.show_storage_phase(StoragePhase::Clearing);
        let release = self.release_library();
        let pending = self.tasks.take();
        self.spawn_task(
            "albumen-clear-cache",
            move || {
                release();
                let mut joined = true;
                for task in pending {
                    joined &= task.join().is_ok();
                }
                if !joined {
                    return None;
                }
                clear_cache(&paths).ok()
            },
            Self::cache_cleared,
        );
    }

    fn cache_cleared(&self, freed: Option<u64>) {
        let Some(freed) = freed else {
            self.with_ui(|s, ui| {
                ui.global::<StorageState>().set_error(
                    s.locale
                        .get()
                        .pick(
                            "Couldn’t clear all the files. Check the cache folder and try again.",
                            "未能全部清理。请检查缓存文件夹后重试。",
                        )
                        .into(),
                );
            });
            self.show_storage_phase(StoragePhase::Failed);
            // Removal can fail after the old pack locations were invalidated.
            self.rebuild_previews();
            return;
        };
        self.show_storage_phase(StoragePhase::None);
        let size = format_bytes_si(freed);
        let rebuilding = self.has_library_roots();
        self.set_status(match (self.locale.get(), rebuilding) {
            (UiLocale::ZhCn, true) => format!("已释放 {size}，正在重新生成缩略图"),
            (UiLocale::En, true) => format!("{size} freed. Rebuilding thumbnails…"),
            (UiLocale::ZhCn, false) => format!("已释放 {size}"),
            (UiLocale::En, false) => format!("{size} freed."),
        });
        if rebuilding {
            self.rebuild_previews();
        }
        self.with_ui(Self::sync_storage);
    }

    /// Moves everything to the folder of the program or back, and starts again there.
    fn switch_storage(&self) {
        let Some(from) = self.paths.clone() else {
            return;
        };
        let settings = self.settings.try_borrow().ok().and_then(|settings| {
            let settings = settings.as_ref()?;
            (!settings.is_read_only()).then(|| settings.settings().clone())
        });
        let (Some(to), Some(mut settings)) = (from.other_mode(), settings) else {
            return;
        };
        // Entries in the system would point nowhere once the folder is somewhere else.
        let unregisters = to.is_portable && settings.shell_integration_enabled;
        settings.shell_integration_enabled &= !to.is_portable;
        self.with_ui(|_, ui| ui.global::<StorageState>().set_progress(-1.0));
        self.show_storage_phase(StoragePhase::Moving);
        let release = self.release_library();
        self.spawn_task(
            "albumen-move-storage",
            move || {
                release();
                let mut shown = 0;
                move_storage(&from, &to, &settings, &mut |done, total| {
                    let percent = done * 100 / total.max(1);
                    if percent != shown {
                        shown = percent;
                        let _ = slint::invoke_from_event_loop(move || {
                            with_shell(|shell| shell.storage_moved_by(percent));
                        });
                    }
                })
            },
            move |shell, moved| match moved {
                Ok(()) => shell.storage_moved(unregisters),
                Err(err) => shell.storage_failed(&storage_error(shell.locale.get(), &err)),
            },
        );
    }

    fn storage_moved_by(&self, percent: u64) {
        self.with_ui(|_, ui| {
            let progress = percent as f32 / 100.0;
            ui.global::<StorageState>().set_progress(progress);
        });
    }

    fn storage_moved(&self, unregisters: bool) {
        if unregisters {
            // The settings of the old place are not used any more, so only the entries matter.
            let _ = albumen_core_api::shell_integration::unregister_shell_integration(
                albumen_core_api::shell_integration::DEFAULT_IMAGE_EXTENSIONS,
            );
        }
        self.restart_after_exit.set(true);
        let _ = slint::quit_event_loop();
    }

    /// Deletes what the last move left behind, now that nobody uses it any more.
    pub(crate) fn finish_storage_move(&self) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        self.spawn_task(
            "albumen-finish-move",
            move || finish_move(&paths, paths.other_mode().as_ref()),
            |shell, left| {
                if let Leftovers::Changed(dir) = left {
                    let dir = crate::format::display_path(&dir);
                    shell.set_status(match shell.locale.get() {
                        UiLocale::ZhCn => format!("旧位置的数据已更改，未删除：{dir}"),
                        UiLocale::En => format!("The old data has changed and was kept: {dir}"),
                    });
                }
            },
        );
    }

    fn open_storage(&self, unused: bool) {
        let paths = self.paths.as_ref();
        let dir = paths.and_then(|paths| match unused {
            true => paths.unused_data.clone(),
            false => Some(paths.data_dir.clone()),
        });
        if dir.is_none_or(|dir| open_folder(&dir).is_err()) {
            self.set_status(
                self.locale
                    .get()
                    .pick("Couldn’t open the file manager", "无法打开文件管理器"),
            );
        }
    }

    fn open_project_page(&self) {
        self.look_up(
            "albumen-open-url",
            || open_url(REPOSITORY).is_ok(),
            |shell, opened| {
                if !opened {
                    shell.set_status(REPOSITORY);
                }
            },
        );
    }
}

fn shown(path: &std::path::Path) -> slint::SharedString {
    crate::format::display_path(path).into()
}

fn storage_error(locale: UiLocale, error: &StorageError) -> String {
    match error {
        StorageError::NotWritable => locale
            .pick("The target folder is read-only", "目标文件夹为只读")
            .to_owned(),
        StorageError::Occupied(dir) => match locale {
            UiLocale::ZhCn => format!(
                "那里已经有其他文件，请先移开：\n{}",
                crate::format::display_path(dir)
            ),
            UiLocale::En => format!(
                "There are other files already. Move them away first:\n{}",
                crate::format::display_path(dir)
            ),
        },
        StorageError::NoSpace { needed, available } => {
            let (needed, available) = (format_bytes_si(*needed), format_bytes_si(*available));
            match locale {
                UiLocale::ZhCn => format!("存储空间不足：需要 {needed}，可用 {available}"),
                UiLocale::En => format!("Not enough space: {needed} needed, {available} free."),
            }
        }
        StorageError::Damaged | StorageError::Io(_) => locale
            .pick(
                "Couldn’t finish copying. Check the drive and try again.",
                "复制未完成，请检查磁盘后重试",
            )
            .to_owned(),
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<StorageState>();
    state.set_project_page(REPOSITORY.trim_start_matches("https://").into());
    state.on_reset_app(|| with_shell(AppShell::reset_app));
    state.on_clear_cache(|| with_shell(AppShell::clear_cache));
    state.on_switch_mode(|| with_shell(AppShell::switch_storage));
    state.on_open_place(|unused| with_shell(|shell| shell.open_storage(unused)));
    state.on_open_project_page(|| with_shell(AppShell::open_project_page));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_what_to_do() {
        let paths = std::path::PathBuf::from("/x/data");
        for error in [
            StorageError::NotWritable,
            StorageError::Occupied(paths),
            StorageError::NoSpace {
                needed: 2_000_000_000,
                available: 5,
            },
            StorageError::Damaged,
        ] {
            for locale in [UiLocale::ZhCn, UiLocale::En] {
                assert!(!storage_error(locale, &error).is_empty());
            }
        }
        let text = storage_error(
            UiLocale::En,
            &StorageError::NoSpace {
                needed: 2_000_000_000,
                available: 5,
            },
        );
        assert!(
            text.contains("2.0 GB") || text.contains("2.00 GB"),
            "{text}"
        );
    }
}
