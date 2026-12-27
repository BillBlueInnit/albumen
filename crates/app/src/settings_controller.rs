//! Settings page controller connecting `settings-view.slint` to `albumen-core-api`.
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};

use albumen_core_api::paths::AppPaths;
use albumen_core_api::settings::{
    AppSettings, SETTINGS_SCHEMA_VERSION, SettingsError, ThemeModeSetting, UpdateChannel,
    ViewerBackdropSetting, load_settings, save_settings,
};
use albumen_core_api::shell_integration::{
    DEFAULT_IMAGE_EXTENSIONS, ShellIntegrationError, ShellIntegrationStatus,
    open_default_apps_settings, query_status, register_shell_integration,
    unregister_shell_integration,
};
use albumen_core_api::updater::{ReleaseInfo, UpdateCheckResult};

/// Active section index inside the Settings view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SettingsSection {
    #[default]
    General,
    Appearance,
    Folders,
    SystemIntegration,
    Updates,
    About,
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
    active_section: SettingsSection,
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

        Self {
            exe_path,
            paths,
            settings,
            active_section: SettingsSection::General,
            shell_status,
            update_state: UpdateUiState::Idle,
            pending_release: None,
            status_message,
            read_only_reason,
        }
    }

    pub(crate) fn settings(&self) -> &AppSettings {
        &self.settings
    }

    pub(crate) fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub(crate) fn active_section(&self) -> SettingsSection {
        self.active_section
    }

    pub(crate) fn set_active_section(&mut self, section: SettingsSection) {
        self.active_section = section;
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

    pub(crate) fn set_status_message(&mut self, msg: Option<String>) {
        self.status_message = msg;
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

    pub(crate) fn set_theme_mode(&mut self, mode: ThemeModeSetting) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let prev = self.settings.theme_mode;
        self.settings.theme_mode = mode;
        if let Err(err) = self.persist() {
            self.settings.theme_mode = prev;
            self.status_message = Some(format!("Failed to save config.toml: {err}"));
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn set_viewer_backdrop(
        &mut self,
        backdrop: ViewerBackdropSetting,
    ) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let prev = self.settings.viewer_background;
        self.settings.viewer_background = backdrop;
        if let Err(err) = self.persist() {
            self.settings.viewer_background = prev;
            self.status_message = Some(format!("Failed to save config.toml: {err}"));
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn set_update_channel(
        &mut self,
        channel: UpdateChannel,
    ) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let prev = self.settings.update_channel;
        self.settings.update_channel = channel;
        if let Err(err) = self.persist() {
            self.settings.update_channel = prev;
            self.status_message = Some(format!("Failed to save config.toml: {err}"));
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn set_check_updates_on_startup(
        &mut self,
        enabled: bool,
    ) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let prev = self.settings.check_updates_on_startup;
        self.settings.check_updates_on_startup = enabled;
        if let Err(err) = self.persist() {
            self.settings.check_updates_on_startup = prev;
            self.status_message = Some(format!("Failed to save config.toml: {err}"));
            return Err(err);
        }
        Ok(())
    }

    #[expect(dead_code, reason = "wired when native folder picker is added")]
    pub(crate) fn add_library_root(&mut self, root: PathBuf) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        if !self.settings.library_roots.contains(&root) {
            self.settings.library_roots.push(root);
            if let Err(err) = self.persist() {
                self.settings.library_roots.pop();
                self.status_message = Some(format!("Failed to save config.toml: {err}"));
                return Err(err);
            }
        }
        Ok(())
    }

    pub(crate) fn remove_library_root(&mut self, root: &Path) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let prev = self.settings.library_roots.clone();
        self.settings.library_roots.retain(|r| r != root);
        if let Err(err) = self.persist() {
            self.settings.library_roots = prev;
            self.status_message = Some(format!("Failed to save config.toml: {err}"));
            return Err(err);
        }
        Ok(())
    }

    #[expect(dead_code, reason = "wired when cache-directory picker is added")]
    pub(crate) fn set_custom_cache_dir(
        &mut self,
        dir: Option<PathBuf>,
    ) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        let prev = self.settings.custom_cache_dir.clone();
        self.settings.custom_cache_dir = dir;
        if let Err(err) = self.persist() {
            self.settings.custom_cache_dir = prev;
            self.status_message = Some(format!("Failed to save config.toml: {err}"));
            return Err(err);
        }
        Ok(())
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

    pub(crate) fn persist(&mut self) -> Result<(), SettingsError> {
        self.ensure_writable()?;
        save_settings(&self.paths.config_path(), &self.settings)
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
        }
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
