//! Controller backing `crates/app/ui/metadata-editor.slint` (both full-view
//! editor and `PhotoViewer` slide-over inspector drawer) — M2 Wave 3b.
//!
//! * Lazy-spawns a single persistent `albumen-meta-worker` thread on first
//!   request so `--smoke-test` / `--bench-grid` stay well under `300 ms`.
//! * Runs ALL disk I/O off the UI thread with `VecDeque` FIFO mutations and
//!   generation-cancelled loads; drains queued mutations before exit.
//! * Probes Windows cloud placeholders without opening/hydrating (ADR 0007),
//!   computes real BLAKE3 `ContentHash` values, supports `rekey_content_hash`,
//!   surfaces `LibraryDb::open` and failed mutation errors even after generation
//!   advances, pins edited rows under filters, and manages unsaved-changes prompts.
//! * Never logs raw user paths or GPS coordinates (ADR 0020).
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use albumen_core_api::metadata_api::{
    ApplyEditsRequest, MetadataApiError, MetadataEdit, MetadataFieldView, MetadataFilterMode,
    MetadataService, MetadataSnapshotView, PlatformMetadataHooks, RotationStep, TagLocale,
    WriteDestination, compute_local_content_hash, probe_is_cloud_placeholder,
    resolve_snapshot_dual_time,
};
use albumen_core_api::model::{ContentHash, DualTime, ImageFormat, Orientation};
use albumen_core_api::{LibraryDb, SelfWriteSuppressor};

/// Canonical section ordering matching `metadata-editor.slint`.
const SECTION_ORDER: &[&str] = &[
    "datetime",
    "camera",
    "lens",
    "exposure",
    "color",
    "image",
    "location",
    "description",
    "organization",
    "container",
    "composite",
];

/// Sections collapsed by default on initial open (all remain searchable).
const DEFAULT_COLLAPSED_SECTIONS: &[&str] =
    &["color", "image", "location", "container", "composite"];

/// Plain-data section header passed to Slint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MetaSectionDto {
    pub key: String,
    pub label: String,
    pub count: usize,
    pub collapsed: bool,
}

/// Plain-data field row passed to Slint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MetaFieldDto {
    pub tag_id: String,
    pub label: String,
    pub english_name: String,
    pub ifd_path: String,
    pub category: String,
    pub value: String,
    pub placeholder: String,
    pub is_read_only: bool,
    pub is_dirty: bool,
    pub validation_error: String,
    pub is_enum: bool,
}

/// Plain-data UI snapshot extracted before calling any Slint `set_*` setter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MetadataUiSnapshot {
    pub title_label: String,
    pub is_format_read_only: bool,
    pub xmp_sidecar_present: bool,
    pub write_xmp_sidecar: bool,
    pub unsaved_prompt_open: bool,
    pub search_query: String,
    pub filter_mode: MetadataFilterMode,
    pub sections: Vec<MetaSectionDto>,
    pub fields: Vec<MetaFieldDto>,
    pub dirty_count: usize,
    pub has_validation_errors: bool,
    pub saving: bool,
    pub status_message: String,
    pub status_is_error: bool,
}

/// Deferred action paused while the unsaved-changes strip is displayed (`ux H-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingMetaAction {
    CloseViewer,
    NavigateViewer(isize),
    CloseFullEditor,
}

/// Target media item currently inspected in the metadata editor.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ActiveMetaTarget {
    pub path: PathBuf,
    pub format: ImageFormat,
    pub content_hash: Option<ContentHash>,
    pub is_cloud_placeholder: bool,
}

impl std::fmt::Debug for ActiveMetaTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveMetaTarget")
            .field("format", &self.format)
            .field("has_hash", &self.content_hash.is_some())
            .field("is_cloud_placeholder", &self.is_cloud_placeholder)
            .finish_non_exhaustive()
    }
}

enum MetaJob {
    Load {
        generation: u64,
        target: ActiveMetaTarget,
        locale: TagLocale,
    },
    Save {
        generation: u64,
        target: ActiveMetaTarget,
        edits: Vec<MetadataEdit>,
        write_xmp_sidecar: bool,
        locale: TagLocale,
    },
    Rotate {
        generation: u64,
        target: ActiveMetaTarget,
        step: RotationStep,
        locale: TagLocale,
    },
}

impl std::fmt::Debug for MetaJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Load { generation, .. } => f
                .debug_struct("Load")
                .field("generation", generation)
                .finish(),
            Self::Save {
                generation, edits, ..
            } => f
                .debug_struct("Save")
                .field("generation", generation)
                .field("edit_count", &edits.len())
                .finish(),
            Self::Rotate {
                generation, step, ..
            } => f
                .debug_struct("Rotate")
                .field("generation", generation)
                .field("step", step)
                .finish(),
        }
    }
}

pub(crate) struct RotateOutcome {
    _orientation: Orientation,
    dest: WriteDestination,
    new_hash: Option<ContentHash>,
    snap: MetadataSnapshotView,
    dual_time: Option<DualTime>,
}

#[derive(Clone)]
struct MetaWorkerConfig {
    library_db_path: Option<PathBuf>,
    backups_dir: Option<PathBuf>,
    suppressor: Arc<SelfWriteSuppressor>,
    on_done: MetaDoneCallback,
}

/// Outcome sent back from the persistent metadata worker thread to the UI loop.
pub(crate) enum MetaWorkerOutcome {
    Loaded {
        generation: u64,
        target: ActiveMetaTarget,
        result: Result<
            (
                MetadataSnapshotView,
                Option<ContentHash>,
                bool,
                Option<DualTime>,
            ),
            String,
        >,
    },
    Saved {
        generation: u64,
        target: ActiveMetaTarget,
        result: Result<
            (
                WriteDestination,
                Option<ContentHash>,
                MetadataSnapshotView,
                Option<DualTime>,
            ),
            String,
        >,
    },
    Rotated {
        generation: u64,
        target: ActiveMetaTarget,
        result: Result<RotateOutcome, String>,
    },
}

impl std::fmt::Debug for MetaWorkerOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Loaded {
                generation, result, ..
            } => f
                .debug_struct("Loaded")
                .field("generation", generation)
                .field("ok", &result.is_ok())
                .finish(),
            Self::Saved {
                generation, result, ..
            } => f
                .debug_struct("Saved")
                .field("generation", generation)
                .field("ok", &result.is_ok())
                .finish(),
            Self::Rotated {
                generation, result, ..
            } => f
                .debug_struct("Rotated")
                .field("generation", generation)
                .field("ok", &result.is_ok())
                .finish(),
        }
    }
}

/// Summary returned to `main.rs` after applying a worker outcome.
#[derive(Debug, Default)]
pub(crate) struct OutcomeFollowUp {
    pub rotated_path: Option<PathBuf>,
    pub rekeyed: Option<(ContentHash, ContentHash)>,
    pub continue_pending: Option<PendingMetaAction>,
}

pub(crate) type MetaDoneCallback = Arc<dyn Fn(MetaWorkerOutcome) + Send + Sync + 'static>;

#[derive(Debug, Default)]
struct MetaWorkerQueue {
    stop: bool,
    pending_load: Option<MetaJob>,
    mutations: VecDeque<MetaJob>,
}

struct MetaWorkerHandle {
    state: Arc<(Mutex<MetaWorkerQueue>, Condvar)>,
    latest_gen: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for MetaWorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetaWorkerHandle")
            .field("latest_gen", &self.latest_gen.load(Ordering::Acquire))
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl MetaWorkerHandle {
    fn spawn(
        library_db_path: Option<PathBuf>,
        backups_dir: Option<PathBuf>,
        suppressor: Arc<SelfWriteSuppressor>,
        on_done: MetaDoneCallback,
    ) -> Self {
        let state = Arc::new((Mutex::new(MetaWorkerQueue::default()), Condvar::new()));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let state_bg = Arc::clone(&state);
        let gen_bg = Arc::clone(&latest_gen);

        let thread = thread::Builder::new()
            .name("albumen-meta-worker".to_string())
            .spawn(move || {
                let (mut library, lib_open_err) = match (library_db_path, backups_dir) {
                    (Some(db), Some(bk)) => match LibraryDb::open(&db, &bk) {
                        Ok(l) => (Some(l), None),
                        Err(_) => (None, Some("library_open_failed")),
                    },
                    _ => (None, Some("library_unavailable")),
                };
                let hooks = PlatformMetadataHooks::new(suppressor);

                loop {
                    let job = {
                        let (lock, cvar) = &*state_bg;
                        let Ok(mut q) = lock.lock() else {
                            break;
                        };
                        while !q.stop && q.mutations.is_empty() && q.pending_load.is_none() {
                            match cvar.wait(q) {
                                Ok(guard) => q = guard,
                                Err(_) => return,
                            }
                        }
                        // Drain queued mutations strictly before exiting on shutdown (`arch L-07`).
                        if let Some(mut_job) = q.mutations.pop_front() {
                            mut_job
                        } else if q.stop {
                            break;
                        } else if let Some(load) = q.pending_load.take() {
                            load
                        } else {
                            continue;
                        }
                    };

                    match job {
                        MetaJob::Load {
                            generation,
                            target,
                            locale,
                        } => {
                            if generation < gen_bg.load(Ordering::Acquire) {
                                continue;
                            }
                            let res = (|| -> Result<
                                (MetadataSnapshotView, Option<ContentHash>, bool, Option<DualTime>),
                                String,
                            > {
                                let probed_cloud = probe_is_cloud_placeholder(&target.path)
                                    .map_err(|e| format_meta_api_error(locale, &e))?;
                                let is_cloud = target.is_cloud_placeholder || probed_cloud;
                                if is_cloud {
                                    return Err(format_meta_api_error(
                                        locale,
                                        &MetadataApiError::CloudPlaceholderBlocked,
                                    ));
                                }
                                let hash = match target.content_hash {
                                    Some(h) => Some(h),
                                    None => {
                                        compute_local_content_hash(&target.path, false).ok()
                                    }
                                };
                                let snap = MetadataService::load_snapshot(
                                    &target.path,
                                    target.format,
                                    hash,
                                    false,
                                    locale,
                                    library.as_ref(),
                                )
                                .map_err(|e| format_meta_api_error(locale, &e))?;
                                let dual_time = resolve_snapshot_dual_time(&snap, &target.path);
                                Ok((snap, hash, is_cloud, dual_time))
                            })();
                            if generation < gen_bg.load(Ordering::Acquire) {
                                continue;
                            }
                            on_done(MetaWorkerOutcome::Loaded {
                                generation,
                                target,
                                result: res,
                            });
                        }
                        MetaJob::Save {
                            generation,
                            target,
                            edits,
                            write_xmp_sidecar,
                            locale,
                        } => {
                            let res = (|| -> Result<
                                (
                                    WriteDestination,
                                    Option<ContentHash>,
                                    MetadataSnapshotView,
                                    Option<DualTime>,
                                ),
                                String,
                            > {
                                let Some(lib) = library.as_mut() else {
                                    return Err(lib_unavailable_msg(locale, lib_open_err));
                                };
                                let req = ApplyEditsRequest {
                                    target: &target.path,
                                    format: target.format,
                                    is_cloud_placeholder: target.is_cloud_placeholder,
                                    content_hash: target.content_hash,
                                    edits: &edits,
                                    write_xmp_sidecar,
                                    now_ms: unix_now_ms(),
                                };
                                let (dest, new_hash) =
                                    MetadataService::apply_edits_with_rekey(&req, lib, &hooks)
                                        .map_err(|e| format_meta_api_error(locale, &e))?;
                                let effective_hash = new_hash.or(target.content_hash);
                                let snap = MetadataService::load_snapshot(
                                    &target.path,
                                    target.format,
                                    effective_hash,
                                    target.is_cloud_placeholder,
                                    locale,
                                    Some(lib),
                                )
                                .map_err(|e| format_meta_api_error(locale, &e))?;
                                let dual_time = resolve_snapshot_dual_time(&snap, &target.path);
                                Ok((dest, effective_hash, snap, dual_time))
                            })();
                            on_done(MetaWorkerOutcome::Saved {
                                generation,
                                target,
                                result: res,
                            });
                        }
                        MetaJob::Rotate {
                            generation,
                            target,
                            step,
                            locale,
                        } => {
                            let res = (|| -> Result<RotateOutcome, String> {
                                let Some(lib) = library.as_mut() else {
                                    return Err(lib_unavailable_msg(locale, lib_open_err));
                                };
                                let (orientation, dest, new_hash) =
                                    MetadataService::rotate_item_with_rekey(
                                        &target.path,
                                        target.content_hash,
                                        target.format,
                                        step,
                                        target.is_cloud_placeholder,
                                        unix_now_ms(),
                                        lib,
                                        &hooks,
                                    )
                                    .map_err(|e| format_meta_api_error(locale, &e))?;
                                let effective_hash = new_hash.or(target.content_hash);
                                let snap = MetadataService::load_snapshot(
                                    &target.path,
                                    target.format,
                                    effective_hash,
                                    target.is_cloud_placeholder,
                                    locale,
                                    Some(lib),
                                )
                                .map_err(|e| format_meta_api_error(locale, &e))?;
                                let dual_time = resolve_snapshot_dual_time(&snap, &target.path);
                                Ok(RotateOutcome {
                                    _orientation: orientation,
                                    dest,
                                    new_hash: effective_hash,
                                    snap,
                                    dual_time,
                                })
                            })();
                            on_done(MetaWorkerOutcome::Rotated {
                                generation,
                                target,
                                result: res,
                            });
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

    fn submit_load(&self, generation: u64, target: ActiveMetaTarget, locale: TagLocale) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.pending_load = Some(MetaJob::Load {
                generation,
                target,
                locale,
            });
            cvar.notify_one();
        }
    }

    fn submit_mutation(&self, job: MetaJob) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.mutations.push_back(job);
            cvar.notify_one();
        }
    }

    fn shutdown(&mut self) {
        self.bump_gen();
        let (lock, cvar) = &*self.state;
        if let Ok(mut q) = lock.lock() {
            q.stop = true;
            q.pending_load = None;
            cvar.notify_all();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MetaWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lib_unavailable_msg(locale: TagLocale, reason: Option<&str>) -> String {
    match (locale, reason) {
        (TagLocale::ZhCn, Some("library_open_failed")) => {
            "无法打开图库数据库，无法保存修改。".to_owned()
        }
        (TagLocale::En, Some("library_open_failed")) => {
            "Failed to open library database; changes cannot be saved.".to_owned()
        }
        (TagLocale::ZhCn, _) => "图库数据库不可用，无法保存修改。".to_owned(),
        (TagLocale::En, _) => {
            "Library database is unavailable; changes cannot be saved.".to_owned()
        }
    }
}

/// Formats `MetadataApiError` cleanly with localization and zero raw paths/GPS/codes.
pub(crate) fn format_meta_api_error(locale: TagLocale, err: &MetadataApiError) -> String {
    match (locale, err) {
        (TagLocale::ZhCn, MetadataApiError::CloudPlaceholderBlocked) => {
            "仅云端文件必须先确认下载，才能读取或编辑元数据。".to_owned()
        }
        (TagLocale::En, MetadataApiError::CloudPlaceholderBlocked) => {
            "Cloud-only file must be downloaded before reading or editing metadata.".to_owned()
        }
        (TagLocale::ZhCn, MetadataApiError::MissingContentHash) => {
            "缺少文件内容摘要，无法保存只读格式的图库覆盖。".to_owned()
        }
        (TagLocale::En, MetadataApiError::MissingContentHash) => {
            "Missing content hash required to save read-only override.".to_owned()
        }
        (TagLocale::ZhCn, MetadataApiError::Validation { .. }) => {
            "存在无效的字段值，请修正后重试。".to_owned()
        }
        (TagLocale::En, MetadataApiError::Validation { .. }) => {
            "Invalid field value; fix highlighted input and try again.".to_owned()
        }
        (TagLocale::ZhCn, MetadataApiError::Metadata { .. }) => {
            "元数据操作失败，请检查文件状态后重试。".to_owned()
        }
        (TagLocale::En, MetadataApiError::Metadata { .. }) => {
            "Metadata operation failed; check file status and try again.".to_owned()
        }
        (TagLocale::ZhCn, MetadataApiError::Db(_)) => "更新图库元数据数据库失败。".to_owned(),
        (TagLocale::En, MetadataApiError::Db(_)) => {
            "Failed to update library metadata database.".to_owned()
        }
    }
}

/// UI-thread state controller backing `MetadataEditor`.
pub(crate) struct MetadataController {
    locale: TagLocale,
    active_target: Option<ActiveMetaTarget>,
    active_dual_time: Option<DualTime>,
    snapshot: Option<MetadataSnapshotView>,
    search_query: String,
    filter_mode: MetadataFilterMode,
    collapsed_sections: HashSet<String>,
    dirty_edits: BTreeMap<String, String>,
    validation_errors: BTreeMap<String, String>,
    pinned_tag_id: Option<String>,
    write_xmp_sidecar: bool,
    saving: bool,
    unsaved_prompt_open: bool,
    pending_action: Option<PendingMetaAction>,
    save_then_continue: bool,
    status_message: String,
    status_is_error: bool,
    generation: u64,
    worker: Option<MetaWorkerHandle>,
    worker_cfg: Option<MetaWorkerConfig>,
}

impl std::fmt::Debug for MetadataController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataController")
            .field("locale", &self.locale)
            .field("has_target", &self.active_target.is_some())
            .field("dirty_count", &self.dirty_edits.len())
            .field("saving", &self.saving)
            .field("unsaved_prompt_open", &self.unsaved_prompt_open)
            .field("generation", &self.generation)
            .field("has_worker", &self.worker.is_some())
            .field("has_worker_cfg", &self.worker_cfg.is_some())
            .finish_non_exhaustive()
    }
}

impl MetadataController {
    pub(crate) fn new(locale: TagLocale) -> Self {
        let collapsed_sections = DEFAULT_COLLAPSED_SECTIONS
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        Self {
            locale,
            active_target: None,
            active_dual_time: None,
            snapshot: None,
            search_query: String::new(),
            filter_mode: MetadataFilterMode::Common,
            collapsed_sections,
            dirty_edits: BTreeMap::new(),
            validation_errors: BTreeMap::new(),
            pinned_tag_id: None,
            write_xmp_sidecar: true,
            saving: false,
            unsaved_prompt_open: false,
            pending_action: None,
            save_then_continue: false,
            status_message: String::new(),
            status_is_error: false,
            generation: 0,
            worker: None,
            worker_cfg: None,
        }
    }

    /// Configures lazy worker spawning (zero OS thread spawned until first request,
    /// keeping `--smoke-test` / `--bench-grid` cold startup fast, `arch H-04`).
    pub(crate) fn configure_worker(
        &mut self,
        library_db_path: Option<PathBuf>,
        backups_dir: Option<PathBuf>,
        suppressor: Arc<SelfWriteSuppressor>,
        on_done: MetaDoneCallback,
    ) {
        self.worker_cfg = Some(MetaWorkerConfig {
            library_db_path,
            backups_dir,
            suppressor,
            on_done,
        });
    }

    fn ensure_worker(&mut self) -> Option<&MetaWorkerHandle> {
        if self.worker.is_none()
            && let Some(cfg) = self.worker_cfg.clone()
        {
            self.worker = Some(MetaWorkerHandle::spawn(
                cfg.library_db_path,
                cfg.backups_dir,
                cfg.suppressor,
                cfg.on_done,
            ));
        }
        self.worker.as_ref()
    }

    /// Cleanly drains pending mutations and joins the worker thread.
    pub(crate) fn shutdown(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.shutdown();
        }
    }

    pub(crate) fn active_target(&self) -> Option<&ActiveMetaTarget> {
        self.active_target.as_ref()
    }

    pub(crate) fn active_dual_time(&self) -> Option<DualTime> {
        self.active_dual_time
    }

    pub(crate) fn has_dirty_edits(&self) -> bool {
        !self.dirty_edits.is_empty()
    }

    /// Prompts for unsaved changes before running `action` (`ux H-05`).
    /// Returns `true` when intercepted (prompt opened); `false` if safe to run now.
    pub(crate) fn intercept_if_dirty(&mut self, action: PendingMetaAction) -> bool {
        if self.dirty_edits.is_empty() {
            return false;
        }
        self.pending_action = Some(action);
        self.unsaved_prompt_open = true;
        true
    }

    pub(crate) fn keep_editing(&mut self) {
        self.unsaved_prompt_open = false;
        self.pending_action = None;
        self.save_then_continue = false;
    }

    pub(crate) fn discard_and_continue(&mut self) -> Option<PendingMetaAction> {
        self.dirty_edits.clear();
        self.validation_errors.clear();
        self.pinned_tag_id = None;
        self.unsaved_prompt_open = false;
        self.save_then_continue = false;
        self.status_is_error = false;
        self.status_message.clear();
        self.pending_action.take()
    }

    pub(crate) fn save_and_continue(&mut self) -> bool {
        self.unsaved_prompt_open = false;
        if self.request_save() {
            self.save_then_continue = true;
            true
        } else {
            self.save_then_continue = false;
            false
        }
    }

    /// Requests asynchronous metadata load for `target` (never blocks UI thread).
    pub(crate) fn request_load(&mut self, target: ActiveMetaTarget) {
        self.dirty_edits.clear();
        self.validation_errors.clear();
        self.pinned_tag_id = None;
        self.unsaved_prompt_open = false;
        self.pending_action = None;
        self.save_then_continue = false;
        self.saving = false;
        self.status_is_error = false;
        self.status_message = match self.locale {
            TagLocale::ZhCn => "正在读取元数据…".to_owned(),
            TagLocale::En => "Loading metadata…".to_owned(),
        };
        self.active_target = Some(target.clone());
        self.active_dual_time = None;
        self.snapshot = None;

        let locale = self.locale;
        if self.ensure_worker().is_some()
            && let Some(next_gen) = self.worker.as_ref().map(MetaWorkerHandle::bump_gen)
        {
            self.generation = next_gen;
            if let Some(worker) = self.worker.as_ref() {
                worker.submit_load(next_gen, target, locale);
            }
        }
    }

    /// Clears the inspected target (e.g. when viewing a synthetic item or after recycle).
    pub(crate) fn clear_target(&mut self, notice: &str) {
        if let Some(worker) = self.worker.as_ref() {
            self.generation = worker.bump_gen();
        }
        self.active_target = None;
        self.active_dual_time = None;
        self.snapshot = None;
        self.dirty_edits.clear();
        self.validation_errors.clear();
        self.pinned_tag_id = None;
        self.unsaved_prompt_open = false;
        self.pending_action = None;
        self.save_then_continue = false;
        self.saving = false;
        self.status_is_error = false;
        self.status_message = notice.to_owned();
    }

    pub(crate) fn set_search_query(&mut self, query: String) {
        self.search_query = query;
    }

    pub(crate) fn set_filter_mode(&mut self, mode: MetadataFilterMode) {
        self.pinned_tag_id = None;
        self.filter_mode = mode;
    }

    pub(crate) fn toggle_section(&mut self, key: &str) {
        if !self.collapsed_sections.remove(key) {
            self.collapsed_sections.insert(key.to_owned());
        }
    }

    pub(crate) fn set_write_xmp_sidecar(&mut self, enabled: bool) {
        self.write_xmp_sidecar = enabled;
    }

    /// Records a field edit, pinning the edited row under the active filter (`ux M-01`)
    /// and updating inline validation state.
    pub(crate) fn edit_field(&mut self, tag_id: &str, new_value: String) {
        let baseline = self
            .snapshot
            .as_ref()
            .and_then(|s| s.fields.iter().find(|f| f.tag_id == tag_id))
            .map(|f| (f.value.as_str(), f.is_read_only));
        if let Some((_, true)) = baseline {
            return;
        }
        self.pinned_tag_id = Some(tag_id.to_owned());
        let orig = baseline.map_or("", |(v, _)| v);
        if new_value == orig {
            self.dirty_edits.remove(tag_id);
            self.validation_errors.remove(tag_id);
            return;
        }

        self.dirty_edits
            .insert(tag_id.to_owned(), new_value.clone());
        if new_value.trim().is_empty() {
            self.validation_errors.remove(tag_id);
        } else {
            match MetadataService::validate_field(tag_id, &new_value) {
                Ok(()) => {
                    self.validation_errors.remove(tag_id);
                }
                Err(_) => {
                    self.validation_errors.insert(
                        tag_id.to_owned(),
                        match self.locale {
                            TagLocale::ZhCn => "格式无效，请检查输入。".to_owned(),
                            TagLocale::En => "Invalid format; check input value.".to_owned(),
                        },
                    );
                }
            }
        }
        self.status_is_error = false;
        self.status_message.clear();
    }

    pub(crate) fn reset_field(&mut self, tag_id: &str) {
        self.dirty_edits.remove(tag_id);
        self.validation_errors.remove(tag_id);
        if self.pinned_tag_id.as_deref() == Some(tag_id) {
            self.pinned_tag_id = None;
        }
    }

    pub(crate) fn cancel_edits(&mut self) {
        self.dirty_edits.clear();
        self.validation_errors.clear();
        self.pinned_tag_id = None;
        self.status_is_error = false;
        self.status_message.clear();
    }

    pub(crate) fn request_save(&mut self) -> bool {
        if self.saving || self.dirty_edits.is_empty() || !self.validation_errors.is_empty() {
            return false;
        }
        let Some(target) = self.active_target.clone() else {
            return false;
        };
        let Some(snap) = self.snapshot.as_ref() else {
            return false;
        };

        let edits: Vec<MetadataEdit> = self
            .dirty_edits
            .iter()
            .map(|(tag_id, val)| {
                let prev = snap
                    .fields
                    .iter()
                    .find(|f| f.tag_id == *tag_id)
                    .map(|f| f.value.clone())
                    .filter(|v| !v.is_empty());
                let trimmed = val.trim();
                MetadataEdit {
                    tag_id: tag_id.clone(),
                    value: if trimmed.is_empty() {
                        None
                    } else {
                        Some(val.clone())
                    },
                    prev_value: prev,
                }
            })
            .collect();

        let write_xmp_sidecar = self.write_xmp_sidecar;
        let generation = self.generation;
        let locale = self.locale;
        if self.ensure_worker().is_some() {
            self.saving = true;
            self.status_is_error = false;
            self.status_message = match locale {
                TagLocale::ZhCn => "正在保存…".to_owned(),
                TagLocale::En => "Saving…".to_owned(),
            };
            if let Some(worker) = self.worker.as_ref() {
                worker.submit_mutation(MetaJob::Save {
                    generation,
                    target,
                    edits,
                    write_xmp_sidecar,
                    locale,
                });
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn request_rotate(&mut self, step: RotationStep) -> bool {
        if self.saving {
            return false;
        }
        let Some(target) = self.active_target.clone() else {
            return false;
        };
        let generation = self.generation;
        let locale = self.locale;
        if self.ensure_worker().is_some() {
            self.saving = true;
            self.status_is_error = false;
            if let Some(worker) = self.worker.as_ref() {
                worker.submit_mutation(MetaJob::Rotate {
                    generation,
                    target,
                    step,
                    locale,
                });
            }
            true
        } else {
            false
        }
    }

    /// Applies a completed worker outcome. Failed `Save` / `Rotate` errors are
    /// always surfaced even if `generation` advanced (`arch M-11`).
    pub(crate) fn apply_worker_outcome(&mut self, outcome: MetaWorkerOutcome) -> OutcomeFollowUp {
        let mut follow = OutcomeFollowUp::default();
        match outcome {
            MetaWorkerOutcome::Loaded {
                generation,
                target,
                result,
            } => {
                if generation < self.generation
                    || self.active_target.as_ref().map(|t| &t.path) != Some(&target.path)
                {
                    return follow;
                }
                match result {
                    Ok((snap, resolved_hash, is_cloud, dual_time)) => {
                        if let Some(active) = self.active_target.as_mut() {
                            active.content_hash = resolved_hash;
                            active.is_cloud_placeholder = is_cloud;
                            active.format = snap.format;
                        }
                        self.active_dual_time = dual_time;
                        self.write_xmp_sidecar =
                            snap.is_format_read_only || snap.xmp_sidecar_present;
                        self.snapshot = Some(snap);
                        self.status_is_error = false;
                        self.status_message.clear();
                    }
                    Err(msg) => {
                        self.snapshot = None;
                        self.active_dual_time = None;
                        self.status_is_error = true;
                        self.status_message = msg;
                    }
                }
            }
            MetaWorkerOutcome::Saved {
                generation,
                target,
                result,
            } => {
                let is_current = generation >= self.generation
                    && self.active_target.as_ref().map(|t| &t.path) == Some(&target.path);
                if is_current {
                    self.saving = false;
                }
                match result {
                    Ok((dest, new_hash, snap, dual_time)) => {
                        if let (Some(old), Some(new)) = (target.content_hash, new_hash)
                            && old != new
                        {
                            follow.rekeyed = Some((old, new));
                        }
                        if is_current {
                            if let Some(active) = self.active_target.as_mut() {
                                active.content_hash = new_hash;
                            }
                            self.active_dual_time = dual_time;
                            self.dirty_edits.clear();
                            self.validation_errors.clear();
                            self.pinned_tag_id = None;
                            self.snapshot = Some(snap);
                            self.status_is_error = false;
                            self.status_message = match (self.locale, dest) {
                                (TagLocale::ZhCn, WriteDestination::InPlaceFile) => {
                                    "已安全写入原文件（像素摘要已校验）。".to_owned()
                                }
                                (TagLocale::En, WriteDestination::InPlaceFile) => {
                                    "Saved to file (pixel digest verified).".to_owned()
                                }
                                (
                                    TagLocale::ZhCn,
                                    WriteDestination::LibraryOverride {
                                        sidecar_written: true,
                                    },
                                ) => "已保存到图库覆盖与 .xmp 附属文件。".to_owned(),
                                (
                                    TagLocale::En,
                                    WriteDestination::LibraryOverride {
                                        sidecar_written: true,
                                    },
                                ) => "Saved to library overrides and .xmp sidecar.".to_owned(),
                                (
                                    TagLocale::ZhCn,
                                    WriteDestination::LibraryOverride {
                                        sidecar_written: false,
                                    },
                                ) => "已保存到图库覆盖（未修改原文件）。".to_owned(),
                                (
                                    TagLocale::En,
                                    WriteDestination::LibraryOverride {
                                        sidecar_written: false,
                                    },
                                ) => "Saved to library overrides (original untouched).".to_owned(),
                            };
                            if self.save_then_continue {
                                self.save_then_continue = false;
                                follow.continue_pending = self.pending_action.take();
                            }
                        }
                    }
                    Err(msg) => {
                        self.save_then_continue = false;
                        self.pending_action = None;
                        self.status_is_error = true;
                        self.status_message = msg;
                    }
                }
            }
            MetaWorkerOutcome::Rotated {
                generation,
                target,
                result,
            } => {
                let is_current = generation >= self.generation
                    && self.active_target.as_ref().map(|t| &t.path) == Some(&target.path);
                if is_current {
                    self.saving = false;
                }
                match result {
                    Ok(RotateOutcome {
                        _orientation: _,
                        dest,
                        new_hash,
                        snap,
                        dual_time,
                    }) => {
                        if let (Some(old), Some(new)) = (target.content_hash, new_hash)
                            && old != new
                        {
                            follow.rekeyed = Some((old, new));
                        }
                        if is_current {
                            if let Some(active) = self.active_target.as_mut() {
                                active.content_hash = new_hash;
                            }
                            self.active_dual_time = dual_time;
                            self.snapshot = Some(snap);
                            self.status_is_error = false;
                            self.status_message = match (self.locale, dest) {
                                (TagLocale::ZhCn, WriteDestination::InPlaceFile) => {
                                    "已无损更新方向标记。".to_owned()
                                }
                                (TagLocale::En, WriteDestination::InPlaceFile) => {
                                    "Rotated losslessly (orientation updated).".to_owned()
                                }
                                (TagLocale::ZhCn, WriteDestination::LibraryOverride { .. }) => {
                                    "方向已保存为图库覆盖（原文件只读）。".to_owned()
                                }
                                (TagLocale::En, WriteDestination::LibraryOverride { .. }) => {
                                    "Rotation saved as library override (file read-only)."
                                        .to_owned()
                                }
                            };
                            follow.rotated_path = Some(target.path);
                        }
                    }
                    Err(msg) => {
                        self.status_is_error = true;
                        self.status_message = msg;
                    }
                }
            }
        }
        follow
    }

    /// Builds a plain-data UI snapshot with all search/filter/pin/collapse rules applied.
    pub(crate) fn build_ui_snapshot(&self) -> MetadataUiSnapshot {
        let title_label = self
            .active_target
            .as_ref()
            .and_then(|t| t.path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_format_read_only = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.is_format_read_only);
        let xmp_sidecar_present = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.xmp_sidecar_present);

        let query_lower = self.search_query.trim().to_lowercase();
        let searching = !query_lower.is_empty();

        let mut section_counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
        let mut visible_fields = Vec::new();

        if let Some(snap) = self.snapshot.as_ref() {
            for field in &snap.fields {
                let effective_value = self
                    .dirty_edits
                    .get(&field.tag_id)
                    .map_or(field.value.as_str(), String::as_str);
                let is_dirty = self.dirty_edits.contains_key(&field.tag_id);
                let is_modified = is_dirty || field.is_modified;
                let is_pinned = self.pinned_tag_id.as_deref() == Some(field.tag_id.as_str());

                if !is_pinned
                    && !matches_filter(
                        field,
                        effective_value,
                        is_modified,
                        self.filter_mode,
                        &query_lower,
                    )
                {
                    continue;
                }

                section_counts
                    .entry(field.category_key.clone())
                    .and_modify(|(_, c)| *c += 1)
                    .or_insert_with(|| (field.category_label.clone(), 1));

                let is_collapsed = !searching
                    && !is_pinned
                    && self.collapsed_sections.contains(&field.category_key);
                if is_collapsed {
                    continue;
                }

                visible_fields.push(MetaFieldDto {
                    tag_id: field.tag_id.clone(),
                    label: field.label.clone(),
                    english_name: field.english_name.clone(),
                    ifd_path: field.ifd_path.clone(),
                    category: field.category_key.clone(),
                    value: effective_value.to_owned(),
                    placeholder: field.placeholder.clone(),
                    is_read_only: field.is_read_only,
                    is_dirty,
                    validation_error: self
                        .validation_errors
                        .get(&field.tag_id)
                        .cloned()
                        .unwrap_or_default(),
                    is_enum: field.is_enum,
                });
            }
        }

        let mut sections = Vec::with_capacity(section_counts.len());
        let mut seen = BTreeSet::new();
        for &key in SECTION_ORDER {
            if let Some((label, count)) = section_counts.get(key) {
                seen.insert(key.to_owned());
                sections.push(MetaSectionDto {
                    key: key.to_owned(),
                    label: label.clone(),
                    count: *count,
                    collapsed: !searching && self.collapsed_sections.contains(key),
                });
            }
        }
        for (key, (label, count)) in section_counts {
            if !seen.contains(&key) {
                sections.push(MetaSectionDto {
                    collapsed: !searching && self.collapsed_sections.contains(&key),
                    key,
                    label,
                    count,
                });
            }
        }

        MetadataUiSnapshot {
            title_label,
            is_format_read_only,
            xmp_sidecar_present,
            write_xmp_sidecar: self.write_xmp_sidecar,
            unsaved_prompt_open: self.unsaved_prompt_open,
            search_query: self.search_query.clone(),
            filter_mode: self.filter_mode,
            sections,
            fields: visible_fields,
            dirty_count: self.dirty_edits.len(),
            has_validation_errors: !self.validation_errors.is_empty(),
            saving: self.saving,
            status_message: self.status_message.clone(),
            status_is_error: self.status_is_error,
        }
    }
}

impl Drop for MetadataController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn matches_filter(
    field: &MetadataFieldView,
    effective_value: &str,
    is_modified: bool,
    filter: MetadataFilterMode,
    query_lower: &str,
) -> bool {
    let filter_ok = match filter {
        MetadataFilterMode::All => true,
        MetadataFilterMode::Common => field.is_common,
        MetadataFilterMode::Populated => !effective_value.trim().is_empty(),
        MetadataFilterMode::Empty => effective_value.trim().is_empty(),
        MetadataFilterMode::Modified => is_modified,
    };
    if !filter_ok {
        return false;
    }
    if query_lower.is_empty() {
        return true;
    }
    field.tag_id.to_lowercase().contains(query_lower)
        || field.label.to_lowercase().contains(query_lower)
        || field.zh_label.to_lowercase().contains(query_lower)
        || field.en_label.to_lowercase().contains(query_lower)
        || field.english_name.to_lowercase().contains(query_lower)
        || field.ifd_path.to_lowercase().contains(query_lower)
        || effective_value.to_lowercase().contains(query_lower)
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_core_api::metadata_api::{MetadataValueSource, TagCategory, ValueKind};

    fn sample_snapshot() -> MetadataSnapshotView {
        MetadataSnapshotView {
            format: ImageFormat::Jpeg,
            is_format_read_only: false,
            xmp_sidecar_present: true,
            has_maker_note: false,
            maker_note_len: None,
            width: Some(4000),
            height: Some(3000),
            orientation: Orientation::IDENTITY,
            image_data_hash: None,
            fields: vec![
                MetadataFieldView {
                    tag_id: "ifd0.artist".to_owned(),
                    ifd_path: "IFD0:Artist".to_owned(),
                    english_name: "Artist".to_owned(),
                    label: "Artist".to_owned(),
                    zh_label: "作者".to_owned(),
                    en_label: "Artist".to_owned(),
                    category: TagCategory::Description,
                    category_key: "description".to_owned(),
                    category_label: "Description".to_owned(),
                    value: "Alice".to_owned(),
                    placeholder: String::new(),
                    value_kind: ValueKind::Text,
                    is_common: true,
                    is_read_only: false,
                    is_enum: false,
                    is_modified: false,
                    source: MetadataValueSource::File,
                },
                MetadataFieldView {
                    tag_id: "exif.iso".to_owned(),
                    ifd_path: "ExifIFD:ISO".to_owned(),
                    english_name: "ISO".to_owned(),
                    label: "ISO".to_owned(),
                    zh_label: "感光度".to_owned(),
                    en_label: "ISO".to_owned(),
                    category: TagCategory::Exposure,
                    category_key: "exposure".to_owned(),
                    category_label: "Exposure".to_owned(),
                    value: String::new(),
                    placeholder: "100".to_owned(),
                    value_kind: ValueKind::U16,
                    is_common: true,
                    is_read_only: false,
                    is_enum: false,
                    is_modified: false,
                    source: MetadataValueSource::Empty,
                },
                MetadataFieldView {
                    tag_id: "composite.image_size".to_owned(),
                    ifd_path: "Composite:ImageSize".to_owned(),
                    english_name: "ImageSize".to_owned(),
                    label: "Image Size".to_owned(),
                    zh_label: "图像尺寸".to_owned(),
                    en_label: "Image Size".to_owned(),
                    category: TagCategory::Composite,
                    category_key: "composite".to_owned(),
                    category_label: "Composite".to_owned(),
                    value: "4000x3000".to_owned(),
                    placeholder: String::new(),
                    value_kind: ValueKind::Text,
                    is_common: false,
                    is_read_only: true,
                    is_enum: false,
                    is_modified: false,
                    source: MetadataValueSource::File,
                },
            ],
        }
    }

    #[test]
    fn edit_dirty_pin_under_filter_and_unsaved_guard_behave_cleanly() {
        let mut ctrl = MetadataController::new(TagLocale::En);
        ctrl.snapshot = Some(sample_snapshot());
        ctrl.set_filter_mode(MetadataFilterMode::Populated);

        // Clearing a field under `Populated` keeps it pinned so focus never jumps (`ux M-01`).
        ctrl.edit_field("ifd0.artist", String::new());
        let pinned_snap = ctrl.build_ui_snapshot();
        assert!(pinned_snap.xmp_sidecar_present);
        assert_eq!(pinned_snap.dirty_count, 1);
        assert!(pinned_snap.fields.iter().any(|f| f.tag_id == "ifd0.artist"));

        // Unsaved guard intercepts navigation/close when dirty (`ux H-05`).
        assert!(ctrl.intercept_if_dirty(PendingMetaAction::CloseViewer));
        assert!(ctrl.build_ui_snapshot().unsaved_prompt_open);
        assert_eq!(
            ctrl.discard_and_continue(),
            Some(PendingMetaAction::CloseViewer)
        );
        assert!(!ctrl.build_ui_snapshot().unsaved_prompt_open);
        assert_eq!(ctrl.build_ui_snapshot().dirty_count, 0);
        assert!(!ctrl.intercept_if_dirty(PendingMetaAction::CloseViewer));
    }

    #[test]
    fn failed_save_error_surfaces_even_after_generation_advances() {
        let mut ctrl = MetadataController::new(TagLocale::En);
        let target = ActiveMetaTarget {
            path: PathBuf::from("a.jpg"),
            format: ImageFormat::Jpeg,
            content_hash: None,
            is_cloud_placeholder: false,
        };
        ctrl.active_target = Some(target.clone());
        ctrl.generation = 10;

        let _ = ctrl.apply_worker_outcome(MetaWorkerOutcome::Saved {
            generation: 3,
            target,
            result: Err("disk full".to_owned()),
        });
        let snap = ctrl.build_ui_snapshot();
        assert!(snap.status_is_error);
        assert_eq!(snap.status_message, "disk full");
    }

    #[test]
    fn redacted_debug_omits_raw_paths() {
        let target = ActiveMetaTarget {
            path: PathBuf::from(r"C:\Users\Alice\secret.jpg"),
            format: ImageFormat::Jpeg,
            content_hash: None,
            is_cloud_placeholder: false,
        };
        let dbg = format!("{target:?}");
        assert!(!dbg.contains("Alice"));
        assert!(!dbg.contains("secret"));
    }
}
