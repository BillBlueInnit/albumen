//! Safe Rust wrappers over Windows APIs (ADR 0022).
//!
//! This is the **only** crate in the workspace allowed to contain `unsafe`.
//! Every `unsafe` block needs a `// SAFETY:` comment (clippy enforces it), and
//! nothing unsafe or COM-specific may leak through the public API.
//!
//! Planned modules (add as milestones need them):
//! * `fs`      — `FindFirstFileExW` large-fetch walking, `ReadDirectoryChangesW`,
//!   volume serial/GUID, cloud-placeholder attributes, `ReplaceFileW`,
//!   Recycle Bin via `IFileOperation`.
//! * `wic`     — WIC decoding for HEIF/AVIF, HEVC extension detection.
//! * `shell`   — `IShellItemImageFactory` thumbnails (cloud placeholders),
//!   HKCU file-association registration / unregistration.
//! * `window`  — DWM dark title bar (`DWMWA_USE_IMMERSIVE_DARK_MODE`), Mica,
//!   accent color, `WM_SETTINGCHANGE`/`ImmersiveColorSet`, high contrast.
//! * `media`   — `IMFMediaEngine` playback into D3D11 textures.
//! * `power`   — EcoQoS, background I/O priority, battery / full-screen state.
//! * `ipc`     — single-instance named pipe with a restrictive DACL.
//!
//! COM threading: the UI thread is STA; pool threads initialize MTA before
//! calling WIC; Media Foundation callbacks arrive on OS threads and must not
//! touch the UI directly. These rules stay inside this crate.
//!
//! On non-Windows targets this crate compiles to nothing.
