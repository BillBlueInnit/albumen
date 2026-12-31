//! Quick viewer state controller: viewport pan/zoom, persistent single-worker
//! decode/prefetch pipeline, cloud-placeholder guards, and Container Transform
//! rect handoff (M1 WP3, M2 Wave 3b).
#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use albumen_core_api::metadata_api::probe_is_cloud_placeholder;
use albumen_core_api::viewer::{
    DEFAULT_VIEWER_MAX_PIXELS, Detail, RgbaTarget, ViewerError, ViewerFrame, ViewerMeta,
    ViewerViewport, detail_source, fast_open_image_into, is_video, texture_edge,
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::format::UiLocale;
use crate::worker::{Generation, JobQueue, Worker};

/// Source/target rect in window logical coordinates for the Container Transform
/// zoom animation (`spring(0)`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct SourceRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Cached decoded image paired with its real pixel dimensions so prefetch hits
/// always rebuild `ViewerViewport` accurately (`arch H-02`).
#[derive(Debug, Clone)]
pub(crate) struct CachedViewerFrame {
    pub image: Image,
    /// Size of the photo. The image has fewer pixels if the screen needs no more.
    pub width: u32,
    pub height: u32,
}

impl CachedViewerFrame {
    fn has_every_pixel(&self) -> bool {
        let size = self.image.size();
        (size.width, size.height) == (self.width, self.height)
    }

    fn bytes(&self) -> u64 {
        let size = self.image.size();
        u64::from(size.width) * u64::from(size.height) * 4
    }

    /// Decoded for a closer look. In the whole window, a quarter of it is enough.
    fn is_oversized(&self, screen_edge: Option<u32>) -> bool {
        let size = self.image.size();
        screen_edge.is_some_and(|edge| size.width.min(size.height) > edge.saturating_mul(2))
    }
}

/// Kind of background decode request handled by the single persistent worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerJobKind {
    Active,
    ActivePreserveView,
    Detail(Detail),
    Prefetch,
    /// A small version of a photo that passes by quickly.
    Skim,
}

/// How long a photo is going to stay when the user goes on to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pace {
    /// It was asked for, so it is decoded at once.
    Step,
    /// It passes by, and something small is enough. Decoding it would hold up the photo
    /// that the user stops at.
    Skim { has_preview: bool },
}

/// Shorter side of a photo that passes by without a thumbnail.
const SKIM_EDGE: u32 = 200;
/// Shorter side of the photo that the app is started with. The window does not exist yet,
/// and this fills one of the usual size on a screen with twice the resolution.
const STARTUP_EDGE: u32 = 1520;
/// Decoded photos that stay in memory. The open one always does. Two of the size of a 4K
/// screen fit, or the open one and both of its neighbours in most windows.
const CACHE_BYTES: u64 = 80 << 20;

/// Completed background decode delivered back to the UI thread.
pub(crate) struct WorkerResult {
    pub generation: u64,
    pub kind: WorkerJobKind,
    pub path: PathBuf,
    pub result: Result<DecodedPhoto, ViewerError>,
}

/// Pixels in the form that the interface uses. The decoder writes right into them, on the
/// worker thread.
pub(crate) struct DecodedPhoto {
    pixels: SharedPixelBuffer<Rgba8Pixel>,
    size: (u32, u32),
}

struct Target(SharedPixelBuffer<Rgba8Pixel>);

impl Target {
    fn new(width: u32, height: u32) -> Self {
        Self(SharedPixelBuffer::new(width, height))
    }
}

impl RgbaTarget for Target {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.0.make_mut_bytes()
    }
}

impl DecodedPhoto {
    fn new((meta, Target(pixels)): (ViewerMeta, Target)) -> Self {
        // The decoder asks for the size that the photo has once it is upright.
        debug_assert_eq!((pixels.width(), pixels.height()), (meta.width, meta.height));
        Self {
            pixels,
            size: meta.full_size,
        }
    }
}

impl From<DecodedPhoto> for CachedViewerFrame {
    fn from(photo: DecodedPhoto) -> Self {
        Self {
            image: Image::from_rgba8_premultiplied(photo.pixels),
            width: photo.size.0,
            height: photo.size.1,
        }
    }
}

impl std::fmt::Debug for WorkerResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerResult")
            .field("generation", &self.generation)
            .field("kind", &self.kind)
            .field("ok", &self.result.is_ok())
            .finish_non_exhaustive()
    }
}

/// Callback invoked on the worker thread when a decode finishes.
pub(crate) type WorkerDoneCallback = Arc<dyn Fn(WorkerResult) + Send + Sync + 'static>;

// Dropping the last reference releases the large CPU backing, including
// when the user leaves the viewer while a decode is running.
#[derive(Default)]
struct Backing {
    source: OnceLock<Option<ViewerFrame>>,
    edge: Option<u32>,
}

struct DecodeJob {
    backing: Option<Arc<Backing>>,
    generation: u64,
    kind: WorkerJobKind,
    path: PathBuf,
    /// Enough pixels on the shorter side, or all of them.
    short_edge: Option<u32>,
}

/// Photos to decode, where only the last request counts.
#[derive(Default)]
struct DecodeQueue(VecDeque<DecodeJob>);

impl JobQueue for DecodeQueue {
    type Job = DecodeJob;

    fn pop(&mut self) -> Option<DecodeJob> {
        self.0.pop_front()
    }

    fn discard_on_shutdown(&mut self) {
        self.0.clear();
    }
}

/// Decodes the neighbours of the open photo on a thread of their own, so that going on never
/// waits for one of them.
struct Prefetcher {
    worker: Worker<DecodeQueue>,
    /// The photo it works on.
    current: Arc<Mutex<Option<(u64, PathBuf)>>>,
    /// The request whose photo is finished although there is a later one: the user has gone on
    /// to just that photo.
    keep: Arc<AtomicU64>,
}

const NOTHING_TO_KEEP: u64 = u64::MAX;

impl Prefetcher {
    fn is_at(&self, generation: u64, path: &Path) -> bool {
        self.current
            .lock()
            .is_ok_and(|current| matches!(&*current, Some((g, p)) if *g == generation && p == path))
    }
}

/// Returns `None` when the user has already moved on to another photo, which also stops the
/// decoder.
fn execute_decode(
    poison_journal: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
    job: DecodeJob,
) -> Option<WorkerResult> {
    if cancelled() {
        return None;
    }
    // Probe cloud placeholder attributes BEFORE opening or hydrating (ADR 0007).
    let result = match probe_is_cloud_placeholder(&job.path) {
        Ok(false) if let WorkerJobKind::Detail(crop) = job.kind => {
            let backing = job.backing?;
            let source = backing
                .source
                .get_or_init(|| detail_source(&job.path, backing.edge, poison_journal).ok());
            match source {
                Some(source) => crop.extract_into(source, cancelled, Target::new),
                None => Err(ViewerError::CorruptData),
            }
        }
        Ok(false) => fast_open_image_into(
            &job.path,
            DEFAULT_VIEWER_MAX_PIXELS,
            job.short_edge,
            poison_journal,
            cancelled,
            Target::new,
        ),
        Ok(true) | Err(_) => Err(ViewerError::CloudPlaceholderBlocked),
    };
    let result = result.transpose()?.map(DecodedPhoto::new);
    (!cancelled()).then_some(WorkerResult {
        generation: job.generation,
        kind: job.kind,
        path: job.path,
        result,
    })
}

/// Formats a viewer error for local UI status without leaking raw directory paths (`SAF-L9`).
pub(crate) fn format_viewer_error(locale: UiLocale, err: &ViewerError) -> &'static str {
    match (locale, err) {
        (UiLocale::ZhCn, ViewerError::UnsupportedFormat) => "不支持的图像格式",
        (UiLocale::En, ViewerError::UnsupportedFormat) => "Unsupported image format",
        (UiLocale::ZhCn, ViewerError::CodecMissing) => "缺少所需的系统解码器",
        (UiLocale::En, ViewerError::CodecMissing) => "Required system codec is missing",
        (UiLocale::ZhCn, ViewerError::CloudPlaceholderBlocked) => "仅云端文件需先确认下载后再查看",
        (UiLocale::En, ViewerError::CloudPlaceholderBlocked) => {
            "Cloud file must be downloaded before viewing"
        }
        (UiLocale::ZhCn, ViewerError::Poisoned) => "该文件曾导致解码崩溃，已跳过",
        (UiLocale::En, ViewerError::Poisoned) => "File skipped because a previous decode crashed",
        (UiLocale::ZhCn, ViewerError::PixelLimitExceeded) => "图像尺寸超出最大解码限制",
        (UiLocale::En, ViewerError::PixelLimitExceeded) => {
            "Image exceeds maximum decode dimensions"
        }
        (UiLocale::ZhCn, ViewerError::CorruptData) => "图像文件可能已损坏或无法读取",
        (UiLocale::En, ViewerError::CorruptData) => "Image file appears corrupt or unreadable",
        (UiLocale::ZhCn, ViewerError::Io(_)) => "无法读取图像文件",
        (UiLocale::En, ViewerError::Io(_)) => "Could not read image file",
        (UiLocale::ZhCn, ViewerError::Decode(_)) => "无法解码图像",
        (UiLocale::En, ViewerError::Decode(_)) => "Could not decode image",
    }
}

/// Outcome of an asynchronous open or navigate step.
#[derive(Debug)]
pub(crate) enum NavigateAction {
    /// Already decoded in `frame_cache`; ready immediately with updated viewport.
    Ready(Image),
    /// Queued on the single persistent worker thread.
    Loading,
    /// No sibling in the requested direction.
    NoChange,
}

/// Coordinates the full-screen / quick viewer state independently of SQLite.
pub(crate) struct ViewerController {
    is_open: bool,
    current_path: Option<PathBuf>,
    siblings: Vec<PathBuf>,
    current_index: usize,
    viewport: ViewerViewport,
    source_rect: SourceRect,
    info_open: bool,
    frame_cache: HashMap<PathBuf, CachedViewerFrame>,
    poison_journal: Option<PathBuf>,
    latest: Generation,
    worker: Option<Worker<DecodeQueue>>,
    prefetcher: Option<Prefetcher>,
    active_gen: u64,
    /// Only the neighbour explicitly adopted by this request may cross generations.
    adopted: Option<u64>,
    scale_factor: f64,
    /// The photo that is being decoded because the user is about to open it.
    expected: Option<PathBuf>,
    detail: Option<(Detail, Image)>,
    requested: Option<Detail>,
    backing: Option<Arc<Backing>>,
    /// The user goes back to earlier photos.
    goes_back: bool,
}

impl std::fmt::Debug for ViewerController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerController")
            .field("is_open", &self.is_open)
            .field("sibling_count", &self.siblings.len())
            .field("current_index", &self.current_index)
            .field("info_open", &self.info_open)
            .field("cache_len", &self.frame_cache.len())
            .finish_non_exhaustive()
    }
}

impl ViewerController {
    pub(crate) fn new(poison_journal: Option<PathBuf>) -> Self {
        Self {
            is_open: false,
            current_path: None,
            siblings: Vec::new(),
            current_index: 0,
            viewport: ViewerViewport::default(),
            source_rect: SourceRect::default(),
            info_open: false,
            frame_cache: HashMap::new(),
            poison_journal,
            latest: Generation::default(),
            worker: None,
            prefetcher: None,
            active_gen: 0,
            adopted: None,
            scale_factor: 1.0,
            expected: None,
            detail: None,
            requested: None,
            backing: None,
            goes_back: false,
        }
    }

    /// Attaches the single persistent background decode/prefetch worker.
    pub(crate) fn attach_worker(&mut self, on_done: WorkerDoneCallback) {
        if self.worker.is_none() {
            let journal = self.poison_journal.clone();
            let latest = self.latest.clone();
            let current = Arc::new(Mutex::new(None));
            let working_on = current.clone();
            let keep = Arc::new(AtomicU64::new(NOTHING_TO_KEEP));
            let kept = keep.clone();
            let deliver = on_done.clone();
            let worker = Worker::spawn("albumen-viewer-prefetch", move || {
                move |job: DecodeJob| {
                    if latest.is_stale(job.generation) {
                        return;
                    }
                    let note = |path| {
                        if let Ok(mut current) = working_on.lock() {
                            *current = path;
                        }
                    };
                    note(Some((job.generation, job.path.clone())));
                    let generation = job.generation;
                    let cancelled = || {
                        latest.is_stale(generation) && kept.load(Ordering::Acquire) != generation
                    };
                    let result = execute_decode(journal.as_deref(), &cancelled, job);
                    // Before the result is out: whoever still sees the photo as coming waits for
                    // it, and there is no second result.
                    note(None);
                    if let Some(result) = result {
                        deliver(result);
                    }
                }
            });
            self.prefetcher = Some(Prefetcher {
                worker,
                current,
                keep,
            });

            let journal = self.poison_journal.clone();
            let latest = self.latest.clone();
            self.worker = Some(Worker::spawn("albumen-viewer-worker", move || {
                move |job: DecodeJob| {
                    let generation = job.generation;
                    let cancelled = || latest.is_stale(generation);
                    if let Some(result) = execute_decode(journal.as_deref(), &cancelled, job) {
                        on_done(result);
                    }
                }
            }));
        }
    }

    /// Cleanly cancels pending jobs and joins the persistent worker thread.
    pub(crate) fn shutdown(&mut self) {
        self.drop_detail();
        self.keep_prefetch(None);
        self.latest.bump();
        self.prefetcher = None;
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
        self.frame_cache.clear();
    }

    pub(crate) fn is_open(&self) -> bool {
        self.is_open
    }

    pub(crate) fn info_open(&self) -> bool {
        self.info_open
    }

    pub(crate) fn current_path(&self) -> Option<&Path> {
        self.current_path.as_deref()
    }

    pub(crate) fn source_rect(&self) -> SourceRect {
        self.source_rect
    }

    pub(crate) fn viewport(&self) -> ViewerViewport {
        self.viewport
    }

    /// The photo that `navigate_async` would go to.
    pub(crate) fn sibling(&self, delta: isize) -> Option<&Path> {
        let index = self.current_index.checked_add_signed(delta)?;
        self.siblings.get(index).map(PathBuf::as_path)
    }

    pub(crate) fn sibling_count(&self) -> usize {
        self.siblings.len()
    }

    pub(crate) fn current_index(&self) -> usize {
        self.current_index
    }

    /// Fast-opens `path` synchronously strictly for startup CLI launch (`< 300 ms`)
    /// before SQLite initialization, refusing cloud placeholders before opening disk.
    pub(crate) fn open_fast(
        &mut self,
        path: PathBuf,
        source_rect: SourceRect,
        viewport_w: f64,
        viewport_h: f64,
    ) -> Result<Image, ViewerError> {
        self.drop_detail();
        self.source_rect = source_rect;
        self.is_open = true;
        self.current_path = Some(path.clone());
        self.siblings = vec![path.clone()];
        self.current_index = 0;

        match probe_is_cloud_placeholder(&path) {
            Ok(true) | Err(_) => {
                self.reset_viewport_empty(viewport_w, viewport_h);
                self.frame_cache.clear();
                return Err(ViewerError::CloudPlaceholderBlocked);
            }
            Ok(false) => {}
        }

        let opened = fast_open_image_into(
            &path,
            DEFAULT_VIEWER_MAX_PIXELS,
            Some(STARTUP_EDGE),
            self.poison_journal.as_deref(),
            &|| false,
            Target::new,
        );
        match opened.and_then(|photo| photo.ok_or(ViewerError::CorruptData)) {
            Ok(photo) => {
                let frame = CachedViewerFrame::from(DecodedPhoto::new(photo));
                let image = frame.image.clone();
                self.viewport =
                    ViewerViewport::new(frame.width, frame.height, viewport_w, viewport_h);
                self.frame_cache.clear();
                self.frame_cache.insert(path, frame);
                // Its neighbours follow in `window_ready`, once their size is known.
                self.active_gen = self.latest.bump();
                Ok(image)
            }
            Err(err) => {
                self.reset_viewport_empty(viewport_w, viewport_h);
                self.frame_cache.clear();
                Err(err)
            }
        }
    }

    /// Starts decoding a photo that the mouse was pressed on, which wins about a tenth of
    /// a second before it opens.
    pub(crate) fn expect(&mut self, path: &Path, viewport_w: f64, viewport_h: f64) {
        if self.is_open || is_video(path) || self.frame_cache.contains_key(path) {
            return;
        }
        self.frame_cache.clear();
        self.viewport = ViewerViewport::new(0, 0, viewport_w, viewport_h);
        self.expected = Some(path.to_path_buf());
        self.submit_active(
            WorkerJobKind::Active,
            path.to_path_buf(),
            self.screen_edge(),
        );
    }

    pub(crate) fn monitor_changed(&mut self) {
        self.frame_cache.clear();
        self.reload_current_image_preserving_view();
    }

    pub(crate) fn set_scale_factor(&mut self, scale_factor: f32) {
        self.scale_factor = f64::from(scale_factor).max(1.0);
    }

    /// Catches up on what could not be done before the window was there.
    pub(crate) fn window_ready(&mut self) {
        if self.is_open {
            self.sharpen();
            self.kick_neighbor_prefetch();
        }
    }

    /// The shorter side of a photo that fits the window is never longer than this.
    pub(crate) fn screen_edge(&self) -> Option<u32> {
        let edge = self
            .viewport
            .viewport_width
            .min(self.viewport.viewport_height);
        let edge = (edge * self.scale_factor).ceil();
        (edge >= 1.0).then_some(edge as u32)
    }

    fn drop_detail(&mut self) {
        if self.requested.take().is_some() {
            self.active_gen = self.latest.bump();
        }
        self.detail = None;
        self.backing = None;
    }

    pub(crate) fn detail(&self) -> Option<(Detail, Image)> {
        self.detail.clone()
    }

    /// Keep the overview in the cache. Only the visible part of a large image
    /// is copied into Slint. Coalesce pan/zoom changes on the active worker.
    pub(crate) fn sharpen(&mut self) {
        let Some(path) = self.current_path.clone().filter(|_| self.is_open) else {
            return;
        };
        let Some(frame) = self.frame_cache.get(&path) else {
            return;
        };
        let drawn = f64::from(frame.width) * self.viewport.zoom * self.scale_factor;
        if drawn <= f64::from(frame.image.size().width) * 1.02 || frame.has_every_pixel() {
            self.drop_detail();
            return;
        }
        if self.expected.is_some() {
            return;
        }
        let edge = texture_edge();
        if frame.width.max(frame.height) <= edge
            && u64::from(frame.width) * u64::from(frame.height) <= 8 * 1024 * 1024
        {
            self.expected = Some(path.clone());
            self.submit_active(WorkerJobKind::ActivePreserveView, path, None);
            return;
        }
        // While what is there reaches to every edge of the window, moving needs nothing new.
        let suffices = |detail: Detail| detail.suffices(self.viewport, self.scale_factor, edge);
        if self.requested.is_some_and(suffices) {
            return;
        }
        let Some(crop) = Detail::visible(self.viewport, self.scale_factor, edge) else {
            return;
        };
        if self.requested == Some(crop) {
            return;
        }
        let short = frame.width.min(frame.height);
        let pixels = u64::from(frame.width) * u64::from(frame.height);
        // Use reduced JPEG IDCT at moderate zoom. The backing only grows
        // until the overview is sufficient again. Bound 32-bit address use.
        let density = self.viewport.zoom * self.scale_factor;
        let target =
            if pixels > 72_000_000 || (cfg!(target_pointer_width = "32") && pixels > 32_000_000) {
                Some(short.div_ceil(2).max(1))
            } else if density <= 0.25 {
                Some((short / 4).max(1))
            } else if density <= 0.5 {
                Some((short / 2).max(1))
            } else {
                None
            };
        if self
            .backing
            .as_ref()
            .is_none_or(|b| b.edge.unwrap_or(short) < target.unwrap_or(short))
        {
            self.backing = Some(Arc::new(Backing {
                source: OnceLock::new(),
                edge: target,
            }));
        }
        self.requested = Some(crop);
        self.submit_active(WorkerJobKind::Detail(crop), path, None);
    }

    /// Whether the open photo has far more pixels than the window shows of it.
    pub(crate) fn is_oversized(&self) -> bool {
        let path = self.current_path.as_ref();
        let frame = path.and_then(|path| self.frame_cache.get(path));
        self.is_open
            && self.viewport.fitted
            && self.expected.is_none()
            && frame.is_some_and(|frame| frame.is_oversized(self.screen_edge()))
    }

    /// Gives back the pixels that only a closer look needed.
    pub(crate) fn reduce(&mut self) {
        if self.is_oversized()
            && let Some(path) = self.current_path.clone()
        {
            self.expected = Some(path.clone());
            let short_edge = self.screen_edge();
            self.submit_active(WorkerJobKind::ActivePreserveView, path, short_edge);
        }
    }

    /// Begins an asynchronous open on the persistent worker thread so the UI
    /// thread never blocks on 128 MP decodes or directory enumeration (`arch H-08`).
    /// Returns the photo if it is there already.
    pub(crate) fn begin_open_async(
        &mut self,
        path: PathBuf,
        siblings: Vec<PathBuf>,
        source_rect: SourceRect,
        image_size: Option<(u32, u32)>,
        viewport_w: f64,
        viewport_h: f64,
    ) -> Option<Image> {
        self.drop_detail();
        self.source_rect = source_rect;
        self.is_open = true;
        self.current_path = Some(path.clone());
        match siblings.iter().position(|sibling| *sibling == path) {
            Some(index) => {
                self.current_index = index;
                self.siblings = siblings;
            }
            // The folder is listed in the background.
            None => {
                self.current_index = 0;
                self.siblings = vec![path.clone()];
            }
        }
        // A known size lets the opening transition start before the photo is decoded.
        let (width, height) = image_size.unwrap_or_default();
        self.viewport = ViewerViewport::new(width, height, viewport_w, viewport_h);
        self.frame_cache.retain(|known, _| *known == path);
        let is_coming = self.expected.take().as_ref() == Some(&path);

        if is_video(&path) {
            self.cancel_image_jobs();
            return None;
        }
        if let Some(frame) = self.frame_cache.get(&path) {
            self.viewport = ViewerViewport::new(frame.width, frame.height, viewport_w, viewport_h);
            let image = frame.image.clone();
            self.cancel_image_jobs();
            self.kick_neighbor_prefetch();
            return Some(image);
        }
        if !is_coming {
            self.submit_active(WorkerJobKind::Active, path, self.screen_edge());
        }
        None
    }

    /// The open photo stays as it is, with others to go on to around it.
    pub(crate) fn surround(&mut self, siblings: Vec<PathBuf>, source_rect: SourceRect) {
        self.source_rect = source_rect;
        let place = siblings
            .iter()
            .position(|path| Some(path.as_path()) == self.current_path());
        if let Some(index) = place {
            self.current_index = index;
            self.siblings = siblings;
        }
        if self.current_image().is_some() {
            self.kick_neighbor_prefetch();
        }
    }

    /// Reloads the active photo in place after lossless rotation without clearing
    /// the displayed image, resetting `source_rect`, or discarding pan/zoom (`arch H-07`).
    pub(crate) fn reload_current_image_preserving_view(&mut self) -> bool {
        let Some(path) = self.current_path.clone() else {
            return false;
        };
        if !self.is_open || is_video(&path) {
            return false;
        }
        self.drop_detail();
        self.expected = None;
        let was_whole = self
            .frame_cache
            .remove(&path)
            .is_some_and(|frame| frame.has_every_pixel());
        let short_edge = self.screen_edge().filter(|_| !was_whole);
        self.submit_active(WorkerJobKind::ActivePreserveView, path, short_edge)
    }

    /// Evicts recycled or deleted paths from `frame_cache` and `siblings`.
    /// Returns `true` when the currently displayed photo was removed so the
    /// caller closes the viewer and clears any active metadata target.
    pub(crate) fn evict_paths(&mut self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let mut removed_current = false;
        let current_ref = self.current_path.as_deref();
        for p in paths {
            self.frame_cache.remove(p);
            if current_ref == Some(p.as_path()) {
                removed_current = true;
            }
        }
        self.siblings.retain(|sib| !paths.iter().any(|r| r == sib));
        if removed_current {
            self.current_path = None;
            self.current_index = 0;
        } else if let Some(curr) = self.current_path.as_ref() {
            self.current_index = self.siblings.iter().position(|p| p == curr).unwrap_or(0);
        }
        removed_current
    }

    /// Closes the viewer, cancels pending decodes, and returns the target tile
    /// rect for the reverse Container Transform zoom.
    pub(crate) fn close(&mut self, updated_target_rect: Option<SourceRect>) -> SourceRect {
        if let Some(rect) = updated_target_rect {
            self.source_rect = rect;
        }
        self.is_open = false;
        self.drop_detail();
        self.expected = None;
        self.cancel_image_jobs();
        self.frame_cache.clear();
        self.source_rect
    }

    pub(crate) fn toggle_info(&mut self) -> bool {
        self.info_open = !self.info_open;
        self.info_open
    }

    pub(crate) fn set_viewport_size(&mut self, width: f64, height: f64) {
        self.viewport.set_viewport_size(width, height);
    }

    pub(crate) fn fit_to_window(&mut self) {
        self.viewport.fit_to_window();
    }

    pub(crate) fn actual_pixels_1to1(&mut self) {
        self.viewport.actual_pixels_1to1();
    }

    pub(crate) fn zoom_step(&mut self, closer: bool) {
        self.viewport.zoom_step(closer);
    }

    pub(crate) fn toggle_actual_size(&mut self) {
        self.viewport.toggle_actual_size();
    }

    pub(crate) fn toggle_zoom(&mut self, x: f64, y: f64) {
        self.viewport.toggle_zoom(x, y);
    }

    pub(crate) fn zoom_at_cursor(&mut self, factor: f64, cursor_x: f64, cursor_y: f64) {
        self.viewport.zoom_at_cursor(factor, cursor_x, cursor_y);
    }

    pub(crate) fn pan_by(&mut self, dx: f64, dy: f64) {
        self.viewport.pan_by(dx, dy);
    }

    /// Steps to the previous (`-1`) or next (`+1`) sibling photo. Cache hits
    /// return immediately (with rebuilt `viewport` dimensions!); cache misses
    /// enqueue onto the persistent worker thread without freezing the UI.
    ///
    /// With `size`, a stand-in for the photo can be shown at its final place meanwhile.
    /// Without it, the photo that is shown now stays where it is.
    pub(crate) fn navigate_async(
        &mut self,
        delta: isize,
        size: Option<(u32, u32)>,
        pace: Pace,
    ) -> NavigateAction {
        if !self.is_open || delta == 0 {
            return NavigateAction::NoChange;
        }
        let Some(next) = self
            .current_index
            .checked_add_signed(delta)
            .filter(|&i| i < self.siblings.len())
        else {
            return NavigateAction::NoChange;
        };
        self.goes_back = next < self.current_index;
        self.drop_detail();
        self.current_index = next;
        self.expected = None;
        let path = self.siblings[next].clone();
        self.current_path = Some(path.clone());
        // A photo that was looked at closely takes up as much as many others.
        let screen_edge = self.screen_edge();
        self.frame_cache
            .retain(|_, frame| !frame.is_oversized(screen_edge));

        let is_video = is_video(&path);
        if is_video && pace == Pace::Step {
            self.reset_viewport_empty(self.viewport.viewport_width, self.viewport.viewport_height);
            self.cancel_image_jobs();
            return NavigateAction::Loading;
        }
        if let Some(cached) = self.frame_cache.get(&path).cloned() {
            self.viewport = ViewerViewport::new(
                cached.width,
                cached.height,
                self.viewport.viewport_width,
                self.viewport.viewport_height,
            );
            self.cancel_image_jobs();
            if pace == Pace::Step {
                self.kick_neighbor_prefetch();
            }
            return NavigateAction::Ready(cached.image);
        }

        if let Some((width, height)) = size {
            let (viewport_w, viewport_h) =
                (self.viewport.viewport_width, self.viewport.viewport_height);
            self.viewport = ViewerViewport::new(width, height, viewport_w, viewport_h);
        }
        let submitted = match pace {
            Pace::Step => self.submit_active(WorkerJobKind::Active, path, self.screen_edge()),
            // The poster of a video is among the thumbnails or nowhere.
            Pace::Skim { has_preview } if has_preview || is_video => {
                self.cancel_image_jobs();
                true
            }
            Pace::Skim { .. } => self.submit_active(WorkerJobKind::Skim, path, Some(SKIM_EDGE)),
        };
        if submitted {
            NavigateAction::Loading
        } else {
            NavigateAction::NoChange
        }
    }

    /// Decodes the photo that the user stopped at.
    pub(crate) fn settle(&mut self) {
        let Some(path) = self.current_path.clone().filter(|_| self.is_open) else {
            return;
        };
        if is_video(&path) {
            self.reset_viewport_empty(self.viewport.viewport_width, self.viewport.viewport_height);
            self.cancel_image_jobs();
        } else if self.frame_cache.contains_key(&path) {
            self.kick_neighbor_prefetch();
        } else {
            self.submit_active(WorkerJobKind::Active, path, self.screen_edge());
        }
    }

    /// Takes the small version of a photo, if that is still the one in view.
    pub(crate) fn apply_skim(&mut self, res: WorkerResult) -> Option<Image> {
        let is_current = self.is_open
            && res.kind == WorkerJobKind::Skim
            && res.generation == self.active_gen
            && self.current_path.as_ref() == Some(&res.path);
        let frame = CachedViewerFrame::from(res.result.ok().filter(|_| is_current)?);
        self.viewport = ViewerViewport::new(
            frame.width,
            frame.height,
            self.viewport.viewport_width,
            self.viewport.viewport_height,
        );
        Some(frame.image)
    }

    /// Applies a completed background decode on the UI thread, returning
    /// `Some(result)` only when the UI should refresh the displayed active image.
    pub(crate) fn apply_worker_result(
        &mut self,
        mut res: WorkerResult,
    ) -> Option<Result<Image, ViewerError>> {
        if res.kind == WorkerJobKind::Prefetch {
            if !self.is_open {
                return None;
            }
            let is_waited_for = self.adopted == Some(res.generation)
                && self.current_path.as_ref() == Some(&res.path)
                && !self.frame_cache.contains_key(&res.path);
            if !is_waited_for {
                if res.generation == self.active_gen
                    && let Ok(photo) = res.result
                    && self.neighbours().contains(&Some(&res.path))
                {
                    self.keep_window_cache(res.path, photo.into());
                }
                return None;
            }
            // The user has gone on to it meanwhile. Another request for it is not needed.
            self.adopted = None;
            res.generation = self.active_gen;
            res.kind = WorkerJobKind::Active;
        }
        if res.generation != self.active_gen {
            return None;
        }
        if self.expected.as_ref() == Some(&res.path) {
            self.expected = None;
            // Decoded faster than the mouse button was released.
            if !self.is_open {
                if let Ok(photo) = res.result {
                    self.frame_cache.insert(res.path, photo.into());
                }
                return None;
            }
        }
        if !self.is_open {
            return None;
        }

        match res.kind {
            WorkerJobKind::Detail(crop) => {
                if self.current_path.as_ref() != Some(&res.path) || self.requested != Some(crop) {
                    return None;
                }
                // A detail failure leaves the valid preview and viewport intact.
                let photo = res.result.ok()?;
                let frame = self.frame_cache.get(&res.path)?;
                if photo.size != (frame.width, frame.height) {
                    return None;
                }
                self.detail = Some((crop, CachedViewerFrame::from(photo).image));
                Some(Ok(frame.image.clone()))
            }
            WorkerJobKind::Skim | WorkerJobKind::Prefetch => None,
            WorkerJobKind::Active | WorkerJobKind::ActivePreserveView => {
                if self.current_path.as_ref() != Some(&res.path) {
                    return None;
                }
                match res.result {
                    Ok(photo) => {
                        let frame = CachedViewerFrame::from(photo);
                        let image = frame.image.clone();
                        let preserve = res.kind == WorkerJobKind::ActivePreserveView;
                        if preserve && !self.viewport.fitted {
                            // Preserve zoom/pan ratio after in-place rotation (swapping W/H).
                            let prev_zoom = self.viewport.zoom;
                            let prev_pan_x = self.viewport.pan_x;
                            let prev_pan_y = self.viewport.pan_y;
                            self.viewport = ViewerViewport::new(
                                frame.width,
                                frame.height,
                                self.viewport.viewport_width,
                                self.viewport.viewport_height,
                            );
                            self.viewport.fitted = false;
                            self.viewport.zoom = prev_zoom;
                            self.viewport.pan_x = prev_pan_x;
                            self.viewport.pan_y = prev_pan_y;
                            self.viewport.clamp_pan();
                        } else {
                            self.viewport = ViewerViewport::new(
                                frame.width,
                                frame.height,
                                self.viewport.viewport_width,
                                self.viewport.viewport_height,
                            );
                        }
                        self.keep_window_cache(res.path, frame);
                        self.kick_neighbor_prefetch();
                        Some(Ok(image))
                    }
                    Err(_)
                        if res.kind == WorkerJobKind::ActivePreserveView
                            && self.frame_cache.contains_key(&res.path) =>
                    {
                        None
                    }
                    Err(err) => {
                        self.reset_viewport_empty(
                            self.viewport.viewport_width,
                            self.viewport.viewport_height,
                        );
                        Some(Err(err))
                    }
                }
            }
        }
    }

    /// Replaces all queued decodes with `path`. Returns `false` without a worker.
    fn submit_active(
        &mut self,
        kind: WorkerJobKind,
        path: PathBuf,
        short_edge: Option<u32>,
    ) -> bool {
        let previous = self.active_gen;
        let is_coming = kind == WorkerJobKind::Active
            && self
                .prefetcher
                .as_ref()
                .is_some_and(|prefetcher| prefetcher.is_at(previous, &path));
        self.adopted = is_coming.then_some(previous);
        // It has to know before there is a later request.
        self.keep_prefetch(self.adopted);
        let generation = self.latest.bump();
        self.active_gen = generation;
        let Some(worker) = &self.worker else {
            return false;
        };
        if let Some(prefetcher) = &self.prefetcher {
            prefetcher.worker.submit(|queue| queue.0.clear());
        }
        worker.submit(|queue| {
            queue.0.clear();
            if self.adopted.is_none() {
                queue.0.push_back(DecodeJob {
                    backing: self.backing.clone(),
                    generation,
                    kind,
                    path,
                    short_edge,
                });
            }
        });
        true
    }

    fn keep_prefetch(&self, generation: Option<u64>) {
        if let Some(prefetcher) = &self.prefetcher {
            prefetcher
                .keep
                .store(generation.unwrap_or(NOTHING_TO_KEEP), Ordering::Release);
        }
    }

    fn cancel_image_jobs(&mut self) {
        self.adopted = None;
        self.keep_prefetch(None);
        self.active_gen = self.latest.bump();
        let prefetcher = self
            .prefetcher
            .as_ref()
            .map(|prefetcher| &prefetcher.worker);
        for worker in self.worker.iter().chain(prefetcher) {
            worker.submit(|queue| queue.0.clear());
        }
    }

    fn reset_viewport_empty(&mut self, viewport_w: f64, viewport_h: f64) {
        self.viewport = ViewerViewport::new(0, 0, viewport_w, viewport_h);
    }

    /// Whether `path` is open and its folder has not been listed yet.
    pub(crate) fn is_only(&self, path: &Path) -> bool {
        self.is_open && self.siblings == [path] && self.current_path() == Some(path)
    }

    /// The open photo, if it has been decoded.
    pub(crate) fn current_image(&self) -> Option<Image> {
        let frame = self.frame_cache.get(self.current_path.as_ref()?)?;
        Some(frame.image.clone())
    }

    /// Makes the other files of the folder reachable. The open one is among them even if it
    /// is not listed, for example because it was deleted meanwhile. Returns `false` if
    /// another photo is open by now.
    pub(crate) fn set_folder(&mut self, opened: &Path, mut files: Vec<PathBuf>) -> bool {
        if !self.is_only(opened) {
            return false;
        }
        let index = files.iter().position(|file| file == opened);
        self.current_index = index.unwrap_or_else(|| {
            files.insert(0, opened.to_path_buf());
            0
        });
        self.siblings = files;
        self.kick_neighbor_prefetch();
        true
    }

    pub(crate) fn siblings(&self) -> &[PathBuf] {
        &self.siblings
    }

    /// The photos next to the open one, first the one that is probably next.
    fn neighbours(&self) -> [Option<&PathBuf>; 2] {
        let before = self.current_index.checked_sub(1);
        let before = before.and_then(|index| self.siblings.get(index));
        let after = self.siblings.get(self.current_index + 1);
        if self.goes_back {
            [before, after]
        } else {
            [after, before]
        }
    }

    fn keep_window_cache(&mut self, path: PathBuf, entry: CachedViewerFrame) {
        self.frame_cache.insert(path, entry);
        let mut bytes = 0;
        let mut kept = Vec::with_capacity(3);
        let open = self.siblings.get(self.current_index);
        for path in [open].into_iter().chain(self.neighbours()).flatten() {
            if let Some(frame) = self.frame_cache.get(path) {
                bytes += frame.bytes();
                if kept.is_empty() || bytes <= CACHE_BYTES {
                    kept.push(path.clone());
                }
            }
        }
        self.frame_cache.retain(|path, _| kept.contains(path));
    }

    /// How many photos of the size of the open one can be kept next to it.
    fn room_for_neighbours(&self) -> usize {
        let open = self.siblings.get(self.current_index);
        let bytes = open
            .and_then(|path| self.frame_cache.get(path))
            .map_or(0, CachedViewerFrame::bytes);
        match CACHE_BYTES.checked_div(bytes) {
            Some(photos) => usize::try_from(photos).unwrap_or(usize::MAX).max(2) - 1,
            None => usize::MAX,
        }
    }

    fn kick_neighbor_prefetch(&self) {
        let Some(prefetcher) = self.prefetcher.as_ref() else {
            return;
        };
        let targets: Vec<PathBuf> = self
            .neighbours()
            .into_iter()
            .take(self.room_for_neighbours())
            .flatten()
            .filter(|path| !is_video(path) && !self.frame_cache.contains_key(*path))
            .filter(|path| !prefetcher.is_at(self.active_gen, path))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        let generation = self.latest.current();
        let short_edge = self.screen_edge();
        prefetcher.worker.submit(|queue| {
            queue.0 = targets
                .into_iter()
                .map(|path| DecodeJob {
                    backing: None,
                    generation,
                    kind: WorkerJobKind::Prefetch,
                    path,
                    short_edge,
                })
                .collect();
        });
    }
}

impl Drop for ViewerController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(width: u32, height: u32, size: (u32, u32)) -> DecodedPhoto {
        DecodedPhoto {
            pixels: SharedPixelBuffer::new(width, height),
            size,
        }
    }

    #[test]
    fn a_decode_that_nobody_waits_for_stops_and_the_adopted_one_does_not() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/albumen-256.png");
        let job = || DecodeJob {
            backing: None,
            generation: 1,
            kind: WorkerJobKind::Prefetch,
            path: path.clone(),
            short_edge: None,
        };
        // It is given up in the middle, not only before it starts.
        let asked = std::cell::Cell::new(0);
        let later = || asked.replace(asked.get() + 1) > 0;
        assert!(execute_decode(None, &later, job()).is_none());
        assert!(asked.get() > 1);

        let photo = execute_decode(None, &|| false, job()).unwrap().result;
        let photo = photo.unwrap();
        assert_eq!((photo.pixels.width(), photo.pixels.height()), (256, 256));
        assert_eq!(photo.size, (256, 256));

        let mut vc = ViewerController::new(None);
        vc.attach_worker(Arc::new(|_| {}));
        let prefetcher = vc.prefetcher.as_ref().unwrap();
        let (keep, current) = (prefetcher.keep.clone(), prefetcher.current.clone());
        let previous = vc.active_gen;
        *current.lock().unwrap() = Some((previous, "next.jpg".into()));
        vc.submit_active(WorkerJobKind::Active, "next.jpg".into(), None);
        assert_eq!(keep.load(Ordering::Acquire), previous);
        assert_eq!(vc.adopted, Some(previous));
        vc.submit_active(WorkerJobKind::Active, "other.jpg".into(), None);
        assert_eq!(keep.load(Ordering::Acquire), NOTHING_TO_KEEP);
        assert_eq!(vc.adopted, None);
    }

    #[test]
    fn detail_changes_coalesce_and_cannot_paint_the_next_photo() {
        let path = PathBuf::from("sensor.jpg");
        let mut vc = ViewerController::new(None);
        vc.begin_open_async(
            path.clone(),
            vec![path.clone(), "next.jpg".into()],
            SourceRect::default(),
            Some((6944, 9280)),
            800.,
            600.,
        );
        vc.frame_cache
            .insert(path.clone(), photo(900, 1200, (6944, 9280)).into());
        vc.actual_pixels_1to1();
        vc.sharpen();
        let first = vc.requested.unwrap();
        assert!(first.output.0 <= texture_edge());
        let backing = vc.backing.clone().unwrap();
        // It reaches beyond the window, so a small move needs nothing new.
        vc.pan_by(50., 26.);
        vc.sharpen();
        assert_eq!(Some(first), vc.requested);
        vc.pan_by(500., 26.);
        vc.sharpen();
        assert_ne!(Some(first), vc.requested);
        assert!(Arc::ptr_eq(&backing, vc.backing.as_ref().unwrap()));
        let late = WorkerResult {
            generation: vc.active_gen,
            kind: WorkerJobKind::Detail(first),
            path,
            result: Ok(photo(1, 1, (6944, 9280))),
        };
        vc.navigate_async(1, None, Pace::Step);
        assert!(vc.apply_worker_result(late).is_none());
        assert!(vc.backing.is_none() && vc.detail.is_none());
    }

    #[test]
    fn a_photo_can_be_ready_before_it_is_opened() {
        let path = PathBuf::from("/photos/a.jpg");
        let mut vc = ViewerController::new(None);
        vc.set_scale_factor(1.5);
        vc.expect(&path, 800.0, 600.0);
        assert_eq!(vc.screen_edge(), Some(900));
        let arrived = WorkerResult {
            generation: vc.active_gen,
            kind: WorkerJobKind::Active,
            path: path.clone(),
            result: Ok(photo(1200, 900, (2000, 1500))),
        };
        assert!(vc.apply_worker_result(arrived).is_none());

        let around = vec![path.clone()];
        let tile = SourceRect::default();
        let image = vc.begin_open_async(path.clone(), around, tile, None, 800.0, 600.0);
        assert_eq!(image.expect("ready").size().width, 1200);
        // The zoom counts in pixels of the photo, not of the smaller image.
        assert_eq!(vc.viewport().image_width, 2000.0);

        // The whole window needs no more, a closer look does.
        vc.sharpen();
        assert_eq!(vc.expected, None);
        vc.zoom_step(true);
        vc.sharpen();
        assert_eq!(vc.expected.as_ref(), Some(&path));
        let zoom = vc.viewport().zoom;
        let whole = WorkerResult {
            generation: vc.active_gen,
            kind: WorkerJobKind::ActivePreserveView,
            path,
            result: Ok(photo(2000, 1500, (2000, 1500))),
        };
        assert!(vc.apply_worker_result(whole).is_some());
        assert_eq!(vc.viewport().zoom, zoom);
        vc.zoom_step(true);
        vc.sharpen();
        assert_eq!(vc.expected, None);
    }

    #[test]
    fn a_consumed_prefetch_cannot_be_adopted_after_cache_eviction() {
        use std::sync::mpsc;
        use std::time::Duration;

        let first = PathBuf::from("first.jpg");
        let next = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/albumen-256.png");
        let mut vc = ViewerController::new(None);
        vc.begin_open_async(
            first.clone(),
            vec![first, next.clone()],
            SourceRect::default(),
            None,
            800.,
            600.,
        );
        let (send, results) = mpsc::channel();
        let (resume, paused) = mpsc::channel::<()>();
        let paused = Mutex::new(paused);
        vc.attach_worker(Arc::new(move |result| {
            let prefetch = result.kind == WorkerJobKind::Prefetch;
            let _ = send.send(result);
            if prefetch {
                // The UI can consume the result before the worker returns from delivery.
                let _ = paused.lock().unwrap().recv();
            }
        }));
        vc.kick_neighbor_prefetch();
        let result = results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(result.kind, WorkerJobKind::Prefetch);
        assert!(vc.apply_worker_result(result).is_none());
        assert!(vc.frame_cache.contains_key(&next));

        // The 256 px frame no longer fits the cache after the viewport shrinks.
        vc.set_viewport_size(120., 100.);
        let action = vc.navigate_async(1, None, Pace::Step);
        drop(resume);
        assert!(matches!(action, NavigateAction::Loading));
        assert!(!vc.frame_cache.contains_key(&next));
        assert_eq!(
            vc.adopted, None,
            "this prefetch has already delivered its only result"
        );
        let retry = results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(retry.kind, WorkerJobKind::Active);
        assert_eq!(retry.path, next);
        assert!(vc.apply_worker_result(retry).unwrap().is_ok());
    }

    #[test]
    fn a_neighbour_that_is_already_being_decoded_is_shown_when_it_arrives() {
        let paths: Vec<PathBuf> = (0..5).map(|n| format!("/none/{n}.jpg").into()).collect();
        let mut vc = ViewerController::new(None);
        let tile = SourceRect::default();
        vc.begin_open_async(paths[0].clone(), paths.clone(), tile, None, 800., 600.);
        let requested = vc.active_gen;
        let prefetched = |index: usize| WorkerResult {
            generation: requested,
            kind: WorkerJobKind::Prefetch,
            path: paths[index].clone(),
            result: Ok(photo(1200, 900, (4000, 3000))),
        };
        // Going on makes the request old, but not the photo.
        vc.navigate_async(1, None, Pace::Step);
        assert!(vc.active_gen > requested);
        // Model the handoff of the in-flight prefetch to this exact step.
        vc.adopted = Some(requested);
        let shown = vc.apply_worker_result(prefetched(1)).expect("shown");
        assert_eq!(shown.expect("image").size().width, 1200);
        assert_eq!(vc.viewport().image_width, 4000.0);
        // Another request for the same photo is not shown a second time.
        assert!(vc.apply_worker_result(prefetched(1)).is_none());
        // Late work is discarded even if that file is next to the current photo.
        assert!(vc.apply_worker_result(prefetched(2)).is_none());
        assert!(vc.apply_worker_result(prefetched(4)).is_none());
        assert!(!vc.frame_cache.contains_key(&paths[2]));
        for index in [2, 4] {
            let mut neighbour = prefetched(index);
            neighbour.generation = vc.active_gen;
            assert!(vc.apply_worker_result(neighbour).is_none());
        }
        assert!(vc.frame_cache.contains_key(&paths[2]) && !vc.frame_cache.contains_key(&paths[4]));
        vc.close(None);
        assert!(vc.apply_worker_result(prefetched(1)).is_none());
    }

    #[test]
    fn a_late_prefetch_cannot_take_over_after_leaving_and_returning() {
        let mut vc = ViewerController::new(None);
        let paths = vec![PathBuf::from("01.jpg"), PathBuf::from("02.jpg")];
        vc.begin_open_async(
            paths[0].clone(),
            paths.clone(),
            SourceRect::default(),
            None,
            800.,
            600.,
        );
        let old = vc.active_gen;
        for by in [1, -1, 1] {
            vc.navigate_async(by, None, Pace::Skim { has_preview: true });
        }
        vc.settle();
        let current = vc.active_gen;
        let result = |generation, kind| WorkerResult {
            generation,
            kind,
            path: paths[1].clone(),
            result: Ok(photo(8, 6, (80, 60))),
        };
        assert!(vc.apply_skim(result(old, WorkerJobKind::Skim)).is_none());
        for kind in [WorkerJobKind::Active, WorkerJobKind::Prefetch] {
            assert!(vc.apply_worker_result(result(old, kind)).is_none());
        }
        assert!(
            vc.apply_worker_result(result(current, WorkerJobKind::Active))
                .is_some()
        );
        assert!(
            vc.apply_worker_result(result(old, WorkerJobKind::Prefetch))
                .is_none()
        );
    }

    #[test]
    fn memory_is_kept_for_what_is_seen_next() {
        let paths: Vec<PathBuf> = (0..5).map(|n| format!("/none/{n}.jpg").into()).collect();
        let mut vc = ViewerController::new(None);
        let tile = SourceRect::default();
        vc.begin_open_async(paths[2].clone(), paths.clone(), tile, None, 800., 600.);
        let arrive = |vc: &mut ViewerController, index: usize, size: (u32, u32), kind| {
            vc.apply_worker_result(WorkerResult {
                generation: vc.active_gen,
                kind,
                path: paths[index].clone(),
                result: Ok(photo(size.0, size.1, (8000, 6000))),
            });
        };
        let kept = |vc: &ViewerController| {
            let mut kept: Vec<usize> = (0..5)
                .filter(|&index| vc.frame_cache.contains_key(&paths[index]))
                .collect();
            kept.sort_unstable();
            kept
        };
        let (active, ahead) = (WorkerJobKind::Active, WorkerJobKind::Prefetch);
        // Small photos: both neighbours stay.
        for (index, kind) in [(2, active), (1, ahead), (3, ahead)] {
            arrive(&mut vc, index, (1200, 900), kind);
        }
        assert_eq!(kept(&vc), [1, 2, 3]);
        assert_eq!(vc.room_for_neighbours(), 18);

        // As large as a 4K screen: one of them, in the direction in which the user goes.
        vc.frame_cache.clear();
        for (index, kind) in [(2, active), (1, ahead), (3, ahead)] {
            arrive(&mut vc, index, (3840, 2160), kind);
        }
        assert_eq!(kept(&vc), [2, 3]);
        assert_eq!(vc.room_for_neighbours(), 1);
        vc.set_viewport_size(3840., 2160.);
        vc.navigate_async(-1, None, Pace::Step);
        for (index, kind) in [(1, active), (0, ahead)] {
            arrive(&mut vc, index, (3840, 2160), kind);
        }
        assert_eq!(kept(&vc), [0, 1]);

        // A closer look does not leave the whole photo behind.
        vc.set_viewport_size(800., 600.);
        arrive(&mut vc, 1, (8000, 6000), WorkerJobKind::ActivePreserveView);
        assert_eq!(kept(&vc), [1]);
        vc.actual_pixels_1to1();
        assert!(!vc.is_oversized(), "it is needed now");
        vc.fit_to_window();
        assert!(vc.is_oversized());
        vc.navigate_async(1, None, Pace::Step);
        assert!(kept(&vc).is_empty());
    }

    #[test]
    fn a_photo_keeps_its_place_until_the_next_one_is_known() {
        let paths: Vec<PathBuf> = ["a.jpg", "b.jpg", "c.jpg"].map(PathBuf::from).into();
        let mut vc = ViewerController::new(None);
        let tile = SourceRect::default();
        let size = Some((400, 200));
        vc.begin_open_async(paths[0].clone(), paths, tile, size, 800.0, 600.0);
        let place = vc.viewport().image_rect();
        assert_eq!(vc.sibling(1), Some(Path::new("b.jpg")));
        vc.navigate_async(1, None, Pace::Step);
        assert_eq!(vc.viewport().image_rect(), place);
        vc.navigate_async(1, Some((200, 400)), Pace::Step);
        assert_eq!(vc.viewport().image_rect(), (300.0, 100.0, 200.0, 400.0));
        assert_eq!(vc.sibling(1), None);
    }

    #[test]
    fn mixed_navigation_skips_image_decoder_for_videos() {
        let mut vc = ViewerController::new(None);
        let photo = PathBuf::from("one.jpg");
        let movie = PathBuf::from("two.MOV");
        vc.is_open = true;
        vc.siblings = vec![photo.clone(), movie.clone()];
        vc.current_path = Some(photo.clone());
        vc.frame_cache.insert(
            photo,
            CachedViewerFrame {
                image: Image::default(),
                width: 640,
                height: 480,
            },
        );
        assert!(matches!(
            vc.navigate_async(1, None, Pace::Step),
            NavigateAction::Loading
        ));
        assert_eq!(vc.current_path(), Some(movie.as_path()));
        assert!(!vc.reload_current_image_preserving_view());
        assert!(matches!(
            vc.navigate_async(-1, None, Pace::Step),
            NavigateAction::Ready(_)
        ));
        assert_eq!(vc.viewport().image_width, 640.);
    }

    #[test]
    fn viewer_controller_close_updates_target_rect_and_clears_cache() {
        let mut vc = ViewerController::new(None);
        vc.is_open = true;
        vc.source_rect = SourceRect {
            x: 16.0,
            y: 40.0,
            width: 160.0,
            height: 160.0,
        };
        let ret = vc.close(Some(SourceRect {
            x: 180.0,
            y: 204.0,
            width: 160.0,
            height: 160.0,
        }));
        assert!(!vc.is_open());
        assert_eq!(ret.x, 180.0);
        assert_eq!(ret.y, 204.0);
        assert!(vc.frame_cache.is_empty());
    }

    #[test]
    fn a_folder_is_listed_around_the_open_photo() {
        let files: Vec<PathBuf> = ["1.jpg", "2.jpg", "3.jpg"].map(PathBuf::from).into();
        let mut vc = ViewerController::new(None);
        let tile = SourceRect::default();
        let open = |vc: &mut ViewerController, path: &Path| {
            vc.begin_open_async(path.into(), Vec::new(), tile, None, 800., 600.);
        };
        open(&mut vc, &files[1]);
        assert_eq!((vc.current_index(), vc.sibling_count()), (0, 1));
        assert!(vc.set_folder(&files[1], files.clone()));
        assert_eq!((vc.current_index(), vc.sibling_count()), (1, 3));
        vc.navigate_async(1, None, Pace::Step);
        assert!(!vc.set_folder(&files[1], files.clone()), "too late");

        let gone = PathBuf::from("gone.jpg");
        open(&mut vc, &gone);
        assert!(!vc.set_folder(&files[1], files.clone()), "of another photo");
        assert!(vc.set_folder(&gone, files));
        assert_eq!(vc.siblings()[vc.current_index()], gone);
    }

    #[test]
    fn format_viewer_error_omits_raw_paths() {
        let msg = format_viewer_error(
            UiLocale::En,
            &ViewerError::Io(r"C:\Users\Alice\secret.jpg: denied".to_string()),
        );
        assert!(!msg.contains("Alice"));
        assert!(!msg.contains("secret"));
    }

    #[test]
    fn navigate_async_cache_hit_rebuilds_viewport_dimensions() {
        let mut vc = ViewerController::new(None);
        vc.is_open = true;
        let p0 = PathBuf::from("a.jpg");
        let p1 = PathBuf::from("b.jpg");
        vc.siblings = vec![p0.clone(), p1.clone()];
        vc.current_index = 0;
        vc.current_path = Some(p0);
        vc.viewport = ViewerViewport::new(4000, 2000, 1000.0, 800.0);
        vc.frame_cache.insert(
            p1,
            CachedViewerFrame {
                image: Image::default(),
                width: 1000,
                height: 3000,
            },
        );

        let action = vc.navigate_async(1, None, Pace::Step);
        assert!(matches!(action, NavigateAction::Ready(_)));
        assert_eq!(vc.viewport().image_width, 1000.0);
        assert_eq!(vc.viewport().image_height, 3000.0);
    }

    #[test]
    fn evict_paths_clears_cache_and_flags_active_removal() {
        let mut vc = ViewerController::new(None);
        vc.is_open = true;
        let p0 = PathBuf::from("a.jpg");
        let p1 = PathBuf::from("b.jpg");
        vc.siblings = vec![p0.clone(), p1.clone()];
        vc.current_index = 1;
        vc.current_path = Some(p1.clone());
        vc.frame_cache.insert(
            p0.clone(),
            CachedViewerFrame {
                image: Image::default(),
                width: 10,
                height: 10,
            },
        );
        vc.frame_cache.insert(
            p1.clone(),
            CachedViewerFrame {
                image: Image::default(),
                width: 10,
                height: 10,
            },
        );

        assert!(!vc.evict_paths(&[p0]));
        assert_eq!(vc.siblings.len(), 1);
        assert_eq!(vc.current_index, 0);
        assert!(vc.evict_paths(&[p1]));
        assert!(vc.siblings.is_empty());
        assert!(vc.current_path.is_none());
    }

    #[test]
    fn photos_that_pass_by_are_not_decoded() {
        let mut vc = ViewerController::new(None);
        vc.attach_worker(Arc::new(|_| {}));
        let paths: Vec<PathBuf> = (0..5).map(|n| format!("/none/{n}.jpg").into()).collect();
        let tile = SourceRect::default();
        vc.begin_open_async(paths[0].clone(), paths.clone(), tile, None, 800., 600.);
        let known = Some((4000, 3000));
        let has_preview = true;
        for _ in 0..3 {
            let before = vc.active_gen;
            let action = vc.navigate_async(1, known, Pace::Skim { has_preview });
            assert!(matches!(action, NavigateAction::Loading));
            assert!(
                vc.active_gen > before,
                "what was decoded before is out of date"
            );
        }
        // The stand-in is at the place of the photo.
        assert_eq!(vc.viewport().image_rect(), (0., 0., 800., 600.));

        // Only the last of the small versions counts, and it is not taken for the photo.
        let small = |path: &Path, generation| WorkerResult {
            generation,
            kind: WorkerJobKind::Skim,
            path: path.to_path_buf(),
            result: Ok(photo(40, 20, (4000, 2000))),
        };
        assert!(vc.apply_skim(small(&paths[2], vc.active_gen)).is_none());
        assert!(vc.apply_skim(small(&paths[3], vc.active_gen)).is_some());
        assert_eq!(vc.viewport().image_width, 4000.);
        assert!(vc.frame_cache.is_empty());
        let before = vc.active_gen;
        vc.settle();
        assert!(vc.active_gen > before, "it is decoded once it stays");
    }
}
