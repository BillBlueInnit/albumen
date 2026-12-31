//! Headless Gate 2 integration engine wiring `db`, `scan`, `decode`, `thumb`,
//! `jobs`, and (on Windows) `platform-win` EcoQoS behind a concrete facade.
//!
//! No Slint types, no Win32 types, no async runtime, and no generics in public
//! signatures (ADR 0004, ADR 0005, ADR 0012).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use albumen_db::{DbError, DbWriteCmd, DbWriterHandle, IndexDb, IndexReader, LibraryDb};
use albumen_decode::DecoderRegistry;
use albumen_jobs::{JobsError, PoisonJournal, PoisonKey, compact_journal, read_unmatched_begins};
use albumen_model::{FileId, FileStatus, PackId, ThumbTier, VolumeId};
use albumen_scan::ScanError;
use albumen_thumb::{DEFAULT_MAX_PACK_BYTES, PackReader, PackWriter, ThumbError, pack_filename};
use thiserror::Error;

mod build;
mod index;
mod read;
pub(crate) mod tidy;

pub(crate) use build::{BuildCounts, Pace, step_aside};
pub use index::ScanScope;
pub(crate) use read::clear_missing_codecs;
use read::{KnownPictures, ReadContext};

const DEFAULT_MAX_DECODE_PIXELS: u64 = 256_000_000;
const DB_PAGE_SIZE: usize = 512;

/// Directories holding precious user state (`data/`) and rebuildable cache (`cache/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnginePaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl EnginePaths {
    /// Creates an [`EnginePaths`] layout under explicit data and cache roots.
    pub fn new(data_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            data_dir,
            cache_dir,
        }
    }

    pub fn library_db_path(&self) -> PathBuf {
        self.data_dir.join("library.db")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn index_db_path(&self) -> PathBuf {
        self.cache_dir.join("index.db")
    }

    pub fn poison_journal_path(&self) -> PathBuf {
        self.cache_dir.join("poison.journal")
    }

    pub fn thumbs_dir(&self) -> PathBuf {
        self.cache_dir.join("thumbs")
    }
}

/// Configuration for [`HeadlessEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineConfig {
    pub paths: EnginePaths,
    /// Threads that read files while somebody waits for a scan.
    pub background_threads: usize,
    pub max_decode_pixels: u64,
}

impl EngineConfig {
    /// Builds default thread and pixel-bomb settings for `paths`.
    pub fn new(paths: EnginePaths) -> Self {
        Self {
            paths,
            background_threads: build::default_threads(),
            max_decode_pixels: DEFAULT_MAX_DECODE_PIXELS,
        }
    }
}

/// Counters returned by [`HeadlessEngine::scan_and_index`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanSummary {
    pub volume_id: VolumeId,
    pub dirs_visited: usize,
    pub dirs_pruned: usize,
    pub dirs_errored: usize,
    pub files_seen: usize,
    pub files_upserted: usize,
    pub cloud_placeholders: usize,
    pub symlinks_skipped: usize,
    pub unsupported_skipped: usize,
    pub thumbs_built: usize,
    pub thumbs_skipped_poisoned: usize,
    pub thumbs_skipped_cloud: usize,
    pub thumbs_failed: usize,
}

/// Aggregate index and safety diagnostics returned by [`HeadlessEngine::stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStats {
    pub volume_count: usize,
    pub item_count: u64,
    pub cloud_placeholder_count: u64,
    pub poisoned_count: u64,
    pub missing_count: u64,
    pub grid_thumb_count: u64,
    pub preview_thumb_count: u64,
    pub index_was_rebuilt: bool,
    pub poisoned_replayed_on_open: usize,
}

/// Error returned by [`HeadlessEngine`] operations.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error(
        "library.db schema version {db_version} is newer than supported version {binary_version}; refusing mutations"
    )]
    SchemaTooNew {
        db_version: u32,
        binary_version: u32,
    },
    #[error("database error: {0}")]
    Db(DbError),
    #[error("jobs error: {0}")]
    Jobs(#[from] JobsError),
    #[error("scan error: {0}")]
    Scan(#[from] ScanError),
    #[error("thumbnail error: {0}")]
    Thumb(#[from] ThumbError),
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    #[error("internal lock poisoned")]
    LockPoisoned,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

impl From<DbError> for EngineError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::SchemaTooNew {
                db_version,
                binary_version,
            } => Self::SchemaTooNew {
                db_version,
                binary_version,
            },
            other => Self::Db(other),
        }
    }
}

/// Integrated headless core driving SQLite WAL storage, directory scanning,
/// poison-file crash isolation, 3-lane scheduling, decoding, and pack files.
#[derive(Debug)]
pub struct HeadlessEngine {
    config: EngineConfig,
    library: Mutex<LibraryDb>,
    reader: Option<Mutex<IndexReader>>,
    writer: Option<DbWriterHandle>,
    index_was_rebuilt: bool,
    poisoned_replayed_on_open: usize,
    pending_poison_keys: Mutex<HashSet<PoisonKey>>,
    poison_journal: Arc<PoisonJournal>,
    decoders: Arc<DecoderRegistry>,
    grid_writer: Arc<Mutex<PackWriter>>,
    grid_reader: PackReader,
    prev_reader: PackReader,
}

impl HeadlessEngine {
    /// Opens databases, enforces `library.db` downgrade protection BEFORE
    /// touching `cache/`, replays `poison.journal` (compacting only after DB
    /// persistence succeeds and retaining unmatched keys across rebuilds), and
    /// starts core workers.
    pub fn open(config: EngineConfig) -> Result<Self, EngineError> {
        let library =
            LibraryDb::open(&config.paths.library_db_path(), &config.paths.backups_dir())?;

        fs::create_dir_all(config.paths.thumbs_dir())?;

        let index_outcome = IndexDb::open(&config.paths.index_db_path())?;
        let mut index_db = index_outcome.db;
        let index_was_rebuilt = index_outcome.was_rebuilt;

        let replayed = read_unmatched_begins(config.paths.poison_journal_path())?;
        let (poisoned_replayed_on_open, unmatched_after_apply) =
            apply_replayed_poison_keys(&mut index_db, &replayed)?;

        // Persist matched rows into `index.db` BEFORE compacting `poison.journal`.
        // If `index.db` was just rebuilt empty (or keys remain unmatched), keep
        // unmatched keys in memory and defer journal compaction until they match
        // during a subsequent scan (ADR 0012).
        let pending_poison_keys: HashSet<PoisonKey> =
            if replayed.is_empty() || (!index_was_rebuilt && unmatched_after_apply.is_empty()) {
                compact_journal(config.paths.poison_journal_path())?;
                HashSet::new()
            } else {
                unmatched_after_apply.into_iter().collect()
            };

        let reader = index_db.open_reader()?;
        let poison_journal = Arc::new(PoisonJournal::open(config.paths.poison_journal_path())?);
        let writer = DbWriterHandle::spawn(index_db)?;

        let thumbs_dir = config.paths.thumbs_dir();
        let last_pack = reader.last_grid_pack()?;
        let mut packs = PackWriter::open(&thumbs_dir, ThumbTier::Grid, DEFAULT_MAX_PACK_BYTES)?;
        if index_was_rebuilt {
            // Whoever still has an old pack open must not take it for a new one.
            packs.rotate()?;
            remove_packs_before(&thumbs_dir, packs.current_pack_id());
        } else if let Some((last, end)) = last_pack
            && (last, end) > (packs.current_pack_id(), packs.current_offset())
        {
            // The end of the packs is lost. New thumbnails must not take the place of those that
            // the index still knows, or photos would show the pictures of others.
            packs.start_after(last)?;
        }
        let grid_writer = Arc::new(Mutex::new(packs));
        let grid_reader = PackReader::new(&thumbs_dir, ThumbTier::Grid);
        let prev_reader = PackReader::new(&thumbs_dir, ThumbTier::Preview);

        Ok(Self {
            config,
            library: Mutex::new(library),
            reader: Some(Mutex::new(reader)),
            writer: Some(writer),
            index_was_rebuilt,
            poisoned_replayed_on_open,
            pending_poison_keys: Mutex::new(pending_poison_keys),
            poison_journal,
            decoders: Arc::new(DecoderRegistry::default_registry()),
            grid_writer,
            grid_reader,
            prev_reader,
        })
    }

    /// Lists the files below `root` and, with `build_thumbs`, reads the new ones.
    pub fn scan_and_index(
        &self,
        root: &Path,
        full_rescan: bool,
        build_thumbs: bool,
    ) -> Result<ScanSummary, EngineError> {
        let stop = AtomicBool::new(false);
        let scope = ScanScope {
            full: full_rescan,
            ..ScanScope::default()
        };
        let rules = albumen_scan::ScanRules::default();
        let reader = &albumen_scan::PlatformDirReader;
        let indexed = self.index_root(root, &scope, &stop, (reader, &rules))?;
        let volume_id = indexed.volume_id;
        let stats = indexed.stats;
        let counts = if build_thumbs {
            self.build_pending(&[indexed], Pace::Fast, &stop, &mut |_| {})?
        } else {
            BuildCounts::default()
        };
        let (poisoned, cloud) = self.read_index(|reader| {
            Ok((
                reader.list_poisoned_tuples(volume_id)?.len(),
                reader.stats()?.cloud_placeholder_count,
            ))
        })?;
        Ok(ScanSummary {
            volume_id,
            dirs_visited: stats.dirs_visited,
            dirs_pruned: stats.dirs_pruned,
            dirs_errored: stats.dirs_errored,
            files_seen: stats.files_seen,
            files_upserted: stats.files_upserted,
            cloud_placeholders: stats.cloud_placeholders,
            symlinks_skipped: stats.symlinks_skipped,
            unsupported_skipped: stats.unsupported_skipped,
            thumbs_built: counts.built,
            thumbs_skipped_poisoned: if build_thumbs { poisoned } else { 0 },
            thumbs_skipped_cloud: if build_thumbs { cloud as usize } else { 0 },
            thumbs_failed: counts.failed,
        })
    }

    fn writer(&self) -> Result<&DbWriterHandle, EngineError> {
        Ok(self.writer.as_ref().ok_or(DbError::WriterStopped)?)
    }

    /// Runs a query on the engine's own connection to the index.
    pub(crate) fn read_index<T>(
        &self,
        query: impl FnOnce(&IndexReader) -> Result<T, DbError>,
    ) -> Result<T, EngineError> {
        let reader = self
            .reader
            .as_ref()
            .ok_or(DbError::WriterStopped)?
            .lock()
            .map_err(|_| EngineError::LockPoisoned)?;
        Ok(query(&reader)?)
    }

    pub(crate) fn read_library<T>(
        &self,
        query: impl FnOnce(&LibraryDb) -> Result<T, DbError>,
    ) -> Result<T, EngineError> {
        let library = self.library.lock().map_err(|_| EngineError::LockPoisoned)?;
        Ok(query(&library)?)
    }

    fn read_context(&self) -> Result<ReadContext, EngineError> {
        let index = albumen_db::open_index_reader(&self.config.paths.index_db_path())?;
        Ok(ReadContext {
            known: Arc::new(KnownPictures::new(index)),
            decoders: Arc::clone(&self.decoders),
            journal: Arc::clone(&self.poison_journal),
            packs: Arc::clone(&self.grid_writer),
            max_pixels: self.config.max_decode_pixels,
        })
    }

    /// Marks an unmounted/unreachable volume offline in `index.db`
    /// without deleting any rows or clearing `is_cloud_placeholder` (ADR 0007).
    pub fn mark_volume_offline(&self, volume_id: VolumeId) -> Result<(), EngineError> {
        let writer = self.writer()?;
        writer.send(DbWriteCmd::MarkVolumeOnline {
            volume_id,
            is_online: false,
            last_seen_ms: current_unix_ms(),
        })?;

        let mut offset = 0usize;
        loop {
            let page = self.read_index(|reader| reader.query_items_page(offset, DB_PAGE_SIZE))?;
            if page.is_empty() {
                break;
            }
            offset = offset.saturating_add(page.len());
            for item in page {
                if item.entry.volume_id == volume_id
                    && !matches!(item.entry.status, FileStatus::Offline | FileStatus::Missing)
                {
                    writer.send(DbWriteCmd::UpdateItemStatus {
                        file_id: item.entry.id,
                        status: FileStatus::Offline,
                    })?;
                }
            }
        }
        writer.flush()?;
        Ok(())
    }

    /// Disconnected roots retain their cached rows and poison flags. Removed
    /// roots leave the visible index without changing user files or albums.
    pub(crate) fn deactivate_root(&self, id: VolumeId, removed: bool) -> Result<(), EngineError> {
        let writer = self.writer()?;
        writer.send(if removed {
            DbWriteCmd::RetireRoot(id)
        } else {
            DbWriteCmd::MarkVolumeOnline {
                volume_id: id,
                is_online: false,
                last_seen_ms: current_unix_ms(),
            }
        })?;
        writer.flush()?;
        Ok(())
    }

    /// Tries videos again that could not be read, because the formats for them may have been
    /// installed since then.
    pub(crate) fn retry_videos(&self) -> Result<(), EngineError> {
        if cfg!(target_os = "linux") && albumen_media::playback_supported() {
            let writer = self.writer()?;
            writer.send(DbWriteCmd::RetryVideos)?;
            writer.flush()?;
        }
        Ok(())
    }

    /// Finds out which photos and movies are two halves of a Live Photo.
    pub(crate) fn pair_live_photos(&self, volume: VolumeId) -> Result<(), EngineError> {
        let writer = self.writer()?;
        let decisions = if albumen_media::playback_supported() {
            Some(self.read_library(LibraryDb::live_decisions)?)
        } else {
            None
        };
        writer.send(DbWriteCmd::PairLivePhotos(volume, decisions))?;
        writer.flush()?;
        Ok(())
    }

    /// Returns aggregate counts and safety diagnostics from a single SQL query.
    pub fn stats(&self) -> Result<EngineStats, EngineError> {
        let stats = self.read_index(IndexReader::stats)?;
        Ok(EngineStats {
            volume_count: stats.volume_count,
            item_count: stats.item_count,
            cloud_placeholder_count: stats.cloud_placeholder_count,
            poisoned_count: stats.poisoned_count,
            missing_count: stats.missing_count,
            grid_thumb_count: stats.grid_thumb_count,
            preview_thumb_count: stats.preview_thumb_count,
            index_was_rebuilt: self.index_was_rebuilt,
            poisoned_replayed_on_open: self.poisoned_replayed_on_open,
        })
    }

    /// Reads and CRC-32 validates the encoded thumbnail bytes for `file_id` and `tier`.
    pub fn read_thumbnail(
        &self,
        file_id: FileId,
        tier: ThumbTier,
    ) -> Result<Option<Vec<u8>>, EngineError> {
        let loc = self.read_index(|reader| reader.get_thumb_location(file_id, tier))?;
        let Some(location) = loc else {
            return Ok(None);
        };
        let bytes = match tier {
            ThumbTier::Grid => self.grid_reader.read(location)?,
            ThumbTier::Preview => self.prev_reader.read(location)?,
        };
        Ok(Some(bytes))
    }

    /// Syncs pending pack bytes, closes readers so WAL
    /// checkpoints cleanly, and commits the DB writer.
    pub fn shutdown(mut self) -> Result<(), EngineError> {
        if let Ok(mut guard) = self.grid_writer.lock() {
            guard.sync_data()?;
        }
        // Drop the read-only handle before shutting down the writer so SQLite
        // can checkpoint and remove `-wal`/`-shm` cleanly on exit.
        drop(self.reader.take());
        if let Some(writer) = self.writer.take() {
            writer.shutdown()?;
        }
        Ok(())
    }
}

impl Drop for HeadlessEngine {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.grid_writer.lock() {
            let _ = guard.flush();
        }
        drop(self.reader.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.shutdown();
        }
    }
}

/// Rejects empty, absolute, drive-prefixed, or parent-traversal relative paths.
pub(crate) fn validate_rel_path(rel_path: &str) -> Option<PathBuf> {
    valid_rel_path(rel_path).then(|| rel_path.split(['/', '\\']).collect())
}

/// A timeline refresh only needs validation, not 100,000 temporary PathBufs.
pub(crate) fn valid_rel_path(rel_path: &str) -> bool {
    !rel_path.contains([':', '\0'])
        && rel_path.split(['/', '\\']).all(|segment| {
            let mut parts = Path::new(segment).components();
            matches!(
                (parts.next(), parts.next()),
                (Some(Component::Normal(_)), None)
            )
        })
}

/// Without an index, nothing refers to the packs that were there.
fn remove_packs_before(dir: &Path, first: PackId) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_first = path.ends_with(pack_filename(ThumbTier::Grid, first));
        if !is_first && path.extension().is_some_and(|ext| ext == "pack") {
            let _ = fs::remove_file(path);
        }
    }
}

fn apply_replayed_poison_keys(
    index_db: &mut IndexDb,
    replayed: &[PoisonKey],
) -> Result<(usize, Vec<PoisonKey>), EngineError> {
    if replayed.is_empty() {
        return Ok((0, Vec::new()));
    }
    let key_set: HashSet<PoisonKey> = replayed.iter().copied().collect();
    let volume_keys: HashMap<VolumeId, String> = index_db
        .list_volumes()?
        .into_iter()
        .map(|v| (v.id, v.volume_key))
        .collect();

    let mut matched_keys = HashSet::new();
    let mut matched_rows = Vec::new();
    let mut offset = 0usize;

    loop {
        let page = index_db.query_items_page(offset, DB_PAGE_SIZE)?;
        if page.is_empty() {
            break;
        }
        offset = offset.saturating_add(page.len());
        for item in page {
            if let Some(vol_key) = volume_keys.get(&item.entry.volume_id) {
                let v2_key = PoisonKey::from_volume_and_path(
                    vol_key,
                    &item.rel_path,
                    item.file_size,
                    item.mtime_ns,
                );
                if key_set.contains(&v2_key) {
                    matched_keys.insert(v2_key);
                    matched_rows.push((
                        item.entry.volume_id,
                        item.rel_path.clone(),
                        item.file_size,
                        item.mtime_ns,
                    ));
                    continue;
                }
            }
            let v1_key = PoisonKey::from_rel_path(
                item.entry.volume_id,
                item.file_size,
                item.mtime_ns,
                &item.rel_path,
            );
            if key_set.contains(&v1_key) {
                matched_keys.insert(v1_key);
                matched_rows.push((
                    item.entry.volume_id,
                    item.rel_path,
                    item.file_size,
                    item.mtime_ns,
                ));
            }
        }
    }

    let marked = if matched_rows.is_empty() {
        0
    } else {
        index_db.mark_poisoned_batch(&matched_rows)?
    };
    let unmatched = replayed
        .iter()
        .copied()
        .filter(|k| !matched_keys.contains(k))
        .collect();
    Ok((marked, unmatched))
}

fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
