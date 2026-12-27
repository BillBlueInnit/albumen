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
#[cfg(windows)]
use albumen_platform_win as _;
