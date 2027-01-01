//! Versioned, forward-compatible `config.toml` persistence (ADR 0016, ADR 0018).
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use albumen_scan::ScanRules;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current `config.toml` schema version.
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Theme mode selection persisted in `config.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeModeSetting {
    #[default]
    FollowSystem,
    Light,
    Dark,
}

/// Photo viewer backdrop preference persisted in `config.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ViewerBackdropSetting {
    #[default]
    Dark,
    Black,
    Grey,
    FollowTheme,
}

/// Release channel checked by the manual-confirm updater (ADR 0017).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

/// When the library looks for new photos on its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoScanSetting {
    /// Only when the user asks for it.
    Off,
    Startup,
    /// At startup and whenever something in the folders changes.
    #[default]
    Live,
}

/// Size of the small pictures below an open photo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FilmstripSetting {
    Hidden,
    #[default]
    Small,
    Medium,
    Large,
}

/// Size of a quick look at a photo of the library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuickLookSetting {
    Small,
    #[default]
    Medium,
    /// Nearly as large as the window.
    Large,
}

/// Whether things move on screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnimationSetting {
    #[default]
    FollowSystem,
    On,
    /// Fades only.
    Reduced,
}

const fn default_schema_version() -> u32 {
    SETTINGS_SCHEMA_VERSION
}

const fn default_true() -> bool {
    true
}

/// User settings stored atomically in `data/config.toml`.
///
/// Unknown keys are retained in [`Self::extra`] so older builds do not strip
/// future settings on save.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub theme_mode: ThemeModeSetting,
    #[serde(default)]
    pub viewer_background: ViewerBackdropSetting,
    #[serde(default)]
    pub animations: AnimationSetting,
    #[serde(default)]
    pub filmstrip: FilmstripSetting,
    #[serde(default)]
    pub quick_look: QuickLookSetting,
    /// HDR photos may be brighter than the interface on a screen that can do it.
    #[serde(default = "default_true")]
    pub hdr_photos: bool,
    #[serde(default)]
    pub update_channel: UpdateChannel,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub library_roots: Vec<PathBuf>,
    #[serde(default)]
    pub all_local_disks_authorized: bool,
    /// Pre-beta.5 all-drive grants have no version and cannot start disk discovery.
    #[serde(default)]
    pub scan_scope_version: u32,
    /// Left out in every scan, with everything inside of them.
    #[serde(default)]
    pub excluded_folders: Vec<PathBuf>,
    /// On Windows, chat apps and many others keep their pictures below Documents.
    #[serde(default)]
    pub skip_documents: bool,
    /// Folders of chat apps, by their names.
    #[serde(default)]
    pub skip_app_folders: bool,
    /// What the system does not show, and folders with a `.nomedia` file.
    #[serde(default = "default_true")]
    pub skip_hidden: bool,
    #[serde(default)]
    pub auto_scan: AutoScanSetting,
    #[serde(default)]
    pub custom_cache_dir: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub check_updates_on_startup: bool,
    #[serde(default)]
    pub shell_integration_enabled: bool,
    /// Unknown future keys preserved verbatim across load/save round-trips.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            theme_mode: ThemeModeSetting::FollowSystem,
            viewer_background: ViewerBackdropSetting::Dark,
            animations: AnimationSetting::default(),
            filmstrip: FilmstripSetting::default(),
            quick_look: QuickLookSetting::default(),
            hdr_photos: true,
            update_channel: UpdateChannel::Stable,
            locale: None,
            library_roots: Vec::new(),
            all_local_disks_authorized: false,
            scan_scope_version: 0,
            excluded_folders: Vec::new(),
            skip_documents: false,
            skip_app_folders: false,
            skip_hidden: true,
            auto_scan: AutoScanSetting::default(),
            custom_cache_dir: None,
            check_updates_on_startup: true,
            shell_integration_enabled: false,
            extra: toml::Table::new(),
        }
    }
}

impl AppSettings {
    pub const SCAN_SCOPE_VERSION: u32 = 1;

    pub fn scans_all_drives(&self) -> bool {
        self.scan_scope_version == Self::SCAN_SCOPE_VERSION
            && self.library_roots.is_empty()
            && self.all_local_disks_authorized
    }

    /// What scans leave out, with the folder that the system uses for documents.
    pub fn scan_rules(&self, documents: Option<PathBuf>) -> ScanRules {
        let documents = documents.filter(|_| self.skip_documents);
        ScanRules {
            folders: self
                .excluded_folders
                .iter()
                .cloned()
                .chain(documents)
                .collect(),
            skip_app_folders: self.skip_app_folders,
            skip_hidden: self.skip_hidden,
        }
    }
}

/// Outcome returned by [`load_settings`].
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsLoadOutcome {
    pub settings: AppSettings,
    pub was_missing: bool,
}

/// Errors produced when loading or saving `config.toml`.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// On-disk config was written by a newer Albumen version; refuse to mutate it.
    #[error("config schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: u32, supported: u32 },
    /// Config TOML could not be parsed.
    #[error("failed to parse config.toml: {0}")]
    Parse(String),
    /// Config TOML could not be serialized.
    #[error("failed to serialize config.toml: {0}")]
    Serialize(String),
    /// Filesystem I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Loads `config.toml` from `path`.
///
/// Missing files return defaults with `was_missing: true`. Files whose
/// `schema_version` exceeds [`SETTINGS_SCHEMA_VERSION`] return
/// [`SettingsError::SchemaTooNew`] without modifying disk. Corrupt files return
/// [`SettingsError::Parse`] without overwriting user data.
pub fn load_settings(path: &Path) -> Result<SettingsLoadOutcome, SettingsError> {
    let raw = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(SettingsLoadOutcome {
                settings: AppSettings::default(),
                was_missing: true,
            });
        }
        Err(err) => return Err(SettingsError::Io(err)),
    };

    let mut settings: AppSettings =
        toml::from_str(&raw).map_err(|err| SettingsError::Parse(err.to_string()))?;

    if settings.schema_version > SETTINGS_SCHEMA_VERSION {
        return Err(SettingsError::SchemaTooNew {
            found: settings.schema_version,
            supported: SETTINGS_SCHEMA_VERSION,
        });
    }

    strip_verbatim_paths(&mut settings);

    Ok(SettingsLoadOutcome {
        settings,
        was_missing: false,
    })
}

fn strip_verbatim_paths(settings: &mut AppSettings) {
    let folders = settings.library_roots.iter_mut();
    for root in folders.chain(&mut settings.excluded_folders) {
        let taken = std::mem::take(root);
        *root = albumen_scan::strip_verbatim_prefix(taken);
    }
    if let Some(cache_dir) = settings.custom_cache_dir.take() {
        settings.custom_cache_dir = Some(albumen_scan::strip_verbatim_prefix(cache_dir));
    }
}

/// Atomically persists `settings` to `path` via sibling temp file -> `sync_all`
/// -> rename.
///
/// Refuses to overwrite an existing config whose `schema_version` exceeds
/// [`SETTINGS_SCHEMA_VERSION`]. Never uses `std::fs::write`.
pub fn save_settings(path: &Path, settings: &AppSettings) -> Result<(), SettingsError> {
    if settings.schema_version > SETTINGS_SCHEMA_VERSION {
        return Err(SettingsError::SchemaTooNew {
            found: settings.schema_version,
            supported: SETTINGS_SCHEMA_VERSION,
        });
    }
    if let Ok(existing) = fs::read_to_string(path)
        && let Ok(parsed) = toml::from_str::<toml::Table>(&existing)
        && let Some(ver) = parsed
            .get("schema_version")
            .and_then(toml::Value::as_integer)
        && ver > i64::from(SETTINGS_SCHEMA_VERSION)
    {
        return Err(SettingsError::SchemaTooNew {
            found: u32::try_from(ver).unwrap_or(u32::MAX),
            supported: SETTINGS_SCHEMA_VERSION,
        });
    }

    let mut clean = settings.clone();
    strip_verbatim_paths(&mut clean);
    let serialized =
        toml::to_string_pretty(&clean).map_err(|err| SettingsError::Serialize(err.to_string()))?;

    let parent = parent_dir_for(path);
    fs::create_dir_all(parent)?;

    let (tmp_path, mut file) = create_unique_temp_file(path, "tmp")?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
        drop(file);
        rename_with_retry(&tmp_path, path)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res?;
    Ok(())
}

pub(crate) fn parent_dir_for(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn create_unique_temp_file(
    target_path: &Path,
    tag: &str,
) -> io::Result<(PathBuf, File)> {
    let parent = parent_dir_for(target_path);
    fs::create_dir_all(parent)?;
    let base_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmpfile");
    let pid = std::process::id();

    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.{tag}-{pid}-{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary file",
    ))
}

pub(crate) fn rename_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    let mut attempt = 0u32;
    loop {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if cfg!(windows) && attempt < 5 && is_transient_win_lock(&err) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_transient_win_lock(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_raw(path: &Path, content: &str) {
        let mut f = File::create(path).expect("create test file");
        f.write_all(content.as_bytes()).expect("write test file");
        f.sync_all().expect("sync test file");
    }

    #[test]
    fn missing_config_returns_defaults() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        let outcome = load_settings(&path).expect("load missing");
        assert!(outcome.was_missing);
        assert_eq!(outcome.settings, AppSettings::default());
    }

    #[test]
    fn round_trip_preserves_unknown_future_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        let raw = r#"
schema_version = 1
theme_mode = "dark"
viewer_background = "black"
update_channel = "beta"
check_updates_on_startup = false
future_flag = true
future_threshold = 42
"#;
        write_raw(&path, raw);

        let mut loaded = load_settings(&path).expect("load").settings;
        assert_eq!(loaded.theme_mode, ThemeModeSetting::Dark);
        assert_eq!(loaded.viewer_background, ViewerBackdropSetting::Black);
        assert_eq!(loaded.update_channel, UpdateChannel::Beta);
        assert!(!loaded.check_updates_on_startup);
        assert_eq!(
            loaded.extra.get("future_flag"),
            Some(&toml::Value::Boolean(true))
        );

        loaded.locale = Some("zh_CN".to_string());
        save_settings(&path, &loaded).expect("save");

        let reloaded = load_settings(&path).expect("reload").settings;
        assert_eq!(reloaded.locale.as_deref(), Some("zh_CN"));
        assert_eq!(
            reloaded.extra.get("future_flag"),
            Some(&toml::Value::Boolean(true))
        );
        assert_eq!(
            reloaded.extra.get("future_threshold"),
            Some(&toml::Value::Integer(42))
        );
    }

    #[test]
    fn downgrade_refuses_load_and_save_without_mutating() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        let original = "schema_version = 99\ntheme_mode = \"dark\"\n";
        write_raw(&path, original);

        let load_err = load_settings(&path).expect_err("must refuse newer schema");
        assert!(matches!(
            load_err,
            SettingsError::SchemaTooNew {
                found: 99,
                supported: SETTINGS_SCHEMA_VERSION
            }
        ));

        let save_err =
            save_settings(&path, &AppSettings::default()).expect_err("must refuse overwrite");
        assert!(matches!(save_err, SettingsError::SchemaTooNew { .. }));

        let still_there = fs::read_to_string(&path).expect("read original");
        assert_eq!(still_there, original);
    }

    #[test]
    fn corrupt_toml_errors_without_overwriting() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        let broken = "schema_version = [unclosed";
        write_raw(&path, broken);

        let err = load_settings(&path).expect_err("must fail parse");
        assert!(matches!(err, SettingsError::Parse(_)));
        assert_eq!(fs::read_to_string(&path).expect("read"), broken);
    }

    #[test]
    fn parent_dir_for_handles_bare_filename_and_unique_temp_creates_distinct_files() {
        assert_eq!(parent_dir_for(Path::new("config.toml")), Path::new("."));
        assert_eq!(parent_dir_for(Path::new("")), Path::new("."));

        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("config.toml");
        let (p1, f1) = create_unique_temp_file(&target, "tmp").expect("tmp1");
        let (p2, f2) = create_unique_temp_file(&target, "tmp").expect("tmp2");
        assert_ne!(p1, p2);
        drop((f1, f2));
        assert!(p1.exists() && p2.exists());
    }

    #[test]
    fn load_and_save_strip_verbatim_prefixes_without_touching_offline_or_volume_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("config.toml");
        let raw = r#"
schema_version = 1
library_roots = [
    '\\?\C:\OfflinePhotos',
    '\\?\unc\server\share\Family',
    '\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\',
]
custom_cache_dir = '\\?\D:\AlbumenCache'
"#;
        write_raw(&path, raw);

        let loaded = load_settings(&path).expect("load").settings;
        assert_eq!(
            loaded.library_roots,
            vec![
                PathBuf::from(r"C:\OfflinePhotos"),
                PathBuf::from(r"\\server\share\Family"),
                PathBuf::from(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\"),
            ]
        );
        assert_eq!(
            loaded.custom_cache_dir,
            Some(PathBuf::from(r"D:\AlbumenCache"))
        );

        let mut dirty = AppSettings {
            library_roots: vec![
                PathBuf::from(r"\\?\E:\Trip"),
                PathBuf::from(r"\\?\UNC\nas\pics\2026"),
                PathBuf::from(r"\\.\pipe\keep"),
            ],
            custom_cache_dir: Some(PathBuf::from(r"\\?\F:\Cache")),
            ..AppSettings::default()
        };
        save_settings(&path, &dirty).expect("save");
        let saved_text = fs::read_to_string(&path).expect("read saved");
        assert!(!saved_text.contains(r"\\?\E:\Trip"));
        assert!(!saved_text.contains(r"\\?\UNC\nas"));
        assert!(!saved_text.contains(r"\\?\F:\Cache"));
        assert!(saved_text.contains(r"\\.\pipe\keep"));

        // Caller struct stays unchanged; reload yields stripped paths.
        dirty.library_roots.clear();
        let reloaded = load_settings(&path).expect("reload").settings;
        assert_eq!(
            reloaded.library_roots,
            vec![
                PathBuf::from(r"E:\Trip"),
                PathBuf::from(r"\\nas\pics\2026"),
                PathBuf::from(r"\\.\pipe\keep"),
            ]
        );
        assert_eq!(reloaded.custom_cache_dir, Some(PathBuf::from(r"F:\Cache")));
    }
}
