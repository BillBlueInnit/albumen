# Albumen

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**Albumen** is a fast, low-overhead, non-destructive desktop photo library and quick image viewer built with **Rust** and **Slint** — local-first, zero telemetry, and respectful of your folders.

> **Status / 当前状态** — Early beta pre-release (`v0.0.1-beta.1`). Windows (`x64` / `ARM64`) and Linux (`x64`) are actively developed; macOS is planned.

> **Status / 当前状态** — Early development (`v0.0.1`). Windows (`x64` / `ARM64`) and Linux (`x64`) are actively developed; macOS is planned.

---

## Highlights / 核心特性

- **Phone-Gallery Experience, Desktop Respect / 手机相册体验，桌面级克制**
  Timeline (Year / Month / Day), folder browsing, manual albums, favorites, search, duplicate review (exact & similar), and fast image viewing — **without ever moving or reorganizing your folders**.
- **Format & Color Fidelity / 格式与色彩保真**
  Pure-Rust decoding for JPEG, PNG, WebP, and GIF; OS codecs for HEIF/HEIC, AVIF, and video (Windows WIC / Media Foundation; Linux system `libheif` loaded at run time); embedded ICC (Display P3, Adobe RGB, etc.) to sRGB color management.
- **Verified Metadata Editing / 可验证的元数据写回**
  Atomic 6-step EXIF/XMP write pipeline (same-directory temp file -> `sync_all` -> pixel-bitstream BLAKE3 verification -> watcher suppression -> atomic replace) plus dual-time travel timezone handling. HEIF/AVIF edits remain database-only for safety.
- **Cloud & External Drive Safe / 云盘与外置盘友好**
  Never triggers accidental OneDrive/cloud placeholder downloads during indexing; tracks removable drives by volume identity so unplugged drives stay browseable as offline instead of vanishing.
- **Tiny Footprint & Quiet Idle / 低占用、安静常驻**
  Designed for `< 200 MB` working set on 100,000-item libraries, `~0 %` idle CPU, native Light/Dark/High-Contrast themes, and throttled background indexing (Windows EcoQoS / Linux `nice`).
- **Strict Privacy / 严格隐私**
  **Zero telemetry.** Library data lives locally (`%LOCALAPPDATA%\Albumen` or opt-in `portable.txt` on Windows; XDG data/cache directories on Linux). The only optional network request is checking GitHub Releases for updates on Windows.

---

## Platform Support / 平台支持

| Platform | Status | Formats & Video | Notes |
| --- | --- | --- | --- |
| **Windows 10 22H2+ / 11 (`x64`, `ARM64`)** | Supported | JPEG, PNG, WebP, GIF, WIC (HEIF/AVIF via OS codecs), MP4/MOV/M4V via Media Foundation | Portable `.zip` releases (static CRT, no VC++ redistributable required) |
| **Linux (`x64`)** | Source build | JPEG, PNG, WebP, GIF, HEIF/AVIF via system `libheif.so.1` (optional, loaded at run time) | Video playback and distro packages not available yet |
| **macOS** | Planned | — | Architecture designed with platform seams (`platform-*` crates) |

---

## Quick Start / 快速上手

### Local Library / 本地相册
Choose **Add Folder** on the empty timeline or in **Folders**. After the background scan finishes, click any item to view it, or press **Ctrl+F** to search. Removing a folder in Settings leaves all original files untouched.

在空白时间轴或「文件夹」中选择「添加文件夹」。后台扫描完成后，单击即可查看，按 **Ctrl+F** 搜索。从设置中移除文件夹会保留原始文件。

- Search metadata is populated when thumbnails are built; embedded metadata reads are capped at 32 MiB per image.
- Large files use sampled hashes for duplicate candidates. **Exact** mode verifies complete files before recycling; **Similar** mode may include distinct images, so review selections before deleting.

### Local Video Playback (Windows) / 本地视频播放（Windows）
Click an MP4, MOV, or M4V in the timeline, or pass the file to `albumen.exe`. Playback uses codecs provided by Windows Media Foundation.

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
# Arch / CachyOS (libheif is only needed at run time for HEIF/AVIF)
sudo pacman -S --needed base-devel fontconfig openssl libheif
cargo build --release -p albumen
./target/release/albumen ~/Pictures/photo.heic
```

To register Albumen as an image opener on Linux, open **Settings → System Integration → Register Open With**, then select it in **Default Apps**. **Remove System Integration** restores your previous default.

---

## Documentation / 文档导航

- [ARCHITECTURE.md](ARCHITECTURE.md) — Crate layering, threading, storage split (`library.db` / `index.db` / pack files), and data pipelines.
- [CONTRIBUTING.md](CONTRIBUTING.md) — Development workflow, safety rules, and verification checklist.
- [docs/ROADMAP.md](docs/ROADMAP.md) — Milestones and current progress.
- [docs/RELEASE.md](docs/RELEASE.md) — Windows release packaging, checks, and binary size targets.
- [docs/adr/](docs/adr/README.md) — Architecture Decision Records (`0001`–`0024`).

---

## License & Attribution / 许可证与归属

- **Albumen original code, documentation, and original assets** are licensed under the [**MIT License**](LICENSE) (`Copyright (c) 2026 BillBlueInnit and Albumen contributors`).
- **UI framework:** Built with [**Slint**](https://slint.dev/) under the **Slint Royalty-Free Desktop License 2.0** (*Made with Slint*) — not GPLv3.
- **Third-party crates, embedded components (e.g. bundled SQLite, Mozilla CA roots), and runtime OS codecs** remain under their respective licenses and terms. See [**THIRD_PARTY_NOTICES.md**](THIRD_PARTY_NOTICES.md) for the full breakdown and patent-boundary notes.

- **Albumen 自有代码、文档与原创资源**采用 [MIT 协议](LICENSE)。
- **界面框架**：基于 [Slint](https://slint.dev/)（使用 Slint Royalty-Free Desktop License 2.0，*Made with Slint*）。
- **其他第三方组件与运行时系统解码器**各自遵循其原始许可证，详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
