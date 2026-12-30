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

use std::path::Path;

mod live;
mod playback;
pub use live::{embedded_clip, movie_identifier};
pub use playback::{
    PLAYBACK_SUPPORTED, PlaybackError, VideoBackend, VideoFrame, VideoSnapshot, open_video,
};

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

// ISO BMFF timestamps count from 1904-01-01 UTC.
#[cfg(any(windows, test))]
fn creation_time(file: &mut (impl std::io::Read + std::io::Seek)) -> Option<i64> {
    let end = live::length(file)?;
    let movie = live::find(file, 0..end, b"moov")?;
    let header = live::find(file, movie, b"mvhd")?;
    let data: [u8; 12] = live::read(file, &header).or_else(|| {
        let short: [u8; 8] = live::read(file, &header)?;
        let mut data = [0; 12];
        data[..8].copy_from_slice(&short);
        (data[0] == 0).then_some(data)
    })?;
    let seconds = match data[0] {
        0 => u64::from(u32::from_be_bytes(data[4..8].try_into().ok()?)),
        1 => u64::from_be_bytes(data[4..].try_into().ok()?),
        _ => return None,
    };
    if seconds == 0 {
        return None;
    }
    let ms = (i64::try_from(seconds).ok()? - 2_082_844_800).checked_mul(1000)?;
    (ms < 253_402_300_800_000).then_some(ms)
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
