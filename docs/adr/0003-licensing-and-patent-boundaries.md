# ADR 0003: Licensing & Patent Boundaries

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Photo software touches private personal media; open source builds user trust and attracts camera-sample contributions.
2. **Copyleft contamination:** Popular media libraries (`exiv2`/`gexiv2`, `x265`, GPL builds of `FFmpeg`, Slint's GPLv3 option) would force the entire binary under GPL, conflicting with an MIT license.
3. **Codec patent minefield:** Bundling software HEVC (H.265) or AAC decoders (`libde265`, `FFmpeg`) creates patent-royalty exposure even in free distributions.

## Decision
1. License Albumen's own code under **MIT** (`LICENSE`).
2. Use Slint under its **Royalty-Free Desktop License** (`LicenseRef-Slint-Royalty-free-2.0`): display the required *"Made with Slint"* attribution notice and link in the app's About dialog and release documentation.
3. Enforce permissive-only third-party crate licenses via **`cargo-deny` (`deny.toml`)** in CI (MIT, Apache-2.0, BSD, ISC, Zlib, MPL-2.0, Unicode-3.0). Ban `rexiv2` / `gexiv2-sys` / GPL crates in both `deny.toml` and `xtask lint`.
4. **Never bundle HEVC/AV1/AAC codec implementations.** Delegate HEIF/AVIF image decoding and MP4/MOV video playback to OS codecs (Windows WIC + Microsoft HEVC Video Extensions, Media Foundation; macOS ImageIO/AVFoundation; Linux user-installed system `libheif`/GStreamer).

## Consequences
- Clean MIT repository with zero bundled patent-encumbered codecs.
- Users on fresh Windows installs without the Microsoft HEVC extension receive a clear in-app prompt explaining how to install it from Microsoft Store.

## Re-evaluation Triggers
- Whenever adding a new dependency or changing Slint major versions, verify `cargo deny check licenses` passes.
