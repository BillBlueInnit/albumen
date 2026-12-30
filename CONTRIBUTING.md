# Contributing to Albumen

Every official Windows release follows the [release requirements and checklist](docs/RELEASE.md).

Thanks for your interest in contributing to **Albumen**! Because photo libraries hold irreplaceable personal memories, Albumen enforces strict automated rules around **file safety, privacy, performance, and compile times**.

---

## 1. Development Environment

- **Supported Baselines (Windows & Linux):** Windows 10 22H2 (build 19045+) or Windows 11 (`x86_64`, `aarch64`, and `x86`), and Linux `x86_64` with glibc 2.35+. macOS ARM64 (`13+`) is experimental.
- **Rust Toolchain:** Managed automatically via [`rust-toolchain.toml`](rust-toolchain.toml). Install [rustup](https://rustup.rs/) and Cargo will pick the exact pinned compiler, `rustfmt`, and `clippy`.
- **Linux:** a C compiler, `pkg-config`, and the fontconfig and OpenSSL headers. `libheif` is optional at run time. On Arch and CachyOS: `sudo pacman -S --needed base-devel fontconfig openssl libheif`.
  Two tests need a session bus or Wayland and are ignored by default. Run them with `dbus-run-session -- cargo test -p albumen-platform-linux -- --ignored portal compositor`.
- **Fast Linking & Builds:**
  - `.cargo/config.toml` configures `rust-lld.exe` for fast linking. Slint UI hot-reload (`SLINT_LIVE_PREVIEW=1`) is **opt-in** (commented out in `.cargo/config.toml` because `slint-build` emits `live_preview` glue whenever the env var is set); run:
    ```powershell
    $env:SLINT_LIVE_PREVIEW = "1"; cargo run -p albumen --features live-preview
    ```
  - **Tip (Windows 11):** Place your clone and `target/` on a **Dev Drive (ReFS)** for noticeably faster Defender-friendly incremental builds.
- **Editor Setup:** VS Code with `rust-analyzer` and the official `Slint` extension (`.vscode/extensions.json`).

---

## 2. Workspace boundaries

[Architecture](ARCHITECTURE.md) documents the crate graph and threading model.
Keep the UI behind `albumen-core-api`. Pure Rust EXIF/XMP readers and writers
live in `albumen-metadata`. Only its separate FFI crate owns C pointers. Run
`bash scripts/test_metadata.sh` on Linux to build both libraries and exercise
the C99 and C++17 consumers. On Windows use the same command in Git Bash with MSVC x64 installed. It builds the C consumer in C11 mode against the DLL and links the C++17 consumer statically. See [ADR 0009](docs/adr/0009-safe-tiered-metadata-writing.md).

## 3. Architectural & Coding Red Lines

`cargo xtask lint`, `clippy.toml`, and `deny.toml` check these in CI on every Pull Request:

1. **`unsafe` Quarantine:**
   - Only `crates/platform-win`, `crates/platform-linux`, `crates/platform-mac` and `crates/metadata-ffi` may contain `unsafe`. All other crates must begin with `#![forbid(unsafe_code)]`, with **one** narrow exception: `crates/app/src/main.rs` uses `#![deny(unsafe_code)]` solely to attach a single `#[allow(unsafe_code, ..., reason = "...")]` on `mod slint_ui { slint::include_modules!(); }` because Slint `1.19.1`'s `ItemTreeVTable_static!` macro expansion emits `#[allow(unsafe_code)]`. All other modules and `build.rs` in `crates/app` keep `#![forbid(unsafe_code)]`, and `cargo xtask lint` enforces the exact lint allowlist and forbids `unsafe` items.
   - Every `unsafe` block in `platform-win` requires a `// SAFETY:` comment explaining why all preconditions hold, `crates/platform-win/src/lib.rs` enforces `#![deny(unsafe_op_in_unsafe_fn)]`, and its public API must be 100 % safe Rust.
2. **Narrow-Waist UI Boundary:**
   - `crates/app` must depend **only** on `albumen-core-api` among workspace crates — never directly on `albumen-db`, `albumen-scan`, `albumen-platform-win`, etc.
3. **Never Corrupt or Surprise-Modify User Files:**
   - Scanning never changes user folders. Only a user-requested album rename can rename its directory. Reject collisions, roots, offline paths and symlink traversal.
   - `std::fs::write` is disallowed (`clippy.toml`). Any metadata write to a user photo (`albumen-metadata`) must write a temporary file in the same directory, `sync_all()`, re-parse and verify that compressed pixel bitstream bytes are identical to the original, register self-write watcher suppression, and atomically swap via `ReplaceFileW`.
   - **Never auto-download cloud placeholders:** When scanning files with `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, `RECALL_ON_OPEN`, or `OFFLINE` (e.g., OneDrive Files On-Demand), index attributes only and use cached shell thumbnails without opening the file stream.
   - **Offline drives are not deletions:** Unplugged removable drives or disconnected network shares must display as *Offline*, preserving index entries, thumbnails, and albums.
4. **Fast Compiles & Dependency Hygiene:**
   - **No source-built C/C++ dependencies:** Crates pulling in `cmake`, `aws-lc-sys`, `openssl-src`, `libheif-sys`, `libavif-sys`, `dav1d-sys`, `ffmpeg-sys-next`, or `libmpv-sys` are rejected.
   - **No async runtime:** `tokio` is banned; use bounded worker threads / channels (and blocking HTTP with OS native TLS for update checks).
   - **Permissive licenses only:** Project code is **MIT**. GPL/LGPL/AGPL crates (such as `exiv2`/`rexiv2`) are rejected by `cargo-deny`. Slint is used under its Royalty-Free Desktop License (preserve the *"Made with Slint"* attribution in the About screen).
5. **UI Theme & Localization:**
   - **Zero hardcoded colors outside `crates/app/ui/theme.slint`:** All `.slint` components must reference semantic `Theme.*` tokens so Light Mode, Dark Mode, and Windows High Contrast never break (`cargo xtask lint` enforces this).
   - Wrap all user-facing strings in `@tr("...")` for gettext `.po` translation (`zh_CN` and `en`), and provide `accessible-role` / `accessible-label` on custom controls.
6. **Zero Telemetry & Privacy:**
   - Never add telemetry or unexpected network calls. Local logs must redact personal file paths and **never** record GPS coordinates.

---

## 4. Pre-PR Verification Checklist

Before opening a Pull Request, run all checks locally:

```powershell
cargo fmt --all -- --check
cargo xtask lint
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p albumen -- --smoke-test
```

For Milestone M0 prototypes, you can also run the UI grid benchmark and headless core CLI:

```powershell
cargo run --profile release-fast -p albumen -- --bench-grid
cargo run -p albumen-core-api --example gate2_cli -- --help
```

If you have [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny) installed, also run:

```powershell
cargo deny check
```

---

## 5. Pull Requests & Commit Style

- Branch off `main` and submit focused Pull Requests (merged via **Squash Merge**).
- Commits, PRs, tags and release notes carry no AI or agent attribution: no `Co-Authored-By:` or "Generated with ..." lines for tools.
- Use **Conventional Commits** for PR titles and commits:
  - `feat(thumb): ...`
  - `fix(metadata): ...`
  - `perf(scan): ...`
  - `refactor(core-api): ...`
  - `docs: ...` / `chore: ...`
- By submitting a contribution, you agree that your work is licensed under the project's [MIT License](LICENSE).
