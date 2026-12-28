//! Headless Gate 2 integration engine wiring `db`, `scan`, `decode`, `thumb`,
//! `jobs`, and (on Windows) `platform-win` EcoQoS behind a concrete facade.
//!
//! No Slint types, no Win32 types, no async runtime, and no generics in public
//! signatures (ADR 0004, ADR 0005, ADR 0012).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use albumen_db::{DbError, DbWriteCmd, DbWriterHandle, IndexDb, IndexReader, LibraryDb};
use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_jobs::{
    CancelToken, JobLane, JobScheduler, JobsError, PoisonJournal, PoisonKey, SchedulerConfig,
    compact_journal, read_unmatched_begins,
};
use albumen_model::{
    ContentHash, DecodeErrorKind, FileId, FileStatus, ImageFormat, ThumbLocation, ThumbTier,
    VolumeId,
};
use albumen_scan::{PlatformDirReader, ScanError, ScanOptions, VolumeTracker, scan_root_with_stop};
use albumen_thumb::{
    DEFAULT_MAX_PACK_BYTES, PackReader, PackWriter, ThumbError, decode_and_build_thumbnail,
    encode_frame_bytes,
};
use thiserror::Error;

const DEFAULT_MAX_DECODE_PIXELS: u64 = 256_000_000;
const DB_PAGE_SIZE: usize = 512;
const DB_UPSERT_CHUNK_SIZE: usize = 512;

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
    pub foreground_threads: usize,
    pub background_threads: usize,
    pub max_decode_pixels: u64,
}

impl EngineConfig {
    /// Builds default thread and pixel-bomb settings for `paths`.
    pub fn new(paths: EnginePaths) -> Self {
        let background_threads = thread::available_parallelism()
            .map(NonZeroUsize::get)
            .map(|n| (n / 2).clamp(1, 4))
            .unwrap_or(1);
        Self {
            paths,
            foreground_threads: 2,
            background_threads,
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

enum ThumbJobOutcome {
    Built {
        file_id: FileId,
        location: ThumbLocation,
        metadata: Box<ThumbMetadata>,
    },
    VideoOnly {
        metadata: Box<DbWriteCmd>,
    },
    FailedPermanent {
        file_id: FileId,
    },
    FailedTransient,
}

enum ThumbMetadata {
    Image(u64, albumen_db::ItemSearchMeta),
    Video(DbWriteCmd),
}

struct PanicOutcomeGuard {
    tx: crossbeam_channel::Sender<ThumbJobOutcome>,
    sent: bool,
}

impl PanicOutcomeGuard {
    fn send(&mut self, outcome: ThumbJobOutcome) {
        self.sent = true;
        let _ = self.tx.send(outcome);
    }
}

impl Drop for PanicOutcomeGuard {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.tx.send(ThumbJobOutcome::FailedTransient);
        }
    }
}

/// Integrated headless core driving SQLite WAL storage, directory scanning,
/// poison-file crash isolation, 3-lane scheduling, decoding, and pack files.
#[derive(Debug)]
pub struct HeadlessEngine {
    config: EngineConfig,
    _library: Mutex<LibraryDb>,
    reader: Option<Mutex<IndexReader>>,
    writer: Option<DbWriterHandle>,
    index_was_rebuilt: bool,
    poisoned_replayed_on_open: usize,
    pending_poison_keys: Mutex<HashSet<PoisonKey>>,
    poison_journal: Arc<PoisonJournal>,
    scheduler: Option<JobScheduler>,
    decoders: Arc<DecoderRegistry>,
    grid_writer: Arc<Mutex<PackWriter>>,
    grid_reader: PackReader,
    prev_reader: PackReader,
    volumes: Mutex<VolumeTracker>,
    hydrated_volumes: Mutex<HashSet<VolumeId>>,
    cached_dir_mtimes: Mutex<HashMap<(VolumeId, String), i64>>,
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
        let pending_poison_keys: HashSet<PoisonKey> = if !replayed.is_empty() {
            if !index_was_rebuilt && unmatched_after_apply.is_empty() {
                compact_journal(config.paths.poison_journal_path())?;
                HashSet::new()
            } else {
                unmatched_after_apply.into_iter().collect()
            }
        } else {
            HashSet::new()
        };

        let reader = index_db.open_reader()?;
        let poison_journal = Arc::new(PoisonJournal::open(config.paths.poison_journal_path())?);
        let writer = DbWriterHandle::spawn(index_db)?;

        #[cfg(windows)]
        let on_background_thread_start: Option<albumen_jobs::BackgroundThreadHook> =
            Some(Box::new(|| {
                Box::new(albumen_platform_win::power::BackgroundThreadGuard::enter())
            }));
        #[cfg(not(windows))]
        let on_background_thread_start: Option<albumen_jobs::BackgroundThreadHook> = None;

        let scheduler = JobScheduler::new(SchedulerConfig {
            foreground_threads: config.foreground_threads,
            background_threads: config.background_threads,
            on_background_thread_start,
        })?;

        let thumbs_dir = config.paths.thumbs_dir();
        let grid_writer = Arc::new(Mutex::new(PackWriter::open(
            &thumbs_dir,
            ThumbTier::Grid,
            DEFAULT_MAX_PACK_BYTES,
        )?));
        let grid_reader = PackReader::new(&thumbs_dir, ThumbTier::Grid);
        let prev_reader = PackReader::new(&thumbs_dir, ThumbTier::Preview);

        Ok(Self {
            config,
            _library: Mutex::new(library),
            reader: Some(Mutex::new(reader)),
            writer: Some(writer),
            index_was_rebuilt,
            poisoned_replayed_on_open,
            pending_poison_keys: Mutex::new(pending_poison_keys),
            poison_journal,
            scheduler: Some(scheduler),
            decoders: Arc::new(DecoderRegistry::default_registry()),
            grid_writer,
            grid_reader,
            prev_reader,
            volumes: Mutex::new(VolumeTracker::new()),
            hydrated_volumes: Mutex::new(HashSet::new()),
            cached_dir_mtimes: Mutex::new(HashMap::new()),
        })
    }

    /// Scans `root`, commits chunked index batches via the dedicated writer thread,
    /// detects deleted subdirectories, and optionally builds `Grid` thumbnails
    /// protected by `poison.journal`.
    pub fn scan_and_index(
        &self,
        root: &Path,
        full_rescan: bool,
        build_thumbs: bool,
    ) -> Result<ScanSummary, EngineError> {
        self.scan_with_stop(
            root,
            full_rescan,
            build_thumbs,
            &std::sync::atomic::AtomicBool::new(false),
        )
    }

    pub(crate) fn favorites(&self) -> Result<HashSet<ContentHash>, EngineError> {
        Ok(self
            ._library
            .lock()
            .map_err(|_| EngineError::LockPoisoned)?
            .list_favorites()?
            .into_iter()
            .collect())
    }

    pub(crate) fn scan_with_stop(
        &self,
        root: &Path,
        full_rescan: bool,
        build_thumbs: bool,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<ScanSummary, EngineError> {
        let writer = self
            .writer
            .as_ref()
            .ok_or(EngineError::Db(DbError::WriterStopped))?;
        let resolved = VolumeTracker::resolve_root(root)?;
        let volume_key = resolved.volume_key.clone();
        let now_ms = current_unix_ms();

        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        writer.send(DbWriteCmd::UpsertVolume {
            volume_key: volume_key.clone(),
            mount_point: resolved.mount_point,
            fs_type: resolved.fs_type,
            last_seen_ms: now_ms,
            is_online: true,
            reply: reply_tx,
        })?;
        let volume_id = reply_rx
            .recv()
            .map_err(|_| EngineError::Db(DbError::WriterStopped))??;

        let should_delete = {
            let mut tracker = self.volumes.lock().map_err(|_| EngineError::LockPoisoned)?;
            tracker.register_volume(volume_key.clone(), volume_id);
            tracker.mark_online(volume_id);
            tracker.should_delete_missing(volume_id)
        };

        self.hydrate_dir_mtimes_if_needed(volume_id)?;

        let cached_for_vol: HashMap<String, i64> = {
            let guard = self
                .cached_dir_mtimes
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            guard
                .iter()
                .filter(|&((vid, _), _)| *vid == volume_id)
                .map(|((_, dir), mt)| (dir.clone(), *mt))
                .collect()
        };

        let mut batch = scan_root_with_stop(
            root,
            volume_id,
            &cached_for_vol,
            &ScanOptions {
                full_rescan,
                compute_hashes: true,
            },
            &PlatformDirReader,
            stop,
        )
        .ok_or_else(|| io::Error::from(io::ErrorKind::Interrupted))?;

        // Apply any deferred poison keys (e.g., after an `index.db` rebuild) so
        // known crashers are marked `Poisoned` before thumbnailing starts.
        let mut matched_pending = Vec::new();
        {
            let pending = self
                .pending_poison_keys
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            if !pending.is_empty() {
                for item in &mut batch.upserts {
                    let v2_key = PoisonKey::from_volume_and_path(
                        &volume_key,
                        &item.rel_path,
                        item.file_size,
                        item.mtime_ns,
                    );
                    let v1_key = PoisonKey::from_rel_path(
                        volume_id,
                        item.file_size,
                        item.mtime_ns,
                        &item.rel_path,
                    );
                    if pending.contains(&v2_key) {
                        item.entry.status = FileStatus::Poisoned;
                        matched_pending.push(v2_key);
                    } else if pending.contains(&v1_key) {
                        item.entry.status = FileStatus::Poisoned;
                        matched_pending.push(v1_key);
                    }
                }
            }
        }

        let vanished_subdirs = if should_delete {
            find_vanished_subdirs(&cached_for_vol, &batch.present_subdirs)
        } else {
            Vec::new()
        };

        let stats = batch.stats;
        let dir_updates = batch.dir_updates;
        if !dir_updates.is_empty() {
            writer.send(DbWriteCmd::UpsertDirs {
                volume_id,
                dirs: dir_updates.clone(),
            })?;
        }
        if !batch.upserts.is_empty() {
            let mut items = batch.upserts;
            while !items.is_empty() {
                let take = items.len().min(DB_UPSERT_CHUNK_SIZE);
                let chunk: Vec<_> = items.drain(..take).collect();
                writer.send(DbWriteCmd::UpsertItems { items: chunk })?;
            }
        }
        if should_delete {
            for del in batch.deleted_in_dir {
                writer.send(DbWriteCmd::MarkDeletedInDir {
                    volume_id,
                    rel_dir: del.rel_dir,
                    present_rel_paths: del.present_rel_paths,
                })?;
            }
            for prefix in &vanished_subdirs {
                writer.send(DbWriteCmd::MarkSubdirDeleted {
                    volume_id,
                    rel_dir_prefix: prefix.clone(),
                })?;
            }
        }
        writer.flush()?;

        // Update cached dir mtimes and prune vanished subtrees after commit.
        {
            let mut guard = self
                .cached_dir_mtimes
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            for (dir, mt) in dir_updates {
                guard.insert((volume_id, dir), mt);
            }
            if !vanished_subdirs.is_empty() {
                guard.retain(|(vid, dir), _| {
                    *vid != volume_id
                        || !vanished_subdirs.iter().any(|prefix| {
                            dir == prefix
                                || dir
                                    .strip_prefix(prefix.as_str())
                                    .is_some_and(|rest| rest.starts_with('/'))
                        })
                });
            }
        }

        // Remove newly persisted pending poison keys and compact once empty.
        if !matched_pending.is_empty() {
            let should_compact = {
                let mut pending = self
                    .pending_poison_keys
                    .lock()
                    .map_err(|_| EngineError::LockPoisoned)?;
                for key in matched_pending {
                    pending.remove(&key);
                }
                pending.is_empty()
            };
            if should_compact {
                compact_journal(self.config.paths.poison_journal_path())?;
            }
        }

        let mut thumbs_built = 0usize;
        let mut thumbs_skipped_poisoned = 0usize;
        let mut thumbs_skipped_cloud = 0usize;
        let mut thumbs_failed = 0usize;

        if build_thumbs {
            let (built, skipped_poisoned, skipped_cloud, failed) =
                self.build_missing_grid_thumbs(root, volume_id, &volume_key, writer, stop)?;
            thumbs_built = built;
            thumbs_skipped_poisoned = skipped_poisoned;
            thumbs_skipped_cloud = skipped_cloud;
            thumbs_failed = failed;
        }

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
            thumbs_built,
            thumbs_skipped_poisoned,
            thumbs_skipped_cloud,
            thumbs_failed,
        })
    }

    /// Marks an unmounted/unreachable volume offline in memory and `index.db`
    /// without deleting any rows or clearing `is_cloud_placeholder` (ADR 0007).
    pub fn mark_volume_offline(&self, volume_id: VolumeId) -> Result<(), EngineError> {
        let writer = self
            .writer
            .as_ref()
            .ok_or(EngineError::Db(DbError::WriterStopped))?;
        {
            let mut tracker = self.volumes.lock().map_err(|_| EngineError::LockPoisoned)?;
            tracker.mark_offline(volume_id);
        }
        writer.send(DbWriteCmd::MarkVolumeOnline {
            volume_id,
            is_online: false,
            last_seen_ms: current_unix_ms(),
        })?;

        let mut offset = 0usize;
        loop {
            let page = {
                let reader = self
                    .reader
                    .as_ref()
                    .ok_or(EngineError::Db(DbError::WriterStopped))?
                    .lock()
                    .map_err(|_| EngineError::LockPoisoned)?;
                reader.query_items_page(offset, DB_PAGE_SIZE)?
            };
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
        let writer = self.writer.as_ref().ok_or(DbError::WriterStopped)?;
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

    fn hydrate_dir_mtimes_if_needed(&self, volume_id: VolumeId) -> Result<(), EngineError> {
        {
            let hydrated = self
                .hydrated_volumes
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            if hydrated.contains(&volume_id) {
                return Ok(());
            }
        }

        let dir_mtimes = {
            let reader = self
                .reader
                .as_ref()
                .ok_or(EngineError::Db(DbError::WriterStopped))?
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            reader.list_dir_mtimes(volume_id)?
        };

        {
            let mut cache = self
                .cached_dir_mtimes
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            for (dir, mt) in dir_mtimes {
                cache.insert((volume_id, dir), mt);
            }
        }
        self.hydrated_volumes
            .lock()
            .map_err(|_| EngineError::LockPoisoned)?
            .insert(volume_id);
        Ok(())
    }

    fn build_missing_grid_thumbs(
        &self,
        root: &Path,
        volume_id: VolumeId,
        volume_key: &str,
        writer: &DbWriterHandle,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<(usize, usize, usize, usize), EngineError> {
        let scheduler = self
            .scheduler
            .as_ref()
            .ok_or(EngineError::Jobs(JobsError::SchedulerClosed))?;

        let (skipped_poisoned, skipped_cloud) = {
            let reader = self
                .reader
                .as_ref()
                .ok_or(EngineError::Db(DbError::WriterStopped))?
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            let poisoned = reader.list_poisoned_tuples(volume_id)?.len();
            let stats = reader.stats()?;
            (poisoned, stats.cloud_placeholder_count as usize)
        };

        let window_limit = self.config.background_threads.max(1).saturating_mul(4);
        let mut after_id: Option<FileId> = None;
        let mut built = 0usize;
        let mut failed = 0usize;

        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            let page = {
                let reader = self
                    .reader
                    .as_ref()
                    .ok_or(EngineError::Db(DbError::WriterStopped))?
                    .lock()
                    .map_err(|_| EngineError::LockPoisoned)?;
                reader.query_missing_grid_thumbs(volume_id, after_id, window_limit)?
            };
            if page.is_empty() {
                break;
            }
            after_id = page.last().map(|item| item.entry.id);

            let (done_tx, done_rx) = crossbeam_channel::bounded::<ThumbJobOutcome>(page.len());
            let mut scheduled = 0usize;

            for item in page {
                if item.entry.is_cloud_placeholder
                    || item.entry.status == FileStatus::CloudPlaceholder
                {
                    continue;
                }
                let video = item.entry.kind == albumen_model::MediaKind::Video;
                if item.entry.status != FileStatus::Online
                    || (!video && item.format == ImageFormat::Unknown)
                {
                    continue;
                }
                let Some(safe_rel) = validate_rel_path(&item.rel_path) else {
                    writer.send(DbWriteCmd::UpdateItemStatus {
                        file_id: item.entry.id,
                        status: FileStatus::Unsupported,
                    })?;
                    failed += 1;
                    continue;
                };

                let full_path = root.join(safe_rel);
                let file_id = item.entry.id;
                let file_size = item.file_size;
                let mtime_ns = item.mtime_ns;
                let rel_path = item.rel_path;
                let format = item.format;
                let content_hash = item.entry.content_hash;
                let max_pixels = self.config.max_decode_pixels;
                let volume_key_owned = volume_key.to_owned();
                let decoders = Arc::clone(&self.decoders);
                let poison_journal = Arc::clone(&self.poison_journal);
                let grid_writer = Arc::clone(&self.grid_writer);
                let done = done_tx.clone();

                scheduler.submit(JobLane::Background, CancelToken::standalone(), move |_| {
                    let mut panic_guard = PanicOutcomeGuard {
                        tx: done,
                        sent: false,
                    };
                    let outcome = run_single_thumb_job(
                        &decoders,
                        &poison_journal,
                        &grid_writer,
                        &volume_key_owned,
                        file_id,
                        &full_path,
                        &rel_path,
                        file_size,
                        mtime_ns,
                        format,
                        video,
                        content_hash,
                        max_pixels,
                    );
                    panic_guard.send(outcome);
                })?;
                scheduled += 1;
            }
            drop(done_tx);

            let mut pending_thumb_updates = Vec::with_capacity(scheduled);
            let mut pending_unsupported = Vec::new();
            for _ in 0..scheduled {
                match done_rx.recv() {
                    Ok(ThumbJobOutcome::Built {
                        file_id,
                        location,
                        metadata,
                    }) => {
                        pending_thumb_updates.push((file_id, location, metadata));
                    }
                    Ok(ThumbJobOutcome::VideoOnly { metadata }) => {
                        writer.send(*metadata)?;
                        failed += 1;
                    }
                    Ok(ThumbJobOutcome::FailedPermanent { file_id }) => {
                        pending_unsupported.push(file_id);
                        failed += 1;
                    }
                    Ok(ThumbJobOutcome::FailedTransient) => {
                        failed += 1;
                    }
                    Err(_) => {
                        failed += 1;
                        break;
                    }
                }
            }

            // Guarantee pack bytes are durable BEFORE writing ThumbLocation pointers to index.db.
            if !pending_thumb_updates.is_empty() {
                self.grid_writer
                    .lock()
                    .map_err(|_| EngineError::LockPoisoned)?
                    .sync_data()?;
                for (file_id, location, metadata) in pending_thumb_updates {
                    match *metadata {
                        ThumbMetadata::Image(dhash, meta) => {
                            writer.send(DbWriteCmd::UpdateItemSearchMeta { id: file_id, meta })?;
                            writer.send(DbWriteCmd::UpdateItemDhash { id: file_id, dhash })?;
                        }
                        ThumbMetadata::Video(cmd) => writer.send(cmd)?,
                    }
                    writer.send(DbWriteCmd::UpdateThumbLocation {
                        file_id,
                        tier: ThumbTier::Grid,
                        location,
                    })?;
                    built += 1;
                }
            }
            for file_id in pending_unsupported {
                writer.send(DbWriteCmd::UpdateItemStatus {
                    file_id,
                    status: FileStatus::Unsupported,
                })?;
            }
            if scheduled > 0 {
                writer.flush()?;
            }
        }

        Ok((built, skipped_poisoned, skipped_cloud, failed))
    }

    /// Returns aggregate counts and safety diagnostics from a single SQL query.
    pub fn stats(&self) -> Result<EngineStats, EngineError> {
        let stats = {
            let reader = self
                .reader
                .as_ref()
                .ok_or(EngineError::Db(DbError::WriterStopped))?
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            reader.stats()?
        };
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
        let loc = {
            let reader = self
                .reader
                .as_ref()
                .ok_or(EngineError::Db(DbError::WriterStopped))?
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            reader.get_thumb_location(file_id, tier)?
        };
        let Some(location) = loc else {
            return Ok(None);
        };
        let bytes = match tier {
            ThumbTier::Grid => self.grid_reader.read(location)?,
            ThumbTier::Preview => self.prev_reader.read(location)?,
        };
        Ok(Some(bytes))
    }

    /// Queries the FTS5 index and returns matching [`FileId`]s.
    pub fn fts_search(&self, query: &str, limit: usize) -> Result<Vec<FileId>, EngineError> {
        let hits = {
            let reader = self
                .reader
                .as_ref()
                .ok_or(EngineError::Db(DbError::WriterStopped))?
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?;
            reader.fts_search(query, limit)?
        };
        Ok(hits.into_iter().map(|item| item.entry.id).collect())
    }

    /// Stops scheduler workers, syncs pending pack bytes, closes readers so WAL
    /// checkpoints cleanly, and commits the DB writer.
    pub fn shutdown(mut self) -> Result<(), EngineError> {
        if let Some(scheduler) = self.scheduler.take() {
            scheduler.shutdown();
        }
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
        if let Some(scheduler) = self.scheduler.take() {
            scheduler.shutdown();
        }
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
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.contains(':')
        || rel_path.contains('\0')
    {
        return None;
    }
    let mut out = PathBuf::new();
    for segment in rel_path.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        let mut comps = Path::new(segment).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(part)), None) => out.push(part),
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn find_vanished_subdirs(
    cached_dirs: &HashMap<String, i64>,
    present_subdirs: &[(String, Vec<String>)],
) -> Vec<String> {
    let mut vanished = Vec::new();
    for (parent_rel, present_children) in present_subdirs {
        let present_set: HashSet<&str> = present_children.iter().map(String::as_str).collect();
        for cached_dir in cached_dirs.keys() {
            if cached_dir.is_empty() {
                continue;
            }
            if direct_parent(cached_dir) == parent_rel.as_str()
                && !present_set.contains(cached_dir.as_str())
            {
                vanished.push(cached_dir.clone());
            }
        }
    }
    vanished.sort();
    vanished.dedup();
    vanished
}

fn direct_parent(rel_dir: &str) -> &str {
    match rel_dir.rfind('/') {
        Some(idx) => &rel_dir[..idx],
        None => "",
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal worker helper mirrors owned thumbnail job payload"
)]
fn run_single_thumb_job(
    decoders: &DecoderRegistry,
    poison_journal: &PoisonJournal,
    grid_writer: &Mutex<PackWriter>,
    volume_key: &str,
    file_id: FileId,
    full_path: &Path,
    rel_path: &str,
    file_size: u64,
    mtime_ns: i64,
    format: ImageFormat,
    video: bool,
    content_hash: Option<ContentHash>,
    max_pixels: u64,
) -> ThumbJobOutcome {
    let key = PoisonKey::from_volume_and_path(volume_key, rel_path, file_size, mtime_ns);
    let Ok(guard) = poison_journal.guard(key) else {
        return ThumbJobOutcome::FailedTransient;
    };

    if !matches!(
        crate::metadata_api::probe_is_cloud_placeholder(full_path),
        Ok(false)
    ) {
        let _ = guard.finish();
        return ThumbJobOutcome::FailedTransient;
    }
    let (built, metadata) = if video {
        let info = albumen_media::probe_video(full_path);
        let _ = guard.finish();
        let Some(info) = info else {
            return ThumbJobOutcome::FailedTransient;
        };
        let cmd = DbWriteCmd::UpdateVideo {
            id: file_id,
            width: info.width,
            height: info.height,
            codec: info.codec,
            duration_ms: info.duration_ms.and_then(|ms| i64::try_from(ms).ok()),
            created_ms: info.created_ms,
        };
        let Some(built) = info.poster.and_then(|rgba| {
            albumen_thumb::build_thumbnail_from_rgba(
                info.width,
                info.height,
                rgba,
                None,
                albumen_model::ColorSpaceHint::Srgb,
                albumen_model::Orientation::IDENTITY,
                ThumbTier::Grid,
            )
            .ok()
        }) else {
            return ThumbJobOutcome::VideoOnly {
                metadata: Box::new(cmd),
            };
        };
        (built, ThumbMetadata::Video(cmd))
    } else {
        let mut req = DecodeRequest::from_path(full_path.to_path_buf(), format, max_pixels);
        req.max_edge = Some(ThumbTier::Grid.max_edge());
        let decode_res = decode_and_build_thumbnail(decoders, &req, ThumbTier::Grid);
        let meta = decode_res
            .as_ref()
            .ok()
            .map(|_| crate::metadata_api::search_metadata(full_path, file_size));
        let _ = guard.finish();

        let built = match decode_res {
            Ok(b) => b,
            Err(ThumbError::Decode(err))
                if matches!(
                    err.kind(),
                    DecodeErrorKind::CorruptData
                        | DecodeErrorKind::PixelLimitExceeded
                        | DecodeErrorKind::UnsupportedFormat
                ) =>
            {
                return ThumbJobOutcome::FailedPermanent { file_id };
            }
            Err(_) => return ThumbJobOutcome::FailedTransient,
        };

        let metadata = ThumbMetadata::Image(built.dhash, meta.unwrap_or_default());
        (built, metadata)
    };
    // Compute CRC-32 and frame bytes OUTSIDE `grid_writer.lock()` (PERF-09).
    let pack_hash = content_hash.unwrap_or(ContentHash(key.rel_path_hash));
    let Ok(frame) = encode_frame_bytes(ThumbTier::Grid, pack_hash, &built.jpeg_bytes) else {
        return ThumbJobOutcome::FailedTransient;
    };

    let location = {
        let Ok(mut writer) = grid_writer.lock() else {
            return ThumbJobOutcome::FailedTransient;
        };
        match writer.append_encoded(&frame) {
            Ok(loc) => loc,
            Err(_) => return ThumbJobOutcome::FailedTransient,
        }
    };

    ThumbJobOutcome::Built {
        file_id,
        location,
        metadata: Box::new(metadata),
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
mod tests {
    use std::fs::File;
    use std::io::Write;

    use albumen_db::open_index_reader;
    use albumen_model::{DualTime, MediaEntry, MediaKind, Orientation, TimeSource};
    use albumen_thumb::{crc32_ieee, encode_srgb_jpeg};
    use tempfile::TempDir;

    use super::*;

    fn write_bytes(path: &Path, bytes: &[u8]) {
        let mut f = File::create(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    fn make_jpeg(w: u32, h: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                rgba[i] = ((x * 255) / w.max(1)) as u8;
                rgba[i + 1] = ((y * 255) / h.max(1)) as u8;
                rgba[i + 2] = 160;
                rgba[i + 3] = 255;
            }
        }
        encode_srgb_jpeg(w, h, &rgba, 82).unwrap()
    }

    fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_in = Vec::with_capacity(4 + data.len());
        crc_in.extend_from_slice(chunk_type);
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&crc32_ieee(&crc_in).to_be_bytes());
        out
    }

    fn adler32(data: &[u8]) -> u32 {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in data {
            s1 = (s1 + u32::from(b)) % 65_521;
            s2 = (s2 + s1) % 65_521;
        }
        (s2 << 16) | s1
    }

    fn make_png_2x2() -> Vec<u8> {
        let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        let raw = [
            0, 255, 0, 0, 255, 0, 255, 0, 255, // row 0
            0, 0, 0, 255, 255, 255, 255, 0, 255, // row 1
        ];
        let mut zlib = vec![0x78, 0x01, 0x01];
        let len = raw.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw);
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
        out.extend_from_slice(&png_chunk(b"IDAT", &zlib));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        out
    }

    fn make_gif_1x1() -> Vec<u8> {
        vec![
            b'G', b'I', b'F', b'8', b'9', b'a', 1, 0, 1, 0, 0x80, 0, 0, 0x10, 0x80, 0xE0, 0, 0, 0,
            0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 0x01, 0, 0x3B,
        ]
    }

    fn make_webp_1x1_lossless() -> Vec<u8> {
        let vp8l: [u8; 8] = [0x2F, 0x00, 0x00, 0x00, 0x00, 0x88, 0x88, 0x08];
        let riff_len = 4 + 8 + vp8l.len() as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8L");
        out.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
        out.extend_from_slice(&vp8l);
        out
    }

    #[test]
    fn live_timeline_isolates_roots_indexes_sidecars_and_serves_cached_pixels() {
        use crate::{CoreCommand, CoreEvent, CoreHandle};
        use std::time::Duration;
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
        let jpg = make_jpeg(32, 24);
        for folder in [&a, &b] {
            fs::create_dir_all(folder).unwrap();
            write_bytes(&folder.join("same.jpg"), &jpg);
        }
        let mut doc = albumen_metadata::xmp::XmpDocument::default();
        doc.set_property("dc:title", "Orchard");
        doc.set_property("xmp:Rating", "4");
        write_bytes(&a.join("same.jpg.xmp"), &doc.serialize_packet().unwrap());
        let (handle, rx) = CoreHandle::start_library(paths.clone(), vec![a.clone(), b.clone()]);
        let timeout = Duration::from_secs(15);
        assert_eq!(
            rx.recv_timeout(timeout).unwrap(),
            CoreEvent::LibraryLoaded { incomplete: false }
        );
        assert_eq!(handle.item_count(), 2);
        let ids = handle.query_item_ids(0, 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(
            handle.sections().iter().map(|s| s.item_count).sum::<u32>(),
            2
        );
        let resolved =
            crate::dedupe::DedupeService::resolve_member_paths(&paths.index_db_path(), &ids)
                .unwrap();
        for (i, r) in resolved.iter().enumerate() {
            assert_eq!(handle.local_path(i).as_ref(), Some(&r.path));
            assert!(r.path.is_file());
        }
        assert_ne!(resolved[0].path, resolved[1].path);
        let reader = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
        let hits = albumen_db::search_items(
            &reader,
            &albumen_db::SearchFilter {
                text: Some("Orchard".into()),
                min_rating: Some(4),
                ..Default::default()
            },
            0,
            10,
        )
        .unwrap();
        assert_eq!(hits.total_count, 1);
        assert_eq!(
            albumen_db::find_exact_duplicates(&reader, false, 2)
                .unwrap()
                .len(),
            1
        );
        handle.send(CoreCommand::RequestThumbnails {
            generation: 1,
            tier: ThumbTier::Grid,
            target_px: 160,
            visible: ids,
            prefetch: Vec::new(),
        });
        for _ in 0..2 {
            let CoreEvent::ThumbnailReady(image) = rx.recv_timeout(timeout).unwrap() else {
                panic!("expected cached pixels");
            };
            assert_eq!(image.rgba8.len(), (image.width * image.height * 4) as usize);
            assert_ne!(image.width, image.height);
        }
        handle.shutdown();
        // Simulate an unplugged folder by moving only the temporary test fixture.
        let unplugged = tmp.path().join("unplugged");
        fs::rename(&a, &unplugged).unwrap();
        let (offline, events) = CoreHandle::start_library(paths.clone(), vec![a.clone()]);
        assert_eq!(
            events.recv_timeout(timeout).unwrap(),
            CoreEvent::LibraryLoaded { incomplete: true }
        );
        assert_eq!(offline.item_count(), 1);
        assert!(offline.item_by_index(0).unwrap().is_offline);
        assert!(offline.local_path(0).is_none());
        assert!(b.join("same.jpg").is_file());
        assert_eq!(reader.list_volumes().unwrap().len(), 1);
        assert!(
            albumen_db::find_exact_duplicates(&reader, true, 2)
                .unwrap()
                .is_empty()
        );
        offline.shutdown();
        fs::rename(&unplugged, &a).unwrap();
        let (restored, events) = CoreHandle::start_library(paths, vec![a.clone(), b]);
        assert_eq!(
            events.recv_timeout(timeout).unwrap(),
            CoreEvent::LibraryLoaded { incomplete: false }
        );
        assert_eq!(restored.item_count(), 2);
        assert!(restored.local_path(0).is_some());
        restored.shutdown();
    }

    #[test]
    fn end_to_end_restart_pruning_permanent_failure_and_deleted_subdir() {
        let tmp = TempDir::new().unwrap();
        let photos = tmp.path().join("photos");
        let nested = photos.join("kyoto");
        fs::create_dir_all(&nested).unwrap();

        write_bytes(&photos.join("alpha.jpg"), &make_jpeg(32, 24));
        write_bytes(&photos.join("beta.png"), &make_png_2x2());
        write_bytes(&nested.join("gamma.gif"), &make_gif_1x1());
        write_bytes(&nested.join("delta.webp"), &make_webp_1x1_lossless());
        write_bytes(&nested.join("corrupt.jpg"), b"definitely-not-a-jpeg");

        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        // Initial metadata pass settles NTFS's cached parent-dir `DUP_INFO` mtime
        // for the newly populated `kyoto` subdirectory before thumbnailing.
        let _ = engine.scan_and_index(&photos, false, false).unwrap();

        let first = engine.scan_and_index(&photos, false, true).unwrap();
        assert_eq!(first.thumbs_built, 4);
        assert_eq!(first.thumbs_failed, 1);

        let hits = engine.fts_search("alpha", 10).unwrap();
        assert_eq!(hits.len(), 1);
        let thumb = engine
            .read_thumbnail(hits[0], ThumbTier::Grid)
            .unwrap()
            .unwrap();
        assert!(thumb.starts_with(&[0xFF, 0xD8]));
        assert!(thumb.ends_with(&[0xFF, 0xD9]));
        engine.shutdown().unwrap();

        // Reopen engine: cached_dir_mtimes MUST hydrate from index.db, and
        // permanent-failed corrupt.jpg MUST NOT be retried!
        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        let second = engine.scan_and_index(&photos, false, true).unwrap();
        assert_eq!(second.dirs_pruned, 2);
        assert_eq!(second.files_upserted, 0);
        assert_eq!(second.thumbs_failed, 0);

        // Delete entire `kyoto` subdirectory: descendants must become Missing!
        fs::remove_dir_all(&nested).unwrap();
        let third = engine.scan_and_index(&photos, false, false).unwrap();
        assert!(third.dirs_visited >= 1);
        assert_eq!(engine.stats().unwrap().missing_count, 3);

        // Edit alpha.jpg in place with a larger valid JPEG -> stale thumb resets and rebuilds!
        let bigger = make_jpeg(64, 48);
        assert!(bigger.len() != make_jpeg(32, 24).len());
        write_bytes(&photos.join("alpha.jpg"), &bigger);
        let fourth = engine.scan_and_index(&photos, true, true).unwrap();
        assert_eq!(fourth.thumbs_built, 1);
        engine.shutdown().unwrap();
    }

    #[test]
    fn poison_journal_v2_survives_index_db_rebuild() {
        let tmp = TempDir::new().unwrap();
        let photos = tmp.path().join("photos");
        fs::create_dir_all(&photos).unwrap();
        write_bytes(&photos.join("crasher.jpg"), &make_jpeg(16, 16));
        write_bytes(&photos.join("healthy.jpg"), &make_jpeg(16, 16));

        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));

        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        engine.scan_and_index(&photos, false, false).unwrap();
        engine.shutdown().unwrap();

        let reader = open_index_reader(&paths.index_db_path()).unwrap();
        let vol_key = reader.list_volumes().unwrap()[0].volume_key.clone();
        let crasher = reader
            .query_items_page(0, 10)
            .unwrap()
            .into_iter()
            .find(|i| i.rel_path == "crasher.jpg")
            .unwrap();
        drop(reader);

        // Write unmatched BEGIN2 keyed by stable volume_key_hash, then CORRUPT index.db!
        let journal = PoisonJournal::open(paths.poison_journal_path()).unwrap();
        journal
            .begin_attempt(PoisonKey::from_volume_and_path(
                &vol_key,
                &crasher.rel_path,
                crasher.file_size,
                crasher.mtime_ns,
            ))
            .unwrap();
        drop(journal);
        // Overwrite `index.db` AND remove any stale WAL/SHM left by the read-only reader
        // so SQLite cannot recover Page 1 from the old WAL frames.
        let _ = fs::remove_file(format!("{}-wal", paths.index_db_path().display()));
        let _ = fs::remove_file(format!("{}-shm", paths.index_db_path().display()));
        write_bytes(&paths.index_db_path(), b"corrupt index bytes");

        // Reopen: index.db rebuilds empty, poison key MUST stay deferred (NOT wiped!),
        // and scanning rediscovers crasher.jpg and marks it Poisoned!
        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        assert!(engine.stats().unwrap().index_was_rebuilt);
        let summary = engine.scan_and_index(&photos, false, true).unwrap();
        assert_eq!(summary.thumbs_built, 1);
        assert_eq!(summary.thumbs_skipped_poisoned, 1);
        assert_eq!(engine.stats().unwrap().poisoned_count, 1);
        engine.shutdown().unwrap();

        // After matching & persisting, poison.journal has been compacted empty.
        assert_eq!(fs::metadata(paths.poison_journal_path()).unwrap().len(), 0);
    }

    #[test]
    fn cloud_placeholder_item_is_never_opened_or_thumbnailed() {
        let tmp = TempDir::new().unwrap();
        let photos = tmp.path().join("photos");
        fs::create_dir_all(&photos).unwrap();
        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));

        let mut idx = IndexDb::open(&paths.index_db_path()).unwrap().db;
        let resolved = VolumeTracker::resolve_root(&photos).unwrap();
        let vol = idx
            .upsert_volume(
                &resolved.volume_key,
                &resolved.mount_point,
                resolved.fs_type.as_deref(),
                1000,
                true,
            )
            .unwrap();
        idx.upsert_items(&[albumen_model::ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: None,
                volume_id: vol,
                kind: MediaKind::Image,
                time: DualTime {
                    local_wall_ms: 1000,
                    utc_sort_ms: 1000,
                    tz_offset_min: None,
                    source: TimeSource::FileMtime,
                },
                width: None,
                height: None,
                orientation: Orientation::IDENTITY,
                status: FileStatus::CloudPlaceholder,
                is_cloud_placeholder: false, // Even if flag mismatched, status guards it!
            },
            rel_path: "never_open_me.heic".to_owned(),
            file_size: 4096,
            mtime_ns: 1_000_000_000,
            format: ImageFormat::Heif,
            grid_thumb: None,
            preview_thumb: None,
        }])
        .unwrap();
        drop(idx);

        let engine = HeadlessEngine::open(EngineConfig::new(paths)).unwrap();
        let summary = engine.scan_and_index(&photos, false, true).unwrap();
        assert_eq!(summary.thumbs_built, 0);
        assert_eq!(summary.thumbs_failed, 0);
        engine.shutdown().unwrap();
    }

    #[test]
    fn rel_path_traversal_is_rejected() {
        assert!(validate_rel_path("../escape.jpg").is_none());
        assert!(validate_rel_path("a/../b.jpg").is_none());
        assert!(validate_rel_path("/abs.jpg").is_none());
        assert!(validate_rel_path(r"\abs.jpg").is_none());
        assert!(validate_rel_path("C:/drive.jpg").is_none());
        assert!(validate_rel_path("").is_none());
        assert!(validate_rel_path("a//b.jpg").is_none());
        assert_eq!(
            validate_rel_path("2026/kyoto/a.jpg"),
            Some(PathBuf::from("2026").join("kyoto").join("a.jpg"))
        );
    }

    #[test]
    fn panicking_worker_job_does_not_deadlock_single_background_thread() {
        let scheduler = JobScheduler::new(SchedulerConfig {
            foreground_threads: 1,
            background_threads: 1,
            on_background_thread_start: None,
        })
        .unwrap();
        let (done_tx, done_rx) = crossbeam_channel::bounded::<ThumbJobOutcome>(2);
        let tx1 = done_tx.clone();
        scheduler
            .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                let _guard = PanicOutcomeGuard {
                    tx: tx1,
                    sent: false,
                };
                panic!("simulated decoder panic");
            })
            .unwrap();
        let tx2 = done_tx;
        scheduler
            .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                let mut guard = PanicOutcomeGuard {
                    tx: tx2,
                    sent: false,
                };
                guard.send(ThumbJobOutcome::FailedTransient);
            })
            .unwrap();

        assert!(matches!(
            done_rx.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(ThumbJobOutcome::FailedTransient)
        ));
        assert!(matches!(
            done_rx.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(ThumbJobOutcome::FailedTransient)
        ));
        assert_eq!(scheduler.stats().panicked, 1);
        scheduler.shutdown();
    }

    #[test]
    fn library_downgrade_refuses_engine_open_without_touching_cache_or_db() {
        let tmp = TempDir::new().unwrap();
        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
        {
            let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
            engine.shutdown().unwrap();
        }
        let mut bytes = fs::read(paths.library_db_path()).unwrap();
        bytes[60..64].copy_from_slice(&999u32.to_be_bytes());
        write_bytes(&paths.library_db_path(), &bytes);
        let cache_dir = tmp.path().join("cache-fresh");
        let fresh_paths = EnginePaths::new(paths.data_dir.clone(), cache_dir.clone());

        let err = HeadlessEngine::open(EngineConfig::new(fresh_paths)).unwrap_err();
        assert!(matches!(
            err,
            EngineError::SchemaTooNew {
                db_version: 999,
                binary_version: 1,
            }
        ));
        assert!(!cache_dir.exists());
        assert_eq!(fs::read(paths.library_db_path()).unwrap(), bytes);
    }

    #[test]
    fn mark_volume_offline_preserves_rows_and_cloud_flag() {
        let tmp = TempDir::new().unwrap();
        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
        let mut idx = IndexDb::open(&paths.index_db_path()).unwrap().db;
        let vol = idx
            .upsert_volume("vol-offline", "Z:\\", Some("NTFS"), 1000, true)
            .unwrap();
        idx.upsert_items(&[albumen_model::ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: None,
                volume_id: vol,
                kind: MediaKind::Image,
                time: DualTime {
                    local_wall_ms: 1000,
                    utc_sort_ms: 1000,
                    tz_offset_min: None,
                    source: TimeSource::FileMtime,
                },
                width: None,
                height: None,
                orientation: Orientation::IDENTITY,
                status: FileStatus::CloudPlaceholder,
                is_cloud_placeholder: true,
            },
            rel_path: "remote.heic".to_owned(),
            file_size: 100,
            mtime_ns: 1000,
            format: ImageFormat::Heif,
            grid_thumb: None,
            preview_thumb: None,
        }])
        .unwrap();
        drop(idx);

        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        engine.mark_volume_offline(vol).unwrap();
        engine.shutdown().unwrap();

        let reader = open_index_reader(&paths.index_db_path()).unwrap();
        let vols = reader.list_volumes().unwrap();
        assert!(!vols[0].is_online);
        let item = &reader.query_items_page(0, 10).unwrap()[0];
        assert_eq!(item.entry.status, FileStatus::Offline);
        assert!(item.entry.is_cloud_placeholder);
    }
}
