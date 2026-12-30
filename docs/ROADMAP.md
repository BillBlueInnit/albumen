# Albumen — Milestone Roadmap

## Current state

M1 to M4 have landed: library, viewer, metadata, albums, search, duplicates, video, Live Photos and Motion Photos. Windows is the main platform. Linux has the same features. macOS on Apple silicon is experimental. The synthetic timeline remains available through `--items`, `--smoke-test` and `--bench-grid`. See the [build instructions](../README.md) and [how a release is made](RELEASE.md).

Use a disposable portable directory with a `data/config.toml` that lists test folders, and `albumen.exe --smoke-library`, for local integration tests. Keep test assets and personal paths outside Git. The milestone lists below describe planned scope. Check the source and tests before treating an unchecked item as missing.

## 需求清单 · What the owner has asked for

项目负责人提过的全部要求。新的要求先写到这里，再开始做。“未在真机验证”表示只有自动测试或模拟环境的结果。

### 0.0.1-beta.3 · 进行中

- 大图按可见区域加载细节，验证连续缩放、平移、切图、跨屏和渲染回退。
- SDR 依据源和显示器配置转换颜色，未知配置回退 sRGB。Windows Advanced Color、macOS EDR、支持的 Wayland 需要高位深 HDR 输出，并明确显示 SDR 回退状态。
- 实际文件夹作为相册，喜欢单列，查重放在设置上方。单击打开，修饰键或选择模式多选。
- 实况照片只按可靠标识自动合并，支持确认候选和解除配对。
- 批量元数据跨重启撤销、冲突保护、逐项结果和小窗布局。
- 基础编辑、扁平化打码、另存和直方图。
- 初次启动明确提示本地索引和访问范围，确认前不扫描。允许选择位置、稍后设置、暂停和继续。空图库使用两行文案。
- EXIF/XMP 保持独立 Rust 库和 C/C++ ABI，独立构建、测试，界面批量操作通过 facade。
- macOS 系统 AVFoundation 内嵌视频、实况播放，HEIF 广色域、HDR 原生 EDR 呈现与 SDR 回退。HDR 高光需真机验证。
- 中英文 README 分开维护，合并动效规范，AGENTS.md 为唯一代理入口，保留安全规则和构建依赖。
- Windows 优先，Linux 同步，macOS 实验性。打包、视觉和媒体测试通过后再发布。

### 产品原则

- 设计哲学参照 Apple：化繁为简、好用、动效流畅、一看就会，界面自己教人怎么用。具体准则见 [NATIVE-UI.md](NATIVE-UI.md#principles)。
- 闲置时也要省内存，什么都不做的设置页不该占用 180 MB。
- 发布的文件要少而清楚，没用的不打包（[RELEASE.md](RELEASE.md)）。
- 文档优先复用现有的，放不下再新建。

### 图库与看图

| 要求 | 状态 | 说明 |
| --- | --- | --- |
| 设置页的胶片条预览一打开就有内容 | 完成 | 图库就绪后会自动补上 |
| Live Photo、Motion Photo 识别成一张，能播放 | 完成，HEIC 实况未用真实样本验证 | [ADR 0013](adr/0013-video-and-live-photo-os-media-backend.md) |
| 在资源管理器里点开动图的任意一半，都能识别并合并 | 完成 | 点开视频那一半会直接动起来 |
| 动图可以拆开查看 | 完成 | 实况按钮旁的箭头：照片 / 视频 |
| 从资源管理器打开图片，也有整个目录的预览条，翻页和应用内一样快 | 完成 | 与图库共用同一套缩略图和预读 |
| 文件夹很多时好找 | 完成 | 标题就是入口：树状列表加搜索 |
| 悬浮控件更透明，信息面板不要被一条直线切开 | 完成 | 面板是一块独立的玻璃 |
| 连续翻页时取消旧的解码 | 完成 | 预读在单独的线程，正在解码的相邻照片直接接管 |
| 透明图片核对 | 完成 | 修正了半透明边缘过亮 |
| 批量写元数据 | 完成 | 描述、作者、版权、关键字；可停止、可撤销、逐项说明失败原因 |
| 扫描边界情况：拔盘、权限不足、监听溢出后完整扫描 | 完成 | 插回后自动重新扫描；读不到的文件夹保留原记录 |
| 看 4K 图片不能占 600–700 MB | 完成 | 见下表 |
| Linux 视频播放 | 完成，未用 H.264/H.265 真实样本验证 | 使用系统的 GStreamer |
| 无用代码清理 | 完成 | |

### 设置

| 要求 | 状态 | 说明 |
| --- | --- | --- |
| “关于”里有 GitHub 链接和清理缓存 | 完成 | |
| 不需要 `portable.txt` 就能切换便携模式，自动搬数据并清理旧位置 | 完成，Windows 未在真机验证 | [ADR 0016](adr/0016-data-layout-portable-mode-and-shell-integration.md) |

### 平台与发布

| 要求 | 状态 | 说明 |
| --- | --- | --- |
| Windows 出 x64、ARM64、x86 三个版本 | 完成 | |
| Linux 出 deb、rpm、Arch 包，另有一个独立运行的二进制 | 完成 | 安装包便于更新和设为打开方式 |
| macOS 只做 ARM 版，用原生风格，参考 Apple 的设计规范，靠 CI 验证 | 实验性 | [ADR 0025](adr/0025-macos-desktop-backend.md) |
| CI 要快，发布复用编译结果 | 完成 | 见 [RELEASE.md](RELEASE.md) |
| 应用体积约 20 MB，看能不能压缩 | 完成 | 去掉 3 MB 断词词典，见 [vendor/icu_segmenter_data](../vendor/icu_segmenter_data/README.md) |

### 内存实测

私有内存 / 峰值常驻内存，单位 MB。Linux 虚拟显示器，`femtovg` 渲染，100% 缩放。其中约 100 MB 是测试环境里软件模拟的显卡驱动，真实显卡会不同。

| 照片 | 打开（改前 → 改后） | 翻 4 张 | 看原始像素 |
| --- | --- | --- | --- |
| 4K PNG | 226 / 313 → 87 / 261 | 392 / 479 → 81 / 243 | → 129 / 228 |
| 4K JPEG | 144 / 232 → 90 / 177 | 166 / 274 → 92 / 204 | 263 / 351 → 136 / 239 |
| 4800 万像素 JPEG | 440 / 528 → 80 / 177 | 168 / 554 → 76 / 190 | 517 / 626 → 425 / 541 |

约 4.1 万张照片的图库在设置页闲置时，软件渲染从 72 MB 降到 13 MB，`femtovg` 从 153 MB 降到 88 MB。

### 还没做

- macOS 的公证、自动更新。
- 在真实的 Windows、GNOME、KDE 和 Mac 上完整走一遍 [发布检查表](RELEASE.md#release-checklist)。
- HEIF 直接写回文件。目前改动保存在图库里。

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
- [x] **Live Photo & Motion Photo support:**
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
- **`v1.3+` — Cross-Platform:** Linux has everything that Windows has (ADR 0024). `crates/platform-mac` exists since ADR 0025 and still needs AVFoundation, notarization and somebody with a Mac.
- **`v2.0` — Optional Add-ons:** Offline map view (privacy-preserving tiles + GCJ-02 handling), non-destructive crop/adjustments, optional downloadable local AI plugin (ONNX Runtime + DirectML/NPU for face clustering & semantic search), HDR / Ultra HDR gain-map rendering.
