# ADR 0002: UI Framework — Pure Rust + Slint (Fluent Style, FemtoVG Renderer)

- **Status:** Accepted (subject to Milestone M0 100k-item grid gate)
- **Date:** 2026-12-27

## Context & Pitfalls
We evaluated five UI options against native feel, GPU performance, low memory, API stability for a multi-year solo project, and fast iteration:
- **Native shells per OS (WinUI 3 + C# / SwiftUI / GTK4) + Rust core:** True native fidelity, but requires 3 UI codebases and a multi-language FFI build toolchain.
- **Tauri (WebView2):** High baseline RAM (100+ MB before loading photos), conflicts with the low-footprint requirement.
- **GPUI:** Top-tier GPU 120 fps performance (proven in BoxPilot/Zed), but pre-1.0 with frequent breaking changes, no built-in native styling, and weak accessibility support.
- **egui:** Immediate-mode tool aesthetic; poor fit for a consumer photo gallery and easy to burn idle CPU.
- **Slint (1.x):** Pure Rust, stable 1.x API, built-in Fluent/Cupertino styles, AccessKit integration, `.slint` live-preview hot reload. Between Slint's two GPU renderers:
  - **Skia** uses Direct3D on Windows, better text/Interop, but adds ~8–10 MB binary size and heavy prebuilt downloads.
  - **FemtoVG** (OpenGL ES) is much lighter in compile footprint and binary size, though OpenGL drivers on old Windows machines or RDP sessions can fail without a fallback.

**Biggest risk:** Slint's built-in `ListView` is 1D; a responsive 2D virtualized thumbnail grid with sticky Year/Month/Day headers for 100,000+ photos must be custom-built and proven at 60 fps.

## Decision
1. Build the UI in **Slint 1.x** (`crates/app`) using the `fluent` style on Windows.
2. Enable the **FemtoVG** hardware renderer (`renderer-femtovg`) as primary, paired with **`renderer-software`** as an automatic runtime fallback when OpenGL context creation fails (e.g., broken driver / headless CI / RDP). Ban `skia-bindings` in `xtask lint`.
3. **Mandatory M0 Gate:** Before building M1 features, prototype the 100,000-photo virtualized 2D grid in M0 and verify steady 60 fps scrolling, < 200 MB working set, and ~0 % idle CPU.

## Consequences
- Single pure-Rust codebase across UI and core; `.slint` hot-reload eliminates Rust recompiles for layout/style tweaks.
- "Near-native" look rather than 100 % native XAML; we bridge the gap on Windows via DWM dark titlebar, Mica backdrop, and system accent color (`platform-win`, ADR 0015).

## Re-evaluation Triggers
- **M0 Kill Switch:** If the M0 100k grid prototype cannot sustain 60 fps or stay under the memory budget on Slint + FemtoVG, replace `crates/app` only (leaving `core-api` intact) with either GPUI (reusing BoxPilot patterns) or a native WinUI 3 shell, or switch Slint's renderer to Skia/wgpu if OpenGL driver issues dominate.
