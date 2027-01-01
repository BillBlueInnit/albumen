//! Moving everything that Albumen stores to the folder of the program and back, and clearing
//! what can be made again (ADR 0016).
//!
//! Moving copies first, checks the copy, and puts it in place with a rename. The source is
//! only deleted after the next start, and only if it still is what was copied. A receipt
//! next to the copied data says so, which makes every step safe to interrupt.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use albumen_jobs::{PoisonJournal, PoisonKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::paths::{AppPaths, PORTABLE_MARKER_FILE, has_data};
use crate::settings::{AppSettings, save_settings};

mod reset;
pub(crate) use reset::keeps_mode;
pub use reset::reset_app;

/// Says where data was moved from, until the source is deleted.
const RECEIPT: &str = "moved.toml";
/// Ends the names of folders that are still being filled.
const UNFINISHED: &str = ".albumen-moving";
/// What makes pages open quickly. It is worth moving, but nothing is lost without it.
const USEFUL_CACHE: [&str; 5] = [
    "index.db",
    "index.db-wal",
    "index.db-shm",
    "poison.journal",
    "thumbs",
];
/// Everything else that Albumen puts into a cache folder.
const OTHER_CACHE: [&str; 4] = ["logs", "crashes", "updates", "albumen-diagnostics.zip"];
/// What clearing the cache deletes. Logs and crash reports are there to be found later.
const REBUILDABLE: [&str; 5] = [
    "index.db",
    "index.db-wal",
    "index.db-shm",
    "thumbs",
    "updates",
];
const COPY_BLOCK: usize = 1 << 20;
/// Room that has to be left on the target drive.
const SPARE_BYTES: u64 = 64 << 20;

/// Why everything stayed where it was.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("the target folder cannot be written to")]
    NotWritable,
    #[error("the target already holds files")]
    Occupied(PathBuf),
    #[error("{needed} bytes are needed and {available} are free")]
    NoSpace { needed: u64, available: u64 },
    #[error("the copy differs from the original")]
    Damaged,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    data: PathBuf,
    /// Not there if the user keeps the cache in a place of their own.
    cache: Option<PathBuf>,
    /// The file that made the source portable in earlier versions.
    marker: Option<PathBuf>,
    /// SHA-256 of every file in `data`, by its relative path.
    files: BTreeMap<String, String>,
}

impl Receipt {
    fn read(data_dir: &Path) -> Option<Self> {
        toml::from_str(&fs::read_to_string(data_dir.join(RECEIPT)).ok()?).ok()
    }
}

/// Whether the data in `data_dir` was moved there from `source`, so that whatever is left at
/// the source is out of date.
pub(crate) fn was_moved_from(data_dir: &Path, source: &Path) -> bool {
    Receipt::read(data_dir).is_some_and(|receipt| receipt.data == source)
}

struct Item {
    from: PathBuf,
    /// Relative to the folder that is copied, with `/` between its parts.
    name: String,
    size: u64,
}

/// All files below `dir`. Links are not followed, because they lead out of it.
fn list(dir: &Path) -> io::Result<Vec<Item>> {
    let mut items = Vec::new();
    let mut open = vec![(dir.to_path_buf(), String::new())];
    while let Some((dir, above)) = open.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or(io::ErrorKind::InvalidData)?;
            let name = if above.is_empty() {
                name.to_owned()
            } else {
                format!("{above}/{name}")
            };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                open.push((entry.path(), name));
            } else if kind.is_file() {
                items.push(Item {
                    size: entry.metadata()?.len(),
                    from: entry.path(),
                    name,
                });
            }
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

fn unfinished(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_owned();
    name.push(UNFINISHED);
    dir.with_file_name(name)
}

fn remove_dir_if_there(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Copies one file and returns the SHA-256 of what was read.
fn copy(from: &Path, to: &Path, on_bytes: &mut dyn FnMut(u64)) -> io::Result<String> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut source = File::open(from)?;
    let mut target = File::options().write(true).create_new(true).open(to)?;
    let mut block = vec![0; COPY_BLOCK];
    let mut hash = Sha256::new();
    loop {
        let len = source.read(&mut block)?;
        if len == 0 {
            break;
        }
        hash.update(&block[..len]);
        target.write_all(&block[..len])?;
        on_bytes(len as u64);
    }
    target.sync_all()?;
    Ok(hex(&hash.finalize()))
}

fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut block = vec![0; COPY_BLOCK];
    let mut hash = Sha256::new();
    loop {
        let len = file.read(&mut block)?;
        if len == 0 {
            return Ok(hex(&hash.finalize()));
        }
        hash.update(&block[..len]);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether files can be created next to `dir`.
fn is_writable(dir: &Path) -> bool {
    let Some(parent) = dir.parent() else {
        return false;
    };
    let probe = parent.join(format!(".albumen-probe-{}", std::process::id()));
    let created = fs::create_dir_all(parent)
        .and_then(|()| File::options().write(true).create_new(true).open(&probe));
    let _ = fs::remove_file(&probe);
    created.is_ok()
}

/// Whether the mode of `to` can be chosen at all, for showing it before anybody asks.
pub fn can_move_to(to: &AppPaths) -> bool {
    is_writable(&to.data_dir)
}

fn check_target(to: &AppPaths, needed: u64) -> Result<(), StorageError> {
    if !is_writable(&to.data_dir) || !(to.custom_cache_active || is_writable(&to.cache_dir)) {
        return Err(StorageError::NotWritable);
    }
    // Empty folders do not matter. Anything else may belong to somebody.
    if !list(&to.data_dir)?.is_empty() {
        return Err(StorageError::Occupied(to.data_dir.clone()));
    }
    if !to.custom_cache_active {
        let is_ours = |item: &Item| {
            let top = item.name.split('/').next().unwrap_or_default();
            USEFUL_CACHE.contains(&top) || OTHER_CACHE.contains(&top)
        };
        if !list(&to.cache_dir)?.iter().all(is_ours) {
            return Err(StorageError::Occupied(to.cache_dir.clone()));
        }
    }
    let needed = needed.saturating_add(SPARE_BYTES);
    match available_bytes(&to.data_dir) {
        Some(available) if available < needed => Err(StorageError::NoSpace { needed, available }),
        _ => Ok(()),
    }
}

/// Free space on the drive of a folder that may not exist yet.
fn available_bytes(dir: &Path) -> Option<u64> {
    let existing = dir.ancestors().find(|dir| dir.is_dir())?;
    #[cfg(windows)]
    return albumen_platform_win::fs::available_bytes(existing);
    #[cfg(target_os = "linux")]
    return albumen_platform_linux::mounts::available_bytes(existing);
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = existing;
        None
    }
}

/// Moves data and cache from one mode to the other. `settings` are those to go on with.
/// Nobody may use the databases meanwhile, and the app has to start again afterwards.
///
/// If anything fails, the source is untouched and nothing is left at the target.
pub fn move_storage(
    from: &AppPaths,
    to: &AppPaths,
    settings: &AppSettings,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(), StorageError> {
    let data = list(&from.data_dir)?;
    let mut cache = Vec::new();
    if !to.custom_cache_active {
        cache = list(&from.cache_dir)?;
        cache.retain(|item| {
            let top = item.name.split('/').next().unwrap_or_default();
            USEFUL_CACHE.contains(&top)
        });
    }
    let total = data.iter().chain(&cache).map(|item| item.size).sum();
    check_target(to, total)?;
    let new_data = unfinished(&to.data_dir);
    let new_cache = unfinished(&to.cache_dir);
    let clean = || {
        let _ = fs::remove_dir_all(&new_data);
        if !to.custom_cache_active {
            let _ = fs::remove_dir_all(&new_cache);
        }
    };
    clean();
    let mut done = 0;
    let mut on_bytes = |bytes| {
        done += bytes;
        on_progress(done, total);
    };
    let copied = copy_all(from, &data, &new_data, &mut on_bytes)
        .and_then(|()| {
            save_settings(&new_data.join("config.toml"), settings)
                .map_err(|err| StorageError::Io(io::Error::other(err.to_string())))
        })
        .and_then(|()| {
            for item in &cache {
                copy(&item.from, &new_cache.join(&item.name), &mut on_bytes)?;
            }
            put_in_place(to, &new_data, &new_cache)
        });
    if copied.is_err() {
        clean();
    }
    copied
}

fn copy_all(
    from: &AppPaths,
    data: &[Item],
    new_data: &Path,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(), StorageError> {
    fs::create_dir_all(new_data)?;
    let mut files = BTreeMap::new();
    for item in data.iter().filter(|item| item.name != RECEIPT) {
        let hash = copy(&item.from, &new_data.join(&item.name), on_bytes)?;
        files.insert(item.name.clone(), hash);
    }
    // What was written is read again. Albums exist nowhere else.
    for (name, hash) in &files {
        if hash_file(&new_data.join(name))? != *hash {
            return Err(StorageError::Damaged);
        }
    }
    let marker = from.is_portable.then(|| from.data_dir.parent()).flatten();
    let receipt = Receipt {
        data: from.data_dir.clone(),
        cache: (!from.custom_cache_active).then(|| from.cache_dir.clone()),
        marker: marker.map(|dir| dir.join(PORTABLE_MARKER_FILE)),
        files,
    };
    let text = toml::to_string(&receipt).map_err(io::Error::other)?;
    let mut file = File::create_new(new_data.join(RECEIPT))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// The data comes last. With it, the receipt is there, and the target counts.
fn put_in_place(to: &AppPaths, new_data: &Path, new_cache: &Path) -> Result<(), StorageError> {
    let moves_cache = !to.custom_cache_active && new_cache.is_dir();
    if moves_cache {
        remove_dir_if_there(&to.cache_dir)?;
        fs::rename(new_cache, &to.cache_dir)?;
    }
    let placed =
        remove_dir_if_there(&to.data_dir).and_then(|()| fs::rename(new_data, &to.data_dir));
    if placed.is_err() && moves_cache {
        let _ = fs::remove_dir_all(&to.cache_dir);
    }
    Ok(placed?)
}

/// What became of the place that everything was moved from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leftovers {
    None,
    Deleted,
    /// Some files are in use. The next start tries again.
    InUse,
    /// The old data was changed after it had been copied, so it stays.
    Changed(PathBuf),
}

/// Deletes what is left of the last move. Slow, and only for a time when the app that did the
/// move is gone.
pub fn finish_move(paths: &AppPaths, other: Option<&AppPaths>) -> Leftovers {
    // Left behind by a move that was interrupted. Nobody else uses these names.
    for dir in other.into_iter().flat_map(|p| [&p.data_dir, &p.cache_dir]) {
        let _ = fs::remove_dir_all(unfinished(dir));
    }
    let Some(receipt) = Receipt::read(&paths.data_dir) else {
        return Leftovers::None;
    };
    let is_safe = |name: &str| {
        let mut parts = Path::new(name).components();
        parts.all(|part| matches!(part, Component::Normal(_)))
    };
    if receipt.data == paths.data_dir || !receipt.files.keys().all(|name| is_safe(name)) {
        let _ = fs::remove_file(paths.data_dir.join(RECEIPT));
        return Leftovers::None;
    }
    // The receipt may have come along to another computer, or the old place was used again.
    let is_unchanged =
        receipt
            .files
            .iter()
            .all(|(name, hash)| match hash_file(&receipt.data.join(name)) {
                Ok(found) => found == *hash,
                Err(err) => err.kind() == io::ErrorKind::NotFound,
            });
    let library = "library.db";
    let has_arrived =
        !receipt.files.contains_key(library) || paths.data_dir.join(library).is_file();
    if !is_unchanged || !has_arrived {
        return if has_data(&receipt.data) {
            Leftovers::Changed(receipt.data)
        } else {
            Leftovers::InUse
        };
    }
    match delete_source(&receipt) {
        Ok(()) => {
            let _ = fs::remove_file(paths.data_dir.join(RECEIPT));
            Leftovers::Deleted
        }
        Err(_) => Leftovers::InUse,
    }
}

/// The data goes last, because it proves that the rest is out of date, too. Only files that
/// are known are deleted, and folders only once they are empty.
fn delete_source(receipt: &Receipt) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    if let Some(cache) = &receipt.cache {
        for name in USEFUL_CACHE.iter().chain(&OTHER_CACHE) {
            gone(remove_any(&cache.join(name)))?;
        }
        let _ = fs::remove_dir(cache);
    }
    if let Some(marker) = &receipt.marker {
        gone(fs::remove_file(marker))?;
    }
    for name in receipt.files.keys() {
        gone(fs::remove_file(receipt.data.join(name)))?;
    }
    gone(fs::remove_file(receipt.data.join(RECEIPT)))?;
    let _ = fs::remove_dir(receipt.data.join("backups"));
    let _ = fs::remove_dir(&receipt.data);
    if let Some(parent) = receipt.data.parent()
        && parent.file_name().is_some_and(|name| name == "Albumen")
    {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

fn remove_any(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Bytes that [`clear_cache`] would free.
pub fn cache_bytes(paths: &AppPaths) -> u64 {
    let sizes = REBUILDABLE.iter().map(|name| {
        let path = paths.cache_dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => {
                list(&path).map_or(0, |items| items.iter().map(|item| item.size).sum())
            }
            Ok(found) => found.len(),
            Err(_) => 0,
        }
    });
    sizes.sum()
}

/// Deletes thumbnails, the index and downloaded updates. Returns how many bytes that freed.
/// Nobody may use the index meanwhile. Albums, favorites and settings are elsewhere.
pub fn clear_cache(paths: &AppPaths) -> io::Result<u64> {
    remember_crashes(paths);
    if paths.custom_cache_active {
        return reset::clear_shared_cache(paths);
    }
    let before = cache_bytes(paths);
    for name in REBUILDABLE {
        match remove_any(&paths.cache_dir.join(name)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(before.saturating_sub(cache_bytes(paths)))
}

/// Files that crashed a decoder are marked in the index. Without this, each of them would
/// crash the app once more while the index is made again.
fn remember_crashes(paths: &AppPaths) {
    let Ok(index) = albumen_db::open_index_reader(&paths.index_db_path()) else {
        return;
    };
    let mut keys = Vec::new();
    for volume in index.list_volumes().unwrap_or_default() {
        let poisoned = index.list_poisoned_tuples(volume.id).unwrap_or_default();
        keys.extend(poisoned.iter().map(|(path, size, mtime_ns)| {
            PoisonKey::from_volume_and_path(&volume.volume_key, path, *size, *mtime_ns)
        }));
    }
    if !keys.is_empty()
        && let Ok(journal) = PoisonJournal::open(paths.poison_journal_path())
    {
        for key in keys {
            let _ = journal.begin(key);
        }
    }
}

#[cfg(test)]
mod tests;
