//! Explicit reset of the active library only. Never recursively remove a directory or
//! follow a link. A custom cache can share its parent with somebody else's files.
#![forbid(unsafe_code)]

use super::{AppPaths, File, Path, PathBuf, RECEIPT, Read, Receipt, Write, fs, io};

const MODE: &str = ".albumen-mode";

fn mode(portable: bool) -> &'static str {
    if portable {
        "Albumen portable"
    } else {
        "Albumen standard"
    }
}

pub(crate) fn keeps_mode(dir: &Path, portable: bool) -> bool {
    fs::read_to_string(dir.join(MODE)).is_ok_and(|s| s == mode(portable))
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// Reject junctions and cloud placeholders as well as ordinary symlinks.
fn present(path: &Path, directory: bool) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0
            || albumen_platform_win::fs::is_cloud_or_offline_attr(meta.file_attributes())
        {
            return Err(invalid());
        }
    }
    if if directory {
        !meta.is_dir()
    } else {
        !meta.is_file()
    } {
        return Err(invalid());
    }
    Ok(true)
}

fn database(files: &mut Vec<PathBuf>, path: PathBuf, library: bool) -> io::Result<()> {
    let mut sidecars = Vec::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let sidecar = PathBuf::from(name);
        if present(&sidecar, false)? {
            sidecars.push(sidecar);
        }
    }
    if !present(&path, false)? {
        return if sidecars.is_empty() {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    if !albumen_db::is_albumen_database(&path, library) {
        return Err(invalid());
    }
    files.extend(sidecars);
    files.push(path);
    Ok(())
}

fn starts(path: &Path, magic: &[u8]) -> io::Result<bool> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(magic.len() as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes == magic)
}

fn known_files(dir: &Path, files: &mut Vec<PathBuf>, kind: &str) -> io::Result<()> {
    let folder = dir.join(kind);
    if !present(&folder, true)? {
        return Ok(());
    }
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = entry.path();
        let owned = match kind {
            "backups" => {
                name.starts_with("library-v")
                    && name.ends_with(".db")
                    && present(&path, false)?
                    && albumen_db::is_albumen_database(&path, true)
            }
            "thumbs" => {
                ["grid-", "prev-"].iter().any(|prefix| {
                    name.strip_prefix(prefix)
                        .and_then(|s| s.strip_suffix(".pack"))
                        .is_some_and(|id| id.len() >= 4 && id.bytes().all(|b| b.is_ascii_digit()))
                }) && present(&path, false)?
                    && starts(&path, &albumen_thumb::PACK_MAGIC)?
            }
            "logs" => {
                name == crate::diagnostics::LOG_FILE_NAME
                    || (1..crate::diagnostics::MAX_LOG_FILES)
                        .any(|i| name == format!("albumen.log.{i}"))
            }
            "crashes" => {
                name.starts_with("albumen-")
                    && name.ends_with(".dmp")
                    && present(&path, false)?
                    && starts(&path, b"MDMP")?
            }
            "updates" => {
                name.starts_with("albumen-")
                    && name.contains("-windows-")
                    && name.ends_with(".zip")
                    && present(&path, false)?
                    && starts(&path, b"PK")?
            }
            _ => false,
        };
        if owned && present(&path, false)? {
            files.push(path);
        }
    }
    Ok(())
}

/// Both cache locations can contain unrelated files. Never remove their parents.
pub(super) fn previews(paths: &AppPaths) -> io::Result<Vec<PathBuf>> {
    if !paths.cache_dir.is_absolute()
        || paths.cache_dir.parent().is_none()
        || !present(&paths.cache_dir, true)?
    {
        return Err(invalid());
    }
    let mut files = Vec::new();
    for kind in ["thumbs", "updates"] {
        known_files(&paths.cache_dir, &mut files, kind)?;
    }
    Ok(files)
}

fn check_locks(files: &[PathBuf]) -> io::Result<()> {
    for file in files {
        let handle = File::options().read(true).write(true).open(file)?;
        handle.try_lock().map_err(io::Error::from)?;
    }
    Ok(())
}

pub(super) fn clear_previews(paths: &AppPaths) -> io::Result<u64> {
    let files = previews(paths)?;
    let mut db = Vec::new();
    database(&mut db, paths.index_db_path(), false)?;
    check_locks(&files)?;
    check_locks(&db)?;
    if !present(&paths.thumbs_dir(), true)? {
        fs::create_dir(paths.thumbs_dir())?;
    }
    if !db.is_empty() {
        albumen_db::forget_cached_previews(&paths.index_db_path()).map_err(io::Error::other)?;
    }
    let mut freed: u64 = 0;
    for file in files {
        if present(&file, false)? {
            freed = freed.saturating_add(file.metadata()?.len());
            fs::remove_file(file)?;
        }
    }
    Ok(freed)
}

/// Call only after explicit confirmation, with writers and watchers stopped. Validate
/// every target first. Remove settings last so a failed cleanup can be retried.
pub fn reset_app(paths: &AppPaths) -> io::Result<()> {
    for dir in [&paths.data_dir, &paths.cache_dir] {
        if !dir.is_absolute() || dir.parent().is_none() || !present(dir, true)? {
            return Err(invalid());
        }
    }
    // Do not conflate the library and its rebuildable cache through aliases.
    let data = paths.data_dir.canonicalize()?;
    let cache = paths.cache_dir.canonicalize()?;
    if data.parent().is_none() || cache.parent().is_none() || data == cache {
        return Err(invalid());
    }
    if !crate::albums::safe_ancestors(&data.join("entry"))
        || !crate::albums::safe_ancestors(&cache.join("entry"))
    {
        return Err(invalid());
    }
    let config = paths.config_path();
    let configured = present(&config, false)?;
    let settings = crate::settings::load_settings(&config)
        .map_err(|_| invalid())?
        .settings;
    if configured && !fs::read_to_string(&config)?.contains("schema_version") {
        return Err(invalid());
    }
    let mut files = Vec::new();
    database(&mut files, paths.index_db_path(), false)?;
    let cache = &paths.cache_dir;
    for kind in ["logs", "crashes", "updates", "thumbs"] {
        known_files(cache, &mut files, kind)?;
    }
    let journal = paths.poison_journal_path();
    if present(&journal, false)?
        && (journal.metadata()?.len() == 0
            || starts(&journal, b"BEGIN")?
            || starts(&journal, b"END")?)
    {
        files.push(journal);
    }
    let diagnostics = cache.join("albumen-diagnostics.zip");
    if present(&diagnostics, false)?
        && zip::ZipArchive::new(File::open(&diagnostics)?).is_ok_and(|zip| {
            zip.file_names()
                .flatten()
                .any(|name| name == "environment.json")
                && zip
                    .file_names()
                    .flatten()
                    .any(|name| name == "config.sanitized.toml")
        })
    {
        files.push(diagnostics);
    }
    let data = &paths.data_dir;
    known_files(data, &mut files, "backups")?;
    database(&mut files, paths.library_db_path(), true)?;
    let receipt = data.join(RECEIPT);
    let moved = present(&receipt, false)? && Receipt::read(data).is_some();
    if moved {
        files.push(receipt);
    }
    if configured {
        files.push(config);
    }
    check_locks(&files)?;
    if (moved || paths.unused_data.is_some()) && !keeps_mode(data, paths.is_portable) {
        let mut marker = File::create_new(data.join(MODE))?;
        marker.write_all(mode(paths.is_portable).as_bytes())?;
        marker.sync_all()?;
    }
    for file in files {
        if present(&file, false)? {
            fs::remove_file(file)?;
        }
    }
    // Never remove an explicitly chosen location, the cache parent or an executable folder.
    let remove_empty = |dir: &Path| {
        if !settings
            .library_roots
            .iter()
            .chain(&settings.excluded_folders)
            .any(|root| root == dir)
        {
            let _ = fs::remove_dir(dir);
        }
    };
    remove_empty(&paths.backups_dir());
    if !paths.custom_cache_active {
        for kind in ["logs", "crashes", "updates", "thumbs"] {
            remove_empty(&cache.join(kind));
        }
        remove_empty(cache);
    }
    remove_empty(data);
    Ok(())
}
