# Albumen

**Albumen** is a fast, low-overhead, non-destructive desktop photo library and quick image viewer built with **Rust** and **Slint** (Windows 10 22H2+ & Windows 11, `x64` & `ARM64`, with cross-platform architecture designed for macOS and Linux).

**Albumen** 是一款追求低占用、高性能、非侵入式的桌面本地相册与快速看图工具（纯 Rust + Slint 构建，优先支持 Windows 10 22H2+ / Windows 11 `x64` 与 `ARM64`，核心架构跨平台）。

> **Status:** Early active development (`v0.0.1` — Milestone M0 Gate 1 & Gate 2 prototypes implemented; hardening & CI sign-off in progress).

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

## License & Attribution

- Albumen source code is licensed under the [MIT License](LICENSE).
- UI built with [**Slint**](https://slint.dev/) under the Slint Royalty-Free Desktop License (*Made with Slint*).
