# Third-Party Notices & License Boundaries

## 1. Albumen Original Work

All original source code, documentation, scripts, and original assets created for **Albumen** are licensed under the **MIT License**. See [LICENSE](LICENSE) for the full text.

> Copyright (c) 2026 BillBlueInnit and Albumen contributors

The MIT License applies **only** to Albumen's own original work and does not replace or relicense any third-party library, transitive dependency, or external system component listed below.

---

## 2. UI Framework — Slint

Albumen uses [**Slint**](https://slint.dev/) (`slint` and `slint-build`, version `~1.19.1`). Slint is tri-licensed (`GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`).

Albumen elects the **Slint Royalty-Free Desktop License 2.0** (`LicenseRef-Slint-Royalty-free-2.0`), **not** GPL-3.0-only.

- *Made with Slint* — <https://slint.dev/>
- License reference: <https://slint.dev/terms-and-conditions>

---

## 3. Direct Third-Party Rust Dependencies

Licenses are enforced in CI via [`cargo-deny`](deny.toml). No GPL, AGPL, or LGPL crates are linked into Albumen binaries.

Versions below correspond to `[workspace.dependencies]` in [Cargo.toml](Cargo.toml).

| Crate | Version | SPDX License | Repository |
| --- | --- | --- | --- |
| `blake3` | `1.8.9` | `CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception` | <https://github.com/BLAKE3-team/BLAKE3> |
| `crossbeam-channel` | `0.5.17` | `MIT OR Apache-2.0` | <https://github.com/crossbeam-rs/crossbeam> |
| `futures-lite` | `2.7.0` | `Apache-2.0 OR MIT` | <https://github.com/smol-rs/futures-lite> |
| `gif` | `0.14.2` | `MIT OR Apache-2.0` | <https://github.com/image-rs/image-gif> |
| `image-webp` | `0.2.5` | `MIT OR Apache-2.0` | <https://github.com/image-rs/image-webp> |
| `img-parts` | `0.4.2` | `MIT OR Apache-2.0` | <https://github.com/paolobarbolini/img-parts> |
| `jiff` | `1.1.1` | `Unlicense OR MIT` | <https://github.com/BurntSushi/jiff> |
| `jpeg-decoder` | `0.3.2` | `MIT OR Apache-2.0` | <https://github.com/image-rs/jpeg-decoder> |
| `kamadak-exif` | `0.6.2` | `BSD-2-Clause` | <https://github.com/kamadak/exif-rs> |
| `libloading` | `0.8.9` | `ISC` | <https://github.com/nagisa/rust_libloading> |
| `moxcms` | `0.9.3` | `BSD-3-Clause OR Apache-2.0` | <https://github.com/awxkee/moxcms> |
| `mozjpeg-rs` | `0.10.0` | `BSD-3-Clause` | <https://github.com/imazen/mozjpeg-rs> |
| `png` | `0.18.1` | `MIT OR Apache-2.0` | <https://github.com/image-rs/image-png> |
| `quick-xml` | `0.41.0` | `MIT` | <https://github.com/tafia/quick-xml> |
| `raw-window-handle` | `0.6.2` | `MIT OR Apache-2.0 OR Zlib` | <https://github.com/rust-windowing/raw-window-handle> |
| `rayon` | `1.12.0` | `MIT OR Apache-2.0` | <https://github.com/rayon-rs/rayon> |
| `rusqlite` | `0.44.0` | `MIT` | <https://github.com/rusqlite/rusqlite> |
| `rustix` | `1.1.7` | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | <https://github.com/bytecodealliance/rustix> |
| `semver` | `1.0.28` | `MIT OR Apache-2.0` | <https://github.com/dtolnay/semver> |
| `serde` | `1.0.230` | `MIT OR Apache-2.0` | <https://github.com/serde-rs/serde> |
| `serde_json` | `1.0.157` | `MIT OR Apache-2.0` | <https://github.com/serde-rs/json> |
| `sha2` | `0.11.3` | `MIT OR Apache-2.0` | <https://github.com/RustCrypto/hashes> |
| `slint` / `slint-build` | `~1.19.1` | `LicenseRef-Slint-Royalty-free-2.0` (selected option) | <https://github.com/slint-ui/slint> |
| `slint-borderless` | `0.1.4` | `MIT` | <https://crates.io/crates/slint-borderless> |
| `tempfile` | `3.27.0` | `MIT OR Apache-2.0` | <https://github.com/Stebalien/tempfile> |
| `thiserror` | `2.0.24` | `MIT OR Apache-2.0` | <https://github.com/dtolnay/thiserror> |
| `toml` | `1.2.3` | `MIT OR Apache-2.0` | <https://github.com/toml-rs/toml> |
| `tracing` / `tracing-subscriber` | `0.1.45` / `0.3.24` | `MIT` | <https://github.com/tokio-rs/tracing> |
| `ureq` | `3.6.1` | `MIT OR Apache-2.0` | <https://github.com/algesten/ureq> |
| `wayland-client` / `wayland-protocols` | `0.31.15` / `0.32.13` | `MIT` | <https://github.com/smithay/wayland-rs> |
| `windows` / `windows-core` | `0.101.0` | `MIT OR Apache-2.0` | <https://github.com/microsoft/windows-rs> |
| `winresource` | `0.1.34` | `MIT` | <https://github.com/BenjaminRi/winresource> |
| `zbus` | `6.12.0` | `MIT` | <https://github.com/z-galaxy/zbus> |
| `zip` | `9.10.1` | `MIT` | <https://github.com/zip-rs/zip2> |
| `zune-jpeg` | `0.5.19` | `MIT OR Apache-2.0 OR Zlib` | <https://github.com/etemesi254/zune-image> |

Dev-only dependency note: `wayland-server` (`0.31.14`, `MIT`) is used exclusively in Linux integration tests and is not linked into release binaries.

---

## 4. Notable Embedded / Transitive Components

In addition to permissive Rust crates (`MIT`, `MIT-0`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `BSL-1.0`, `CC0-1.0`, `Unlicense`), the dependency graph includes:

- **SQLite** (via `rusqlite` with `bundled` / `libsqlite3-sys`): placed in the **Public Domain** (<https://www.sqlite.org/copyright.html>).
- **`webpki-root-certs`** (transitive dependency of `ureq`): **CDLA-Permissive-2.0** (Mozilla CA root certificate bundle).
- **Unicode & internationalization data** (transitive dependencies of Slint text layout/shaping): **`Unicode-3.0`** (e.g. `icu_*`, `unicode-*`). `vendor/icu_segmenter_data` is a copy without its dictionaries and keeps its license.
- **File-level copyleft crates** (if present transitively, allowed by `deny.toml`): **`MPL-2.0`**.

To inspect the exact resolved dependency graph and license compliance at any commit:

```bash
cargo deny check licenses
```

---

## 5. External Runtime Components & Patent Boundaries

Albumen intentionally does **not** bundle software HEVC (H.265), AV1, or AAC codec implementations (see [ADR 0003](docs/adr/0003-licensing-and-patent-boundaries.md)):

- **Windows:** HEIF/AVIF decoding and MP4/MOV/M4V video playback delegate to OS-provided **Windows Imaging Component (WIC)**, **Microsoft HEVC Video Extensions** (if installed by the user), and **Windows Media Foundation**.
- **Linux:** HEIF/AVIF decoding dynamically loads the distribution's **`libheif.so.1`** at run time via `libloading` only when opening such a file; `libheif` is neither linked at build time nor distributed with Albumen. Desktop integration uses standard **XDG Desktop Portals** over D-Bus.
- **Linux:** videos are played by the distribution's **GStreamer**, which is loaded in the same way when the first video needs it. Neither the library nor its plugins are linked or distributed.
- **macOS:** HEIF/AVIF decoding uses the system's **Image I/O** through the `objc2` bindings (`Zlib OR Apache-2.0 OR MIT`).
- **No proprietary fonts** are bundled in this repository or in release archives.

For complete license enforcement policy, see [deny.toml](deny.toml).
