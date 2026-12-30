# Albumen — Milestone Roadmap

## Current development handoff

M1–M3 have landed on the main branch. The normal Windows launch indexes configured folders. The synthetic timeline remains available through `--items`, `--smoke-test` and `--bench-grid`. See the [build instructions](../README.md) and [release checklist](RELEASE.md).

M4 supports MP4, MOV and M4V discovery, Media Foundation indexing, cached video posters and local playback on Windows. Apple pairing and embedded motion clips are pending. Use a disposable portable directory with `portable.txt`, a `data/config.toml` listing test folders, and `albumen.exe --smoke-library` for local integration tests. Keep test assets and personal paths outside Git.

The milestone lists below describe planned scope. Check the source and tests before treating an unchecked item as missing.

### Linux

The library, viewer (including HEIF and AVIF through the system's `libheif`), albums, search and metadata editing run on Linux. [ADR 0024](adr/0024-linux-desktop-backend.md) lists the decisions and what is missing. Live folder watching uses inotify. Video through GStreamer and an Arch package are pending. Test on real GNOME and KDE sessions, because so far only Xvfb and headless Weston were used.

### Resume M4

- Next implement Live Photo pairing and Motion Photo detection in [the media crate](../crates/media/src/lib.rs) following [ADR 0013](adr/0013-video-and-live-photo-os-media-backend.md). The [playback worker](../crates/core-api/src/playback.rs) opens one local movie at a time. Extend the [read-only stream](../crates/platform-win/src/playback/stream.rs) with checked byte ranges for embedded clips.
- [The indexing worker](../crates/core-api/src/engine.rs) protects video probing with the poison journal. [The timeline](../crates/core-api/src/grid/snapshot.rs) reads durations and cached thumbnails. Version 3 of the rebuildable index adds video fields. Keep the precious library database independent.
- For a new machine, install the pinned Rust toolchain and MSVC build tools, run the checks in [CONTRIBUTING.md](../CONTRIBUTING.md), then add a disposable folder through Settings. Run the optional local video fixture test in [RELEASE.md](RELEASE.md).

> Estimated for a solo developer at **10–20 hours/week** (~8–10 months to `v1.0.0`).
> Rule: **every milestone ships a usable, releasable artifact.** Never go months without a working build.

---

## Milestone Overview

```mermaid
flowchart LR
    M0["M0: Skeleton & 100k Grid Spike<br/>(3–4 wks) — GO / NO-GO GATE"]
    M1["M1 / v0.1: Fast Viewer & Timeline<br/>(6–8 wks)"]
    M2["M2 / v0.2: EXIF Write, Time & Albums<br/>(6–8 wks)"]
    M3["M3 / v0.3: Search & Dedupe<br/>(4–6 wks)"]
    M4["M4 / v0.4: Video & Live/Motion Photo<br/>(6–8 wks)"]
    V1["v1.0: Hardening & Polish<br/>(3–4 wks)"]
    V1X["v1.x+: NTFS MFT Service, macOS, Linux"]

    M0 --> M1 --> M2 --> M3 --> M4 --> V1 --> V1X
```

---

## M0 — Workspace Skeleton, Headless Core Spike & 100k Slint Grid Gate (3–4 weeks)

**Goal:** Prove the two highest-risk bets (*Slint + FemtoVG virtualized 2D photo grid at 100k scale* and *pure-Rust + WIC scan/thumb pipeline*) before investing in full UI polish.

### Deliverables
- [x] Workspace layout, `rust-toolchain.toml`, `.cargo/config.toml` (`rust-lld`), `clippy.toml`, `deny.toml`, `xtask lint`, CI workflow (`windows-latest` x64 + `windows-11-arm` arm64).
- [ ] **Gate 1 — Slint 100k Virtualized Grid Prototype (`crates/app`):** *(Prototype & `--bench-grid` harness implemented; review hardening, live CI & final sign-off pending.)*
  - `slint` `1.19.1` (`renderer-femtovg` + `renderer-software` fallback, opt-in `live-preview` feature).
  - Custom virtualized 2D thumbnail grid component (variable column count on resize + sticky Year/Month/Day section headers + scrubbable scrollbar + keyboard navigation + AccessKit `accessible-role` / `accessible-label`).
  - 100,000 synthetic items with async placeholder -> `slint::Image` uploads and cancellation on scroll.
  - **Pass criteria:** Steady **60 fps** during rapid scroll and scrollbar scrubbing; working set **< 200 MB**; **0 % CPU** 2 seconds after input stops; incremental code edit + link **< 5 s**.
  - **Kill switch:** If Slint + FemtoVG cannot meet the 60 fps / memory gate after proper virtualization, stop and re-evaluate UI layer (`crates/app` only; `core-api` and below remain untouched — candidates: GPUI, where BoxPilot patterns already exist, or WinUI 3 native shell).
- [ ] **Gate 2 — Headless Core CLI / Example (`crates/core-api`):** *(Prototype, `gate2_cli`, and `crates/metadata` 102-tag foundation implemented; review hardening, live CI & final sign-off pending.)*
  - `albumen-db`: `library.db` + `index.db` WAL bootstrap, `PRAGMA user_version` migrations, backup-before-migrate, schema downgrade guard.
  - `albumen-scan`: Windows `FindFirstFileExW` parallel walk, directory-mtime pruning, volume GUID/serial tracking, OneDrive/cloud placeholder detection (`RECALL_ON_DATA_ACCESS` / `RECALL_ON_OPEN` / `OFFLINE`).
  - `albumen-decode` + `albumen-thumb`: `zune-jpeg`, `png`, `image-webp`, `gif`, plus `platform-win` WIC decoder for HEIF/AVIF; `moxcms` ICC -> sRGB; `mozjpeg-rs` encoding; 256 MB pack writer/reader; `jobs` 3-lane scheduler + `poison.journal`.
  - `albumen-metadata` foundation: 102-tag catalog, validators, and `MetadataHooks` contract (Option A **`albumen-metadata-ffi`** C ABI + header-only C++ RAII wrapper planned).
- [x] Release workflow (`.github/workflows/release.yml`) modeled on BoxPilot (`v*` tag -> packages of the CI run for that commit -> GitHub Release, see [RELEASE.md](RELEASE.md)) and `git-cliff` config (`.github/cliff.toml`). *(Files added; live tag run verification pending.)*

---

## M1 (`v0.1.0`) — Browsing, Fast Viewer, Dark Mode & Shell Integration (6–8 weeks)

**Goal:** Daily-usable photo viewer and read-only local photo library on Windows.

### Deliverables
- [ ] **Timeline view:** Grouped by local capture date (Year / Month / Day) using the dual-time model (`jiff`, ADR 0011), smooth virtualized scrolling, zoomable grid density.
- [ ] **Folders view:** Browse configured library roots by directory tree; live updates via `ReadDirectoryChangesW`; unplugged drives shown with an *Offline* badge (cached thumbnails still browseable).
- [ ] **Cloud placeholder handling:** Never trigger downloads while scanning; pull cached thumbnails from `IShellItemImageFactory`; hydrate only on explicit open with progress indicator.
- [ ] **Full-screen / Quick Viewer:**
  - Pan, cursor-anchored smooth zoom, 1:1 pixel toggle, fit-to-window, Left/Right switching with neighbor prefetch, filmstrip/info sidebar.
  - **Cold-start fast path (`albumen.exe <file>`):** Render target image in **< 300 ms** before opening SQLite; single-instance named pipe forwards subsequent opens to the running window.
- [ ] **Theme & Dark Mode:** `System` / `Light` / `Dark` live switch, `DWMWA_USE_IMMERSIVE_DARK_MODE`, Win11 Mica (Win10 fallback), system accent color, High Contrast mode, separate viewer background option.
- [ ] **Windows Integration & Lifecycle:** Settings (`config.toml` + `portable.txt` detection), reversible `HKCU` *Open With* / *Default Apps* registration, manual-confirm GitHub Releases updater (Stable + Beta channel), local rolling `tracing` logs + native minidump crash handler + redacted diagnostic zip export, zh-CN & en-US `.po` translations.

---

## M2 (`v0.2.0`) — Metadata Editing, Time Correction & Library Organization (6–8 weeks)

**Goal:** Turn Albumen from a fast browser into a safe organizer and EXIF editor.

### Deliverables
- [ ] **EXIF / XMP Inspector & Editor (`albumen-metadata`):**
  - Read comprehensive camera metadata (shutter, aperture, ISO, lens, focal length, color space, GPS, MakerNote summary).
  - Verified atomic write-back (`temp -> fsync -> pixel-segment byte check -> ReplaceFileW` + self-write watcher suppression) for **JPEG, PNG, WebP**: capture time/offset, GPS coordinates, Orientation, title/description, rating (0–5), keywords.
  - Read-only file protection for **HEIF/AVIF**: store edits in `library.db` (and optional `.xmp` sidecar) with clear UI badge.
  - **Batch edit & Time/Timezone Shifter:** Shift selected photos by `±Δt` or reassign timezone offset with a before/after diff preview; undoable when backed by `library.db`.
  - Round-trip regression suite verified against `exiftool` in CI using the external sample corpus repository.
- [ ] **Lossless orientation rotate** (writes EXIF `Orientation` tag without re-encoding pixels) and **Delete to Recycle Bin** (`IFileOperation`).
- [ ] **Favorites & Manual Albums:** Stored in `library.db`, bound via `ContentHash` (BLAKE3) so moving/renaming files across watched folders preserves album membership.

---

## M3 (`v0.3.0`) — Instant Search & Duplicate / Similar Photo Detection (4–6 weeks)

**Goal:** Help users find anything instantly and clean up sprawling libraries.

### Deliverables
- [ ] **Instant Search (substring search and structured filters):** Filter by date/range, camera/lens model, filename, folder, tags/keywords, rating, media kind, time-source confidence, or offline status.
- [ ] **Exact Duplicate Finder:** Group items sharing identical file size + full `ContentHash` (BLAKE3), with safe "keep best path / move others to Recycle Bin" comparison UI (preserving album links).
- [ ] **Visually Similar Photo Finder:** Compute compact perceptual hashes (dHash / pHash on the sRGB grid thumbnail during background indexing) and cluster burst/near-duplicate shots with adjustable threshold.

---

## M4 (`v0.4.0`) — Video Playback & Live / Motion Photos (6–8 weeks)

**Goal:** Phone-gallery parity for mixed photo + short-video timelines.

### Deliverables
- [ ] **Video indexing & thumbnails:** Extract container duration, UTC creation time, dimensions, codec, and poster frame via Media Foundation (`IMFSourceReader` / `IShellItemImageFactory` fallback for placeholders), protected by `poison.journal`.
- [x] **In-app Video Playback (`albumen-media`):** `VideoBackend` on Windows `IMFMediaEngine` (D3D11 texture -> CPU RGBA upload to Slint, play/pause, scrub, volume/mute, loop).
- [ ] **Live Photo & Motion Photo support:**
  - Auto-pair Apple `.heic` + `.mov` (`ContentIdentifier`) into a single timeline card with a Live badge.
  - Detect Google/Samsung Motion Photos (XMP `Container` / `MicroVideoOffset`) and play the embedded MP4 slice via a custom byte-range `IMFByteStream` without temp files.
  - Hover/press-and-hold or toggle to play motion clip with audio.

---

## `v1.0.0` — Stabilization, Fuzzing & Performance Sign-off (3–4 weeks)

- [ ] 72-hour `cargo-fuzz` campaign clean across metadata parsers/writers and pure-Rust decoders.
- [ ] Full 100k-item synthetic benchmark & real-world mixed corpus sign-off (< 300 ms cold start, < 200 MB working set, ~0 % idle CPU, EcoQoS verified).
- [ ] Migration & downgrade-protection drills on `library.db`; accessibility pass (keyboard-only + Windows Narrator); user guide & troubleshooting docs (HEVC extension install, SmartScreen notice, portable mode).

---

## Post-1.0 (`v1.x` / `v2.0`) Extensions (Explicitly Out of v1 Scope)

- **`v1.1` — Optional NTFS Acceleration Service (`crates/accel-service`):** Opt-in minimal Windows service enumerating MFT and reading USN Journal for watched roots over a DACL-restricted named pipe (ADR 0006 Tier 1).
- **`v1.2` — GPU Zero-Copy Video & Wide-Gamut Display:** `WGL_NV_DX_interop2` (or Slint `wgpu` texture import once mature) + monitor ICC profile output; direct HEIF EXIF write-back (`iloc` box rewriter).
- **`v1.3+` — Cross-Platform Bring-up:** `crates/platform-mac` (ImageIO, AVFoundation, FSEvents, `.app`/`.dmg` packaging). `crates/platform-linux` exists since ADR 0024 and still needs GStreamer and `.deb`/`.rpm`/Arch packages as in BoxPilot.
- **`v2.0` — Optional Add-ons:** Offline map view (privacy-preserving tiles + GCJ-02 handling), non-destructive crop/adjustments, optional downloadable local AI plugin (ONNX Runtime + DirectML/NPU for face clustering & semantic search), HDR / Ultra HDR gain-map rendering.
