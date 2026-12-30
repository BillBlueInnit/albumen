# Albumen

[简体中文](README.zh-CN.md) · [Download](https://github.com/BillBlueInnit/albumen/releases) · [Report an issue](https://github.com/BillBlueInnit/albumen/issues)

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml) [![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A local photo library and viewer built with Rust and Slint. Albumen works offline without an account or telemetry. Indexing leaves originals in place.

On first launch the timeline is empty. **Start indexing** asks for permission to scan local disks, including connected removable drives. Cancel leaves the configuration untouched. To limit scanning to selected folders, add them in Settings. Removing the last folder requires confirmation before the scope expands.

## Features

- Timeline, search, favorites and albums that map directly to folders on disk. Renaming an album renames its folder.
- Click to open a photo. Use Ctrl/Cmd or selection mode for multiple items. Press Space over a thumbnail for Quick View and press Space or Escape to return. Videos and Live Photos start automatically in Quick View.
- Use the arrow keys or swipe horizontally to browse. Pinch to zoom. In the full viewer hold Space to play a Live Photo or click its play button once. Release Space to return to the still.
- Image viewing and video playback, Live Photos with reliable pairing and manual review, exact and similar duplicate detection.
- EXIF/XMP editing and batch undo. Info shows a read-only RGB and luminance histogram. Crop, straighten, rotate, resize, draw or redact in the editor. Save a copy or explicitly confirm replacement when available. Redaction exports a flattened PNG copy.
- Portable mode, offline drive support and cloud placeholders that are not downloaded during indexing.

## Download

Early beta. Windows is the primary platform. Linux is supported, and macOS remains experimental.

| Platform | Package | Requirements |
| --- | --- | --- |
| Windows x64 / ARM64 / x86 | `.zip` | Windows 10 22H2+ or 11 |
| Linux x64 | `.deb`, `.rpm`, `.pkg.tar.zst`, `.tar.gz` | glibc 2.35+ |
| macOS ARM64 | `.zip` | macOS 13+, Apple silicon |

Get the package for your system from [Releases](https://github.com/BillBlueInnit/albumen/releases). On Windows, extract and run `albumen.exe`. On macOS, move `Albumen.app` to Applications. The app is not notarized and may need approval in Privacy & Security.

JPEG, PNG, WebP and GIF use Rust decoders. HEIF/HEIC and AVIF use OS codecs (optional libheif on Linux). Playback uses Media Foundation on Windows, GStreamer on Linux and experimental AVFoundation on macOS. Native codecs determine H.264 and HEVC availability. No FFmpeg or libmpv is bundled. The shared 8-bit viewer can convert ICC profiles for SDR. It outputs SDR even on HDR displays.

## Build

Install [rustup](https://rustup.rs/). Windows needs MSVC Build Tools. Linux needs a C compiler, pkg-config, fontconfig and OpenSSL development headers. The repository pins the Rust toolchain.

```sh
cargo run -p albumen
cargo build --release --locked -p albumen
cargo test --workspace --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for development and testing, [ARCHITECTURE.md](ARCHITECTURE.md) for internals, and the [roadmap](docs/ROADMAP.md) for current work.

## License

MIT for Albumen's own code and assets. Slint is used under the Royalty-Free Desktop License 2.0 (Made with Slint). See [third-party notices](THIRD_PARTY_NOTICES.md) for dependencies and codec licensing.
