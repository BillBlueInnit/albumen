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
use super::read::{FileJob, ReadContext};
use super::{EngineError, HeadlessEngine, validate_rel_path};

const PAGE: usize = 4096;
const MEMORY_LIMIT: u64 = 256 * 1024 * 1024;
const COMMIT_ITEMS: usize = 256;
const COMMIT_INTERVAL: Duration = Duration::from_millis(500);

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
            context: self.read_context(),
            scheduler: JobScheduler::new(SchedulerConfig {
                foreground_threads: 1,
                background_threads: threads,
                on_background_thread_start: Some(thread_hook(pace)),
            })?,
            cancel: CancelToken::standalone(),
            max_jobs: threads * 2,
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

struct FileResult {
    id: FileId,
    memory: u64,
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
    results_tx: Sender<FileResult>,
    results: Receiver<FileResult>,
    jobs: usize,
    memory: u64,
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
        let job = FileJob {
            path: root.path.join(rel_path),
            key: PoisonKey::from_volume_and_path(
                &root.volume_key,
                &item.rel_path,
                item.file_size,
                item.mtime_ns,
            ),
            item,
        };
        let memory = job.memory();
        while self.jobs > 0
            && (self.jobs >= self.max_jobs || self.memory.saturating_add(memory) > MEMORY_LIMIT)
        {
            self.wait_for_one()?;
        }
        self.jobs += 1;
        self.memory += memory;
        let reply = Reply {
            results: self.results_tx.clone(),
            result: Some(FileResult {
                id: job.item.id,
                memory,
                contents: None,
            }),
        };
        let context = self.context.clone();
        self.scheduler
            .submit(JobLane::Background, self.cancel.clone(), move |_| {
                let contents = context.read(&job);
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
        if let Some(contents) = result.contents {
            if contents.grid_thumb.is_some() {
                self.counts.built += 1;
            } else {
                self.counts.failed += 1;
            }
            self.unsaved.push((result.id, contents));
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
            for (id, contents) in self.unsaved.drain(..) {
                self.writer
                    .send(DbWriteCmd::StoreContents { id, contents })?;
            }
            self.writer.flush()?;
        }
        (self.on_progress)(self.counts);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
