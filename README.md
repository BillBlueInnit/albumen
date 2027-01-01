# Albumen

[简体中文](README.zh-CN.md) · [Download](https://github.com/BillBlueInnit/albumen/releases) · [Report an issue](https://github.com/BillBlueInnit/albumen/issues)

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml) [![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A local photo library and image viewer built with Rust and Slint for **Windows and Linux** (plus experimental macOS builds). Albumen works offline with no account and no telemetry. Indexing never moves, renames, or uploads your originals.

## Screenshots

Screenshots use synthetic photos only. See [`docs/images/`](docs/images/README.md) for the files.

| Library (light) | Library (dark) |
| --- | --- |
| ![Albumen timeline in light mode](docs/images/home-light.png) | ![Albumen timeline in dark mode](docs/images/home-dark.png) |

| Viewer | Quick Look |
| --- | --- |
| ![Photo viewer](docs/images/viewer-dark.png) | ![A quick look at a photo while Space is held](docs/images/quick-look.png) |

## Download

Early beta. **Windows and Linux** are supported together; **macOS** is experimental.

| Platform | Package | Requirements | Notes |
| --- | --- | --- | --- |
| Windows x64 / ARM64 / x86 | `.zip` | Windows 10 22H2+ or 11 | Unsigned executable; SmartScreen may prompt |
| Linux x64 | `.deb`, `.rpm`, `.pkg.tar.zst`, `.tar.gz` | glibc 2.35+ | Optional system `libheif` for HEIF/HEIC |
| macOS ARM64 | `.zip` | macOS 13+, Apple silicon | Experimental; not notarized |

Get packages from [Releases](https://github.com/BillBlueInnit/albumen/releases).

- **Windows:** extract the zip and run `albumen.exe`. Because the binary is not code-signed, Windows SmartScreen may ask before the first launch.
- **Linux:** install `.deb` / `.rpm` / `.pkg.tar.zst` for menu entries and "Open with", or unpack `.tar.gz` to run standalone.
- **macOS:** move `Albumen.app` to Applications. Because the app is not notarized, macOS may require approval in Privacy & Security.

## First launch

On first launch, confirm **Pictures Folder** to scan the system Pictures folder, choose another folder or explicitly select **All Local Drives**. All drives includes connected removable storage and may show photos from other apps. **Not Now** saves no permission and starts no scan. Choose **Start scanning** to reopen the prompt.

Upgrading from an older all-drive library narrows the scope to Pictures once. Custom folders, originals and favorites stay intact. If Pictures is unavailable, choose a folder. Removing the last folder stops scanning. In **Settings**, use **Add Folder** to enter an absolute local path or browse, or **Scan scope** to replace the folder list. Hidden files, hidden folders and folders containing a .nomedia file are skipped by default. Change this under skipped folders. Documents and messaging folders are optional exclusions.

**Clear Cache** keeps preferences, favorites and offline photo records. It rebuilds thumbnails once for available photos even when automatic scanning is off. **Reset App…** removes the active library index, favorites, pairing choices, undo history, settings and cache after confirmation. Albumen closes and asks for permission again on the next launch. Originals and parked libraries stay in place.

Albums map directly to folders on disk. Renaming an album renames its real folder.

## Features

- Timeline, search, favorites, and folder-backed albums.
- Single click opens a photo; Ctrl/Cmd or selection mode selects multiple items.
- Hold **Space** over a thumbnail for **Quick Look** (videos and Live Photos play automatically). Let go and it is gone, with your selection and scroll position unchanged. Over an album, it shows what is inside.
- Arrow keys or horizontal trackpad swipe browse; pinch zooms. In the full viewer, hold Space to play a Live Photo and release to return to the still, or click the Live button to play once.
- On Windows, hover over an uncovered thumbnail or album in an inactive window, then hold Space briefly. The foreground app also receives Space. Accidental triggers are possible.
- **← / →** browse photos and videos. Tap **Space** in a video to play or pause. Hold for temporary 3× playback. Release to restore the previous speed and playback state. The speed menu offers 0.5× to 2×. Available speeds depend on the system codec.
- Video playback, Live Photos and Motion Photos, exact and similar duplicate review.
- EXIF/XMP metadata editing, batch updates with undo, and a read-only RGB/luminance histogram in Info.
- Full-page editor with crop handles, straighten ruler, rotation, resize, drawing, and a mosaic that cannot be undone (always exported as a flattened PNG copy). Save offers a copy first; replacing an original requires separate confirmation where supported.
- Portable mode, offline drive preservation, and cloud placeholders that are not downloaded during indexing.

## Formats and limitations

- JPEG, PNG, WebP, and GIF use Rust decoders. HEIF/HEIC and AVIF use OS codecs (optional `libheif` on Linux).
- Video playback uses Media Foundation on Windows, GStreamer on Linux, and experimental AVFoundation on macOS. H.264 and HEVC support depends on installed system codecs. No FFmpeg or libmpv is bundled.
- **HDR photos** (PQ, HLG, Ultra HDR and Apple gain maps) show their highlights on screens with HDR turned on: Windows 10 and newer, macOS 14 and newer, and Wayland compositors with `color-management-v1`. Everywhere else they are SDR. Gain maps in HEIC files are not read on Windows yet. This has not been verified on a real HDR screen.
- **HEIF files are read-only** for in-place metadata edits; edits are stored in the library database instead.

## Build from source

Install [rustup](https://rustup.rs/). Windows needs MSVC Build Tools. Linux needs a C compiler, `pkg-config`, `fontconfig`, and OpenSSL development headers (`libheif` is optional at run time). The repository pins the Rust toolchain via [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
cargo run -p albumen
cargo build --release --locked -p albumen
cargo test --workspace --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup and checks, [ARCHITECTURE.md](ARCHITECTURE.md) for internals, [docs/RELEASE.md](docs/RELEASE.md) for packaging and release gates, and [docs/ROADMAP.md](docs/ROADMAP.md) for current progress.

## License

MIT for Albumen's own code and assets. Slint is used under the Royalty-Free Desktop License 2.0 (Made with Slint). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for dependency and codec licensing.
