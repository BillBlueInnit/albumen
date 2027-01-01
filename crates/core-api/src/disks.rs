//! A disk-wide scan has an explicit authorization separate from custom
//! folders. Discover mounted volumes on the service thread, never at startup
//! before consent, and re-check mount boundaries when starting each scan.
#![forbid(unsafe_code)]

use crate::EnginePaths;
#[cfg(windows)]
use albumen_scan::PlatformDirReader;
use albumen_scan::{DirReader, RawDirEntry};
use std::collections::HashSet;
use std::io;
use std::path::{Component, Path, PathBuf};
#[cfg(not(windows))]
use std::time::UNIX_EPOCH;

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
                && !protected(root, root)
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
        #[cfg(target_os = "linux")]
        let root_dev = {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(root).ok().map(|m| m.dev())
        };
        DiskReader {
            root,
            paths,
            boundaries: &self.boundaries,
            #[cfg(target_os = "linux")]
            root_dev,
        }
    }
}

fn path_starts_with_mode(path: &Path, base: &Path, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return path.starts_with(base);
    }
    let mut base_it = base.components();
    let mut path_it = path.components();
    loop {
        match (base_it.next(), path_it.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(b), Some(p)) => {
                if !b
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&p.as_os_str().to_string_lossy())
                {
                    return false;
                }
            }
        }
    }
}

fn path_starts_with(path: &Path, base: &Path) -> bool {
    path_starts_with_mode(path, base, cfg!(windows))
}

fn protected(root: &Path, path: &Path) -> bool {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return true;
    }
    #[cfg(unix)]
    if (path.starts_with("/run") && !path.starts_with("/run/media"))
        || [
            "/proc",
            "/sys",
            "/dev",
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
            "/opt",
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
    let rel: Vec<&str> = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    if let Some(&first) = rel.first()
        && [
            "Windows",
            "Recovery",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "timeshift",
        ]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(first))
    {
        return true;
    }
    if rel.len() >= 3 && rel[0] == "home" && rel[2] == "snap" {
        return true;
    }
    // Programs keep their data in hidden folders at the top of a home folder or a disk. A user who
    // has photos in one can add it by name. Other hidden folders belong to the user.
    let is_programs = |depth: usize, name: &str| {
        let in_home = || {
            let above = path.ancestors().nth(rel.len() - depth);
            depth == 2 && (rel[0] == "home" || rel[0].eq_ignore_ascii_case("Users"))
                || std::env::home_dir().is_some_and(|home| above == Some(&*home))
        };
        name.starts_with('.') && name != albumen_scan::NO_MEDIA && (depth == 0 || in_home())
    };
    rel.iter().enumerate().any(|(depth, &name)| {
        [
            "$Recycle.Bin",
            "$WinREAgent",
            "Windows.old",
            "System Volume Information",
            "AppData",
            "lost+found",
            // Pictures of games and of web pages, by the thousands.
            "steamapps",
            "node_modules",
        ]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(name))
            || is_programs(depth, name)
            || (cfg!(target_os = "macos") && name == "Library")
            || (cfg!(windows)
                && [
                    "Windows",
                    "Recovery",
                    "Program Files",
                    "Program Files (x86)",
                    "ProgramData",
                ]
                .iter()
                .any(|s| s.eq_ignore_ascii_case(name)))
    })
}

pub(crate) struct DiskReader<'a> {
    root: &'a Path,
    paths: &'a EnginePaths,
    boundaries: &'a HashSet<PathBuf>,
    #[cfg(target_os = "linux")]
    root_dev: Option<u64>,
}
impl DiskReader<'_> {
    fn allowed(&self, path: &Path) -> bool {
        if !path_starts_with(path, self.root)
            || protected(self.root, path)
            || (self.is_boundary(path) && path != self.root)
        {
            return false;
        }
        for dir in [&self.paths.data_dir, &self.paths.cache_dir] {
            if path_starts_with(path, dir) {
                return false;
            }
        }
        true
    }
    fn is_boundary(&self, path: &Path) -> bool {
        #[cfg(windows)]
        {
            self.boundaries.iter().any(|b| {
                path_starts_with_mode(path, b, true) && path_starts_with_mode(b, path, true)
            })
        }
        #[cfg(not(windows))]
        {
            self.boundaries.contains(path)
        }
    }
    /// Whether something else was mounted at `path` after the disks were found. Asking the
    /// kernel is only needed where the device changes, which it also does at the edge of a
    /// btrfs subvolume. Photos in there belong to the disk.
    #[cfg(target_os = "linux")]
    fn newly_mounted(&self, path: &Path, dev: u64, above: Option<u64>) -> bool {
        above.is_some_and(|above| above != dev)
            && albumen_platform_linux::mounts::is_mount_point(path)
    }
    fn list(&self, dir: &Path, only_dirs: bool) -> io::Result<Vec<RawDirEntry>> {
        if !self.allowed(dir) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let dir_meta = std::fs::symlink_metadata(dir)?;
        if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            if dir != self.root && self.newly_mounted(dir, dir_meta.dev(), self.root_dev) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        #[cfg(windows)]
        {
            let mut items = if only_dirs {
                PlatformDirReader.read_subdirs(dir)?
            } else {
                PlatformDirReader.read_dir(dir)?
            };
            items.retain(|e| {
                !e.is_symlink_or_junction
                    && !e.is_cloud_placeholder
                    && self.allowed(&dir.join(&e.name))
            });
            Ok(items)
        }
        #[cfg(not(windows))]
        {
            // Check allowed() and symlink status using d_type before touching
            // child metadata so mount boundaries and autofs roots are never stat'd.
            let mut items = Vec::new();
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_symlink() || (only_dirs && !kind.is_dir()) {
                    continue;
                }
                let name = entry.file_name();
                let child = dir.join(&name);
                if !self.allowed(&child) {
                    continue;
                }
                let meta = match std::fs::symlink_metadata(&child) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => continue,
                };
                if meta.file_type().is_symlink() || (only_dirs && !meta.is_dir()) {
                    continue;
                }
                #[cfg(target_os = "linux")]
                {
                    use std::os::unix::fs::MetadataExt;
                    if self.newly_mounted(&child, meta.dev(), Some(dir_meta.dev())) {
                        continue;
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    use std::os::macos::fs::MetadataExt;
                    if meta.st_flags() & 0x4000_0000 != 0 {
                        continue;
                    }
                }
                let is_dir = meta.is_dir();
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| match t.duration_since(UNIX_EPOCH) {
                        Ok(d) => i64::try_from(d.as_nanos()).ok(),
                        Err(e) => {
                            let neg = i128::try_from(e.duration().as_nanos()).ok()?;
                            i64::try_from(-neg).ok()
                        }
                    })
                    .unwrap_or(0);
                items.push(RawDirEntry {
                    is_dir,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: albumen_scan::is_dot_name(&name),
                    file_size: if is_dir { 0 } else { meta.len() },
                    mtime_ns,
                    name,
                });
            }
            Ok(items)
        }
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

    #[test]
    fn hidden_folders_of_programs_are_never_read_and_those_of_the_user_are_up_to_the_rules() {
        let root = PathBuf::from(if cfg!(windows) { r"D:\" } else { "/" });
        for path in [
            ".Trash-1000/a.jpg",
            "home/me/.cache/a.jpg",
            "Users/me/.vscode",
        ] {
            assert!(protected(&root, &root.join(path)), "{path}");
        }
        for path in [
            "home/me/Photos/.old/a.jpg",
            "Photos/.old",
            "home/me/.nomedia",
        ] {
            assert!(!protected(&root, &root.join(path)), "{path}");
        }
        // The home folder may be on a disk of its own.
        if let Some(home) = std::env::home_dir().filter(|home| home.parent().is_some()) {
            let disk = home.parent().unwrap();
            assert!(protected(disk, &home.join(".cache/a.jpg")));
        }
    }

    #[test]
    fn protected_blocks_descendants_app_data_snapshots_and_traversal() {
        let root = PathBuf::from(if cfg!(windows) { r"D:\" } else { "/" });
        let paths = EnginePaths::new(root.join("local-data"), root.join("cache"));
        let disks = Disks {
            roots: vec![root.clone()],
            boundaries: HashSet::new(),
        };
        let reader = disks.reader(&root, &paths);
        for blocked in [
            "Windows/System32/a.jpg",
            "AppData/Local/Temp/a.jpg",
            ".cache/mesa/a.jpg",
            "home/u/.var/app/org.app/data/a.jpg",
            "home/u/.local/share/Trash/files/a.jpg",
            "home/u/.local/share/flatpak/repo/a.jpg",
            "home/u/.local/share/containers/storage/a.jpg",
            "home/u/.local/share/albumen/library.db",
            "home/u/.local/state/app/a.jpg",
            "home/u/.config/browser/a.jpg",
            ".snapshots/1/a.jpg",
            "timeshift/snapshots/a.jpg",
            "home/u/snap/firefox/common/a.jpg",
            "home/u/.mozilla/firefox/a.jpg",
            "home/u/Games/steamapps/common/a.jpg",
            "home/u/web/node_modules/x/a.png",
            "Pictures/../.cache/a.jpg",
        ] {
            assert!(
                !reader.allowed(&root.join(blocked)),
                "should block {blocked}"
            );
        }
        #[cfg(unix)]
        {
            assert!(!reader.allowed(Path::new("/run/timeshift/backup/a.jpg")));
            assert!(!reader.allowed(Path::new("/run/docker/overlay/a.jpg")));
            assert!(!reader.allowed(Path::new("/opt/app/a.jpg")));
            assert!(reader.allowed(Path::new("/run/media/u/USB/DCIM/a.jpg")));
            assert!(reader.allowed(Path::new("/media/u/SD/a.jpg")));
            assert!(reader.allowed(Path::new("/home/u/Pictures/Windows/shot.jpg")));
            assert!(reader.allowed(Path::new("/home/u/Photos/snap/a.jpg")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn disk_reader_skips_symlinks_and_loops_without_following_targets() {
        use std::os::unix::fs::symlink;
        let base = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .filter(|p| !protected(p, p));
        let tmp = match base {
            Some(dir) => tempfile::tempdir_in(dir).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let outside = match std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .filter(|p| !protected(p, p))
        {
            Some(dir) => tempfile::tempdir_in(dir).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let root = tmp.path().join("disk");
        std::fs::create_dir_all(root.join("Photos")).unwrap();
        std::fs::create_dir_all(root.join(".cache")).unwrap();
        std::fs::File::create(root.join("Photos/ok.jpg")).unwrap();
        std::fs::File::create(root.join(".cache/skip.jpg")).unwrap();
        std::fs::File::create(outside.path().join("ext.jpg")).unwrap();
        symlink(outside.path(), root.join("link_dir")).unwrap();
        symlink(outside.path().join("ext.jpg"), root.join("link.jpg")).unwrap();
        symlink(&root, root.join("loop")).unwrap();
        symlink(root.join("does-not-exist.jpg"), root.join("broken.jpg")).unwrap();

        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
        let disks = Disks {
            roots: vec![root.clone()],
            boundaries: HashSet::new(),
        };
        let reader = disks.reader(&root, &paths);
        #[cfg(target_os = "linux")]
        {
            let dev = reader.root_dev;
            assert!(!reader.newly_mounted(&root, dev.unwrap(), dev));
            // Another device without a mount is a subvolume, with one it is another disk.
            let other = dev.map(|dev| dev.wrapping_add(1));
            assert!(!reader.newly_mounted(&root, dev.unwrap(), other));
            assert!(reader.newly_mounted(Path::new("/proc"), 1, Some(2)));
        }
        let batch = albumen_scan::scan_root(
            &root,
            albumen_model::VolumeId(1),
            &std::collections::HashMap::new(),
            &albumen_scan::ScanOptions {
                full_rescan: true,
                compute_hashes: false,
            },
            &reader,
        );
        let mut names: Vec<_> = batch.upserts.iter().map(|i| i.rel_path.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Photos/ok.jpg"]);
        assert_eq!(batch.stats.dirs_errored, 0);
    }

    #[test]
    fn case_insensitive_prefix_blocks_descendants_of_app_data() {
        assert!(path_starts_with_mode(
            Path::new("/disk/CACHE/thumbs/0001.pack"),
            Path::new("/disk/cache"),
            true
        ));
        assert!(!path_starts_with_mode(
            Path::new("/disk/cache2/photo.jpg"),
            Path::new("/disk/cache"),
            true
        ));
        assert!(!path_starts_with_mode(
            Path::new("/disk/CACHE/thumbs/0001.pack"),
            Path::new("/disk/cache"),
            false
        ));
    }
}
