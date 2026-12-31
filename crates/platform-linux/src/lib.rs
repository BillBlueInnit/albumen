//! Linux desktop services behind safe APIs (ADR 0022, ADR 0024).
//!
//! Only `heif` and `playback`, which load the system's `libheif` and GStreamer, `activate`
//! and `touchpad`, which use the window's Wayland connection, and `memory`, which talks to the
//! allocator, may contain `unsafe`. Every other module forbids it.
//! On other targets this crate is empty.
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg(target_os = "linux")]

pub mod activate;
pub mod clock;
pub mod desktop;
pub mod hdr;
pub mod heif;
pub mod ipc;
pub mod memory;
pub mod mounts;
pub mod playback;
pub mod portal;
pub mod power;
pub mod process;
pub mod touchpad;
pub mod trash;
pub mod watch;
pub mod xdg;

/// Names the desktop entry, the icon and the Wayland `app_id`, which must match for
/// the desktop to show the right icon and group windows.
pub const APP_ID: &str = "io.github.billblueinnit.albumen";

/// Atomic sibling rename with RENAME_NOREPLACE (Linux) or RENAME_EXCL (macOS).
/// Refuse unsupported filesystems rather than replacing an empty directory.
#[cfg(target_os = "linux")]
pub fn rename_exclusive(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

/// Legacy X11 ICC convention. A Wayland surface is compositor managed.
/// On an ambiguous multi-head desktop never borrow another monitor's ICC.
pub fn monitor_profile(x: i32, y: i32) -> Option<Vec<u8>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::{randr::ConnectionExt as _, xproto::ConnectionExt};
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return None;
    }
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let monitors = conn
        .randr_get_monitors(root, true)
        .ok()?
        .reply()
        .ok()?
        .monitors;
    let index = monitors.iter().position(|m| {
        let dx = x - i32::from(m.x);
        let dy = y - i32::from(m.y);
        dx >= 0 && dy >= 0 && dx < i32::from(m.width) && dy < i32::from(m.height)
    })?;
    let name = if index == 0 {
        "_ICC_PROFILE".to_owned()
    } else {
        format!("_ICC_PROFILE_{index}")
    };
    let atom = conn
        .intern_atom(true, name.as_bytes())
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let data = conn
        .get_property(
            false,
            root,
            atom,
            x11rb::protocol::xproto::AtomEnum::CARDINAL,
            0,
            4 * 1024 * 1024,
        )
        .ok()?
        .reply()
        .ok()?;
    (data.bytes_after == 0 && data.format == 8).then_some(data.value)
}
