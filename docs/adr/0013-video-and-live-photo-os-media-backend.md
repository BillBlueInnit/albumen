# ADR 0013: Video Playback & Live / Motion Photos via OS Media Frameworks

- **Status:** Accepted. Windows and Linux, experimental on macOS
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
   - macOS uses AVPlayer and AVPlayerItemVideoOutput for local media. A serial AVAssetResourceLoader reads the embedded byte range without extracting a temporary movie. System codec failure stays in the viewer.
   - **Linux (`crates/platform-linux`):** GStreamer's `playbin` with an `appsink` for the pictures. The library is opened when the first video needs it, so Albumen starts without it. The packages recommend the plugins. A file is passed on as `/proc/self/fd/N`, which needs no escaping and keeps its path out of errors.
3. **Live Photo & Motion Photo Unification:**
   - **Apple Live Photo:** Photo and movie have to be in the same folder and carry the same `ContentIdentifier`. Files of the same name come first. A pair without identifiers, which conversion often removes, requires manual confirmation even if the movie is a `.mov` of at most five seconds. The photo stays an image row in `index.db`, and the movie's row points to it and is left out of the timeline, search and duplicates.
   - **Folders outside of the library** follow the same rules when a file is opened from the file manager. Opening either half shows the photo with its movie, and opening the movie plays it. Checking the movies of a very large folder stops after two seconds. The rest are then shown separately.
   - **Showing one half:** the arrow next to the Live button switches between the photo and the movie with playback controls.
   - **Google / Samsung Motion Photo:** Parse XMP `Container:Directory` (`Item:Semantic="MotionPhoto"`) or legacy `GCamera:MicroVideoOffset` to record `(video_byte_offset, video_byte_len)` inside the JPEG. At playback time, wrap that byte slice in a custom COM `IMFByteStream` over the existing file handle, or copy it into memory on Linux — **no temporary `.mp4` extraction on disk**.
4. **Crashes:** the poison journal covers opening a movie until its first picture. Before, a computer that was turned off during playback blocked the movie for good.

## Consequences
- Zero binary size bloat, hardware-decoded video out of the box, no patent liability, and risk isolated to Milestone M4 after core photo features ship.

## Re-evaluation Triggers
- Upgrade from CPU frame readback to GPU zero-copy texture sharing once 4K60 CPU copy overhead exceeds 10 % CPU or when Slint stabilizes cross-API texture import on Windows.
