//! Quick viewer state controller: viewport pan/zoom, persistent single-worker
//! decode/prefetch pipeline, cloud-placeholder guards, and Container Transform
//! rect handoff (M1 WP3, M2 Wave 3b).
#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use albumen_core_api::metadata_api::probe_is_cloud_placeholder;
use albumen_core_api::viewer::{
    DEFAULT_VIEWER_MAX_PIXELS, ViewerError, ViewerFrame, ViewerViewport, enumerate_siblings,
    fast_open_image, is_video,
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::format::UiLocale;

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
    pub width: u32,
    pub height: u32,
}

/// Kind of background decode request handled by the single persistent worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerJobKind {
    Active,
    ActivePreserveView,
    Prefetch,
}

/// Completed background decode delivered back to the UI thread.
pub(crate) struct WorkerResult {
    pub generation: u64,
    pub kind: WorkerJobKind,
    pub path: PathBuf,
    pub result: Result<ViewerFrame, ViewerError>,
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

struct ActiveRequest {
    generation: u64,
    kind: WorkerJobKind,
    path: PathBuf,
}

#[derive(Default)]
struct WorkerQueue {
    stop: bool,
    active: Option<ActiveRequest>,
    prefetch: VecDeque<(u64, PathBuf)>,
}

struct WorkerHandle {
    state: Arc<(Mutex<WorkerQueue>, Condvar)>,
    latest_gen: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle")
            .field("latest_gen", &self.latest_gen.load(Ordering::Acquire))
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl WorkerHandle {
    fn spawn(poison_journal: Option<PathBuf>, on_done: WorkerDoneCallback) -> Self {
        let state = Arc::new((Mutex::new(WorkerQueue::default()), Condvar::new()));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let state_bg = Arc::clone(&state);
        let gen_bg = Arc::clone(&latest_gen);

        let thread = thread::Builder::new()
            .name("albumen-viewer-worker".to_string())
            .spawn(move || {
                loop {
                    let (job_kind, job_gen, path) = {
                        let (lock, cvar) = &*state_bg;
                        let Ok(mut q) = lock.lock() else {
                            break;
                        };
                        while !q.stop && q.active.is_none() && q.prefetch.is_empty() {
                            match cvar.wait(q) {
                                Ok(guard) => q = guard,
                                Err(_) => return,
                            }
                        }
                        if q.stop {
                            break;
                        }
                        if let Some(req) = q.active.take() {
                            (req.kind, req.generation, req.path)
                        } else if let Some((g, p)) = q.prefetch.pop_front() {
                            (WorkerJobKind::Prefetch, g, p)
                        } else {
                            continue;
                        }
                    };

                    if job_gen < gen_bg.load(Ordering::Acquire) {
                        continue;
                    }

                    // Probe cloud placeholder attributes BEFORE opening or hydrating (ADR 0007).
                    let result = match probe_is_cloud_placeholder(&path) {
                        Ok(true) => Err(ViewerError::CloudPlaceholderBlocked),
                        Ok(false) => fast_open_image(
                            &path,
                            DEFAULT_VIEWER_MAX_PIXELS,
                            poison_journal.as_deref(),
                        ),
                        Err(_) => Err(ViewerError::CloudPlaceholderBlocked),
                    };

                    if job_gen < gen_bg.load(Ordering::Acquire) {
                        continue;
                    }

                    on_done(WorkerResult {
                        generation: job_gen,
                        kind: job_kind,
                        path,
                        result,
                    });
                }
            })
            .ok();

        Self {
            state,
            latest_gen,
            thread,
        }
    }

    fn bump_generation(&self) -> u64 {
        self.latest_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn current_generation(&self) -> u64 {
        self.latest_gen.load(Ordering::Acquire)
    }

    fn submit_active(&self, generation: u64, kind: WorkerJobKind, path: PathBuf) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.prefetch.clear();
            q.active = Some(ActiveRequest {
                generation,
                kind,
                path,
            });
            cvar.notify_one();
        }
    }

    fn submit_prefetch(&self, generation: u64, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.prefetch.clear();
            for p in paths {
                q.prefetch.push_back((generation, p));
            }
            cvar.notify_one();
        }
    }

    fn cancel_pending(&self) {
        self.bump_generation();
        let (lock, _cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.active = None;
            q.prefetch.clear();
        }
    }

    fn shutdown(&mut self) {
        self.bump_generation();
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.stop = true;
            q.active = None;
            q.prefetch.clear();
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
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
    worker: Option<WorkerHandle>,
    active_gen: u64,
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
            worker: None,
            active_gen: 0,
        }
    }

    /// Attaches the single persistent background decode/prefetch worker.
    pub(crate) fn attach_worker(&mut self, on_done: WorkerDoneCallback) {
        if self.worker.is_none() {
            self.worker = Some(WorkerHandle::spawn(self.poison_journal.clone(), on_done));
        }
    }

    /// Cleanly cancels pending jobs and joins the persistent worker thread.
    pub(crate) fn shutdown(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
        self.frame_cache.clear();
    }

    #[cfg(test)]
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
        self.source_rect = source_rect;
        self.is_open = true;
        self.current_path = Some(path.clone());
        self.set_siblings_with_current(&path);

        match probe_is_cloud_placeholder(&path) {
            Ok(true) | Err(_) => {
                self.reset_viewport_empty(viewport_w, viewport_h);
                self.frame_cache.clear();
                return Err(ViewerError::CloudPlaceholderBlocked);
            }
            Ok(false) => {}
        }

        match fast_open_image(
            &path,
            DEFAULT_VIEWER_MAX_PIXELS,
            self.poison_journal.as_deref(),
        ) {
            Ok(frame) => {
                let image = frame_to_slint_image(&frame);
                self.viewport =
                    ViewerViewport::new(frame.width, frame.height, viewport_w, viewport_h);
                self.frame_cache.clear();
                self.frame_cache.insert(
                    path,
                    CachedViewerFrame {
                        image: image.clone(),
                        width: frame.width,
                        height: frame.height,
                    },
                );
                self.active_gen = self.worker.as_ref().map_or(
                    self.active_gen.wrapping_add(1),
                    WorkerHandle::bump_generation,
                );
                self.kick_neighbor_prefetch();
                Ok(image)
            }
            Err(err) => {
                self.reset_viewport_empty(viewport_w, viewport_h);
                self.frame_cache.clear();
                Err(err)
            }
        }
    }

    /// Begins an asynchronous open on the persistent worker thread so the UI
    /// thread never blocks on 128 MP decodes or directory enumeration (`arch H-08`).
    pub(crate) fn begin_open_async(
        &mut self,
        path: PathBuf,
        source_rect: SourceRect,
        viewport_w: f64,
        viewport_h: f64,
    ) {
        self.source_rect = source_rect;
        self.is_open = true;
        self.current_path = Some(path.clone());
        self.set_siblings_with_current(&path);
        self.reset_viewport_empty(viewport_w, viewport_h);
        self.frame_cache.clear();

        if is_video(&path) {
            self.cancel_image_jobs();
            return;
        }
        if let Some(worker) = self.worker.as_ref() {
            let next_gen = worker.bump_generation();
            self.active_gen = next_gen;
            worker.submit_active(next_gen, WorkerJobKind::Active, path);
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
        self.frame_cache.remove(&path);
        if let Some(worker) = self.worker.as_ref() {
            let next_gen = worker.bump_generation();
            self.active_gen = next_gen;
            worker.submit_active(next_gen, WorkerJobKind::ActivePreserveView, path);
            true
        } else {
            false
        }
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
        if let Some(worker) = self.worker.as_ref() {
            worker.cancel_pending();
        }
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

    pub(crate) fn zoom_at_cursor(&mut self, factor: f64, cursor_x: f64, cursor_y: f64) {
        self.viewport.zoom_at_cursor(factor, cursor_x, cursor_y);
    }

    pub(crate) fn pan_by(&mut self, dx: f64, dy: f64) {
        self.viewport.pan_by(dx, dy);
    }

    /// Steps to the previous (`-1`) or next (`+1`) sibling photo. Cache hits
    /// return immediately (with rebuilt `viewport` dimensions!); cache misses
    /// enqueue onto the persistent worker thread without freezing the UI.
    pub(crate) fn navigate_async(&mut self, delta: isize) -> NavigateAction {
        if self.siblings.is_empty() || delta == 0 {
            return NavigateAction::NoChange;
        }

        let len = self.siblings.len() as isize;
        let next = (self.current_index as isize + delta).clamp(0, len - 1) as usize;
        if next == self.current_index {
            return NavigateAction::NoChange;
        }
        self.current_index = next;
        let path = self.siblings[next].clone();
        self.current_path = Some(path.clone());

        if is_video(&path) {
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
            self.active_gen = self.worker.as_ref().map_or(
                self.active_gen.wrapping_add(1),
                WorkerHandle::bump_generation,
            );
            self.kick_neighbor_prefetch();
            return NavigateAction::Ready(cached.image);
        }

        self.reset_viewport_empty(self.viewport.viewport_width, self.viewport.viewport_height);
        if let Some(worker) = self.worker.as_ref() {
            let next_gen = worker.bump_generation();
            self.active_gen = next_gen;
            worker.submit_active(next_gen, WorkerJobKind::Active, path);
            NavigateAction::Loading
        } else {
            NavigateAction::NoChange
        }
    }

    /// Applies a completed background decode on the UI thread, returning
    /// `Some(result)` only when the UI should refresh the displayed active image.
    pub(crate) fn apply_worker_result(
        &mut self,
        res: WorkerResult,
    ) -> Option<Result<Image, ViewerError>> {
        if res.generation < self.active_gen || !self.is_open {
            return None;
        }

        match res.kind {
            WorkerJobKind::Prefetch => {
                if let Ok(frame) = res.result {
                    let entry = CachedViewerFrame {
                        image: frame_to_slint_image(&frame),
                        width: frame.width,
                        height: frame.height,
                    };
                    self.keep_window_cache(res.path, entry);
                }
                None
            }
            WorkerJobKind::Active | WorkerJobKind::ActivePreserveView => {
                if self.current_path.as_ref() != Some(&res.path) {
                    return None;
                }
                match res.result {
                    Ok(frame) => {
                        let image = frame_to_slint_image(&frame);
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
                        self.keep_window_cache(
                            res.path,
                            CachedViewerFrame {
                                image: image.clone(),
                                width: frame.width,
                                height: frame.height,
                            },
                        );
                        self.kick_neighbor_prefetch();
                        Some(Ok(image))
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

    fn cancel_image_jobs(&mut self) {
        if let Some(worker) = &self.worker {
            worker.cancel_pending();
            self.active_gen = worker.current_generation();
        }
    }

    fn reset_viewport_empty(&mut self, viewport_w: f64, viewport_h: f64) {
        self.viewport = ViewerViewport::new(0, 0, viewport_w, viewport_h);
    }

    fn set_siblings_with_current(&mut self, path: &Path) {
        let mut siblings = enumerate_siblings(path);
        if let Some(pos) = siblings.iter().position(|p| p == path) {
            self.current_index = pos;
        } else {
            let target_lower = path
                .file_name()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let insert_at = siblings.partition_point(|p| {
                let name = p
                    .file_name()
                    .map(|s| s.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                (name.as_str(), p.as_path()) < (target_lower.as_str(), path)
            });
            siblings.insert(insert_at, path.to_path_buf());
            self.current_index = insert_at;
        }
        self.siblings = siblings;
    }

    fn keep_window_cache(&mut self, path: PathBuf, entry: CachedViewerFrame) {
        let prev = self
            .current_index
            .checked_sub(1)
            .and_then(|i| self.siblings.get(i));
        let curr = self.siblings.get(self.current_index);
        let next = self.siblings.get(self.current_index + 1);
        self.frame_cache
            .retain(|k, _| Some(k) == prev || Some(k) == curr || Some(k) == next);
        self.frame_cache.insert(path, entry);
    }

    fn kick_neighbor_prefetch(&self) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let mut targets = Vec::with_capacity(2);
        if let Some(prev) = self
            .current_index
            .checked_sub(1)
            .and_then(|i| self.siblings.get(i))
            && !is_video(prev)
            && !self.frame_cache.contains_key(prev)
        {
            targets.push(prev.clone());
        }
        if let Some(next) = self.siblings.get(self.current_index + 1)
            && !is_video(next)
            && !self.frame_cache.contains_key(next)
        {
            targets.push(next.clone());
        }
        worker.submit_prefetch(worker.current_generation(), targets);
    }
}

impl Drop for ViewerController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn frame_to_slint_image(frame: &ViewerFrame) -> Image {
    let buf =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&frame.rgba8, frame.width, frame.height);
    Image::from_rgba8_premultiplied(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(vc.navigate_async(1), NavigateAction::Loading));
        assert_eq!(vc.current_path(), Some(movie.as_path()));
        assert!(!vc.reload_current_image_preserving_view());
        assert!(matches!(vc.navigate_async(-1), NavigateAction::Ready(_)));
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
    fn sibling_invariant_inserts_missing_current_path() {
        let mut vc = ViewerController::new(None);
        let synthetic = PathBuf::from(r"Z:\nonexistent-albumen-dir\photo.jpg");
        vc.set_siblings_with_current(&synthetic);
        assert_eq!(vc.siblings[vc.current_index], synthetic);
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

        let action = vc.navigate_async(1);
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
}
