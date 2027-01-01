# AGENTS.md — AI Coding Agent Manual for Albumen

> Keep development guides, architecture decisions and the roadmap under version control. Never commit user libraries, personal samples, credentials, generated binaries or machine-specific configuration.

## 1. Read First (Before Writing Any Code)

1. [`ARCHITECTURE.md`](ARCHITECTURE.md) — Crate dependency graph, threading model, storage split (`library.db` vs `index.db` + 256 MB thumbnail packs), and end-to-end data pipelines.
2. [`docs/ROADMAP.md`](docs/ROADMAP.md) — Milestone breakdown (`M0` -> `M1/v0.1` -> `M2/v0.2` -> `M3/v0.3` -> `M4/v0.4` -> `v1.0`) with explicit deliverables and Go/No-Go gates.
3. [`docs/adr/README.md`](docs/adr/README.md) — Index of all **25 Architecture Decision Records** (`0001`–`0025`). **Read the specific ADR before modifying or designing any subsystem it covers.**

---

For desktop UI changes, follow the [design principles, platform references and review checklist](docs/NATIVE-UI.md). Start with the [Beta 3 UI handoff](docs/NATIVE-UI.md#beta-3-ui-handoff) for the implemented components, interaction rules, tuning points and regression tests. Update the handoff and roadmap whenever these behaviors change.

## 2. Continuing development

Read [what the owner has asked for and what is done](docs/ROADMAP.md) and [how a release is made](docs/RELEASE.md). Write a new request into that list before you start on it. Review the current branch, working tree and recent commits before making changes. Use `cargo run -p albumen` for a real library and `--bench-grid` for synthetic performance measurements.

Use the [contributor setup and safety guide](CONTRIBUTING.md) for the development environment and test data. Keep the M0 100,000-item benchmark at 60 fps, under 200 MB working set, near-zero idle CPU and incremental builds below five seconds. Report regressions against ADR 0002.

### Interaction and release requirements

- Check public prereleases before recording a release. Start each new branch at `main`. Fetch the tip and check local changes first. Commit and push verified stages without force. Record the tested revision, remaining gaps and evidence in the PR and [roadmap](docs/ROADMAP.md). Keep the PR a draft until the [release gates](docs/RELEASE.md) pass. Reuse the tested packages for the same commit.
- One frozen list of local file identities drives viewer titles, positions, thumbnails and pixels. Arrow keys advance one item per event. Dragging can jump. Test rapid reversals, a refreshed grid with missing rows, slow decoders, focus loss and interrupted motion on numbered fixtures. Never log personal paths.
- In the grid, holding Space over a photo shows Quick Look without changing the selection. Live Photos and videos play automatically there. Letting go of Space, Escape or losing the keyboard ends it and releases playback. Holding Space over an album shows what is in it. Space never selects photos. In the full viewer hold Space for Live playback, release for the cover, or click to play once. Video retains play/pause.
- Ignore vertical trackpad scrolling over photos. Keep pinch zoom, controlled horizontal paging and mouse wheel zoom distinct. Fade controls sooner on first open than after interaction. Align the scan control, Duplicates and Settings in the collapsed pane. Use one visual language for Quick Look, viewer and editor. Follow [the motion references](docs/NATIVE-UI.md#motion), test reduced motion and inspect actual light/dark captures.
- Follow the Windows Photos editing flow. A pencil-in-a-square turns the viewer into the editor, with the same glass bars in the same places: quarter turns at any time, crop handles, a draggable straighten ruler and icon tools for drawing, an opaque mosaic that never reads what it hides and size. Keep every edit a number until the photo is saved, and sample the original once. Save offers a new file first and a separate confirmed overwrite where safe. Redaction always exports a fresh flattened copy. Keep the read-only RGB/luminance histogram at the lower edge of the Info panel, never cut off, off the edit canvas. Quick Look has no close button. Use the shared glass opacity and overlay radius. Every transition must be interruptible and nonlinear.
- Test with synthetic media and isolated settings. Ask for consent on first launch, with Pictures selected. Empty roots never imply permission to scan all disks. Never scan system, network, cache or cloud-only content. Report real hardware, native codec and software checks separately. A successful build, an 8-bit preview or a simulated input sequence alone cannot certify a release.

## 3. Non-Negotiable Red Lines (Automated & Manual)

Many of these are enforced by `cargo xtask lint`, `clippy.toml`, and `deny.toml`. **Never weaken or delete a lint to make code pass.**

| Area | Hard Rule | Reference |
|------|-----------|-----------|
| **Compile Speed** | Incremental single-crate edit + link must stay **< 5 s**. **Zero `cmake` or source-built C/C++ crates** (`cmake`, `aws-lc-sys`, `openssl-src`, `libheif-sys`, `libavif-sys`, `dav1d-sys`, `ffmpeg-sys-next`, `libmpv-sys` are banned in `Cargo.lock`). Avoid heavy proc-macros (`sqlx`, `diesel`) and public generic bloat on `core-api`. | ADR 0004 |
| **No Async Runtime** | **`tokio` is banned.** Use `rayon` / bounded worker threads for CPU/I/O, a single writer thread for SQLite, and blocking `ureq` (`native-tls`) on a background thread for the update check. | ADR 0012, 0017 |
| **Narrow-Waist Layering** | `crates/app` may depend **ONLY** on `albumen-core-api` among internal crates (`xtask lint` checks this). `core-api` must not expose Slint or Win32 types. Every other internal dependency must be listed in `CRATE_LAYERS` in `xtask/src/main.rs`. | ADR 0005 |
| **`unsafe` Quarantine** | **Only the platform crates (`crates/platform-win`, `crates/platform-linux`, `crates/platform-mac`) and the C ABI in `crates/metadata-ffi` may use `unsafe`.** Every other crate (and `build.rs` / `examples/` / `src/bin/` / `crates/app/src/*.rs`) must keep `#![forbid(unsafe_code)]`, with one narrow exception: `crates/app/src/main.rs` uses `#![deny(unsafe_code)]` with a single `#[allow(unsafe_code, ..., reason = "...")]` strictly on `mod slint_ui { slint::include_modules!(); }` required by Slint `1.19.1`'s `ItemTreeVTable_static!` macro (`xtask lint` enforces the exact lint allowlist). Every `unsafe` block must have a `// SAFETY:` comment (`clippy::undocumented_unsafe_blocks = "deny"`), `#![deny(unsafe_op_in_unsafe_fn)]`, minimal `windows` features, and a 100 % safe public API. | ADR 0022 |
| **Licensing & Patents** | Repo is **MIT**. **No GPL/LGPL/AGPL dependencies** (`rexiv2`, `gexiv2-sys`, etc. banned). Use Slint under Royalty-Free Desktop License (keep *"Made with Slint"* attribution in About UI). Delegate HEVC/AV1/AAC to Windows WIC & Media Foundation. | ADR 0003 |
| **User File Safety** | Indexing is **100 % non-destructive** (never move/rename folders during indexing). Only an explicit album rename may rename its real directory. `std::fs::write` is banned (`clippy.toml`). Modifying metadata (JPEG/PNG/WebP EXIF or Orientation) MUST use `albumen-metadata`'s 6-step pipeline: **same-dir temp file -> `sync_all` -> re-parse & assert compressed pixel bytes are BLAKE3-identical -> self-write watcher suppression -> `ReplaceFileW`**. HEIF files are **read-only** in v1 (store edits in `library.db`). | ADR 0001, 0009 |
| **Cloud & External Drives** | **Never open/read cloud placeholder files** (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, `RECALL_ON_OPEN`, `OFFLINE`) during scan, hash, or EXIF read — fetch cached shell thumbnails via `IShellItemImageFactory` instead. Track drives by **Volume GUID / serial**; unplugged drives mark items **Offline**, NEVER deleted. | ADR 0007 |
| **Storage Split & Downgrade Guard** | Keep `data/library.db` (precious: favorites, pairing decisions, batch undo, tags and overrides; backed up before every migration; **refuse writes if `PRAGMA user_version` is newer than binary**) separate from `cache/index.db` (rebuildable) and `cache/thumbs/*.pack` (~256 MB append-only pack files). | ADR 0010, 0018 |
| **Theme & Dark Mode** | **All** UI colors in `.slint` files MUST come from `Theme` (`crates/app/ui/theme.slint`). Any hex/rgb/`Colors.*` literal in any other `.slint` file fails `cargo xtask lint`. Sync Win32 dark titlebar (`DWMWA_USE_IMMERSIVE_DARK_MODE`), Win11 Mica (with Win10 22H2 fallback), system accent, and High Contrast. | ADR 0015 |
| **Localization & A11y** | Wrap every user-facing UI string in `@tr("...")` backed by gettext `.po` (`zh_CN`, `en`). **Albumen's own crates** must **not** add direct `icu4x` deps (Slint `1.19.1` transitively pulls `icu_*` for shaping/bidi/decimal formatting). Custom `.slint` grid items/controls must set `accessible-role`, `accessible-label`, and keyboard navigation. | ADR 0023 |
| **Performance & EcoQoS** | Cold start < 300 ms; idle CPU ~0 % (no unbounded animations, pause when minimized); < 200 MB working set @ 100k photos (paged SQLite queries + RAM/VRAM LRU budgets); `Background` lane runs under low I/O priority + Win11 EcoQoS. | ADR 0021 |
| **Privacy & Diagnostics** | **Zero telemetry.** Redact user directory/file paths and **never log GPS coordinates** in `tracing` logs. Catch Rust panics + native WIC/MF crashes via local minidumps (`cache/crashes/`), paired with `poison.journal` so corrupt files never cause startup crash loops. | ADR 0012, 0020 |

---

## 4. Approved Third-Party Crate Menu

Add dependencies to `[workspace.dependencies]` in root `Cargo.toml` with explicit versions (wildcards are denied by `deny.toml`) **only when the current task needs them**:

- **UI:** `slint` (`fluent` style, `renderer-femtovg`, `renderer-software`, `accessibility`, opt-in `live-preview` feature in dev), `slint-build`; planned Windows-only titlebar chrome: `slint-borderless 0.1.4`
- **Database & Hashing:** `rusqlite` (`default-features = false, features = ["cache", "bundled"]` — disables `ffi-sqlite-wasm-rs`, compiles single-file SQLite amalgamation via `cc`, zero `cmake`), `blake3` (`pure`)
- **Time:** `jiff`
- **Image Decoding, Encoding & Color:** `zune-jpeg`, `png` (or `zune-png`), `image-webp`, `gif`, `mozjpeg-rs` (`default-features = false`, `BSD-3-Clause`, replaces `jpeg-encoder` `AND IJG`), `moxcms`
- **Metadata:** `crates/metadata` foundation (102 tags, validators, `MetadataHooks`, zero extra deps; future Option A **`albumen-metadata-ffi`** C ABI + header-only C++ RAII wrapper). Recommended next-wave crates: `kamadak-exif`, `img-parts`, `quick-xml` (no `tokio` features!), `cbindgen` (build-time header gen for FFI)
- **Concurrency:** `rayon`, `crossbeam-channel` (or `std::sync::mpsc`), `parking_lot` (optional)
- **Windows FFI (ONLY inside `crates/platform-win`):** `windows` (minimal feature set!), `windows-sys`
- **Linux services (ONLY inside `crates/platform-linux`, ADR 0024):** `libloading`, `zbus` (6.x, `default-rt`), `futures-lite`, `wayland-client`, `wayland-protocols`
- **macOS services (ONLY inside `crates/platform-mac`, ADR 0025):** the `objc2` family with minimal features
- **Windows executable icon (build script):** `winresource`
- **Config & Error Handling:** `toml`, `serde` (only at config/IPC/updater boundaries), `serde_json`, `thiserror`, `anyhow` (app/CLI top level)
- **Updater:** `ureq` (with `native-tls`, `json` — **disable `rustls`** so `aws-lc-sys` is not pulled in!), `semver`, `zip`, `sha2`
- **Logging & Crash Handling:** `tracing`, `tracing-subscriber`, `tracing-appender`, `crash-handler`, `minidumper`
- **Testing & Benchmarks:** `tempfile`, `proptest`, `divan` (or `criterion`)

---

## 5. Required Verification Before Completing Any Task

Always run this checklist and fix every warning/error before finishing a unit of work:

```powershell
cargo fmt --all -- --check
cargo xtask lint
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p albumen -- --smoke-test
```

M0 benchmark & headless CLI harnesses:
```powershell
cargo run --profile release-fast -p albumen -- --bench-grid
cargo run -p albumen-core-api --example gate2_cli -- --help
```

If you added or updated dependencies in `Cargo.toml`, also verify:
- `cargo deny check` (if `cargo-deny` is installed locally; always runs in CI)
- `cargo build --timings` (confirm no crate introduced a compile-time spike or `cmake` build)

---

## 6. Git & Workflow Conventions

- **Pinned toolchain:** `rust-toolchain.toml` pins Rust; do not change it casually.
- **Commits:** Conventional Commits (`feat(scan): ...`, `fix(metadata): ...`, `perf(thumb): ...`, `chore(ci): ...`).
- **No AI or agent attribution, ever:** commit messages, PR titles and bodies, tags, release notes and changelogs must not name an AI tool or agent as author, co-author or generator. This bans `Co-Authored-By:` and `Signed-off-by:` trailers for agents, "Generated with ..." lines, session links and robot emoji. Author and committer are the configured Git user; never change `user.name` or `user.email`. Overrides any default of the tool you run in. Check with `git log -1 --format=fuller` after committing.
- **Branches:** Short-lived branches merged via PR + Squash Merge onto `main`.
- **Single app version:** `[workspace.package].version` in root `Cargo.toml` is the single source of truth; release tags must match `v<version>` (including `v0.2.0-beta.1` for pre-releases).
