//! Second half of a scan: reads every new or changed file on all cores.
//!
//! One thread hands out files and stores results, the others read. A file is handed out
//! as soon as another is finished, so no core waits for the slowest file of a group. The
//! memory that all files in progress need together is limited.
#![forbid(unsafe_code)]

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use albumen_db::{DbWriteCmd, DbWriterHandle, FileContents, PendingItem};
use albumen_jobs::{
    BackgroundThreadHook, CancelToken, JobLane, JobScheduler, PoisonKey, SchedulerConfig,
};
use albumen_model::{FileId, FileStatus, ImageFormat, MediaKind};
use crossbeam_channel::{Receiver, Sender};

use super::index::IndexedRoot;
use super::read::{ReadContext, prepare_job};
use super::{EngineError, HeadlessEngine, validate_rel_path};

const PAGE: usize = 4096;
const MB: u64 = 1024 * 1024;
/// Large photos whose estimated peak exceeds this run exclusively on the
/// coordinator thread so native codec buffers never multiply across workers.
#[cfg(target_pointer_width = "32")]
const SOLO_THRESHOLD: u64 = 128 * MB;
#[cfg(not(target_pointer_width = "32"))]
const SOLO_THRESHOLD: u64 = 400 * MB;
#[cfg(not(target_pointer_width = "32"))]
const MIN_MEMORY_LIMIT: u64 = 512 * MB;
#[cfg(not(target_pointer_width = "32"))]
const MAX_MEMORY_LIMIT: u64 = 1536 * MB; // 1.5 GiB
#[cfg(not(target_pointer_width = "32"))]
const PER_THREAD_BUDGET: u64 = 96 * MB;
const COMMIT_ITEMS: usize = 256;
const COMMIT_INTERVAL: Duration = Duration::from_millis(500);

/// Concurrent memory budget for normal (non-solo) jobs.
/// On 32-bit x86 (2–4 GiB user address space), keep a tight 128 MiB cap.
/// On 64-bit, scale with worker threads (`threads * 96 MiB`), clamped to `[512 MiB, 1.5 GiB]`.
const fn memory_limit(threads: usize) -> u64 {
    #[cfg(target_pointer_width = "32")]
    {
        let _ = threads;
        128 * MB
    }
    #[cfg(not(target_pointer_width = "32"))]
    {
        let scaled = (threads as u64).saturating_mul(PER_THREAD_BUDGET);
        if scaled < MIN_MEMORY_LIMIT {
            MIN_MEMORY_LIMIT
        } else if scaled > MAX_MEMORY_LIMIT {
            MAX_MEMORY_LIMIT
        } else {
            scaled
        }
    }
}

/// How much of the computer a scan may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pace {
    /// Somebody is waiting: all cores but one, below the priority of the interface.
    Fast,
    /// A few files changed in the background: few threads, efficiency cores.
    Quiet,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BuildCounts {
    /// Files that now have a thumbnail.
    pub(crate) built: usize,
    /// Files without one, for example because they are damaged.
    pub(crate) failed: usize,
    pub(crate) total: usize,
}

impl BuildCounts {
    pub(crate) fn done(&self) -> usize {
        self.built + self.failed
    }
}

impl HeadlessEngine {
    /// Reads all files that are new or have changed, newest first. `on_progress` runs
    /// after results were stored and can be read from the index.
    pub(crate) fn build_pending(
        &self,
        roots: &[IndexedRoot],
        pace: Pace,
        stop: &AtomicBool,
        on_progress: &mut dyn FnMut(&BuildCounts),
    ) -> Result<BuildCounts, EngineError> {
        let mut total = 0;
        for root in roots {
            total += self.read_index(|reader| reader.pending_count(root.volume_id))?;
        }
        let mut counts = BuildCounts {
            total,
            ..BuildCounts::default()
        };
        if total == 0 {
            return Ok(counts);
        }
        let threads = self.threads(pace).min(total);
        let (results_tx, results) = crossbeam_channel::unbounded();
        let mut pipeline = Pipeline {
            engine: self,
            writer: self.writer()?,
            context: self.read_context()?,
            scheduler: JobScheduler::new(SchedulerConfig {
                foreground_threads: 1,
                background_threads: threads,
                on_background_thread_start: Some(thread_hook(pace)),
            })?,
            cancel: CancelToken::standalone(),
            max_jobs: threads * 2,
            memory_limit: memory_limit(threads),
            results_tx,
            results,
            jobs: 0,
            memory: 0,
            unsaved: Vec::new(),
            last_commit: Instant::now(),
            counts: &mut counts,
            on_progress,
        };
        for root in roots {
            pipeline.read_root(root, stop)?;
        }
        while pipeline.jobs > 0 {
            pipeline.wait_for_one()?;
        }
        pipeline.commit()?;
        pipeline.scheduler.shutdown();
        Ok(counts)
    }

    fn threads(&self, pace: Pace) -> usize {
        match pace {
            Pace::Fast => self.config.background_threads.max(1),
            Pace::Quiet => (self.config.background_threads / 4).clamp(1, 4),
        }
    }
}

/// Leaves one core for the interface.
pub(super) fn default_threads() -> usize {
    thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .saturating_sub(1)
        .max(1)
}

/// Keeps the calling thread out of the way of everything else, where a thread can take that back.
pub(crate) fn step_aside() -> Box<dyn std::any::Any> {
    #[cfg(windows)]
    return Box::new(albumen_platform_win::power::BackgroundThreadGuard::enter());
    #[cfg(not(windows))]
    Box::new(())
}

fn thread_hook(pace: Pace) -> BackgroundThreadHook {
    Box::new(move || {
        #[cfg(windows)]
        if pace == Pace::Quiet {
            return Box::new(albumen_platform_win::power::BackgroundThreadGuard::enter());
        }
        let _ = pace;
        #[cfg(windows)]
        albumen_platform_win::power::yield_to_interactive_threads();
        #[cfg(target_os = "linux")]
        albumen_platform_linux::power::yield_to_interactive_threads();
        Box::new(())
    })
}

fn can_admit(
    jobs: usize,
    max_jobs: usize,
    used_memory: u128,
    next_memory: u64,
    limit: u64,
) -> bool {
    // Jobs above SOLO_THRESHOLD (or above the pool limit) must run strictly alone.
    if next_memory > SOLO_THRESHOLD || next_memory > limit {
        return jobs == 0;
    }
    jobs == 0
        || (jobs < max_jobs
            && used_memory.saturating_add(u128::from(next_memory)) <= u128::from(limit))
}

struct FileResult {
    id: FileId,
    memory: u128,
    contents: Option<Box<FileContents>>,
}

/// Reports a result even if reading the file panics or never starts.
struct Reply {
    results: Sender<FileResult>,
    result: Option<FileResult>,
}

impl Reply {
    fn send(mut self, contents: Option<FileContents>) {
        if let Some(result) = &mut self.result {
            result.contents = contents.map(Box::new);
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(result) = self.result.take() {
            let _ = self.results.send(result);
        }
    }
}

struct Pipeline<'a> {
    engine: &'a HeadlessEngine,
    writer: &'a DbWriterHandle,
    context: ReadContext,
    scheduler: JobScheduler,
    cancel: CancelToken,
    max_jobs: usize,
    memory_limit: u64,
    results_tx: Sender<FileResult>,
    results: Receiver<FileResult>,
    jobs: usize,
    memory: u128,
    unsaved: Vec<(FileId, Box<FileContents>)>,
    last_commit: Instant,
    counts: &'a mut BuildCounts,
    on_progress: &'a mut dyn FnMut(&BuildCounts),
}

impl Pipeline<'_> {
    fn read_root(&mut self, root: &IndexedRoot, stop: &AtomicBool) -> Result<(), EngineError> {
        let mut last: Option<PendingItem> = None;
        loop {
            let page = self
                .engine
                .read_index(|reader| reader.pending_items(root.volume_id, last.as_ref(), PAGE))?;
            let Some(end) = page.last() else {
                return Ok(());
            };
            last = Some(end.clone());
            for item in page {
                if stop.load(Ordering::Acquire) {
                    self.cancel.cancel();
                    return Ok(());
                }
                self.hand_out(root, item)?;
            }
        }
    }

    fn hand_out(&mut self, root: &IndexedRoot, item: PendingItem) -> Result<(), EngineError> {
        let readable = item.kind == MediaKind::Video || item.format != ImageFormat::Unknown;
        let Some(rel_path) = validate_rel_path(&item.rel_path).filter(|_| readable) else {
            self.writer.send(DbWriteCmd::UpdateItemStatus {
                file_id: item.id,
                status: FileStatus::Unsupported,
            })?;
            self.counts.failed += 1;
            return Ok(());
        };
        let path = root.path.join(rel_path);
        let key = PoisonKey::from_volume_and_path(
            &root.volume_key,
            &item.rel_path,
            item.file_size,
            item.mtime_ns,
        );
        let Some(job) = prepare_job(item, path, key) else {
            self.counts.failed += 1;
            return Ok(());
        };
        let memory = job.memory(self.context.max_pixels);
        while !can_admit(
            self.jobs,
            self.max_jobs,
            self.memory,
            memory,
            self.memory_limit,
        ) {
            self.wait_for_one()?;
        }
        if memory > SOLO_THRESHOLD || memory > self.memory_limit {
            // Run solo large jobs on this coordinator thread (off the UI thread)
            // so native codec caches and glibc arenas are not duplicated across N
            // worker threads, then return freed pages before admitting the next file.
            let id = job.item.id;
            let context = self.context.clone();
            let contents = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                context.read(job).map(Box::new)
            }))
            .ok()
            .flatten();
            crate::return_unused_memory();
            self.record(id, contents)?;
            return Ok(());
        }
        let memory_u128 = u128::from(memory);
        self.jobs += 1;
        self.memory += memory_u128;
        let reply = Reply {
            results: self.results_tx.clone(),
            result: Some(FileResult {
                id: job.item.id,
                memory: memory_u128,
                contents: None,
            }),
        };
        let context = self.context.clone();
        self.scheduler
            .submit(JobLane::Background, self.cancel.clone(), move |_| {
                let contents = context.read(job);
                reply.send(contents);
            })?;
        Ok(())
    }

    fn wait_for_one(&mut self) -> Result<(), EngineError> {
        let Ok(result) = self.results.recv() else {
            self.jobs = 0;
            return Ok(());
        };
        self.jobs -= 1;
        self.memory -= result.memory;
        self.record(result.id, result.contents)
    }

    fn record(
        &mut self,
        id: FileId,
        contents: Option<Box<FileContents>>,
    ) -> Result<(), EngineError> {
        if let Some(contents) = contents {
            if contents.grid_thumb.is_some() {
                self.counts.built += 1;
            } else {
                self.counts.failed += 1;
            }
            self.unsaved.push((id, contents));
        } else {
            self.counts.failed += 1;
        }
        if self.unsaved.len() >= COMMIT_ITEMS || self.last_commit.elapsed() >= COMMIT_INTERVAL {
            self.commit()?;
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<(), EngineError> {
        self.last_commit = Instant::now();
        if !self.unsaved.is_empty() {
            // The index may only point to thumbnails that are safely on disk.
            self.context
                .packs
                .lock()
                .map_err(|_| EngineError::LockPoisoned)?
                .sync_data()?;
            let mut saved = Vec::with_capacity(self.unsaved.len());
            for (id, contents) in self.unsaved.drain(..) {
                saved.push(contents.content_hash);
                self.writer
                    .send(DbWriteCmd::StoreContents { id, contents })?;
            }
            self.writer.flush()?;
            self.context.known.forget(&saved);
        }
        (self.on_progress)(self.counts);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_panic_or_cancelled_job_still_reports_a_result() {
        let scheduler = JobScheduler::new(SchedulerConfig {
            foreground_threads: 1,
            background_threads: 1,
            on_background_thread_start: None,
        })
        .expect("scheduler");
        let (tx, results) = crossbeam_channel::unbounded();
        let reply = |id| Reply {
            results: tx.clone(),
            result: Some(FileResult {
                id: FileId(id),
                memory: 1,
                contents: None,
            }),
        };
        let panics = reply(1);
        scheduler
            .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                let _reply = panics;
                panic!("simulated decoder panic");
            })
            .expect("submit");
        let cancelled = CancelToken::standalone();
        cancelled.cancel();
        let never_runs = reply(2);
        scheduler
            .submit(JobLane::Background, cancelled, move |_| {
                never_runs.send(None);
            })
            .expect("submit");
        let mut ids: Vec<_> = (0..2)
            .map(|_| {
                results
                    .recv_timeout(Duration::from_secs(5))
                    .expect("result")
                    .id
                    .0
            })
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        scheduler.shutdown();
    }

    #[test]
    fn budget_scales_with_threads_and_large_jobs_run_solo() {
        #[cfg(target_pointer_width = "32")]
        assert_eq!(memory_limit(19), 128 * MB);
        #[cfg(not(target_pointer_width = "32"))]
        {
            assert_eq!(memory_limit(1), 512 * MB);
            assert_eq!(memory_limit(4), 512 * MB);
            assert_eq!(memory_limit(8), 768 * MB);
            assert_eq!(memory_limit(19), 1536 * MB);
        }

        let limit = memory_limit(8);
        assert!(can_admit(0, 8, 0, SOLO_THRESHOLD + 1, limit));
        assert!(!can_admit(1, 8, 1, SOLO_THRESHOLD + 1, limit));
        assert!(!can_admit(1, 8, u128::from(limit + 1), 1, limit));
        assert!(!can_admit(1, 8, u128::from(limit), 1, limit));
        assert!(can_admit(1, 8, u128::from(limit / 2), limit / 2, limit));
        assert!(can_admit(0, 8, 0, u64::MAX, limit));
        assert!(!can_admit(1, 8, u128::from(u64::MAX), 1, limit));

        // Drive real JobScheduler with mixed normal + solo (> 400 MiB, incl. u64::MAX) jobs.
        let scheduler = JobScheduler::new(SchedulerConfig {
            foreground_threads: 1,
            background_threads: 4,
            on_background_thread_start: None,
        })
        .expect("scheduler");
        let (tx, rx) = crossbeam_channel::unbounded();
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let max_during_solo = std::sync::Arc::new(AtomicUsize::new(0));
        let plan: [u64; 6] = [
            limit / 2,
            limit / 2,
            SOLO_THRESHOLD + 1,
            u64::MAX,
            limit / 2,
            limit / 2,
        ];

        let mut jobs = 0usize;
        let mut used = 0u128;
        let mut completed = 0usize;
        for (idx, &mem) in plan.iter().enumerate() {
            while !can_admit(jobs, 8, used, mem, limit) {
                let res: FileResult = rx.recv_timeout(Duration::from_secs(5)).expect("drain");
                jobs -= 1;
                used -= res.memory;
                completed += 1;
            }
            if jobs > 0 {
                assert!(used + u128::from(mem) <= u128::from(limit));
            }
            jobs += 1;
            used += u128::from(mem);
            let reply = Reply {
                results: tx.clone(),
                result: Some(FileResult {
                    id: FileId(idx as i64),
                    memory: u128::from(mem),
                    contents: None,
                }),
            };
            let active = std::sync::Arc::clone(&active);
            let max_over = std::sync::Arc::clone(&max_during_solo);
            let solo = mem > SOLO_THRESHOLD || mem > limit;
            scheduler
                .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                    let now = active.fetch_add(1, Ordering::AcqRel) + 1;
                    if solo {
                        max_over.fetch_max(now, Ordering::AcqRel);
                    }
                    thread::sleep(Duration::from_millis(15));
                    active.fetch_sub(1, Ordering::AcqRel);
                    reply.send(None);
                })
                .expect("submit");
        }
        while jobs > 0 {
            let res = rx.recv_timeout(Duration::from_secs(5)).expect("drain");
            jobs -= 1;
            used -= res.memory;
            completed += 1;
        }
        assert_eq!(completed, plan.len());
        assert_eq!(used, 0);
        assert_eq!(max_during_solo.load(Ordering::Acquire), 1);
        scheduler.shutdown();
    }
}
