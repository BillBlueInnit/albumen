//! Indexed timeline and synthetic benchmark sharing bounded thumbnail workers.
//!
//! All public types are concrete, non-generic, `Debug`, and free of UI/OS/async types.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use albumen_db::{DbError, IndexReader, LibraryDb};
use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_model::{self as model, ThumbTier};
use albumen_scan::read_local_file;
use albumen_thumb::PackReader;

mod edit;
mod service;
#[cfg(test)]
mod service_tests;
mod snapshot;
mod view;

use edit::EditJob;
pub use edit::{EditError, EditOutcome, EditReport, LibraryEdit};
pub use service::{LibraryConfig, LibraryFolders};
use service::{Request, Service};
use snapshot::{Snapshot, ThumbSource};
use view::View;
pub use view::{AlbumSummary, Collection, FolderSummary};

use crate::engine::ScanScope;

/// Anchor civil date (`2026-12-27`) for synthetic newest-first timelines.
const ANCHOR_DAY_INDEX: i64 = days_from_civil(2026, 12, 27);
const MIN_TARGET_PX: u16 = 1;
const MAX_TARGET_PX: u16 = 2048;
const MAX_WORKER_THREADS: usize = 16;
const SLEEP_SLICE_MS: u64 = 2;
const EVENT_CHANNEL_CAPACITY: usize = 32;
const MAX_VISIBLE_QUEUE: usize = 512;
const MAX_PREFETCH_QUEUE: usize = 512;

/// Marks pictures that stay wanted when the timeline moves on.
pub const COVER_GENERATION: u64 = u64::MAX;
/// Marks the small pictures below an open photo.
pub const STRIP_GENERATION: u64 = u64::MAX - 1;
/// More than any stored thumbnail has.
const MAX_STORED_PIXELS: u64 = 4_000_000;
/// Larger photos are too slow to decode while scrolling.
const MAX_ORIGINAL_PIXELS: u64 = 64_000_000;
const MAX_ORIGINAL_BYTES: u64 = 64 << 20;

/// Realistic camera/phone aspect ratios: `(width, height)`.
const ASPECT_PRESETS: [(u32, u32); 8] = [
    (4032, 3024), // 4:3 landscape
    (3024, 4032), // 3:4 portrait
    (6000, 4000), // 3:2 landscape
    (4000, 6000), // 2:3 portrait
    (3840, 2160), // 16:9 landscape
    (2160, 3840), // 9:16 portrait
    (3024, 3024), // 1:1 square
    (5040, 2160), // 21:9 wide
];

/// A Year/Month/Day section slice in the virtualized timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineSection {
    pub section_index: u32,
    pub year: i16,
    pub month: u8,
    pub day: u8,
    pub first_item_index: u32,
    pub item_count: u32,
}

/// Paged timeline item metadata returned to the UI for visible/prefetch slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineItem {
    pub id: model::FileId,
    pub section_index: u32,
    pub filename: String,
    pub kind: model::MediaKind,
    pub width: u32,
    pub height: u32,
    pub year: i16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub is_favorite: bool,
    pub is_offline: bool,
    pub is_cloud_placeholder: bool,
    pub duration_ms: Option<u32>,
}

/// Tightly packed sRGB RGBA8 thumbnail pixel payload (`alpha = 255`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailPixels {
    pub item_id: model::FileId,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
}

/// Classification of a failed thumbnail request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailErrorKind {
    Cancelled,
    Poisoned,
    Unsupported,
    IoError,
}

/// Commands sent from the UI to the core worker pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreCommand {
    RequestThumbnails {
        generation: u64,
        tier: ThumbTier,
        target_px: u16,
        visible: Vec<model::FileId>,
        prefetch: Vec<model::FileId>,
    },
    CancelThumbnails {
        min_generation: u64,
    },
    /// Looks for new, changed and deleted files. Does nothing for a synthetic library.
    Rescan(ScanScope),
    /// Uses other folders from now on, and stops a scan of the previous ones.
    Configure(LibraryFolders),
    /// Changes favorites, albums or files. Answered with [`CoreEvent::EditFinished`].
    Edit(LibraryEdit),
    /// Shows changes that were made to the databases without a [`LibraryEdit`].
    Reload,
    /// Loads pictures that do not depend on what the timeline shows. They arrive with
    /// `generation`, which is [`COVER_GENERATION`] or [`STRIP_GENERATION`]. Their shorter
    /// side has `px` pixels.
    LoadPictures {
        items: Vec<model::FileId>,
        px: u16,
        generation: u64,
    },
    Shutdown,
}

/// Events emitted by the core worker pipeline back to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    /// [`CoreHandle::refresh`] has something new.
    LibraryChanged,
    /// Files read so far. `total` is 0 while the folders are still being listed.
    ScanProgress {
        done: usize,
        total: usize,
    },
    ScanFinished {
        /// Some folders could not be read, for example on a missing drive.
        incomplete: bool,
    },
    LibraryFailed,
    EditFinished(Box<EditReport>),
    ThumbnailReady(ThumbnailPixels),
    ThumbnailFailed {
        item_id: model::FileId,
        generation: u64,
        reason: ThumbnailErrorKind,
    },
}

/// Configuration for [`CoreHandle::start_synthetic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntheticConfig {
    pub item_count: usize,
    pub seed: u64,
    pub days_span: u32,
    pub simulated_decode_ms: u16,
    pub worker_threads: usize,
}

impl Default for SyntheticConfig {
    fn default() -> Self {
        Self {
            item_count: 100_000,
            seed: 0xA1B0_3E4D_5EED_0001,
            days_span: 1825,
            simulated_decode_ms: 0,
            worker_threads: 2,
        }
    }
}

/// Compact per-item metadata kept in RAM (~16 bytes/item, zero per-item heap allocation).
#[derive(Debug, Clone, Copy)]
struct SyntheticItemMeta {
    section_index: u32,
    duration_ms: u32,
    hour: u8,
    minute: u8,
    second: u8,
    aspect_idx: u8,
    /// Bits 0..=1: MediaKind (0=Image, 1=Video, 2=LivePhoto)
    /// Bit 2: is_favorite
    /// Bit 3: is_offline
    /// Bit 4: is_cloud_placeholder
    /// Bits 5..=6: image extension (0=jpg, 1=heic, 2=png, 3=webp)
    flags: u8,
}

impl SyntheticItemMeta {
    const KIND_MASK: u8 = 0b0000_0011;
    const KIND_IMAGE: u8 = 0;
    const KIND_VIDEO: u8 = 1;
    const KIND_LIVE_PHOTO: u8 = 2;
    const FLAG_FAVORITE: u8 = 1 << 2;
    const FLAG_OFFLINE: u8 = 1 << 3;
    const FLAG_CLOUD_PLACEHOLDER: u8 = 1 << 4;
    const EXT_SHIFT: u8 = 5;
    const EXT_MASK: u8 = 0b0000_0011;

    fn kind(self) -> model::MediaKind {
        match self.flags & Self::KIND_MASK {
            Self::KIND_VIDEO => model::MediaKind::Video,
            Self::KIND_LIVE_PHOTO => model::MediaKind::LivePhoto,
            _ => model::MediaKind::Image,
        }
    }

    fn is_favorite(self) -> bool {
        (self.flags & Self::FLAG_FAVORITE) != 0
    }

    fn is_offline(self) -> bool {
        (self.flags & Self::FLAG_OFFLINE) != 0
    }

    fn is_cloud_placeholder(self) -> bool {
        (self.flags & Self::FLAG_CLOUD_PLACEHOLDER) != 0
    }

    fn dimensions(self) -> (u32, u32) {
        ASPECT_PRESETS
            .get(usize::from(self.aspect_idx))
            .copied()
            .unwrap_or(ASPECT_PRESETS[0])
    }

    fn materialize(self, index: usize, section: &TimelineSection) -> TimelineItem {
        let kind = self.kind();
        let (width, height) = self.dimensions();
        let filename = format_filename(
            section.year,
            section.month,
            section.day,
            self.hour,
            self.minute,
            self.second,
            index,
            kind,
            (self.flags >> Self::EXT_SHIFT) & Self::EXT_MASK,
        );
        let duration_ms = if self.duration_ms > 0 {
            Some(self.duration_ms)
        } else {
            None
        };

        TimelineItem {
            id: model::FileId(index as i64),
            section_index: self.section_index,
            filename,
            kind,
            width,
            height,
            year: section.year,
            month: section.month,
            day: section.day,
            hour: self.hour,
            minute: self.minute,
            is_favorite: self.is_favorite(),
            is_offline: self.is_offline(),
            is_cloud_placeholder: self.is_cloud_placeholder(),
            duration_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThumbJob {
    item_id: model::FileId,
    generation: u64,
    target_px: u16,
}

struct QueueState {
    shutdown: bool,
    visible: VecDeque<ThumbJob>,
    prefetch: VecDeque<ThumbJob>,
}

/// Reads the pictures of a real library.
struct LibraryThumbs {
    packs: PackReader,
    decoders: DecoderRegistry,
}

/// What the published library consists of.
#[derive(Default)]
struct Visible {
    online: HashSet<model::VolumeId>,
    configured: HashSet<PathBuf>,
}

struct SharedState {
    thumbs: Option<LibraryThumbs>,
    /// The newest state of the library. Pictures always come from this one, whatever the
    /// interface shows, because items keep their ID.
    newest: Mutex<Arc<Snapshot>>,
    /// Held while a snapshot is loaded and published. Two threads do that, and the later
    /// snapshot must not contain the older data.
    visible: Mutex<Visible>,
    latest_generation: AtomicU64,
    stale_dropped_count: AtomicU64,
    shutdown_flag: AtomicBool,
    /// Ends the running scan early. Set along with `shutdown_flag`.
    interrupt: AtomicBool,
    simulated_decode_ms: u16,
    queue: Mutex<QueueState>,
    cv: Condvar,
}

impl SharedState {
    fn lock_queue(&self) -> std::sync::MutexGuard<'_, QueueState> {
        match self.queue.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn newest(&self) -> Arc<Snapshot> {
        Arc::clone(&self.newest.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Publishes the library as it is in the databases. Returns `false` if nothing changed.
    fn publish(
        &self,
        visible: &Visible,
        index: &IndexReader,
        library: &LibraryDb,
    ) -> Result<bool, DbError> {
        let snapshot = Snapshot::load(index, library, &visible.online, &visible.configured)?;
        let mut newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = **newest != snapshot;
        if changed {
            *newest = Arc::new(snapshot);
        }
        Ok(changed)
    }

    /// Like [`Self::publish`] with connections of its own.
    fn republish(&self, paths: &crate::EnginePaths) -> Result<bool, DbError> {
        let visible = self.visible.lock().unwrap_or_else(PoisonError::into_inner);
        let index = albumen_db::open_index_reader(&paths.index_db_path())?;
        let library = LibraryDb::open(&paths.library_db_path(), &paths.backups_dir())?;
        self.publish(&visible, &index, &library)
    }

    /// Delivers `event` unless the library is closing or `generation` is outdated.
    /// Returns `false` when nobody is listening any more.
    fn emit(&self, tx: &SyncSender<CoreEvent>, event: CoreEvent, generation: Option<u64>) -> bool {
        let mut event = event;
        loop {
            if self.shutdown_flag.load(Ordering::Acquire) {
                return false;
            }
            if generation.is_some_and(|generation| self.is_stale(generation)) {
                self.stale_dropped_count.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            match tx.try_send(event) {
                Ok(()) => return true,
                Err(TrySendError::Full(returned)) => {
                    event = returned;
                    thread::sleep(Duration::from_millis(SLEEP_SLICE_MS));
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }

    fn is_stale(&self, generation: u64) -> bool {
        generation < self.latest_generation.load(Ordering::Acquire)
    }

    fn prune_stale_locked(&self, queue: &mut QueueState, min_generation: u64) {
        let vis_before = queue.visible.len();
        queue.visible.retain(|job| job.generation >= min_generation);
        let pre_before = queue.prefetch.len();
        queue
            .prefetch
            .retain(|job| job.generation >= min_generation);
        let dropped = (vis_before - queue.visible.len()) + (pre_before - queue.prefetch.len());
        if dropped > 0 {
            self.stale_dropped_count
                .fetch_add(dropped as u64, Ordering::Relaxed);
        }
    }
}

/// What [`CoreHandle::refresh`] replaced.
#[derive(Debug)]
pub struct LibraryChange {
    before: Arc<Snapshot>,
    after: Arc<Snapshot>,
}

impl LibraryChange {
    /// Whether a picture of this item that was loaded before is outdated.
    pub fn changes_picture(&self, id: model::FileId) -> bool {
        self.before.thumb_source(id) != self.after.thumb_source(id)
    }
}

/// Handle to a timeline and the threads that fill it.
pub struct CoreHandle {
    sections: Vec<TimelineSection>,
    items: Vec<SyntheticItemMeta>,
    /// What the interface shows, until [`Self::refresh`].
    library: Option<View>,
    requests: Option<Sender<Request>>,
    edits: Option<Sender<EditJob>>,
    shared: Arc<SharedState>,
    workers: Vec<JoinHandle<()>>,
}

impl fmt::Debug for CoreHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreHandle")
            .field("item_count", &self.item_count())
            .field("section_count", &self.sections().len())
            .field("latest_generation", &self.latest_generation())
            .field("stale_dropped_count", &self.stale_dropped_count())
            .field("worker_count", &self.workers.len())
            .finish()
    }
}

impl CoreHandle {
    /// Generates a deterministic synthetic timeline and spawns bounded thumbnail workers.
    ///
    /// `config.item_count` must fit in `u32`; `config.worker_threads` is clamped to `1..=16`.
    pub fn start_synthetic(config: SyntheticConfig) -> (Self, Receiver<CoreEvent>) {
        Self::start(config, None)
    }

    /// Opens the library in the configured folders. Everything happens on other threads,
    /// which announce new photos with [`CoreEvent::LibraryChanged`].
    pub fn start_library(config: LibraryConfig) -> (Self, Receiver<CoreEvent>) {
        Self::start(
            SyntheticConfig {
                item_count: 0,
                simulated_decode_ms: 0,
                ..Default::default()
            },
            Some(config),
        )
    }

    fn start(
        config: SyntheticConfig,
        library: Option<LibraryConfig>,
    ) -> (Self, Receiver<CoreEvent>) {
        assert!(
            u32::try_from(config.item_count).is_ok(),
            "SyntheticConfig::item_count must fit in u32"
        );
        let (sections, items) = generate_timeline(config.item_count, config.seed, config.days_span);

        let shared = Arc::new(SharedState {
            thumbs: library.as_ref().map(|library| LibraryThumbs {
                packs: PackReader::new(library.paths.thumbs_dir(), ThumbTier::Grid),
                decoders: DecoderRegistry::default_registry(),
            }),
            newest: Mutex::default(),
            visible: Mutex::default(),
            latest_generation: AtomicU64::new(0),
            stale_dropped_count: AtomicU64::new(0),
            shutdown_flag: AtomicBool::new(false),
            interrupt: AtomicBool::new(false),
            simulated_decode_ms: config.simulated_decode_ms,
            queue: Mutex::new(QueueState {
                shutdown: false,
                visible: VecDeque::new(),
                prefetch: VecDeque::new(),
            }),
            cv: Condvar::new(),
        });

        let (tx, rx) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let worker_count = config.worker_threads.clamp(1, MAX_WORKER_THREADS);
        let mut workers = Vec::with_capacity(worker_count);
        for worker_idx in 0..worker_count {
            let shared_ref = Arc::clone(&shared);
            let tx_clone = tx.clone();
            let spawn_res = thread::Builder::new()
                .name(format!("albumen-thumb-{worker_idx}"))
                .spawn(move || worker_loop(shared_ref, tx_clone));
            if let Ok(handle) = spawn_res {
                workers.push(handle);
            }
        }
        assert!(
            !workers.is_empty(),
            "failed to spawn any thumbnail worker thread"
        );
        let shown = library.is_some().then(View::default);
        let edits = library.as_ref().map(|config| {
            let (edits, inbox) = mpsc::channel();
            let (paths, state, events) = (config.paths.clone(), Arc::clone(&shared), tx.clone());
            let spawned = thread::Builder::new()
                .name("albumen-edits".into())
                .spawn(move || edit::run(&paths, &state, &events, &inbox));
            workers.extend(spawned);
            edits
        });
        let requests = library.map(|config| {
            let (requests, inbox) = mpsc::channel();
            let service = Service {
                paths: config.paths,
                folders: config.folders,
                shared: Arc::clone(&shared),
                events: tx.clone(),
                requests: requests.clone(),
            };
            match thread::Builder::new()
                .name("albumen-library".into())
                .spawn(move || service.run(&inbox))
            {
                Ok(worker) => workers.push(worker),
                Err(_) => {
                    let _ = tx.try_send(CoreEvent::LibraryFailed);
                }
            }
            requests
        });
        drop(tx);

        let handle = Self {
            sections,
            items,
            library: shown,
            requests,
            edits,
            shared,
            workers,
        };
        (handle, rx)
    }

    /// Shows the newest state of the library. Returns `None` if it is already shown.
    /// Indexes of items may change, their IDs do not.
    pub fn refresh(&mut self) -> Option<LibraryChange> {
        let after = self.shared.newest();
        let shown = self.library.as_mut()?;
        if Arc::ptr_eq(&shown.snapshot, &after) {
            return None;
        }
        let collection = std::mem::take(&mut shown.collection);
        let before = Arc::clone(&shown.snapshot);
        *shown = View::new(Arc::clone(&after), collection);
        Some(LibraryChange { before, after })
    }

    /// Shows another part of the library. Returns `false` if it is already shown.
    pub fn open(&mut self, collection: Collection) -> bool {
        let Some(shown) = &mut self.library else {
            return false;
        };
        if shown.collection == collection {
            return false;
        }
        *shown = View::new(Arc::clone(&shown.snapshot), collection);
        true
    }

    /// The part of the library that is shown.
    pub fn collection(&self) -> &Collection {
        self.library
            .as_ref()
            .map_or(&Collection::All, |library| &library.collection)
    }

    /// The albums of the library, in the order in which they were created.
    pub fn albums(&self) -> Vec<AlbumSummary> {
        self.snapshot().map_or_else(Vec::new, Snapshot::albums)
    }

    /// Number of favorites and the newest one.
    pub fn favorites(&self) -> (usize, Option<model::FileId>) {
        self.snapshot().map_or((0, None), Snapshot::favorites)
    }

    /// The configured folders.
    pub fn root_folders(&self) -> Vec<FolderSummary> {
        self.snapshot()
            .map_or_else(Vec::new, Snapshot::root_folders)
    }

    /// Folders directly below `dir` that contain photos.
    pub fn subfolders(&self, root: model::VolumeId, dir: &str) -> Vec<FolderSummary> {
        self.snapshot()
            .map_or_else(Vec::new, |library| library.subfolders(root, dir))
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        Some(&*self.library.as_ref()?.snapshot)
    }

    /// Total number of items in the current timeline.
    pub fn item_count(&self) -> usize {
        self.library.as_ref().map_or(self.items.len(), View::len)
    }

    /// All Year/Month/Day sections ordered newest-first.
    pub fn sections(&self) -> &[TimelineSection] {
        self.library.as_ref().map_or(&self.sections, View::sections)
    }

    /// Position of an item in the timeline that is shown.
    pub fn index_of(&self, id: model::FileId) -> Option<usize> {
        match &self.library {
            Some(library) => library.index_of(id),
            None => usize::try_from(id.0)
                .ok()
                .filter(|&index| index < self.items.len()),
        }
    }

    /// Returns a paged slice of timeline items starting at `start_index`.
    pub fn query_items(&self, start_index: usize, count: usize) -> Vec<TimelineItem> {
        if self.library.is_some() {
            let end = start_index.saturating_add(count).min(self.item_count());
            return (start_index..end)
                .filter_map(|index| self.item_by_index(index))
                .collect();
        }
        if start_index >= self.items.len() || count == 0 {
            return Vec::new();
        }
        let end = start_index.saturating_add(count).min(self.items.len());
        let mut out = Vec::with_capacity(end - start_index);
        for (offset, meta) in self.items[start_index..end].iter().enumerate() {
            let idx = start_index + offset;
            if let Some(section) = self.sections.get(meta.section_index as usize) {
                out.push(meta.materialize(idx, section));
            }
        }
        out
    }

    /// Returns only the [`model::FileId`]s for a slice without formatting filenames.
    pub fn query_item_ids(&self, start_index: usize, count: usize) -> Vec<model::FileId> {
        if let Some(library) = &self.library {
            let end = start_index.saturating_add(count).min(library.len());
            return (start_index..end)
                .filter_map(|index| library.snapshot.id(library.row(index)?))
                .collect();
        }
        if start_index >= self.items.len() || count == 0 {
            return Vec::new();
        }
        let end = start_index.saturating_add(count).min(self.items.len());
        (start_index..end)
            .map(|idx| model::FileId(idx as i64))
            .collect()
    }

    /// Returns the timeline item at `index`, if in bounds.
    pub fn item_by_index(&self, index: usize) -> Option<TimelineItem> {
        if let Some(library) = &self.library {
            let row = library.row(index)?;
            return library.snapshot.item(row, library.section_of(index));
        }
        let meta = self.items.get(index)?;
        let section = self.sections.get(meta.section_index as usize)?;
        Some(meta.materialize(index, section))
    }

    /// Only local items from the current scan can be opened by the viewer.
    pub fn local_path(&self, index: usize) -> Option<std::path::PathBuf> {
        let library = self.library.as_ref()?;
        library.snapshot.local_path(library.row(index)?)
    }

    /// `false` for a synthetic timeline.
    pub fn is_library(&self) -> bool {
        self.library.is_some()
    }

    /// Enqueues a command, synchronously advancing `latest_generation` on the caller thread
    /// before queuing so workers drop stale work immediately.
    pub fn send(&self, cmd: CoreCommand) {
        match cmd {
            CoreCommand::RequestThumbnails {
                generation,
                tier: _,
                target_px,
                visible,
                prefetch,
            } => {
                // Advance generation synchronously before locking or queuing.
                let prev = self
                    .shared
                    .latest_generation
                    .fetch_max(generation, Ordering::AcqRel);
                let active_latest = prev.max(generation);
                if generation < active_latest {
                    let dropped = visible.len().saturating_add(prefetch.len()) as u64;
                    if dropped > 0 {
                        self.shared
                            .stale_dropped_count
                            .fetch_add(dropped, Ordering::Relaxed);
                    }
                    return;
                }

                let clamped_px = target_px.clamp(MIN_TARGET_PX, MAX_TARGET_PX);
                let mut queue = self.shared.lock_queue();
                if queue.shutdown {
                    return;
                }
                self.shared.prune_stale_locked(&mut queue, active_latest);

                // Deduplicate preserving first-seen order, then push reversed so
                // LIFO `pop_back` serves the first visible item first.
                let mut dedup_visible = Vec::with_capacity(visible.len());
                for item_id in visible {
                    if !dedup_visible.contains(&item_id) {
                        dedup_visible.push(item_id);
                    }
                }
                for item_id in dedup_visible.into_iter().rev() {
                    let job = ThumbJob {
                        item_id,
                        generation,
                        target_px: clamped_px,
                    };
                    if !queue.visible.contains(&job) {
                        queue.visible.push_back(job);
                    }
                }
                while queue.visible.len() > MAX_VISIBLE_QUEUE {
                    queue.visible.pop_front();
                    self.shared
                        .stale_dropped_count
                        .fetch_add(1, Ordering::Relaxed);
                }
                for item_id in prefetch {
                    let job = ThumbJob {
                        item_id,
                        generation,
                        target_px: clamped_px,
                    };
                    if !queue.prefetch.contains(&job) && !queue.visible.contains(&job) {
                        queue.prefetch.push_back(job);
                    }
                }
                while queue.prefetch.len() > MAX_PREFETCH_QUEUE {
                    queue.prefetch.pop_front();
                    self.shared
                        .stale_dropped_count
                        .fetch_add(1, Ordering::Relaxed);
                }
                self.shared.cv.notify_all();
            }
            CoreCommand::CancelThumbnails { min_generation } => {
                let prev = self
                    .shared
                    .latest_generation
                    .fetch_max(min_generation, Ordering::AcqRel);
                let active_latest = prev.max(min_generation);
                let mut queue = self.shared.lock_queue();
                self.shared.prune_stale_locked(&mut queue, active_latest);
            }
            CoreCommand::Rescan(scope) => {
                if let Some(requests) = &self.requests {
                    let _ = requests.send(Request::Scan(scope));
                }
            }
            CoreCommand::Configure(folders) => {
                if let Some(requests) = &self.requests {
                    self.shared.interrupt.store(true, Ordering::Release);
                    let _ = requests.send(Request::Configure(folders));
                }
            }
            CoreCommand::Edit(edit) => {
                if let Some(edits) = &self.edits {
                    let _ = edits.send(EditJob::Apply(edit));
                }
            }
            CoreCommand::Reload => {
                if let Some(edits) = &self.edits {
                    let _ = edits.send(EditJob::Reload);
                }
            }
            CoreCommand::LoadPictures {
                items,
                px,
                generation,
            } => {
                let target_px = px.clamp(MIN_TARGET_PX, MAX_TARGET_PX);
                let mut queue = self.shared.lock_queue();
                for item_id in items {
                    let job = ThumbJob {
                        item_id,
                        generation,
                        target_px,
                    };
                    if !queue.shutdown && !queue.prefetch.contains(&job) {
                        queue.prefetch.push_back(job);
                    }
                }
                self.shared.cv.notify_all();
            }
            CoreCommand::Shutdown => {
                self.signal_shutdown();
            }
        }
    }

    /// Returns the highest viewport generation accepted so far.
    pub fn latest_generation(&self) -> u64 {
        self.shared.latest_generation.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of thumbnail jobs dropped as stale.
    pub fn stale_dropped_count(&self) -> u64 {
        self.shared.stale_dropped_count.load(Ordering::Relaxed)
    }

    /// Signals all workers to stop and joins them cleanly.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn signal_shutdown(&self) {
        self.shared.shutdown_flag.store(true, Ordering::Release);
        self.shared.interrupt.store(true, Ordering::Release);
        if let Some(requests) = &self.requests {
            let _ = requests.send(Request::Stop);
        }
        if let Some(edits) = &self.edits {
            let _ = edits.send(EditJob::Stop);
        }
        let mut queue = self.shared.lock_queue();
        queue.shutdown = true;
        queue.visible.clear();
        queue.prefetch.clear();
        self.shared.cv.notify_all();
    }

    fn stop_and_join(&mut self) {
        self.signal_shutdown();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn worker_loop(shared: Arc<SharedState>, tx: SyncSender<CoreEvent>) {
    loop {
        let job = {
            let mut queue = shared.lock_queue();
            loop {
                if queue.shutdown {
                    return;
                }
                // LIFO for `Visible` so newest viewport requests win immediately (ADR 0012).
                if let Some(job) = queue.visible.pop_back() {
                    break job;
                }
                if let Some(job) = queue.prefetch.pop_front() {
                    break job;
                }
                queue = match shared.cv.wait(queue) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        };

        if shared.is_stale(job.generation) {
            shared.stale_dropped_count.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        if shared.simulated_decode_ms > 0 {
            let mut remaining = u64::from(shared.simulated_decode_ms);
            let mut aborted = false;
            while remaining > 0 {
                let slice = remaining.min(SLEEP_SLICE_MS);
                thread::sleep(Duration::from_millis(slice));
                remaining -= slice;
                if shared.shutdown_flag.load(Ordering::Acquire) {
                    return;
                }
                if shared.is_stale(job.generation) {
                    shared.stale_dropped_count.fetch_add(1, Ordering::Relaxed);
                    aborted = true;
                    break;
                }
            }
            if aborted {
                continue;
            }
        }

        if shared.shutdown_flag.load(Ordering::Acquire) {
            return;
        }
        if shared.is_stale(job.generation) {
            shared.stale_dropped_count.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let event = if let Some(thumbs) = &shared.thumbs {
            thumbs.load(&shared.newest(), job).map_or(
                CoreEvent::ThumbnailFailed {
                    item_id: job.item_id,
                    generation: job.generation,
                    reason: ThumbnailErrorKind::IoError,
                },
                CoreEvent::ThumbnailReady,
            )
        } else {
            CoreEvent::ThumbnailReady(generate_synthetic_thumbnail(
                job.item_id,
                job.target_px,
                job.generation,
            ))
        };

        if shared.shutdown_flag.load(Ordering::Acquire) {
            return;
        }
        if shared.is_stale(job.generation) {
            shared.stale_dropped_count.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        if !shared.emit(&tx, event, Some(job.generation)) {
            return;
        }
    }
}

impl LibraryThumbs {
    fn load(&self, library: &Snapshot, job: ThumbJob) -> Option<ThumbnailPixels> {
        let edge = u32::from(job.target_px);
        let sharper = || {
            if edge <= ThumbTier::GRID_SHORT_EDGE {
                return None;
            }
            self.decode_original(library.quick_source(job.item_id)?, edge)
        };
        let (width, height, rgba) = match sharper() {
            Some(image) => image,
            None => self.stored(library, job.item_id)?,
        };
        // Exactly as large as it is drawn, so the renderer does not have to scale it.
        let target = albumen_thumb::cover_size(width, height, edge);
        let rgba8 = if target == (width, height) {
            rgba
        } else {
            albumen_thumb::downscale_rgba((width, height), &rgba, target).ok()?
        };
        Some(ThumbnailPixels {
            item_id: job.item_id,
            generation: job.generation,
            width: target.0,
            height: target.1,
            rgba8,
        })
    }

    fn stored(&self, library: &Snapshot, id: model::FileId) -> Option<(u32, u32, Vec<u8>)> {
        match library.thumb_source(id)? {
            ThumbSource::System(path) => {
                let edge = ThumbTier::GRID_SHORT_EDGE;
                match crate::cloud::fetch_cached_cloud_thumbnail(&path, edge) {
                    crate::cloud::CloudThumbOutcome::Cached {
                        width,
                        height,
                        rgba8,
                    } => Some((width, height, rgba8)),
                    _ => None,
                }
            }
            ThumbSource::Pack(location) => {
                let bytes = self.packs.read(location).ok()?;
                let request =
                    DecodeRequest::from_bytes(bytes, model::ImageFormat::Jpeg, MAX_STORED_PIXELS);
                let image = self.decoders.decode(&request).ok()?;
                Some((image.width, image.height, image.rgba))
            }
        }
    }

    /// Tiles larger than a stored thumbnail are made from the photo itself.
    fn decode_original(
        &self,
        (path, format): (PathBuf, model::ImageFormat),
        edge: u32,
    ) -> Option<(u32, u32, Vec<u8>)> {
        let bytes = read_local_file(&path, MAX_ORIGINAL_BYTES).ok()??;
        let mut request = DecodeRequest::from_bytes(bytes, format, MAX_ORIGINAL_PIXELS);
        request.short_edge = Some(edge);
        let image = self.decoders.decode(&request).ok()?;
        albumen_thumb::upright_cover(image, edge).ok()
    }
}

/// Generates deterministic, non-solid sRGB RGBA8 thumbnail pixels for `item_id`.
///
/// Draws a smooth diagonal gradient combined with a geometric stripe pattern and a
/// 1-pixel frame border so GPU upload and scaling costs mirror real imagery.
pub fn generate_synthetic_thumbnail(
    item_id: model::FileId,
    target_px: u16,
    generation: u64,
) -> ThumbnailPixels {
    let size = u32::from(target_px.clamp(MIN_TARGET_PX, MAX_TARGET_PX));
    let side = size as usize;
    let mut rng = SplitMix64::new((item_id.0 as u64) ^ 0x517C_C1B7_2722_0A95);

    let r0 = 36u8.wrapping_add((rng.next_u64() % 180) as u8);
    let g0 = 36u8.wrapping_add((rng.next_u64() % 180) as u8);
    let b0 = 36u8.wrapping_add((rng.next_u64() % 180) as u8);
    let r1 = 28u8.wrapping_add((rng.next_u64() % 200) as u8);
    let g1 = 28u8.wrapping_add((rng.next_u64() % 200) as u8);
    let b1 = 28u8.wrapping_add((rng.next_u64() % 200) as u8);
    let stripe_period = 12 + (rng.next_u64() as usize % 20);
    let stripe_width = (stripe_period / 3).max(2);
    let stripe_shift = rng.next_u64() as usize % stripe_period;
    let flip_diag = (rng.next_u64() & 1) == 1;
    let border_bright = (rng.next_u64() & 1) == 1;

    let max_coord = side.saturating_sub(1).max(1);
    let max_sum = max_coord * 2;
    let mut rgba8 = vec![0u8; side * side * 4];

    for y in 0..side {
        let row_offset = y * side * 4;
        let is_y_border = side >= 2 && (y == 0 || y == side - 1);
        for x in 0..side {
            let px = row_offset + x * 4;
            let is_border = is_y_border || (side >= 2 && (x == 0 || x == side - 1));
            if is_border {
                let b_val = if border_bright { 225u8 } else { 24u8 };
                rgba8[px] = lerp_u8(r0, b_val, 1, 2);
                rgba8[px + 1] = lerp_u8(g0, b_val, 1, 2);
                rgba8[px + 2] = lerp_u8(b0, b_val, 1, 2);
                rgba8[px + 3] = 255;
                continue;
            }

            let grad_x = if flip_diag { max_coord - x } else { x };
            let t = grad_x + y;
            let mut r = lerp_u8(r0, r1, t, max_sum);
            let mut g = lerp_u8(g0, g1, t, max_sum);
            let mut b = lerp_u8(b0, b1, t, max_sum);

            let diag_coord = (grad_x + (y / 2) + stripe_shift) % stripe_period;
            if diag_coord < stripe_width {
                r = r.saturating_add(26);
                g = g.saturating_add(22);
                b = b.saturating_sub(18);
            }

            rgba8[px] = r;
            rgba8[px + 1] = g;
            rgba8[px + 2] = b;
            rgba8[px + 3] = 255;
        }
    }

    ThumbnailPixels {
        item_id,
        generation,
        width: size,
        height: size,
        rgba8,
    }
}

fn lerp_u8(a: u8, b: u8, num: usize, den: usize) -> u8 {
    let a = i64::from(a);
    let b = i64::from(b);
    let val = a + ((b - a) * (num as i64)) / (den as i64);
    val.clamp(0, 255) as u8
}

fn generate_timeline(
    item_count: usize,
    seed: u64,
    days_span: u32,
) -> (Vec<TimelineSection>, Vec<SyntheticItemMeta>) {
    if item_count == 0 {
        return (Vec::new(), Vec::new());
    }

    let mut rng = SplitMix64::new(seed);
    let span = days_span.max(1) as usize;
    let day_counts = distribute_bursty_days(item_count, span, &mut rng);

    let mut sections = Vec::new();
    let mut items = Vec::with_capacity(item_count);

    for (day_offset, count) in day_counts.into_iter().enumerate() {
        if count == 0 {
            continue;
        }
        let section_index = sections.len() as u32;
        let first_item_index = items.len() as u32;
        let (year, month, day) = civil_from_days(ANCHOR_DAY_INDEX - (day_offset as i64));

        sections.push(TimelineSection {
            section_index,
            year,
            month,
            day,
            first_item_index,
            item_count: count as u32,
        });

        for slot in 0..count {
            // Descending clock times inside each day so newest items sit first.
            let minute_of_day = ((count - 1 - slot) * 1440) / count;
            let hour = (minute_of_day / 60).min(23) as u8;
            let minute = (minute_of_day % 60) as u8;
            let second = (rng.next_u64() % 60) as u8;

            let kind_roll = rng.next_u64() % 100;
            let (kind_bits, duration_ms, aspect_idx) = if kind_roll < 3 {
                // ~3% Video
                let dur = 2_000u32 + (rng.next_u64() % 298_001) as u32;
                let aspect = if rng.next_u64().is_multiple_of(4) {
                    5
                } else {
                    4
                };
                (SyntheticItemMeta::KIND_VIDEO, dur, aspect)
            } else if kind_roll < 7 {
                // ~4% LivePhoto
                let aspect = (rng.next_u64() % 2) as u8;
                (SyntheticItemMeta::KIND_LIVE_PHOTO, 0, aspect)
            } else {
                // ~93% Image
                let aspect = pick_image_aspect(rng.next_u64() % 100);
                (SyntheticItemMeta::KIND_IMAGE, 0, aspect)
            };

            let mut flags = kind_bits;
            if (rng.next_u64() % 100) < 5 {
                flags |= SyntheticItemMeta::FLAG_FAVORITE;
            }
            let avail_roll = rng.next_u64() % 100;
            if avail_roll < 2 {
                flags |= SyntheticItemMeta::FLAG_OFFLINE;
            } else if avail_roll < 3 {
                flags |= SyntheticItemMeta::FLAG_CLOUD_PLACEHOLDER;
            }
            let ext_bits = match rng.next_u64() % 100 {
                0..=64 => 0u8,  // jpg
                65..=84 => 1u8, // heic
                85..=94 => 2u8, // png
                _ => 3u8,       // webp
            };
            flags |= ext_bits << SyntheticItemMeta::EXT_SHIFT;

            items.push(SyntheticItemMeta {
                section_index,
                duration_ms,
                hour,
                minute,
                second,
                aspect_idx,
                flags,
            });
        }
    }

    (sections, items)
}

fn distribute_bursty_days(item_count: usize, span: usize, rng: &mut SplitMix64) -> Vec<usize> {
    let mut weights = Vec::with_capacity(span);
    let mut total_weight: u128 = 0;

    for _ in 0..span {
        let roll = rng.next_u64() % 100;
        let w = match roll {
            0..=29 => 0u64,                        // 30% quiet days
            30..=77 => 1 + (rng.next_u64() % 30),  // 48% regular days
            78..=92 => 31 + (rng.next_u64() % 60), // 15% busy/weekend days
            _ => 100 + (rng.next_u64() % 151),     // 7% trip/event spikes
        };
        total_weight += u128::from(w);
        weights.push(w);
    }

    let mut counts = vec![0usize; span];
    if total_weight == 0 {
        counts[0] = item_count;
        return counts;
    }

    let total_items = item_count as u128;
    let mut assigned = 0usize;
    let mut remainders = Vec::with_capacity(span);

    for (day_idx, &w) in weights.iter().enumerate() {
        let num = u128::from(w) * total_items;
        let base = (num / total_weight) as usize;
        let rem = num % total_weight;
        counts[day_idx] = base;
        assigned += base;
        if w > 0 {
            remainders.push((rem, day_idx));
        }
    }

    let leftover = item_count - assigned;
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for &(_, day_idx) in remainders.iter().take(leftover) {
        counts[day_idx] += 1;
    }

    counts
}

fn pick_image_aspect(roll: u64) -> u8 {
    match roll {
        0..=33 => 0,  // 4:3
        34..=59 => 1, // 3:4
        60..=73 => 2, // 3:2
        74..=83 => 3, // 2:3
        84..=89 => 4, // 16:9
        90..=93 => 5, // 9:16
        94..=97 => 6, // 1:1
        _ => 7,       // 21:9
    }
}

#[allow(clippy::too_many_arguments)]
fn format_filename(
    year: i16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    index: usize,
    kind: model::MediaKind,
    ext_code: u8,
) -> String {
    let seq = index % 10_000;
    match kind {
        model::MediaKind::Video => {
            format!("VID_{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}_{seq:04}.mp4")
        }
        model::MediaKind::LivePhoto => {
            format!(
                "IMG_{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}_{seq:04}_LIVE.heic"
            )
        }
        model::MediaKind::Image => {
            let ext = match ext_code {
                1 => "heic",
                2 => "png",
                3 => "webp",
                _ => "jpg",
            };
            format!(
                "IMG_{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}_{seq:04}.{ext}"
            )
        }
    }
}

/// Deterministic `SplitMix64` PRNG.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Howard Hinnant's proleptic Gregorian days-since-1970-01-01 calculation.
const fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Inverse of [`days_from_civil`], returning `(year, month, day)`.
fn civil_from_days(z: i64) -> (i16, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y as i16, m as u8, d as u8)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn civil_date_round_trip_handles_leap_year() {
        let dates = [
            (2026, 12, 27),
            (2024, 2, 29),
            (2024, 3, 1),
            (2020, 2, 29),
            (2000, 2, 29),
            (1970, 1, 1),
        ];
        for (y, m, d) in dates {
            let days = days_from_civil(i32::from(y), u32::from(m), u32::from(d));
            assert_eq!(civil_from_days(days), (y, m, d));
        }
    }

    #[test]
    fn hundred_k_generation_is_deterministic_and_sums_exact() {
        let cfg = SyntheticConfig {
            worker_threads: 1,
            ..SyntheticConfig::default()
        };
        let (h1, _rx1) = CoreHandle::start_synthetic(cfg);
        let (h2, _rx2) = CoreHandle::start_synthetic(cfg);

        assert_eq!(h1.item_count(), 100_000);
        assert_eq!(h1.sections(), h2.sections());

        let sum: u64 = h1.sections().iter().map(|s| u64::from(s.item_count)).sum();
        assert_eq!(sum, 100_000);

        let mut expected_first = 0u32;
        for (idx, sec) in h1.sections().iter().enumerate() {
            assert_eq!(sec.section_index, idx as u32);
            assert_eq!(sec.first_item_index, expected_first);
            assert!(sec.item_count > 0);
            assert!((1..=12).contains(&sec.month));
            assert!((1..=31).contains(&sec.day));
            expected_first += sec.item_count;
        }
        assert_eq!(expected_first, 100_000);

        // Verify exact determinism across sampled pages and approximate distribution rates.
        assert_eq!(h1.query_items(0, 64), h2.query_items(0, 64));
        assert_eq!(h1.query_items(50_000, 64), h2.query_items(50_000, 64));
        assert_eq!(h1.query_items(99_950, 64), h2.query_items(99_950, 64));

        let all = h1.query_items(0, h1.item_count());
        let videos = all
            .iter()
            .filter(|i| i.kind == model::MediaKind::Video)
            .count();
        let live = all
            .iter()
            .filter(|i| i.kind == model::MediaKind::LivePhoto)
            .count();
        let favs = all.iter().filter(|i| i.is_favorite).count();
        let offline = all.iter().filter(|i| i.is_offline).count();
        let cloud = all.iter().filter(|i| i.is_cloud_placeholder).count();

        assert!((2_500..=3_500).contains(&videos), "videos={videos}");
        assert!((3_500..=4_500).contains(&live), "live={live}");
        assert!((4_500..=5_500).contains(&favs), "favs={favs}");
        assert!((1_600..=2_400).contains(&offline), "offline={offline}");
        assert!((700..=1_300).contains(&cloud), "cloud={cloud}");

        h1.shutdown();
        h2.shutdown();
    }

    #[test]
    fn query_items_paging_bounds_and_file_id_uniqueness() {
        let cfg = SyntheticConfig {
            item_count: 100_000,
            worker_threads: 1,
            ..SyntheticConfig::default()
        };
        let (handle, _rx) = CoreHandle::start_synthetic(cfg);

        assert!(handle.query_items(100_000, 10).is_empty());
        assert!(handle.query_items(150_000, 10).is_empty());
        assert!(handle.query_items(0, 0).is_empty());
        assert!(handle.item_by_index(100_000).is_none());

        let tail = handle.query_items(99_995, 20);
        assert_eq!(tail.len(), 5);
        assert_eq!(Some(tail[0].clone()), handle.item_by_index(99_995));
        assert_eq!(Some(tail[4].clone()), handle.item_by_index(99_999));

        let mut seen = HashSet::with_capacity(handle.item_count());
        let mut cursor = 0usize;
        while cursor < handle.item_count() {
            let page = handle.query_items(cursor, 250);
            assert!(!page.is_empty());
            for item in page {
                assert!(seen.insert(item.id), "duplicate FileId {:?}", item.id);
                let sec = &handle.sections()[item.section_index as usize];
                assert_eq!(
                    (item.year, item.month, item.day),
                    (sec.year, sec.month, sec.day)
                );
            }
            cursor += 250;
        }
        assert_eq!(seen.len(), 100_000);

        handle.shutdown();
    }

    #[test]
    fn empty_timeline_is_safe() {
        let cfg = SyntheticConfig {
            item_count: 0,
            days_span: 0,
            worker_threads: 0,
            ..SyntheticConfig::default()
        };
        let (handle, _rx) = CoreHandle::start_synthetic(cfg);
        assert_eq!(handle.item_count(), 0);
        assert!(handle.sections().is_empty());
        assert!(handle.query_items(0, 10).is_empty());
        assert!(handle.item_by_index(0).is_none());
        handle.shutdown();
    }

    #[test]
    fn generation_bump_is_synchronous_and_drops_stale_work() {
        let cfg = SyntheticConfig {
            item_count: 100,
            simulated_decode_ms: 40,
            worker_threads: 2,
            ..SyntheticConfig::default()
        };
        let (handle, rx) = CoreHandle::start_synthetic(cfg);

        // Queue a large stale generation (gen 1).
        let stale_ids: Vec<model::FileId> = (0..20).map(model::FileId).collect();
        handle.send(CoreCommand::RequestThumbnails {
            generation: 1,
            tier: ThumbTier::Grid,
            target_px: 32,
            visible: stale_ids,
            prefetch: Vec::new(),
        });
        assert_eq!(handle.latest_generation(), 1);

        // Immediately supersede with gen 2 before workers finish gen 1.
        let fresh_ids = vec![model::FileId(50), model::FileId(51)];
        handle.send(CoreCommand::RequestThumbnails {
            generation: 2,
            tier: ThumbTier::Grid,
            target_px: 32,
            visible: fresh_ids.clone(),
            prefetch: Vec::new(),
        });
        // Synchronous advance on caller thread.
        assert_eq!(handle.latest_generation(), 2);

        // Send an already-stale gen 1 command; must drop immediately without lowering latest.
        handle.send(CoreCommand::RequestThumbnails {
            generation: 1,
            tier: ThumbTier::Grid,
            target_px: 32,
            visible: vec![model::FileId(99)],
            prefetch: Vec::new(),
        });
        assert_eq!(handle.latest_generation(), 2);

        let mut received_fresh = Vec::new();
        while received_fresh.len() < fresh_ids.len() {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(CoreEvent::ThumbnailReady(px)) => {
                    assert_eq!(
                        px.generation, 2,
                        "received stale generation {}",
                        px.generation
                    );
                    received_fresh.push(px.item_id);
                }
                Ok(CoreEvent::ThumbnailFailed { .. }) => {}
                Ok(_) => {
                    panic!("unexpected library event")
                }
                Err(err) => panic!("timed out waiting for fresh thumbnails: {err}"),
            }
        }
        received_fresh.sort();
        assert_eq!(received_fresh, fresh_ids);
        assert!(
            handle.stale_dropped_count() >= 19,
            "expected stale drops, got {}",
            handle.stale_dropped_count()
        );

        // CancelThumbnails advances min_generation synchronously.
        handle.send(CoreCommand::CancelThumbnails { min_generation: 5 });
        assert_eq!(handle.latest_generation(), 5);

        handle.shutdown();
    }

    #[test]
    fn procedural_thumbnail_has_exact_size_and_is_non_solid() {
        let target_px = 64u16;
        let a = generate_synthetic_thumbnail(model::FileId(0), target_px, 7);
        let a_repeat = generate_synthetic_thumbnail(model::FileId(0), target_px, 7);
        let b = generate_synthetic_thumbnail(model::FileId(1), target_px, 7);

        let expected_len = usize::from(target_px) * usize::from(target_px) * 4;
        assert_eq!(a.width, u32::from(target_px));
        assert_eq!(a.height, u32::from(target_px));
        assert_eq!(a.generation, 7);
        assert_eq!(a.rgba8.len(), expected_len);
        assert_eq!(a.rgba8, a_repeat.rgba8);
        assert_ne!(a.rgba8, b.rgba8);

        let mut unique_rgb = HashSet::new();
        let (chunks, rem) = a.rgba8.as_chunks::<4>();
        assert!(rem.is_empty());
        for chunk in chunks {
            assert_eq!(chunk[3], 255);
            unique_rgb.insert((chunk[0], chunk[1], chunk[2]));
        }
        assert!(
            unique_rgb.len() > 20,
            "thumbnail should be non-solid, got {} unique colors",
            unique_rgb.len()
        );
    }

    #[test]
    fn query_item_ids_matches_query_items_and_visible_lane_is_lifo() {
        let cfg = SyntheticConfig {
            item_count: 100,
            simulated_decode_ms: 0,
            worker_threads: 1,
            ..SyntheticConfig::default()
        };
        let (handle, rx) = CoreHandle::start_synthetic(cfg);
        let items = handle.query_items(10, 12);
        let ids = handle.query_item_ids(10, 12);
        assert_eq!(ids, items.iter().map(|i| i.id).collect::<Vec<_>>());
        assert!(handle.query_item_ids(100, 5).is_empty());
        assert!(handle.query_item_ids(0, 0).is_empty());

        // Deduplicated visible request with LIFO pop order returns [1, 2, 3] first-to-last.
        handle.send(CoreCommand::RequestThumbnails {
            generation: 1,
            tier: ThumbTier::Grid,
            target_px: 16,
            visible: vec![
                model::FileId(1),
                model::FileId(2),
                model::FileId(1),
                model::FileId(3),
            ],
            prefetch: vec![model::FileId(2)], // duplicate of visible; skipped
        });

        let mut received = Vec::new();
        while let Ok(CoreEvent::ThumbnailReady(px)) = rx.recv_timeout(Duration::from_millis(200)) {
            received.push(px.item_id);
            if received.len() == 3 {
                break;
            }
        }
        assert_eq!(
            received,
            vec![model::FileId(1), model::FileId(2), model::FileId(3)]
        );
        handle.shutdown();
    }
}
