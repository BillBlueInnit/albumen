//! AVFoundation is main-thread isolated. The media worker never waits on
//! the main queue (shutdown joins it), and can have only one poll in flight.
use dispatch2::DispatchQueue;
use objc2::{AnyThread, MainThreadMarker, rc::Retained, runtime::AnyObject};
use objc2_av_foundation::{AVPlayer, AVPlayerItem, AVPlayerItemStatus, AVPlayerItemVideoOutput};
use objc2_core_media::CMTime;
use objc2_core_video::{kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
mod clip;

mod pixels;

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
#[derive(Debug, Default)]
pub struct Snapshot {
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub playing: bool,
    pub rate_rejected: Option<f64>,
    pub ended: bool,
    pub frame: Option<Frame>,
}
#[derive(Default)]
struct Controls {
    playing: Option<bool>,
    seek: Option<u64>,
    rate: Option<f32>,
    volume: Option<f32>,
    muted: Option<bool>,
    looping: Option<bool>,
}

struct Source {
    path: PathBuf,
    clip: Option<clip::Clip>,
}
impl Source {
    fn open(path: &Path, part: Option<Range<u64>>) -> io::Result<Self> {
        Ok(Self {
            path: path.canonicalize()?,
            clip: part.map(|r| clip::Clip::open(path, r)).transpose()?,
        })
    }
}

thread_local! {static MOVIES:RefCell<HashMap<u64,Movie>>=RefCell::new(HashMap::new());}
fn invalid() -> io::Error {
    io::Error::other("AVFoundation could not present the video")
}

pub struct Player {
    id: u64,
    closed: Arc<AtomicBool>,
    source: Option<Source>,
    pending: Option<Receiver<io::Result<Snapshot>>>,
    controls: Controls,
    position: u64,
    duration: Option<u64>,
}
impl std::fmt::Debug for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
impl Player {
    pub fn open(path: &Path, part: Option<Range<u64>>) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Ok(Self {
            closed: Arc::default(),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            source: Some(Source::open(path, part)?),
            pending: None,
            controls: Controls::default(),
            position: 0,
            duration: None,
        })
    }
    pub fn play(&mut self) -> io::Result<()> {
        self.controls.playing = Some(true);
        Ok(())
    }
    pub fn pause(&mut self) -> io::Result<()> {
        self.controls.playing = Some(false);
        Ok(())
    }
    pub fn seek(&mut self, ms: u64) -> io::Result<()> {
        self.controls.seek = Some(ms);
        Ok(())
    }
    pub fn set_rate(&mut self, rate: f64) -> bool {
        self.controls.rate = Some(rate as f32);
        true
    }

    pub fn set_volume(&mut self, v: f64) -> io::Result<()> {
        if !v.is_finite() {
            return Err(invalid());
        }
        self.controls.volume = Some(v.clamp(0., 1.) as f32);
        Ok(())
    }
    pub fn set_muted(&mut self, b: bool) -> io::Result<()> {
        self.controls.muted = Some(b);
        Ok(())
    }
    pub fn set_looping(&mut self, b: bool) -> io::Result<()> {
        self.controls.looping = Some(b);
        Ok(())
    }

    pub fn poll(&mut self) -> io::Result<Snapshot> {
        let mut current = Snapshot {
            position_ms: self.position,
            duration_ms: self.duration,
            playing: true,
            ..Snapshot::default()
        };
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(snapshot) => {
                    current = snapshot?;
                    self.position = current.position_ms;
                    self.duration = current.duration_ms;
                }
                Err(TryRecvError::Empty) => return Ok(current),
                Err(TryRecvError::Disconnected) => return Err(invalid()),
            }
        }
        let controls = std::mem::take(&mut self.controls);
        let source = self.source.take();
        let id = self.id;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let closed = self.closed.clone();
        DispatchQueue::main().exec_async(move || {
            // Closing can overtake a queued poll. Do not create a stale
            // AVPlayer or restart its audio while waiting for removal.
            if closed.load(Ordering::Acquire) {
                return;
            }
            let result = MOVIES.with_borrow_mut(|movies| {
                if let Some(source) = source {
                    movies.insert(id, Movie::new(source)?);
                }
                if closed.load(Ordering::Acquire) {
                    movies.remove(&id);
                    return Err(invalid());
                }
                movies.get_mut(&id).ok_or_else(invalid)?.poll(controls)
            });
            let _ = tx.send(result);
        });
        Ok(current)
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if self.source.is_some() {
            return;
        }
        let id = self.id;
        DispatchQueue::main().exec_async(move || {
            MOVIES.with_borrow_mut(|movies| {
                movies.remove(&id);
            })
        });
    }
}

struct Movie {
    player: Retained<AVPlayer>,
    item: Retained<AVPlayerItem>,
    output: Retained<AVPlayerItemVideoOutput>,
    _loader: Option<Retained<clip::Loader>>,
    playing: bool,
    rate: f32,
    rate_rejected: Option<f64>,
    looping: bool,
    ended: bool,
    started: Instant,
    received: bool,
    seeking: Option<Instant>,
}
impl Movie {
    fn new(source: Source) -> io::Result<Self> {
        let main = MainThreadMarker::new().ok_or_else(invalid)?;
        let url = NSURL::fileURLWithPath_isDirectory(
            &NSString::from_str(source.path.to_str().ok_or_else(invalid)?),
            false,
        );
        // SAFETY: this framework constant is an immutable CFString.
        let key = NSString::from_str(&unsafe { kCVPixelBufferPixelFormatTypeKey }.to_string());
        let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
        let attrs = NSDictionary::<NSString, AnyObject>::from_slices(&[&*key], &[&*format]);
        // SAFETY: a local file URL and an NSNumber for the BGRA pixel format.
        // Only the main dispatch queue accesses this player and its one output.
        let (item, output, player, loader) = unsafe {
            let (item, loader) = if let Some(part) = source.clip {
                let (asset, loader) = clip::asset(part)?;
                (
                    AVPlayerItem::playerItemWithAsset(&asset, main),
                    Some(loader),
                )
            } else {
                (AVPlayerItem::playerItemWithURL(&url, main), None)
            };
            let output = AVPlayerItemVideoOutput::initWithPixelBufferAttributes(
                AVPlayerItemVideoOutput::alloc(),
                Some(&attrs),
            );
            item.addOutput(&output);
            let player = AVPlayer::playerWithPlayerItem(Some(&item), main);
            if loader.is_some() {
                player.setAutomaticallyWaitsToMinimizeStalling(false);
            }
            (item, output, player, loader)
        };
        Ok(Self {
            player,
            item,
            output,
            _loader: loader,
            playing: false,
            rate: 1.,
            rate_rejected: None,
            looping: false,
            ended: false,
            started: Instant::now(),
            received: false,
            seeking: None,
        })
    }
    fn seek(&mut self, ms: u64) {
        // SAFETY: finite time and nonzero timescale. The player owns the item.
        unsafe {
            self.player.seekToTime_toleranceBefore_toleranceAfter(
                CMTime::new(ms.min(i64::MAX as u64) as i64, 1000),
                CMTime::new(0, 1),
                CMTime::new(0, 1),
            );
        }
        self.seeking = Some(Instant::now());
        self.ended = false;
    }
    fn poll(&mut self, c: Controls) -> io::Result<Snapshot> {
        // SAFETY: invoked on main, all AV objects are retained for the full
        // operation. The optional display timestamp pointer is explicitly null.
        unsafe {
            if self.item.status() == AVPlayerItemStatus::Failed {
                return Err(invalid());
            }
            if let Some(v) = c.volume {
                self.player.setVolume(v);
            }
            if let Some(v) = c.muted {
                self.player.setMuted(v);
            }
            if let Some(v) = c.looping {
                self.looping = v;
            }
            if let Some(ms) = c.seek {
                self.seek(ms);
            }
            if let Some(rate) = c.rate {
                self.rate_rejected = ((rate > 2. && !self.item.canPlayFastForward())
                    || (rate < 1. && !self.item.canPlaySlowForward()))
                .then_some(f64::from(rate));
                self.rate = if self.rate_rejected.is_some() {
                    1.
                } else {
                    rate
                };
                if self.playing && c.playing.is_none() {
                    self.player.setRate(self.rate);
                }
            }
            if let Some(play) = c.playing {
                self.playing = play;
                if play {
                    if self.ended {
                        self.seek(0);
                    }
                    self.player.setRate(self.rate);
                } else {
                    self.player.pause();
                }
            }
            let time = self.item.currentTime();
            let position_ms = (time.seconds() * 1000.) as u64;
            let duration = self.item.duration().seconds();
            let duration_ms =
                (duration.is_finite() && duration > 0.).then_some((duration * 1000.) as u64);
            let mut frame = None;
            if self.output.hasNewPixelBufferForItemTime(time)
                && let Some(buffer) = self
                    .output
                    .copyPixelBufferForItemTime_itemTimeForDisplay(time, std::ptr::null_mut())
            {
                frame = Some(pixels::read(&buffer)?);
                self.received = true;
            }
            if !self.received && self.started.elapsed() > Duration::from_secs(12) {
                return Err(invalid());
            }
            if self
                .seeking
                .is_some_and(|t| t.elapsed() > Duration::from_millis(300))
            {
                self.seeking = None;
            }
            if self.playing
                && self.seeking.is_none()
                && duration_ms.is_some_and(|d| position_ms.saturating_add(15) >= d)
                && self.player.rate() == 0.
            {
                if !self.received {
                    return Err(invalid());
                }
                if self.looping {
                    self.seek(0);
                    self.player.setRate(self.rate);
                } else {
                    self.playing = false;
                    self.ended = true;
                }
            }
            Ok(Snapshot {
                position_ms,
                duration_ms,
                playing: self.playing,
                rate_rejected: self.rate_rejected,
                ended: self.ended,
                frame,
            })
        }
    }
}
impl Drop for Movie {
    fn drop(&mut self) {
        // SAFETY: exactly one paired removal on the same queue, before
        // releasing the retained objects and the embedded clip reader.
        unsafe {
            self.player.setMuted(true);
            self.player.pause();
            self.item.removeOutput(&self.output);
            self.player.replaceCurrentItemWithPlayerItem(None);
        }
    }
}

/// Run the system event loop for standalone playback tools without a UI
/// framework. AVFoundation dispatches all player operations to this queue.
pub fn run_main_loop() {
    let main = MainThreadMarker::new().expect("start playback loop on the main thread");
    objc2_app_kit::NSApplication::sharedApplication(main).run();
}
