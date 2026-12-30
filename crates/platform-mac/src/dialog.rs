//! The system's dialog for choosing a folder.

use std::io;
use std::path::PathBuf;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};

/// Asks for a folder. Returns `None` if the user cancels. Only works on the main thread, and
/// returns when the dialog is closed.
pub fn pick_folder() -> io::Result<Option<PathBuf>> {
    let main = MainThreadMarker::new()
        .ok_or_else(|| io::Error::other("the dialog needs the main thread"))?;
    let panel = NSOpenPanel::openPanel(main);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setAllowsMultipleSelection(false);
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    Ok(panel
        .URLs()
        .firstObject()
        .and_then(|url| url.to_file_path()))
}
