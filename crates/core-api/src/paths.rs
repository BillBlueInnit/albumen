//! Standard vs portable data/cache directory resolution (ADR 0016).
#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::storage::was_moved_from;

/// Earlier versions only looked for this file next to the program. It still counts.
pub const PORTABLE_MARKER_FILE: &str = "portable.txt";

/// Errors returned when resolving or creating application directories.
#[derive(Debug, Error)]
pub enum PathsError {
    /// Executable path had no parent directory.
    #[error("executable path has no parent directory")]
    InvalidExePath,
    /// Neither portable mode nor `LOCALAPPDATA` was available.
    #[error("LOCALAPPDATA is unavailable and there is no data next to the program")]
    MissingLocalAppData,
    /// Neither the XDG variables nor `HOME` name a directory.
    #[error("HOME is not set and there is no data next to the program")]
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
    /// Data and cache are next to the program.
    pub is_portable: bool,
    /// `true` when `cache_dir` was overridden via `custom_cache_dir`.
    pub custom_cache_active: bool,
    /// Data of Albumen in the other place, which is not used. Nothing is ever merged or
    /// deleted there without asking.
    pub unused_data: Option<PathBuf>,
}

/// Where data and cache are kept for one user of the computer.
pub(crate) type StandardDirs = (PathBuf, PathBuf);

/// Whether a folder holds data of Albumen. Its name alone says nothing: a program may lie
/// next to somebody else's `data`.
pub(crate) fn has_data(data_dir: &Path) -> bool {
    data_dir.join("library.db").is_file()
        || fs::read_to_string(data_dir.join("config.toml"))
            .is_ok_and(|config| config.contains("schema_version"))
}

impl AppPaths {
    /// Resolves storage directories without reading environment variables (deterministic for
    /// tests).
    pub fn resolve(
        exe_path: &Path,
        local_app_data: Option<&Path>,
        custom_cache_dir: Option<&Path>,
    ) -> Result<Self, PathsError> {
        let base = local_app_data.filter(|p| !p.as_os_str().is_empty());
        let standard = base.map(|base| {
            let base = base.join("Albumen");
            (base.join("data"), base.join("cache"))
        });
        Self::choose(exe_path, standard, custom_cache_dir)?.ok_or(PathsError::MissingLocalAppData)
    }

    /// Data next to the program wins, unless it was moved away from there and only the
    /// leftovers still have to go. Returns `None` if there is no place at all.
    fn choose(
        exe_path: &Path,
        standard: Option<StandardDirs>,
        custom_cache_dir: Option<&Path>,
    ) -> Result<Option<Self>, PathsError> {
        let exe_dir = exe_path.parent().ok_or(PathsError::InvalidExePath)?;
        let local = exe_dir.join("data");
        let moved_away = standard
            .as_ref()
            .is_some_and(|(data, _)| was_moved_from(data, &local));
        let is_local = exe_dir.join(PORTABLE_MARKER_FILE).is_file() || has_data(&local);
        // Resetting the active library must not select a parked library on restart.
        let keep_standard = standard
            .as_ref()
            .is_some_and(|(dir, _)| crate::storage::keeps_mode(dir, false));
        let is_portable =
            !moved_away && !keep_standard && (is_local || crate::storage::keeps_mode(&local, true));
        let Some(mut paths) = Self::at(is_portable, exe_dir, standard.clone(), custom_cache_dir)
        else {
            return Ok(None);
        };
        let other = if is_portable {
            standard.map(|(data, _)| data)
        } else {
            (!moved_away).then_some(local)
        };
        paths.unused_data =
            other.filter(|other| has_data(other) && !was_moved_from(&paths.data_dir, other));
        Ok(Some(paths))
    }

    /// The directories of one of the two modes, whether anything is there or not.
    pub(crate) fn at(
        is_portable: bool,
        exe_dir: &Path,
        standard: Option<StandardDirs>,
        custom_cache_dir: Option<&Path>,
    ) -> Option<Self> {
        let (data_dir, cache_dir) = if is_portable {
            (exe_dir.join("data"), exe_dir.join("cache"))
        } else {
            standard?
        };
        let custom = custom_cache_dir.filter(|dir| !dir.as_os_str().is_empty());
        Some(Self {
            data_dir,
            cache_dir: custom.map_or(cache_dir, Path::to_path_buf),
            is_portable,
            custom_cache_active: custom.is_some(),
            unused_data: None,
        })
    }

    /// Where the other mode would keep everything. A cache that the user put somewhere stays
    /// there in both.
    pub fn other_mode(&self) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        let custom = self.custom_cache_active.then_some(&*self.cache_dir);
        Self::at(!self.is_portable, exe.parent()?, standard_dirs(), custom)
    }

    /// Resolves directories from the place of the program and those of the user.
    pub fn resolve_from_env(custom_cache_dir: Option<&Path>) -> Result<Self, PathsError> {
        let exe = std::env::current_exe()?;
        let missing = if cfg!(windows) {
            PathsError::MissingLocalAppData
        } else {
            PathsError::MissingHome
        };
        Self::choose(&exe, standard_dirs(), custom_cache_dir)?.ok_or(missing)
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

/// `%LOCALAPPDATA%`, without roaming, because thumbnails take up gigabytes.
#[cfg(windows)]
fn standard_dirs() -> Option<StandardDirs> {
    let base = std::env::var_os("LOCALAPPDATA").filter(|dir| !dir.is_empty())?;
    let base = PathBuf::from(base).join("Albumen");
    Some((base.join("data"), base.join("cache")))
}

/// The XDG layout: precious files under the data directory, everything rebuildable under the
/// cache directory, which backup tools skip.
#[cfg(target_os = "linux")]
fn standard_dirs() -> Option<StandardDirs> {
    use albumen_platform_linux::xdg;
    let (data, cache) = xdg::data_home().zip(xdg::cache_home())?;
    Some((data.join("albumen"), cache.join("albumen")))
}

/// The folders that macOS names for this. Time Machine skips the second one.
#[cfg(not(any(windows, target_os = "linux")))]
fn standard_dirs() -> Option<StandardDirs> {
    let home = std::env::var_os("HOME").filter(|dir| !dir.is_empty())?;
    let library = PathBuf::from(home).join("Library");
    Some((
        library.join("Application Support").join("Albumen"),
        library.join("Caches").join("Albumen"),
    ))
}

/// The user's Documents folder where chat apps fill it with pictures, which is only on Windows.
/// It may be on a server that does not answer, so nothing here looks at the folder itself.
pub fn cluttered_documents_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return albumen_platform_win::fs::documents_folder();
    #[cfg(not(windows))]
    None
}

/// The folder in which the desktop keeps the user's pictures.
pub fn pictures_dir() -> Option<PathBuf> {
    checked_pictures(&desktop_pictures()?, &std::env::home_dir()?)
}

fn checked_pictures(path: &Path, home: &Path) -> Option<PathBuf> {
    let folder = local_folder(path)?;
    let home = albumen_scan::resolve_user_root(home).ok()?;
    // A disabled or misdirected desktop entry must not grant a home or drive.
    if home.starts_with(&folder) || folder.parent().is_none() {
        return None;
    }
    if is_drive(&folder) {
        return None;
    }
    Some(folder)
}

/// A folder selected by name can itself be a disk or mount point.
pub(crate) fn is_drive(path: &Path) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if path.parent().is_none() {
        return true;
    }
    #[cfg(target_os = "linux")]
    return albumen_platform_linux::mounts::is_mount_point(path);
    #[cfg(target_os = "macos")]
    return albumen_platform_mac::mounts::local_drives()
        .1
        .iter()
        .any(|mount| mount == path);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    path.parent().is_none()
}

fn desktop_pictures() -> Option<PathBuf> {
    #[cfg(windows)]
    return albumen_platform_win::fs::pictures_dir();
    #[cfg(target_os = "linux")]
    return albumen_platform_linux::xdg::pictures_dir();
    #[cfg(target_os = "macos")]
    return std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Pictures"));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    None
}

/// Resolve one explicitly chosen local folder. Run this on a worker, not in a UI callback.
pub fn local_folder(path: &Path) -> Option<PathBuf> {
    let input = albumen_scan::strip_verbatim_prefix(path.to_owned());
    if !input.is_absolute() || !local_location(&input) {
        return None;
    }
    let folder = crate::shell_integration::normalize_picked_folder_with(
        input,
        albumen_scan::resolve_user_root,
    )
    .ok()?;
    if !local_location(&folder) || !crate::albums::safe_ancestors(&folder.join("entry")) {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let meta = fs::symlink_metadata(&folder).ok()?;
        if albumen_platform_win::fs::is_cloud_or_offline_attr(meta.file_attributes()) {
            return None;
        }
    }
    Some(folder)
}

pub(crate) fn local_location(path: &Path) -> bool {
    #[cfg(windows)]
    return albumen_platform_win::fs::on_local_drive(path);
    #[cfg(target_os = "linux")]
    return albumen_platform_linux::mounts::locate(path).is_some_and(|v| !v.is_network);
    #[cfg(target_os = "macos")]
    {
        let (local, boundaries) = albumen_platform_mac::mounts::local_drives();
        return boundaries
            .iter()
            .filter(|mount| path.starts_with(mount))
            .max_by_key(|mount| mount.components().count())
            .is_some_and(|mount| local.contains(mount));
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    false
}

/// Where a folder really is, if it was reached through a link. As it is, if it is not there.
pub fn real_folder(path: PathBuf) -> PathBuf {
    albumen_scan::resolve_user_root(&path).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn pictures_must_be_a_real_folder_and_never_home_or_a_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let photos = home.join("图片");
        assert!(checked_pictures(&photos, home).is_none());
        assert!(checked_pictures(home, home).is_none());
        assert!(checked_pictures(home.ancestors().last().unwrap(), home).is_none());
        assert!(local_folder(Path::new("Photos")).is_none());
        fs::create_dir(&photos).unwrap();
        assert_eq!(checked_pictures(&photos, home), Some(real_folder(photos)));
        #[cfg(unix)]
        {
            let alias = home.join("redirect");
            std::os::unix::fs::symlink(home, &alias).unwrap();
            assert!(checked_pictures(&alias, home).is_none());
        }
        #[cfg(windows)]
        assert!(local_folder(Path::new(r"\\server\share\photos")).is_none());
    }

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
    fn data_next_to_the_program_makes_it_portable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (exe_dir, base) = (tmp.path().join("app"), tmp.path().join("user"));
        let exe = exe_dir.join("albumen.exe");
        let local = exe_dir.join("data");
        fs::create_dir_all(&local).expect("mkdir");
        let resolve = || AppPaths::resolve(&exe, Some(&base), None).expect("paths");
        let write = |path: &Path, text: &str| {
            use std::io::Write;
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            let mut file = File::create(path).expect("create");
            file.write_all(text.as_bytes()).expect("write");
        };

        // Another program may have a folder of this name, too.
        assert!(!resolve().is_portable);
        write(&local.join("config.toml"), "[server]\nport = 80\n");
        assert!(!resolve().is_portable);
        write(&local.join("config.toml"), "schema_version = 1\n");
        let paths = resolve();
        assert!(paths.is_portable);
        assert_eq!(paths.unused_data, None);

        // With data in both places, the other one is reported and left alone.
        let standard = base.join("Albumen").join("data");
        write(&standard.join("library.db"), "");
        let paths = resolve();
        assert!(paths.is_portable);
        assert_eq!(paths.unused_data, Some(standard));
    }

    #[test]
    fn rejects_missing_local_app_data_when_not_portable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe = tmp.path().join("albumen.exe");
        let err = AppPaths::resolve(&exe, None, None).expect_err("must fail");
        assert!(matches!(err, PathsError::MissingLocalAppData));
    }
}
