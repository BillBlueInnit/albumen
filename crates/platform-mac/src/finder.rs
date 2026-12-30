//! Opens files, folders and pages with the system's own `open` tool, which asks Launch
//! Services in the same way as a double click in the Finder.
#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Command;

const OPEN: &str = "/usr/bin/open";

/// Shows a folder in the Finder.
pub fn open_folder(dir: &Path) -> io::Result<()> {
    open([absolute(dir)?])
}

/// Selects a file in the Finder.
pub fn show_in_folder(path: &Path) -> io::Result<()> {
    open([OsStr::new("-R"), absolute(path)?])
}

/// Opens a page in the browser. The caller has checked that it is a web address.
pub fn open_url(url: &str) -> io::Result<()> {
    open(["-u", url])
}

/// Opens a file with the app that comes with the system for it. The default app could be
/// Albumen itself.
pub fn open_with_system_app(path: &Path, is_video: bool) -> io::Result<()> {
    let app = if is_video {
        "com.apple.QuickTimePlayerX"
    } else {
        "com.apple.Preview"
    };
    open([OsStr::new("-b"), OsStr::new(app), absolute(path)?])
}

/// Anything else could be taken for an option.
fn absolute(path: &Path) -> io::Result<&OsStr> {
    if path.is_absolute() {
        Ok(path.as_os_str())
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

fn open(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<()> {
    let status = Command::new(OPEN).args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("the system could not open it"))
    }
}
