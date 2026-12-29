# Albumen — Architecture Overview

> Update this reference with architectural changes. See the [roadmap](docs/ROADMAP.md) and [release checklist](docs/RELEASE.md).
> Every non-obvious rule here traces to an ADR in [`docs/adr/`](docs/adr/README.md).

**Albumen** ("蛋白" — the historic 19th-century albumen silver photographic print) is a fast, low-overhead, non-destructive desktop photo library and quick image viewer built in pure Rust + Slint.

---

## 1. Design Principles (In Priority Order)

1. **Never corrupt or surprise-modify user files.** Indexing is read-only; user folders stay untouched; cloud placeholders are never auto-downloaded; unplugged drives become *offline*, not deleted; metadata write-back uses temp-file + fsync + pixel-segment byte verification + `ReplaceFileW`.
2. **Fast iteration (< 5 s incremental build).** `.slint` hot-reload in dev; narrow-waist Cargo workspace; zero C/C++ libraries built from source (`cmake` is banned in `Cargo.lock`); `rust-lld`; optimized dependencies in dev profile; no async runtime (`tokio` is banned).
3. **Hard runtime budgets.** Cold start to first frame < 300 ms; ~0 % CPU when idle (zero polling, no unbounded animations); < 200 MB working set browsing a 100,000-photo library; background indexing runs under low I/O priority + Windows 11 EcoQoS.
4. **Platform-first pragmatism.** Ship a rock-solid Windows (Win10 22H2+ / Win11, x64 + ARM64) app first while keeping 100 % of domain logic behind OS-agnostic traits so macOS (`platform-mac`) and Linux (`platform-linux`) slot in later without rewriting the core.
5. **Automated guardrails over willpower.** Solo developer workflow: architectural invariants are enforced by `cargo xtask lint`, `clippy.toml`, `deny.toml`, and GitHub Actions CI.

---

## 2. Crate Dependency Graph

```mermaid
flowchart TD
    app["crates/app (binary: albumen)<br/>Slint UI, .slint views, i18n .po, updater"]
    api["crates/core-api<br/>Narrow-waist UI-agnostic facade"]
    jobs["crates/jobs<br/>3-lane priority queue, cancel tokens, poison journal"]
    scan["crates/scan<br/>Walk, dir-mtime prune, watcher, volume & cloud tracking"]
    thumb["crates/thumb<br/>ICC->sRGB, orient, scale, 256MB pack files, LRU"]
    meta["crates/metadata<br/>EXIF/XMP parse + verified atomic write-back"]
    decode["crates/decode<br/>Decoder trait: pure-Rust + OS WIC"]
    media["crates/media<br/>VideoBackend (IMFMediaEngine) + Live/Motion Photo"]
    db["crates/db<br/>rusqlite WAL: library.db + index.db"]
    model["crates/model<br/>IDs, ContentHash, DualTime, MediaKind (zero I/O)"]
    pwin["crates/platform-win<br/>ONLY crate allowing unsafe: Win32 / COM wrappers"]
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
```

*(Note: `core-api` depends on `platform-win` on Windows solely for EcoQoS `BackgroundThreadGuard` support on background worker threads.)*

### Layering Invariants (Enforced by `cargo xtask lint`)

| Rule | Why |
|------|-----|
| `crates/app` may **only** depend on `albumen-core-api` among workspace crates | Prevents UI coupling to SQLite, decoders, or Win32; keeps incremental UI builds fast; allows swapping or testing UI independently (ADR 0005). |
| Only `crates/platform-win` (and future `platform-mac` / `platform-linux`) may omit `#![forbid(unsafe_code)]` | Isolates all Win32/COM memory and threading hazards behind safe Rust APIs with mandatory `// SAFETY:` comments and `#![deny(unsafe_op_in_unsafe_fn)]` (ADR 0022). *(One narrow exception: `crates/app/src/main.rs` uses `#![deny(unsafe_code)]` with a single scoped `#[allow(unsafe_code, ...)]` on `mod slint_ui { slint::include_modules!(); }` required by Slint `1.19.1`'s `ItemTreeVTable_static!` macro.)* |
| `crates/model` has **zero I/O and minimal dependencies** | Sits at the root of the crate graph; keeping it tiny avoids full-workspace rebuild cascades (ADR 0004). |
| `core-api` exposes concrete types, channels, and commands — **no Slint types, no async futures, no heavy generics** | Enables headless CLI benchmarks in M0 and prevents monomorphization bloat (ADR 0004, ADR 0005, ADR 0012). |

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
        DBR["Read Connections (pooled)<br/>Paged timeline & FTS5 queries"]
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
3. **`Background`** — library scan, BLAKE3 content hashing, bulk thumbnail generation, perceptual hashing (runs with `THREAD_MODE_BACKGROUND_BEGIN` / EcoQoS; throttles on battery or full-screen apps).

Every UI viewport update increments a `generation: u64` (or cancels tokens for off-screen slots). Workers check cancellation **before** starting I/O/decode so fast scrolling through 100k items never builds a backlog.

### Poison-File Crash Isolation
Before invoking any decoder (especially OS WIC / Media Foundation C++ codecs) on file `X`, the worker appends `BEGIN <file_id> <mtime>` to `cache/poison.journal` and flushes. On completion it writes `END <file_id>`. On startup, any unclosed `BEGIN` entry marks that `(path, size, mtime)` tuple as `Unreadable (crash)` in `index.db` so Albumen never enters a crash loop on a malformed HEIC/MOV file.

---

## 4. Storage Layout & Durability Split

Default root: `%LOCALAPPDATA%\Albumen\` (or `<exe_dir>\` when `<exe_dir>\portable.txt` exists; see ADR 0016).

```text
<root>/
├── data/                       # PRECIOUS — user work, never auto-deleted
│   ├── config.toml             # Versioned settings; preserves unknown keys; atomic write
│   ├── library.db              # Albums, favorites, tags, manual time overrides, pending HEIF edits
│   └── backups/                # Automatic pre-migration snapshots of library.db
└── cache/                      # REBUILDABLE — safe to delete or relocate to another drive
    ├── index.db                # File table, volume table, EXIF columns, FTS5, phash, pack offsets
    ├── poison.journal          # Unclosed decode markers for crash-loop protection
    ├── logs/                   # Rolling size-capped tracing logs (paths & GPS redacted)
    ├── crashes/                # Local .dmp minidumps
    └── thumbs/
        ├── grid-0001.pack      # Append-only ~256 MB pack (~320 px sRGB JPEG/WebP), read via mmap
        └── prev-0001.pack      # Append-only ~256 MB pack (~1600 px sRGB JPEG/WebP), read via mmap
```

### Why Two Databases + Pack Files?
- **`library.db` vs `index.db` (ADR 0010, ADR 0018):** If `index.db` or `thumbs/*.pack` gets corrupted, Albumen drops and rebuilds them automatically. `library.db` links user albums/favorites to photos via **`ContentHash` (BLAKE3)** plus last-known `(volume_id, rel_path)` so moving or renaming folders does not destroy albums. If an older Albumen binary sees a newer `PRAGMA user_version` on `library.db`, it refuses to mutate it instead of corrupting user data.
- **Pack files vs 100k loose files vs SQLite BLOBs (ADR 0010):** 100,000 loose files thrash NTFS metadata and Windows Defender real-time scanning; storing 3 GB of BLOBs inside SQLite bloats page caches and makes `VACUUM` painful. Append-only 256 MB pack files with `(pack_id, offset, len)` in `index.db` give single-handle `mmap` reads and periodic background compaction when dead space exceeds ~30 %.

---

## 5. End-to-End Pipelines

### 5.1 File Discovery & Cloud / Volume Safety (ADR 0006, ADR 0007)
1. Resolve each configured library root to `(volume_guid_or_serial, volume_relative_path)`.
2. **Offline check:** If a volume is currently unmounted, mark all its items `online = false` in memory/query view. **Never delete offline rows.** Keep cached thumbnails browseable.
3. **Incremental walk (Tier 0):** Parallel `FindFirstFileExW` (`FIND_FIRST_EX_LARGE_FETCH`, `FindExInfoBasic`). Compare directory `mtime` against `index.db`: skip unchanged directory entries' metadata re-parse where safe, while descending subtrees as needed; watch live mutations via `ReadDirectoryChangesW`.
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
1. **Select decoder:** Pure Rust (`zune-jpeg`, `png`/`zune-png`, `image-webp`, `gif`) for common web/camera formats; Windows WIC (`IWICImagingFactory`) for HEIF/AVIF/RAW (delegating HEVC hardware decode & patent licensing to Microsoft's HEVC extension; detect missing codec and show a non-intrusive install guide).
2. **Color transform:** Extract ICC profile (or CICP / EXIF `ColorSpace` tag). Convert wide-gamut (e.g., Apple Display P3) to **sRGB** once using pure-Rust `moxcms` before caching thumbnails and before handing 8-bit RGBA buffers to Slint's FemtoVG renderer.
3. **Orientation:** Apply EXIF `Orientation` (1..=8) so stored thumbnails are always upright.
4. **Viewer fast path (`albumen.exe C:\path\photo.jpg`):** Immediately open the window, decode & display the target file on the `Visible` lane **before** opening `library.db`/`index.db`, then lazily enumerate sibling files in the folder for Left/Right navigation (target: < 300 ms cold start). If an Albumen instance is already running, forward the path over the single-instance named pipe and focus the window.

### 5.4 Verified Atomic Metadata Write-Back (ADR 0009)
Supported direct write-back in v1: **JPEG, PNG, WebP** (plus lossless Orientation tag rotation). **HEIF** is read-only in v1 (edits live in `library.db` / optional `.xmp` sidecar until ISOBMFF `iloc` rewriting is dedicated in v1.x).
1. Parse original container segments; mutate only the requested EXIF/XMP fields while preserving unknown APP segments and camera `MakerNote` byte-for-byte.
2. Write `<filename>.albumen-tmp-<rand>` in the **same directory** (same volume guarantees atomic replace).
3. `sync_all()` (flush to disk).
4. Re-open temp file, parse container, and **assert compressed image bitstream bytes match the original byte-for-byte**.
5. Register path in `scan`'s self-write suppression set; call `ReplaceFileW` (preserves NTFS ACLs, alternate streams, and creation time); optionally send backup to Recycle Bin.

**FFI / C++ Interop Plan (Option A):** `albumen-metadata` remains pure safe Rust (`#![forbid(unsafe_code)]`, decoupled from `scan`, `db`, and `platform-win`, currently housing the 102-tag catalog, validators, and `MetadataHooks` contract). When C/C++ consumers or standalone tooling are needed, a separate future **`albumen-metadata-ffi`** crate (`cdylib`/`staticlib` + `cbindgen`-generated `albumen_metadata.h`) exposes a `#[repr(C)]` C ABI with `unsafe` isolated to the shim, paired with a thin header-only C++ RAII wrapper (`albumen_metadata.hpp`).

### 5.5 Video & Live / Motion Photos (ADR 0013 — Milestone M4)
- Encapsulated behind `VideoBackend` in `crates/media`.
- Windows backend wraps Media Foundation `IMFMediaEngine` in frame-server mode (`TransferVideoFrame` -> D3D11 texture -> v1 CPU RGBA staging upload to `slint::Image`; later optional `WGL_NV_DX_interop2` zero-copy with FemtoVG OpenGL).
- The viewer starts one playback worker on demand. It guards the active session with the poison journal and feeds the engine a read-only stream from a checked no-recall handle. The worker coalesces commands and retains only the latest pending frame (maximum long edge 1920 px). It sleeps when paused or finished after allowing asynchronous seeks to settle. Switching items invalidates pending updates and releases the previous engine.
- **Live Photo (planned):** Pair `.heic` + `.mov` sharing Apple `ContentIdentifier` during indexing.
- **Motion Photo (planned):** Parse XMP `Container:Directory` / `GCamera:MicroVideoOffset` in `.jpg` and wrap the trailing MP4 `[offset..len]` slice in a custom `IMFByteStream` without extracting temp files.

---

## 6. Windows Integration, Theme & Updates

The [desktop design guide](docs/NATIVE-UI.md) defines one navigation hierarchy, search flow, grid and viewer for Windows, macOS and Linux. The shared Slint shell keeps view state across window sizes. Platform-specific chrome and typography are applied at the app boundary. Windows is the current supported target.

- **Theme & Window Chrome (ADR 0015):** Three modes (`System` / `Light` / `Dark`), live-switched via `WM_SETTINGCHANGE` (`ImmersiveColorSet`), synced with `DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE)` + Win11 Mica (gracefully degraded on Win10 22H2) + system accent color + Windows High Contrast detection. Viewer backdrop is independently configurable (default dark `#111111`). Every `.slint` color literal (and bare named color other than `transparent` on color-valued properties) outside `crates/app/ui/theme.slint` fails `cargo xtask lint`. For custom Windows titlebar chrome in M1+, the plan is to evaluate **`slint-borderless 0.1.4`** strictly on Windows builds so cross-platform window chrome remains cleanly decoupled.
- **Shell Integration (ADR 0016):** Portable `.zip` distribution. An opt-in toggle in Settings writes **only `HKCU`** (`Software\Classes\Applications\albumen.exe`, `RegisteredApplications`, `Capabilities\FileAssociations`, Start Menu `.lnk`) so users can pick Albumen in Windows *Default Apps*, and provides a one-click **Unregister** button (also checks and repairs stale exe paths on startup if the user moved the portable folder).
- **Updater (ADR 0017):** Modeled on BoxPilot's `update.rs`, upgraded with the `semver` crate, optional `beta` channel (`GET /repos/.../releases` vs `/releases/latest`), SHA-256 `digest` verification, blocking `ureq` + `native-tls` (zero `tokio`, zero `cmake`), and explicit user confirmation before downloading and swapping `albumen.exe` -> `albumen.old`.
