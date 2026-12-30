//! Video and Live/Motion Photos (ADR 0013). Milestone M4.
//!
//! `VideoBackend` trait; backends per platform:
//! * Windows: Media Foundation `IMFMediaEngine` — demux, hardware decode,
//!   audio output and A/V sync are done by the OS. Each frame is copied with
//!   `TransferVideoFrame` into a D3D11 texture. v1 reads it back to CPU and
//!   hands an RGBA buffer to Slint; GPU interop (e.g. `WGL_NV_DX_interop2`
//!   with the FemtoVG/OpenGL renderer) is a later optimization.
//! * Linux: GStreamer's `playbin`, loaded at run time, with an `appsink` for the pictures.
//! * macOS: AVPlayer audio and timing with AVPlayerItemVideoOutput for frames.
//!
//! Live/Motion Photos are detected at index time:
//! * Apple Live Photo: HEIC + MOV pair sharing a `ContentIdentifier`.
//! * Google/Samsung Motion Photo: MP4 appended to the JPEG, located through
//!   the XMP `Container` directory (or legacy `MicroVideoOffset`).
//!
//! For playback the byte range is wrapped as an `IMFByteStream`, or copied into memory on
//! Linux.
//! No bundled FFmpeg/libmpv (size, HEVC/AAC patents, C build).
#![forbid(unsafe_code)]

use std::path::Path;

mod live;
mod playback;
pub use live::{embedded_clip, movie_identifier, movie_length_ms};
pub use playback::{
    PlaybackError, VideoBackend, VideoFrame, VideoSnapshot, open_video, playback_supported,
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

/// Call only on an indexing worker under the poison journal guard.
#[cfg(target_os = "linux")]
pub fn probe_video(path: &Path) -> Option<VideoProbe> {
    let poster = albumen_platform_linux::playback::poster(path).ok()?;
    let mut file = std::fs::File::open(path).ok()?;
    Some(VideoProbe {
        width: poster.frame.width,
        height: poster.frame.height,
        duration_ms: poster.duration_ms,
        created_ms: creation_time(&mut file),
        codec: live::codec(&mut file).unwrap_or_else(|| "unknown".into()),
        poster: Some(poster.frame.rgba),
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn probe_video(_: &Path) -> Option<VideoProbe> {
    None
}

// ISO BMFF timestamps count from 1904-01-01 UTC.
#[cfg(any(windows, target_os = "linux", test))]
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

    #[test]
    fn the_length_is_read_from_both_kinds_of_headers() {
        let movie = |header: &[u8]| {
            let size = |body: usize| u32::try_from(body + 8).unwrap().to_be_bytes();
            let header = [&size(header.len()), b"mvhd", header].concat();
            [&size(header.len()), &b"moov"[..], &header].concat()
        };
        let units = 600u32.to_be_bytes();
        let short = [&[0; 12][..], &units, &1500u32.to_be_bytes(), &[0; 80]].concat();
        let long = [&[1][..], &[0; 19], &units, &1500u64.to_be_bytes(), &[0; 80]].concat();
        for header in [&short, &long] {
            let length = movie_length_ms(&mut Cursor::new(movie(header)));
            assert_eq!(length, Some(2500));
            assert_eq!(
                movie_length_ms(&mut Cursor::new(movie(&header[..14]))),
                None
            );
        }
        assert_eq!(movie_length_ms(&mut Cursor::new(movie(&[0; 30]))), None);
    }

    #[test]
    fn the_codec_is_the_one_of_the_pictures() {
        let atom = |kind: &[u8; 4], body: &[u8]| {
            let mut atom = u32::try_from(body.len() + 8)
                .unwrap()
                .to_be_bytes()
                .to_vec();
            atom.extend(kind);
            atom.extend(body);
            atom
        };
        let track = |header: &[u8; 4], codec: &[u8; 4]| {
            let entry = [&[0, 0, 0, 0, 0, 0, 0, 1], &atom(codec, &[0; 30])[..]].concat();
            let table = atom(b"stbl", &atom(b"stsd", &entry));
            let info = atom(b"minf", &[atom(header, &[0; 8]), table].concat());
            atom(b"trak", &atom(b"mdia", &info))
        };
        let tracks = [track(b"smhd", b"mp4a"), track(b"vmhd", b"hvc1")].concat();
        let movie = [atom(b"ftyp", b"qt  "), atom(b"moov", &tracks)].concat();
        let codec = |movie: &[u8]| live::codec(&mut Cursor::new(movie));
        assert_eq!(codec(&movie).as_deref(), Some("hvc1"));
        assert_eq!(codec(&movie[..movie.len() - 60]), None);
        assert_eq!(codec(&atom(b"moov", &track(b"smhd", b"mp4a"))), None);
    }
}
