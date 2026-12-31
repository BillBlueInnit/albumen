//! First half of a scan: lists the folders and records which files exist.
//!
//! No file is opened here, so even a large library is listed in moments and can be shown
//! before the slow half, [`super::build`], has read a single photo.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use albumen_db::DbWriteCmd;
use albumen_jobs::{PoisonKey, compact_journal};
use albumen_model::{FileStatus, ItemRecord, VolumeId};
use albumen_scan::{
    DirReader, RuledReader, ScanOptions, ScanRules, ScanStats, VolumeTracker, scan_root_with_stop,
};

use super::{EngineError, HeadlessEngine, current_unix_ms};
use crate::capture_time::file_time;

const UPSERT_CHUNK: usize = 512;

/// Which folders a scan has to look into.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanScope {
    /// Compare every file, also in folders that look unchanged. Finds files that another
    /// program edited in place, which does not touch the folder.
    pub full: bool,
    /// Folders known to have changed.
    pub changed: HashSet<PathBuf>,
}

/// A folder whose files are recorded and can now be read.
#[derive(Debug, Clone)]
pub(crate) struct IndexedRoot {
    pub(crate) path: PathBuf,
    pub(crate) volume_id: VolumeId,
    pub(super) volume_key: String,
    pub(crate) stats: ScanStats,
}

impl HeadlessEngine {
    /// Brings the list of files below `root` up to date.
    pub(crate) fn index_root(
        &self,
        root: &Path,
        scope: &ScanScope,
        stop: &AtomicBool,
        (reader, rules): (&dyn DirReader, &ScanRules),
    ) -> Result<IndexedRoot, EngineError> {
        let writer = self.writer()?;
        let reader = &RuledReader {
            inner: reader,
            rules,
        };
        let rules = rules.fingerprint();
        let resolved = VolumeTracker::resolve_root(root)?;
        let volume_key = resolved.volume_key;
        let (reply, volume) = crossbeam_channel::bounded(1);
        writer.send(DbWriteCmd::UpsertVolume {
            volume_key: volume_key.clone(),
            mount_point: resolved.mount_point,
            fs_type: resolved.fs_type,
            last_seen_ms: current_unix_ms(),
            is_online: true,
            reply,
        })?;
        let volume_id = volume
            .recv()
            .map_err(|_| albumen_db::DbError::WriterStopped)??;

        let known_dirs: HashMap<String, i64> = self
            .read_index(|reader| reader.list_dir_mtimes(volume_id))?
            .into_iter()
            .collect();
        let mut unchanged = known_dirs.clone();
        // Files that were there all the time count now or do not count any more.
        let has_other_rules = self
            .read_index(|reader| reader.scan_rules(volume_id))?
            .as_deref()
            != Some(&*rules);
        if has_other_rules {
            unchanged.clear();
        }
        for dir in &scope.changed {
            if let Ok(rel) = dir.strip_prefix(&resolved.root_path) {
                unchanged.remove(&rel_key(rel));
            }
        }
        let mut batch = scan_root_with_stop(
            root,
            volume_id,
            &unchanged,
            &ScanOptions {
                full_rescan: scope.full,
                compute_hashes: false,
            },
            reader,
            stop,
        )
        .ok_or_else(|| io::Error::from(io::ErrorKind::Interrupted))?;

        for item in &mut batch.upserts {
            item.entry.time = file_time(item.entry.time.utc_sort_ms);
        }
        let crashed = self.mark_crashed(&volume_key, volume_id, &mut batch.upserts)?;
        let vanished = vanished_subdirs(&known_dirs, &batch.present_subdirs);

        // Files first: once a folder's time is stored, the next scan skips its files.
        // Consume each record once. Splitting off the unprocessed tail for every
        // message would repeatedly copy most of a large first scan.
        let mut remaining = batch.upserts.into_iter();
        while remaining.len() != 0 {
            // Do not record directory timestamps for a partially submitted
            // batch. The next scan must revisit every unfinished directory.
            if stop.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            let items = remaining.by_ref().take(UPSERT_CHUNK).collect();
            writer.send(DbWriteCmd::UpsertItems { items })?;
        }
        for dir in batch.deleted_in_dir {
            writer.send(DbWriteCmd::MarkDeletedInDir {
                volume_id,
                rel_dir: dir.rel_dir,
                present_rel_paths: dir.present_rel_paths,
            })?;
        }
        for rel_dir_prefix in vanished {
            writer.send(DbWriteCmd::MarkSubdirDeleted {
                volume_id,
                rel_dir_prefix,
            })?;
        }
        if !batch.dir_updates.is_empty() {
            writer.send(DbWriteCmd::UpsertDirs {
                volume_id,
                dirs: batch.dir_updates,
            })?;
        }
        if has_other_rules {
            writer.send(DbWriteCmd::SetScanRules { volume_id, rules })?;
        }
        writer.flush()?;
        self.forget_crashed(&crashed)?;

        Ok(IndexedRoot {
            path: root.to_path_buf(),
            volume_id,
            volume_key,
            stats: batch.stats,
        })
    }

    /// Marks files that crashed an earlier run, if that is not in the index yet because
    /// the index was rebuilt. Returns the journal keys that are settled by this.
    fn mark_crashed(
        &self,
        volume_key: &str,
        volume_id: VolumeId,
        items: &mut [ItemRecord],
    ) -> Result<Vec<PoisonKey>, EngineError> {
        let pending = self
            .pending_poison_keys
            .lock()
            .map_err(|_| EngineError::LockPoisoned)?;
        let mut matched = Vec::new();
        if pending.is_empty() {
            return Ok(matched);
        }
        for item in items {
            let (path, size, mtime) = (&item.rel_path, item.file_size, item.mtime_ns);
            let keys = [
                PoisonKey::from_volume_and_path(volume_key, path, size, mtime),
                PoisonKey::from_rel_path(volume_id, size, mtime, path),
            ];
            if let Some(key) = keys.into_iter().find(|key| pending.contains(key)) {
                item.entry.status = FileStatus::Poisoned;
                matched.push(key);
            }
        }
        Ok(matched)
    }

    fn forget_crashed(&self, keys: &[PoisonKey]) -> Result<(), EngineError> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut pending = self
            .pending_poison_keys
            .lock()
            .map_err(|_| EngineError::LockPoisoned)?;
        for key in keys {
            pending.remove(key);
        }
        if pending.is_empty() {
            compact_journal(self.config.paths.poison_journal_path())?;
        }
        Ok(())
    }
}

fn rel_key(path: &Path) -> String {
    let parts: Vec<_> = path
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

/// Known folders that their parent no longer lists.
fn vanished_subdirs(
    known: &HashMap<String, i64>,
    present: &[(String, Vec<String>)],
) -> Vec<String> {
    let present: HashMap<&str, HashSet<&str>> = present
        .iter()
        .map(|(parent, children)| {
            let children = children.iter().map(String::as_str).collect();
            (parent.as_str(), children)
        })
        .collect();
    let mut vanished: Vec<String> = known
        .keys()
        .filter(|dir| {
            let parent = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
            !dir.is_empty()
                && present
                    .get(parent)
                    .is_some_and(|children| !children.contains(dir.as_str()))
        })
        .cloned()
        .collect();
    vanished.sort_unstable();
    vanished
}
