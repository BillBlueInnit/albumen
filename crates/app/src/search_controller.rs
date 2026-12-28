//! UI-thread controller backing `crates/app/ui/search-view.slint` (M3 Wave 2c).
//!
//! * Lazy-spawns a single persistent `albumen-search-worker` thread on the first
//!   search request (never spawned during `--smoke-test` / `--bench-grid`).
//! * Uses generation cancellation so rapid typing never displays stale results.
//! * Stores full 64-bit [`FileId`]s in a Vec indexed by row `i32` so `FileId` is
//!   never truncated.
//! * Redacts raw OS/SQLite paths from `Debug` and user-facing error strings.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use albumen_core_api::dedupe::DedupeService;
use albumen_core_api::model::{FileId, MediaKind, TimeSource};
use albumen_core_api::search::{
    SearchFilter, SearchHitView, SearchPage, SearchQuery, SearchService,
};

use crate::format::UiLocale;

const SEARCH_PAGE_LIMIT: usize = 100;

/// Filter inputs mirrored from `SearchView`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchFilterInputs {
    pub query: String,
    pub date_from: String,
    pub date_to: String,
    pub camera_make: String,
    pub camera_model: String,
    pub lens_model: String,
    pub folder_prefix: String,
    pub min_rating: i32,
    pub media_kind_index: i32,
    pub time_confidence_index: i32,
    pub include_offline: bool,
}

impl Default for SearchFilterInputs {
    fn default() -> Self {
        Self {
            query: String::new(),
            date_from: String::new(),
            date_to: String::new(),
            camera_make: String::new(),
            camera_model: String::new(),
            lens_model: String::new(),
            folder_prefix: String::new(),
            min_rating: 0,
            media_kind_index: 0,
            time_confidence_index: 0,
            include_offline: true,
        }
    }
}

/// Plain-data row pushed to `SearchView.results` (zero `RefCell` held across setters).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchResultDto {
    pub index: i32,
    pub file_name: String,
    pub folder_label: String,
    pub date_label: String,
    pub camera_label: String,
    pub rating: i32,
    pub is_offline: bool,
    pub is_cloud: bool,
}

/// Plain-data UI snapshot extracted before calling Slint `set_*` setters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchUiSnapshot {
    pub inputs: SearchFilterInputs,
    pub active_filter_count: i32,
    pub total_count: i32,
    pub searching: bool,
    pub status_message: String,
    pub status_is_error: bool,
    pub results: Vec<SearchResultDto>,
    pub has_more: bool,
}

/// Outcome sent back from `albumen-search-worker` to the UI thread.
pub(crate) enum SearchWorkerOutcome {
    Results {
        generation: u64,
        append: bool,
        result: Result<SearchPage, String>,
    },
    ResolvedOpen {
        result: Result<(PathBuf, bool, bool), String>,
    },
}

impl std::fmt::Debug for SearchWorkerOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Results {
                generation,
                append,
                result,
            } => f
                .debug_struct("Results")
                .field("generation", generation)
                .field("append", append)
                .field("ok", &result.is_ok())
                .finish(),
            Self::ResolvedOpen { result } => f
                .debug_struct("ResolvedOpen")
                .field("ok", &result.is_ok())
                .finish(),
        }
    }
}

pub(crate) type SearchDoneCallback = Arc<dyn Fn(SearchWorkerOutcome) + Send + Sync + 'static>;

enum SearchJob {
    Query {
        generation: u64,
        append: bool,
        query: SearchQuery,
    },
    ResolveOpen {
        file_id: FileId,
    },
}

#[derive(Default)]
struct SearchQueue {
    stop: bool,
    pending_query: Option<SearchJob>,
    opens: VecDeque<SearchJob>,
}

struct SearchWorkerHandle {
    state: Arc<(Mutex<SearchQueue>, Condvar)>,
    latest_gen: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl SearchWorkerHandle {
    fn spawn(
        index_db_path: Option<PathBuf>,
        locale: UiLocale,
        on_done: SearchDoneCallback,
    ) -> Self {
        let state = Arc::new((Mutex::new(SearchQueue::default()), Condvar::new()));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let shared = Arc::clone(&state);
        let gen_ref = Arc::clone(&latest_gen);

        let thread = thread::Builder::new()
            .name("albumen-search-worker".to_owned())
            .spawn(move || {
                loop {
                    let job = {
                        let (lock, cv) = &*shared;
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.opens.is_empty() && guard.pending_query.is_none() && !guard.stop
                        {
                            guard = match cv.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if let Some(open_job) = guard.opens.pop_front() {
                            open_job
                        } else if let Some(q) = guard.pending_query.take() {
                            q
                        } else if guard.stop {
                            break;
                        } else {
                            continue;
                        }
                    };

                    match job {
                        SearchJob::Query {
                            generation,
                            append,
                            query,
                        } => {
                            if generation < gen_ref.load(Ordering::Acquire) {
                                continue;
                            }
                            let res = match index_db_path.as_deref() {
                                None => Err(index_unavailable_msg(locale).to_owned()),
                                Some(p) if !p.is_file() => {
                                    Err(index_missing_msg(locale).to_owned())
                                }
                                Some(p) => {
                                    let run = SearchService::search(p, &query);
                                    run.map_err(|_| search_failed_msg(locale).to_owned())
                                }
                            };
                            if generation >= gen_ref.load(Ordering::Acquire) {
                                on_done(SearchWorkerOutcome::Results {
                                    generation,
                                    append,
                                    result: res,
                                });
                            }
                        }
                        SearchJob::ResolveOpen { file_id } => {
                            let res = match index_db_path.as_deref() {
                                None => Err(index_unavailable_msg(locale).to_owned()),
                                Some(p) => DedupeService::resolve_member_paths(p, &[file_id])
                                    .map_err(|_| resolve_failed_msg(locale).to_owned())
                                    .and_then(|mut list| {
                                        list.pop()
                                            .map(|r| (r.path, r.is_cloud_placeholder, r.is_online))
                                            .ok_or_else(|| resolve_failed_msg(locale).to_owned())
                                    }),
                            };
                            on_done(SearchWorkerOutcome::ResolvedOpen { result: res });
                        }
                    }
                }
            })
            .ok();

        Self {
            state,
            latest_gen,
            thread,
        }
    }

    fn bump_gen(&self) -> u64 {
        self.latest_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn submit_query(&self, generation: u64, append: bool, query: SearchQuery) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.pending_query = Some(SearchJob::Query {
                generation,
                append,
                query,
            });
            cv.notify_one();
        }
    }

    fn submit_open(&self, file_id: FileId) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.opens.push_back(SearchJob::ResolveOpen { file_id });
            cv.notify_one();
        }
    }

    fn shutdown(&mut self) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.stop = true;
            guard.pending_query = None;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
impl Drop for SearchWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
struct SearchWorkerConfig {
    index_db_path: Option<PathBuf>,
    on_done: SearchDoneCallback,
}

/// UI-thread state controller backing `SearchView`.
pub(crate) struct SearchController {
    locale: UiLocale,
    inputs: SearchFilterInputs,
    hits: Vec<SearchHitView>,
    total_count: u64,
    searching: bool,
    status_message: String,
    status_is_error: bool,
    generation: u64,
    worker_cfg: Option<SearchWorkerConfig>,
    worker: Option<SearchWorkerHandle>,
}

impl std::fmt::Debug for SearchController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchController")
            .field("locale", &self.locale)
            .field("active_filters", &self.active_filter_count())
            .field("hits_len", &self.hits.len())
            .field("total_count", &self.total_count)
            .field("searching", &self.searching)
            .field("generation", &self.generation)
            .field("has_worker", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl SearchController {
    pub(crate) fn new(locale: UiLocale) -> Self {
        Self {
            locale,
            inputs: SearchFilterInputs::default(),
            hits: Vec::new(),
            total_count: 0,
            searching: false,
            status_message: String::new(),
            status_is_error: false,
            generation: 0,
            worker_cfg: None,
            worker: None,
        }
    }

    pub(crate) fn configure_worker(
        &mut self,
        index_db_path: Option<PathBuf>,
        on_done: SearchDoneCallback,
    ) {
        self.worker_cfg = Some(SearchWorkerConfig {
            index_db_path,
            on_done,
        });
    }

    fn ensure_worker(&mut self) -> bool {
        if self.worker.is_none()
            && let Some(cfg) = self.worker_cfg.clone()
        {
            self.worker = Some(SearchWorkerHandle::spawn(
                cfg.index_db_path,
                self.locale,
                cfg.on_done,
            ));
        }
        self.worker.is_some()
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.shutdown();
        }
    }

    pub(crate) fn evict_paths(&mut self, paths: &[PathBuf]) {
        // Search hits store only relative paths. Requery across volumes to avoid basename collisions.
        if !paths.is_empty() && (self.searching || !self.hits.is_empty()) {
            self.hits.clear();
            self.total_count = 0;
            self.dispatch_search(false);
        }
    }

    pub(crate) fn set_query_text(&mut self, query: String) {
        self.inputs.query = query;
        self.dispatch_search(false);
    }

    pub(crate) fn update_filters(&mut self, inputs: SearchFilterInputs) {
        self.inputs = inputs;
        self.dispatch_search(false);
    }

    pub(crate) fn clear_filters(&mut self) {
        self.inputs = SearchFilterInputs::default();
        self.dispatch_search(false);
    }

    pub(crate) fn load_more(&mut self) {
        if self.searching || (self.hits.len() as u64) >= self.total_count {
            return;
        }
        self.dispatch_search(true);
    }

    pub(crate) fn refresh(&mut self) {
        if self.has_any_criteria() {
            self.dispatch_search(false);
        }
    }

    pub(crate) fn on_view_opened(&mut self) {
        if self.hits.is_empty() && !self.searching && self.has_any_criteria() {
            self.dispatch_search(false);
        }
    }

    pub(crate) fn request_open_result(&mut self, row_index: i32) {
        if row_index < 0 {
            return;
        }
        let Some(hit) = self.hits.get(row_index as usize) else {
            return;
        };
        if hit.is_cloud_placeholder {
            self.status_is_error = true;
            self.status_message = cloud_blocked_msg(self.locale).to_owned();
            return;
        }
        if hit.is_offline {
            self.status_is_error = true;
            self.status_message = offline_blocked_msg(self.locale).to_owned();
            return;
        }
        let file_id = hit.file_id;
        if self.ensure_worker()
            && let Some(worker) = self.worker.as_ref()
        {
            worker.submit_open(file_id);
        }
    }

    /// Applies worker outcome. Returns `Some(path)` when a local photo was
    /// resolved cleanly and is ready to open in `PhotoViewer`.
    pub(crate) fn apply_worker_outcome(&mut self, outcome: SearchWorkerOutcome) -> Option<PathBuf> {
        match outcome {
            SearchWorkerOutcome::Results {
                generation,
                append,
                result,
            } => {
                if generation < self.generation {
                    return None;
                }
                self.searching = false;
                match result {
                    Ok(page) => {
                        self.total_count = page.total_count;
                        if append {
                            self.hits.extend(page.hits);
                        } else {
                            self.hits = page.hits;
                        }
                        self.status_is_error = false;
                        self.status_message.clear();
                    }
                    Err(msg) => {
                        if !append {
                            self.hits.clear();
                            self.total_count = 0;
                        }
                        self.status_is_error = true;
                        self.status_message = msg;
                    }
                }
                None
            }
            SearchWorkerOutcome::ResolvedOpen { result } => match result {
                Ok((path, is_cloud, is_online)) => {
                    if is_cloud {
                        self.status_is_error = true;
                        self.status_message = cloud_blocked_msg(self.locale).to_owned();
                        None
                    } else if !is_online {
                        self.status_is_error = true;
                        self.status_message = offline_blocked_msg(self.locale).to_owned();
                        None
                    } else {
                        Some(path)
                    }
                }
                Err(msg) => {
                    self.status_is_error = true;
                    self.status_message = msg;
                    None
                }
            },
        }
    }

    pub(crate) fn active_filter_count(&self) -> usize {
        let mut n = 0;
        if !self.inputs.date_from.trim().is_empty() {
            n += 1;
        }
        if !self.inputs.date_to.trim().is_empty() {
            n += 1;
        }
        if !self.inputs.camera_make.trim().is_empty() {
            n += 1;
        }
        if !self.inputs.camera_model.trim().is_empty() {
            n += 1;
        }
        if !self.inputs.lens_model.trim().is_empty() {
            n += 1;
        }
        if !self.inputs.folder_prefix.trim().is_empty() {
            n += 1;
        }
        if self.inputs.min_rating > 0 {
            n += 1;
        }
        if self.inputs.media_kind_index > 0 {
            n += 1;
        }
        if self.inputs.time_confidence_index > 0 {
            n += 1;
        }
        if !self.inputs.include_offline {
            n += 1;
        }
        n
    }

    fn has_any_criteria(&self) -> bool {
        !self.inputs.query.trim().is_empty() || self.active_filter_count() > 0
    }

    fn dispatch_search(&mut self, append: bool) {
        if !self.has_any_criteria() {
            if let Some(worker) = self.worker.as_ref() {
                self.generation = worker.bump_gen();
            }
            self.hits.clear();
            self.total_count = 0;
            self.searching = false;
            self.status_is_error = false;
            self.status_message.clear();
            return;
        }

        let filter = match build_search_filter(self.locale, &self.inputs) {
            Ok(f) => f,
            Err(msg) => {
                if let Some(worker) = self.worker.as_ref() {
                    self.generation = worker.bump_gen();
                }
                self.searching = false;
                self.status_is_error = true;
                self.status_message = msg;
                return;
            }
        };

        let offset = if append { self.hits.len() } else { 0 };
        let query = SearchQuery {
            filter,
            offset,
            limit: SEARCH_PAGE_LIMIT,
        };
        if self.ensure_worker()
            && let Some(next_gen) = self.worker.as_ref().map(SearchWorkerHandle::bump_gen)
        {
            self.generation = next_gen;
            self.searching = true;
            self.status_is_error = false;
            self.status_message.clear();
            if let Some(worker) = self.worker.as_ref() {
                worker.submit_query(next_gen, append, query);
            }
        }
    }

    pub(crate) fn build_ui_snapshot(&self) -> SearchUiSnapshot {
        let results = self
            .hits
            .iter()
            .enumerate()
            .map(|(idx, hit)| SearchResultDto {
                index: idx.min(i32::MAX as usize) as i32,
                file_name: hit.file_name.clone(),
                folder_label: hit.folder_label.clone(),
                date_label: hit.date_label.clone(),
                camera_label: format_camera_label(hit),
                rating: i32::from(hit.rating.unwrap_or(0)).clamp(0, 5),
                is_offline: hit.is_offline,
                is_cloud: hit.is_cloud_placeholder,
            })
            .collect();
        let has_more = (self.hits.len() as u64) < self.total_count;
        let status_message = self.status_message.clone();

        SearchUiSnapshot {
            inputs: self.inputs.clone(),
            active_filter_count: self.active_filter_count().min(i32::MAX as usize) as i32,
            total_count: self.total_count.min(i32::MAX as u64) as i32,
            searching: self.searching,
            status_message,
            status_is_error: self.status_is_error,
            results,
            has_more,
        }
    }
}

pub(crate) fn build_search_filter(
    locale: UiLocale,
    inputs: &SearchFilterInputs,
) -> Result<SearchFilter, String> {
    let date_from_ms = SearchService::parse_date_start_ms(&inputs.date_from)
        .map_err(|_| invalid_date_msg(locale, true).to_owned())?;
    let date_to_ms = SearchService::parse_date_end_ms(&inputs.date_to)
        .map_err(|_| invalid_date_msg(locale, false).to_owned())?;
    if let (Some(from), Some(to)) = (date_from_ms, date_to_ms)
        && from > to
    {
        return Err(match locale {
            UiLocale::ZhCn => "起始日期不能晚于结束日期。".to_owned(),
            UiLocale::En => "Start date cannot be after end date.".to_owned(),
        });
    }

    let media_kind = match inputs.media_kind_index {
        1 => Some(MediaKind::Image),
        2 => Some(MediaKind::Video),
        3 => Some(MediaKind::LivePhoto),
        _ => None,
    };
    let min_time_source = match inputs.time_confidence_index {
        1 => Some(TimeSource::ExifLocalOnly),
        2 => Some(TimeSource::ExifWithOffset),
        _ => None,
    };
    let min_rating = if inputs.min_rating > 0 {
        Some(inputs.min_rating.clamp(1, 5) as i8)
    } else {
        None
    };
    let opt = |s: &str| {
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_owned())
        }
    };

    Ok(SearchFilter {
        text: opt(&inputs.query),
        date_from_ms,
        date_to_ms,
        camera_make: opt(&inputs.camera_make),
        camera_model: opt(&inputs.camera_model),
        lens_model: opt(&inputs.lens_model),
        folder_prefix: opt(&inputs.folder_prefix),
        min_rating,
        media_kind,
        min_time_source,
        include_offline: inputs.include_offline,
    })
}

fn format_camera_label(hit: &SearchHitView) -> String {
    let mut parts = Vec::with_capacity(2);
    if let Some(model) = hit.camera_model.as_deref().filter(|s| !s.is_empty()) {
        parts.push(model);
    } else if let Some(make) = hit.camera_make.as_deref().filter(|s| !s.is_empty()) {
        parts.push(make);
    }
    if let Some(lens) = hit.lens_model.as_deref().filter(|s| !s.is_empty()) {
        parts.push(lens);
    }
    parts.join(" · ")
}

const fn invalid_date_msg(locale: UiLocale, is_from: bool) -> &'static str {
    match (locale, is_from) {
        (UiLocale::ZhCn, true) => "起始日期无效（请使用 YYYY-MM-DD 格式）。",
        (UiLocale::ZhCn, false) => "结束日期无效（请使用 YYYY-MM-DD 格式）。",
        (UiLocale::En, true) => "Invalid start date (expected YYYY-MM-DD).",
        (UiLocale::En, false) => "Invalid end date (expected YYYY-MM-DD).",
    }
}

const fn index_unavailable_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "图库索引不可用。",
        UiLocale::En => "Library index is unavailable.",
    }
}

const fn index_missing_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "尚未建立图库索引，请先扫描图库文件夹。",
        UiLocale::En => "Library index has not been created yet; scan folders first.",
    }
}

const fn search_failed_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "搜索失败，请检查图库索引状态后重试。",
        UiLocale::En => "Search failed; check the library index and try again.",
    }
}

const fn resolve_failed_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "无法解析所选文件的本地路径。",
        UiLocale::En => "Could not resolve the local path for the selected item.",
    }
}

const fn cloud_blocked_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "云端占位文件不会自动下载，请先在磁盘上下载后再打开。",
        UiLocale::En => "Cloud placeholder files are not auto-downloaded; download first to open.",
    }
}

const fn offline_blocked_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "该文件位于离线驱动器上，当前无法打开。",
        UiLocale::En => "This item is on an offline drive and cannot be opened right now.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dates_and_inverted_ranges() {
        let mut inputs = SearchFilterInputs {
            date_from: "2025-02-29".to_owned(),
            ..SearchFilterInputs::default()
        };
        assert!(build_search_filter(UiLocale::En, &inputs).is_err());

        inputs.date_from = "2026-06-01".to_owned();
        inputs.date_to = "2026-05-01".to_owned();
        assert!(build_search_filter(UiLocale::ZhCn, &inputs).is_err());

        inputs.date_to = "2026-06-30".to_owned();
        let f = build_search_filter(UiLocale::En, &inputs).unwrap();
        assert!(f.date_from_ms.unwrap() < f.date_to_ms.unwrap());
    }

    #[test]
    fn maps_filter_indices_and_counts_active_filters() {
        let inputs = SearchFilterInputs {
            query: "kyoto".to_owned(),
            camera_model: "X-T5".to_owned(),
            min_rating: 4,
            media_kind_index: 3,
            time_confidence_index: 2,
            include_offline: false,
            ..SearchFilterInputs::default()
        };
        let f = build_search_filter(UiLocale::En, &inputs).unwrap();
        assert_eq!(f.media_kind, Some(MediaKind::LivePhoto));
        assert_eq!(f.min_time_source, Some(TimeSource::ExifWithOffset));
        assert_eq!(f.min_rating, Some(4));
        assert!(!f.include_offline);

        let mut ctrl = SearchController::new(UiLocale::En);
        ctrl.inputs = inputs;
        assert_eq!(ctrl.active_filter_count(), 5);
    }

    #[test]
    fn preserves_full_64bit_file_ids_without_truncation() {
        let large_id = FileId(i64::from(i32::MAX) + 42);
        let mut ctrl = SearchController::new(UiLocale::En);
        ctrl.hits.push(SearchHitView {
            file_id: large_id,
            content_hash: None,
            file_name: "big.jpg".to_owned(),
            folder_label: "2026".to_owned(),
            rel_path: "2026/big.jpg".to_owned(),
            date_label: "2026-01-01".to_owned(),
            media_kind: MediaKind::Image,
            is_offline: false,
            is_cloud_placeholder: false,
            is_favorite: false,
            title: None,
            camera_make: None,
            camera_model: None,
            lens_model: None,
            rating: Some(5),
        });
        assert_eq!(ctrl.hits[0].file_id, large_id);
        let snap = ctrl.build_ui_snapshot();
        assert_eq!(snap.results.len(), 1);
        assert_eq!(snap.results[0].index, 0);
        assert_eq!(snap.results[0].rating, 5);
    }
}
