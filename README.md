# Albumen

[简体中文](README.zh-CN.md) · [Download](https://github.com/BillBlueInnit/albumen/releases) · [Report an issue](https://github.com/BillBlueInnit/albumen/issues)

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml) [![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A lightweight, local photo library and fast image viewer built with Rust and Slint. Albumen indexes the folders you choose, leaves originals in place, and works offline without an account. No telemetry. Confirm the folder before the first scan or choose Later.

## Features

- Timeline, search, favorites and albums that map directly to folders on disk. Renaming an album renames its folder.
- Fast browsing and zooming for high-resolution photos, embedded color profiles and SDR display conversion.
- Image viewing and video playback, Live Photos with reliable pairing and manual review, exact and similar duplicate detection.
- EXIF/XMP metadata editing, batch edits with undo, and basic photo editing including crop, resize, draw and permanent redaction. Save a copy by default.
- Portable mode, offline drive support and cloud placeholders that are not downloaded during indexing.

## Download

Early beta. Windows is the primary platform. Linux is supported, and macOS remains experimental.

| Platform | Package | Requirements |
| --- | --- | --- |
| Windows x64 / ARM64 / x86 | `.zip` | Windows 10 22H2+ or 11 |
| Linux x64 | `.deb`, `.rpm`, `.pkg.tar.zst`, `.tar.gz` | glibc 2.35+ |
| macOS ARM64 | `.zip` | macOS 13+, Apple silicon |

Get the package for your system from [Releases](https://github.com/BillBlueInnit/albumen/releases). On Windows, extract and run `albumen.exe`. On macOS, move `Albumen.app` to Applications. The app is not notarized and may need approval in Privacy & Security.

JPEG, PNG, WebP and GIF use Rust decoders. HEIF/HEIC and AVIF use OS codecs (optional libheif on Linux). Video plays inside Albumen through Media Foundation (Windows), GStreamer (Linux) or AVFoundation (macOS). No bundled FFmpeg. AVFoundation is experimental. The shared viewer currently outputs SDR, including on HDR displays.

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
