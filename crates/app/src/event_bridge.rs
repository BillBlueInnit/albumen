//! Moves [`CoreEvent`]s from core threads to the Slint event loop.
//!
//! At most one wakeup is queued at a time, and events from an outdated viewport
//! are dropped before they reach the UI thread (`PERF-02`). Pictures come in portions, so that
//! copying and uploading them does not hold up a frame.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use albumen_core_api::{CoreEvent, PREVIEW_GENERATION, ThumbnailErrorKind};

use crate::shell::with_shell;

/// More than a 4K screen full of tiles, and the next one.
const MAX_QUEUE_BYTES: usize = 64 << 20;
const MAX_DRAIN_PER_TICK: usize = 16;
/// Pixels that are handed over within [`PORTION_LASTS`], and one more picture at most.
const PORTION_BYTES: usize = 1536 * 1024;
/// About a frame at 240 Hz.
const PORTION_LASTS: Duration = Duration::from_millis(4);
/// Drawing waits for the screen, and nothing is handed over meanwhile. So a screen with fewer
/// frames gets up to this many portions for each of them, and the share of the time that this
/// takes stays the same. The last tile of a full window comes about 20 ms later than without
/// portions, or 90 ms with four times the pixels and without a graphics card.
const MOST_PORTIONS: f32 = 8.;
/// Several frames at once are missed by then, which has to be found and fixed.
const NOTICEABLE: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub(crate) struct EventBridge {
    scheduled: AtomicBool,
    min_generation: Arc<AtomicU64>,
    queue: Mutex<VecDeque<CoreEvent>>,
    portion: Mutex<Portion>,
}

/// What has been handed over of the pixels that a moment has room for.
#[derive(Debug, Default)]
struct Portion {
    since: Option<Instant>,
    bytes: usize,
    room: usize,
    /// Something had to wait for the next one.
    has_more: bool,
}

impl Portion {
    /// How long to wait for the next one, if this one is used up.
    fn wait(&mut self, now: Instant) -> Option<Duration> {
        let age = self.since.map(|since| now.duration_since(since));
        if let Some(left) = age.and_then(|age| PORTION_LASTS.checked_sub(age))
            && !left.is_zero()
        {
            return self.is_used_up().then_some(left);
        }
        let share = age.filter(|_| self.has_more).map_or(1., |age| {
            (age.as_secs_f32() / PORTION_LASTS.as_secs_f32()).min(MOST_PORTIONS)
        });
        *self = Self {
            since: Some(now),
            bytes: 0,
            room: (PORTION_BYTES as f32 * share) as usize,
            has_more: false,
        };
        None
    }

    fn is_used_up(&self) -> bool {
        self.bytes >= self.room
    }
}

/// When the rest of the queue is handed over.
#[derive(Debug, PartialEq, Eq)]
enum Rest {
    Nothing,
    Soon,
    After(Duration),
}

impl EventBridge {
    pub(crate) fn new(min_generation: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            scheduled: AtomicBool::new(false),
            min_generation,
            queue: Mutex::default(),
            portion: Mutex::default(),
        })
    }

    /// The producer of the previous library has joined. Covers, strip requests
    /// and progress reports are not filtered by the viewport generation.
    pub(crate) fn forget_library(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.clear();
        }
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
        // Only tiles are asked for again, once they are known to have failed. Other pictures are
        // requested once, and without them a cover or the strip would stay empty.
        let mut bytes = queue.iter().map(bytes_of).sum::<usize>() + bytes_of(&event);
        for item in queue.iter_mut() {
            if bytes <= MAX_QUEUE_BYTES {
                break;
            }
            if let CoreEvent::ThumbnailReady(tile) = item
                && tile.generation < PREVIEW_GENERATION
            {
                bytes -= tile.rgba8.len();
                *item = CoreEvent::ThumbnailFailed {
                    item_id: tile.item_id,
                    generation: tile.generation,
                    reason: ThumbnailErrorKind::Cancelled,
                };
            }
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
        let (batch, rest) = self.next_batch(Instant::now());
        if !batch.is_empty() {
            let started = Instant::now();
            with_shell(|shell| shell.apply_core_events(batch));
            let took = started.elapsed();
            if took >= NOTICEABLE {
                tracing::warn!(ms = took.as_millis() as u64, "the window had to wait");
            }
        }
        match rest {
            Rest::Soon => {
                self.wake();
                return;
            }
            Rest::After(wait) => {
                let bridge = Arc::clone(self);
                // Timers count whole milliseconds. Rounded down, they would ask again and again.
                let wait = Duration::from_millis(wait.as_millis() as u64 + 1);
                slint::Timer::single_shot(wait, move || bridge.drain());
                return;
            }
            Rest::Nothing => {}
        }
        self.scheduled.store(false, Ordering::Release);
        // An event may have arrived between the last pop and the store above.
        if self.queue.lock().is_ok_and(|queue| !queue.is_empty()) {
            self.schedule();
        }
    }

    fn next_batch(&self, now: Instant) -> (Vec<CoreEvent>, Rest) {
        let min_generation = self.min_generation.load(Ordering::Acquire);
        let mut batch = Vec::with_capacity(MAX_DRAIN_PER_TICK);
        let (Ok(mut queue), Ok(mut portion)) = (self.queue.lock(), self.portion.lock()) else {
            return (batch, Rest::Nothing);
        };
        if let Some(wait) = portion.wait(now) {
            return (batch, Rest::After(wait));
        }
        while batch.len() < MAX_DRAIN_PER_TICK && !portion.is_used_up() {
            let Some(event) = queue.pop_front() else {
                break;
            };
            if generation_of(&event) >= min_generation {
                portion.bytes += bytes_of(&event);
                batch.push(event);
            }
        }
        portion.has_more = !queue.is_empty();
        let rest = match portion.wait(now) {
            _ if queue.is_empty() => Rest::Nothing,
            Some(wait) => Rest::After(wait),
            None => Rest::Soon,
        };
        (batch, rest)
    }
}

fn bytes_of(event: &CoreEvent) -> usize {
    match event {
        CoreEvent::ThumbnailReady(pixels) => pixels.rgba8.len(),
        _ => 0,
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
    use albumen_core_api::model::FileId;
    use albumen_core_api::{COVER_GENERATION, STRIP_GENERATION, ThumbnailPixels};

    fn failed(generation: u64) -> CoreEvent {
        failed_with(generation, ThumbnailErrorKind::IoError)
    }

    fn failed_with(generation: u64, reason: ThumbnailErrorKind) -> CoreEvent {
        CoreEvent::ThumbnailFailed {
            item_id: FileId(1),
            generation,
            reason,
        }
    }

    fn picture(edge: u32, generation: u64) -> CoreEvent {
        CoreEvent::ThumbnailReady(ThumbnailPixels {
            item_id: FileId(1),
            generation,
            width: edge,
            height: edge,
            rgba8: vec![0; (edge * edge * 4) as usize],
        })
    }

    #[test]
    fn batches_are_bounded_and_skip_outdated_thumbnails() {
        let min_generation = Arc::new(AtomicU64::new(0));
        let bridge = EventBridge::new(min_generation.clone());
        if let Ok(mut queue) = bridge.queue.lock() {
            queue.extend((0..20).map(failed));
            queue.push_back(CoreEvent::LibraryFailed);
        }
        let now = Instant::now();
        let (first, rest) = bridge.next_batch(now);
        assert_eq!((first.len(), rest), (MAX_DRAIN_PER_TICK, Rest::Soon));
        min_generation.store(19, Ordering::Release);
        let (last, rest) = bridge.next_batch(now);
        assert_eq!(last, [failed(19), CoreEvent::LibraryFailed]);
        assert_eq!(rest, Rest::Nothing);
    }

    #[test]
    fn large_pictures_leave_time_for_a_frame() {
        let bridge = EventBridge::new(Arc::new(AtomicU64::new(0)));
        let fill = |edge: u32, count: usize| {
            let mut queue = bridge.queue.lock().unwrap();
            queue.clear();
            queue.extend((0..count).map(|_| picture(edge, 1)));
        };
        let start = Instant::now();
        // Tiles of 280 px on a screen with 1.3 times the resolution, 541 KB each.
        fill(368, 8);
        let mut at = start;
        let mut handed_over = Vec::new();
        loop {
            let (batch, rest) = bridge.next_batch(at);
            handed_over.push(batch.len());
            // Nothing more until then, whoever asks.
            let Rest::After(wait) = rest else { break };
            let (early, still) = bridge.next_batch(at + wait / 2);
            assert_eq!((early.len(), still), (0, Rest::After(wait - wait / 2)));
            at += wait;
        }
        assert_eq!(handed_over, [3, 3, 2]);
        // A screen that takes 16 ms for a frame gets as much in the same time.
        let slow = at + Duration::from_secs(1);
        fill(368, 40);
        assert_eq!(bridge.next_batch(slow).0.len(), 3);
        assert_eq!(bridge.next_batch(slow + 4 * PORTION_LASTS).0.len(), 12);
        // But not after a pause in which nothing had to wait.
        let at = slow + Duration::from_secs(1);
        fill(368, 3);
        assert_eq!(bridge.next_batch(at).1, Rest::Nothing);
        let at = at + Duration::from_secs(1);
        fill(368, 40);
        assert_eq!(bridge.next_batch(at).0.len(), 3);
        // Small ones are not slowed down.
        let later = at + Duration::from_secs(1);
        fill(128, 20);
        assert_eq!(bridge.next_batch(later).0.len(), MAX_DRAIN_PER_TICK);
        assert_eq!(bridge.next_batch(later).1, Rest::Nothing);
        // One that is larger than a portion comes on its own.
        let later = later + Duration::from_secs(1);
        fill(1024, 2);
        let (batch, rest) = bridge.next_batch(later);
        assert_eq!((batch.len(), rest), (1, Rest::After(PORTION_LASTS)));
    }

    #[test]
    fn a_flood_of_tiles_does_not_displace_other_pictures() {
        let bridge = EventBridge::new(Arc::new(AtomicU64::new(0)));
        let others = [COVER_GENERATION, STRIP_GENERATION, PREVIEW_GENERATION];
        for generation in others.into_iter().chain(1..100) {
            // Without an event loop, nothing takes them out again.
            bridge.push(picture(512, generation));
        }
        let queue = bridge.queue.lock().unwrap();
        assert_eq!(queue.iter().map(bytes_of).sum::<usize>(), MAX_QUEUE_BYTES);
        // The oldest tiles are asked for again when it is their turn.
        let is_picture = |event: &CoreEvent| bytes_of(event) > 0;
        let kept: Vec<bool> = queue.iter().map(is_picture).collect();
        assert_eq!(kept[..3], [true; 3]);
        assert_eq!(kept.iter().skip(3).position(|kept| *kept), Some(38));
        assert_eq!(queue[3], failed_with(1, ThumbnailErrorKind::Cancelled));
        assert_eq!(queue.len(), 102);
    }
}
