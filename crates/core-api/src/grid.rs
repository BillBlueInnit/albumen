//! Indexed timeline and synthetic benchmark sharing bounded thumbnail workers.
//!
//! All public types are concrete, non-generic, `Debug`, and free of UI/OS/async types.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use albumen_db::{DbError, IndexReader, LibraryDb};
use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_model::{self as model, ThumbTier};
use albumen_scan::read_local_file;
use albumen_thumb::PackReader;

#[cfg(test)]
mod closing_audit_tests;
mod edit;
mod files;
mod service;
#[cfg(test)]
pub(crate) mod service_tests;
mod snapshot;
#[cfg(test)]
pub(crate) mod test_files;
mod view;

use edit::EditJob;
pub use edit::{EditError, EditOutcome, EditReport, LibraryEdit};
pub use files::FolderFiles;
pub use service::{LibraryConfig, LibraryFolders};
use service::{Request, Service};
use snapshot::{Snapshot, ThumbSource};
use view::View;
pub use view::{AlbumSummary, Collection, FolderSummary};

use crate::closing::Unwritten;
use crate::engine::ScanScope;

/// Anchor civil date (`2026-12-27`) for synthetic newest-first timelines.
const ANCHOR_DAY_INDEX: i64 = days_from_civil(2026, 12, 27);
const MIN_TARGET_PX: u16 = 1;
const MAX_TARGET_PX: u16 = 2048;
const MAX_WORKER_THREADS: usize = 16;
// Extra threads only drain visible grid tiles. Keep the original limit on
// full-size decodes, shell previews and videos opened from a folder.
const GENERAL_WORKERS: usize = 2;
const MAX_GRID_WORKERS: usize = 6;
const RELEASE_AFTER: Duration = Duration::from_secs(1);
const SLEEP_SLICE_MS: u64 = 2;
const EVENT_CHANNEL_CAPACITY: usize = 32;
const MAX_VISIBLE_QUEUE: usize = 512;
const MAX_PREFETCH_QUEUE: usize = 512;

/// Marks pictures that stay wanted when the timeline moves on.
pub const COVER_GENERATION: u64 = u64::MAX;
/// Marks the small pictures below an open photo. More urgent than the timeline behind it.
pub const STRIP_GENERATION: u64 = u64::MAX - 1;
/// Marks the stand-ins for photos that pass by in the viewer. Nothing is more urgent.
pub const PREVIEW_GENERATION: u64 = u64::MAX - 2;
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
    /// Files that pictures can be asked for although they are not in the library.
    UseFiles(Arc<FolderFiles>),
    /// Loads pictures that do not depend on what the timeline shows. They arrive with
    /// `generation`, which is [`COVER_GENERATION`] or [`STRIP_GENERATION`]. Their shorter
    /// side has `px` pixels.
    LoadPictures {
        items: Vec<model::FileId>,
        px: u16,
        generation: u64,
    },
    /// Like `LoadPictures`, in place of everything that still waits with the same
    /// `generation`. What was dropped is not reported. The first of `items` comes first, and
    /// all of them before pictures that are loaded ahead. For views that move on quickly,
    /// where only the latest request counts.
    ReplacePictures {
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
    spare: Vec<TileBuffers>,
    release_at: Option<Instant>,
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
    // The bridge must disconnect on close even if a native worker never returns.
    // Never hold this lock over a wait, file access or codec call.
    events: Mutex<Option<SyncSender<CoreEvent>>>,
    pending_edits: AtomicUsize,
    thumbs: Option<LibraryThumbs>,
    /// The newest state of the library. Pictures always come from this one, whatever the
    /// interface shows, because items keep their ID.
    newest: Mutex<Arc<Snapshot>>,
    /// Held while a snapshot is loaded and published. Two threads do that, and the later
    /// snapshot must not contain the older data.
    visible: Mutex<Visible>,
    files: Mutex<Arc<FolderFiles>>,
    latest_generation: AtomicU64,
    stale_dropped_count: AtomicU64,
    shutdown_flag: AtomicBool,
    /// Ends the running scan early. Set along with `shutdown_flag`.
    interrupt: AtomicBool,
    simulated_decode_ms: u16,
    queue: Mutex<QueueState>,
    cv: Condvar,
}

enum GridLock {
    Visible,
    Newest,
    Queue,
}

#[cfg(test)]
thread_local! {
    // Only the benchmark's calling thread counts. Background publication
    // can legitimately hold visible for a complete read transaction.
    static LOCK_WAITS: std::cell::Cell<[(usize, Duration); 3]> =
        const { std::cell::Cell::new([(0, Duration::ZERO); 3]) };
}

fn acquire<T>(mutex: &Mutex<T>, _which: GridLock) -> std::sync::MutexGuard<'_, T> {
    #[cfg(test)]
    let started = Instant::now();
    let guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
    #[cfg(test)]
    {
        let elapsed = started.elapsed();
        let mut waits = LOCK_WAITS.get();
        let (count, peak) = &mut waits[_which as usize];
        *count += 1;
        *peak = (*peak).max(elapsed);
        LOCK_WAITS.set(waits);
    }
    guard
}

impl SharedState {
    fn lock_queue(&self) -> std::sync::MutexGuard<'_, QueueState> {
        acquire(&self.queue, GridLock::Queue)
    }

    fn newest(&self) -> Arc<Snapshot> {
        Arc::clone(&acquire(&self.newest, GridLock::Newest))
    }

    fn lock_visible(&self) -> std::sync::MutexGuard<'_, Visible> {
        acquire(&self.visible, GridLock::Visible)
    }

    /// Publishes the library as it is in the databases. Returns `false` if nothing changed.
    fn publish(
        &self,
        visible: &Visible,
        index: &IndexReader,
        library: &LibraryDb,
    ) -> Result<bool, DbError> {
        // Publishers already serialize on visible. Keep comparison and destruction
        // of the old snapshot out of the lock taken by refresh and the tile workers.
        let previous = self.newest();
        let snapshot = Snapshot::load(
            index,
            library,
            &visible.online,
            &visible.configured,
            &previous,
        )?;
        if *previous == snapshot {
            return Ok(false);
        }
        let next = Arc::new(snapshot);
        *acquire(&self.newest, GridLock::Newest) = next;
        Ok(true)
    }

    /// Like [`Self::publish`] with connections of its own.
    fn republish(&self, paths: &crate::EnginePaths) -> Result<bool, DbError> {
        let visible = self.lock_visible();
        let index = albumen_db::open_index_reader(&paths.index_db_path())?;
        let library = LibraryDb::open(&paths.library_db_path(), &paths.backups_dir())?;
        self.publish(&visible, &index, &library)
    }

    /// Delivers `event` unless the library is closing or `generation` is outdated.
    /// Returns `false` when nobody is listening any more.
    fn emit(&self, event: CoreEvent, generation: Option<u64>) -> bool {
        let mut event = event;
        loop {
            if self.shutdown_flag.load(Ordering::Acquire) {
                return false;
            }
            if generation.is_some_and(|generation| self.is_stale(generation)) {
                self.stale_dropped_count.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            let sent = {
                let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(tx) = &*events else {
                    return false;
                };
                tx.try_send(event)
            };
            match sent {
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

    /// Whether there is one now, so that an outdated one is about to be replaced.
    pub fn has_picture(&self, id: model::FileId) -> bool {
        self.after.thumb_source(id).is_some()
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
    edit_worker: Option<JoinHandle<()>>,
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
        Self::start(config, None, crate::disks::Disks::discover)
    }

    /// Opens the library in the configured folders. Everything happens on other threads,
    /// which announce new photos with [`CoreEvent::LibraryChanged`].
    pub fn start_library(config: LibraryConfig) -> (Self, Receiver<CoreEvent>) {
        Self::start(
            SyntheticConfig {
                item_count: 0,
                worker_threads: thread::available_parallelism()
                    .map_or(GENERAL_WORKERS, |n| n.get().saturating_sub(1))
                    .clamp(GENERAL_WORKERS, MAX_GRID_WORKERS),
                simulated_decode_ms: 0,
                ..Default::default()
            },
            Some(config),
            crate::disks::Disks::discover,
        )
    }

    fn start(
        config: SyntheticConfig,
        library: Option<LibraryConfig>,
        discover: impl Fn() -> crate::disks::Disks + Send + 'static,
    ) -> (Self, Receiver<CoreEvent>) {
        assert!(
            u32::try_from(config.item_count).is_ok(),
            "SyntheticConfig::item_count must fit in u32"
        );
        let (sections, items) = generate_timeline(config.item_count, config.seed, config.days_span);

        let (tx, rx) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let shared = Arc::new(SharedState {
            events: Mutex::new(Some(tx)),
            pending_edits: AtomicUsize::new(0),
            thumbs: library.as_ref().map(|library| LibraryThumbs {
                packs: PackReader::new(library.paths.thumbs_dir(), ThumbTier::Grid),
                decoders: DecoderRegistry::default_registry(),
            }),
            newest: Mutex::default(),
            visible: Mutex::default(),
            files: Mutex::default(),
            latest_generation: AtomicU64::new(0),
            stale_dropped_count: AtomicU64::new(0),
            shutdown_flag: AtomicBool::new(false),
            interrupt: AtomicBool::new(false),
            simulated_decode_ms: config.simulated_decode_ms,
            queue: Mutex::new(QueueState {
                shutdown: false,
                visible: VecDeque::new(),
                prefetch: VecDeque::new(),
                spare: Vec::new(),
                release_at: None,
            }),
            cv: Condvar::new(),
        });

        let worker_count = config.worker_threads.clamp(1, MAX_WORKER_THREADS);
        let mut workers = Vec::with_capacity(worker_count);
        for worker_idx in 0..worker_count {
            let grid_only = library.is_some() && workers.len() >= GENERAL_WORKERS;
            let shared_ref = Arc::clone(&shared);
            let spawn_res = thread::Builder::new()
                .name(format!("albumen-thumb-{worker_idx}"))
                .spawn(move || worker_loop(shared_ref, grid_only));
            if let Ok(handle) = spawn_res {
                workers.push(handle);
            }
        }
        assert!(
            !workers.is_empty(),
            "failed to spawn any thumbnail worker thread"
        );
        let shown = library.is_some().then(View::default);
        let mut edit_worker = None;
        let edits = library.as_ref().map(|config| {
            let (edits, inbox) = mpsc::channel();
            let (paths, state) = (config.paths.clone(), Arc::clone(&shared));
            edit_worker = thread::Builder::new()
                .name("albumen-edits".into())
                .spawn(move || edit::run(&paths, &state, &inbox))
                .ok();
            edits
        });
        let requests = library.map(|config| {
            let (requests, inbox) = mpsc::channel();
            let service = Service {
                paths: config.paths,
                folders: config.folders,
                shared: Arc::clone(&shared),
                discover: Box::new(discover),
                requests: requests.clone(),
                away: Arc::default(),
                made_since_tidy: std::cell::Cell::new(usize::MAX),
            };
            match thread::Builder::new()
                .name("albumen-library".into())
                .spawn(move || service.run(&inbox))
            {
                Ok(worker) => workers.push(worker),
                Err(_) => {
                    shared.emit(CoreEvent::LibraryFailed, None);
                }
            }
            requests
        });

        let handle = Self {
            sections,
            items,
            library: shown,
            requests,
            edits,
            edit_worker,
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

    /// The newest items of a collection and how many it has, without showing it.
    pub fn peek(&self, collection: Collection, count: usize) -> (Vec<TimelineItem>, usize) {
        let Some(shown) = &self.library else {
            return (self.query_items(0, count), self.item_count());
        };
        let view = View::new(Arc::clone(&shown.snapshot), collection);
        let rows = (0..count.min(view.len())).filter_map(|index| view.row(index));
        let items = rows.filter_map(|row| view.snapshot.item(row, 0)).collect();
        (items, view.len())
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

    /// The most stars that a photo of the library has, 0 if none was ever rated.
    pub fn highest_rating(&self) -> i8 {
        self.snapshot().map_or(0, |library| library.highest_rating)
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

    /// The configured folders and everything below them that contains photos. Each folder
    /// comes right before the folders inside of it.
    pub fn folder_tree(&self) -> Vec<FolderSummary> {
        self.snapshot().map_or_else(Vec::new, Snapshot::folder_tree)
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

    /// Where a photo of the library is, whether it is part of what is shown or not. `None`
    /// unless it can be opened here.
    pub fn local_path_of(&self, id: model::FileId) -> Option<std::path::PathBuf> {
        let library = self.snapshot()?;
        library.local_path(library.row_of(id)? as usize)
    }

    /// An item of the library, whether it is part of what is shown or not.
    pub fn item(&self, id: model::FileId) -> Option<TimelineItem> {
        let library = self.snapshot()?;
        library.item(library.row_of(id)? as usize, 0)
    }

    /// The newest photos that have a picture, whatever part of the library is shown.
    pub fn newest_items(&self, count: usize) -> Vec<TimelineItem> {
        match self.snapshot() {
            Some(library) => library.newest(count),
            None => self.query_items(0, count),
        }
    }

    /// The moving part of a Live Photo, if it can be played.
    pub fn live_clip(&self, id: model::FileId) -> Option<(PathBuf, Option<model::ByteRange>)> {
        self.snapshot()?.live_clip(id)
    }

    /// `false` for a synthetic timeline.
    pub fn is_library(&self) -> bool {
        self.library.is_some()
    }

    /// Enqueues a command, synchronously advancing `latest_generation` on the caller thread
    /// before queuing so workers drop stale work immediately.
    pub fn send(&self, cmd: CoreCommand) {
        if self.shared.shutdown_flag.load(Ordering::Acquire) {
            return;
        }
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
                // Filter a burst before taking the workers' lock. Retaining
                // the first occurrence preserves viewport priority.
                let mut seen = HashSet::with_capacity(visible.len().min(MAX_VISIBLE_QUEUE));
                let mut visible = visible;
                visible.retain(|id| seen.insert(*id));
                if visible.len() > MAX_VISIBLE_QUEUE {
                    self.shared.stale_dropped_count.fetch_add(
                        (visible.len() - MAX_VISIBLE_QUEUE) as u64,
                        Ordering::Relaxed,
                    );
                    visible.truncate(MAX_VISIBLE_QUEUE);
                }
                let mut queue = self.shared.lock_queue();
                if queue.shutdown {
                    return;
                }
                self.shared.prune_stale_locked(&mut queue, active_latest);
                // LIFO pop_back serves the first visible item first.
                for item_id in visible.into_iter().rev() {
                    let job = ThumbJob {
                        item_id,
                        generation,
                        target_px: clamped_px,
                    };
                    if !queue.visible.contains(&job) {
                        if queue.visible.len() == MAX_VISIBLE_QUEUE {
                            queue.visible.pop_front();
                            self.shared
                                .stale_dropped_count
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        queue.visible.push_back(job);
                    }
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
                    self.shared.pending_edits.fetch_add(1, Ordering::Relaxed);
                    if edits.send(EditJob::Apply(edit, Unwritten::new())).is_err() {
                        self.shared.pending_edits.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
            CoreCommand::Reload => {
                if let Some(edits) = &self.edits {
                    let _ = edits.send(EditJob::Reload);
                }
            }
            CoreCommand::UseFiles(files) => {
                *self
                    .shared
                    .files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = files;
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
            CoreCommand::ReplacePictures {
                items,
                px,
                generation,
            } => {
                let target_px = px.clamp(MIN_TARGET_PX, MAX_TARGET_PX);
                let mut queue = self.shared.lock_queue();
                if !queue.shutdown {
                    queue.prefetch.retain(|job| job.generation != generation);
                    let previews = |job: &&ThumbJob| job.generation == PREVIEW_GENERATION;
                    let first = queue.prefetch.iter().take_while(previews).count();
                    for (item_id, at) in items.into_iter().zip(first..) {
                        let job = ThumbJob {
                            item_id,
                            generation,
                            target_px,
                        };
                        queue.prefetch.insert(at, job);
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

    /// Disconnect the UI immediately. User edits drain in order, while reads
    /// and scans get a single grace period, including blocked native calls.
    pub fn shutdown(self) {
        drop(self);
    }

    fn signal_shutdown(&self) {
        if self.shared.shutdown_flag.swap(true, Ordering::AcqRel) {
            return;
        }
        self.shared
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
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

    /// Ends the library and returns only when nothing of it can touch its files any more. For
    /// whoever moves or deletes them next. Not on the thread of the interface, because a scan
    /// needs a moment to stop and a drive that does not answer takes longer.
    pub fn release(mut self) {
        self.signal_shutdown();
        for worker in self
            .edit_worker
            .take()
            .into_iter()
            .chain(self.workers.drain(..))
        {
            let _ = worker.join();
        }
    }

    fn stop_workers(&mut self) {
        self.signal_shutdown();
        if let Some(worker) = self.edit_worker.take() {
            // A favorite or recycle request accepted before close must not be
            // abandoned. A mere reload can be stuck behind a scan or a disk.
            if self.shared.pending_edits.load(Ordering::Acquire) != 0 {
                let _ = worker.join();
            } else {
                self.workers.push(worker);
            }
        }
        albumen_jobs::finish_workers(self.workers.drain(..), Duration::from_millis(80));
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.stop_workers();
    }
}

impl QueueState {
    fn take_job(&mut self, grid_only: bool) -> Option<ThumbJob> {
        if grid_only {
            return self.visible.pop_back_if(|job| {
                !FolderFiles::is_file(job.item_id)
                    && u32::from(job.target_px) <= ThumbTier::GRID_SHORT_EDGE
            });
        }
        // The viewer and settings cover the grid. Give them priority over
        // visible tiles, then serve newer viewports first (ADR 0012).
        self.prefetch
            .pop_front_if(|job| matches!(job.generation, PREVIEW_GENERATION | STRIP_GENERATION))
            .or_else(|| self.visible.pop_back())
            .or_else(|| self.prefetch.pop_front())
    }
}

fn next_job(shared: &SharedState, grid_only: bool, buffers: &mut TileBuffers) -> Option<ThumbJob> {
    let mut queue = shared.lock_queue();
    loop {
        if queue.shutdown {
            return None;
        }
        if let Some(job) = queue.take_job(grid_only) {
            if buffers.frame.capacity() == 0
                && let Some(spare) = queue.spare.pop()
            {
                *buffers = spare;
            }
            return Some(job);
        }
        // Pool scratch buffers only between bursts. One sleeper frees the
        // entire pool outside the UI lock, then all sleep without a timer.
        if buffers.frame.capacity() != 0 {
            queue.spare.push(std::mem::take(buffers));
            queue.release_at = Some(Instant::now() + RELEASE_AFTER);
        }
        if let Some(deadline) = queue.release_at {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                queue.release_at = None;
                let spare = std::mem::take(&mut queue.spare);
                drop(queue);
                drop(spare);
                crate::return_unused_memory();
                queue = shared.lock_queue();
            } else {
                queue = shared
                    .cv
                    .wait_timeout(queue, remaining)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        } else {
            queue = shared
                .cv
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

fn worker_loop(shared: Arc<SharedState>, grid_only: bool) {
    let mut buffers = TileBuffers::default();
    while let Some(job) = next_job(&shared, grid_only, &mut buffers) {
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

        let loaded = |pixels: Option<ThumbnailPixels>| {
            pixels.map_or(
                CoreEvent::ThumbnailFailed {
                    item_id: job.item_id,
                    generation: job.generation,
                    reason: ThumbnailErrorKind::IoError,
                },
                CoreEvent::ThumbnailReady,
            )
        };
        let event = if FolderFiles::is_file(job.item_id) {
            let files = Arc::clone(&shared.files.lock().unwrap_or_else(PoisonError::into_inner));
            let newest = shared.newest();
            let library = shared.thumbs.as_ref().map(|thumbs| (thumbs, &*newest));
            let picture = files.load(library, job.item_id, u32::from(job.target_px));
            loaded(picture.and_then(|picture| fit_to_job(picture, job)))
        } else if let Some(thumbs) = &shared.thumbs {
            let library = shared.newest();
            let mut picture = thumbs.load(&library, job, &mut buffers, &shared);
            if picture.is_none() {
                // Its pack may have been replaced in the meantime.
                let newer = shared.newest();
                if !Arc::ptr_eq(&newer, &library) {
                    picture = thumbs.load(&newer, job, &mut buffers, &shared);
                }
            }
            // A damaged pack or a panorama must not permanently grow each worker.
            if buffers.frame.capacity() > 512 * 1024 || buffers.pixels.capacity() > 1024 * 1024 {
                buffers = TileBuffers::default();
            }
            loaded(picture)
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

        if !shared.emit(event, Some(job.generation)) {
            return;
        }
    }
}

/// Exactly as large as it is drawn, so the renderer does not have to scale it.
fn fit_to_job(
    (width, height, rgba): (u32, u32, Vec<u8>),
    job: ThumbJob,
) -> Option<ThumbnailPixels> {
    let target = albumen_thumb::cover_size(width, height, u32::from(job.target_px));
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

#[derive(Default)]
struct TileBuffers {
    frame: Vec<u8>,
    pixels: Vec<u8>,
}

impl LibraryThumbs {
    fn load(
        &self,
        library: &Snapshot,
        job: ThumbJob,
        buffers: &mut TileBuffers,
        shared: &SharedState,
    ) -> Option<ThumbnailPixels> {
        let edge = u32::from(job.target_px);
        if edge > ThumbTier::GRID_SHORT_EDGE
            && let Some(source) = library.quick_source(job.item_id)
            && let Some(image) = self.decode_original(source, edge)
        {
            return fit_to_job(image, job);
        }
        let canceled =
            || shared.is_stale(job.generation) || shared.shutdown_flag.load(Ordering::Acquire);
        let picture = self.stored(library, job.item_id, edge, buffers, canceled)?;
        fit_to_job(picture, job)
    }

    fn stored(
        &self,
        library: &Snapshot,
        id: model::FileId,
        edge: u32,
        buffers: &mut TileBuffers,
        canceled: impl Fn() -> bool,
    ) -> Option<(u32, u32, Vec<u8>)> {
        match library.thumb_source(id)? {
            ThumbSource::System(path) => {
                let edge = ThumbTier::GRID_SHORT_EDGE;
                match crate::cloud::fetch_cached_cloud_thumbnail(&path, edge) {
                    crate::cloud::CloudThumbOutcome::Cached {
                        width,
                        height,
                        mut rgba8,
                    } => {
                        albumen_thumb::color::to_display(
                            &mut rgba8,
                            None,
                            model::ColorSpaceHint::Srgb,
                        );
                        Some((width, height, rgba8))
                    }
                    _ => None,
                }
            }
            ThumbSource::Pack(location) => {
                let bytes = self.packs.read_into(location, &mut buffers.frame).ok()?;
                if canceled() {
                    return None;
                }
                // Leave room for cover_size to round the long edge up by one.
                let mut image = albumen_decode::JpegDecoder::thumbnail(
                    bytes,
                    MAX_STORED_PIXELS,
                    edge + 1,
                    std::mem::take(&mut buffers.pixels),
                )
                .ok()?;
                if canceled() {
                    return None;
                }
                albumen_thumb::color::to_display(
                    &mut image.rgba,
                    image.icc_profile.as_deref(),
                    image.color_hint,
                );
                let target =
                    albumen_thumb::cover_size(image.source_size.0, image.source_size.1, edge);
                let size = (image.width, image.height);
                if target == size {
                    return Some((size.0, size.1, image.rgba));
                }
                buffers.pixels = image.rgba;
                let rgba = albumen_thumb::downscale_rgba(size, &buffers.pixels, target).ok()?;
                Some((target.0, target.1, rgba))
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
        let mut image = self.decoders.decode(&request).ok()?;
        let icc = image.icc_profile.take();
        let hint = std::mem::replace(&mut image.color_hint, model::ColorSpaceHint::Srgb);
        let (w, h, mut rgba) = albumen_thumb::upright_cover(image, edge).ok()?;
        albumen_thumb::color::to_display(&mut rgba, icc.as_deref(), hint);
        Some((w, h, rgba))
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
mod tests;
