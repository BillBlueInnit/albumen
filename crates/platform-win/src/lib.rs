//! Safe Rust wrappers over Windows APIs (ADR 0022).
//!
//! This is the **only** crate in the workspace allowed to contain `unsafe`.
//! Every `unsafe` block needs a `// SAFETY:` comment (clippy enforces it), and
//! nothing unsafe or COM-specific may leak through the public API.
//!
//! Implemented modules:
//! * `fs`    — `FindFirstFileExW` large-fetch walking, extended-length path
//!   normalization, cloud-placeholder and symlink/junction classification,
//!   checked `FILETIME` conversion, and volume GUID / UNC identity resolution.
//! * `wic`   — RAII COM MTA guard and WIC image decoding for OS-native codecs
//!   (HEIF/AVIF/BMP/etc.) with pre-decode pixel-bomb protection, orientation
//!   metadata lookup, ICC profile extraction, optional scaling, and RGBA8 output.
//! * `power` — `THREAD_MODE_BACKGROUND_BEGIN` and Windows 11 EcoQoS
//!   (`ThreadPowerThrottling`) RAII guard with graceful Win10 fallback.
//! * `clock` — the user's time zone.
//! * `playback` — `IMFMediaEngine` playback into D3D11 textures.
//! * `hdr`   — a scRGB swap chain above the window for photos with HDR.
//!
//! Planned modules (add as milestones need them):
//! * `shell`  — `IShellItemImageFactory` thumbnails (cloud placeholders),
//!   HKCU file-association registration / unregistration.
//! * `window` — DWM dark title bar (`DWMWA_USE_IMMERSIVE_DARK_MODE`), Mica,
//!   accent color, `WM_SETTINGCHANGE`/`ImmersiveColorSet`, high contrast.
//! * `ipc`    — single-instance named pipe with a restrictive DACL.
//!
//! COM threading: the UI thread is STA; pool threads initialize MTA before
//! calling WIC; Media Foundation callbacks arrive on OS threads and must not
//! touch the UI directly. These rules stay inside this crate.
//!
//! On non-Windows targets this crate compiles cleanly with pure helpers and
//! `Unsupported` error stubs.

#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        unused_imports,
        unused_mut,
        clippy::drop_non_drop,
        reason = "helpers of the Windows implementation are only used there"
    )
)]

pub mod clock;
pub mod crash;
pub mod file_ops;
pub mod fs;
#[cfg(windows)]
pub mod hdr;
pub mod ipc;
#[cfg(windows)]
pub mod playback;
pub mod power;
pub mod process;
pub mod shell_reg;
pub mod shell_thumb;
pub mod touchpad;
#[cfg(windows)]
pub mod video;
pub mod watch;
pub mod wic;
pub mod window;

/// Connect a GUI-subsystem executable to its invoking terminal, if any.
/// Call before the first diagnostic. Leave inherited pipes and files alone.
#[cfg(windows)]
pub fn attach_parent_console() {
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    // SAFETY: GetStdHandle borrows the process handles. We only check their
    // validity. AttachConsole accepts the parent sentinel and creates no console
    // if the parent has none (for example, when launched from Explorer).
    unsafe {
        if GetStdHandle(STD_ERROR_HANDLE).is_err() && GetStdHandle(STD_OUTPUT_HANDLE).is_err() {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Asks the heaps to give back what they keep for later allocations.
#[cfg(windows)]
pub fn return_unused_memory() {
    use windows::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};

    /// `HEAP_OPTIMIZE_RESOURCES_INFORMATION`: the version of the structure and no flags.
    const INFORMATION: [u32; 2] = [1, 0];
    // SAFETY: Without a heap, the call covers all heaps of the process. Windows only reads
    // the structure, whose address and size match, and only during the call.
    unsafe {
        let _ = HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some(INFORMATION.as_ptr().cast()),
            size_of_val(&INFORMATION),
        );
    }
}
