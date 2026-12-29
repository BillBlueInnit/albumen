# ADR 0022: `unsafe` Isolation & Windows Target Baseline

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. WIC, Media Foundation, Shell (`IShellItemImageFactory`, `IFileOperation`), and DWM are Win32/COM APIs requiring `unsafe` FFI, raw pointers, `HRESULT` handling, and strict COM apartment discipline (UI thread = **STA**; worker threads = **MTA**; MF callbacks arrive on OS work-queue threads and must never touch STA/UI objects).
2. Enabling broad feature lists on the `windows` crate can add 30–60 seconds to build times, and scattering `unsafe` across domain crates undermines Rust's safety guarantees when parsing untrusted files.
3. Windows 10 reached EOS in Oct 2025 but still holds large desktop share, while Snapdragon X (ARM64) Windows laptops are mainstream in 2026 and suffer under x64 emulation.

## Decision
1. **Strict `unsafe` Quarantine:**
   - **Only the platform crates (`platform-win`, and `platform-linux` since ADR 0024) and the C ABI shim `metadata-ffi` may use `unsafe`.** The rules below for `platform-win` apply to all of them.
   - Every other crate (`model`, `db`, `jobs`, `scan`, `decode`, `metadata`, `thumb`, `media`, `core-api`, `app`, `xtask`) MUST start with `#![forbid(unsafe_code)]` — verified on every commit by `cargo xtask lint` across `src/lib.rs`, `src/main.rs`, `build.rs`, `examples/*.rs`, `src/bin/*.rs`, and `crates/app/src/*.rs`.
   - **Scoped Slint `1.19.1` exception (`crates/app/src/main.rs`):** Slint `1.19.1`'s `ItemTreeVTable_static!` macro expansion emits `#[allow(unsafe_code)]`, which fails to compile under `#![forbid(unsafe_code)]`. `crates/app/src/main.rs` therefore uses `#![deny(unsafe_code)]` with **exactly one** `#[allow(...)]` attribute placed strictly on `mod slint_ui { slint::include_modules!(); }`, carrying a real non-empty `reason = "..."` argument and limited to the exact Slint macro lints (`unsafe_code`, `unreachable_pub`, `missing_debug_implementations`, `clippy::unwrap_used`, `clippy::todo`). `cargo xtask lint` rejects missing/duplicate allows, disallowed lints, `#[expect(unsafe_code)]`, `#[cfg_attr(..., allow/expect(unsafe_code))]`, and any `unsafe {`, `unsafe fn`, `unsafe impl`, `unsafe trait`, `unsafe extern`, or `unsafe mod` in `app/src/main.rs`.
   - Inside `platform-win`, `#![deny(unsafe_op_in_unsafe_fn)]` (verified by `cargo xtask lint`) and `clippy::undocumented_unsafe_blocks = "deny"` are enforced: every `unsafe` block must carry an explicit `// SAFETY:` invariant justification, and public functions exported by `platform-win` must be 100 % safe Rust with RAII wrappers and encapsulated COM apartment initialization (`CoInitializeEx`).
   - Keep the `windows` crate's enabled features minimal (use `windows-sys` where pure C exports suffice and COM vtables aren't needed, or review every added `windows` feature for compile-time impact).
2. **Supported Windows Baseline:**
   - **OS:** **Windows 10 22H2 (build 19045+)** and **Windows 11**.
   - **Architectures:** First-class native builds for both **`x86_64-pc-windows-msvc`** and **`aarch64-pc-windows-msvc`** in CI and Releases.
   - **Runtime Capability Detection:** Windows 11-only APIs (Mica `DWMWA_SYSTEMBACKDROP_TYPE`, rounded corner hints, EcoQoS efficiency-core steering) check OS build / API behavior at runtime and degrade cleanly on Windows 10 22H2 without errors.

## Consequences
- Memory-safety bugs or COM threading bugs have only one small crate to hide in, and ARM64 Windows laptops get native performance and battery efficiency from day one.

## Re-evaluation Triggers
- When the macOS phase starts, add `crates/platform-mac` to `UNSAFE_ALLOWED` in `xtask/src/main.rs` under the exact same `// SAFETY:` contract.
