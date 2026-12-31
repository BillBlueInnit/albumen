//! Exact Duplicate Finder facade (`file_size` + full `ContentHash`) with
//! deterministic keep-best recommendations and safe Recycle Bin integration
//! (M3 Wave 1 WP-M3-5, ADR 0007, ADR 0010, ADR 0020).

use std::path::{Path, PathBuf};

use albumen_db::dedupe::{DuplicateGroup, DuplicateMember};
use albumen_db::{find_exact_duplicates, open_index_reader};
use albumen_model::{ContentHash, FileId, FileStatus, VolumeId};
use std::collections::{HashMap, HashSet};

use crate::EngineError;
use crate::albums::{AlbumsError, AlbumsService};
use crate::engine::validate_rel_path;

/// Heuristic used to suggest which copy in a duplicate group to keep.
///
/// Regardless of policy, online non-cloud local files always take strict
/// precedence over offline volumes, which take precedence over cloud placeholders.
/// Next come Live Photos, whose moving part a copy without it would lose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeepBestPolicy {
    /// Prefer highest pixel area, then clean filename without copy suffixes,
    /// shortest path, EXIF timestamp presence, and lowest `FileId`.
    #[default]
    HighestResThenShortestCleanPath,
    /// Prefer copy with EXIF timestamp, then clean filename, shortest path, and lowest `FileId`.
    PreferExifThenShortestPath,
    /// Prefer shortest clean path (fewest copy suffixes / shortest length), then lowest `FileId`.
    ShortestPath,
}

/// UI-ready member row inside a [`DuplicateGroupView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMemberView {
    pub file_id: FileId,
    pub volume_id: VolumeId,
    pub file_name: String,
    pub folder_label: String,
    pub rel_path: String,
    pub file_size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub status: FileStatus,
    pub is_online: bool,
    pub is_cloud_placeholder: bool,
    pub has_exif_time: bool,
    pub has_copy_suffix: bool,
    pub suggested_keep: bool,
    /// `true` only for online non-cloud copies that are not the recommended keep target.
    pub can_recycle: bool,
}

/// Exact duplicate group returned by [`DedupeService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateGroupView {
    pub content_hash: ContentHash,
    pub file_size: u64,
    pub reclaimable_bytes: u64,
    pub recommended_keep_file_id: Option<FileId>,
    pub members: Vec<DuplicateMemberView>,
}

/// Safe resolved on-disk path for a duplicate group member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDuplicatePath {
    pub file_id: FileId,
    pub path: PathBuf,
    pub file_name: String,
    pub rel_path: String,
    pub is_cloud_placeholder: bool,
    pub is_online: bool,
}

/// Concrete exact-duplicate facade over `cache/index.db` v2.
#[derive(Debug, Default, Clone, Copy)]
pub struct DedupeService;

// Scan hashes for large files cover only sampled ranges. Never use a sample
// match alone to authorize recycling an exact duplicate.
fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    #[cfg(windows)]
    use albumen_platform_win::fs::open_local_readonly_no_recall as open;
    use std::io::Read;
    #[cfg(not(windows))]
    let open = |p: &Path| std::fs::File::open(p);
    let (mut first, mut second) = (open(a)?, open(b)?);
    let (left, right) = (first.metadata()?, second.metadata()?);
    let mut remaining = left.len();
    if remaining == 0 || remaining != right.len() {
        return Ok(false);
    }
    let mut x = vec![0; 65536];
    let mut y = vec![0; 65536];
    while remaining > 0 {
        let n = remaining.min(x.len() as u64) as usize;
        first.read_exact(&mut x[..n])?;
        second.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    let (end_a, end_b) = (first.metadata()?, second.metadata()?);
    Ok(end_a.len() == left.len()
        && end_b.len() == right.len()
        && end_a.modified()? == left.modified()?
        && end_b.modified()? == right.modified()?)
}

impl DedupeService {
    /// Lists exact duplicate groups from `cache/index.db` at `index_db_path`,
    /// ordered by reclaimable bytes descending then `content_hash` ascending.
    ///
    /// Never recommends keeping a cloud placeholder over a local copy, and never
    /// marks cloud placeholders, offline copies, or the recommended keep copy as
    /// `can_recycle`.
    pub fn find_duplicates(
        index_db_path: &Path,
        include_offline: bool,
        policy: KeepBestPolicy,
    ) -> Result<Vec<DuplicateGroupView>, EngineError> {
        let reader = open_index_reader(index_db_path)?;
        let groups = find_exact_duplicates(&reader, include_offline, 2)?;
        let mut views: Vec<DuplicateGroupView> = groups
            .into_iter()
            .filter(|g| g.members.len() >= 2)
            .map(|g| build_group_view(g, policy))
            .collect();
        views.sort_by(|a, b| {
            b.reclaimable_bytes
                .cmp(&a.reclaimable_bytes)
                .then_with(|| a.content_hash.cmp(&b.content_hash))
        });
        Ok(views)
    }

    /// Resolves `file_ids` strictly from `cache/index.db` (`volumes.mount_point + files.rel_path`),
    /// validating every relative path against traversal (`..`, absolute, drive-prefixed) escapes.
    pub fn resolve_member_paths(
        index_db_path: &Path,
        file_ids: &[FileId],
    ) -> Result<Vec<ResolvedDuplicatePath>, EngineError> {
        if file_ids.is_empty() {
            return Ok(Vec::new());
        }
        let reader = open_index_reader(index_db_path)?;
        let volumes: HashMap<_, _> = reader
            .list_volumes()?
            .into_iter()
            .map(|v| (v.id, v))
            .collect();
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(file_ids.len());
        for &id in file_ids {
            if !seen.insert(id) {
                continue;
            }
            let Some(item) = reader.get_item_by_id(id)? else {
                continue;
            };
            let Some(safe_rel) = validate_rel_path(&item.rel_path) else {
                return Err(EngineError::InvalidArgument(
                    "indexed relative path failed traversal check".to_owned(),
                ));
            };
            let Some(vol) = volumes.get(&item.entry.volume_id) else {
                continue;
            };
            let normalized = item.rel_path.replace('\\', "/");
            let file_name = normalized
                .rsplit('/')
                .next()
                .unwrap_or(&normalized)
                .to_owned();
            if vol.mount_point.contains('\0') {
                return Err(EngineError::InvalidArgument(
                    "invalid volume root".to_owned(),
                ));
            }
            let mount = albumen_scan::strip_verbatim_prefix(PathBuf::from(&vol.mount_point));
            if !mount.is_absolute()
                || mount
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(EngineError::InvalidArgument(
                    "invalid volume root".to_owned(),
                ));
            }
            let (path, root_usable) = match albumen_scan::resolve_user_root(&mount) {
                Ok(real_mount) => (real_mount.join(safe_rel), true),
                Err(_) => (mount.join(safe_rel), false),
            };
            let leaf_safe = !root_usable
                || match std::fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        #[cfg(windows)]
                        let reparse = {
                            use std::os::windows::fs::MetadataExt;
                            meta.file_attributes() & 0x0400 != 0
                        };
                        #[cfg(not(windows))]
                        let reparse = false;
                        meta.is_file() && !meta.file_type().is_symlink() && !reparse
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                    Err(_) => false,
                };
            let is_online = root_usable
                && vol.is_online
                && item.entry.status == FileStatus::Online
                && !item.entry.is_cloud_placeholder
                && crate::albums::safe_ancestors(&path)
                && leaf_safe;
            out.push(ResolvedDuplicatePath {
                file_id: id,
                rel_path: normalized,
                path,
                file_name,
                is_cloud_placeholder: item.entry.is_cloud_placeholder,
                is_online,
            });
        }
        Ok(out)
    }

    /// Recheck both sides immediately before recycling. A missing or disconnected
    /// keeper must never leave a group without a local copy.
    pub fn resolve_recycle_pairs(
        index: &Path,
        pairs: &[(FileId, FileId)],
        require_exact: bool,
    ) -> Result<Vec<(FileId, PathBuf)>, EngineError> {
        let ids: Vec<_> = pairs
            .iter()
            .flat_map(|&(target, keep)| [target, keep])
            .collect();
        let local: HashMap<_, _> = Self::resolve_member_paths(index, &ids)?
            .into_iter()
            .filter(|r| {
                r.is_online
                    && !r.is_cloud_placeholder
                    && crate::albums::validate_recyclable_local_file(&r.path).is_ok()
            })
            .map(|r| (r.file_id, r.path))
            .collect();
        let protected: HashSet<_> = pairs
            .iter()
            .filter_map(|(_, keep)| local.get(keep))
            .collect();
        let mut seen = HashSet::new();
        Ok(pairs
            .iter()
            .filter_map(|(target, keep)| {
                let path = local.get(target)?;
                let keeper = local.get(keep)?;
                if protected.contains(path)
                    || !seen.insert(path)
                    || (require_exact && !same_bytes(path, keeper).unwrap_or(false))
                {
                    return None;
                }
                Some((*target, path.clone()))
            })
            .collect())
    }

    /// The movies that belong to Live Photos among `photos` and are files of their own.
    /// They have to go wherever the photo goes.
    pub fn live_movies(
        index: &Path,
        photos: &[FileId],
    ) -> Result<HashMap<FileId, ResolvedDuplicatePath>, EngineError> {
        let pairs = open_index_reader(index)?.live_movies(photos)?;
        let ids: Vec<FileId> = pairs.iter().map(|&(_, movie)| movie).collect();
        let mut movies: HashMap<FileId, ResolvedDuplicatePath> =
            Self::resolve_member_paths(index, &ids)?
                .into_iter()
                .map(|movie| (movie.file_id, movie))
                .collect();
        Ok(pairs
            .into_iter()
            .filter_map(|(photo, movie)| Some((photo, movies.remove(&movie)?)))
            .collect())
    }

    /// Hide successfully recycled copies from subsequent scans.
    pub fn mark_missing(index: &Path, ids: &[FileId]) -> Result<(), EngineError> {
        albumen_db::IndexDb::mark_items_missing_by_ids(index, ids)?;
        Ok(())
    }

    /// Sends selected duplicate files to the OS Recycle Bin via
    /// [`AlbumsService::move_items_to_recycle_bin`].
    ///
    /// Preserves `ContentHash`-linked album memberships and favorites in
    /// `library.db` so the kept copy retains every curation link.
    pub fn recycle_duplicates(paths: &[PathBuf]) -> Result<(), AlbumsError> {
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        AlbumsService::move_items_to_recycle_bin(&refs)
    }
}

/// Returns `true` when `rel_path`'s file stem carries a common OS/browser
/// duplicate copy suffix (for example `" (1)"`, `" (2)"`, `" - Copy"`, `" - 副本"`, `"_copy"`).
pub fn has_copy_suffix(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(base, _)| base);
    let lower = stem.to_ascii_lowercase();

    if lower.ends_with("_copy")
        || lower.ends_with(" copy")
        || lower.ends_with(" - copy")
        || lower.ends_with("-copy")
        || stem.ends_with(" - 副本")
        || stem.ends_with("副本")
    {
        return true;
    }

    // Match `" (<digits>)"` such as `IMG_001 (1).jpg` or `IMG_001 (12).png`.
    if let Some(prefix) = stem.strip_suffix(')')
        && let Some((head, digits)) = prefix.rsplit_once(" (")
        && !head.is_empty()
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }

    false
}

fn build_group_view(group: DuplicateGroup, policy: KeepBestPolicy) -> DuplicateGroupView {
    let best_idx = group
        .members
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| compare_keep_priority(a, b, policy))
        .map(|(idx, _)| idx);

    let reclaimable_bytes = group
        .file_size
        .saturating_mul(group.members.len().saturating_sub(1) as u64);
    let recommended_keep_file_id = best_idx.map(|i| group.members[i].file_id);

    let members = group
        .members
        .into_iter()
        .enumerate()
        .map(|(idx, m)| {
            let suggested_keep = best_idx == Some(idx);
            let can_recycle = !m.is_cloud_placeholder
                && m.is_online
                && m.status == FileStatus::Online
                && !suggested_keep;
            let normalized = m.rel_path.replace('\\', "/");
            let (folder_label, file_name) = match normalized.rsplit_once('/') {
                Some((dir, name)) => (dir.to_owned(), name.to_owned()),
                None => (String::new(), normalized.clone()),
            };
            DuplicateMemberView {
                file_id: m.file_id,
                volume_id: m.volume_id,
                file_name,
                folder_label,
                has_copy_suffix: has_copy_suffix(&normalized),
                rel_path: normalized,
                file_size: m.file_size,
                width: m.width,
                height: m.height,
                status: m.status,
                is_online: m.is_online,
                is_cloud_placeholder: m.is_cloud_placeholder,
                has_exif_time: m.has_exif_time,
                suggested_keep,
                can_recycle,
            }
        })
        .collect();

    DuplicateGroupView {
        content_hash: group.content_hash,
        file_size: group.file_size,
        reclaimable_bytes,
        recommended_keep_file_id,
        members,
    }
}

/// Lower ordering wins (`Ordering::Less` is a better copy to keep).
fn compare_keep_priority(
    a: &DuplicateMember,
    b: &DuplicateMember,
    policy: KeepBestPolicy,
) -> std::cmp::Ordering {
    let availability = |m: &DuplicateMember| -> u8 {
        if !m.is_cloud_placeholder && m.is_online && m.status == FileStatus::Online {
            0
        } else if !m.is_cloud_placeholder && m.status != FileStatus::CloudPlaceholder {
            1
        } else {
            2
        }
    };
    let area = |m: &DuplicateMember| -> u64 {
        u64::from(m.width.unwrap_or(0)).saturating_mul(u64::from(m.height.unwrap_or(0)))
    };

    // Only one of two copies with the same picture may have its moving part.
    let primary = availability(a)
        .cmp(&availability(b))
        .then_with(|| b.is_live.cmp(&a.is_live));
    if primary != std::cmp::Ordering::Equal {
        return primary;
    }

    let clean_a = has_copy_suffix(&a.rel_path);
    let clean_b = has_copy_suffix(&b.rel_path);

    let by_policy = match policy {
        KeepBestPolicy::HighestResThenShortestCleanPath => area(b)
            .cmp(&area(a))
            .then_with(|| clean_a.cmp(&clean_b))
            .then_with(|| b.has_exif_time.cmp(&a.has_exif_time))
            .then_with(|| a.rel_path.len().cmp(&b.rel_path.len())),
        KeepBestPolicy::PreferExifThenShortestPath => b
            .has_exif_time
            .cmp(&a.has_exif_time)
            .then_with(|| clean_a.cmp(&clean_b))
            .then_with(|| a.rel_path.len().cmp(&b.rel_path.len()))
            .then_with(|| area(b).cmp(&area(a))),
        KeepBestPolicy::ShortestPath => clean_a
            .cmp(&clean_b)
            .then_with(|| a.rel_path.len().cmp(&b.rel_path.len()))
            .then_with(|| area(b).cmp(&area(a)))
            .then_with(|| b.has_exif_time.cmp(&a.has_exif_time)),
    };

    by_policy
        .then_with(|| a.file_id.cmp(&b.file_id))
        .then_with(|| a.rel_path.cmp(&b.rel_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(
        id: i64,
        rel_path: &str,
        w: u32,
        h: u32,
        is_online: bool,
        is_cloud: bool,
        has_exif: bool,
    ) -> DuplicateMember {
        DuplicateMember {
            file_id: FileId(id),
            volume_id: VolumeId(1),
            rel_path: rel_path.to_owned(),
            file_size: 1_000_000,
            width: Some(w),
            height: Some(h),
            status: if is_cloud {
                FileStatus::CloudPlaceholder
            } else if is_online {
                FileStatus::Online
            } else {
                FileStatus::Offline
            },
            is_online,
            is_cloud_placeholder: is_cloud,
            has_exif_time: has_exif,
            is_live: false,
        }
    }

    #[test]
    fn copy_suffix_detection_handles_windows_and_chinese_variants() {
        assert!(has_copy_suffix("2026/IMG_001 (1).jpg"));
        assert!(has_copy_suffix("2026/IMG_001 (12).PNG"));
        assert!(has_copy_suffix("2026/shot - Copy.jpg"));
        assert!(has_copy_suffix("2026/shot_copy.webp"));
        assert!(has_copy_suffix("2026/照片 - 副本.jpg"));
        assert!(!has_copy_suffix("2026/IMG_001.jpg"));
        assert!(!has_copy_suffix("2026/copy_of_notes/IMG_001.jpg"));
    }

    #[test]
    fn keeps_local_over_cloud_and_respects_policy_and_reclaimable_bytes() {
        let group = DuplicateGroup {
            content_hash: ContentHash([2u8; 32]),
            file_size: 2_500_000,
            members: vec![
                member(1, "OneDrive/IMG_100.jpg", 8000, 6000, true, true, true),
                member(2, "2026/IMG_100 (1).jpg", 4000, 3000, true, false, false),
                member(3, "2026/IMG_100.jpg", 4000, 3000, true, false, true),
                member(4, "Archive/IMG_100.jpg", 8000, 6000, false, false, true),
            ],
        };

        let view = build_group_view(group, KeepBestPolicy::HighestResThenShortestCleanPath);
        assert_eq!(view.reclaimable_bytes, 7_500_000);
        // Online non-cloud clean file (id=3) beats cloud (id=1), copy suffix (id=2), offline (id=4).
        assert_eq!(view.recommended_keep_file_id, Some(FileId(3)));
        // Cloud placeholder (id=1), kept copy (id=3), and offline copy (id=4) cannot recycle.
        assert!(!view.members[0].can_recycle);
        assert!(view.members[1].can_recycle);
        assert!(!view.members[2].can_recycle);
        assert!(!view.members[3].can_recycle);

        // Highest-res beats lower-res among online local files.
        let res_group = DuplicateGroup {
            content_hash: ContentHash([3u8; 32]),
            file_size: 1000,
            members: vec![
                member(10, "a.jpg", 1000, 1000, true, false, true),
                member(11, "folder/highres.jpg", 4000, 3000, true, false, false),
            ],
        };
        let by_res = build_group_view(
            res_group.clone(),
            KeepBestPolicy::HighestResThenShortestCleanPath,
        );
        assert_eq!(by_res.recommended_keep_file_id, Some(FileId(11)));
        let by_path = build_group_view(res_group, KeepBestPolicy::ShortestPath);
        assert_eq!(by_path.recommended_keep_file_id, Some(FileId(10)));
        assert!(DedupeService::recycle_duplicates(&[]).is_ok());
    }

    #[test]
    fn resolve_member_paths_joins_safe_paths_and_rejects_traversal() {
        use albumen_db::IndexDb;
        use albumen_model::{
            DualTime, ImageFormat, ItemRecord, MediaEntry, MediaKind, Orientation, TimeSource,
        };
        use tempfile::TempDir;

        let tmp_dir = TempDir::new().unwrap();
        let tmp = albumen_scan::resolve_user_root(tmp_dir.path()).unwrap();
        let db_path = tmp.join("cache/index.db");
        let mut db = IndexDb::open(&db_path).unwrap().db;
        let vol = db
            .upsert_volume("vol-r", tmp.to_str().unwrap(), Some("NTFS"), 1000, true)
            .unwrap();
        let ids = db
            .upsert_items(&[
                ItemRecord {
                    entry: MediaEntry {
                        id: FileId(0),
                        content_hash: Some(ContentHash([1u8; 32])),
                        volume_id: vol,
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
                    rel_path: "2026/a.jpg".to_owned(),
                    file_size: 100,
                    mtime_ns: 1_000_000_000,
                    format: ImageFormat::Jpeg,
                    grid_thumb: None,
                    preview_thumb: None,
                },
                ItemRecord {
                    entry: MediaEntry {
                        id: FileId(0),
                        content_hash: Some(ContentHash([2u8; 32])),
                        volume_id: vol,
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
                    rel_path: "../escape.jpg".to_owned(),
                    file_size: 100,
                    mtime_ns: 1_000_000_000,
                    format: ImageFormat::Jpeg,
                    grid_thumb: None,
                    preview_thumb: None,
                },
            ])
            .unwrap();
        let mut keep = db.get_item_by_id(ids[0]).unwrap().unwrap();
        keep.rel_path = "2026/keeper.jpg".to_owned();
        let keeper = db.upsert_items(&[keep]).unwrap()[0];
        drop(db);

        std::fs::create_dir_all(tmp.join("2026")).unwrap();
        let ok = DedupeService::resolve_member_paths(&db_path, &[ids[0], ids[0]]).unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].file_name, "a.jpg");
        assert_eq!(ok[0].path, tmp.join("2026").join("a.jpg"));
        assert!(ok[0].is_online);

        let target = ids[0];
        use std::io::Write;
        std::fs::File::create_new(&ok[0].path)
            .unwrap()
            .write_all(b"image")
            .unwrap();
        let resolve = |pairs: &[(FileId, FileId)]| {
            DedupeService::resolve_recycle_pairs(&db_path, pairs, true).unwrap()
        };
        assert!(resolve(&[(target, keeper)]).is_empty());
        let mut kept = std::fs::File::create_new(tmp.join("2026/keeper.jpg")).unwrap();
        kept.write_all(b"image").unwrap();
        assert_eq!(
            resolve(&[(target, keeper), (target, keeper)]),
            vec![(target, ok[0].path.clone())]
        );
        assert!(resolve(&[(target, keeper), (keeper, target)]).is_empty());
        kept.write_all(b"changed").unwrap();
        assert!(resolve(&[(target, keeper)]).is_empty());

        let err = DedupeService::resolve_member_paths(&db_path, &[ids[1]]).unwrap_err();
        assert!(matches!(err, EngineError::InvalidArgument(_)));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_member_paths_resolves_symlinked_root_blocks_interior_symlinks_and_protects_keeper() {
        use albumen_db::IndexDb;
        use albumen_model::{
            DualTime, ImageFormat, ItemRecord, MediaEntry, MediaKind, Orientation, TimeSource,
        };
        use std::io::Write;
        use std::os::unix::fs::symlink;
        use tempfile::TempDir;

        let tmp_dir = TempDir::new().unwrap();
        let tmp = albumen_scan::resolve_user_root(tmp_dir.path()).unwrap();
        let real_root = tmp.join("real");
        let link_root = tmp.join("link");
        let outside = tmp.join("outside");
        std::fs::create_dir_all(real_root.join("2026")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&real_root, &link_root).unwrap();
        symlink(&outside, real_root.join("ext_dir")).unwrap();
        symlink(outside.join("ext.jpg"), real_root.join("ext.jpg")).unwrap();

        std::fs::File::create_new(real_root.join("2026/a.jpg"))
            .unwrap()
            .write_all(b"same")
            .unwrap();
        std::fs::File::create_new(outside.join("ext.jpg"))
            .unwrap()
            .write_all(b"same")
            .unwrap();

        let db_path = tmp.join("cache/index.db");
        let mut db = IndexDb::open(&db_path).unwrap().db;
        let vol_link = db
            .upsert_volume("vol-link", link_root.to_str().unwrap(), None, 1000, true)
            .unwrap();
        let vol_real = db
            .upsert_volume("vol-real", real_root.to_str().unwrap(), None, 1000, true)
            .unwrap();
        let rec = |vol, rel: &str| ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: Some(ContentHash([9u8; 32])),
                volume_id: vol,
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
            rel_path: rel.to_owned(),
            file_size: 4,
            mtime_ns: 1_000_000_000,
            format: ImageFormat::Jpeg,
            grid_thumb: None,
            preview_thumb: None,
        };
        let ids = db
            .upsert_items(&[
                rec(vol_link, "2026/a.jpg"),
                rec(vol_real, "2026/a.jpg"),
                rec(vol_link, "ext.jpg"),
                rec(vol_link, "ext_dir/ext.jpg"),
            ])
            .unwrap();
        let vol_dangling = db
            .upsert_volume(
                "vol-dangling",
                tmp.join("missing").to_str().unwrap(),
                None,
                1000,
                true,
            )
            .unwrap();
        let dangling_id = db.upsert_items(&[rec(vol_dangling, "2026/a.jpg")]).unwrap()[0];
        drop(db);

        let resolved = DedupeService::resolve_member_paths(
            &db_path,
            &[ids[0], ids[1], ids[2], ids[3], dangling_id],
        )
        .unwrap();
        assert_eq!(resolved[0].path, real_root.join("2026/a.jpg"));
        assert!(resolved[0].is_online);
        assert_eq!(resolved[1].path, real_root.join("2026/a.jpg"));
        assert!(resolved[1].is_online);
        // Interior file and directory symlinks inside a symlinked root stay blocked.
        assert!(!resolved[2].is_online);
        assert!(!resolved[3].is_online);
        // Missing/dangling volume is offline, not an error.
        assert!(!resolved[4].is_online);

        // Same file reached via symlink volume and real volume must never recycle the keeper.
        assert!(
            DedupeService::resolve_recycle_pairs(&db_path, &[(ids[0], ids[1])], true)
                .unwrap()
                .is_empty()
        );
    }
}
