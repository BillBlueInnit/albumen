//! Identifies the filesystem behind a folder, so an unplugged drive reads as offline
//! and is found again under another mount point (ADR 0007).
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    /// Path inside the filesystem that is mounted, such as a btrfs subvolume.
    root: PathBuf,
    mount_point: PathBuf,
    fs_type: String,
    source: String,
}

/// A folder located by its filesystem instead of its mount point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsLocation {
    /// Filesystem UUID when there is one, otherwise the mounted source.
    pub fs_key: String,
    /// The folder's path inside that filesystem.
    pub path_in_fs: PathBuf,
    pub fs_type: String,
    pub is_network: bool,
}

/// Locates `path`, which must be absolute and free of symlinks.
pub fn locate(path: &Path) -> Option<FsLocation> {
    let table = fs::read_to_string("/proc/self/mountinfo").ok()?;
    locate_in(&table, path, uuid_of)
}

fn locate_in(
    table: &str,
    path: &Path,
    uuid_of: impl Fn(&str) -> Option<String>,
) -> Option<FsLocation> {
    // Later lines cover earlier ones at the same mount point.
    let mount = table
        .lines()
        .filter_map(parse_mount)
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.components().count())?;
    let below = path.strip_prefix(&mount.mount_point).ok()?;
    Some(FsLocation {
        fs_key: match uuid_of(&mount.source) {
            Some(uuid) => format!("uuid:{uuid}"),
            None => format!("{}:{}", mount.fs_type, mount.source),
        },
        path_in_fs: mount.root.join(below),
        is_network: is_network(&mount.fs_type),
        fs_type: mount.fs_type,
    })
}

fn parse_mount(line: &str) -> Option<Mount> {
    let (fields, filesystem) = line.split_once(" - ")?;
    let mut fields = fields.split(' ').skip(3);
    let mut filesystem = filesystem.split(' ');
    Some(Mount {
        root: unescape(fields.next()?).into(),
        mount_point: unescape(fields.next()?).into(),
        fs_type: filesystem.next()?.to_owned(),
        source: unescape(filesystem.next()?),
    })
}

/// The kernel writes space, tab, newline and backslash as octal escapes.
fn unescape(field: &str) -> String {
    field
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn is_network(fs_type: &str) -> bool {
    matches!(
        fs_type,
        "nfs" | "nfs4" | "cifs" | "smb3" | "9p" | "ceph" | "fuse.sshfs" | "fuse.rclone"
    )
}

fn uuid_of(source: &str) -> Option<String> {
    let device = fs::canonicalize(source).ok()?;
    fs::read_dir("/dev/disk/by-uuid")
        .ok()?
        .flatten()
        .find(|link| fs::canonicalize(link.path()).is_ok_and(|target| target == device))
        .map(|link| link.file_name().to_string_lossy().into_owned())
}

/// Free space for this user on the file system that holds `dir`.
pub fn available_bytes(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    stat.f_bavail.checked_mul(stat.f_frsize)
}

/// Physical filesystems only. Every mount point, including networking,
/// bind aliases and pseudo filesystems, is a boundary for its parent walk.
pub fn local_drives() -> (Vec<PathBuf>, Vec<PathBuf>) {
    fs::read_to_string("/proc/self/mountinfo")
        .map(|s| discover(&s))
        .unwrap_or_default()
}

fn discover(s: &str) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut by_mount = std::collections::HashMap::new();
    for line in s.lines() {
        if let Some(m) = parse_mount(line) {
            by_mount.insert(m.mount_point.clone(), m);
        }
    }
    let boundaries = by_mount.keys().cloned().collect();
    let mut volumes: Vec<_> = by_mount
        .into_values()
        .filter(|m| {
            m.source.starts_with("/dev/")
                && !m.source.starts_with("/dev/loop")
                && !m.source.starts_with("/dev/ram")
                && matches!(
                    m.fs_type.as_str(),
                    "ext2"
                        | "ext3"
                        | "ext4"
                        | "btrfs"
                        | "xfs"
                        | "vfat"
                        | "exfat"
                        | "ntfs"
                        | "ntfs3"
                        | "fuseblk"
                        | "f2fs"
                        | "hfsplus"
                        | "jfs"
                        | "reiserfs"
                        | "bcachefs"
                )
                && !m.mount_point.starts_with("/boot")
        })
        .collect();
    volumes.sort_by_key(|m| {
        (
            m.root.components().count(),
            m.mount_point.components().count(),
            m.mount_point.clone(),
        )
    });
    let mut chosen: Vec<Mount> = Vec::new();
    for m in volumes {
        if !chosen
            .iter()
            .any(|v| v.source == m.source && m.root.starts_with(&v.root))
        {
            chosen.push(m);
        }
    }
    (
        chosen.into_iter().map(|m| m.mount_point).collect(),
        boundaries,
    )
}

#[test]
fn disk_discovery_excludes_remote_virtual_and_bind_duplicates() {
    let s = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:1 /home /mnt/bind rw - ext4 /dev/sda1 rw\n3 1 0:5 / /mnt/remote rw - nfs host:/photos rw\n4 1 8:2 / /media/Camera rw - exfat /dev/sdb1 rw\n5 1 0:6 / /run rw - tmpfs tmpfs rw";
    let (roots, boundaries) = discover(s);
    assert_eq!(
        roots,
        vec![PathBuf::from("/"), PathBuf::from("/media/Camera")]
    );
    assert_eq!(boundaries.len(), 5);
    assert_eq!(
        discover(s.lines().take(3).collect::<Vec<_>>().join("\n").as_str()).0,
        vec![PathBuf::from("/")]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
22 1 0:20 /@ / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw
23 22 0:20 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p3 rw
90 22 8:17 / /run/media/me/My\\040Photos rw - exfat /dev/sdb1 rw
91 22 0:50 / /mnt/nas rw - nfs4 server:/export rw";

    fn at(path: &str) -> FsLocation {
        let uuid = |source: &str| (source != "server:/export").then(|| source.replace('/', "_"));
        locate_in(TABLE, Path::new(path), uuid).unwrap()
    }

    #[test]
    fn follows_the_drive_instead_of_the_mount_point() {
        let usb = at("/run/media/me/My Photos/2026");
        assert_eq!(usb.fs_key, "uuid:_dev_sdb1");
        assert_eq!(usb.path_in_fs, Path::new("/2026"));
        // Unplugged: the same path now belongs to the system drive.
        let empty = locate_in(
            &TABLE.lines().take(2).collect::<Vec<_>>().join("\n"),
            Path::new("/run/media/me/My Photos/2026"),
            |s| Some(s.to_owned()),
        );
        assert_ne!(empty.unwrap().fs_key, usb.fs_key);
        assert_eq!(
            at("/home/me/Pictures").path_in_fs,
            Path::new("/@home/me/Pictures")
        );
        assert_eq!(at("/homework").path_in_fs, Path::new("/@/homework"));
        let nas = at("/mnt/nas/a");
        assert!(nas.is_network && nas.fs_key == "nfs4:server:/export");
    }

    #[test]
    fn locates_a_real_folder() {
        assert!(locate(Path::new("/")).is_some());
    }
}
