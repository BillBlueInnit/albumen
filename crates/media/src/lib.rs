//! Video and Live/Motion Photos (ADR 0013). Milestone M4.
//!
//! `VideoBackend` trait; backends per platform:
//! * Windows: Media Foundation `IMFMediaEngine` — demux, hardware decode,
//!   audio output and A/V sync are done by the OS. Each frame is copied with
//!   `TransferVideoFrame` into a D3D11 texture. v1 reads it back to CPU and
//!   hands an RGBA buffer to Slint; GPU interop (e.g. `WGL_NV_DX_interop2`
//!   with the FemtoVG/OpenGL renderer) is a later optimization.
//! * macOS: AVFoundation. Linux: GStreamer. (Later phases.)
//!
//! Live/Motion Photos are detected at index time:
//! * Apple Live Photo: HEIC + MOV pair sharing a `ContentIdentifier`.
//! * Google/Samsung Motion Photo: MP4 appended to the JPEG, located through
//!   the XMP `Container` directory (or legacy `MicroVideoOffset`).
//!
//! For playback the byte range is wrapped as an `IMFByteStream`.
//! No bundled FFmpeg/libmpv (size, HEVC/AAC patents, C build).
#![forbid(unsafe_code)]

use albumen_model as _;
#[cfg(any(windows, test))]
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

mod playback;
pub use playback::{PlaybackError, VideoBackend, VideoFrame, VideoSnapshot, open_video};

/// Metadata survives a missing video decoder. The poster is optional RGB32 converted to RGBA.
#[derive(Debug)]
pub struct VideoProbe {
    pub width: u32,
    pub height: u32,
    pub duration_ms: Option<u64>,
    pub created_ms: Option<i64>,
    pub codec: String,
    pub poster: Option<Vec<u8>>,
}

/// Call only on an indexing worker under the poison journal guard.
#[cfg(windows)]
pub fn probe_video(path: &Path) -> Option<VideoProbe> {
    let info = albumen_platform_win::video::probe(path)?;
    let created_ms = albumen_platform_win::fs::open_local_readonly_no_recall(path)
        .ok()
        .and_then(|mut f| creation_time(&mut f));
    Some(VideoProbe {
        width: info.width,
        height: info.height,
        duration_ms: info.duration_ms,
        created_ms,
        codec: info.codec,
        poster: info.poster,
    })
}
#[cfg(not(windows))]
pub fn probe_video(_: &Path) -> Option<VideoProbe> {
    None
}

// Only inspect moov/mvhd. Skip mdat by seeking, and never trust a child box
// to extend beyond its parent. ISO BMFF timestamps count from 1904-01-01 UTC.
#[cfg(any(windows, test))]
fn creation_time(file: &mut (impl Read + Seek)) -> Option<i64> {
    let mut end = file.seek(SeekFrom::End(0)).ok()?;
    let mut pos = 0u64;
    let mut in_movie = false;
    for _ in 0..1024 {
        if end.checked_sub(pos)? < 8 {
            return None;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0; 8];
        file.read_exact(&mut header).ok()?;
        let mut payload = pos.checked_add(8)?;
        let next = match u32::from_be_bytes(header[..4].try_into().ok()?) {
            0 => end,
            1 => {
                payload = payload.checked_add(8)?;
                if payload > end {
                    return None;
                }
                let mut size = [0; 8];
                file.read_exact(&mut size).ok()?;
                pos.checked_add(u64::from_be_bytes(size))?
            }
            n => pos.checked_add(u64::from(n))?,
        };
        if next > end || next < payload {
            return None;
        }
        match (&header[4..], in_movie) {
            (b"moov", false) => {
                in_movie = true;
                pos = payload;
                end = next;
            }
            (b"mvhd", true) => {
                if next - payload < 8 {
                    return None;
                }
                let mut data = [0; 8];
                file.read_exact(&mut data).ok()?;
                let seconds = match data[0] {
                    0 => u64::from(u32::from_be_bytes(data[4..].try_into().ok()?)),
                    1 if next - payload >= 12 => {
                        data.copy_within(4.., 0);
                        file.read_exact(&mut data[4..]).ok()?;
                        u64::from_be_bytes(data)
                    }
                    _ => return None,
                };
                if seconds == 0 {
                    return None;
                }
                let ms = (i64::try_from(seconds).ok()? - 2_082_844_800).checked_mul(1000)?;
                return (ms < 253_402_300_800_000).then_some(ms);
            }
            _ => pos = next,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn movie_time_versions_and_parent_bounds() {
        for version in [0u8, 1] {
            let mut data = b"\0\0\0\x08mdat\0\0\0\x1cmoov\0\0\0\x14mvhd".to_vec();
            data.extend([version, 0, 0, 0]);
            let seconds = 2_082_844_801u64;
            data.extend(if version == 1 { seconds } else { seconds << 32 }.to_be_bytes());
            assert_eq!(creation_time(&mut Cursor::new(&data)), Some(1000));
            data[11] = 23;
            assert_eq!(creation_time(&mut Cursor::new(&data)), None);
        }
    }
}
