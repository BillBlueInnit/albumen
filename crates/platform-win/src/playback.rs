//! Windows Media Foundation frame-server playback on one dedicated MTA thread.
//! The OS owns decoding, audio output and the presentation clock. The worker
//! polls for new frames and receives only owned RGBA data and scalar values.
mod stream;
mod surface;

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{BSTR, Interface, implement};

use crate::video::Runtime;
use crate::wic::ComGuard;
use surface::Graphics;

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub struct Snapshot {
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub playing: bool,
    pub rate_rejected: Option<f64>,
    pub ended: bool,
    pub frame: Option<Frame>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlaybackError {
    #[error("video file unavailable")]
    File,
    #[error("media playback unavailable")]
    Unavailable,
    #[error("video decoding failed")]
    Decode,
    #[error("video operation failed ({0:#010x})")]
    Operation(u32),
}

impl From<windows::core::Error> for PlaybackError {
    fn from(error: windows::core::Error) -> Self {
        Self::Operation(error.code().0 as u32)
    }
}

type Result<T> = std::result::Result<T, PlaybackError>;

// The engine owns this COM callback. Never call back into MF from a work
// queue thread or keep the player alive through an engine/callback cycle.
#[implement(IMFMediaEngineNotify)]
struct Notify(Arc<AtomicBool>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _: usize, _: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            self.0.store(true, Ordering::Release);
        }
        Ok(())
    }
}

/// Thread-affine playback session. Fields drop in declaration order so all
/// COM references are released before MFShutdown and then CoUninitialize.
pub struct Player {
    engine: IMFMediaEngine,
    graphics: Graphics,
    failed: Arc<AtomicBool>,
    playing: bool,
    opening: Option<Instant>,
    pending_seek: Option<u64>,
    runtime: Runtime,
    _com: ComGuard,
}

impl std::fmt::Debug for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player")
            .field("playing", &self.playing)
            .finish_non_exhaustive()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: The player is still on the initializing MTA thread, holds
        // its own engine reference, and calls Shutdown exactly once.
        unsafe {
            // Silence first, even if driver or stream teardown is slow.
            let _ = self.engine.SetMuted(true);
            let _ = self.engine.Pause();
            let _ = self.engine.Shutdown();
        }
    }
}

impl Player {
    /// Begin loading an absolute, locally resident movie. Call play immediately
    /// to start playback. Errors from asynchronous decoding surface at poll.
    ///
    /// With `part`, the movie is these bytes of the file, as in a Motion Photo.
    pub fn open(path: &Path, part: Option<Range<u64>>) -> Result<Self> {
        if !path.is_absolute() {
            return Err(PlaybackError::File);
        }
        let file =
            crate::fs::open_local_readonly_no_recall(path).map_err(|_| PlaybackError::File)?;
        let com = ComGuard::new_mta().map_err(|_| PlaybackError::Unavailable)?;
        if com.changed_mode() {
            return Err(PlaybackError::Unavailable);
        }
        let runtime = Runtime::start().ok_or(PlaybackError::Unavailable)?;
        let attrs = runtime.attributes(3).ok_or(PlaybackError::Unavailable)?;
        let (manager, token) = runtime.device_manager().ok_or(PlaybackError::Unavailable)?;
        let graphics = Graphics::new(&attrs, &manager, token)?;
        let failed = Arc::new(AtomicBool::new(false));
        let callback: IMFMediaEngineNotify = Notify(failed.clone()).into();
        // SAFETY: MTA and Media Foundation are live, attributes and callback
        // remain valid during creation, and the engine retains its own references.
        let engine = unsafe {
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &callback)?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            factory.CreateInstance(0, &attrs)?
        };
        drop(attrs);
        drop(manager);
        drop(callback);
        let player = Self {
            engine,
            graphics,
            failed,
            playing: false,
            opening: Some(Instant::now()),
            pending_seek: None,
            runtime,
            _com: com,
        };
        let is_part = part.is_some();
        let stream = stream::from_file(file, part).map_err(|_| PlaybackError::File)?;
        let bytes = player
            .runtime
            .byte_stream(&stream)
            .ok_or(PlaybackError::Unavailable)?;
        let extended: IMFMediaEngineEx = player.engine.cast()?;
        let source = match path.extension().and_then(|ext| ext.to_str()) {
            _ if is_part => "video.mp4",
            Some(ext) if ext.eq_ignore_ascii_case("mov") => "video.mov",
            Some(ext) if ext.eq_ignore_ascii_case("m4v") => "video.m4v",
            _ => "video.mp4",
        };
        // SAFETY: The checked stream stays live through the call and the engine
        // retains it. This synthetic name hints at the container without
        // exposing a personal path or passing a user-supplied URL.
        unsafe {
            player
                .engine
                .SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)?;
            extended.SetSourceFromByteStream(&bytes, &BSTR::from(source))?;
        }
        Ok(player)
    }

    pub fn play(&mut self) -> Result<()> {
        // SAFETY: All control calls run on the owning thread before Shutdown.
        unsafe {
            if self.engine.IsEnded().as_bool() && !self.engine.IsSeeking().as_bool() {
                self.engine.SetCurrentTime(0.)?;
            }
            self.engine.Play()?;
        }
        // Time spent paused before the first frame is not decoding time.
        if !self.playing && self.opening.is_some() {
            self.opening = Some(Instant::now());
        }
        self.playing = true;
        Ok(())
    }

    pub fn pause(&mut self) -> Result<()> {
        // SAFETY: The engine and its MTA remain live for the synchronous call.
        unsafe { self.engine.Pause()? };
        self.playing = false;
        Ok(())
    }

    pub fn seek(&mut self, ms: u64) -> Result<()> {
        self.pending_seek = Some(ms);
        self.seek_if_ready()
    }

    fn seek_if_ready(&mut self) -> Result<()> {
        let Some(ms) = self.pending_seek else {
            return Ok(());
        };
        // SAFETY: The engine is live and the argument is a finite nonnegative time.
        unsafe {
            if let Some(duration) = milliseconds(self.engine.GetDuration()) {
                self.engine
                    .SetCurrentTime(ms.min(duration) as f64 / 1000.)?;
                self.pending_seek = None;
            }
        }
        Ok(())
    }

    pub fn set_rate(&mut self, rate: f64) -> bool {
        // SAFETY: the worker owns the live media engine and its MTA.
        unsafe {
            if self.engine.SetPlaybackRate(rate).is_err() {
                return false;
            }
            let _ = self.engine.SetDefaultPlaybackRate(rate);
            // The clock can report the old rate for a moment after the change.
            for _ in 0..8 {
                if (self.engine.GetPlaybackRate() - rate).abs() < 0.05 {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            // Some engines apply the rate without echoing it at once.
            self.engine.SetPlaybackRate(rate).is_ok()
        }
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<()> {
        let volume = if volume.is_finite() {
            volume.clamp(0., 1.)
        } else {
            0.
        };
        // SAFETY: The engine is live and volume is in the supported range.
        unsafe { self.engine.SetVolume(volume)? };
        Ok(())
    }

    pub fn set_muted(&mut self, muted: bool) -> Result<()> {
        // SAFETY: The engine and its MTA remain live for the synchronous call.
        unsafe { self.engine.SetMuted(muted)? };
        Ok(())
    }

    pub fn set_looping(&mut self, looping: bool) -> Result<()> {
        // SAFETY: The engine and its MTA remain live for the synchronous call.
        unsafe { self.engine.SetLoop(looping)? };
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Snapshot> {
        if self.failed.load(Ordering::Acquire) {
            return Err(PlaybackError::Decode);
        }
        self.seek_if_ready()?;
        // SAFETY: The engine and its MTA remain live, and these accessors
        // return scalar values. Do not tick until there is a video stream.
        unsafe {
            let ready = self.engine.GetReadyState();
            let frame = if ready >= MF_MEDIA_ENGINE_READY_HAVE_CURRENT_DATA.0 as u16 {
                if !self.engine.HasVideo().as_bool() {
                    return Err(PlaybackError::Decode);
                }
                self.graphics.next_frame(&self.engine)?
            } else {
                None
            };
            let ended = self.engine.IsEnded().as_bool() && !self.engine.IsSeeking().as_bool();
            if frame.is_some() {
                self.opening = None;
            } else if let Some(start) = self.opening
                && (ended || (self.playing && start.elapsed() > Duration::from_secs(15)))
            {
                return Err(PlaybackError::Decode);
            }
            if ended {
                self.playing = false;
            }
            Ok(Snapshot {
                position_ms: milliseconds(self.engine.GetCurrentTime()).unwrap_or_default(),
                duration_ms: milliseconds(self.engine.GetDuration()),
                playing: self.playing,
                rate_rejected: None,
                ended,
                frame,
            })
        }
    }
}

fn milliseconds(seconds: f64) -> Option<u64> {
    (seconds.is_finite() && seconds > 0.).then(|| (seconds * 1000.).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_durations_do_not_enable_seek() {
        for value in [0., -1., f64::NAN, f64::INFINITY] {
            assert_eq!(milliseconds(value), None);
        }
        assert_eq!(milliseconds(1.2346), Some(1235));
    }

    #[test]
    fn rejects_urls_and_relative_paths() {
        for path in [
            "https://example.invalid/movie.mp4",
            "movie.mp4",
            "C:clip.mov",
        ] {
            assert!(matches!(
                Player::open(Path::new(path), None),
                Err(PlaybackError::File)
            ));
        }
    }

    fn wait_until(player: &mut Player, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let start = Instant::now();
        loop {
            let snapshot = player.poll().expect("playback poll");
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out at {}ms, duration {:?}, playing {}, ended {}",
                snapshot.position_ms,
                snapshot.duration_ms,
                snapshot.playing,
                snapshot.ended
            );
            std::thread::sleep(Duration::from_millis(12));
        }
    }

    #[test]
    #[ignore = "requires a local 320x180 two-second H.264 MP4 fixture"]
    fn local_video_fixture_playback() {
        let path = std::env::var_os("ALBUMEN_VIDEO_FIXTURE").expect("set ALBUMEN_VIDEO_FIXTURE");
        let mut player = Player::open(Path::new(&path), None).expect("open");
        player.set_muted(true).expect("mute");
        player.set_volume(0.5).expect("volume");
        player.set_looping(false).expect("disable loop");
        player.play().expect("start");
        let first = wait_until(&mut player, |s| s.frame.is_some());
        assert!(first.playing);
        assert_eq!(first.duration_ms, Some(2000));
        // SAFETY: Query the live engine on the same MTA thread that opened it.
        unsafe {
            assert!(player.engine.GetMuted().as_bool());
            assert!((player.engine.GetVolume() - 0.5).abs() < 1e-6);
        }
        let frame = first.frame.expect("frame");
        assert_eq!((frame.width, frame.height), (320, 180));
        assert_eq!(frame.rgba.len(), 320 * 180 * 4);
        assert!(frame.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        player.pause().expect("pause");
        player.seek(1000).expect("seek");
        let paused = wait_until(&mut player, |s| {
            s.frame.is_some() && s.position_ms.abs_diff(1000) < 100
        });
        assert!(!paused.playing);
        player.play().expect("resume");
        let ended = wait_until(&mut player, |s| s.ended);
        assert!(!ended.playing);
        player.set_looping(true).expect("enable loop");
        player.play().expect("replay");
        wait_until(&mut player, |s| {
            s.playing && s.frame.is_some() && s.position_ms < 1000
        });
        wait_until(&mut player, |s| s.position_ms > 1500);
        wait_until(&mut player, |s| {
            s.playing && s.frame.is_some() && s.position_ms < 1000
        });
    }
}
