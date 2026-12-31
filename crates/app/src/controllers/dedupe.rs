//! UI-thread controller backing `ui/pages/dedupe-view.slint` (M3 Wave 2c).
//!
//! * Lazy-spawns a single persistent `albumen-dedupe-worker` thread on the first
//!   scan/preview/recycle action (never spawned during `--smoke-test` / `--bench-grid`).
//! * Maps `(group_index, member_index)` strictly to full 64-bit [`FileId`]s.
//! * Enforces keep-best & cloud/offline safety: kept copies, cloud placeholders,
//!   and offline items can never be marked for Recycle Bin.
//! * Sends confirmed selections strictly to the OS Recycle Bin (preserving
//!   `ContentHash`-linked album/favorite entries in `library.db`).
#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use albumen_core_api::closing::Unwritten;
use albumen_core_api::dedupe::{DedupeService, DuplicateGroupView, KeepBestPolicy};
use albumen_core_api::model::{FileId, FileStatus};
use albumen_core_api::similar::{MAX_HAMMING_THRESHOLD, SimilarKeepCluster, SimilarService};

use crate::format::{UiLocale, format_count_number};
use crate::worker::{JobQueue, Worker};

/// Active tab inside `DedupeView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DedupeTabMode {
    #[default]
    Exact,
    Similar,
}

/// Internal member record retaining the full 64-bit [`FileId`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct MemberState {
    file_id: FileId,
    file_name: String,
    folder_label: String,
    dims_label: String,
    size_bytes: u64,
    size_label: String,
    date_label: String,
    distance: u32,
    is_kept: bool,
    is_cloud: bool,
    is_offline: bool,
}

impl MemberState {
    const fn can_recycle(&self) -> bool {
        !self.is_kept && !self.is_cloud && !self.is_offline
    }
}

/// Internal group record backing `DedupeView.groups`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupState {
    title: String,
    summary: String,
    base_file_size: u64,
    members: Vec<MemberState>,
}

impl GroupState {
    fn reclaimable_bytes(&self) -> u64 {
        if self.base_file_size == 0 {
            return 0;
        }
        self.members
            .iter()
            .filter(|m| !m.is_kept)
            .fold(0u64, |acc, m| {
                acc.saturating_add(if m.size_bytes > 0 {
                    m.size_bytes
                } else {
                    self.base_file_size
                })
            })
    }
}

/// Plain-data member DTO pushed to `DedupeView`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DedupeMemberDto {
    pub file_id: FileId,
    pub file_name: String,
    pub folder_label: String,
    pub dims_label: String,
    pub size_label: String,
    pub date_label: String,
    pub distance: i32,
    pub is_kept: bool,
    pub is_selected: bool,
    pub is_cloud: bool,
    pub is_offline: bool,
    pub can_recycle: bool,
}

/// Plain-data group DTO pushed to `DedupeView`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DedupeGroupDto {
    pub title: String,
    pub summary: String,
    pub reclaimable_label: String,
    pub members: Vec<DedupeMemberDto>,
}

/// Plain-data UI snapshot dropped from `RefCell` before Slint setters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DedupeUiSnapshot {
    pub mode: DedupeTabMode,
    pub threshold: i32,
    pub include_offline: bool,
    pub scanning: bool,
    pub total_groups: i32,
    pub selected_recycle_count: i32,
    pub total_reclaimable_label: String,
    pub confirm_target_label: String,
    pub status_message: String,
    pub status_is_error: bool,
    pub groups: Vec<DedupeGroupDto>,
}

/// Outcome sent back from `albumen-dedupe-worker` to the UI thread.
pub(crate) enum DedupeWorkerOutcome {
    ExactScanned {
        generation: u64,
        result: Result<Vec<DuplicateGroupView>, String>,
    },
    SimilarScanned {
        generation: u64,
        result: Result<Vec<GroupState>, String>,
    },
    ResolvedPreview {
        result: Result<(PathBuf, bool, bool), String>,
    },
    Recycled {
        recycled_paths: Vec<PathBuf>,
        status_message: String,
        status_is_error: bool,
        should_rescan: bool,
    },
}

impl std::fmt::Debug for DedupeWorkerOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExactScanned { result, .. } => f
                .debug_struct("ExactScanned")
                .field("ok", &result.is_ok())
                .finish(),
            Self::SimilarScanned { result, .. } => f
                .debug_struct("SimilarScanned")
                .field("ok", &result.is_ok())
                .finish(),
            Self::ResolvedPreview { result } => f
                .debug_struct("ResolvedPreview")
                .field("ok", &result.is_ok())
                .finish(),
            Self::Recycled {
                recycled_paths,
                status_is_error,
                should_rescan,
                ..
            } => f
                .debug_struct("Recycled")
                .field("recycled_count", &recycled_paths.len())
                .field("status_is_error", status_is_error)
                .field("should_rescan", should_rescan)
                .finish(),
        }
    }
}

pub(crate) type DedupeDoneCallback = Arc<dyn Fn(DedupeWorkerOutcome) + Send + Sync + 'static>;

enum DedupeJob {
    ScanExact {
        generation: u64,
        include_offline: bool,
    },
    ScanSimilar {
        generation: u64,
        include_offline: bool,
        threshold: u32,
    },
    ResolvePreview {
        file_id: FileId,
    },
    Recycle {
        pairs: Vec<(FileId, FileId)>,
        mode: DedupeTabMode,
        unwritten: Unwritten,
    },
}

impl DedupeJob {
    const fn is_scan(&self) -> bool {
        matches!(self, Self::ScanExact { .. } | Self::ScanSimilar { .. })
    }
}

/// Only the latest scan matters. A confirmed recycle still runs on shutdown.
#[derive(Default)]
struct DedupeQueue(VecDeque<DedupeJob>);

impl DedupeQueue {
    fn push(&mut self, job: DedupeJob) {
        if job.is_scan() {
            self.0.retain(|queued| !queued.is_scan());
        }
        self.0.push_back(job);
    }
}

impl JobQueue for DedupeQueue {
    type Job = DedupeJob;

    fn pop(&mut self) -> Option<DedupeJob> {
        self.0.pop_front()
    }

    fn discard_on_shutdown(&mut self) {
        self.0
            .retain(|job| matches!(job, DedupeJob::Recycle { .. }));
    }
}

fn execute_dedupe_job(
    index_db_path: Option<&std::path::Path>,
    locale: UiLocale,
    job: DedupeJob,
) -> DedupeWorkerOutcome {
    match job {
        DedupeJob::ScanExact {
            generation,
            include_offline,
        } => {
            let res = match index_db_path {
                None => Err(index_unavailable_msg(locale).to_owned()),
                Some(p) if !p.is_file() => Err(index_missing_msg(locale).to_owned()),
                Some(p) => DedupeService::find_duplicates(
                    p,
                    include_offline,
                    KeepBestPolicy::HighestResThenShortestCleanPath,
                )
                .map_err(|_| scan_failed_msg(locale).to_owned()),
            };
            DedupeWorkerOutcome::ExactScanned {
                generation,
                result: res,
            }
        }
        DedupeJob::ScanSimilar {
            generation,
            include_offline,
            threshold,
        } => {
            let res = match index_db_path {
                None => Err(index_unavailable_msg(locale).to_owned()),
                Some(p) if !p.is_file() => Err(index_missing_msg(locale).to_owned()),
                Some(p) => run_similar_scan(p, include_offline, threshold, locale),
            };
            DedupeWorkerOutcome::SimilarScanned {
                generation,
                result: res,
            }
        }
        DedupeJob::ResolvePreview { file_id } => {
            let res = match index_db_path {
                None => Err(index_unavailable_msg(locale).to_owned()),
                Some(p) => DedupeService::resolve_member_paths(p, &[file_id])
                    .map_err(|_| resolve_failed_msg(locale).to_owned())
                    .and_then(|mut list| {
                        list.pop()
                            .map(|r| (r.path, r.is_cloud_placeholder, r.is_online))
                            .ok_or_else(|| resolve_failed_msg(locale).to_owned())
                    }),
            };
            DedupeWorkerOutcome::ResolvedPreview { result: res }
        }
        DedupeJob::Recycle {
            pairs,
            mode,
            unwritten,
        } => {
            let outcome = run_recycle_job(index_db_path, &pairs, mode, locale);
            drop(unwritten);
            outcome
        }
    }
}

fn run_similar_scan(
    index_db_path: &std::path::Path,
    include_offline: bool,
    threshold: u32,
    locale: UiLocale,
) -> Result<Vec<GroupState>, String> {
    let clusters =
        SimilarService::find_similar_from_index(index_db_path, include_offline, threshold)
            .map_err(|_| scan_failed_msg(locale).to_owned())?;
    let mut all_ids = Vec::new();
    for c in &clusters {
        for m in &c.members {
            all_ids.push(m.file_id);
        }
    }
    let resolved: HashMap<FileId, _> = DedupeService::resolve_member_paths(index_db_path, &all_ids)
        .map_err(|_| scan_failed_msg(locale).to_owned())?
        .into_iter()
        .map(|r| (r.file_id, r))
        .collect();
    Ok(build_similar_group_states(&clusters, &resolved, locale))
}

fn build_similar_group_states(
    clusters: &[SimilarKeepCluster],
    resolved: &HashMap<FileId, albumen_core_api::dedupe::ResolvedDuplicatePath>,
    locale: UiLocale,
) -> Vec<GroupState> {
    clusters
        .iter()
        .enumerate()
        .map(|(gi, cluster)| {
            let members: Vec<MemberState> = cluster
                .members
                .iter()
                .map(|m| {
                    let info = resolved.get(&m.file_id);
                    let file_name = info
                        .map(|r| r.file_name.clone())
                        .unwrap_or_else(|| format!("#{}", m.file_id.0));
                    let folder_label = info
                        .and_then(|r| {
                            r.rel_path
                                .rsplit_once('/')
                                .map(|(folder, _)| folder.to_owned())
                        })
                        .unwrap_or_default();
                    let is_cloud =
                        m.is_cloud_placeholder || info.is_some_and(|r| r.is_cloud_placeholder);
                    let is_offline = info.is_none_or(|r| !r.is_online);
                    MemberState {
                        file_id: m.file_id,
                        file_name,
                        folder_label,
                        dims_label: String::new(),
                        size_bytes: 0,
                        size_label: String::new(),
                        date_label: String::new(),
                        distance: m.distance_to_keep,
                        is_kept: m.is_recommended_keep,
                        is_cloud,
                        is_offline,
                    }
                })
                .collect();
            let count = members.len();
            let title = group_title(locale, DedupeTabMode::Similar, gi);
            let summary = group_summary(locale, DedupeTabMode::Similar, count, 0);
            GroupState {
                title,
                summary,
                base_file_size: 0,
                members,
            }
        })
        .collect()
}

fn run_recycle_job(
    index_db_path: Option<&std::path::Path>,
    pairs: &[(FileId, FileId)],
    mode: DedupeTabMode,
    locale: UiLocale,
) -> DedupeWorkerOutcome {
    let Some(p) = index_db_path else {
        return DedupeWorkerOutcome::Recycled {
            recycled_paths: Vec::new(),
            status_message: index_unavailable_msg(locale).to_owned(),
            status_is_error: true,
            should_rescan: false,
        };
    };
    if pairs.is_empty() {
        return DedupeWorkerOutcome::Recycled {
            recycled_paths: Vec::new(),
            status_message: nothing_selected_msg(locale).to_owned(),
            status_is_error: true,
            should_rescan: false,
        };
    }

    let resolved =
        match DedupeService::resolve_recycle_pairs(p, pairs, mode == DedupeTabMode::Exact) {
            Ok(list) => list,
            Err(_) => {
                return DedupeWorkerOutcome::Recycled {
                    recycled_paths: Vec::new(),
                    status_message: resolve_failed_msg(locale).to_owned(),
                    status_is_error: true,
                    should_rescan: false,
                };
            }
        };

    let (mut safe_ids, mut safe_paths): (Vec<_>, Vec<_>) = resolved.into_iter().unzip();
    if safe_paths.is_empty() {
        return DedupeWorkerOutcome::Recycled {
            recycled_paths: Vec::new(),
            status_message: no_recyclable_msg(locale).to_owned(),
            status_is_error: true,
            should_rescan: false,
        };
    }

    let count = safe_paths.len();
    // The movie of a Live Photo must not stay behind as a video without its photo.
    let movies = DedupeService::live_movies(p, &safe_ids).unwrap_or_default();
    for movie in movies.into_values() {
        if movie.is_online && !movie.is_cloud_placeholder {
            safe_ids.push(movie.file_id);
            safe_paths.push(movie.path);
        }
    }

    match DedupeService::recycle_duplicates(&safe_paths) {
        Ok(()) => {
            let skipped = pairs.len() - count;
            let failed = DedupeService::mark_missing(p, &safe_ids).is_err();
            let status_message = match (locale, failed) {
                (UiLocale::ZhCn, false) => format!(
                    "已移入回收站 {count} 项，跳过 {skipped} 项。可从回收站恢复。"
                ),
                (UiLocale::En, false) => format!(
                    "Moved {count}, skipped {skipped}. Restore from the Recycle Bin."
                ),
                (UiLocale::ZhCn, true) => format!(
                    "已移入回收站 {count} 项，跳过 {skipped} 项。索引更新失败，请重新扫描。"
                ),
                (UiLocale::En, true) => format!(
                    "Moved {count}, skipped {skipped}. Index update failed. Rescan the library."
                ),
            };
            DedupeWorkerOutcome::Recycled {
                recycled_paths: safe_paths,
                status_message,
                status_is_error: failed,
                should_rescan: true,
            }
        }
        Err(_) => DedupeWorkerOutcome::Recycled {
            recycled_paths: Vec::new(),
            status_message: match locale {
                UiLocale::ZhCn => "移至回收站失败，未执行永久删除。".to_owned(),
                UiLocale::En => {
                    "Failed to move files to the Recycle Bin; check the Recycle Bin for partial moves.".to_owned()
                }
            },
            status_is_error: true,
            should_rescan: false,
        },
    }
}

/// UI-thread state controller backing `DedupeView`.
pub(crate) struct DedupeController {
    locale: UiLocale,
    mode: DedupeTabMode,
    threshold: u32,
    include_offline: bool,
    scanning: bool,
    generation: u64,
    preserve_status_once: bool,
    groups: Vec<GroupState>,
    selected_file_ids: BTreeSet<FileId>,
    status_message: String,
    status_is_error: bool,
    index_db_path: Option<PathBuf>,
    on_done: Option<DedupeDoneCallback>,
    worker: Option<Worker<DedupeQueue>>,
}

impl std::fmt::Debug for DedupeController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DedupeController")
            .field("locale", &self.locale)
            .field("mode", &self.mode)
            .field("threshold", &self.threshold)
            .field("include_offline", &self.include_offline)
            .field("scanning", &self.scanning)
            .field("group_count", &self.groups.len())
            .field("selected_count", &self.selected_file_ids.len())
            .field("has_worker", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl DedupeController {
    pub(crate) fn set_locale(&mut self, locale: UiLocale) {
        if self.locale == locale {
            return;
        }
        self.locale = locale;
        for (gi, group) in self.groups.iter_mut().enumerate() {
            group.title = group_title(locale, self.mode, gi);
            group.summary =
                group_summary(locale, self.mode, group.members.len(), group.base_file_size);
        }
    }

    pub(crate) fn new(locale: UiLocale, index_db_path: Option<PathBuf>) -> Self {
        Self {
            locale,
            mode: DedupeTabMode::Exact,
            threshold: 6,
            include_offline: false,
            scanning: false,
            generation: 0,
            preserve_status_once: false,
            groups: Vec::new(),
            selected_file_ids: BTreeSet::new(),
            status_message: String::new(),
            status_is_error: false,
            index_db_path,
            on_done: None,
            worker: None,
        }
    }

    pub(crate) fn configure_worker(&mut self, on_done: DedupeDoneCallback) {
        self.on_done = Some(on_done);
    }

    fn ensure_worker(&mut self) -> bool {
        if self.worker.is_none()
            && let Some(cb) = self.on_done.clone()
        {
            let index = self.index_db_path.clone();
            let locale = self.locale;
            self.worker = Some(Worker::spawn("albumen-dedupe-worker", move || {
                move |job| cb(execute_dedupe_job(index.as_deref(), locale, job))
            }));
        }
        self.worker.is_some()
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.shutdown();
        }
    }

    pub(crate) fn set_mode(&mut self, mode: DedupeTabMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.groups.clear();
        self.selected_file_ids.clear();
        self.status_is_error = false;
        self.status_message.clear();
        self.request_scan();
    }

    pub(crate) fn set_threshold(&mut self, raw: i32) {
        let clamped = raw.clamp(0, MAX_HAMMING_THRESHOLD as i32) as u32;
        if self.threshold == clamped {
            return;
        }
        self.threshold = clamped;
        if self.mode == DedupeTabMode::Similar {
            self.request_scan();
        }
    }

    pub(crate) fn set_include_offline(&mut self, include: bool) {
        if self.include_offline == include {
            return;
        }
        self.include_offline = include;
        self.request_scan();
    }

    /// Looks for duplicates when the page is opened for the first time.
    pub(crate) fn scan_if_needed(&mut self) {
        if !self.scanning && self.groups.is_empty() {
            self.request_scan();
        }
    }

    pub(crate) fn request_scan(&mut self) {
        if !self.ensure_worker() {
            return;
        }
        self.scanning = true;
        self.generation = self.generation.saturating_add(1);
        self.preserve_status_once = false;
        self.status_is_error = false;
        self.status_message = match self.locale {
            UiLocale::ZhCn => "正在扫描图库…".to_owned(),
            UiLocale::En => "Scanning library…".to_owned(),
        };
        let job = match self.mode {
            DedupeTabMode::Exact => DedupeJob::ScanExact {
                generation: self.generation,
                include_offline: self.include_offline,
            },
            DedupeTabMode::Similar => DedupeJob::ScanSimilar {
                generation: self.generation,
                include_offline: self.include_offline,
                threshold: self.threshold,
            },
        };
        if let Some(worker) = self.worker.as_ref() {
            worker.submit(|queue| queue.push(job));
        }
    }

    pub(crate) fn keep_member_clicked(&mut self, group_idx: i32, member_idx: i32) {
        if group_idx < 0 || member_idx < 0 {
            return;
        }
        let Some(group) = self.groups.get_mut(group_idx as usize) else {
            return;
        };
        let mi = member_idx as usize;
        if mi >= group.members.len() {
            return;
        }
        if (group.members[mi].is_cloud || group.members[mi].is_offline)
            && group.members.iter().any(|m| !m.is_cloud && !m.is_offline)
        {
            self.status_is_error = true;
            self.status_message = match self.locale {
                UiLocale::ZhCn => "请保留一份本地可用的副本。",
                UiLocale::En => "Keep an available local copy.",
            }
            .to_owned();
            return;
        }
        for (i, m) in group.members.iter_mut().enumerate() {
            if i == mi {
                m.is_kept = true;
                self.selected_file_ids.remove(&m.file_id);
            } else {
                m.is_kept = false;
            }
        }
    }

    pub(crate) fn toggle_recycle_clicked(&mut self, group_idx: i32, member_idx: i32) {
        if group_idx < 0 || member_idx < 0 {
            return;
        }
        let Some(member) = self
            .groups
            .get(group_idx as usize)
            .and_then(|g| g.members.get(member_idx as usize))
        else {
            return;
        };
        if !member.can_recycle() {
            self.status_is_error = true;
            self.status_message = if member.is_kept {
                match self.locale {
                    UiLocale::ZhCn => "不能将标记为“保留”的副本移至回收站。".to_owned(),
                    UiLocale::En => "Cannot recycle the copy marked Keep.".to_owned(),
                }
            } else if member.is_cloud {
                cloud_blocked_msg(self.locale).to_owned()
            } else {
                offline_blocked_msg(self.locale).to_owned()
            };
            return;
        }
        self.status_is_error = false;
        self.status_message.clear();
        if !self.selected_file_ids.remove(&member.file_id) {
            self.selected_file_ids.insert(member.file_id);
        }
    }

    pub(crate) fn auto_select_duplicates(&mut self) {
        self.selected_file_ids.clear();
        for group in &self.groups {
            for member in &group.members {
                if member.can_recycle() {
                    self.selected_file_ids.insert(member.file_id);
                }
            }
        }
        self.status_is_error = false;
        self.status_message.clear();
    }

    pub(crate) fn clear_selection(&mut self) {
        self.selected_file_ids.clear();
    }

    /// The photos of a group, in the order in which they are shown.
    pub(crate) fn members(&self, group: i32) -> Vec<FileId> {
        let group = usize::try_from(group).ok().and_then(|g| self.groups.get(g));
        group.map_or_else(Vec::new, |g| g.members.iter().map(|m| m.file_id).collect())
    }

    pub(crate) fn request_preview(&mut self, group_idx: i32, member_idx: i32) {
        if group_idx < 0 || member_idx < 0 {
            return;
        }
        let Some(member) = self
            .groups
            .get(group_idx as usize)
            .and_then(|g| g.members.get(member_idx as usize))
        else {
            return;
        };
        if member.is_cloud {
            self.status_is_error = true;
            self.status_message = cloud_blocked_msg(self.locale).to_owned();
            return;
        }
        if member.is_offline {
            self.status_is_error = true;
            self.status_message = offline_blocked_msg(self.locale).to_owned();
            return;
        }
        let id = member.file_id;
        if self.ensure_worker()
            && let Some(worker) = self.worker.as_ref()
        {
            worker.submit(|queue| queue.push(DedupeJob::ResolvePreview { file_id: id }));
        }
    }

    pub(crate) fn request_recycle_selected(&mut self) {
        if self.scanning {
            return;
        }
        let mut pairs = Vec::new();
        for group in &self.groups {
            let Some(keep) = group
                .members
                .iter()
                .find(|m| m.is_kept && !m.is_cloud && !m.is_offline)
            else {
                continue;
            };
            for m in &group.members {
                if m.can_recycle() && self.selected_file_ids.contains(&m.file_id) {
                    pairs.push((m.file_id, keep.file_id));
                }
            }
        }
        if pairs.is_empty() {
            self.status_is_error = true;
            self.status_message = nothing_selected_msg(self.locale).to_owned();
            return;
        }
        if self.ensure_worker()
            && let Some(worker) = self.worker.as_ref()
        {
            self.scanning = true;
            worker.submit(|queue| {
                queue.push(DedupeJob::Recycle {
                    pairs,
                    mode: self.mode,
                    unwritten: Unwritten::new(),
                })
            });
        }
    }

    /// Applies worker outcome. Returns `(preview_path, recycled_paths)`.
    pub(crate) fn apply_worker_outcome(
        &mut self,
        outcome: DedupeWorkerOutcome,
    ) -> (Option<PathBuf>, Vec<PathBuf>) {
        match outcome {
            DedupeWorkerOutcome::ExactScanned { generation, result } => {
                if generation != self.generation {
                    return (None, Vec::new());
                }
                let preserve = std::mem::take(&mut self.preserve_status_once);
                self.scanning = false;
                self.selected_file_ids.clear();
                match result {
                    Ok(views) => {
                        self.groups = views
                            .into_iter()
                            .enumerate()
                            .map(|(gi, g)| build_exact_group_state(gi, g, self.locale))
                            .collect();
                        if !preserve {
                            self.status_is_error = false;
                            self.status_message.clear();
                        }
                    }
                    Err(msg) => {
                        self.groups.clear();
                        self.status_is_error = true;
                        self.status_message = msg;
                    }
                }
                (None, Vec::new())
            }
            DedupeWorkerOutcome::SimilarScanned { generation, result } => {
                if generation != self.generation {
                    return (None, Vec::new());
                }
                let preserve = std::mem::take(&mut self.preserve_status_once);
                self.scanning = false;
                self.selected_file_ids.clear();
                match result {
                    Ok(groups) => {
                        self.groups = groups;
                        if !preserve {
                            self.status_is_error = false;
                            self.status_message.clear();
                        }
                    }
                    Err(msg) => {
                        self.groups.clear();
                        self.status_is_error = true;
                        self.status_message = msg;
                    }
                }
                (None, Vec::new())
            }
            DedupeWorkerOutcome::ResolvedPreview { result } => match result {
                Ok((path, is_cloud, is_online)) => {
                    if is_cloud {
                        self.status_is_error = true;
                        self.status_message = cloud_blocked_msg(self.locale).to_owned();
                        (None, Vec::new())
                    } else if !is_online {
                        self.status_is_error = true;
                        self.status_message = offline_blocked_msg(self.locale).to_owned();
                        (None, Vec::new())
                    } else {
                        (Some(path), Vec::new())
                    }
                }
                Err(msg) => {
                    self.status_is_error = true;
                    self.status_message = msg;
                    (None, Vec::new())
                }
            },
            DedupeWorkerOutcome::Recycled {
                recycled_paths,
                status_message,
                status_is_error,
                should_rescan,
            } => {
                self.scanning = false;
                self.selected_file_ids.clear();
                self.status_message = status_message.clone();
                self.status_is_error = status_is_error;
                if should_rescan {
                    self.request_scan();
                    // Keep the completion toast visible across the follow-up rescan.
                    self.status_message = status_message;
                    self.status_is_error = status_is_error;
                    self.preserve_status_once = true;
                }
                (None, recycled_paths)
            }
        }
    }

    pub(crate) fn build_ui_snapshot(&self) -> DedupeUiSnapshot {
        let mut total_reclaimable = 0u64;
        let mut selected_bytes = 0u64;
        let mut selected_names = Vec::new();

        let groups: Vec<DedupeGroupDto> = self
            .groups
            .iter()
            .map(|group| {
                let reclaim = group.reclaimable_bytes();
                total_reclaimable = total_reclaimable.saturating_add(reclaim);
                let members: Vec<DedupeMemberDto> = group
                    .members
                    .iter()
                    .map(|m| {
                        let is_selected =
                            m.can_recycle() && self.selected_file_ids.contains(&m.file_id);
                        if is_selected {
                            selected_bytes = selected_bytes.saturating_add(m.size_bytes);
                            if selected_names.len() < 3 {
                                selected_names.push(m.file_name.as_str());
                            }
                        }
                        DedupeMemberDto {
                            file_id: m.file_id,
                            file_name: m.file_name.clone(),
                            folder_label: m.folder_label.clone(),
                            dims_label: m.dims_label.clone(),
                            size_label: m.size_label.clone(),
                            date_label: m.date_label.clone(),
                            distance: m.distance.min(i32::MAX as u32) as i32,
                            is_kept: m.is_kept,
                            is_selected,
                            is_cloud: m.is_cloud,
                            is_offline: m.is_offline,
                            can_recycle: m.can_recycle(),
                        }
                    })
                    .collect();
                DedupeGroupDto {
                    title: group.title.clone(),
                    summary: group.summary.clone(),
                    reclaimable_label: if reclaim > 0 {
                        format_bytes_si(reclaim)
                    } else {
                        String::new()
                    },
                    members,
                }
            })
            .collect();

        let selected_count = self
            .groups
            .iter()
            .flat_map(|g| g.members.iter())
            .filter(|m| m.can_recycle() && self.selected_file_ids.contains(&m.file_id))
            .count();

        let confirm_target_label = if selected_count == 0 {
            String::new()
        } else {
            let names = selected_names.join(", ");
            let extra = selected_count.saturating_sub(selected_names.len());
            let size_part = if selected_bytes > 0 {
                format!(" ({})", format_bytes_si(selected_bytes))
            } else {
                String::new()
            };
            match (self.locale, extra > 0) {
                (UiLocale::ZhCn, true) => {
                    format!("{selected_count} 个文件{size_part}：{names} 等另外 {extra} 个")
                }
                (UiLocale::ZhCn, false) => format!("{selected_count} 个文件{size_part}：{names}"),
                (UiLocale::En, true) => {
                    format!("{selected_count} file(s){size_part}: {names} and {extra} more")
                }
                (UiLocale::En, false) => format!("{selected_count} file(s){size_part}: {names}"),
            }
        };

        DedupeUiSnapshot {
            mode: self.mode,
            threshold: self.threshold as i32,
            include_offline: self.include_offline,
            scanning: self.scanning,
            total_groups: self.groups.len().min(i32::MAX as usize) as i32,
            selected_recycle_count: selected_count.min(i32::MAX as usize) as i32,
            total_reclaimable_label: if total_reclaimable > 0 {
                format_bytes_si(total_reclaimable)
            } else {
                String::new()
            },
            confirm_target_label,
            status_message: self.status_message.clone(),
            status_is_error: self.status_is_error,
            groups,
        }
    }
}

fn build_exact_group_state(gi: usize, view: DuplicateGroupView, locale: UiLocale) -> GroupState {
    let members: Vec<MemberState> = view
        .members
        .into_iter()
        .map(|m| {
            let dims_label = match (m.width, m.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w}×{h}"),
                _ => String::new(),
            };
            MemberState {
                file_id: m.file_id,
                file_name: m.file_name,
                folder_label: m.folder_label,
                dims_label,
                size_bytes: m.file_size,
                size_label: format_bytes_si(m.file_size),
                date_label: if m.has_exif_time {
                    "EXIF".to_owned()
                } else {
                    String::new()
                },
                distance: 0,
                is_kept: m.suggested_keep,
                is_cloud: m.is_cloud_placeholder,
                is_offline: !m.is_online || m.status != FileStatus::Online,
            }
        })
        .collect();
    let count = members.len();
    let title = group_title(locale, DedupeTabMode::Exact, gi);
    let summary = group_summary(locale, DedupeTabMode::Exact, count, view.file_size);
    GroupState {
        title,
        summary,
        base_file_size: view.file_size,
        members,
    }
}

fn group_title(locale: UiLocale, mode: DedupeTabMode, gi: usize) -> String {
    match (locale, mode) {
        (UiLocale::ZhCn, DedupeTabMode::Exact) => format!("重复组 #{}", gi + 1),
        (UiLocale::En, DedupeTabMode::Exact) => format!("Duplicate Group #{}", gi + 1),
        (UiLocale::ZhCn, DedupeTabMode::Similar) => format!("相似组 #{}", gi + 1),
        (UiLocale::En, DedupeTabMode::Similar) => format!("Similar Group #{}", gi + 1),
    }
}

fn group_summary(locale: UiLocale, mode: DedupeTabMode, count: usize, file_size: u64) -> String {
    match (locale, mode) {
        (UiLocale::ZhCn, DedupeTabMode::Exact) => format!(
            "{} 个副本 · 单文件 {}",
            format_count_number(count as u64),
            format_bytes_si(file_size)
        ),
        (UiLocale::En, DedupeTabMode::Exact) => format!(
            "{} copies · {} each",
            format_count_number(count as u64),
            format_bytes_si(file_size)
        ),
        (UiLocale::ZhCn, DedupeTabMode::Similar) => format!("{count} 张照片"),
        (UiLocale::En, DedupeTabMode::Similar) => format!("{count} photos"),
    }
}

/// Decimal SI byte formatting (`KB`, `MB`, `GB`) per project convention.
pub(crate) fn format_bytes_si(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.0} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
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

const fn scan_failed_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "重复文件扫描失败，请检查图库索引后重试。",
        UiLocale::En => "Duplicate scan failed; check the library index and try again.",
    }
}

const fn resolve_failed_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "无法解析所选文件的本地路径。",
        UiLocale::En => "Could not resolve the local path for the selected item.",
    }
}

const fn nothing_selected_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "请先勾选要移至回收站的重复副本。",
        UiLocale::En => "Select at least one duplicate copy to move to the Recycle Bin.",
    }
}

const fn no_recyclable_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "所选项均无法安全移至回收站（云端、离线或不存在）。",
        UiLocale::En => {
            "No selected items are eligible for Recycle Bin (cloud, offline, or missing)."
        }
    }
}

const fn cloud_blocked_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "云端占位文件受保护，不会自动下载或回收。",
        UiLocale::En => {
            "Cloud placeholder files are protected and cannot be auto-downloaded or recycled."
        }
    }
}

const fn offline_blocked_msg(locale: UiLocale) -> &'static str {
    match locale {
        UiLocale::ZhCn => "离线驱动器上的文件当前无法操作。",
        UiLocale::En => "Files on offline drives cannot be modified right now.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locale_test_view() -> albumen_core_api::dedupe::DuplicateGroupView {
        use albumen_core_api::dedupe::DuplicateMemberView;
        use albumen_core_api::model::{ContentHash, VolumeId};
        let member = |id: i64, name: &str, keep: bool| DuplicateMemberView {
            file_id: FileId(id),
            volume_id: VolumeId(1),
            file_name: name.to_owned(),
            folder_label: "album".to_owned(),
            rel_path: format!("album/{name}"),
            file_size: 2_000_000,
            width: Some(4000),
            height: Some(3000),
            status: FileStatus::Online,
            is_online: true,
            is_cloud_placeholder: false,
            has_exif_time: true,
            has_copy_suffix: !keep,
            suggested_keep: keep,
            can_recycle: !keep,
        };
        albumen_core_api::dedupe::DuplicateGroupView {
            content_hash: ContentHash([7; 32]),
            file_size: 2_000_000,
            reclaimable_bytes: 2_000_000,
            recommended_keep_file_id: Some(FileId(101)),
            members: vec![
                member(101, "keep.jpg", true),
                member(102, "copy.jpg", false),
            ],
        }
    }

    #[test]
    fn locale_switch_rewrites_exact_groups_without_rescan_or_losing_selection() {
        let mut ctrl = DedupeController::new(UiLocale::En, None);
        ctrl.apply_worker_outcome(DedupeWorkerOutcome::ExactScanned {
            generation: 0,
            result: Ok(vec![locale_test_view()]),
        });
        ctrl.toggle_recycle_clicked(0, 1);
        let selected = ctrl.selected_file_ids.clone();
        let generation = ctrl.generation;
        assert_eq!(
            ctrl.build_ui_snapshot().groups[0].summary,
            "2 copies · 2.0 MB each"
        );

        ctrl.set_locale(UiLocale::ZhCn);

        assert_eq!(ctrl.groups[0].title, "重复组 #1");
        let snap = ctrl.build_ui_snapshot();
        assert_eq!(snap.groups[0].summary, "2 个副本 · 单文件 2.0 MB");
        assert!(
            snap.confirm_target_label.contains("个文件"),
            "{}",
            snap.confirm_target_label
        );
        assert_eq!(snap.selected_recycle_count, 1);
        assert!(snap.groups[0].members[1].is_selected);
        assert_eq!(ctrl.selected_file_ids, selected);
        assert!(!ctrl.scanning);
        assert_eq!(ctrl.generation, generation);
        assert!(ctrl.worker.is_none());

        ctrl.set_locale(UiLocale::En);
        assert_eq!(
            ctrl.build_ui_snapshot().groups[0].summary,
            "2 copies · 2.0 MB each"
        );
        assert_eq!(ctrl.selected_file_ids, selected);
    }

    #[test]
    fn locale_switch_rewrites_similar_group_labels() {
        let mut ctrl = DedupeController::new(UiLocale::En, None);
        ctrl.mode = DedupeTabMode::Similar;
        let mut members = sample_group().members;
        members.truncate(2);
        members[1].distance = 4;
        ctrl.groups.push(GroupState {
            title: "Similar Group #1".to_owned(),
            summary: "2 photos".to_owned(),
            base_file_size: 0,
            members,
        });

        ctrl.set_locale(UiLocale::ZhCn);
        assert_eq!(ctrl.groups[0].title, "相似组 #1");
        assert_eq!(ctrl.groups[0].summary, "2 张照片");
        assert!(ctrl.groups[0].members[0].is_kept && !ctrl.groups[0].members[1].is_kept);

        ctrl.set_locale(UiLocale::En);
        assert_eq!(ctrl.groups[0].title, "Similar Group #1");
        assert_eq!(ctrl.groups[0].summary, "2 photos");
    }

    fn sample_group() -> GroupState {
        GroupState {
            title: "Duplicate Group #1".to_owned(),
            summary: "3 copies".to_owned(),
            base_file_size: 2_000_000,
            members: vec![
                MemberState {
                    file_id: FileId(i64::from(i32::MAX) + 1),
                    file_name: "orig.jpg".to_owned(),
                    folder_label: "2026".to_owned(),
                    dims_label: "4000×3000".to_owned(),
                    size_bytes: 2_000_000,
                    size_label: "2.0 MB".to_owned(),
                    date_label: "EXIF".to_owned(),
                    distance: 0,
                    is_kept: true,
                    is_cloud: false,
                    is_offline: false,
                },
                MemberState {
                    file_id: FileId(i64::from(i32::MAX) + 2),
                    file_name: "orig (1).jpg".to_owned(),
                    folder_label: "2026".to_owned(),
                    dims_label: "4000×3000".to_owned(),
                    size_bytes: 2_000_000,
                    size_label: "2.0 MB".to_owned(),
                    date_label: String::new(),
                    distance: 0,
                    is_kept: false,
                    is_cloud: false,
                    is_offline: false,
                },
                MemberState {
                    file_id: FileId(i64::from(i32::MAX) + 3),
                    file_name: "orig_cloud.jpg".to_owned(),
                    folder_label: "OneDrive".to_owned(),
                    dims_label: "4000×3000".to_owned(),
                    size_bytes: 2_000_000,
                    size_label: "2.0 MB".to_owned(),
                    date_label: String::new(),
                    distance: 0,
                    is_kept: false,
                    is_cloud: true,
                    is_offline: false,
                },
            ],
        }
    }

    #[test]
    fn auto_select_skips_kept_and_cloud_copies_and_keep_switch_unchecks() {
        let mut ctrl = DedupeController::new(UiLocale::En, None);
        ctrl.groups.push(sample_group());

        ctrl.auto_select_duplicates();
        assert_eq!(ctrl.selected_file_ids.len(), 1);
        assert!(
            ctrl.selected_file_ids
                .contains(&FileId(i64::from(i32::MAX) + 2))
        );

        // Attempting to toggle kept or cloud copy is refused.
        ctrl.toggle_recycle_clicked(0, 0);
        assert!(ctrl.status_is_error);
        ctrl.toggle_recycle_clicked(0, 2);
        assert!(ctrl.status_is_error);
        assert_eq!(ctrl.selected_file_ids.len(), 1);

        ctrl.keep_member_clicked(0, 2);
        assert!(ctrl.groups[0].members[0].is_kept);
        assert!(ctrl.status_is_error);
        // Switching Keep to the selected duplicate automatically unchecks it.
        ctrl.keep_member_clicked(0, 1);
        assert!(ctrl.selected_file_ids.is_empty());
        assert!(ctrl.groups[0].members[1].is_kept);
        assert!(!ctrl.groups[0].members[0].is_kept);

        let snap = ctrl.build_ui_snapshot();
        assert_eq!(snap.selected_recycle_count, 0);
        assert_eq!(snap.groups[0].reclaimable_label, "4.0 MB");
    }

    #[test]
    fn formats_si_bytes_and_confirm_target_label() {
        assert_eq!(format_bytes_si(512), "512 B");
        assert_eq!(format_bytes_si(4_200), "4 KB");
        assert_eq!(format_bytes_si(2_500_000), "2.5 MB");
        assert_eq!(format_bytes_si(3_250_000_000), "3.25 GB");

        let mut ctrl = DedupeController::new(UiLocale::En, None);
        ctrl.groups.push(sample_group());
        ctrl.auto_select_duplicates();
        let snap = ctrl.build_ui_snapshot();
        assert!(snap.confirm_target_label.contains("orig (1).jpg"));
        assert!(snap.confirm_target_label.contains("2.0 MB"));
    }

    #[test]
    fn preserves_recycle_status_message_after_rescan_triggered() {
        let mut ctrl = DedupeController::new(UiLocale::En, None);
        ctrl.apply_worker_outcome(DedupeWorkerOutcome::Recycled {
            recycled_paths: vec![PathBuf::from("dup.jpg")],
            status_message: "Moved 1 duplicate(s)".to_owned(),
            status_is_error: false,
            should_rescan: true,
        });
        assert!(!ctrl.status_is_error);
        assert_eq!(ctrl.status_message, "Moved 1 duplicate(s)");
        ctrl.scanning = true;
        ctrl.generation = 2;
        ctrl.apply_worker_outcome(DedupeWorkerOutcome::ExactScanned {
            generation: 1,
            result: Err("stale".into()),
        });
        assert!(ctrl.scanning);
        ctrl.apply_worker_outcome(DedupeWorkerOutcome::ExactScanned {
            generation: 2,
            result: Ok(vec![]),
        });
        assert_eq!(ctrl.status_message, "Moved 1 duplicate(s)");
        assert!(!ctrl.scanning);
    }
}
