//! A disk-wide scan has an explicit authorization separate from custom
//! folders. Discover mounted volumes on the service thread, never at startup
//! before consent, and re-check mount boundaries when starting each scan.
#![forbid(unsafe_code)]

use crate::EnginePaths;
use albumen_scan::{DirReader, PlatformDirReader, RawDirEntry};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(crate) struct Disks {
    pub(crate) roots: Vec<PathBuf>,
    boundaries: HashSet<PathBuf>,
}

impl Disks {
    pub(crate) fn discover() -> Self {
        #[cfg(windows)]
        let (mut roots, boundaries) = (albumen_platform_win::fs::local_drives(), Vec::new());
        #[cfg(target_os = "linux")]
        let (mut roots, boundaries) = albumen_platform_linux::mounts::local_drives();
        #[cfg(target_os = "macos")]
        let (mut roots, boundaries) = albumen_platform_mac::mounts::local_drives();
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        let (mut roots, boundaries) = (Vec::<PathBuf>::new(), Vec::new());
        roots.retain(|root| {
            root.is_absolute()
                && !protected(root)
                && crate::albums::safe_ancestors(&root.join("entry"))
        });
        roots.sort();
        roots.dedup();
        Self {
            roots,
            boundaries: boundaries.into_iter().collect(),
        }
    }
    pub(crate) fn reader<'a>(&'a self, root: &'a Path, paths: &'a EnginePaths) -> DiskReader<'a> {
        DiskReader {
            root,
            paths,
            boundaries: &self.boundaries,
        }
    }
}

fn protected(path: &Path) -> bool {
    #[cfg(unix)]
    if [
        "/proc",
        "/sys",
        "/dev",
        "/run/user",
        "/etc",
        "/bin",
        "/lib",
        "/lib64",
        "/sbin",
        "/boot",
        "/usr",
        "/var",
        "/tmp",
        "/root",
        "/snap",
        "/System",
        "/Library",
        "/private",
        "/Applications",
        "/Network",
        "/nix",
    ]
    .iter()
    .any(|dir| path.starts_with(dir))
    {
        return true;
    }
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| {
            [
                ".Trash",
                ".Trashes",
                ".Spotlight-V100",
                ".DocumentRevisions-V100",
                ".fseventsd",
                ".cache",
                "$Recycle.Bin",
                "System Volume Information",
                "Windows",
                "Recovery",
                "Program Files",
                "Program Files (x86)",
                "ProgramData",
                "AppData",
                "lost+found",
                ".Trash-1000",
            ]
            .iter()
            .any(|s| s.eq_ignore_ascii_case(name))
                || name.starts_with(".Trash-")
                || (cfg!(target_os = "macos") && name == "Library")
        })
}

pub(crate) struct DiskReader<'a> {
    root: &'a Path,
    paths: &'a EnginePaths,
    boundaries: &'a HashSet<PathBuf>,
}
impl DiskReader<'_> {
    fn allowed(&self, path: &Path) -> bool {
        if !path.starts_with(self.root)
            || protected(path)
            || self.boundaries.contains(path) && path != self.root
        {
            return false;
        }
        for dir in [&self.paths.data_dir, &self.paths.cache_dir] {
            if path.starts_with(dir) {
                return false;
            }
            #[cfg(windows)]
            if path.as_os_str().eq_ignore_ascii_case(dir.as_os_str()) {
                return false;
            }
        }
        true
    }
    fn list(&self, dir: &Path, only_dirs: bool) -> io::Result<Vec<RawDirEntry>> {
        if !self.allowed(dir) || !std::fs::symlink_metadata(dir)?.is_dir() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut items = if only_dirs {
            PlatformDirReader.read_subdirs(dir)?
        } else {
            PlatformDirReader.read_dir(dir)?
        };
        items.retain(|e| {
            !e.is_symlink_or_junction && !e.is_cloud_placeholder && self.allowed(&dir.join(&e.name))
        });
        Ok(items)
    }
}
impl DirReader for DiskReader<'_> {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        self.list(path, false)
    }
    fn read_subdirs(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        self.list(path, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_disks_never_descends_into_mounts_system_or_application_data() {
        let root = PathBuf::from(if cfg!(windows) { r"D:\" } else { "/" });
        let paths = EnginePaths::new(root.join("local-data"), root.join("cache"));
        let disks = Disks {
            roots: vec![root.clone()],
            boundaries: HashSet::from([root.join("remote")]),
        };
        let reader = disks.reader(&root, &paths);
        for name in [
            "Windows",
            "ProgramData",
            "$Recycle.Bin",
            "remote",
            "local-data",
            "cache",
            "System Volume Information",
        ] {
            assert!(!reader.allowed(&root.join(name)));
        }
        assert!(reader.allowed(&root.join("Pictures")));
        assert!(!reader.allowed(&paths.cache_dir.join("cover.jpg")));
    }
}
