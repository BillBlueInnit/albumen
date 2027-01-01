//! Thread-affine OS playback. Keep the engine and all native surfaces on the caller's worker.
#![forbid(unsafe_code)]

use std::path::Path;

use albumen_model::ByteRange;

/// Whether this system can play movies at all. Single formats may still be missing.
pub fn playback_supported() -> bool {
    #[cfg(target_os = "linux")]
    return albumen_platform_linux::playback::is_available();
    #[cfg(not(target_os = "linux"))]
    cfg!(any(windows, target_os = "macos"))
}

/// Deliberately opaque. Native errors can include the user's path.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackError;

#[derive(Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct VideoSnapshot {
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub playing: bool,
    /// A requested speed was unavailable. Normal playback can continue.
    pub rate_rejected: Option<f64>,
    pub ended: bool,
    /// None means the last displayed frame remains current.
    pub frame: Option<VideoFrame>,
}

pub trait VideoBackend {
    /// Start or resume playback. Replay from the beginning after end of stream.
    fn play(&mut self) -> Result<(), PlaybackError>;
    fn pause(&mut self) -> Result<(), PlaybackError>;
    fn seek(&mut self, ms: u64) -> Result<(), PlaybackError>;
    fn set_rate(&mut self, rate: f64) -> bool;
    fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError>;
    fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError>;
    fn set_looping(&mut self, looping: bool) -> Result<(), PlaybackError>;
    fn poll(&mut self) -> Result<VideoSnapshot, PlaybackError>;
}

#[cfg(target_os = "linux")]
use albumen_platform_linux::playback::Player;
#[cfg(target_os = "macos")]
use albumen_platform_mac::playback::Player;
#[cfg(windows)]
use albumen_platform_win::playback::Player;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn clip_range(part: ByteRange) -> Result<std::ops::Range<u64>, PlaybackError> {
    if part.len == 0 {
        return Err(PlaybackError);
    }
    Ok(part.offset..part.offset.checked_add(part.len).ok_or(PlaybackError)?)
}

/// Opens a movie, or the one stored in `part` of a photo.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn open_video(
    path: &Path,
    part: Option<ByteRange>,
) -> Result<Box<dyn VideoBackend>, PlaybackError> {
    let part = part.map(clip_range).transpose()?;
    let player = Player::open(path, part).map_err(|_| PlaybackError)?;
    Ok(Box::new(player))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn open_video(_: &Path, _: Option<ByteRange>) -> Result<Box<dyn VideoBackend>, PlaybackError> {
    Err(PlaybackError)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl VideoBackend for Player {
    fn play(&mut self) -> Result<(), PlaybackError> {
        Player::play(self).map_err(|_| PlaybackError)
    }
    fn pause(&mut self) -> Result<(), PlaybackError> {
        Player::pause(self).map_err(|_| PlaybackError)
    }
    fn seek(&mut self, ms: u64) -> Result<(), PlaybackError> {
        Player::seek(self, ms).map_err(|_| PlaybackError)
    }
    fn set_rate(&mut self, rate: f64) -> bool {
        (0.5..=3.).contains(&rate) && Player::set_rate(self, rate)
    }
    fn set_volume(&mut self, volume: f64) -> Result<(), PlaybackError> {
        Player::set_volume(self, volume).map_err(|_| PlaybackError)
    }
    fn set_muted(&mut self, muted: bool) -> Result<(), PlaybackError> {
        Player::set_muted(self, muted).map_err(|_| PlaybackError)
    }
    fn set_looping(&mut self, looping: bool) -> Result<(), PlaybackError> {
        Player::set_looping(self, looping).map_err(|_| PlaybackError)
    }
    fn poll(&mut self) -> Result<VideoSnapshot, PlaybackError> {
        let state = Player::poll(self).map_err(|_| PlaybackError)?;
        Ok(VideoSnapshot {
            position_ms: state.position_ms,
            duration_ms: state.duration_ms,
            playing: state.playing,
            rate_rejected: state.rate_rejected,
            ended: state.ended,
            frame: state.frame.map(|f| VideoFrame {
                width: f.width,
                height: f.height,
                rgba: f.rgba,
            }),
        })
    }
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn invalid_clip_ranges_are_refused_before_backend_startup() {
        for (offset, len) in [(0, 0), (u64::MAX, 1), (u64::MAX - 100, 200)] {
            assert!(clip_range(ByteRange { offset, len }).is_err());
        }
    }
}
