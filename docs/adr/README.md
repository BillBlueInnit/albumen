# Architecture Decision Records (ADR)

> This decision log travels with the repository. Update the index when recording a decision.
> Each ADR records **Context**, **Decision**, **Consequences / Trade-offs**, **Enforcement**, and **Re-evaluation Triggers** so future contributors and AI coding agents know *why* constraints exist and *when* a decision may be revisited.

## Index

| ADR | Title | Status | Enforced By |
|-----|-------|--------|-------------|
| [0001](0001-product-scope-and-platform-priority.md) | Product Scope: Non-Destructive Local Library & Windows-First Roadmap | Accepted | Code review |
| [0002](0002-ui-framework-slint-femtovg.md) | UI Framework: Pure Rust + Slint (Fluent Style, FemtoVG Renderer) | Accepted (M0 Gate) | `xtask lint` (`skia-bindings` banned) |
| [0003](0003-licensing-and-patent-boundaries.md) | Licensing: MIT Source, Slint Royalty-Free, No GPL, OS Patent Codecs | Accepted | `deny.toml`, `xtask lint` |
| [0004](0004-compile-time-budget-and-build-hygiene.md) | Fast Compile Budget (< 5 s Incremental) & No Source-Built C/C++ | Accepted | `.cargo/config.toml`, `Cargo.toml`, `xtask lint` |
| [0005](0005-narrow-waist-workspace-architecture.md) | Narrow-Waist Workspace: `app` Depends Only on `core-api` | Accepted | `xtask lint` |
| [0006](0006-tiered-file-discovery-and-ntfs-strategy.md) | Tiered File Discovery: Unprivileged Walk/Watch + Optional v1.x MFT/USN Service | Accepted | Architecture boundary |
| [0007](0007-cloud-placeholders-and-removable-volumes.md) | Cloud Placeholders (Zero Auto-Hydration) & Volume-Tracked Offline Drives | Accepted | `albumen-scan` tests |
| [0008](0008-hybrid-image-decoding-pipeline.md) | Hybrid Image Decoding: Pure Rust for Common Formats, OS Codecs for HEIF/AVIF/RAW | Accepted | `xtask lint` |
| [0009](0009-safe-tiered-metadata-writing.md) | Tiered Metadata Write-Back: Temp + Fsync + Pixel Verification + `ReplaceFileW` | Accepted | `clippy.toml`, round-trip CI |
| [0010](0010-dual-sqlite-and-thumbnail-pack-storage.md) | Storage Split: `library.db` vs `index.db`, BLAKE3 Identity, 256 MB Thumbnail Packs | Accepted | `albumen-db` / `albumen-thumb` |
| [0011](0011-dual-time-model-and-timezone-resolution.md) | Dual-Time Model: Local Wall-Clock Grouping + UTC Ordering + Trust Chain | Accepted | `albumen-model` types |
| [0012](0012-concurrency-jobs-and-poison-file-isolation.md) | Single-Process Threading, No Async Runtime, 3-Lane Jobs & Poison-File Journal | Accepted | `deny.toml`, `xtask lint` |
| [0013](0013-video-and-live-photo-os-media-backend.md) | Video & Live/Motion Photos via OS Media Frameworks (`IMFMediaEngine`) | Accepted | `xtask lint` (`ffmpeg`/`mpv` banned) |
| [0014](0014-color-management-roadmap.md) | Color Management: Embedded ICC to sRGB (`moxcms`) First, Wide-Gamut/HDR Later | Accepted | `albumen-thumb` pipeline |
| [0015](0015-theme-dark-mode-and-color-lint.md) | Theme & Dark Mode: Live System Sync, DWM/Mica & Single `theme.slint` Token Source | Accepted | `xtask lint` |
| [0016](0016-data-layout-portable-mode-and-shell-integration.md) | Data Layout (`%LOCALAPPDATA%` or next to the program), Reversible HKCU & Fast Viewer IPC | Accepted | Integration tests |
| [0017](0017-distribution-and-manual-confirm-updater.md) | Unsigned GitHub Portable Zip & Manual-Confirm In-Place Updater (`ureq` + `semver`) | Accepted | `xtask lint`, unit tests |
| [0018](0018-versioning-ci-and-schema-downgrade-protection.md) | Trunk PR Workflow, Pinned Toolchain, `git-cliff` & DB Downgrade Protection | Accepted | `.github/workflows/ci.yml` |
| [0019](0019-testing-corpus-fuzzing-and-benchmarks.md) | Layered Testing: `exiftool` Round-Trips, External Sample Corpus, Fuzzing & 100k Bench | Accepted | CI workflows |
| [0020](0020-zero-telemetry-and-local-crash-diagnostics.md) | Zero Telemetry, Redacted Local Logs, Native Minidumps & Release PDB Archiving | Accepted | Code review & release CI |
| [0021](0021-performance-budgets-and-ecoqos.md) | Quantified Resource Budgets (< 300 ms, ~0 % Idle, < 200 MB) & Background EcoQoS | Accepted | Benchmark gates |
| [0022](0022-unsafe-isolation-and-windows-target-baseline.md) | `unsafe` Isolated to `platform-win` & Win10 22H2+ / Win11 (x64 + ARM64) Baseline | Accepted | `xtask lint`, `Cargo.toml` lints |
| [0023](0023-localization-and-accessibility.md) | Localization via Slint `@tr()` + `.po` (No ICU4X) & AccessKit UIA Rules | Accepted | Code review |
| [0024](0024-linux-desktop-backend.md) | Linux: System `libheif` and GStreamer, XDG Portals, Single Instance & File Associations | Accepted | `xtask lint`, CI (Ubuntu) |
| [0025](0025-macos-desktop-backend.md) | macOS on Apple Silicon: Image I/O, AVFoundation, Finder and Unified Title Bar | Accepted (experimental) | `xtask lint`, CI (macOS) |
