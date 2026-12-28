# ADR 0005: Narrow-Waist Workspace Architecture (`core-api`)

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
If `crates/app` directly imports `albumen-db`, `albumen-scan`, `albumen-decode`, `albumen-metadata`, and `albumen-platform-win`:
- UI callbacks begin doing synchronous SQLite queries or Win32 calls on the main thread, causing frame drops.
- Changing any internal crate type forces recompiling the entire Slint generated UI code.
- Replacing the UI framework (if the M0 Slint gate fails, or when adding a CLI/test harness) becomes an entangled rewrite.

## Decision
1. Split the workspace into focused domain crates (`model`, `db`, `jobs`, `scan`, `decode`, `metadata`, `thumb`, `media`, `platform-win`) behind a single narrow facade: **`crates/core-api`**.
2. **`crates/app` may depend ONLY on `albumen-core-api`** among internal crates (enforced automatically by `cargo xtask lint`).
3. `albumen-core-api` exposes:
   - Concrete command methods (`CoreHandle::send(CoreCommand)`), non-blocking paged query methods for virtualized scrolling, and an event stream (`CoreEvent`) bridged to Slint via `slint::invoke_from_event_loop`.
   - Zero Slint types, zero Win32/COM types, and zero async traits.

## Consequences
- Headless CLI tools, integration tests, and benchmarks can drive the entire photo library through `albumen-core-api` without starting a window.
- UI framework remains 100 % replaceable.

## Re-evaluation Triggers
- Exception for thin window-handle plumbing (e.g., passing `raw-window-handle` HWND to `core-api` or a dedicated window-chrome helper so `platform-win` can toggle DWM dark titlebar/Mica): route through an opaque `WindowHandle` command on `core-api` rather than letting `app` depend directly on `platform-win`.
