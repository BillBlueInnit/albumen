//! Non-blocking mount snapshot. Don't probe unrelated network shares.
use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
struct MountEntry {
    mount: PathBuf,
    source: Vec<u8>,
    fs_type: Vec<u8>,
    is_local: bool,
    dont_browse: bool,
}

fn select_local_drives(entries: &[MountEntry]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut roots = Vec::new();
    let mut boundaries = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let is_physical_fs = matches!(
            entry.fs_type.as_slice(),
            b"apfs" | b"hfs" | b"exfat" | b"msdos" | b"ntfs"
        );
        let is_allowed_mount = entry.mount == Path::new("/") || entry.mount.starts_with("/Volumes");
        let is_backup = entry.mount.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.contains("timemachine") || s == "Backups.backupdb")
        });
        if entry.is_local
            && !entry.dont_browse
            && is_physical_fs
            && entry.source.starts_with(b"/dev/disk")
            && is_allowed_mount
            && !is_backup
            && seen.insert(entry.source.clone())
        {
            roots.push(entry.mount.clone());
        }
        boundaries.push(entry.mount.clone());
    }
    (roots, boundaries)
}

pub fn local_drives() -> (Vec<PathBuf>, Vec<PathBuf>) {
    // SAFETY: null plus zero queries the required record count.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if !(1..=4096).contains(&count) {
        return Default::default();
    }
    let capacity = count as usize + 16;
    let Ok(buf_bytes) = i32::try_from(capacity * size_of::<libc::statfs>()) else {
        return Default::default();
    };
    // SAFETY: statfs consists of integers and integer arrays, zero is valid.
    let mut table = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; capacity];
    // SAFETY: the byte count covers exactly the owned writable records.
    let n = unsafe { libc::getfsstat(table.as_mut_ptr(), buf_bytes, libc::MNT_NOWAIT) };
    if n <= 0 || n as usize >= capacity {
        return Default::default();
    }
    let text = |s: &[std::ffi::c_char]| {
        s.iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect::<Vec<_>>()
    };
    let entries: Vec<MountEntry> = table[..n as usize]
        .iter()
        .map(|m| MountEntry {
            mount: PathBuf::from(OsString::from_vec(text(&m.f_mntonname))),
            source: text(&m.f_mntfromname),
            fs_type: text(&m.f_fstypename),
            is_local: m.f_flags & libc::MNT_LOCAL as u32 != 0,
            dont_browse: m.f_flags & libc::MNT_DONTBROWSE as u32 != 0,
        })
        .collect();
    select_local_drives(&entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        mount: &str,
        source: &str,
        fs_type: &str,
        is_local: bool,
        dont_browse: bool,
    ) -> MountEntry {
        MountEntry {
            mount: PathBuf::from(mount),
            source: source.as_bytes().to_vec(),
            fs_type: fs_type.as_bytes().to_vec(),
            is_local,
            dont_browse,
        }
    }

    #[test]
    fn mac_disk_discovery_excludes_hidden_network_and_snapshots() {
        let entries = vec![
            entry("/", "/dev/disk3s1", "apfs", true, false),
            entry("/Volumes/Photos", "/dev/disk4s1", "exfat", true, false),
            entry("/Volumes/Photos-Dup", "/dev/disk4s1", "exfat", true, false),
            entry("/Volumes/Hidden", "/dev/disk5s1", "apfs", true, true),
            entry(
                "/Volumes/Backups.backupdb",
                "/dev/disk6s1",
                "hfs",
                true,
                false,
            ),
            entry("/Volumes/NAS", "//server/share", "smbfs", false, false),
            entry("/System/Volumes/Data", "/dev/disk3s5", "apfs", true, false),
            entry("/Volumes/Auto", "map auto_home", "autofs", false, false),
            entry("/Volumes/Fuse", "/dev/disk7s1", "macfuse", true, false),
        ];
        let (roots, boundaries) = select_local_drives(&entries);
        assert_eq!(
            roots,
            vec![PathBuf::from("/"), PathBuf::from("/Volumes/Photos")]
        );
        assert_eq!(boundaries.len(), entries.len());
    }
}
