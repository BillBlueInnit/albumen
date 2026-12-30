# Albumen

**Albumen** is a fast, low-overhead, non-destructive desktop photo library and quick image viewer built with **Rust** and **Slint** (Windows 10 22H2+ & Windows 11, `x64` & `ARM64`, with cross-platform architecture designed for macOS and Linux).

**Albumen** 是一款追求低占用、高性能、非侵入式的桌面本地相册与快速看图工具（纯 Rust + Slint 构建，优先支持 Windows 10 22H2+ / Windows 11 `x64` 与 `ARM64`，核心架构跨平台）。

> **Status** — Early development (`v0.0.1-beta.1`). The Windows build supports local library indexing, search, duplicate review, albums and metadata editing.

## Try a local library

Choose **Add Folder** on the empty timeline or in **Folders**. After the background scan, click a photo to open it. Use **Ctrl+F** to search. Removing a folder from Settings leaves the originals in place.

在空白时间轴或「文件夹」中选择「添加文件夹」。后台扫描完成后，单击照片即可查看，按 **Ctrl+F** 搜索。从设置中移除文件夹会保留原始文件。

Search metadata is populated when thumbnails are built. Embedded metadata reads are limited to 32 MiB per image. Large files use sampled hashes for duplicate candidates. Exact mode compares the complete files before recycling. Similar mode allows different images, so review each selection.

### Watch a local video / 播放本地视频

Click an MP4, MOV or M4V in the timeline, or pass the file to `albumen.exe`. Windows Media Foundation supplies the codecs. Click the video or press **Space** to pause or resume. Use the seek bar to jump, **M** to mute, **↑/↓** for volume, and **Loop** to repeat. **←/→** move between photos and videos when a slider is not focused. Minimizing pauses playback.

单击时间线里的 MP4、MOV 或 M4V，或用 `albumen.exe` 打开本地视频。可播放的编码取决于 Windows 已安装的解码器。点击画面或按**空格**暂停和继续，拖动进度条跳转，按 **M** 静音，按 **↑/↓** 调节音量，点击**循环**重复播放。滑块未获得焦点时，按 **←/→** 可在照片和视频之间切换。窗口最小化时会暂停播放。

---

## Core Goals

- **Phone-Gallery Experience, Desktop Respect:** Timeline (Year / Month / Day), folder browsing, manual albums, favorites, search, duplicate detection, Live/Motion Photos, and instant `< 300 ms` double-click viewing — **without ever moving or reorganizing your folders**.
- **Format & Color Fidelity:** Pure-Rust SIMD decoding for JPEG, PNG, WebP, and GIF; hardware-accelerated OS codecs (WIC / Media Foundation) for HEIF/HEIC, AVIF, and video; automatic embedded ICC (e.g. Display P3, Adobe RGB) to sRGB color management.
- **Safe EXIF Editing:** Verified atomic metadata write-back (temp file -> disk flush -> pixel-bitstream byte verification -> `ReplaceFileW`) plus dual-time travel timezone handling.
- **Cloud & External Drive Safe:** Never triggers accidental OneDrive/cloud bulk downloads during scanning; remembers external SSDs across drive-letter changes and keeps offline libraries browseable.
- **Tiny Footprint & Good Citizen:** `< 200 MB` working set on 100,000-photo libraries, `~0 %` idle CPU, native Light/Dark/High-Contrast themes, and background indexing throttled via Windows EcoQoS.
- **Strict Privacy:** **Zero telemetry.** Fully local storage (`%LOCALAPPDATA%\Albumen` or opt-in `portable.txt` mode). The only optional network request is checking GitHub Releases for updates.

---

## Building from Source

Prerequisites: Windows 10 22H2+ or Windows 11 with [rustup](https://rustup.rs/) and MSVC build tools (`rust-toolchain.toml` selects the pinned compiler automatically).

```powershell
# Run repository & lint checks
cargo xtask lint
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Run Albumen (or the M0 grid benchmark / headless core CLI)
cargo run -p albumen
cargo run --profile release-fast -p albumen -- --bench-grid
cargo run -p albumen-core-api --example gate2_cli -- --help
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for workspace architecture, safety rules, and development guidelines.

---

### Linux

The library, viewer, folder watching, albums, search and metadata editing work on Linux. Video playback and packages are not available yet.

```bash
# Arch / CachyOS. HEIF and AVIF need libheif at run time only.
sudo pacman -S --needed base-devel fontconfig openssl libheif
cargo build --release -p albumen
./target/release/albumen ~/Pictures/photo.heic
```

To open images with Albumen by default, choose **Settings → System Integration → Register Open With**, then **Default Apps**. **Remove System Integration** restores your previous default.

---

## License & Attribution

- Albumen source code is licensed under the [MIT License](LICENSE).
- UI built with [**Slint**](https://slint.dev/) under the Slint Royalty-Free Desktop License (*Made with Slint*).
