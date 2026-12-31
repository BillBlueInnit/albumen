//! Background job scheduling (ADR 0012).
//!
//! * Three priority lanes: `Visible` (LIFO) > `Prefetch` (FIFO) > `Background` (FIFO).
//! * Every job carries a [`CancelToken`] tied to a [`ViewportGeneration`]; jobs
//!   for cells that scrolled off-screen are dropped before they start.
//! * Two bounded thread pools: a normal-priority foreground pool (`Visible` and
//!   `Prefetch`) and a background pool (`Background` only) with an optional
//!   thread-start guard hook so `albumen-core-api` can wire EcoQoS / low I/O
//!   priority without this crate depending on `albumen-platform-win` (ADR 0021).
//! * Worker loops catch unwinding panics around task execution so a crashing
//!   pure-Rust decoder never permanently kills a worker thread or deadlocks
//!   waiters.
//! * Append-only poison-file journal ([`PoisonJournal`]) storing BLAKE3-hashed
//!   volume keys and relative paths keyed by per-attempt IDs so user paths are
//!   never written to disk (ADR 0020) and entries survive `index.db` rebuilds.
//! * Zero async runtime (`tokio` is banned).
#![forbid(unsafe_code)]

mod cancel;
mod poison;
mod scheduler;

pub use cancel::{CancelToken, ViewportGeneration};
pub use poison::{
    MAX_JOURNAL_BYTES, PoisonGuard, PoisonJournal, PoisonKey, compact_journal, forgive_unfinished,
    read_unmatched_begins, replay_and_compact,
};
pub use scheduler::{BackgroundThreadHook, JobLane, JobScheduler, SchedulerConfig, SchedulerStats};

use thiserror::Error;

/// Errors returned by job scheduling and poison-journal operations.
#[derive(Debug, Error)]
pub enum JobsError {
    /// Filesystem or thread-spawning I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// A job was submitted after the scheduler began shutting down.
    #[error("job scheduler has shut down")]
    SchedulerClosed,
    /// An internal mutex protecting the poison journal was poisoned.
    #[error("poison journal lock poisoned")]
    LockPoisoned,
}

/// Give canceled, read-only workers one shared grace period. Dropping a still
/// running JoinHandle detaches it: a native codec or disconnected disk can
/// block indefinitely. Never use this for a pending user write.
pub fn finish_workers(
    workers: impl IntoIterator<Item = std::thread::JoinHandle<()>>,
    grace: std::time::Duration,
) {
    let start = std::time::Instant::now();
    for worker in workers {
        while !worker.is_finished() {
            let left = grace.saturating_sub(start.elapsed());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(std::time::Duration::from_millis(1)));
        }
        // is_finished can precede thread-local destructors. Do not wait on
        // arbitrary platform cleanup, even after the Rust closure returned.
    }
}
