use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::Connection;

use crate::{DbError, map_sqlite};

/// Maximum number of pre-migration `library.db` snapshots retained in `data/backups/`.
pub const MAX_BACKUPS: usize = 10;

const BACKUP_PREFIX: &str = "library-v";
const BACKUP_SUFFIX: &str = ".db";
const TMP_SUFFIX: &str = ".db.tmp";
const MAX_COLLISION_SEQ: u32 = 10_000;

/// Creates a consistent snapshot of `conn` via SQLite `VACUUM INTO`, fsyncs
/// the temporary snapshot file, atomically renames it into `backups_dir`,
/// removes orphaned `.db.tmp` files, and prunes older snapshots beyond `max_backups`.
pub(crate) fn backup_library(
    conn: &Connection,
    backups_dir: &Path,
    old_version: u32,
    max_backups: usize,
) -> Result<PathBuf, DbError> {
    fs::create_dir_all(backups_dir)?;

    let ts = Timestamp::now().to_zoned_datetime(TimeZone::UTC);
    let stamp = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}{:03}Z",
        ts.year(),
        ts.month(),
        ts.day(),
        ts.hour(),
        ts.minute(),
        ts.second(),
        ts.millisecond(),
    );

    let (final_path, tmp_path) = unique_backup_paths(backups_dir, old_version, &stamp)?;
    let tmp_str = tmp_path.to_str().ok_or(DbError::InvalidPath)?;

    if let Err(err) = conn.execute("VACUUM INTO ?1", [tmp_str]) {
        let _ = fs::remove_file(&tmp_path);
        return Err(map_sqlite(err));
    }

    if let Err(err) = sync_file(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DbError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DbError::Io(err));
    }

    prune_old_backups(backups_dir, max_backups)?;
    Ok(final_path)
}

fn sync_file(path: &Path) -> io::Result<()> {
    // Windows FlushFileBuffers requires write access on the file handle.
    let file = OpenOptions::new().write(true).open(path)?;
    file.sync_all()
}

fn unique_backup_paths(
    backups_dir: &Path,
    old_version: u32,
    stamp: &str,
) -> Result<(PathBuf, PathBuf), DbError> {
    for seq in 0..MAX_COLLISION_SEQ {
        let name = if seq == 0 {
            format!("{BACKUP_PREFIX}{old_version}-{stamp}{BACKUP_SUFFIX}")
        } else {
            format!("{BACKUP_PREFIX}{old_version}-{stamp}-{seq:04}{BACKUP_SUFFIX}")
        };
        let final_path = backups_dir.join(&name);
        let tmp_path = backups_dir.join(format!("{name}.tmp"));
        if !final_path.exists() && !tmp_path.exists() {
            return Ok((final_path, tmp_path));
        }
    }
    Err(DbError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "backup filename collision limit reached",
    )))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BackupSortKey {
    stamp: String,
    seq: u32,
    name: String,
}

fn parse_backup_key(name: &str) -> Option<BackupSortKey> {
    let rest = name
        .strip_prefix(BACKUP_PREFIX)?
        .strip_suffix(BACKUP_SUFFIX)?;
    let (_, after_ver) = rest.split_once('-')?;
    let (stamp, seq) = match after_ver.split_once('-') {
        Some((stamp, seq_str)) => (stamp, seq_str.parse::<u32>().ok()?),
        None => (after_ver, 0),
    };
    if stamp.is_empty() {
        return None;
    }
    Some(BackupSortKey {
        stamp: stamp.to_owned(),
        seq,
        name: name.to_owned(),
    })
}

/// Removes orphaned `library-v*.db.tmp` files and prunes the oldest
/// `library-v*.db` snapshots (ordered by parsed `(stamp, seq)`, not filesystem
/// `mtime`) so at most `max_backups` remain.
pub(crate) fn prune_old_backups(backups_dir: &Path, max_backups: usize) -> Result<usize, DbError> {
    let mut backups: Vec<(BackupSortKey, PathBuf)> = Vec::new();
    let mut removed = 0usize;

    for entry in fs::read_dir(backups_dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };

        if name.starts_with(BACKUP_PREFIX) && name.ends_with(TMP_SUFFIX) {
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
            continue;
        }

        if let Some(key) = parse_backup_key(name) {
            // Skip files whose metadata cannot be read cleanly so transient OS errors
            // never cause unexpected deletions.
            if entry.metadata().is_ok() {
                backups.push((key, entry.path()));
            }
        }
    }

    if backups.len() <= max_backups {
        return Ok(removed);
    }

    backups.sort_by(|a, b| a.0.cmp(&b.0));
    let to_remove = backups.len() - max_backups;
    for (_, path) in backups.into_iter().take(to_remove) {
        fs::remove_file(path)?;
        removed += 1;
    }
    Ok(removed)
}
