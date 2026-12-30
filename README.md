# Albumen

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**Albumen** is a fast, low-overhead, non-destructive desktop photo library and quick image viewer built with **Rust** and **Slint** — local-first, zero telemetry, and respectful of your folders.

**Albumen** 是一款追求低占用、高性能、非侵入式的桌面本地相册与快速看图工具，基于 **Rust** 与 **Slint** 构建，完全本地运行、零遥测，不挪动也不重排你的原始文件夹。

> **Status / 当前状态** — Early beta. Windows (`x64` / `ARM64` / `x86`) and Linux (`x64`) are actively developed; macOS on Apple silicon is experimental. / 早期测试版。Windows 与 Linux 持续开发，macOS（Apple 芯片）为实验性版本。

---

## Highlights / 核心特性

- **Phone-Gallery Experience, Desktop Respect / 手机相册体验，桌面级克制**
  Timeline (Year / Month / Day), folder browsing, manual albums, favorites, search, duplicate review (exact & similar), and fast image viewing — **without ever moving or reorganizing your folders**.
- **Format & Color Fidelity / 格式与色彩保真**
  Pure-Rust decoding for JPEG, PNG, WebP, and GIF; OS codecs for HEIF/HEIC, AVIF, and video (Windows WIC / Media Foundation; `libheif` and GStreamer on Linux, loaded at run time; Image I/O on macOS); embedded ICC (Display P3, Adobe RGB, etc.) to sRGB color management.
- **Live Photos & Motion Photos / 实况照片**
  Both halves are recognized as one photo in the library and in any folder, even when only one of them is opened. Play it with **Space**, or look at the photo and the video separately with the arrow next to the Live button. / 图库和任意文件夹里都会把两半合成一张，只打开其中一半也行；按空格播放，点实况按钮旁的箭头可分开查看。
- **Verified Metadata Editing / 可验证的元数据写回**
  Atomic 6-step EXIF/XMP write pipeline (same-directory temp file -> `sync_all` -> pixel-bitstream BLAKE3 verification -> watcher suppression -> atomic replace) plus dual-time travel timezone handling. HEIF/AVIF edits remain database-only for safety. Select several photos and choose the pencil to edit all of them, with undo. / 选中多张照片点铅笔即可批量修改，并可撤销。
- **Cloud & External Drive Safe / 云盘与外置盘友好**
  Never triggers accidental OneDrive/cloud placeholder downloads during indexing; tracks removable drives by volume identity so unplugged drives stay browseable as offline instead of vanishing, and come back by themselves.
- **Tiny Footprint & Quiet Idle / 低占用、安静常驻**
  Designed for `< 200 MB` working set on 100,000-item libraries, `~0 %` idle CPU, native Light/Dark/High-Contrast themes, and throttled background indexing (Windows EcoQoS / Linux `nice`).
- **Strict Privacy / 严格隐私**
  **Zero telemetry.** Library data lives locally (`%LOCALAPPDATA%\Albumen` on Windows, XDG data and cache directories on Linux, or next to the program in portable mode). The only optional network request is checking GitHub Releases for updates on Windows.

---

## Platform Support / 平台支持

| Platform | Status | Formats & Video | Notes |
| --- | --- | --- | --- |
| **Windows 10 22H2+ / 11 (`x64`, `ARM64`, `x86`)** | Supported | JPEG, PNG, WebP, GIF, WIC (HEIF/AVIF via OS codecs), MP4/MOV/M4V via Media Foundation | Portable `.zip` releases (static CRT, no VC++ redistributable required) |
| **Linux (`x64`)** | Supported | JPEG, PNG, WebP, GIF, HEIF/AVIF via system `libheif.so.1`, MP4/MOV/M4V via GStreamer (both optional, loaded at run time) | `.deb`, `.rpm` and Arch packages, or an archive that runs without installing. glibc 2.35 or newer |
| **macOS 13+ (Apple silicon)** | Experimental | JPEG, PNG, WebP, GIF, HEIF/AVIF via the system. Videos open in QuickTime Player | Proven by CI only, not notarized: allow it once in *System Settings → Privacy & Security* |

---

## Quick Start / 快速上手

### Local Library / 本地相册
Choose **Add Folder** on the empty timeline or in **Folders**. After the background scan finishes, click any item to view it, or press **Ctrl+F** to search. Removing a folder in Settings leaves all original files untouched.

在空白时间轴或「文件夹」中选择「添加文件夹」。后台扫描完成后，单击即可查看，按 **Ctrl+F** 搜索。从设置中移除文件夹会保留原始文件。

- Search metadata is populated when thumbnails are built; embedded metadata reads are capped at 32 MiB per image.
- Large files use sampled hashes for duplicate candidates. **Exact** mode verifies complete files before recycling; **Similar** mode may include distinct images, so review selections before deleting.

### Local Video Playback / 本地视频播放
Click an MP4, MOV, or M4V in the timeline, or open the file with Albumen. Playback uses the codecs of the system: Media Foundation on Windows, GStreamer on Linux (`gst-plugins-good` and `gst-libav` or their equivalents).

- **Space** / click video: Play or pause
- **M**: Mute
- **↑ / ↓**: Volume
- **Loop**: Repeat playback
- **← / →**: Previous / next item (when a slider is not focused)
- Minimizing pauses playback automatically.

---

## Building from Source / 从源码构建

`rust-toolchain.toml` selects the pinned Rust toolchain automatically.

### Windows (`x64` / `ARM64`)
Prerequisites: [rustup](https://rustup.rs/) and MSVC Build Tools.

```powershell
# Verification checks
cargo xtask lint
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Run Albumen, the 100k grid benchmark, or the headless core CLI
cargo run -p albumen
cargo run --profile release-fast -p albumen -- --bench-grid
cargo run -p albumen-core-api --example gate2_cli -- --help
```

### Linux (`x64`)
```bash
# Arch / CachyOS (libheif and GStreamer are only needed at run time, for HEIF/AVIF and videos)
sudo pacman -S --needed base-devel fontconfig openssl libheif gst-plugins-good gst-libav
cargo build --release -p albumen
./target/release/albumen ~/Pictures/photo.heic
```

The packages do this for you. To register a downloaded binary as an image opener on Linux, open **Settings → System Integration → Register Open With**, then select it in **Default Apps**. **Remove System Integration** restores your previous default.

---

## Documentation / 文档导航

- [ARCHITECTURE.md](ARCHITECTURE.md) — Crate layering, threading, storage split (`library.db` / `index.db` / pack files), and data pipelines.
- [CONTRIBUTING.md](CONTRIBUTING.md) — Development workflow, safety rules, and verification checklist.
- [docs/ROADMAP.md](docs/ROADMAP.md) — What has been asked for, what is done, and the milestones.
- [docs/NATIVE-UI.md](docs/NATIVE-UI.md) and [docs/MOTION.md](docs/MOTION.md) — Design principles and motion.
- [docs/RELEASE.md](docs/RELEASE.md) — How a release is made, its files, checks, and size targets.
- [docs/adr/](docs/adr/README.md) — Architecture Decision Records (`0001`–`0025`).

---

## License & Attribution / 许可证与归属

- **Albumen original code, documentation, and original assets** are licensed under the [**MIT License**](LICENSE) (`Copyright (c) 2026 BillBlueInnit and Albumen contributors`).
- **UI framework:** Built with [**Slint**](https://slint.dev/) under the **Slint Royalty-Free Desktop License 2.0** (*Made with Slint*) — not GPLv3.
- **Third-party crates, embedded components (e.g. bundled SQLite, Mozilla CA roots), and runtime OS codecs** remain under their respective licenses and terms. See [**THIRD_PARTY_NOTICES.md**](THIRD_PARTY_NOTICES.md) for the full breakdown and patent-boundary notes.

- **Albumen 自有代码、文档与原创资源**采用 [MIT 协议](LICENSE)。
- **界面框架**：基于 [Slint](https://slint.dev/)（使用 Slint Royalty-Free Desktop License 2.0，*Made with Slint*）。
- **其他第三方组件与运行时系统解码器**各自遵循其原始许可证，详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
