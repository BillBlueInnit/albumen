//! Settings view, library folders and the manual updater.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::thread;

use albumen_core_api::appearance::ThemeMode;
use albumen_core_api::paths::cluttered_documents_dir;
use albumen_core_api::settings::{
    AnimationSetting, AppSettings, AutoScanSetting, FilmstripSetting, QuickLookSetting,
    ThemeModeSetting, UpdateChannel, ViewerBackdropSetting,
};
use albumen_core_api::shell_integration::{
    FOLDER_DIALOG_NEEDS_UI_THREAD, ShellIntegrationError, pick_library_folder,
};
use albumen_core_api::updater::{self, ReleaseInfo};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{AppShell, on_ui, with_shell};
use crate::chrome::extract_win32_hwnd;
use crate::controllers::settings::{AddedRoot, Excluded, SettingsController, UpdateUiState};
use crate::format::UiLocale;
use crate::{
    AppWindow, DiagnosticsState, Library, RootItem, SettingsState, Theme, ViewerBackground,
    ViewerState,
};

/// Names everything that is skipped in one line, so that nobody has to open the list to know.
fn skipped_summary(settings: &AppSettings, has_documents: bool, locale: UiLocale) -> String {
    /// More names than this say less than their number.
    const NAMES: usize = 2;
    let kinds = [
        (
            has_documents && settings.skip_documents,
            "Documents",
            "文档",
        ),
        (settings.skip_app_folders, "chat apps", "聊天应用"),
        (settings.skip_hidden, "hidden items", "隐藏项"),
    ];
    let kinds = kinds.into_iter().filter(|(is_skipped, ..)| *is_skipped);
    let mut parts: Vec<String> = kinds
        .map(|(_, en, zh)| locale.pick(en, zh).to_owned())
        .collect();
    // Chinese has no capitals, and its characters are longer than a byte.
    if let Some(letter) = parts.first_mut().and_then(|first| first.get_mut(..1)) {
        letter.make_ascii_uppercase();
    }
    let folders = &settings.excluded_folders;
    if folders.len() <= NAMES {
        parts.extend(folders.iter().map(|folder| folder_name(folder)));
    } else {
        parts.push(match locale {
            UiLocale::ZhCn => format!("{} 个其他文件夹", folders.len()),
            UiLocale::En => format!("{} other folders", folders.len()),
        });
    }
    if parts.is_empty() {
        return locale.pick("None", "无").into();
    }
    parts.join(locale.pick(", ", "、"))
}

// The settings page addresses these options by position.
const THEMES: [ThemeModeSetting; 3] = [
    ThemeModeSetting::FollowSystem,
    ThemeModeSetting::Light,
    ThemeModeSetting::Dark,
];
const BACKDROPS: [ViewerBackdropSetting; 4] = [
    ViewerBackdropSetting::Dark,
    ViewerBackdropSetting::Black,
    ViewerBackdropSetting::Grey,
    ViewerBackdropSetting::FollowTheme,
];
const AUTO_SCANS: [AutoScanSetting; 3] = [
    AutoScanSetting::Live,
    AutoScanSetting::Startup,
    AutoScanSetting::Off,
];
const CHANNELS: [UpdateChannel; 2] = [UpdateChannel::Stable, UpdateChannel::Beta];

const QUICK_LOOKS: [QuickLookSetting; 3] = [
    QuickLookSetting::Small,
    QuickLookSetting::Medium,
    QuickLookSetting::Large,
];
/// The first one follows the system.
const LANGUAGES: [Option<&str>; 3] = [None, Some("zh-CN"), Some("en")];
const FILMSTRIPS: [FilmstripSetting; 4] = [
    FilmstripSetting::Hidden,
    FilmstripSetting::Small,
    FilmstripSetting::Medium,
    FilmstripSetting::Large,
];
const ANIMATIONS: [AnimationSetting; 3] = [
    AnimationSetting::FollowSystem,
    AnimationSetting::On,
    AnimationSetting::Reduced,
];

fn index_of<T: PartialEq>(options: &[T], value: &T) -> i32 {
    options
        .iter()
        .position(|option| option == value)
        .map_or(0, super::count_i32)
}

/// Unknown positions select the first option, which is the default.
fn option_at<T: Copy, const N: usize>(options: &[T; N], index: i32) -> T {
    usize::try_from(index)
        .ok()
        .and_then(|index| options.get(index))
        .copied()
        .unwrap_or(options[0])
}

pub(crate) const fn theme_mode(setting: ThemeModeSetting) -> ThemeMode {
    match setting {
        ThemeModeSetting::FollowSystem => ThemeMode::FollowSystem,
        ThemeModeSetting::Light => ThemeMode::Light,
        ThemeModeSetting::Dark => ThemeMode::Dark,
    }
}

pub(crate) const fn backdrop_to_slint(setting: ViewerBackdropSetting) -> ViewerBackground {
    match setting {
        ViewerBackdropSetting::Dark => ViewerBackground::Dark,
        ViewerBackdropSetting::Black => ViewerBackground::Black,
        ViewerBackdropSetting::Grey => ViewerBackground::Grey,
        ViewerBackdropSetting::FollowTheme => ViewerBackground::FollowTheme,
    }
}

/// Text and flags the Updates section shows for one [`UpdateUiState`].
#[derive(Default)]
struct UpdateView {
    checking: bool,
    confirm_visible: bool,
    ready: bool,
    status: String,
    version: String,
    notes: String,
}

impl UpdateView {
    fn new(state: &UpdateUiState, locale: UiLocale) -> Self {
        match state {
            UpdateUiState::Idle => Self::default(),
            UpdateUiState::Checking => Self {
                checking: true,
                status: locale
                    .pick("Checking for updates…", "正在检查更新…")
                    .to_owned(),
                ..Self::default()
            },
            UpdateUiState::UpToDate => Self {
                status: locale
                    .pick("Albumen is up to date", "已是最新版本")
                    .to_owned(),
                ..Self::default()
            },
            UpdateUiState::ConfirmAvailable {
                version,
                release_notes,
                asset_name,
                size_bytes,
            } => Self {
                confirm_visible: true,
                status: format!("{asset_name} ({:.1} MB)", *size_bytes as f64 / 1_000_000.0),
                version: version.clone(),
                notes: release_notes.clone(),
                ..Self::default()
            },
            UpdateUiState::Downloading { version } => Self {
                checking: true,
                status: match locale {
                    UiLocale::ZhCn => format!("正在下载并校验 v{version}…"),
                    UiLocale::En => format!("Downloading and verifying v{version}…"),
                },
                ..Self::default()
            },
            UpdateUiState::ReadyToRestart { version } => Self {
                ready: true,
                status: match locale {
                    UiLocale::ZhCn => format!("v{version} 已就绪，重启以完成更新"),
                    UiLocale::En => format!("v{version} is ready. Restart to finish updating."),
                },
                ..Self::default()
            },
            UpdateUiState::Error(message) => Self {
                status: message.clone(),
                ..Self::default()
            },
        }
    }
}

impl AppShell {
    fn set_language(&self, index: i32) {
        let tag = option_at(&LANGUAGES, index);
        self.update_settings(|settings| {
            let _ = settings.set_language(tag.map(str::to_owned));
        });
        // What was saved, which is still the last choice if that failed.
        let saved = self.settings.borrow().as_ref().and_then(|settings| {
            let tag = settings.settings().locale.as_deref()?;
            Some(UiLocale::from_tag(tag))
        });
        self.change_language(saved.unwrap_or_else(UiLocale::detect));
    }

    fn update_settings(&self, change: impl FnOnce(&mut SettingsController)) {
        self.update(
            &self.settings,
            |settings| {
                if let Some(settings) = settings {
                    change(settings);
                }
            },
            Self::sync_settings,
        );
    }

    pub(super) fn sync_settings(&self, ui: &AppWindow) {
        let state = ui.global::<SettingsState>();
        state.set_app_version(albumen_core_api::VERSION.into());
        state.set_updates_supported(updater::UPDATES_SUPPORTED);
        let Ok(guard) = self.settings.try_borrow() else {
            return;
        };
        let Some(ctrl) = guard.as_ref() else {
            drop(guard);
            state.set_integration_supported(false);
            return;
        };
        let settings = ctrl.settings().clone();
        let paths = ctrl.paths().clone();
        let shell_status = ctrl.shell_status().clone();
        let update = UpdateView::new(ctrl.update_state(), self.locale.get());
        let read_only = ctrl.is_read_only();
        let warning = SharedString::from(ctrl.status_message().unwrap_or_default());
        drop(guard);

        let stale_warning = if shell_status.stale_registered_exe.is_some() {
            self.locale.get().pick(
                "Albumen was moved. Turn this off and on again to update the entry.",
                "Albumen 的位置已更改。关闭再打开此选项以更新。",
            )
        } else {
            ""
        };
        let item = |folder: &PathBuf| RootItem {
            name: folder_name(folder).into(),
            path: crate::format::display_path(folder).into(),
        };
        let roots: Vec<RootItem> = settings.library_roots.iter().map(item).collect();
        let excluded: Vec<RootItem> = settings.excluded_folders.iter().map(item).collect();
        let documents = cluttered_documents_dir();
        let has_documents = documents.is_some();
        let skipped = skipped_summary(&settings, has_documents, self.locale.get());

        state.set_is_portable(paths.is_portable);
        state.set_read_only(read_only);
        state.set_warning(warning);
        state.set_theme_mode(index_of(&THEMES, &settings.theme_mode));
        state.set_viewer_backdrop(index_of(&BACKDROPS, &settings.viewer_background));
        state.set_animations(index_of(&ANIMATIONS, &settings.animations));
        ui.global::<ViewerState>()
            .set_strip_size(index_of(&FILMSTRIPS, &settings.filmstrip));
        ui.global::<ViewerState>()
            .set_quick_size(index_of(&QUICK_LOOKS, &settings.quick_look));
        let language = settings.locale.as_deref().map(str::trim);
        let language = language
            .filter(|tag| !tag.is_empty())
            .map(UiLocale::from_tag);
        state.set_language(match language {
            None => 0,
            Some(UiLocale::ZhCn) => 1,
            Some(UiLocale::En) => 2,
        });
        state.set_auto_scan(index_of(&AUTO_SCANS, &settings.auto_scan));
        state.set_integration_supported(shell_status.supported);
        state.set_integration_from_package(shell_status.from_package);
        state.set_integration_enabled(settings.shell_integration_enabled);
        state.set_stale_exe_warning(stale_warning.into());
        state.set_check_on_startup(settings.check_updates_on_startup);
        state.set_hdr_photos(settings.hdr_photos);
        state.set_update_channel(index_of(&CHANNELS, &settings.update_channel));
        state.set_update_checking(update.checking);
        state.set_update_available(update.confirm_visible);
        state.set_update_ready(update.ready);
        state.set_update_status(update.status.into());
        state.set_update_version(update.version.into());
        state.set_update_notes(update.notes.into());
        let library = ui.global::<Library>();
        library.set_has_folders(!roots.is_empty() || settings.scans_all_drives());
        state.set_all_drives(settings.scans_all_drives());
        library.set_can_add_folder(!read_only);
        state.set_roots(ModelRc::new(VecModel::from(roots)));
        state.set_excluded(ModelRc::new(VecModel::from(excluded)));
        state.set_skipped(skipped.into());
        state.set_has_documents(has_documents);
        state.set_skip_documents(settings.skip_documents);
        state.set_skip_app_folders(settings.skip_app_folders);
        state.set_skip_hidden(settings.skip_hidden);
    }

    fn set_theme(&self, setting: ThemeModeSetting) {
        let mut saved = false;
        self.update_settings(|s| saved = s.set_theme_mode(setting).is_ok());
        if saved {
            self.with_ui(|shell, ui| shell.chrome.set_theme_mode(ui, theme_mode(setting)));
        }
    }

    fn set_animations(&self, setting: AnimationSetting) {
        let mut saved = false;
        self.update_settings(|s| saved = s.set_animations(setting).is_ok());
        if saved {
            self.with_ui(|shell, ui| shell.chrome.set_animations(ui, setting));
        }
    }

    fn set_viewer_backdrop(&self, setting: ViewerBackdropSetting) {
        let mut saved = false;
        self.update_settings(|s| saved = s.set_viewer_backdrop(setting).is_ok());
        if saved {
            self.with_ui(|_, ui| {
                ui.global::<Theme>()
                    .set_viewer_background(backdrop_to_slint(setting));
            });
        }
    }

    fn set_auto_scan(&self, setting: AutoScanSetting) {
        let mut saved = false;
        self.update_settings(|s| saved = s.set_auto_scan(setting).is_ok());
        if saved {
            self.configure_library();
        }
    }

    pub(crate) fn start_library(&self, offer_setup: bool) {
        if self.has_library_roots() {
            self.configure_library();
        } else if offer_setup
            && self
                .settings
                .borrow()
                .as_ref()
                .is_some_and(|s| s.settings().scan_scope_version == 0)
        {
            self.choose_scope();
        }
    }

    pub(super) fn open_index_setup(&self) {
        if self.has_library_roots() {
            self.scan_now();
        } else {
            self.choose_scope();
        }
    }

    fn choose_scope(&self) {
        self.with_ui(|s, ui| {
            let library = ui.global::<Library>();
            if !library.get_can_add_folder() || s.picking_folder.get() || library.get_setup_open() {
                return;
            }
            let state = ui.global::<SettingsState>();
            library.set_setup_error(Default::default());
            library.set_setup_drives(state.get_all_drives());
            library.set_setup_hidden(!state.get_skip_hidden());
            library.set_setup_destination(Default::default());
            library.set_setup_loading(true);
            s.index_candidate.take();
            library.set_setup_open(true);
            s.look_up(
                "albumen-pictures",
                albumen_core_api::paths::pictures_dir,
                Self::pictures_found,
            );
        });
    }

    pub(crate) fn pictures_found(&self, pictures: Option<PathBuf>) {
        self.with_ui(|s, ui| {
            let library = ui.global::<Library>();
            if library.get_setup_open() {
                let display = pictures
                    .as_deref()
                    .map(crate::format::display_path)
                    .unwrap_or_default();
                s.index_candidate.replace(pictures);
                library.set_setup_destination(display.into());
                library.set_setup_loading(false);
            }
        });
    }

    fn finish_index_setup(&self, confirm: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let library = ui.global::<Library>();
        if !library.get_setup_open() {
            return;
        }
        if !confirm {
            self.index_candidate.take();
            library.set_setup_open(false);
            return;
        }
        let all = library.get_setup_drives();
        let pictures = if all {
            None
        } else {
            let Some(folder) = self.index_candidate.borrow().clone() else {
                return;
            };
            Some(folder)
        };
        let skip_hidden = if all {
            !library.get_setup_hidden()
        } else {
            ui.global::<SettingsState>().get_skip_hidden()
        };
        let mut saved = false;
        self.update_settings(|s| saved = s.confirm_scope(pictures, skip_hidden).is_ok());
        if !saved {
            library.set_setup_error(
                self.locale
                    .get()
                    .pick("Couldn’t save your changes", "无法保存更改")
                    .into(),
            );
            return;
        }
        self.index_candidate.take();
        library.set_setup_open(false);
        self.configure_library();
        if self
            .settings
            .borrow()
            .as_ref()
            .is_some_and(|s| s.settings().auto_scan == AutoScanSetting::Off)
        {
            self.scan_now();
        }
    }

    fn open_folder_path(&self, excludes: bool) {
        self.with_ui(|s, ui| {
            let state = ui.global::<SettingsState>();
            if state.get_read_only() || state.get_path_open() || s.picking_folder.get() {
                return;
            }
            state.set_path_excludes(excludes);
            state.set_path_input(Default::default());
            state.set_path_error(Default::default());
            state.set_path_busy(false);
            state.set_path_open(true);
        });
    }

    fn dismiss_path(&self) {
        self.folder_request
            .set(self.folder_request.get().wrapping_add(1));
        self.with_ui(|_, ui| ui.global::<SettingsState>().set_path_open(false));
    }

    fn submit_folder_path(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<SettingsState>();
        if state.get_path_open() && !state.get_path_busy() {
            let text = state.get_path_input();
            self.validate_folder(PathBuf::from(text.trim().trim_matches('"')));
        }
    }

    fn validate_folder(&self, path: PathBuf) {
        let request = self.folder_request.get();
        self.with_ui(|_, ui| ui.global::<SettingsState>().set_path_busy(true));
        self.look_up(
            "albumen-check-folder",
            move || albumen_core_api::paths::local_folder(&path),
            move |s, resolved| s.folder_checked(request, resolved),
        );
    }

    fn folder_checked(&self, request: u64, resolved: Option<PathBuf>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<SettingsState>();
        if self.folder_request.get() != request || !state.get_path_open() {
            return;
        }
        state.set_path_busy(false);
        let Some(folder) = resolved else {
            state.set_path_error(
                self.locale
                    .get()
                    .pick(
                        "Enter the full path to an existing local folder.",
                        "请输入本地文件夹的完整路径。",
                    )
                    .into(),
            );
            return;
        };
        self.dismiss_path();
        if state.get_path_excludes() {
            self.exclude_folder(folder);
        } else {
            self.add_root(folder);
        }
    }

    fn pick_folder(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<SettingsState>();
        if !state.get_path_open() || state.get_path_busy() || self.picking_folder.replace(true) {
            return;
        }
        state.set_path_busy(true);
        let owner = extract_win32_hwnd(ui.window()).unwrap_or_default();
        if FOLDER_DIALOG_NEEDS_UI_THREAD {
            // The native dialog runs its own message loop. Borrow nothing across Show.
            self.folder_picked(pick_library_folder(owner));
            return;
        }
        let started = thread::Builder::new()
            .name("albumen-folder-dialog".to_owned())
            .spawn(move || on_ui(Self::folder_picked)(pick_library_folder(owner)));
        if let Err(err) = started {
            self.folder_picked(Err(err.into()));
        }
    }

    fn folder_picked(&self, picked: Result<Option<PathBuf>, ShellIntegrationError>) {
        self.picking_folder.set(false);
        let Some(ui) = self.ui.upgrade() else { return };
        let state = ui.global::<SettingsState>();
        if !state.get_path_open() {
            return;
        }
        state.set_path_busy(false);
        match picked {
            Ok(None) => {}
            Ok(Some(folder)) => self.validate_folder(folder),
            Err(_) => state.set_path_error(
                self.locale
                    .get()
                    .pick(
                        "Couldn’t open the folder dialog. Enter a path instead.",
                        "无法打开文件夹选择窗口，请直接输入路径。",
                    )
                    .into(),
            ),
        }
    }

    fn add_root(&self, root: PathBuf) {
        let mut added = None;
        self.update_settings(|s| added = s.add_library_root(root).ok());
        match added {
            Some(AddedRoot::New) => self.configure_library(),
            Some(AddedRoot::PartOf(outer)) => {
                let outer = folder_name(&outer);
                self.set_status(match self.locale.get() {
                    UiLocale::ZhCn => format!("此文件夹已包含在“{outer}”中"),
                    UiLocale::En => format!("This folder is already in “{outer}”"),
                });
            }
            None => self.set_status(
                self.locale
                    .get()
                    .pick("Couldn’t add the folder", "无法添加文件夹"),
            ),
        }
    }

    fn exclude_folder(&self, folder: PathBuf) {
        let mut done = None;
        self.update_settings(|s| done = s.exclude_folder(folder).ok());
        let locale = self.locale.get();
        match done {
            Some(Excluded::New) => self.configure_library(),
            Some(Excluded::PartOf(outer)) => {
                let outer = folder_name(&outer);
                self.set_status(match locale {
                    UiLocale::ZhCn => format!("“{outer}”已被排除，其中的文件夹也不会扫描"),
                    UiLocale::En => {
                        format!("“{outer}” is already excluded, including all folders in it")
                    }
                });
            }
            Some(Excluded::IsAdded) => self.set_status(locale.pick(
                "This folder is in your library. Remove it from the library instead.",
                "此文件夹已添加到图库。若要排除，请将它从图库中移除。",
            )),
            None => self.set_status(locale.pick("Couldn’t save your changes", "无法保存更改")),
        }
    }

    /// Looks into a place again that was skipped, or skips it from now on.
    fn change_rules(&self, change: impl FnOnce(&mut SettingsController) -> bool) {
        let mut saved = false;
        self.update_settings(|s| saved = change(s));
        if saved {
            self.configure_library();
        }
    }

    fn remove_folder(&self, index: i32) {
        let mut removed = None;
        self.update_settings(|s| {
            let root = usize::try_from(index)
                .ok()
                .and_then(|index| s.settings().library_roots.get(index).cloned());
            removed = root.filter(|root| s.remove_library_root(root).is_ok());
        });
        if let Some(root) = removed {
            self.configure_library();
            let name = folder_name(&root);
            self.set_status(match self.locale.get() {
                UiLocale::ZhCn => format!("已从图库移除“{name}”，原文件未改动"),
                UiLocale::En => {
                    format!("Removed “{name}” from the library. The original files are unchanged.")
                }
            });
        }
    }

    fn check_for_updates(&self) {
        let mut channel = None;
        self.update_settings(|s| {
            channel = s
                .mark_update_checking()
                .then(|| s.settings().update_channel);
        });
        if let Some(channel) = channel {
            self.look_up(
                "albumen-update-check",
                move || {
                    updater::check_for_update(albumen_core_api::VERSION, channel)
                        .map_err(|e| e.to_string())
                },
                |shell, result| shell.update_settings(|s| s.apply_update_check(result)),
            );
        }
    }

    fn download_update(&self) {
        let Some(exe) = self.exe_path.clone() else {
            self.update_settings(|s| {
                s.apply_download_error("Could not resolve executable path".to_owned());
            });
            return;
        };
        let mut request = None;
        self.update_settings(|s| {
            request = s
                .confirm_download_update()
                .map(|release| (release, s.paths().cache_dir.clone()));
        });
        if let Some((release, cache_dir)) = request {
            self.look_up(
                "albumen-update-download",
                move || stage_update(&release, &cache_dir, &exe),
                |shell, result| {
                    shell.update_settings(|s| match result {
                        Ok(version) => s.mark_update_ready(version),
                        Err(message) => s.apply_download_error(message),
                    });
                },
            );
        }
    }
}

fn folder_name(root: &Path) -> String {
    let name = root.file_name().unwrap_or(root.as_os_str());
    name.to_string_lossy().into_owned()
}

/// Downloads, verifies and swaps in the new executable. Returns its version.
fn stage_update(release: &ReleaseInfo, cache_dir: &Path, exe: &Path) -> Result<String, String> {
    let zip = cache_dir.join("updates").join(&release.asset_name);
    // Extract next to `exe` so the rename stays on one volume (`arch H-03`).
    let staging = exe
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".albumen-update-{}", std::process::id()));
    let staged = updater::download_and_verify_update(release, &zip)
        .and_then(|zip| {
            updater::extract_albumen_exe_safe(&zip, &staging, updater::MAX_EXTRACTED_EXE_BYTES)
        })
        .and_then(|new_exe| updater::stage_replace_exe(&new_exe, exe));
    let _ = std::fs::remove_dir_all(&staging);
    staged
        .map(|_| release.version.clone())
        .map_err(|e| e.to_string())
}

fn with_settings(change: impl FnOnce(&mut SettingsController)) {
    with_shell(|shell| shell.update_settings(change));
}

pub(super) fn wire(ui: &AppWindow) {
    let library = ui.global::<Library>();
    library.on_finish_setup(|confirm| with_shell(|s| s.finish_index_setup(confirm)));
    library.on_pause_scan(|| with_shell(AppShell::pause_scan));
    library.on_add_folder(|| with_shell(|shell| shell.open_folder_path(false)));
    library.on_choose_scope(|| with_shell(AppShell::choose_scope));
    library.on_index_photos(|| with_shell(AppShell::open_index_setup));
    library.on_scan_now(|| with_shell(AppShell::scan_now));

    let state = ui.global::<SettingsState>();
    state.on_set_theme_mode(|index| {
        with_shell(|shell| shell.set_theme(option_at(&THEMES, index)));
    });
    state.on_set_viewer_backdrop(|index| {
        with_shell(|shell| shell.set_viewer_backdrop(option_at(&BACKDROPS, index)));
    });
    state.on_set_animations(|index| {
        with_shell(|shell| shell.set_animations(option_at(&ANIMATIONS, index)));
    });
    state.on_set_filmstrip(|index| {
        with_settings(|s| {
            let _ = s.set_filmstrip(option_at(&FILMSTRIPS, index));
        });
    });
    state.on_set_quick_look(|index| {
        with_settings(|s| {
            let _ = s.set_quick_look(option_at(&QUICK_LOOKS, index));
        });
    });
    state.on_toggle_hdr(|| {
        with_settings(|s| {
            let next = !s.settings().hdr_photos;
            let _ = s.set_hdr_photos(next);
        });
    });
    state.on_set_language(|index| {
        with_shell(|shell| shell.set_language(index));
    });
    state.on_set_auto_scan(|index| {
        with_shell(|shell| shell.set_auto_scan(option_at(&AUTO_SCANS, index)));
    });
    state.on_toggle_high_contrast(|| {
        with_shell(|shell| {
            shell.with_ui(|shell, ui| {
                let _ = shell.chrome.toggle_high_contrast(ui);
            });
        });
    });
    state.on_remove_folder(|index| with_shell(|shell| shell.remove_folder(index)));
    state.on_exclude_folder(|| with_shell(|shell| shell.open_folder_path(true)));
    state.on_submit_path(|| with_shell(AppShell::submit_folder_path));
    state.on_dismiss_path(|| with_shell(AppShell::dismiss_path));
    state.on_browse_path(|| with_shell(AppShell::pick_folder));
    state.on_include_folder(|index| {
        with_shell(|shell| {
            shell.change_rules(|s| {
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                s.include_folder(index).is_ok()
            });
        });
    });
    state.on_toggle_skip_documents(|| {
        with_shell(|shell| {
            shell.change_rules(|s| {
                let next = !s.settings().skip_documents;
                s.set_skip_documents(next).is_ok()
            });
        });
    });
    state.on_toggle_skip_app_folders(|| {
        with_shell(|shell| {
            shell.change_rules(|s| {
                let next = !s.settings().skip_app_folders;
                s.set_skip_app_folders(next).is_ok()
            });
        });
    });
    state.on_toggle_skip_hidden(|| {
        with_shell(|shell| {
            shell.change_rules(|s| {
                let next = !s.settings().skip_hidden;
                s.set_skip_hidden(next).is_ok()
            });
        });
    });
    state.on_enable_integration(|| {
        with_settings(|s| {
            let _ = s.enable_shell_integration(false);
        });
    });
    state.on_remove_integration(|| {
        with_settings(|s| {
            let _ = s.remove_shell_integration();
        });
    });
    state.on_open_default_apps(|| {
        with_settings(|s| {
            let _ = s.launch_default_apps();
        });
    });
    state.on_toggle_check_on_startup(|| {
        with_settings(|s| {
            let next = !s.settings().check_updates_on_startup;
            let _ = s.set_check_updates_on_startup(next);
        });
    });
    state.on_set_update_channel(|index| {
        with_settings(|s| {
            let _ = s.set_update_channel(option_at(&CHANNELS, index));
        });
    });
    state.on_check_updates(|| with_shell(AppShell::check_for_updates));
    state.on_download_update(|| with_shell(AppShell::download_update));
    state.on_dismiss_update(|| with_settings(SettingsController::dismiss_update_prompt));
    state.on_restart_to_update(|| {
        with_shell(|shell| {
            // The new process starts only after this one closed its IPC server (`arch C-03`).
            shell.restart_after_exit.set(true);
            let _ = slint::quit_event_loop();
        });
    });
    state.on_open_diagnostics(|| {
        with_shell(|shell| {
            shell.with_ui(|_, ui| ui.global::<DiagnosticsState>().set_open(true));
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_positions_round_trip_and_fall_back_to_the_default() {
        for (index, backdrop) in BACKDROPS.iter().enumerate() {
            let index = i32::try_from(index).unwrap();
            assert_eq!(index_of(&BACKDROPS, backdrop), index);
            assert_eq!(option_at(&BACKDROPS, index), *backdrop);
        }
        assert_eq!(option_at(&THEMES, -1), ThemeModeSetting::FollowSystem);
        assert_eq!(option_at(&BACKDROPS, 99), ViewerBackdropSetting::Dark);
        assert_eq!(option_at(&CHANNELS, 1), UpdateChannel::Beta);
    }

    #[test]
    fn one_line_says_what_is_skipped() {
        let mut settings = AppSettings::default();
        let summary = |settings: &AppSettings, documents, locale| {
            skipped_summary(settings, documents, locale)
        };
        let (zh, en) = (UiLocale::ZhCn, UiLocale::En);
        assert_eq!(summary(&settings, true, zh), "隐藏项");
        settings.skip_documents = true;
        settings.skip_app_folders = true;
        assert_eq!(summary(&settings, true, zh), "文档、聊天应用、隐藏项");
        assert_eq!(
            summary(&settings, true, en),
            "Documents, chat apps, hidden items"
        );
        assert_eq!(summary(&settings, false, en), "Chat apps, hidden items");
        settings.skip_app_folders = false;
        settings.excluded_folders = vec!["/data/Scans".into(), "/data/scratch".into()];
        assert_eq!(summary(&settings, false, zh), "隐藏项、Scans、scratch");
        settings.excluded_folders.push("/data/Old".into());
        assert_eq!(
            summary(&settings, false, en),
            "Hidden items, 3 other folders"
        );
        settings.excluded_folders.clear();
        settings.skip_hidden = false;
        assert_eq!(summary(&settings, false, zh), "无");
        settings.excluded_folders.push("/data/scratch".into());
        assert_eq!(
            summary(&settings, false, en),
            "scratch",
            "names stay as they are"
        );
    }
}
