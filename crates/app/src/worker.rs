//! The one background-thread loop shared by every controller (ADR 0012).
//!
//! A controller supplies a [`JobQueue`] that decides priority and coalescing. The
//! [`Worker`] owns the thread, sleeps while the queue is empty, and joins on drop.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

/// Scheduling policy of one worker.
pub(crate) trait JobQueue: Default + Send + 'static {
    type Job;

    /// Takes the next job to run.
    fn pop(&mut self) -> Option<Self::Job>;

    /// Drops jobs that only refresh the UI. Whatever stays queued (anything the
    /// user asked to change) still runs before the thread exits.
    fn discard_on_shutdown(&mut self);
}

/// Jobs run strictly in order, all of them surviving shutdown.
impl<J: Send + 'static> JobQueue for VecDeque<J> {
    type Job = J;

    fn pop(&mut self) -> Option<J> {
        self.pop_front()
    }

    fn discard_on_shutdown(&mut self) {}
}

#[derive(Default)]
struct State<Q> {
    stop: bool,
    queue: Q,
}

#[derive(Default)]
struct Shared<Q> {
    state: Mutex<State<Q>>,
    wake: Condvar,
}

impl<Q> Shared<Q> {
    fn lock(&self) -> MutexGuard<'_, State<Q>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct Worker<Q: JobQueue> {
    shared: Arc<Shared<Q>>,
    thread: Option<JoinHandle<()>>,
}

impl<Q: JobQueue> std::fmt::Debug for Worker<Q> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl<Q: JobQueue> Worker<Q> {
    /// Starts the thread. `init` runs on it first, so it can open database
    /// connections there, and returns the closure that handles each job.
    pub(crate) fn spawn<R>(name: &str, init: impl FnOnce() -> R + Send + 'static) -> Self
    where
        R: FnMut(Q::Job),
    {
        let shared = Arc::new(Shared::<Q>::default());
        let state = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let mut run = init();
                while let Some(job) = next_job(&state) {
                    run(job);
                }
            })
            .ok();
        Self { shared, thread }
    }

    /// Edits the queue under its lock, then wakes the thread.
    pub(crate) fn submit(&self, edit: impl FnOnce(&mut Q)) {
        edit(&mut self.shared.lock().queue);
        self.shared.wake.notify_one();
    }

    /// Finishes the jobs that must not be lost and joins the thread.
    pub(crate) fn shutdown(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
            state.queue.discard_on_shutdown();
        }
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl<Q: JobQueue> Drop for Worker<Q> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn next_job<Q: JobQueue>(shared: &Shared<Q>) -> Option<Q::Job> {
    let mut state = shared.lock();
    loop {
        if let Some(job) = state.queue.pop() {
            return Some(job);
        }
        if state.stop {
            return None;
        }
        state = shared
            .wake
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// Counter shared with a worker so it can skip requests the UI has superseded.
#[derive(Debug, Clone, Default)]
pub(crate) struct Generation(Arc<AtomicU64>);

impl Generation {
    /// Invalidates every earlier request and returns the new generation.
    pub(crate) fn bump(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn is_stale(&self, generation: u64) -> bool {
        generation < self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[derive(Default)]
    struct Mixed {
        edits: VecDeque<u32>,
        refresh: Option<u32>,
    }

    impl JobQueue for Mixed {
        type Job = u32;

        fn pop(&mut self) -> Option<u32> {
            self.edits.pop_front().or_else(|| self.refresh.take())
        }

        fn discard_on_shutdown(&mut self) {
            self.refresh = None;
        }
    }

    #[test]
    fn shutdown_finishes_edits_and_drops_refreshes() {
        let (done, results) = mpsc::channel();
        let (started, on_started) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let mut worker = Worker::<Mixed>::spawn("test-worker", move || {
            move |job| {
                if job == 0 {
                    let _ = started.send(());
                    let _ = gate.recv();
                }
                let _ = done.send(job);
            }
        });
        worker.submit(|q| q.edits.push_back(0));
        on_started.recv().expect("first job started");
        // Queue more work while the thread is busy, then close.
        worker.submit(|q| {
            q.edits.extend([1, 2]);
            q.refresh = Some(99);
        });
        let shared = Arc::clone(&worker.shared);
        let closer = thread::spawn(move || worker.shutdown());
        while !shared.lock().stop {
            thread::yield_now();
        }
        release.send(()).expect("worker waits for the gate");
        closer.join().expect("shutdown");
        assert_eq!(results.iter().collect::<Vec<_>>(), [0, 1, 2]);
    }

    #[test]
    fn idle_worker_joins_and_generation_marks_older_requests() {
        drop(Worker::<VecDeque<()>>::spawn("test-idle", || |()| {}));
        let latest = Generation::default();
        let first = latest.bump();
        assert!(!latest.is_stale(first));
        let second = latest.clone().bump();
        assert!(latest.is_stale(first) && !latest.is_stale(second));
        assert_eq!(latest.current(), second);
    }
}
