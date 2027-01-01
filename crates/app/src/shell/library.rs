//! The configured folders, scans of them and how a scan is reported.
#![forbid(unsafe_code)]

use std::time::Duration;

use albumen_core_api::paths::cluttered_documents_dir;
use albumen_core_api::{
    COVER_GENERATION, CoreCommand, CoreEvent, CoreHandle, EnginePaths, LibraryConfig,
    LibraryFolders, PREVIEW_GENERATION, STRIP_GENERATION, ScanScope, local_time_of_day,
};
use slint::{ComponentHandle, SharedString, Timer, TimerMode};

use super::{AppShell, with_shell};
use crate::controllers::dedupe::DedupeController;
use crate::format::{UiLocale, format_count_number};
use crate::{AppView, Library};

/// Scans that end sooner are not worth mentioning.
const REPORT_AFTER: Duration = Duration::from_millis(600);

/// What the interface knows about the running scan.
#[derive(Default)]
pub(super) struct ScanReport {
    running: bool,
    visible: bool,
    done: usize,
    total: usize,
    /// Photos in the library when the user asked for a scan. Such a scan reports what it
    /// found.
    asked_with: Option<usize>,
    /// When the last complete scan ended, as shown to the user.
    finished_at: Option<String>,
    delay: Timer,
}

impl ScanReport {
    fn status(&self, locale: UiLocale) -> String {
        if self.running && self.visible {
            if self.total == 0 {
                return locale
                    .pick("Looking for photos…", "正在查找照片…")
                    .to_owned();
            }
            let done = format_count_number(self.done as u64);
            let total = format_count_number(self.total as u64);
            return match locale {
                UiLocale::ZhCn => format!("正在扫描照片 {done} / {total}"),
                UiLocale::En => format!("Scanning photos {done} of {total}"),
            };
        }
        match (&self.finished_at, locale) {
            (Some(time), UiLocale::ZhCn) => format!("已于 {time} 更新"),
            (Some(time), UiLocale::En) => format!("Updated at {time}"),
            (None, _) => String::new(),
        }
    }

    /// 0 to 1, or negative while the amount of work is unknown.
    fn ratio(&self) -> f32 {
        if self.total == 0 {
            return -1.0;
        }
        (self.done as f64 / self.total as f64) as f32
    }
}

impl AppShell {
    pub(crate) fn has_library_roots(&self) -> bool {
        self.library_folders()
            .is_some_and(|folders| folders.all_local_disks || !folders.roots.is_empty())
    }

    fn library_folders(&self) -> Option<LibraryFolders> {
        let settings = self.settings.borrow();
        let settings = settings.as_ref()?.settings();
        Some(LibraryFolders {
            all_local_disks: settings.scans_all_drives(),
            roots: settings.library_roots.clone(),
            rules: settings.scan_rules(cluttered_documents_dir()),
            auto_scan: settings.auto_scan,
        })
    }

    /// Opens the library, or applies changed folder settings to the open one.
    pub(crate) fn configure_library(&self) {
        if let Some(folders) = self.library_folders() {
            self.open_library(folders);
        }
    }

    pub(super) fn rebuild_previews(&self) {
        if let Some(mut folders) = self.library_folders()
            && (folders.all_local_disks || !folders.roots.is_empty())
        {
            folders.rebuild_once();
            self.open_library(folders);
        }
    }

    fn open_library(&self, folders: LibraryFolders) {
        let has_folders = folders.all_local_disks || !folders.roots.is_empty();
        self.with_ui(|_, ui| {
            ui.global::<Library>().set_has_folders(has_folders);
            ui.global::<Library>().set_scan_paused(false);
        });
        self.scan_started(has_folders);
        if self.library_events.borrow().is_some() {
            if let Ok(grid) = self.grid.try_borrow() {
                grid.send(CoreCommand::Configure(folders));
            }
            return;
        }
        let Some(paths) = self.paths.as_ref() else {
            return;
        };
        let (core, events) = CoreHandle::start_library(LibraryConfig {
            paths: EnginePaths::new(paths.data_dir.clone(), paths.cache_dir.clone()),
            folders,
        });
        let _ = self.grid.borrow_mut().replace_library(core);
        self.strip.forget_library();
        self.tell_core_about_folder();
        match self.bridge.forward("albumen-library-bridge", events) {
            Ok(handle) => *self.library_events.borrow_mut() = Some(handle),
            Err(_) => {
                self.bridge.push(CoreEvent::LibraryFailed);
            }
        }
    }

    /// Compares every file with the index, because the user asked for it.
    pub(super) fn pause_scan(&self) {
        let Some(mut folders) = self.library_folders() else {
            return;
        };
        self.with_ui(|s, ui| {
            let library = ui.global::<Library>();
            if library.get_scan_paused() {
                s.configure_library();
                if folders.auto_scan == albumen_core_api::settings::AutoScanSetting::Off {
                    s.scan_now();
                }
            } else if library.get_scan_active() {
                // Reconfigure interrupts the active scan and drops filesystem
                // watchers. Keep the persisted scan preference for resume.
                folders.auto_scan = albumen_core_api::settings::AutoScanSetting::Off;
                library.set_scan_paused(true);
                s.grid.borrow().send(CoreCommand::Configure(folders));
                s.scan_finished(false);
            }
        })
    }

    pub(super) fn scan_now(&self) {
        if !self.has_library_roots() {
            self.open_index_setup();
            return;
        }
        self.scan_started(true);
        let known = self.photo_total();
        self.scan.borrow_mut().asked_with = Some(known);
        self.rescan(ScanScope {
            full: true,
            ..ScanScope::default()
        });
    }

    fn photo_total(&self) -> usize {
        let folders = self.grid.try_borrow().map(|grid| grid.root_folders());
        folders.map_or(0, |folders| folders.iter().map(|folder| folder.count).sum())
    }

    fn report_asked_scan(&self) {
        let Some(before) = self.scan.borrow_mut().asked_with.take() else {
            return;
        };
        let now = self.photo_total();
        let message = match (self.locale.get(), now.checked_sub(before)) {
            (UiLocale::ZhCn, None) => format!("已从图库移除 {} 张找不到的照片", before - now),
            (UiLocale::En, None) => format!("{} missing photos removed", before - now),
            (UiLocale::ZhCn, Some(0)) => "没有发现新照片".to_owned(),
            (UiLocale::En, Some(0)) => "No new photos".to_owned(),
            (UiLocale::ZhCn, Some(new)) => format!("新增 {new} 张照片"),
            (UiLocale::En, Some(new)) => format!("{new} new photos"),
        };
        self.set_status(message);
    }

    /// Picks up a change that Albumen made itself.
    pub(super) fn rescan(&self, scope: ScanScope) {
        if let Ok(grid) = self.grid.try_borrow() {
            grid.send(CoreCommand::Rescan(scope));
        }
    }

    pub(crate) fn apply_core_events(&self, events: Vec<CoreEvent>) {
        let mut library_changed = false;
        let mut finished = false;
        let mut reports = Vec::new();
        for event in &events {
            match event {
                CoreEvent::LibraryChanged => library_changed = true,
                &CoreEvent::ScanProgress { done, total } => self.scan_progress(done, total),
                &CoreEvent::ScanFinished { incomplete } => {
                    // Pausing ends the scan as well, but nothing is up to date then.
                    if self.scan_paused() {
                        self.scan_finished(false);
                        self.scan.borrow_mut().asked_with = None;
                        continue;
                    }
                    self.scan_finished(!incomplete);
                    if incomplete {
                        self.set_status(self.locale.get().pick(
                            "Some library folders couldn’t be read",
                            "部分图库文件夹无法读取",
                        ));
                    }
                    finished = true;
                }
                CoreEvent::LibraryFailed => {
                    self.scan_finished(false);
                    self.set_status(self.locale.get().pick(
                        "Couldn’t read the library. Check the cache folder.",
                        "无法读取图库，请检查缓存文件夹",
                    ));
                }
                CoreEvent::EditFinished(report) => reports.push(report.clone()),
                CoreEvent::ThumbnailReady(pixels) if pixels.generation == COVER_GENERATION => {
                    self.cover_loaded(pixels);
                }
                CoreEvent::ThumbnailReady(pixels) if pixels.generation == STRIP_GENERATION => {
                    self.strip_picture_loaded(pixels);
                }
                CoreEvent::ThumbnailReady(pixels) if pixels.generation == PREVIEW_GENERATION => {
                    self.preview_loaded(pixels);
                }
                &CoreEvent::ThumbnailFailed {
                    item_id,
                    generation: STRIP_GENERATION,
                    ..
                } => self.strip.picture_failed(item_id),
                CoreEvent::ThumbnailReady(_) | CoreEvent::ThumbnailFailed { .. } => {}
            }
        }
        let has_pictures = events
            .iter()
            .any(|event| matches!(event, CoreEvent::ThumbnailReady(_)));
        if let Ok(mut grid) = self.grid.try_borrow_mut() {
            grid.apply_events(events);
        }
        if has_pictures {
            self.rest_later();
        }
        if library_changed {
            self.show_changed_library();
            self.library_changed_below_folder();
        }
        if finished {
            self.report_asked_scan();
            self.repeat_search();
            let reviewing = self
                .ui
                .upgrade()
                .is_some_and(|ui| ui.global::<Library>().get_view() == AppView::Duplicates);
            if reviewing {
                self.update_dedupe(DedupeController::scan_if_needed);
            }
        }
        for report in reports {
            self.edit_finished(*report);
        }
    }

    fn scan_paused(&self) -> bool {
        self.ui
            .upgrade()
            .is_some_and(|ui| ui.global::<Library>().get_scan_paused())
    }

    fn scan_started(&self, show_now: bool) {
        if let Ok(mut scan) = self.scan.try_borrow_mut() {
            if !scan.running {
                scan.running = true;
                (scan.done, scan.total) = (0, 0);
                scan.delay.start(TimerMode::SingleShot, REPORT_AFTER, || {
                    with_shell(|shell| shell.show_scan());
                });
            }
            scan.visible |= show_now;
        }
        self.sync_scan();
    }

    fn show_scan(&self) {
        if let Ok(mut scan) = self.scan.try_borrow_mut() {
            scan.visible = scan.running;
        }
        self.sync_scan();
    }

    fn scan_progress(&self, done: usize, total: usize) {
        self.scan_started(false);
        if let Ok(mut scan) = self.scan.try_borrow_mut() {
            (scan.done, scan.total) = (done, total);
        }
        self.sync_scan();
    }

    fn scan_finished(&self, complete: bool) {
        if let Ok(mut scan) = self.scan.try_borrow_mut() {
            scan.running = false;
            scan.visible = false;
            scan.delay.stop();
            if complete {
                let (hour, minute) = local_time_of_day();
                scan.finished_at = Some(format!("{hour:02}:{minute:02}"));
            }
        }
        self.sync_scan();
    }

    pub(super) fn sync_scan(&self) {
        let Ok(scan) = self.scan.try_borrow() else {
            return;
        };
        let active = scan.running && scan.visible;
        let (ratio, status) = (scan.ratio(), scan.status(self.locale.get()));
        drop(scan);
        self.with_ui(|_, ui| {
            let library = ui.global::<Library>();
            library.set_scan_active(active && !library.get_scan_paused());
            library.set_scan_ratio(ratio);
            library.set_scan_status(SharedString::from(status));
        });
    }
}
