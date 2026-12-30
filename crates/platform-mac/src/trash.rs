//! Moves files to the trash, from where the Finder can put them back.

use std::io;
use std::path::Path;

use objc2_foundation::{NSFileManager, NSURL};

/// Moves all files or stops at the first one that cannot be moved. Nothing is ever deleted.
pub fn move_to_trash(paths: &[&Path]) -> io::Result<()> {
    let manager = NSFileManager::defaultManager();
    for path in paths {
        let url = NSURL::from_file_path(path).ok_or(io::ErrorKind::InvalidInput)?;
        manager
            .trashItemAtURL_resultingItemURL_error(&url, None)
            // The message of the system contains the path.
            .map_err(|error| io::Error::other(format!("trash error {}", error.code())))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_leaves_its_folder_and_a_missing_one_is_an_error() {
        // The trash refuses files from the folder for temporary files on some systems.
        let home = std::env::home_dir().expect("home");
        let dir = tempfile::tempdir_in(home).expect("folder");
        let file = dir.path().join("albumen trash test ü.txt");
        drop(std::fs::File::create(&file).expect("file"));
        move_to_trash(&[&file]).expect("trash");
        assert!(!file.exists());
        assert!(move_to_trash(&[&file]).is_err());
    }
}
