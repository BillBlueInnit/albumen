//! Moves [`CoreEvent`]s from core threads to the Slint event loop.
//!
//! At most one wakeup is queued at a time, and events from an outdated viewport
//! are dropped before they reach the UI thread (`PERF-02`).
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use albumen_core_api::CoreEvent;

use crate::shell::with_shell;

const MAX_QUEUE_LEN: usize = 64;
const MAX_DRAIN_PER_TICK: usize = 16;

#[derive(Debug)]
pub(crate) struct EventBridge {
    scheduled: AtomicBool,
    min_generation: Arc<AtomicU64>,
    queue: Mutex<VecDeque<CoreEvent>>,
}

impl EventBridge {
    pub(crate) fn new(min_generation: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            scheduled: AtomicBool::new(false),
            min_generation,
            queue: Mutex::new(VecDeque::with_capacity(MAX_QUEUE_LEN)),
        })
    }

    /// Forwards `events` until the core that sends them shuts down.
    pub(crate) fn forward(
        self: &Arc<Self>,
        name: &str,
        events: Receiver<CoreEvent>,
    ) -> io::Result<JoinHandle<()>> {
        let bridge = Arc::clone(self);
        thread::Builder::new().name(name.to_owned()).spawn(move || {
            while let Ok(event) = events.recv() {
                if !bridge.push(event) {
                    break;
                }
            }
        })
    }

    /// Queues one event. Returns `false` once the event loop is gone.
    pub(crate) fn push(self: &Arc<Self>, event: CoreEvent) -> bool {
        let min_generation = self.min_generation.load(Ordering::Acquire);
        if generation_of(&event) < min_generation {
            return true;
        }
        let Ok(mut queue) = self.queue.lock() else {
            return false;
        };
        queue.retain(|item| generation_of(item) >= min_generation);
        // Of several reports about the same thing, only the newest matters.
        queue.retain(|item| {
            !matches!(
                (item, &event),
                (CoreEvent::LibraryChanged, CoreEvent::LibraryChanged)
                    | (
                        CoreEvent::ScanProgress { .. },
                        CoreEvent::ScanProgress { .. }
                    )
            )
        });
        if queue.len() >= MAX_QUEUE_LEN
            && let Some(oldest) = queue
                .iter()
                .position(|item| generation_of(item) != u64::MAX)
        {
            queue.remove(oldest);
        }
        queue.push_back(event);
        drop(queue);
        self.schedule()
    }

    /// Requests a drain unless one is already pending.
    fn schedule(self: &Arc<Self>) -> bool {
        self.scheduled.swap(true, Ordering::AcqRel) || self.wake()
    }

    fn wake(self: &Arc<Self>) -> bool {
        let bridge = Arc::clone(self);
        let awake = slint::invoke_from_event_loop(move || bridge.drain()).is_ok();
        if !awake {
            self.scheduled.store(false, Ordering::Release);
        }
        awake
    }

    fn drain(self: &Arc<Self>) {
        let (batch, has_more) = self.next_batch();
        if !batch.is_empty() {
            with_shell(|shell| shell.apply_core_events(batch));
        }
        if has_more {
            self.wake();
            return;
        }
        self.scheduled.store(false, Ordering::Release);
        // An event may have arrived between the last pop and the store above.
        if self.queue.lock().is_ok_and(|queue| !queue.is_empty()) {
            self.schedule();
        }
    }

    fn next_batch(&self) -> (Vec<CoreEvent>, bool) {
        let min_generation = self.min_generation.load(Ordering::Acquire);
        let mut batch = Vec::with_capacity(MAX_DRAIN_PER_TICK);
        let Ok(mut queue) = self.queue.lock() else {
            return (batch, false);
        };
        while batch.len() < MAX_DRAIN_PER_TICK {
            let Some(event) = queue.pop_front() else {
                break;
            };
            if generation_of(&event) >= min_generation {
                batch.push(event);
            }
        }
        (batch, !queue.is_empty())
    }
}

/// Library events describe the whole timeline, so no viewport change outdates them.
fn generation_of(event: &CoreEvent) -> u64 {
    match event {
        CoreEvent::LibraryChanged
        | CoreEvent::ScanProgress { .. }
        | CoreEvent::ScanFinished { .. }
        | CoreEvent::LibraryFailed
        | CoreEvent::EditFinished(_) => u64::MAX,
        CoreEvent::ThumbnailReady(pixels) => pixels.generation,
        CoreEvent::ThumbnailFailed { generation, .. } => *generation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_core_api::ThumbnailErrorKind;
    use albumen_core_api::model::FileId;

    fn failed(generation: u64) -> CoreEvent {
        CoreEvent::ThumbnailFailed {
            item_id: FileId(1),
            generation,
            reason: ThumbnailErrorKind::IoError,
        }
    }

    #[test]
    fn batches_are_bounded_and_skip_outdated_thumbnails() {
        let min_generation = Arc::new(AtomicU64::new(0));
        let bridge = EventBridge::new(min_generation.clone());
        if let Ok(mut queue) = bridge.queue.lock() {
            queue.extend((0..20).map(failed));
            queue.push_back(CoreEvent::LibraryFailed);
        }
        let (first, more) = bridge.next_batch();
        assert_eq!((first.len(), more), (MAX_DRAIN_PER_TICK, true));
        min_generation.store(19, Ordering::Release);
        let (rest, more) = bridge.next_batch();
        assert_eq!(rest, [failed(19), CoreEvent::LibraryFailed]);
        assert!(!more);
    }
}
