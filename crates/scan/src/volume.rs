use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use albumen_model::{FileStatus, ItemRecord, VolumeId};

use crate::ScanError;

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
        let abs = std::path::absolute(path)?;
        let mount_point = abs
            .to_str()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?
            .to_owned();
        #[cfg(windows)]
        {
            let vol = albumen_platform_win::fs::resolve_volume(&abs)?;
            let suffix = abs.strip_prefix(&vol.mount_point).unwrap_or(&abs);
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
