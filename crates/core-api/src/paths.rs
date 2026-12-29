//! Standard vs portable data/cache directory resolution (ADR 0016).
#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Marker file next to `albumen.exe` that activates portable mode (ADR 0016).
pub const PORTABLE_MARKER_FILE: &str = "portable.txt";

/// Errors returned when resolving or creating application directories.
#[derive(Debug, Error)]
pub enum PathsError {
    /// Executable path had no parent directory.
    #[error("executable path has no parent directory")]
    InvalidExePath,
    /// Neither portable mode nor `LOCALAPPDATA` was available.
    #[error("LOCALAPPDATA is unavailable and portable.txt was not found")]
    MissingLocalAppData,
    /// Linux: neither the XDG variables nor `HOME` name a directory.
    #[error("HOME is not set and portable.txt was not found")]
    MissingHome,
    /// Directory creation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Resolved data and cache directory roots for the running Albumen instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// Precious user data (`config.toml`, `library.db`, `backups/`).
    pub data_dir: PathBuf,
    /// Rebuildable cache (`index.db`, `thumbs/`, `logs/`, `crashes/`, `poison.journal`).
    pub cache_dir: PathBuf,
    /// `true` when `<exe_dir>\portable.txt` was detected.
    pub is_portable: bool,
    /// `true` when `cache_dir` was overridden via `custom_cache_dir`.
    pub custom_cache_active: bool,
}

impl AppPaths {
    /// Resolves standard vs portable storage directories cleanly without reading
    /// environment variables (deterministic for tests).
    pub fn resolve(
        exe_path: &Path,
        local_app_data: Option<&Path>,
        custom_cache_dir: Option<&Path>,
    ) -> Result<Self, PathsError> {
        let exe_dir = exe_path.parent().ok_or(PathsError::InvalidExePath)?;
        let is_portable = exe_dir.join(PORTABLE_MARKER_FILE).is_file();

        let (data_dir, default_cache_dir) = if is_portable {
            (exe_dir.join("data"), exe_dir.join("cache"))
        } else {
            let base = local_app_data
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or(PathsError::MissingLocalAppData)?
                .join("Albumen");
            (base.join("data"), base.join("cache"))
        };

        let (cache_dir, custom_cache_active) = match custom_cache_dir {
            Some(custom) if !custom.as_os_str().is_empty() => (custom.to_path_buf(), true),
            _ => (default_cache_dir, false),
        };

        Ok(Self {
            data_dir,
            cache_dir,
            is_portable,
            custom_cache_active,
        })
    }

    /// Resolves the XDG layout: precious files under the data directory, everything
    /// rebuildable under the cache directory, which backup tools skip.
    #[cfg(target_os = "linux")]
    pub fn resolve_from_env(custom_cache_dir: Option<&Path>) -> Result<Self, PathsError> {
        use albumen_platform_linux::xdg;
        let exe = std::env::current_exe()?;
        let portable = exe
            .parent()
            .is_some_and(|dir| dir.join(PORTABLE_MARKER_FILE).is_file());
        if portable {
            return Self::resolve(&exe, None, custom_cache_dir);
        }
        let (data, cache) = xdg::data_home()
            .zip(xdg::cache_home())
            .ok_or(PathsError::MissingHome)?;
        let custom = custom_cache_dir.filter(|dir| !dir.as_os_str().is_empty());
        Ok(Self {
            data_dir: data.join("albumen"),
            cache_dir: custom.map_or_else(|| cache.join("albumen"), Path::to_path_buf),
            is_portable: false,
            custom_cache_active: custom.is_some(),
        })
    }

    /// Resolves directories from `std::env::current_exe()` and `LOCALAPPDATA`
    /// (falling back to `XDG_DATA_HOME` / `HOME/.local/share` on other systems).
    #[cfg(not(target_os = "linux"))]
    pub fn resolve_from_env(custom_cache_dir: Option<&Path>) -> Result<Self, PathsError> {
        let exe = std::env::current_exe()?;
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        #[cfg(not(windows))]
        let local_app_data = local_app_data
            .or_else(|| {
                std::env::var_os("XDG_DATA_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            });
        Self::resolve(&exe, local_app_data.as_deref(), custom_cache_dir)
    }

    /// Path to `data/config.toml`.
    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.toml")
    }

    /// Path to `data/library.db`.
    pub fn library_db_path(&self) -> PathBuf {
        self.data_dir.join("library.db")
    }

    /// Path to `data/backups/`.
    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    /// Path to `cache/index.db`.
    pub fn index_db_path(&self) -> PathBuf {
        self.cache_dir.join("index.db")
    }

    /// Path to `cache/thumbs/`.
    pub fn thumbs_dir(&self) -> PathBuf {
        self.cache_dir.join("thumbs")
    }

    /// Path to `cache/logs/`.
    pub fn logs_dir(&self) -> PathBuf {
        self.cache_dir.join("logs")
    }

    /// Path to `cache/crashes/`.
    pub fn crashes_dir(&self) -> PathBuf {
        self.cache_dir.join("crashes")
    }

    /// Path to `cache/poison.journal`.
    pub fn poison_journal_path(&self) -> PathBuf {
        self.cache_dir.join("poison.journal")
    }

    /// Creates the data/cache directory hierarchy if absent.
    pub fn ensure_dirs(&self) -> Result<(), PathsError> {
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(self.backups_dir())?;
        fs::create_dir_all(&self.cache_dir)?;
        fs::create_dir_all(self.thumbs_dir())?;
        fs::create_dir_all(self.logs_dir())?;
        fs::create_dir_all(self.crashes_dir())?;
        Ok(())
    }
}

/// The folder in which the desktop keeps the user's pictures.
pub fn pictures_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return albumen_platform_win::fs::pictures_dir();
    #[cfg(target_os = "linux")]
    return albumen_platform_linux::xdg::pictures_dir();
    #[cfg(not(any(windows, target_os = "linux")))]
    None
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn resolves_standard_mode_and_custom_cache_override() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe = tmp.path().join("bin").join("albumen.exe");
        let local_app = tmp.path().join("LocalAppData");
        let custom_cache = tmp.path().join("FastNVMeCache");

        let paths = AppPaths::resolve(&exe, Some(&local_app), None).expect("standard");
        assert!(!paths.is_portable);
        assert!(!paths.custom_cache_active);
        assert_eq!(paths.data_dir, local_app.join("Albumen").join("data"));
        assert_eq!(paths.cache_dir, local_app.join("Albumen").join("cache"));
        assert_eq!(
            paths.config_path(),
            local_app.join("Albumen").join("data").join("config.toml")
        );

        let overridden =
            AppPaths::resolve(&exe, Some(&local_app), Some(&custom_cache)).expect("override");
        assert!(!overridden.is_portable);
        assert!(overridden.custom_cache_active);
        assert_eq!(overridden.data_dir, local_app.join("Albumen").join("data"));
        assert_eq!(overridden.cache_dir, custom_cache);
    }

    #[test]
    fn resolves_portable_mode_when_marker_exists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe_dir = tmp.path().join("portable");
        fs::create_dir_all(&exe_dir).expect("mkdir");
        File::create(exe_dir.join(PORTABLE_MARKER_FILE)).expect("create marker");
        let exe = exe_dir.join("albumen.exe");

        let paths = AppPaths::resolve(&exe, None, None).expect("portable");
        assert!(paths.is_portable);
        assert!(!paths.custom_cache_active);
        assert_eq!(paths.data_dir, exe_dir.join("data"));
        assert_eq!(paths.cache_dir, exe_dir.join("cache"));

        let custom = tmp.path().join("OtherCache");
        let with_override = AppPaths::resolve(&exe, None, Some(&custom)).expect("portable custom");
        assert!(with_override.is_portable);
        assert!(with_override.custom_cache_active);
        assert_eq!(with_override.cache_dir, custom);
    }

    #[test]
    fn rejects_missing_local_app_data_when_not_portable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe = tmp.path().join("albumen.exe");
        let err = AppPaths::resolve(&exe, None, None).expect_err("must fail");
        assert!(matches!(err, PathsError::MissingLocalAppData));
    }
}
