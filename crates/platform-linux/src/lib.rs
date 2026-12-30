//! Linux desktop services behind safe APIs (ADR 0022, ADR 0024).
//!
//! Only `heif` and `playback`, which load the system's `libheif` and GStreamer, `activate`,
//! which uses the window's Wayland surface, and `memory`, which talks to the allocator, may
//! contain `unsafe`. Every other module forbids it.
//! On other targets this crate is empty.
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg(target_os = "linux")]

pub mod activate;
pub mod clock;
pub mod desktop;
pub mod heif;
pub mod ipc;
pub mod memory;
pub mod mounts;
pub mod playback;
pub mod portal;
pub mod power;
pub mod trash;
pub mod watch;
pub mod xdg;

/// Names the desktop entry, the icon and the Wayland `app_id`, which must match for
/// the desktop to show the right icon and group windows.
pub const APP_ID: &str = "io.github.billblueinnit.albumen";
