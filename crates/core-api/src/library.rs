//! Library root, folder-tree, and local-day timeline query facade (M1 WP4).
//!
//! Keeps `albumen-db` and OS types out of `crates/app` (ADR 0005).

use std::path::Path;
use std::sync::Mutex;

use albumen_db::{IndexReader, open_index_reader};
use albumen_model::{ItemRecord, VolumeId};

use crate::EngineError;

/// Summary of a configured storage volume root for the Folders sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSummary {
    pub volume_id: VolumeId,
    pub label: String,
    pub mount_point: String,
    pub is_online: bool,
}

/// Immediate child folder entry inside the Folders view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEntry {
    pub name: String,
    pub rel_dir: String,
    pub direct_file_count: u64,
    pub is_offline: bool,
}

/// Breadcrumb segment `(display_name, rel_dir)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreadcrumbItem {
    pub label: String,
    pub rel_dir: String,
}

/// Complete listing of one folder inside a tracked volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderListing {
    pub volume_id: VolumeId,
    pub current_dir: String,
    pub breadcrumbs: Vec<BreadcrumbItem>,
    pub subdirs: Vec<FolderEntry>,
    pub is_offline: bool,
}

/// Contiguous timeline day bucket grouped strictly by capture-location wall clock (ADR 0011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineSectionInfo {
    pub year: i16,
    pub month: u8,
    pub day: u8,
    pub first_index: u64,
    pub count: u64,
}

/// Concrete read-only library query handle exposing Folders and Timeline data to the UI.
#[derive(Debug)]
pub struct LibraryQueryHandle {
    reader: Mutex<IndexReader>,
}

impl LibraryQueryHandle {
    /// Opens a dedicated read-only query connection to `cache/index.db`.
    pub fn open_index(index_db_path: &Path) -> Result<Self, EngineError> {
        let reader = open_index_reader(index_db_path)?;
        Ok(Self {
            reader: Mutex::new(reader),
        })
    }

    /// Lists all tracked library volume roots, preserving unplugged drives as offline.
    pub fn list_roots(&self) -> Result<Vec<RootSummary>, EngineError> {
        let vols = {
            let reader = self.reader.lock().map_err(|_| EngineError::LockPoisoned)?;
            reader.list_volumes()?
        };
        Ok(vols
            .into_iter()
            .map(|v| RootSummary {
                volume_id: v.id,
                label: v.mount_point.clone(),
                mount_point: v.mount_point,
                is_online: v.is_online,
            })
            .collect())
    }

    /// Lists immediate subdirectories and breadcrumb segments for `(volume_id, current_dir)`.
    ///
    /// Returns [`EngineError::InvalidArgument`] if `volume_id` does not exist in `index.db`
    /// (distinct from an existing volume whose `is_online` flag is `false`).
    pub fn list_folder(
        &self,
        volume_id: VolumeId,
        current_dir: &str,
    ) -> Result<FolderListing, EngineError> {
        let normalized = current_dir.replace('\\', "/").trim_matches('/').to_owned();
        let (is_offline, children) = {
            let reader = self.reader.lock().map_err(|_| EngineError::LockPoisoned)?;
            let vol = reader
                .list_volumes()?
                .into_iter()
                .find(|v| v.id == volume_id)
                .ok_or_else(|| {
                    EngineError::InvalidArgument(format!("volume {} not found", volume_id.0))
                })?;
            let children = albumen_db::list_folder_children(&reader, volume_id, &normalized)?;
            (!vol.is_online, children)
        };
        Ok(FolderListing {
            volume_id,
            breadcrumbs: build_breadcrumbs(&normalized),
            subdirs: children
                .into_iter()
                .map(|c| FolderEntry {
                    name: c.name,
                    rel_dir: c.rel_dir,
                    direct_file_count: c.direct_file_count,
                    is_offline,
                })
                .collect(),
            current_dir: normalized,
            is_offline,
        })
    }

    /// Queries a page of items living directly inside `(volume_id, rel_dir)`.
    pub fn list_items_in_dir(
        &self,
        volume_id: VolumeId,
        rel_dir: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ItemRecord>, EngineError> {
        let normalized = rel_dir.replace('\\', "/").trim_matches('/').to_owned();
        let reader = self.reader.lock().map_err(|_| EngineError::LockPoisoned)?;
        let exists = reader.list_volumes()?.iter().any(|v| v.id == volume_id);
        if !exists {
            return Err(EngineError::InvalidArgument(format!(
                "volume {} not found",
                volume_id.0
            )));
        }
        Ok(albumen_db::query_items_in_dir(
            &reader,
            volume_id,
            &normalized,
            offset,
            limit,
        )?)
    }

    /// Returns contiguous timeline day sections grouped by `local_wall_ms` (ADR 0011).
    pub fn timeline_sections(&self) -> Result<Vec<TimelineSectionInfo>, EngineError> {
        let groups = {
            let reader = self.reader.lock().map_err(|_| EngineError::LockPoisoned)?;
            albumen_db::timeline_day_groups(&reader)?
        };
        Ok(groups
            .into_iter()
            .map(|g| TimelineSectionInfo {
                year: g.year,
                month: g.month,
                day: g.day,
                first_index: g.first_index,
                count: g.count,
            })
            .collect())
    }
}

/// Builds root-to-leaf breadcrumb segments from a `/`-separated relative directory path.
pub fn build_breadcrumbs(rel_dir: &str) -> Vec<BreadcrumbItem> {
    let mut crumbs = vec![BreadcrumbItem {
        label: String::new(), // empty label rendered as localized root name in UI
        rel_dir: String::new(),
    }];
    let trimmed = rel_dir.trim_matches('/');
    if trimmed.is_empty() {
        return crumbs;
    }
    let mut accum = String::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            continue;
        }
        if !accum.is_empty() {
            accum.push('/');
        }
        accum.push_str(seg);
        crumbs.push(BreadcrumbItem {
            label: seg.to_owned(),
            rel_dir: accum.clone(),
        });
    }
    crumbs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_breadcrumbs_cleanly() {
        let crumbs = build_breadcrumbs("/2026/kyoto/day1/");
        assert_eq!(crumbs.len(), 4);
        assert_eq!(crumbs[0].rel_dir, "");
        assert_eq!(crumbs[1].label, "2026");
        assert_eq!(crumbs[1].rel_dir, "2026");
        assert_eq!(crumbs[3].label, "day1");
        assert_eq!(crumbs[3].rel_dir, "2026/kyoto/day1");
    }

    #[test]
    fn distinguishes_missing_volume_from_offline_and_lists_leaf_items() {
        use albumen_db::IndexDb;
        use albumen_model::{
            DualTime, FileId, FileStatus, ImageFormat, MediaEntry, MediaKind, Orientation,
            TimeSource,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("index.db");
        let mut db = IndexDb::open(&db_path).unwrap().db;
        let offline_vol = db
            .upsert_volume("vol-off", "E:\\", Some("exFAT"), 1000, false)
            .unwrap();
        let online_vol = db
            .upsert_volume("vol-on", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();
        db.upsert_items(&[ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: None,
                volume_id: online_vol,
                kind: MediaKind::Image,
                time: DualTime {
                    local_wall_ms: 1000,
                    utc_sort_ms: 1000,
                    tz_offset_min: Some(0),
                    source: TimeSource::ExifWithOffset,
                },
                width: Some(100),
                height: Some(100),
                orientation: Orientation::IDENTITY,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
            },
            rel_path: "2026/leaf/a.jpg".to_owned(),
            file_size: 123,
            mtime_ns: 1_000_000_000,
            format: ImageFormat::Jpeg,
            grid_thumb: None,
            preview_thumb: None,
        }])
        .unwrap();
        drop(db);

        let handle = LibraryQueryHandle::open_index(&db_path).unwrap();
        let missing_err = handle.list_folder(VolumeId(9999), "").unwrap_err();
        assert!(matches!(missing_err, EngineError::InvalidArgument(_)));
        let missing_items_err = handle
            .list_items_in_dir(VolumeId(9999), "", 0, 10)
            .unwrap_err();
        assert!(matches!(missing_items_err, EngineError::InvalidArgument(_)));

        let offline = handle.list_folder(offline_vol, "").unwrap();
        assert!(offline.is_offline);

        let items = handle
            .list_items_in_dir(online_vol, r"2026\leaf", 0, 10)
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].rel_path, "2026/leaf/a.jpg");
    }
}
