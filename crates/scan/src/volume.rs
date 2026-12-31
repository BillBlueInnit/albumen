use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use albumen_model::{FileStatus, ItemRecord, VolumeId};

use crate::ScanError;

const MAX_SYMLINK_HOPS: usize = 40;

enum OwnedComp {
    Prefix(OsString),
    Root,
    Parent,
    Normal(OsString),
}

/// Strips Windows extended-length verbatim prefixes (`\\?\X:\` and `\\?\UNC\server\share`)
/// while preserving device/volume paths such as `\\?\Volume{...}\` and `\\.\pipe\...`.
///
/// Purely lexical: safe to call on offline paths and in tests on every platform.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        match strip_verbatim_utf16(&units) {
            Some(stripped) => PathBuf::from(OsString::from_wide(&stripped)),
            None => path,
        }
    }
    #[cfg(not(windows))]
    {
        let Some(text) = path.to_str() else {
            return path;
        };
        let units: Vec<u16> = text.encode_utf16().collect();
        match strip_verbatim_utf16(&units) {
            Some(stripped) => match String::from_utf16(&stripped) {
                Ok(out) => PathBuf::from(out),
                Err(_) => path,
            },
            None => path,
        }
    }
}

pub(crate) fn strip_verbatim_utf16(units: &[u16]) -> Option<Vec<u16>> {
    const BS: u16 = b'\\' as u16;
    const Q: u16 = b'?' as u16;
    const COLON: u16 = b':' as u16;
    if units.len() < 7 || units[0] != BS || units[1] != BS || units[2] != Q || units[3] != BS {
        return None;
    }
    // Drive letter verbatim path: `\\?\X:\...` -> `X:\...`.
    if is_ascii_alpha_u16(units[4]) && units[5] == COLON && units[6] == BS {
        return Some(units[4..].to_vec());
    }
    // UNC verbatim path: `\\?\UNC\server\share...` -> `\\server\share...`.
    if units.len() >= 11
        && eq_ascii_ignore_case_u16(units[4], b'U')
        && eq_ascii_ignore_case_u16(units[5], b'N')
        && eq_ascii_ignore_case_u16(units[6], b'C')
        && units[7] == BS
    {
        let after = &units[8..];
        let sep = after.iter().position(|&c| c == BS)?;
        if sep == 0 || sep + 1 >= after.len() || after[sep + 1] == BS {
            return None;
        }
        let mut out = Vec::with_capacity(2 + after.len());
        out.push(BS);
        out.push(BS);
        out.extend_from_slice(after);
        return Some(out);
    }
    None
}

fn is_ascii_alpha_u16(unit: u16) -> bool {
    matches!(unit, 0x41..=0x5a | 0x61..=0x7a)
}

fn eq_ascii_ignore_case_u16(unit: u16, upper_ascii: u8) -> bool {
    u8::try_from(unit).is_ok_and(|b| b.to_ascii_uppercase() == upper_ascii)
}

/// Resolves a user-selected library root directory (including symlinks, symlinked
/// ancestors, and Windows junctions) to its canonical real path without a `\\?\`
/// verbatim prefix.
///
/// Rejects relative paths, `..` segments, symlink loops, dangling links, and
/// non-directory targets.
pub fn resolve_user_root(path: &Path) -> io::Result<PathBuf> {
    let input = strip_verbatim_prefix(path.to_path_buf());
    if input.as_os_str().as_encoded_bytes().contains(&0)
        || !input.is_absolute()
        || input
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "library root must be an absolute path without parent segments",
        ));
    }
    #[cfg(windows)]
    let canonical = {
        let extended = albumen_platform_win::fs::to_extended_length_path(&input);
        fs::canonicalize(Path::new(&extended))?
    };
    #[cfg(not(windows))]
    let canonical = fs::canonicalize(&input)?;
    let resolved = strip_verbatim_prefix(canonical);
    #[cfg(windows)]
    let meta = {
        let extended = albumen_platform_win::fs::to_extended_length_path(&resolved);
        fs::symlink_metadata(Path::new(&extended))?
    };
    #[cfg(not(windows))]
    let meta = fs::symlink_metadata(&resolved)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "library root is not a directory",
        ));
    }
    Ok(resolved)
}

/// Follows existing symlink prefixes (including Windows junctions) lexically with a
/// bounded hop limit so offline/unplugged symlinked volumes can still be matched to
/// their configured root without failing on a missing target.
///
/// Returns `None` for relative paths, paths containing `..`, NUL bytes, empty targets,
/// or symlink loops.
pub fn resolve_path_lexical(path: &Path) -> Option<PathBuf> {
    let input = strip_verbatim_prefix(path.to_path_buf());
    if input.as_os_str().is_empty()
        || input.as_os_str().as_encoded_bytes().contains(&0)
        || !input.is_absolute()
        || input
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let mut current = PathBuf::new();
    let mut queue = push_owned_components(&input);
    let mut hops = 0usize;
    while let Some(comp) = queue.pop_front() {
        match comp {
            OwnedComp::Prefix(prefix) => current.push(prefix),
            OwnedComp::Root => current.push(std::path::MAIN_SEPARATOR_STR),
            OwnedComp::Parent => {
                current.pop();
            }
            OwnedComp::Normal(name) => {
                let next = current.join(&name);
                #[cfg(windows)]
                let read = {
                    let extended = albumen_platform_win::fs::to_extended_length_path(&next);
                    fs::read_link(Path::new(&extended))
                };
                #[cfg(not(windows))]
                let read = fs::read_link(&next);
                match read {
                    Ok(target) => {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return None;
                        }
                        let target = strip_verbatim_prefix(target);
                        if target.as_os_str().is_empty() {
                            return None;
                        }
                        let has_prefix = target
                            .components()
                            .any(|c| matches!(c, Component::Prefix(_)));
                        let has_root = target.components().any(|c| matches!(c, Component::RootDir));
                        if has_prefix {
                            current.clear();
                        } else if has_root {
                            let prefix = current.components().find_map(|c| match c {
                                Component::Prefix(p) => Some(p.as_os_str().to_os_string()),
                                _ => None,
                            });
                            current.clear();
                            if let Some(p) = prefix {
                                current.push(p);
                            }
                        }
                        let prep = push_owned_components(&target);
                        for item in prep.into_iter().rev() {
                            queue.push_front(item);
                        }
                    }
                    Err(_) => current = next,
                }
            }
        }
    }
    (!current.as_os_str().is_empty()).then(|| strip_verbatim_prefix(current))
}

fn push_owned_components(path: &Path) -> VecDeque<OwnedComp> {
    let mut out = VecDeque::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push_back(OwnedComp::Prefix(p.as_os_str().to_os_string())),
            Component::RootDir => out.push_back(OwnedComp::Root),
            Component::CurDir => {}
            Component::ParentDir => out.push_back(OwnedComp::Parent),
            Component::Normal(s) => out.push_back(OwnedComp::Normal(s.to_os_string())),
        }
    }
    out
}

/// Resolved storage volume identity for a configured library root (ADR 0007).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoot {
    pub volume_key: String,
    pub mount_point: String,
    pub fs_type: Option<String>,
    pub is_network: bool,
    pub root_path: PathBuf,
}

/// Tracks online/offline volumes so unplugged drives never cause index deletions.
#[derive(Debug, Default)]
pub struct VolumeTracker {
    by_key: HashMap<String, VolumeId>,
    online: HashSet<VolumeId>,
}

impl VolumeTracker {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Index paths are relative to the scanned folder, not the drive. Include
    /// its volume-relative suffix so sibling roots cannot overwrite each other.
    pub fn resolve_root(path: &Path) -> Result<ResolvedRoot, ScanError> {
        let abs = resolve_user_root(path)?;
        let mount_point = abs
            .to_str()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?
            .to_owned();
        #[cfg(windows)]
        {
            let vol = albumen_platform_win::fs::resolve_volume(&abs)?;
            let vol_mount = strip_verbatim_prefix(PathBuf::from(&vol.mount_point));
            let suffix = abs.strip_prefix(&vol_mount).unwrap_or(&abs);
            let digest = blake3::hash(suffix.as_os_str().as_encoded_bytes());
            Ok(ResolvedRoot {
                volume_key: format!("{}:root:{}", vol.volume_key, digest.to_hex()),
                mount_point,
                fs_type: vol.fs_type,
                is_network: vol.is_network,
                root_path: abs,
            })
        }
        #[cfg(target_os = "linux")]
        if let Some(location) = albumen_platform_linux::mounts::locate(&abs) {
            let suffix = blake3::hash(location.path_in_fs.as_os_str().as_encoded_bytes());
            return Ok(ResolvedRoot {
                volume_key: format!("{}:root:{}", location.fs_key, suffix.to_hex()),
                mount_point,
                fs_type: Some(location.fs_type),
                is_network: location.is_network,
                root_path: abs,
            });
        }
        #[cfg(not(windows))]
        {
            let volume_key = format!("path:{}", abs.display());
            Ok(ResolvedRoot {
                volume_key,
                mount_point,
                fs_type: None,
                is_network: false,
                root_path: abs,
            })
        }
    }

    /// Records the mapping between a canonical `volume_key` and its [`VolumeId`].
    pub fn register_volume(&mut self, volume_key: String, volume_id: VolumeId) {
        self.by_key.insert(volume_key, volume_id);
    }

    /// Looks up a previously registered [`VolumeId`] by `volume_key`.
    pub fn volume_id_for_key(&self, volume_key: &str) -> Option<VolumeId> {
        self.by_key.get(volume_key).copied()
    }

    /// Marks `volume_id` as currently mounted/reachable.
    pub fn mark_online(&mut self, volume_id: VolumeId) {
        self.online.insert(volume_id);
    }

    /// Marks `volume_id` as currently unmounted/unreachable without dropping its items.
    pub fn mark_offline(&mut self, volume_id: VolumeId) {
        self.online.remove(&volume_id);
    }

    /// Returns whether `volume_id` is currently online.
    pub fn is_online(&self, volume_id: VolumeId) -> bool {
        self.online.contains(&volume_id)
    }

    /// Returns `true` only when missing files on `volume_id` may be marked deleted.
    pub fn should_delete_missing(&self, volume_id: VolumeId) -> bool {
        self.is_online(volume_id)
    }

    /// Lists all tracked volumes that are currently offline.
    pub fn offline_volumes(&self) -> Vec<VolumeId> {
        self.by_key
            .values()
            .copied()
            .filter(|id| !self.online.contains(id))
            .collect()
    }
}

/// Marks items belonging to an unmounted volume as [`FileStatus::Offline`]
/// without removing them or clearing `is_cloud_placeholder` (ADR 0007).
pub fn mark_volume_items_offline(items: &mut [ItemRecord], volume_id: VolumeId) {
    for item in items {
        if item.entry.volume_id == volume_id {
            item.entry.status = FileStatus::Offline;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_verbatim_prefix_handles_drive_unc_and_preserves_device_paths() {
        let cases = [
            (r"\\?\C:\Photos", r"C:\Photos"),
            (r"\\?\c:\Photos\2026", r"c:\Photos\2026"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\UNC\server\share\Photos", r"\\server\share\Photos"),
            (r"\\?\unc\server\share", r"\\server\share"),
            // Must remain untouched:
            (
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\",
            ),
            (r"\\.\pipe\albumen", r"\\.\pipe\albumen"),
            (r"\\?\pipe\albumen", r"\\?\pipe\albumen"),
            (r"\\?\UNC\", r"\\?\UNC\"),
            (r"\\?\UNC\server\", r"\\?\UNC\server\"),
            (r"\\?\UNC\\share", r"\\?\UNC\\share"),
            (r"\\?\UNC\server\\share", r"\\?\UNC\server\\share"),
            (r"C:\Photos", r"C:\Photos"),
            ("/home/user/Photos", "/home/user/Photos"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                strip_verbatim_prefix(PathBuf::from(input)),
                PathBuf::from(expected),
                "input: {input}"
            );
        }
        // Direct UTF-16 check covers unpaired surrogates on every platform.
        let mut wide: Vec<u16> = r"\\?\D:\pic-".encode_utf16().collect();
        wide.push(0xD800);
        let stripped = strip_verbatim_utf16(&wide).expect("strip drive prefix");
        assert_eq!(stripped, wide[4..]);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_user_root_and_lexical_handle_symlinks_and_reject_bad_paths() {
        use std::os::unix::fs::symlink;

        let tmp_dir = tempfile::tempdir().unwrap();
        let tmp = tmp_dir.path().canonicalize().unwrap();
        let real_parent = tmp.join("real-parent");
        let real_dir = real_parent.join("photos");
        fs::create_dir_all(&real_dir).unwrap();

        let ancestor_link = tmp.join("anc");
        symlink(&real_parent, &ancestor_link).unwrap();
        let rel_link = tmp.join("rel-link");
        symlink(Path::new("real-parent/photos"), &rel_link).unwrap();
        let chain_link = tmp.join("chain");
        symlink(&rel_link, &chain_link).unwrap();

        assert_eq!(
            resolve_user_root(&ancestor_link.join("photos")).unwrap(),
            real_dir
        );
        assert_eq!(resolve_user_root(&rel_link).unwrap(), real_dir);
        assert_eq!(resolve_user_root(&chain_link).unwrap(), real_dir);
        assert_eq!(
            resolve_path_lexical(&chain_link).as_deref(),
            Some(real_dir.as_path())
        );

        // Unplugged/dangling target: strict fails, lexical still resolves target path.
        let unplugged_target = tmp.join("missing-drive").join("photos");
        let unplugged_link = tmp.join("unplugged-link");
        symlink(&unplugged_target, &unplugged_link).unwrap();
        assert!(resolve_user_root(&unplugged_link).is_err());
        assert_eq!(
            resolve_path_lexical(&unplugged_link).as_deref(),
            Some(unplugged_target.as_path())
        );

        // Relative symlink crossing a parent dir to a missing target.
        let rel_missing = tmp.join("rel-missing");
        symlink(Path::new("../nope/dir"), &rel_missing).unwrap();
        assert_eq!(
            resolve_path_lexical(&rel_missing),
            Some(tmp.parent().unwrap().join("nope/dir"))
        );

        // Symlink loop, symlink-to-file, relative path, and `..` segment are rejected.
        let loop_a = tmp.join("loop-a");
        let loop_b = tmp.join("loop-b");
        symlink(&loop_b, &loop_a).unwrap();
        symlink(&loop_a, &loop_b).unwrap();
        assert!(resolve_user_root(&loop_a).is_err());
        assert_eq!(resolve_path_lexical(&loop_a), None);

        let file = tmp.join("a.jpg");
        fs::File::create(&file).unwrap();
        let file_link = tmp.join("a-link.jpg");
        symlink(&file, &file_link).unwrap();
        assert!(resolve_user_root(&file_link).is_err());

        assert!(resolve_user_root(Path::new("relative/photos")).is_err());
        assert_eq!(resolve_path_lexical(Path::new("relative/photos")), None);
        assert!(resolve_user_root(&tmp.join("real-parent/../real-parent/photos")).is_err());
        assert_eq!(
            resolve_path_lexical(&tmp.join("real-parent/../real-parent/photos")),
            None
        );

        // VolumeTracker::resolve_root produces identical key/mount_point for symlink & real path.
        let via_real = VolumeTracker::resolve_root(&real_dir).unwrap();
        let via_link = VolumeTracker::resolve_root(&chain_link).unwrap();
        assert_eq!(via_real, via_link);
        assert_eq!(via_link.root_path, real_dir);
    }
}
