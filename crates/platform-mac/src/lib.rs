//! macOS desktop services behind safe APIs (ADR 0022, ADR 0025).
//!
//! `hdr`, `image`, `trash`, `dialog`, `window`, `playback`, `process` and `open_files` call the system's Objective-C and C
//! interfaces and may contain `unsafe`. Every other module forbids it.
//! On other targets this crate is empty.
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg(target_os = "macos")]

pub mod dialog;
pub mod finder;
pub mod hdr;
pub mod image;
pub mod mounts;
pub mod open_files;
pub mod playback;
pub mod process;
pub mod trash;
pub mod window;

/// Atomic sibling rename with RENAME_NOREPLACE (Linux) or RENAME_EXCL (macOS).
/// Refuse unsupported filesystems rather than replacing an empty directory.
#[cfg(target_os = "macos")]
pub fn rename_exclusive(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn renamex_np(
            old: *const std::ffi::c_char,
            new: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let old = CString::new(from.as_os_str().as_bytes())?;
    let new = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are valid NUL-terminated strings throughout the call.
    if unsafe { renamex_np(old.as_ptr(), new.as_ptr(), 4) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
