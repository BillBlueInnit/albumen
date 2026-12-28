# ADR 0013: Video Playback & Live / Motion Photos via OS Media Frameworks

- **Status:** Accepted (Scheduled for Milestone M4)
- **Date:** 2026-12-27

## Context & Pitfalls
Modern phone libraries mix photos, short videos, Apple Live Photos (`.heic` + `.mov`), and Android Motion Photos (`.jpg` with appended `.mp4`).
- Bundling `FFmpeg` or `libmpv` balloons the portable `.zip` by 30–60 MB, introduces C/C++ build complexity, and creates HEVC/H.264/AAC patent exposure (ADR 0003).
- Writing custom demuxing, hardware video decoding, audio output, and A/V clock synchronization from scratch is a multi-month trap.

## Decision
1. Abstract playback behind a platform-neutral `VideoBackend` trait in `crates/media` (play, pause, seek, set volume/mute, frame callback, duration/position events).
2. **Windows Backend (`crates/platform-win`):** Use **Media Foundation `IMFMediaEngine`** in frame-server mode with DXGI device manager enabled:
   - The OS handles MP4/MOV demuxing, hardware H.264/HEVC/AV1 decode, WASAPI audio output, and A/V sync automatically.
   - On `OnVideoStreamTick`, call `TransferVideoFrame` onto a staging/render D3D11 texture.
   - **v1 (`v0.4`):** Map staging texture to CPU RGBA and push to `slint::Image` (easily handles 1080p60/4K preview sizes with zero OpenGL driver fragility).
   - **Later optimization (`v1.2`):** Zero-copy GPU sharing (`WGL_NV_DX_interop2` into FemtoVG's OpenGL texture, or Slint's `wgpu` texture import once stable).
   - Future macOS: `AVFoundation` (`AVPlayer` + `AVPlayerItemVideoOutput`). Future Linux: `GStreamer` (`playbin3` + `appsink`).
3. **Live Photo & Motion Photo Unification:**
   - **Apple Live Photo:** At index time, pair `<stem>.heic`/`jpg` and `<stem>.mov` (or matching Apple `ContentIdentifier` metadata) into a single `MediaKind::LivePhoto` item with a secondary attachment row in `index.db`.
   - **Google / Samsung Motion Photo:** Parse XMP `Container:Directory` (`Item:Semantic="MotionPhoto"`) or legacy `GCamera:MicroVideoOffset` to record `(video_byte_offset, video_byte_len)` inside the JPEG. At playback time, wrap that byte slice in a custom COM `IMFByteStream` over the existing file handle — **no temporary `.mp4` extraction on disk**.

## Consequences
- Zero binary size bloat, hardware-decoded video out of the box, no patent liability, and risk isolated to Milestone M4 after core photo features ship.

## Re-evaluation Triggers
- Upgrade from CPU frame readback to GPU zero-copy texture sharing once 4K60 CPU copy overhead exceeds 10 % CPU or when Slint stabilizes cross-API texture import on Windows.
