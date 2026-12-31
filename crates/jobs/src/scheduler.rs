//! Three-lane priority job scheduler with separate foreground and background pools (ADR 0012, ADR 0021).

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use crate::JobsError;
use crate::cancel::CancelToken;

/// Priority lane for scheduled jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobLane {
    /// Highest priority on the foreground pool, popped LIFO so the newest
    /// viewport request runs first. Stale generations are dropped before running.
    Visible,
    /// Medium priority on the foreground pool, popped FIFO after `Visible`.
    Prefetch,
    /// Lowest priority, executed strictly on the dedicated background pool (FIFO).
    Background,
}

/// Optional initializer run once on each background worker thread.
///
/// The returned guard is kept alive for the lifetime of the thread and dropped
/// on the same worker thread, so `!Send`/`!Sync` guards such as
/// `platform_win::power::BackgroundThreadGuard` can be attached without
/// `albumen-jobs` depending on `albumen-platform-win` (ADR 0021).
pub type BackgroundThreadHook = Box<dyn Fn() -> Box<dyn Any> + Send + Sync>;

type SharedBackgroundThreadHook = Arc<dyn Fn() -> Box<dyn Any> + Send + Sync>;
type JobFn = Box<dyn FnOnce(&CancelToken) + Send + 'static>;

/// Configuration for [`JobScheduler`].
pub struct SchedulerConfig {
    /// Worker count for `Visible` and `Prefetch` lanes (`0` is clamped to `1`).
    pub foreground_threads: usize,
    /// Worker count for the `Background` lane (`0` is clamped to `1`).
    pub background_threads: usize,
    /// Optional per-thread guard hook invoked on each background worker thread.
    pub on_background_thread_start: Option<BackgroundThreadHook>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        let cores = thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(4);
        Self {
            foreground_threads: cores.clamp(1, 4),
            background_threads: (cores / 2).clamp(1, 2),
            on_background_thread_start: None,
        }
    }
}

impl fmt::Debug for SchedulerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulerConfig")
            .field("foreground_threads", &self.foreground_threads)
            .field("background_threads", &self.background_threads)
            .field(
                "on_background_thread_start",
                &self.on_background_thread_start.as_ref().map(|_| "<hook>"),
            )
            .finish()
    }
}

/// Snapshot of scheduler queue depths and counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerStats {
    /// Pending jobs in the `Visible` lane.
    pub visible_pending: usize,
    /// Pending jobs in the `Prefetch` lane.
    pub prefetch_pending: usize,
    /// Pending jobs in the `Background` lane.
    pub background_pending: usize,
    /// Total jobs dropped before execution due to cancellation or stale generation.
    pub dropped_cancelled: u64,
    /// Total jobs that finished running without panicking.
    pub completed: u64,
    /// Total jobs whose closure panicked and was caught by a worker loop.
    pub panicked: u64,
}

struct QueuedJob {
    token: CancelToken,
    task: JobFn,
}

struct QueueState {
    visible: Vec<QueuedJob>,
    prefetch: VecDeque<QueuedJob>,
    background: VecDeque<QueuedJob>,
    shutdown: bool,
}

impl fmt::Debug for QueueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueueState")
            .field("visible_len", &self.visible.len())
            .field("prefetch_len", &self.prefetch.len())
            .field("background_len", &self.background.len())
            .field("shutdown", &self.shutdown)
            .finish()
    }
}

#[derive(Debug)]
struct SharedState {
    state: Mutex<QueueState>,
    fg_cond: Condvar,
    bg_cond: Condvar,
    dropped_cancelled: AtomicU64,
    completed: AtomicU64,
    panicked: AtomicU64,
}

/// Two-pool, three-lane priority scheduler with cooperative cancellation and
/// panic-isolated workers.
#[derive(Debug)]
pub struct JobScheduler {
    shared: Arc<SharedState>,
    foreground_workers: Vec<JoinHandle<()>>,
    background_workers: Vec<JoinHandle<()>>,
}

impl JobScheduler {
    /// Spawns bounded foreground and background worker pools.
    pub fn new(config: SchedulerConfig) -> Result<Self, JobsError> {
        let fg_count = config.foreground_threads.max(1);
        let bg_count = config.background_threads.max(1);
        let bg_hook: Option<SharedBackgroundThreadHook> =
            config.on_background_thread_start.map(Arc::from);

        let shared = Arc::new(SharedState {
            state: Mutex::new(QueueState {
                visible: Vec::new(),
                prefetch: VecDeque::new(),
                background: VecDeque::new(),
                shutdown: false,
            }),
            fg_cond: Condvar::new(),
            bg_cond: Condvar::new(),
            dropped_cancelled: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            panicked: AtomicU64::new(0),
        });

        let mut scheduler = Self {
            shared: Arc::clone(&shared),
            foreground_workers: Vec::with_capacity(fg_count),
            background_workers: Vec::with_capacity(bg_count),
        };

        for idx in 0..fg_count {
            let shared_worker = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("albumen-fg-{idx}"))
                .spawn(move || foreground_worker_loop(&shared_worker))?;
            scheduler.foreground_workers.push(handle);
        }

        for idx in 0..bg_count {
            let shared_worker = Arc::clone(&shared);
            let hook_worker = bg_hook.clone();
            let handle = thread::Builder::new()
                .name(format!("albumen-bg-{idx}"))
                .spawn(move || background_worker_loop(&shared_worker, hook_worker))?;
            scheduler.background_workers.push(handle);
        }

        Ok(scheduler)
    }

    /// Enqueues `task` on `lane` guarded by `token`.
    ///
    /// Already-cancelled tokens are dropped immediately without running `task`.
    pub fn submit<F>(&self, lane: JobLane, token: CancelToken, task: F) -> Result<(), JobsError>
    where
        F: FnOnce(&CancelToken) + Send + 'static,
    {
        // Allocate the boxed closure outside the queue mutex to minimize lock hold time.
        let job = QueuedJob {
            token,
            task: Box::new(task),
        };

        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.shutdown {
            drop(state);
            drop(job);
            return Err(JobsError::SchedulerClosed);
        }
        if job.token.is_cancelled() {
            drop(state);
            drop(job);
            self.shared
                .dropped_cancelled
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }

        match lane {
            JobLane::Visible => {
                state.visible.push(job);
                drop(state);
                self.shared.fg_cond.notify_one();
            }
            JobLane::Prefetch => {
                state.prefetch.push_back(job);
                drop(state);
                self.shared.fg_cond.notify_one();
            }
            JobLane::Background => {
                state.background.push_back(job);
                drop(state);
                self.shared.bg_cond.notify_one();
            }
        }
        Ok(())
    }

    /// Returns a point-in-time snapshot of queue lengths and counters.
    pub fn stats(&self) -> SchedulerStats {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        SchedulerStats {
            visible_pending: state.visible.len(),
            prefetch_pending: state.prefetch.len(),
            background_pending: state.background.len(),
            dropped_cancelled: self.shared.dropped_cancelled.load(Ordering::Relaxed),
            completed: self.shared.completed.load(Ordering::Relaxed),
            panicked: self.shared.panicked.load(Ordering::Relaxed),
        }
    }

    /// Signals all workers to stop, drops unstarted queued jobs, and joins every
    /// worker thread cleanly.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        let (dropped_visible, dropped_prefetch, dropped_background) = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.shutdown {
                (Vec::new(), VecDeque::new(), VecDeque::new())
            } else {
                state.shutdown = true;
                (
                    std::mem::take(&mut state.visible),
                    std::mem::take(&mut state.prefetch),
                    std::mem::take(&mut state.background),
                )
            }
        };

        self.shared.fg_cond.notify_all();
        self.shared.bg_cond.notify_all();

        // Drop unstarted closures outside the mutex lock.
        drop(dropped_visible);
        drop(dropped_prefetch);
        drop(dropped_background);

        for handle in self.foreground_workers.drain(..) {
            let _ = handle.join();
        }
        for handle in self.background_workers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for JobScheduler {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn foreground_worker_loop(shared: &SharedState) {
    while let Some(job) = pop_foreground(shared) {
        execute_isolated(shared, job);
    }
}

fn background_worker_loop(shared: &SharedState, hook: Option<SharedBackgroundThreadHook>) {
    let _thread_guard = hook.as_ref().map(|init| init());
    while let Some(job) = pop_background(shared) {
        execute_isolated(shared, job);
    }
}

fn execute_isolated(shared: &SharedState, job: QueuedJob) {
    // `PoisonGuard::drop` inside `job.task` still observes `std::thread::panicking() == true`
    // during unwind before `catch_unwind` catches it here, keeping unmatched BEGIN records intact.
    match catch_unwind(AssertUnwindSafe(|| (job.task)(&job.token))) {
        Ok(()) => {
            shared.completed.fetch_add(1, Ordering::Relaxed);
        }
        Err(_) => {
            shared.panicked.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn pop_foreground(shared: &SharedState) -> Option<QueuedJob> {
    pop(shared, &shared.fg_cond, |state| {
        state.visible.pop().or_else(|| state.prefetch.pop_front())
    })
}

fn pop_background(shared: &SharedState) -> Option<QueuedJob> {
    pop(shared, &shared.bg_cond, |state| {
        state.background.pop_front()
    })
}

/// Waits for the next job that is still wanted. `None` once the scheduler shuts down.
fn pop(
    shared: &SharedState,
    wakeup: &Condvar,
    take: impl Fn(&mut QueueState) -> Option<QueuedJob>,
) -> Option<QueuedJob> {
    let lock = || shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    let mut state = lock();
    loop {
        if state.shutdown {
            return None;
        }
        match take(&mut state) {
            Some(job) if job.token.is_cancelled() => {
                shared.dropped_cancelled.fetch_add(1, Ordering::Relaxed);
                // Outside of the lock, and never after waiting for another job. Dropping it can
                // be what somebody waits for before there are any others.
                drop(state);
                drop(job);
                state = lock();
            }
            Some(job) => return Some(job),
            None => state = wakeup.wait(state).unwrap_or_else(PoisonError::into_inner),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancel::ViewportGeneration;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    fn test_config() -> SchedulerConfig {
        SchedulerConfig {
            foreground_threads: 1,
            background_threads: 1,
            on_background_thread_start: None,
        }
    }

    /// Whoever hands out jobs may wait until each of them has run or is gone.
    #[test]
    fn cancelled_jobs_are_dropped_although_no_other_job_follows() {
        for lane in [JobLane::Visible, JobLane::Prefetch, JobLane::Background] {
            let scheduler = JobScheduler::new(test_config()).unwrap();
            let token = CancelToken::standalone();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            scheduler
                .submit(lane, CancelToken::standalone(), move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                })
                .unwrap();
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (held_by_jobs, all_gone) = mpsc::channel::<()>();
            for _ in 0..3 {
                let held = held_by_jobs.clone();
                scheduler
                    .submit(lane, token.clone(), move |_| drop(held))
                    .unwrap();
            }
            drop(held_by_jobs);
            token.cancel();
            release_tx.send(()).unwrap();
            assert_eq!(
                all_gone.recv_timeout(Duration::from_secs(5)),
                Err(mpsc::RecvTimeoutError::Disconnected),
                "{lane:?}: a sleeping worker still holds them"
            );
            scheduler.shutdown();
        }
    }

    #[test]
    fn visible_runs_ahead_of_prefetch_and_is_lifo() {
        let scheduler = JobScheduler::new(test_config()).unwrap();
        let vp = ViewportGeneration::new();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (order_tx, order_rx) = mpsc::channel();

        // Hold the single foreground worker so subsequent jobs accumulate in the queues.
        scheduler
            .submit(JobLane::Visible, vp.token(), move |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for label in ["p1", "p2"] {
            let tx = order_tx.clone();
            scheduler
                .submit(JobLane::Prefetch, vp.token(), move |_| {
                    tx.send(label).unwrap();
                })
                .unwrap();
        }
        for label in ["v1", "v2", "v3"] {
            let tx = order_tx.clone();
            scheduler
                .submit(JobLane::Visible, vp.token(), move |_| {
                    tx.send(label).unwrap();
                })
                .unwrap();
        }

        release_tx.send(()).unwrap();

        let mut order = Vec::new();
        for _ in 0..5 {
            order.push(order_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(order, vec!["v3", "v2", "v1", "p1", "p2"]);

        scheduler.shutdown();
    }

    #[test]
    fn background_is_fifo_and_never_blocks_visible() {
        let scheduler = JobScheduler::new(test_config()).unwrap();
        let vp = ViewportGeneration::new();

        let (bg_entered_tx, bg_entered_rx) = mpsc::channel();
        let (bg_release_tx, bg_release_rx) = mpsc::channel();
        let (bg_order_tx, bg_order_rx) = mpsc::channel();
        let (vis_done_tx, vis_done_rx) = mpsc::channel();

        scheduler
            .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                bg_entered_tx.send(()).unwrap();
                bg_release_rx.recv().unwrap();
            })
            .unwrap();
        bg_entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for label in ["b1", "b2", "b3"] {
            let tx = bg_order_tx.clone();
            scheduler
                .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                    tx.send(label).unwrap();
                })
                .unwrap();
        }

        // Background is completely saturated, yet Visible must still finish immediately.
        scheduler
            .submit(JobLane::Visible, vp.token(), move |_| {
                vis_done_tx.send("visible-ok").unwrap();
            })
            .unwrap();
        assert_eq!(
            vis_done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "visible-ok"
        );

        bg_release_tx.send(()).unwrap();

        let mut bg_order = Vec::new();
        for _ in 0..3 {
            bg_order.push(bg_order_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(bg_order, vec!["b1", "b2", "b3"]);

        scheduler.shutdown();
    }

    #[test]
    fn stale_generation_and_cancelled_jobs_are_dropped_before_running() {
        let scheduler = JobScheduler::new(test_config()).unwrap();
        let vp = ViewportGeneration::new();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (ran_tx, ran_rx) = mpsc::channel();

        scheduler
            .submit(JobLane::Visible, vp.token(), move |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        for label in ["stale-v1", "stale-v2"] {
            let tx = ran_tx.clone();
            scheduler
                .submit(JobLane::Visible, vp.token(), move |_| {
                    tx.send(label).unwrap();
                })
                .unwrap();
        }

        let cancelled_prefetch = vp.token();
        let tx_pf = ran_tx.clone();
        scheduler
            .submit(JobLane::Prefetch, cancelled_prefetch.clone(), move |_| {
                tx_pf.send("stale-pf").unwrap();
            })
            .unwrap();
        cancelled_prefetch.cancel();

        vp.bump();

        let tx_pre = ran_tx.clone();
        scheduler
            .submit(JobLane::Visible, vp.token_at(0), move |_| {
                tx_pre.send("already-stale").unwrap();
            })
            .unwrap();

        for label in ["fresh-1", "fresh-2"] {
            let tx = ran_tx.clone();
            scheduler
                .submit(JobLane::Visible, vp.token(), move |_| {
                    tx.send(label).unwrap();
                })
                .unwrap();
        }

        release_tx.send(()).unwrap();

        let ran = vec![
            ran_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ran_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ];
        assert_eq!(ran, vec!["fresh-2", "fresh-1"]);
        assert!(ran_rx.recv_timeout(Duration::from_millis(100)).is_err());

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let stats = loop {
            let s = scheduler.stats();
            if (s.completed == 3 && s.dropped_cancelled == 4)
                || std::time::Instant::now() >= deadline
            {
                break s;
            }
            thread::yield_now();
        };
        assert_eq!(stats.dropped_cancelled, 4);
        assert_eq!(stats.completed, 3); // gate + 2 fresh
        assert_eq!(stats.panicked, 0);

        scheduler.shutdown();
    }

    #[test]
    fn panicking_job_does_not_kill_workers_and_preserves_poison_begin() {
        let dir = tempfile::tempdir().unwrap();
        let journal_path = dir.path().join("poison.journal");
        let journal = Arc::new(crate::poison::PoisonJournal::open(&journal_path).unwrap());
        let poison_key =
            crate::poison::PoisonKey::from_volume_and_path("vol-1", "bad_decoder.heic", 123, 456);

        let scheduler = JobScheduler::new(test_config()).unwrap();

        let j_bg = Arc::clone(&journal);
        let (bg_ok_tx, bg_ok_rx) = mpsc::channel();
        scheduler
            .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                let _guard = j_bg.guard(poison_key).unwrap();
                panic!("simulated background decoder panic");
            })
            .unwrap();
        scheduler
            .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                bg_ok_tx.send("bg-survived").unwrap();
            })
            .unwrap();
        assert_eq!(
            bg_ok_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "bg-survived"
        );

        let (fg_ok_tx, fg_ok_rx) = mpsc::channel();
        scheduler
            .submit(JobLane::Visible, CancelToken::standalone(), move |_| {
                panic!("simulated foreground decoder panic");
            })
            .unwrap();
        scheduler
            .submit(JobLane::Visible, CancelToken::standalone(), move |_| {
                fg_ok_tx.send("fg-survived").unwrap();
            })
            .unwrap();
        assert_eq!(
            fg_ok_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "fg-survived"
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let stats = loop {
            let s = scheduler.stats();
            if (s.completed == 2 && s.panicked == 2) || std::time::Instant::now() >= deadline {
                break s;
            }
            thread::yield_now();
        };
        assert_eq!(stats.completed, 2);
        assert_eq!(stats.panicked, 2);

        scheduler.shutdown();
        drop(journal);
        assert_eq!(
            crate::poison::read_unmatched_begins(&journal_path).unwrap(),
            vec![poison_key]
        );
    }

    #[test]
    fn submit_after_shutdown_returns_scheduler_closed() {
        let mut scheduler = JobScheduler::new(test_config()).unwrap();
        scheduler.shutdown_inner();

        let err = scheduler
            .submit(JobLane::Background, CancelToken::standalone(), |_| {})
            .unwrap_err();
        assert!(matches!(err, JobsError::SchedulerClosed));
    }

    #[test]
    fn background_hook_runs_only_on_background_threads_and_drops_on_shutdown() {
        struct NotSendGuard {
            dropped: Arc<AtomicUsize>,
            _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
        }
        impl Drop for NotSendGuard {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, Ordering::AcqRel);
            }
        }

        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));

        let started_hook = Arc::clone(&started);
        let dropped_hook = Arc::clone(&dropped);

        let scheduler = JobScheduler::new(SchedulerConfig {
            foreground_threads: 2,
            background_threads: 2,
            on_background_thread_start: Some(Box::new(move || {
                started_hook.fetch_add(1, Ordering::AcqRel);
                Box::new(NotSendGuard {
                    dropped: Arc::clone(&dropped_hook),
                    _not_send: std::marker::PhantomData,
                })
            })),
        })
        .unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        for _ in 0..4 {
            let tx = done_tx.clone();
            scheduler
                .submit(JobLane::Background, CancelToken::standalone(), move |_| {
                    let name = thread::current().name().unwrap_or_default().to_owned();
                    tx.send(name).unwrap();
                })
                .unwrap();
        }
        for _ in 0..4 {
            let name = done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(name.starts_with("albumen-bg-"), "unexpected thread {name}");
        }

        scheduler.shutdown();
        assert_eq!(started.load(Ordering::Acquire), 2);
        assert_eq!(dropped.load(Ordering::Acquire), 2);
    }

    #[test]
    fn shutdown_with_many_queued_jobs_joins_cleanly() {
        let scheduler = JobScheduler::new(test_config()).unwrap();
        for _ in 0..200 {
            scheduler
                .submit(JobLane::Background, CancelToken::standalone(), |_| {
                    thread::yield_now();
                })
                .unwrap();
        }
        scheduler.shutdown();
    }
}
