//! Settings page controller connecting `settings-view.slint` to `albumen-core-api`.
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};

use albumen_core_api::paths::AppPaths;
use albumen_core_api::settings::{
    AnimationSetting, AppSettings, AutoScanSetting, FilmstripSetting, QuickLookSetting,
    SETTINGS_SCHEMA_VERSION, SettingsError, ThemeModeSetting, UpdateChannel, ViewerBackdropSetting,
    load_settings, save_settings,
};
use albumen_core_api::shell_integration::{
    DEFAULT_IMAGE_EXTENSIONS, ShellIntegrationError, ShellIntegrationStatus,
    open_default_apps_settings, query_status, register_shell_integration,
    unregister_shell_integration,
};
use albumen_core_api::updater::{ReleaseInfo, UpdateCheckResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AddedRoot {
    New,
    /// Its photos were in the library already, through this folder.
    PartOf(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Excluded {
    New,
    /// It was left out already, with this folder.
    PartOf(PathBuf),
    /// The user has added this very folder to the library.
    IsAdded,
}

/// Reason `config.toml` is locked read-only so user data is never silently overwritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadOnlyReason {
    SchemaTooNew(u32),
    CorruptOrUnreadable,
}

/// Manual-confirm updater UI state (never auto-downloads without user confirmation).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum UpdateUiState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    ConfirmAvailable {
        version: String,
        release_notes: String,
        asset_name: String,
        size_bytes: u64,
    },
    Downloading {
        version: String,
    },
    ReadyToRestart {
        version: String,
    },
    Error(String),
}

/// Stateful controller backing `SettingsView`.
#[derive(Debug)]
pub(crate) struct SettingsController {
    exe_path: PathBuf,
    paths: AppPaths,
    settings: AppSettings,
    shell_status: ShellIntegrationStatus,
    update_state: UpdateUiState,
    pending_release: Option<ReleaseInfo>,
    status_message: Option<String>,
    read_only_reason: Option<ReadOnlyReason>,
}

impl SettingsController {
    /// Initializes settings state from disk, locking read-only on ANY load failure
    /// (newer schema, corrupt TOML, or I/O error) so user files are never destroyed.
    pub(crate) fn load(exe_path: PathBuf, paths: AppPaths) -> Self {
        Self::load_with_pictures(exe_path, paths, albumen_core_api::paths::pictures_dir)
    }

    fn load_with_pictures(
        exe_path: PathBuf,
        paths: AppPaths,
        pictures: impl FnOnce() -> Option<PathBuf>,
    ) -> Self {
        let mut status_message = None;
        let mut read_only_reason = None;

        let settings = match load_settings(&paths.config_path()) {
            Ok(outcome) => outcome.settings,
            Err(SettingsError::SchemaTooNew { found, supported }) => {
                read_only_reason = Some(ReadOnlyReason::SchemaTooNew(found));
                status_message = Some(format!(
                    "Config schema v{found} is newer than v{supported}; settings are read-only."
                ));
                AppSettings::default()
            }
            Err(err) => {
                read_only_reason = Some(ReadOnlyReason::CorruptOrUnreadable);
                status_message = Some(format!(
                    "Could not load config.toml ({err}); settings are read-only to protect your file."
                ));
                AppSettings::default()
            }
        };

        let shell_status = query_status(&exe_path, paths.is_portable);

        let mut controller = Self {
            exe_path,
            paths,
            settings,
            shell_status,
            update_state: UpdateUiState::Idle,
            pending_release: None,
            status_message,
            read_only_reason,
        };
        // Never reinstate the legacy grant, even when an upgrade cannot be saved.
        let settings = &mut controller.settings;
        if settings.all_local_disks_authorized && !settings.scans_all_drives() {
            settings.all_local_disks_authorized = false;
            if settings.library_roots.is_empty() {
                settings.library_roots.extend(pictures());
            }
            if !settings.library_roots.is_empty() {
                settings.scan_scope_version = AppSettings::SCAN_SCOPE_VERSION;
            }
            let _ = controller.persist();
        }
        controller
    }

    pub(crate) fn settings(&self) -> &AppSettings {
        &self.settings
    }

    pub(crate) fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub(crate) fn shell_status(&self) -> &ShellIntegrationStatus {
        &self.shell_status
    }

    pub(crate) fn update_state(&self) -> &UpdateUiState {
        &self.update_state
    }

    pub(crate) fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only_reason.is_some()
    }

    fn read_only_error(&self) -> SettingsError {
        match self.read_only_reason {
            Some(ReadOnlyReason::SchemaTooNew(found)) => SettingsError::SchemaTooNew {
                found,
                supported: SETTINGS_SCHEMA_VERSION,
            },
            _ => SettingsError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "config.toml is read-only to preserve the existing file",
            )),
        }
    }

    fn ensure_writable(&self) -> Result<(), SettingsError> {
        if self.is_read_only() {
            Err(self.read_only_error())
        } else {
            Ok(())
        }
    }

    /// Change only the chosen field. Restore it when the atomic save fails.
    fn set_option<T: Clone>(
        &mut self,
        field: fn(&mut AppSettings) -> &mut T,
        value: T,
    ) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let previous = std::mem::replace(field(&mut self.settings), value);
        self.persist()
            .inspect_err(|_| *field(&mut self.settings) = previous)
    }

    pub(crate) fn set_theme_mode(&mut self, value: ThemeModeSetting) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.theme_mode, value)
    }

    pub(crate) fn set_animations(&mut self, value: AnimationSetting) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.animations, value)
    }

    pub(crate) fn set_filmstrip(&mut self, value: FilmstripSetting) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.filmstrip, value)
    }

    pub(crate) fn set_quick_look(&mut self, value: QuickLookSetting) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.quick_look, value)
    }

    pub(crate) fn set_hdr_photos(&mut self, value: bool) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.hdr_photos, value)
    }

    /// Without a language, the one of the system is used.
    pub(crate) fn set_language(&mut self, value: Option<String>) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.locale, value)
    }

    pub(crate) fn set_auto_scan(&mut self, value: AutoScanSetting) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.auto_scan, value)
    }

    pub(crate) fn set_viewer_backdrop(
        &mut self,
        value: ViewerBackdropSetting,
    ) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.viewer_background, value)
    }

    pub(crate) fn set_update_channel(&mut self, value: UpdateChannel) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.update_channel, value)
    }

    pub(crate) fn set_check_updates_on_startup(
        &mut self,
        value: bool,
    ) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.check_updates_on_startup, value)
    }

    /// Scope and privacy preferences change together, only on confirmation.
    pub(crate) fn confirm_scope(
        &mut self,
        pictures: Option<PathBuf>,
        skip_hidden: bool,
    ) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let previous = self.settings.clone();
        self.settings.scan_scope_version = AppSettings::SCAN_SCOPE_VERSION;
        self.settings.all_local_disks_authorized = pictures.is_none();
        self.settings.library_roots = pictures.into_iter().collect();
        self.settings.skip_hidden = skip_hidden;
        self.persist().inspect_err(|_| self.settings = previous)
    }

    /// Adds a folder. One that lies inside another would show its photos twice, so an
    /// outer folder replaces those inside it, and an inner one is not added.
    pub(crate) fn add_library_root(&mut self, root: PathBuf) -> Result<AddedRoot, SettingsError> {
        self.ensure_writable()?;
        // Both the native picker and path entry supply resolved paths.
        let roots = &mut self.settings.library_roots;
        if let Some(outer) = roots.iter().find(|known| root.starts_with(known)) {
            return Ok(AddedRoot::PartOf(outer.clone()));
        }
        let previous = roots.clone();
        roots.retain(|known| !known.starts_with(&root));
        roots.push(root);
        let seen = std::mem::replace(&mut self.settings.all_local_disks_authorized, false);
        let version = std::mem::replace(
            &mut self.settings.scan_scope_version,
            AppSettings::SCAN_SCOPE_VERSION,
        );
        if let Err(err) = self.persist() {
            self.settings.scan_scope_version = version;
            self.settings.all_local_disks_authorized = seen;
            self.settings.library_roots = previous;
            return Err(err);
        }
        Ok(AddedRoot::New)
    }

    /// Leaves a folder out of every scan. One that lies in another excluded one adds nothing.
    pub(crate) fn exclude_folder(&mut self, folder: PathBuf) -> Result<Excluded, SettingsError> {
        self.ensure_writable()?;
        if self.settings.library_roots.contains(&folder) {
            return Ok(Excluded::IsAdded);
        }
        let folders = &mut self.settings.excluded_folders;
        if let Some(outer) = folders.iter().find(|known| folder.starts_with(known)) {
            return Ok(Excluded::PartOf(outer.clone()));
        }
        let previous = folders.clone();
        folders.retain(|known| !known.starts_with(&folder));
        folders.push(folder);
        self.persist()
            .inspect_err(|_| self.settings.excluded_folders = previous)?;
        Ok(Excluded::New)
    }

    pub(crate) fn include_folder(&mut self, index: usize) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let previous = self.settings.excluded_folders.clone();
        if index < previous.len() {
            self.settings.excluded_folders.remove(index);
        }
        self.persist()
            .inspect_err(|_| self.settings.excluded_folders = previous)
    }

    pub(crate) fn set_skip_documents(&mut self, value: bool) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.skip_documents, value)
    }

    pub(crate) fn set_skip_app_folders(&mut self, value: bool) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.skip_app_folders, value)
    }

    pub(crate) fn set_skip_hidden(&mut self, value: bool) -> Result<(), SettingsError> {
        self.set_option(|settings| &mut settings.skip_hidden, value)
    }

    pub(crate) fn reload_roots(&mut self) {
        if let Ok(loaded) = load_settings(&self.paths.config_path()) {
            self.settings.library_roots = loaded.settings.library_roots;
        }
    }

    pub(crate) fn remove_library_root(&mut self, root: &Path) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let previous = self.settings.clone();
        self.settings.library_roots.retain(|r| r != root);
        self.settings.all_local_disks_authorized = false;
        self.settings.scan_scope_version = AppSettings::SCAN_SCOPE_VERSION;
        self.persist().inspect_err(|_| self.settings = previous)
    }

    pub(crate) fn enable_shell_integration(
        &mut self,
        allow_in_portable: bool,
    ) -> Result<(), ShellIntegrationError> {
        if self.is_read_only() {
            let msg = "Settings are read-only; shell integration was not changed.".to_string();
            self.status_message = Some(msg.clone());
            return Err(ShellIntegrationError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                msg,
            )));
        }
        register_shell_integration(
            &self.exe_path,
            self.paths.is_portable,
            allow_in_portable,
            DEFAULT_IMAGE_EXTENSIONS,
        )
        .inspect_err(|err| {
            self.status_message = Some(format!("Shell integration failed: {err}"));
        })?;
        self.settings.shell_integration_enabled = true;
        if let Err(err) = self.persist() {
            self.status_message = Some(format!("Registered, but failed to save config: {err}"));
        }
        self.shell_status = query_status(&self.exe_path, self.paths.is_portable);
        Ok(())
    }

    pub(crate) fn remove_shell_integration(&mut self) -> Result<(), ShellIntegrationError> {
        if self.is_read_only() {
            let msg = "Settings are read-only; shell integration was not changed.".to_string();
            self.status_message = Some(msg.clone());
            return Err(ShellIntegrationError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                msg,
            )));
        }
        unregister_shell_integration(DEFAULT_IMAGE_EXTENSIONS).inspect_err(|err| {
            self.status_message = Some(format!("Failed to remove shell integration: {err}"));
        })?;
        self.settings.shell_integration_enabled = false;
        if let Err(err) = self.persist() {
            self.status_message = Some(format!("Removed, but failed to save config: {err}"));
        }
        self.shell_status = query_status(&self.exe_path, self.paths.is_portable);
        Ok(())
    }

    pub(crate) fn launch_default_apps(&mut self) -> Result<(), ShellIntegrationError> {
        open_default_apps_settings().inspect_err(|err| {
            self.status_message = Some(format!("Could not open Default Apps: {err}"));
        })
    }

    /// Transitions to `Checking` unless an update check or download is already in progress.
    pub(crate) fn mark_update_checking(&mut self) -> bool {
        if matches!(
            self.update_state,
            UpdateUiState::Checking | UpdateUiState::Downloading { .. }
        ) {
            return false;
        }
        self.update_state = UpdateUiState::Checking;
        true
    }

    pub(crate) fn apply_update_check(&mut self, result: Result<UpdateCheckResult, String>) {
        match result {
            Ok(UpdateCheckResult::UpToDate) => {
                self.pending_release = None;
                self.update_state = UpdateUiState::UpToDate;
            }
            Ok(UpdateCheckResult::UpdateAvailable(info)) => {
                self.update_state = UpdateUiState::ConfirmAvailable {
                    version: info.version.clone(),
                    release_notes: info.release_notes.clone(),
                    asset_name: info.asset_name.clone(),
                    size_bytes: info.size_bytes,
                };
                self.pending_release = Some(info);
            }
            Err(msg) => {
                self.pending_release = None;
                self.update_state = UpdateUiState::Error(msg);
            }
        }
    }

    /// Returns a clone of the pending release when the user explicitly confirms
    /// download (retaining `pending_release` so failed downloads can be retried).
    pub(crate) fn confirm_download_update(&mut self) -> Option<ReleaseInfo> {
        let info = self.pending_release.clone()?;
        self.update_state = UpdateUiState::Downloading {
            version: info.version.clone(),
        };
        Some(info)
    }

    /// Records a download/staging error while preserving `pending_release` for retry.
    pub(crate) fn apply_download_error(&mut self, msg: String) {
        if let Some(info) = &self.pending_release {
            self.update_state = UpdateUiState::ConfirmAvailable {
                version: info.version.clone(),
                release_notes: format!("Download failed: {msg}\n\n{}", info.release_notes),
                asset_name: info.asset_name.clone(),
                size_bytes: info.size_bytes,
            };
        } else {
            self.update_state = UpdateUiState::Error(msg);
        }
    }

    pub(crate) fn dismiss_update_prompt(&mut self) {
        self.pending_release = None;
        self.update_state = UpdateUiState::Idle;
    }

    pub(crate) fn mark_update_ready(&mut self, version: String) {
        self.pending_release = None;
        self.update_state = UpdateUiState::ReadyToRestart { version };
    }

    fn persist(&mut self) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let result = save_settings(&self.paths.config_path(), &self.settings);
        self.status_message = result
            .as_ref()
            .err()
            .map(|err| format!("Failed to save config.toml: {err}"));
        result
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("albumen-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("mkdir");
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn excluded_folders_are_kept_and_never_twice() {
        let tmp = TempDir::new("exclude");
        let dir = |name: &str| {
            let dir = tmp.0.join(name);
            fs::create_dir_all(&dir).expect("mkdir");
            albumen_core_api::paths::real_folder(dir)
        };
        let paths = AppPaths::resolve(&tmp.0.join("bin/albumen"), Some(&tmp.0.join("app")), None);
        let paths = paths.expect("paths");
        let load = || SettingsController::load(tmp.0.join("bin/albumen"), paths.clone());
        let mut ctrl = load();
        assert!(!ctrl.settings().skip_documents && !ctrl.settings().skip_app_folders);
        ctrl.set_skip_app_folders(true).unwrap();
        ctrl.set_skip_documents(true).unwrap();
        assert!(load().settings().skip_documents && load().settings().skip_app_folders);
        ctrl.add_library_root(dir("photos")).expect("root");
        assert_eq!(
            ctrl.exclude_folder(dir("photos")).unwrap(),
            Excluded::IsAdded
        );
        assert_eq!(
            ctrl.exclude_folder(dir("photos/a/b")).unwrap(),
            Excluded::New
        );
        assert_eq!(ctrl.exclude_folder(dir("photos/a")).unwrap(), Excluded::New);
        assert_eq!(
            ctrl.exclude_folder(dir("photos/a/c")).unwrap(),
            Excluded::PartOf(dir("photos/a"))
        );
        ctrl.set_skip_app_folders(false).unwrap();
        let mut ctrl = load();
        assert_eq!(ctrl.settings().excluded_folders, [dir("photos/a")]);
        let documents = Some(dir("documents"));
        let rules = ctrl.settings().scan_rules(documents.clone());
        assert_eq!(rules.folders, [dir("photos/a"), dir("documents")]);
        assert!(!rules.skip_app_folders && rules.skip_hidden);
        ctrl.set_skip_hidden(false).unwrap();
        assert!(!load().settings().scan_rules(None).skip_hidden);
        ctrl.include_folder(0).unwrap();
        ctrl.set_skip_documents(false).unwrap();
        assert!(load().settings().scan_rules(documents).folders.is_empty());
    }

    fn write_file(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        let mut f = File::create(path).expect("create");
        f.write_all(text.as_bytes()).expect("write");
        f.sync_all().expect("sync");
    }

    fn test_paths(base: &Path) -> AppPaths {
        AppPaths {
            data_dir: base.join("data"),
            cache_dir: base.join("cache"),
            is_portable: true,
            custom_cache_active: false,
            unused_data: None,
        }
    }

    #[test]
    fn empty_scope_requires_independent_disk_consent_and_narrowing_revokes_it() {
        let dir = TempDir::new("all-disks");
        let paths = test_paths(&dir.0);
        let load = || SettingsController::load(dir.0.join("albumen.exe"), paths.clone());
        let mut ctrl = load();
        assert!(!ctrl.settings().all_local_disks_authorized);
        assert!(ctrl.settings().library_roots.is_empty());
        ctrl.confirm_scope(None, false).unwrap();
        assert!(load().settings().all_local_disks_authorized);
        let photos = dir.0.join("Photos");
        ctrl.add_library_root(photos.clone()).unwrap();
        assert!(!load().settings().all_local_disks_authorized);
        ctrl.remove_library_root(&photos).unwrap();
        assert!(load().settings().library_roots.is_empty());
        assert!(!load().settings().scans_all_drives());
        assert!(!load().settings().skip_hidden);
        ctrl.confirm_scope(None, false).unwrap();
        assert!(load().settings().library_roots.is_empty());
        assert!(load().settings().all_local_disks_authorized);
    }

    #[test]
    fn old_disk_grants_narrow_once_and_custom_folders_win() {
        let dir = TempDir::new("migration");
        let paths = test_paths(&dir.0);
        let pictures = dir.0.join("图片");
        let load = |candidate| {
            SettingsController::load_with_pictures(dir.0.join("albumen"), paths.clone(), || {
                candidate
            })
        };
        let legacy = "all_local_disks_authorized = true\nfuture = 42\n";
        write_file(&paths.config_path(), legacy);
        let ctrl = load(Some(pictures.clone()));
        assert_eq!(
            ctrl.settings().library_roots,
            std::slice::from_ref(&pictures)
        );
        assert!(!ctrl.settings().all_local_disks_authorized);
        assert!(ctrl.settings().skip_hidden);
        assert!(!ctrl.settings().skip_documents && !ctrl.settings().skip_app_folders);
        assert_eq!(load(None).settings(), ctrl.settings());
        assert_eq!(ctrl.settings().extra["future"].as_integer(), Some(42));

        write_file(&paths.config_path(), legacy);
        let mut ctrl = load(None);
        assert!(ctrl.settings().library_roots.is_empty());
        assert!(!load(Some(pictures.clone())).settings().scans_all_drives());
        ctrl.confirm_scope(None, false).unwrap();
        assert!(load(Some(pictures.clone())).settings().scans_all_drives());
        assert!(!load(None).settings().skip_hidden);

        let other = dir.0.join("Other");
        let mut settings = ctrl.settings().clone();
        settings.library_roots = vec![other.clone()];
        settings.scan_scope_version = 0;
        save_settings(&paths.config_path(), &settings).unwrap();
        let mut ctrl = load(Some(pictures.clone()));
        assert_eq!(ctrl.settings().library_roots, [other]);
        assert!(!ctrl.settings().all_local_disks_authorized);
        ctrl.confirm_scope(Some(pictures.clone()), true).unwrap();
        assert_eq!(load(None).settings().library_roots, [pictures]);
        assert!(!load(None).settings().scans_all_drives());
    }

    #[test]
    fn choices_survive_restart_and_failed_saves_roll_back() {
        let dir = TempDir::new("settings-choices");
        let paths = test_paths(&dir.0);
        let load = || SettingsController::load(dir.0.join("albumen.exe"), paths.clone());
        let mut ctrl = load();

        // A file in place of the data directory makes writes fail even as root.
        write_file(&paths.data_dir, "blocked");
        assert!(ctrl.confirm_scope(None, false).is_err());
        assert!(!ctrl.settings().scans_all_drives());
        assert!(ctrl.settings().skip_hidden);
        assert!(ctrl.set_filmstrip(FilmstripSetting::Large).is_err());
        assert_eq!(ctrl.settings().filmstrip, FilmstripSetting::Small);
        assert!(ctrl.status_message().is_some());
        fs::remove_file(&paths.data_dir).unwrap();

        ctrl.set_theme_mode(ThemeModeSetting::Dark).unwrap();
        assert!(ctrl.status_message().is_none());
        ctrl.set_animations(AnimationSetting::Reduced).unwrap();
        ctrl.set_auto_scan(AutoScanSetting::Off).unwrap();
        ctrl.set_viewer_backdrop(ViewerBackdropSetting::Grey)
            .unwrap();
        ctrl.set_filmstrip(FilmstripSetting::Large).unwrap();
        ctrl.set_quick_look(QuickLookSetting::Small).unwrap();
        ctrl.set_language(Some("en".into())).unwrap();
        ctrl.set_update_channel(UpdateChannel::Beta).unwrap();
        ctrl.set_check_updates_on_startup(false).unwrap();
        let restored = load();
        assert!(!restored.is_read_only());
        assert_eq!(restored.settings(), ctrl.settings());
    }

    #[test]
    fn schema_too_new_preserves_version_and_blocks_all_mutations() {
        let dir = TempDir::new("settings-newer");
        let paths = test_paths(&dir.0);
        let original = "schema_version = 42\ntheme_mode = \"dark\"\n";
        write_file(&paths.config_path(), original);

        let mut ctrl = SettingsController::load(dir.0.join("albumen.exe"), paths.clone());
        assert!(ctrl.is_read_only());

        let err = ctrl.set_theme_mode(ThemeModeSetting::Light).unwrap_err();
        assert!(matches!(err, SettingsError::SchemaTooNew { found: 42, .. }));
        assert_eq!(ctrl.settings().theme_mode, ThemeModeSetting::FollowSystem);
        assert!(ctrl.enable_shell_integration(true).is_err());
        assert!(ctrl.remove_shell_integration().is_err());
        assert_eq!(fs::read_to_string(paths.config_path()).unwrap(), original);
    }

    #[test]
    fn corrupt_config_is_read_only_and_never_overwritten() {
        let dir = TempDir::new("settings-corrupt");
        let paths = test_paths(&dir.0);
        let broken = "schema_version = [unclosed";
        write_file(&paths.config_path(), broken);

        let mut ctrl = SettingsController::load(dir.0.join("albumen.exe"), paths.clone());
        assert!(ctrl.is_read_only());
        assert!(
            ctrl.set_viewer_backdrop(ViewerBackdropSetting::Black)
                .is_err()
        );
        assert!(ctrl.set_update_channel(UpdateChannel::Beta).is_err());
        assert!(ctrl.set_check_updates_on_startup(false).is_err());
        assert_eq!(fs::read_to_string(paths.config_path()).unwrap(), broken);
    }

    #[test]
    fn updater_guards_prevent_double_check_and_allow_download_retry() {
        let dir = TempDir::new("settings-updater");
        let paths = test_paths(&dir.0);
        let mut ctrl = SettingsController::load(dir.0.join("albumen.exe"), paths);

        assert!(ctrl.mark_update_checking());
        assert!(!ctrl.mark_update_checking());

        let info = ReleaseInfo {
            version: "0.2.0".to_string(),
            tag_name: "v0.2.0".to_string(),
            prerelease: false,
            release_notes: "Notes".to_string(),
            html_url: "https://github.com/BillBlueInnit/albumen/releases/tag/v0.2.0".to_string(),
            asset_name: "albumen-0.2.0-windows-x64.zip".to_string(),
            download_url: "https://github.com/BillBlueInnit/albumen/releases/download/v0.2.0/albumen-0.2.0-windows-x64.zip".to_string(),
            sha256: "a".repeat(64),
            size_bytes: 1024,
        };
        ctrl.apply_update_check(Ok(UpdateCheckResult::UpdateAvailable(info)));
        let first = ctrl.confirm_download_update().expect("first confirm");
        assert_eq!(first.version, "0.2.0");
        assert!(!ctrl.mark_update_checking());

        ctrl.apply_download_error("timeout".to_string());
        let retry = ctrl.confirm_download_update().expect("retry retained");
        assert_eq!(retry.version, "0.2.0");

        ctrl.mark_update_ready("0.2.0".to_string());
        assert!(ctrl.confirm_download_update().is_none());
    }
}
