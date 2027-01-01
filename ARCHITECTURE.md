# Albumen — Architecture Overview

> Update this reference with architectural changes. See the [roadmap](docs/ROADMAP.md) and [release checklist](docs/RELEASE.md).
> Every non-obvious rule here traces to an ADR in [`docs/adr/`](docs/adr/README.md).

**Albumen** ("蛋白" — the historic 19th-century albumen silver photographic print) is a fast, low-overhead, non-destructive desktop photo library and quick image viewer built in pure Rust + Slint.

---

## 1. Design Principles (In Priority Order)

1. **Never corrupt or surprise-modify user files.** Indexing is read-only; user folders stay untouched; cloud placeholders are never auto-downloaded; unplugged drives become *offline*, not deleted; metadata write-back uses temp-file + fsync + pixel-segment byte verification + `ReplaceFileW`.
2. **Fast iteration (< 5 s incremental build).** `.slint` hot-reload in dev; narrow-waist Cargo workspace; zero C/C++ libraries built from source (`cmake` is banned in `Cargo.lock`); `rust-lld`; optimized dependencies in dev profile; no async runtime (`tokio` is banned).
3. **Hard runtime budgets.** Cold start to first frame < 300 ms; ~0 % CPU when idle (zero polling, no unbounded animations); < 200 MB working set browsing a 100,000-photo library; background indexing runs under low I/O priority + Windows 11 EcoQoS.
4. **Platform-first pragmatism.** Ship a rock-solid Windows (Win10 22H2+ / Win11, x64 + ARM64 + x86) app first while keeping 100 % of domain logic behind OS-agnostic traits, so Linux (`platform-linux`) and macOS (`platform-mac`, experimental) use the same core.
5. **Automated guardrails over willpower.** Solo developer workflow: architectural invariants are enforced by `cargo xtask lint`, `clippy.toml`, `deny.toml`, and GitHub Actions CI.

---

## 2. Crate Dependency Graph

```mermaid
flowchart TD
    app["crates/app (binary: albumen)<br/>Slint UI, .slint views, i18n .po, updater"]
    api["crates/core-api<br/>Narrow-waist UI-agnostic facade"]
    jobs["crates/jobs<br/>3-lane priority queue, cancel tokens, poison journal"]
    scan["crates/scan<br/>Walk, dir-mtime prune, watcher, volume & cloud tracking"]
    thumb["crates/thumb<br/>ICC and SDR, orient, scale, 256MB pack files, LRU"]
    meta["crates/metadata<br/>EXIF/XMP parse + verified atomic write-back"]
    decode["crates/decode<br/>Decoder trait: pure-Rust + OS WIC"]
    media["crates/media<br/>VideoBackend (IMFMediaEngine) + Live/Motion Photo"]
    db["crates/db<br/>rusqlite WAL: library.db + index.db"]
    model["crates/model<br/>IDs, ContentHash, DualTime, MediaKind (zero I/O)"]
    pwin["crates/platform-win<br/>unsafe allowed: Win32 / COM wrappers"]
    plin["crates/platform-linux<br/>unsafe allowed: libheif, GStreamer, Wayland activation;<br/>portals, socket, trash, file associations"]
    pmac["crates/platform-mac<br/>unsafe allowed: Image I/O, AppKit;<br/>Finder, trash, title bar"]
    ffi["crates/metadata-ffi<br/>unsafe allowed: C ABI over metadata"]
    xtask["xtask<br/>Architecture, unsafe, layering, color & lockfile lints"]

    app --> api
    api --> jobs
    api --> scan
    api --> thumb
    api --> meta
    api --> decode
    api --> media
    api --> db
    api --> model

    thumb --> decode
    jobs --> model
    scan --> model
    thumb --> model
    meta --> model
    decode --> model
    media --> model
    db --> model

    api -. "cfg(windows)" .-> pwin
    scan -. "cfg(windows)" .-> pwin
    decode -. "cfg(windows)" .-> pwin
    media -. "cfg(windows)" .-> pwin
    api -. "cfg(linux)" .-> plin
    scan -. "cfg(linux)" .-> plin
    decode -. "cfg(linux)" .-> plin
    media -. "cfg(linux)" .-> plin
    api -. "cfg(macos)" .-> pmac
    decode -. "cfg(macos)" .-> pmac
    ffi --> meta
```

*(`core-api` calls the platform crates for services that have no domain crate of their own: single-instance IPC, shell registration, window appearance, file replacement, Recycle Bin, crash dumps and EcoQoS threads.)*

### Layering Invariants (Enforced by `cargo xtask lint`)

| Rule | Why |
|------|-----|
| `crates/app` may **only** depend on `albumen-core-api` among workspace crates | Prevents UI coupling to SQLite, decoders, or Win32; keeps incremental UI builds fast; allows swapping or testing UI independently (ADR 0005). |
| Only `crates/platform-win`, `crates/platform-linux`, `crates/platform-mac` and `crates/metadata-ffi` may omit `#![forbid(unsafe_code)]` | Isolates all Win32/COM memory and threading hazards behind safe Rust APIs with mandatory `// SAFETY:` comments and `#![deny(unsafe_op_in_unsafe_fn)]` (ADR 0022). *(One narrow exception: `crates/app/src/main.rs` uses `#![deny(unsafe_code)]` with a single scoped `#[allow(unsafe_code, ...)]` on `mod slint_ui { slint::include_modules!(); }` required by Slint `1.19.1`'s `ItemTreeVTable_static!` macro.)* |
| Every crate may use only the internal crates listed for it in `CRATE_LAYERS` (`xtask/src/main.rs`) | Keeps the graph above true. A new crate or edge has to be added to the table on purpose (ADR 0005). |
| `crates/model` has **zero I/O and minimal dependencies** | Sits at the root of the crate graph; keeping it tiny avoids full-workspace rebuild cascades (ADR 0004). |
| `core-api` exposes concrete types, channels, and commands — **no Slint types, no async futures, no heavy generics** | Enables headless CLI benchmarks in M0 and prevents monomorphization bloat (ADR 0004, ADR 0005, ADR 0012). |

### Inside `crates/app`

| Module | Responsibility |
|--------|----------------|
| `main.rs` | Slint include and module list only. |
| `launch/` | Startup and shutdown, command-line options (`cli`), smoke tests and the grid benchmark (`harness`), single-instance forwarding (`ipc_client`) and Linux font selection (`fonts`). |
| `shell/` | `AppShell`, the UI-thread composition root. One submodule per feature wires Slint callbacks, pushes state to the window and receives worker results. |
| `controllers/` | Each feature has a controller for its state and jobs. Only the grid and video controllers access the Slint window directly. |
| `chrome.rs` | Connects native frame events, hit testing and appearance changes to the Slint window. |
| `worker.rs` | The background thread every controller shares. A `JobQueue` sets priority and coalescing. |
| `event_bridge.rs` | Coalesces `CoreEvent`s into at most one pending UI wakeup. |
| `shell_tests/` | Exercises the Slint component tree, input handling and layout with a test backend. |

Rules for a new feature:

- Database, file and decode work goes through a `Worker` or `AppShell::spawn_task`, never a Slint callback.
- Release a controller borrow before calling Slint setters. `AppShell::update` does this.
- `JobQueue::discard_on_shutdown` drops refreshes only. Changes the user asked for still run when the app closes.

---

## 3. Runtime Process & Threading Model

Albumen runs as a **single process** in v1 (with message-oriented decoder boundaries so system codecs can move to a low-integrity `thumb-worker.exe` later without touching UI or `core-api`; see ADR 0012).

```mermaid
flowchart LR
    subgraph Main["Main Thread (STA)"]
        UI["Slint Event Loop<br/>FemtoVG (OpenGL) / Software Fallback"]
    end

    subgraph Core["Albumen Core Threads"]
        Coord["Coordinator / Watcher<br/>ReadDirectoryChangesW + Command Router"]
        Pool["Worker Pool (rayon / MTA)<br/>Walk, Hash, Decode, ICC, Scale"]
        DBW["Single DB Writer Thread<br/>library.db + index.db (WAL)"]
        DBR["Read Connections (pooled)<br/>Paged timeline and substring search"]
        Upd["On-demand Updater Thread<br/>ureq + native-tls"]
    end

    UI -- "CoreCommand (non-blocking)" --> Coord
    UI -- "Paged read queries" --> DBR
    Coord --> Pool
    Pool -- "Batched writes" --> DBW
    Pool -- "CoreEvent + invoke_from_event_loop" --> UI
```

### Priority Lanes & Cancellation
Every background job belongs to one of three priority lanes:
1. **`Visible`** — thumbnails or full-res decode for items currently on screen.
2. **`Prefetch`** — 1–2 viewports ahead of scroll direction or adjacent viewer neighbors (`prev` / `next`).
3. **`Background`** — library scan, hashing and thumbnail generation. Requested and bulk scans yield to interactive threads. Small automatic scans use fewer workers and request Windows background mode and EcoQoS where available (ADR 0021).

Every UI viewport update increments a `generation: u64` (or cancels tokens for off-screen slots). Workers check cancellation **before** starting I/O/decode so fast scrolling through 100k items never builds a backlog.

### Poison-File Crash Isolation
Before invoking any decoder (especially OS WIC / Media Foundation C++ codecs) on file `X`, the worker appends `BEGIN <file_id> <mtime>` to `cache/poison.journal` and flushes. On completion it writes `END <file_id>`. On startup, any unclosed `BEGIN` entry marks that `(path, size, mtime)` tuple as `Unreadable (crash)` in `index.db` so Albumen never enters a crash loop on a malformed HEIC/MOV file.

---

## 4. Storage Layout & Durability Split

On Linux, `data/` is `~/.local/share/albumen` and `cache/` is `~/.cache/albumen` (ADR 0024). On Windows the default root is `%LOCALAPPDATA%\Albumen\` (or `<exe_dir>\` in portable mode, which Settings switches; see ADR 0016).

```text
<root>/
├── data/                       # PRECIOUS — user work, never auto-deleted
│   ├── config.toml             # Versioned settings; preserves unknown keys; atomic write
│   ├── library.db              # Albums, favorites, tags, manual time overrides, pending HEIF edits
│   └── backups/                # Automatic pre-migration snapshots of library.db
└── cache/                      # REBUILDABLE — safe to delete or relocate to another drive
    ├── index.db                # File table, volume table, EXIF and search columns, dHash, pack offsets
    ├── poison.journal          # Unclosed decode markers for crash-loop protection
    ├── logs/                   # Rolling size-capped tracing logs (paths & GPS redacted)
    ├── crashes/                # Local .dmp minidumps
    └── thumbs/
        ├── grid-0001.pack      # Append-only ~256 MB pack (384 px short edge, sRGB JPEG), positioned reads
        └── prev-0001.pack      # Reserved preview tier. The scanner writes grid packs only.
```

### Why Two Databases + Pack Files?
- **`library.db` vs `index.db` (ADR 0010, ADR 0018):** If `index.db` or `thumbs/*.pack` gets corrupted, Albumen drops and rebuilds them automatically. `library.db` links favorites and overrides to photos via **`ContentHash` (BLAKE3)** plus last-known `(volume_id, rel_path)` so moving or renaming folders preserves favorites. If an older Albumen binary sees a newer `PRAGMA user_version` on `library.db`, it refuses to mutate it instead of corrupting user data.
- **Thumbnails and updates.** `ThumbTier::RECIPE` counts the ways in which thumbnails were made. If an update changes how photos look, `index.db` marks the thumbnails of all photos as stale. They stay visible, and the next scan makes them again in the background. An index of version 7 is upgraded in place. A tile keeps its old picture until the new one arrives.
- **Shared thumbnails.** Files with the same content hash share one thumbnail, as long as the hash covers the whole file (16 MB). A copy, or a photo that was moved to another folder, is not decoded again.
- **Reclaiming space.** Pack files only grow. `engine/tidy.rs` copies what is still in use out of packs that waste 30 % and at least 4 MB, and deletes packs that nothing refers to (ADR 0010).
- **Pack files vs 100k loose files vs SQLite BLOBs (ADR 0010):** 100,000 loose files thrash NTFS metadata and Windows Defender real-time scanning; storing 3 GB of BLOBs inside SQLite bloats page caches and makes `VACUUM` painful. Append-only 256 MB pack files with `(pack_id, offset, len)` in `index.db` give positioned reads via `seek_read` on Windows and `read_at` on Unix.

---

### Timeline and search

First launch asks for consent before scanning. A versioned all-drive grant distinguishes explicit new choices from legacy grants that narrow to system Pictures. Missing Pictures never widens the scope. An empty custom list stops scanning. Cancel writes nothing. `RuledReader` in `crates/scan` skips native hidden flags, dot names and folders marked by a `.nomedia` file by default. Documents and messaging folders are opt-in exclusions. An explicitly added root is considered independently. `volumes.scan_rules` in `index.db` invalidates cached directory times once when rules change. Indexing reads directories without moving media. Each immediate parent with media is one album. Explicitly renaming it requests a non-replacing directory rename and updates descendant paths. Favorites remain a separate content-based view.

Opening a grid item freezes the nearby local paths and their file IDs. The viewer, strip, previews and position label use the same filtered sequence. Later grid queries supply favorite state by ID. Button and keyboard events request relative steps. A drag may choose an absolute offset. Only an explicitly adopted in-flight prefetch for the previous generation can satisfy a new request. Quick Look uses a one-item session with the same player and leaves grid selection and focus unchanged.

The library worker reads 1,024 records per page in file ID order within one SQLite read transaction. Once the transaction ends it sorts the snapshot by day, time and ID. The UI selects a collection from that snapshot without opening SQLite. Search uses parameterized substring matches against file paths and metadata, then maps the resulting IDs back to timeline order.

## 5. End-to-End Pipelines

### 5.1 File Discovery & Cloud / Volume Safety (ADR 0006, ADR 0007)
1. Resolve each configured library root to `(volume_guid_or_serial, volume_relative_path)`.
2. **Offline check:** If a volume is currently unmounted, mark all its items `online = false` in memory/query view. **Never delete offline rows.** Keep cached thumbnails browseable.
3. **Incremental walk (Tier 0):** Parallel `FindFirstFileExW` (`FIND_FIRST_EX_LARGE_FETCH`, `FindExInfoBasic`). Compare directory `mtime` against `index.db`: skip unchanged directory entries' metadata re-parse where safe, while descending subtrees as needed; watch live mutations via `ReadDirectoryChangesW` on Windows or inotify on Linux. Automatic scanning can run continuously, at startup only, or only on demand.
4. **Cloud placeholder guard:** Check `dwFileAttributes` from `WIN32_FIND_DATAW` (zero extra syscall) for `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` (`0x00400000`) or `FILE_ATTRIBUTE_RECALL_ON_OPEN` (`0x00040000`) or `FILE_ATTRIBUTE_OFFLINE`. If set:
   - Record path, size, mtime, and `is_cloud_placeholder = true`.
   - **Do NOT open the file for BLAKE3 hashing, EXIF parsing, or pixel decoding.**
   - Fetch thumbnail via `IShellItemImageFactory` (`SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY` / provider cache flags so hydration is not triggered); only hydrate when the user explicitly opens the full image.

### 5.2 Dual-Time Resolution (ADR 0011)
Each item stores:
- `local_wall_ms: i64` — local date-time in the capture location's wall clock, used to group into **Year / Month / Day** headers (a photo shot at 20:00 in Tokyo belongs to that Tokyo calendar day regardless of the PC's current timezone).
- `utc_sort_ms: i64` — best-effort UTC instant used for ordering within timelines and pairing Live Photos.
- `tz_offset_min: Option<i16>` and `time_source: TimeSource` (`UserOverride` > `ExifWithOffset` > `ExifWithGpsOffset` > `ExifLocalOnly` > `Container` > `FileName` > `FileMtime`).

### 5.3 Decode, Color & Thumbnail Pipeline (ADR 0008, ADR 0014)
1. **Select decoder:** Pure Rust (`zune-jpeg` for full JPEGs, `jpeg-decoder` for reduced JPEGs, `png`, `image-webp`, `gif`) for common web/camera formats; the system's `libheif` on Linux (ADR 0024), Image I/O on macOS (ADR 0025) and Windows WIC (`IWICImagingFactory`) for HEIF/AVIF/RAW (delegating HEVC hardware decode & patent licensing to Microsoft's HEVC extension; detect missing codec and show a non-intrusive install guide).
2. **Display conversion.** Keep the source profile through decode. The viewer maps to the active SDR destination. Stored JPEG thumbnails use sRGB and are converted on display. Compositor-managed surfaces use sRGB to avoid applying the monitor transform twice. The shared Slint path cannot carry HDR highlights, so the system lays the bright version of a resting photo over the window (`hdr/screen.rs`). See [ADR 0014](docs/adr/0014-color-management-roadmap.md).
   **Large photos.** A bounded overview remains visible while a worker supplies detail for the visible source rectangle. Generation checks reject stale work after navigation. A single full decoded detail source can still dominate peak memory.
3. **Orientation:** Apply EXIF `Orientation` (1..=8) so stored thumbnails are always upright.
   Decoders keep color and opacity apart. `albumen_thumb::premultiply` combines them for the viewer, and thumbnails are put on white.
4. **Viewer fast path (`albumen.exe C:\path\photo.jpg`):** Immediately open the window, decode & display the target file on the `Visible` lane **before** opening `library.db`/`index.db`, then lazily enumerate sibling files in the folder for Left/Right navigation (target: < 300 ms cold start). If an Albumen instance is already running, forward the path over the single-instance named pipe and focus the window.

### 5.4 Verified Atomic Metadata Write-Back (ADR 0009)
Supported direct write-back in v1: **JPEG, PNG, WebP** (plus lossless Orientation tag rotation). **HEIF** is read-only in v1 (edits live in `library.db` / optional `.xmp` sidecar until ISOBMFF `iloc` rewriting is dedicated in v1.x).
1. Parse original container segments; mutate only the requested EXIF/XMP fields while preserving unknown APP segments and camera `MakerNote` byte-for-byte.
2. Write `<filename>.albumen-tmp-<rand>` in the **same directory** (same volume guarantees atomic replace).
3. `sync_all()` (flush to disk).
4. Re-open temp file, parse container, and **assert compressed image bitstream bytes match the original byte-for-byte**.
5. Register path in `scan`'s self-write suppression set; call `ReplaceFileW` (preserves NTFS ACLs, alternate streams, and creation time); optionally send backup to Recycle Bin.

**Independent metadata library.** `albumen-metadata` has no UI, database or desktop dependencies. `albumen-metadata-ffi` provides a C99 ABI, C++17 header and shared, static and Rust libraries. The host supplies atomic replacement. Batch journaling, conflict detection and reindexing stay in the core facade.

### 5.5 Video & Live / Motion Photos (ADR 0013)
- Encapsulated behind `VideoBackend` in `crates/media`.
- Windows backend wraps Media Foundation `IMFMediaEngine` in frame-server mode (`TransferVideoFrame` -> D3D11 texture -> v1 CPU RGBA staging upload to `slint::Image`; later optional `WGL_NV_DX_interop2` zero-copy with FemtoVG OpenGL).
- The viewer starts one playback worker on demand. It guards the active session with the poison journal and feeds the engine a read-only stream from a checked no-recall handle. The worker coalesces commands and retains only the latest pending frame (maximum long edge 1920 px). It sleeps when paused or finished after allowing asynchronous seeks to settle. Switching items invalidates pending updates and releases the previous engine.
- Linux uses GStreamer's `playbin`, which is loaded with the first video (`platform-linux/src/playback.rs`).
- macOS uses AVFoundation via a main queue session and returns bounded RGBA frames through the same worker mailbox. Embedded clips are exposed as read-only byte ranges on a dedicated resource loader queue.
- **Live Photos.** File opens and the index use a shared matching policy. Only reliable identifiers authorize automatic pairing. Ambiguous candidates stay separate until confirmed. Users can split pairs.
- **Motion Photos:** `albumen_media::embedded_clip` finds the movie behind the photo from its XMP. It is played from a range of the file without extracting it.

### 5.6 Folders outside of the library
A file that is opened from the file manager shows its whole folder. `FolderFiles` gives every file a negative ID that is never used again, so the strip, thumbnails and prefetching work as in the library. Pictures come from the library, the cache of the system, the camera's own thumbnail or the photo, whichever is quickest.

### 5.7 Changing many files
`crates/core-api/src/batch_info.rs` writes the same information into many photos. Every file goes through the pipeline of 5.4. Failures are collected with a reason, the work stops between two files, and the previous values are kept to take it back. A photo without a capture time keeps the time of its file, so it stays at its place in the timeline.

---

## 6. Windows Integration, Theme & Updates

The [desktop design guide](docs/NATIVE-UI.md) defines one navigation hierarchy, search flow, grid and viewer for Windows, macOS and Linux. The shared Slint shell keeps view state across window sizes. Platform-specific chrome and typography are applied at the app boundary.

- **Theme & Window Chrome (ADR 0015):** Three modes (`System` / `Light` / `Dark`), live-switched via `WM_SETTINGCHANGE` (`ImmersiveColorSet`), synced with `DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE)` + Win11 Mica (gracefully degraded on Win10 22H2) + system accent color + Windows High Contrast detection. Viewer backdrop is independently configurable (default dark `#111111`). Every `.slint` color literal (and bare named color other than `transparent` on color-valued properties) outside `crates/app/ui/theme.slint` fails `cargo xtask lint`. For custom Windows titlebar chrome in M1+, the plan is to evaluate **`slint-borderless 0.1.4`** strictly on Windows builds so cross-platform window chrome remains cleanly decoupled.
- **Shell Integration (ADR 0016):** Portable `.zip` distribution. An opt-in toggle in Settings writes **only `HKCU`** (`Software\Classes\Applications\albumen.exe`, `RegisteredApplications`, `Capabilities\FileAssociations`, Start Menu `.lnk`) so users can pick Albumen in Windows *Default Apps*, and provides a one-click **Unregister** button (also checks and repairs stale exe paths on startup if the user moved the portable folder).
- **Updater (ADR 0017):** Modeled on BoxPilot's `update.rs`, upgraded with the `semver` crate, optional `beta` channel (`GET /repos/.../releases` vs `/releases/latest`), SHA-256 `digest` verification, blocking `ureq` + `native-tls` (zero `tokio`, zero `cmake`), and explicit user confirmation before downloading and swapping `albumen.exe` -> `albumen.old`.
