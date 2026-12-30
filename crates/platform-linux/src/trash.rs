//! Moves files to the desktop's trash (FreeDesktop Trash specification 1.0).
//!
//! A file is only ever renamed within its own filesystem. When no trash directory is
//! available there, the call fails and the file stays where it is.
#![forbid(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::xdg;

const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// Trashes the files in order and stops at the first failure.
pub fn move_to_trash(paths: &[&Path]) -> io::Result<()> {
    let home = xdg::data_home()
        .map(|data| data.join("Trash"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    let uid = fs::metadata("/proc/self")?.uid();
    paths.iter().try_for_each(|path| trash(path, &home, uid))
}

fn trash(path: &Path, home_trash: &Path, uid: u32) -> io::Result<()> {
    let device = fs::symlink_metadata(path)?.dev();
    create_private_dir(home_trash)?;
    if fs::metadata(home_trash)?.dev() == device {
        return move_into(path, path, home_trash);
    }
    // Other drives keep their own trash, with paths relative to the mount point.
    let top = top_dir(path, device)?;
    let relative = path.strip_prefix(&top).map_err(io::Error::other)?;
    move_into(path, relative, &drive_trash(&top, uid)?)
}

/// Highest folder above `path` that is still on `device`.
fn top_dir(path: &Path, device: u64) -> io::Result<PathBuf> {
    let mut top = None;
    for dir in path.ancestors().skip(1) {
        if fs::metadata(dir)?.dev() != device {
            break;
        }
        top = Some(dir.to_path_buf());
    }
    top.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

fn drive_trash(top: &Path, uid: u32) -> io::Result<PathBuf> {
    // An administrator may provide a shared `.Trash`. It must be a real directory
    // with the sticky bit, or other users could swap it.
    let shared = top.join(".Trash");
    if let Ok(meta) = fs::symlink_metadata(&shared)
        && meta.is_dir()
        && meta.permissions().mode() & 0o1000 != 0
    {
        let own = shared.join(uid.to_string());
        if create_private_dir(&own).is_ok() {
            return Ok(own);
        }
    }
    let own = top.join(format!(".Trash-{uid}"));
    create_private_dir(&own)?;
    if fs::symlink_metadata(&own)?.uid() != uid {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    Ok(own)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    if fs::symlink_metadata(dir)?.is_dir() || fs::metadata(dir)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::NotADirectory))
    }
}

/// `recorded` is the original location written to the `.trashinfo` file.
fn move_into(path: &Path, recorded: &Path, trash: &Path) -> io::Result<()> {
    let (files, info) = (trash.join("files"), trash.join("info"));
    create_private_dir(&files)?;
    create_private_dir(&info)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let contents = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(recorded.as_os_str().as_bytes()),
        jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S"),
    );
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let name = numbered(name, attempt);
        let mut info_name = name.clone();
        info_name.push(".trashinfo");
        let info_path = info.join(info_name);
        // Creating the info file reserves the name, as the specification requires.
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let target = files.join(&name);
        if fs::symlink_metadata(&target).is_ok() {
            let _ = fs::remove_file(&info_path);
            continue;
        }
        let moved = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(path, &target));
        if moved.is_err() {
            let _ = fs::remove_file(&info_path);
        }
        return moved;
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// `photo.jpg`, `photo.2.jpg`, `photo.3.jpg` and so on.
fn numbered(name: &OsStr, attempt: u32) -> OsString {
    if attempt == 0 {
        return name.to_owned();
    }
    let path = Path::new(name);
    let mut out = path.file_stem().unwrap_or(name).to_owned();
    out.push(format!(".{}", attempt + 1));
    if let Some(extension) = path.extension() {
        out.push(".");
        out.push(extension);
    }
    out
}

pub(crate) fn percent_encode(path: &[u8]) -> String {
    let mut out = String::with_capacity(path.len());
    for &byte in path {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_files_when_names_collide() {
        let dir = tempfile::tempdir().unwrap();
        let trash_dir = dir.path().join("Trash");
        for folder in ["a", "b 照"] {
            let photo = dir.path().join(folder).join("shot.jpg");
            fs::create_dir_all(photo.parent().unwrap()).unwrap();
            fs::File::create(&photo)
                .and_then(|mut f| f.write_all(folder.as_bytes()))
                .unwrap();
            trash(&photo, &trash_dir, 0).unwrap();
            assert!(!photo.exists());
        }
        let read = |name: &str| fs::read_to_string(trash_dir.join(name)).unwrap();
        assert_eq!(read("files/shot.jpg"), "a");
        assert_eq!(read("files/shot.2.jpg"), "b 照");
        let info = read("info/shot.2.jpg.trashinfo");
        assert!(
            info.starts_with("[Trash Info]\nPath=/") && info.contains("/b%20%E7%85%A7/shot.jpg\n")
        );
        assert!(info.contains("\nDeletionDate=20"));
        let mode = fs::metadata(&trash_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_failed_move_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let trash_dir = dir.path().join("Trash");
        create_private_dir(&trash_dir).unwrap();
        let missing = dir.path().join("missing.jpg");
        assert!(move_into(&missing, &missing, &trash_dir).is_err());
        assert_eq!(fs::read_dir(trash_dir.join("info")).unwrap().count(), 0);
    }
}
