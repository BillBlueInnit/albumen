# ADR 0004: Fast Compile Budget (< 5 s Incremental) & Build Hygiene

- **Status:** Accepted (Hard Constraint)
- **Date:** 2026-12-27

## Context & Pitfalls
Slow Rust compile times kill solo-project momentum. In desktop media apps, four culprits dominate build times:
1. Compiling `.slint` or UI Rust code on every tiny visual tweak.
2. Source-compiled C/C++ `-sys` crates (`cmake`, `libheif-sys`, `dav1d-sys`, `ffmpeg-sys-next`, `aws-lc-sys`, `openssl-src`) causing multi-minute clean builds and fragile Windows toolchain setup.
3. Heavy proc-macros / async monomorphization (`tokio`, `sqlx`, `diesel`) and broad `windows` crate feature flags propagating across the crate graph.
4. MSVC `link.exe` + full PDB generation + Windows Defender scanning `target/`.

## Decision
1. **Hard Budgets:**
   - Single-crate incremental edit + link: **< 5 seconds**.
   - Clean workspace dev build (warm cargo cache): **< 3 minutes**.
2. **UI Hot Reload (Opt-in):** Keep `SLINT_LIVE_PREVIEW=1` commented out in `.cargo/config.toml` because `slint-build` emits `live_preview` glue whenever the env var is set (which requires `--features live-preview` and would break default builds). For `.slint` hot-reload without recompiling Rust, run:
   ```powershell
   $env:SLINT_LIVE_PREVIEW = "1"; cargo run -p albumen --features live-preview
   ```
3. **Zero `cmake` / Source-Built C++:** Ban `cmake`, `aws-lc-sys`, `openssl-src`, `libheif-sys`, `libavif-sys`, `dav1d-sys`, `ffmpeg-sys-next`, `libmpv-sys`, and `lcms2-sys` in `xtask lint`.
   - **SQLite (`rusqlite = "0.44.0"`):** Disable default features (which enable `ffi-sqlite-wasm-rs` / `bundled-wasm`) and use `features = ["cache", "bundled"]` (single-file C amalgamation via `cc`, zero `cmake`). In M0 `release-fast --timings` profiling, `libsqlite3-sys` accounted for ~52.9 s of the ~102.5 s clean build — revisit `winsqlite3` if clean-build budget becomes a bottleneck.
   - **JPEG thumbnail encoding (`mozjpeg-rs = "0.10.0"`):** Use pure-Rust `mozjpeg-rs` (`default-features = false`, `BSD-3-Clause`) instead of `jpeg-encoder` `0.7.1` (which carries `AND IJG`, not listed in `deny.toml`).
4. **Toolchain & Profile Tuning (`Cargo.toml`, `.cargo/config.toml`):**
   - Use **`rust-lld.exe`** linker on `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`.
   - `[profile.dev]`: `debug = "line-tables-only"`.
   - `[profile.dev.package."*"]`: `opt-level = 2`, `debug = false` (compile third-party decoders once with SIMD speed so debug builds stay usable without slowing incremental edits to our crates).
   - Keep `lto = "fat"` and `codegen-units = 1` strictly in `[profile.release]` (CI), and provide `[profile.release-fast]` (`lto = false`, `incremental = true`) for local profiling.
   - Use `opt-level = "z"` by default in release builds. Give the thumbnail and decode crates, JPEG codecs and BLAKE3 `opt-level = 3` so the compiler can vectorize their hot loops. The overrides also affect benchmark binaries in those packages. Check the result from a size-optimized caller with `cargo run --release --locked -p albumen-core-api --example gate2_cli -- scan <photos> --thumbs --data <data> --cache <cache>` using a fresh temporary library for each run.
   - Before expanding the overrides, compare the same inputs and toolchain with `--release`, then check the executable and ZIP against the [recommended sizes](../RELEASE.md). Use `release-fast` for iteration only.
5. **Macro & Generic Discipline:** No `tokio`, no `sqlx`/`diesel`, minimal `serde` derives at crate boundaries, concrete types (not generics) on `core-api` public functions, and minimal `windows` feature list isolated inside `crates/platform-win`.
6. **Local Environment Recommendation:** Keep workspace and `target/` on a Windows 11 **Dev Drive (ReFS)** so Microsoft Defender uses asynchronous performance mode.

## Consequences
- Sub-5-second feedback loop preserved as the project grows over months.

## Re-evaluation Triggers
- Run `cargo build --timings` at the end of each milestone; any crate exceeding 3 s incremental compile must be split or de-genericized.
