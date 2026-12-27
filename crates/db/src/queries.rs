//! Timeline day-grouping and folder-tree queries over `cache/index.db` (M1 WP4).

use std::collections::BTreeMap;

use albumen_model::{FileId, FileStatus, ItemRecord, VolumeId};
use rusqlite::{OptionalExtension, params};

use crate::index::{ITEM_SELECT_COLS, IndexReader, row_to_item};
use crate::schema::file_status_to_i64;
use crate::{DbError, map_sqlite};

const MS_PER_DAY: i64 = 86_400_000;

/// Contiguous timeline day bucket computed strictly from `local_wall_ms` (ADR 0011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineDayGroup {
    pub year: i16,
    pub month: u8,
    pub day: u8,
    pub first_index: u64,
    pub count: u64,
}

/// Immediate child directory summary under a library root or subfolder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderChild {
    pub name: String,
    pub rel_dir: String,
    pub direct_file_count: u64,
}

/// Computes contiguous timeline day groups ordered to match
/// `ORDER BY utc_sort_ms DESC, id DESC`, excluding `Missing` rows and grouping
/// strictly by each item's `local_wall_ms` calendar date (never PC local
/// timezone, never `utc_sort_ms`).
///
/// Cross-timezone captures whose UTC instants interleave (for example,
/// `May 2 00:30+09:00`, `May 1 08:00-07:00`, `May 2 00:00+10:00`) intentionally
/// produce split non-contiguous day headers so strict UTC timeline ordering is
/// preserved alongside each photo's capture-location calendar day (ADR 0011).
pub fn timeline_day_groups(reader: &IndexReader) -> Result<Vec<TimelineDayGroup>, DbError> {
    let mut stmt = reader
        .conn()
        .prepare_cached(
            "SELECT local_wall_ms FROM files
             WHERE status != ?1
             ORDER BY utc_sort_ms DESC, id DESC;",
        )
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map([file_status_to_i64(FileStatus::Missing)], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(map_sqlite)?;

    let mut groups: Vec<TimelineDayGroup> = Vec::new();
    let mut index = 0u64;
    for row in rows {
        let wall_ms = row.map_err(map_sqlite)?;
        let (year, month, day) = civil_from_days(wall_ms.div_euclid(MS_PER_DAY));
        match groups.last_mut() {
            Some(last) if last.year == year && last.month == month && last.day == day => {
                last.count = last.count.saturating_add(1);
            }
            _ => {
                groups.push(TimelineDayGroup {
                    year,
                    month,
                    day,
                    first_index: index,
                    count: 1,
                });
            }
        }
        index = index.saturating_add(1);
    }
    Ok(groups)
}

/// Lists immediate child directories of `(volume_id, parent_dir)` along with
/// their direct file counts (excluding `Missing` rows).
///
/// Normalizes `\` separators to `/` and uses indexed prefix bounds when
/// `parent_dir` is non-empty.
pub fn list_folder_children(
    reader: &IndexReader,
    volume_id: VolumeId,
    parent_dir: &str,
) -> Result<Vec<FolderChild>, DbError> {
    let parent = normalize_rel_dir(parent_dir);
    let mut direct_counts: BTreeMap<String, u64> = BTreeMap::new();
    let missing = file_status_to_i64(FileStatus::Missing);

    if parent.is_empty() {
        {
            let mut stmt = reader
                .conn()
                .prepare_cached("SELECT rel_dir FROM dirs WHERE volume_id = ?1;")
                .map_err(map_sqlite)?;
            let rows = stmt
                .query_map([volume_id.0], |row| row.get::<_, String>(0))
                .map_err(map_sqlite)?;
            for row in rows {
                let rel_dir = row.map_err(map_sqlite)?;
                if let Some(child_rel) = immediate_child_dir("", &rel_dir) {
                    direct_counts.entry(child_rel).or_insert(0);
                }
            }
        }

        {
            let mut stmt = reader
                .conn()
                .prepare_cached(
                    "SELECT dir_path, COUNT(*) FROM files
                     WHERE volume_id = ?1 AND status != ?2
                     GROUP BY dir_path;",
                )
                .map_err(map_sqlite)?;
            let rows = stmt
                .query_map(params![volume_id.0, missing], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(map_sqlite)?;
            for row in rows {
                let (dir_path, count_i64) = row.map_err(map_sqlite)?;
                let count = u64::try_from(count_i64).unwrap_or(0);
                let normalized = normalize_rel_dir(&dir_path);
                if let Some(child_rel) = immediate_child_dir("", &normalized) {
                    let entry = direct_counts.entry(child_rel.clone()).or_insert(0);
                    if normalized == child_rel {
                        *entry = entry.saturating_add(count);
                    }
                }
            }
        }
    } else {
        // B-tree prefix range bounds for both `/` (47..48) and legacy `\` (92..93) rows.
        let slash_lo = format!("{parent}/");
        let slash_hi = format!("{parent}0");
        let bs_parent = parent.replace('/', "\\");
        let bs_lo = format!("{bs_parent}\\");
        let bs_hi = format!("{bs_parent}]");

        {
            let mut stmt = reader
                .conn()
                .prepare_cached(
                    "SELECT rel_dir FROM dirs
                     WHERE volume_id = ?1
                       AND ((rel_dir >= ?2 AND rel_dir < ?3) OR (rel_dir >= ?4 AND rel_dir < ?5));",
                )
                .map_err(map_sqlite)?;
            let rows = stmt
                .query_map(
                    params![volume_id.0, slash_lo, slash_hi, bs_lo, bs_hi],
                    |row| row.get::<_, String>(0),
                )
                .map_err(map_sqlite)?;
            for row in rows {
                let rel_dir = row.map_err(map_sqlite)?;
                if let Some(child_rel) = immediate_child_dir(&parent, &rel_dir) {
                    direct_counts.entry(child_rel).or_insert(0);
                }
            }
        }

        {
            let mut stmt = reader
                .conn()
                .prepare_cached(
                    "SELECT dir_path, COUNT(*) FROM files
                     WHERE volume_id = ?1 AND status != ?2
                       AND ((dir_path >= ?3 AND dir_path < ?4) OR (dir_path >= ?5 AND dir_path < ?6))
                     GROUP BY dir_path;",
                )
                .map_err(map_sqlite)?;
            let rows = stmt
                .query_map(
                    params![volume_id.0, missing, slash_lo, slash_hi, bs_lo, bs_hi],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .map_err(map_sqlite)?;
            for row in rows {
                let (dir_path, count_i64) = row.map_err(map_sqlite)?;
                let count = u64::try_from(count_i64).unwrap_or(0);
                let normalized = normalize_rel_dir(&dir_path);
                if let Some(child_rel) = immediate_child_dir(&parent, &normalized) {
                    let entry = direct_counts.entry(child_rel.clone()).or_insert(0);
                    if normalized == child_rel {
                        *entry = entry.saturating_add(count);
                    }
                }
            }
        }
    }

    Ok(direct_counts
        .into_iter()
        .map(|(rel_dir, direct_file_count)| {
            let name = rel_dir
                .rsplit('/')
                .next()
                .unwrap_or(rel_dir.as_str())
                .to_owned();
            FolderChild {
                name,
                rel_dir,
                direct_file_count,
            }
        })
        .collect())
}

/// Queries items living directly inside `(volume_id, rel_dir)` ordered newest-first.
pub fn query_items_in_dir(
    reader: &IndexReader,
    volume_id: VolumeId,
    rel_dir: &str,
    offset: usize,
    limit: usize,
) -> Result<Vec<ItemRecord>, DbError> {
    let slash_dir = normalize_rel_dir(rel_dir);
    let bs_dir = slash_dir.replace('/', "\\");
    let sql = format!(
        "SELECT {ITEM_SELECT_COLS} FROM files f
         WHERE f.volume_id = ?1
           AND (f.dir_path = ?2 OR f.dir_path = ?3)
           AND f.status != ?4
         ORDER BY f.utc_sort_ms DESC, f.id DESC
         LIMIT ?5 OFFSET ?6;"
    );
    let mut stmt = reader.conn().prepare_cached(&sql).map_err(map_sqlite)?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let offset = i64::try_from(offset).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(
            params![
                volume_id.0,
                slash_dir,
                bs_dir,
                file_status_to_i64(FileStatus::Missing),
                limit,
                offset,
            ],
            row_to_item,
        )
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

/// Fetches a single indexed item by primary key using `IndexReader`.
pub fn query_item_by_id(
    reader: &IndexReader,
    file_id: FileId,
) -> Result<Option<ItemRecord>, DbError> {
    reader.get_item_by_id(file_id)
}

/// Fetches a single indexed item by `(volume_id, rel_path)`.
pub fn query_item_by_path(
    reader: &IndexReader,
    volume_id: VolumeId,
    rel_path: &str,
) -> Result<Option<ItemRecord>, DbError> {
    let slash_path = normalize_rel_dir(rel_path);
    let bs_path = slash_path.replace('/', "\\");
    let sql = format!(
        "SELECT {ITEM_SELECT_COLS} FROM files f
         WHERE f.volume_id = ?1 AND (f.rel_path = ?2 OR f.rel_path = ?3);"
    );
    let mut stmt = reader.conn().prepare_cached(&sql).map_err(map_sqlite)?;
    stmt.query_row(params![volume_id.0, slash_path, bs_path], row_to_item)
        .optional()
        .map_err(map_sqlite)
}

/// Keyset-paginated timeline query ordered by `utc_sort_ms DESC, id DESC`,
/// excluding `Missing` rows.
pub fn query_timeline_keyset(
    reader: &IndexReader,
    cursor: Option<(i64, FileId)>,
    limit: usize,
) -> Result<Vec<ItemRecord>, DbError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let missing = file_status_to_i64(FileStatus::Missing);
    let rows = match cursor {
        None => {
            let sql = format!(
                "SELECT {ITEM_SELECT_COLS} FROM files f
                 WHERE f.status != ?1
                 ORDER BY f.utc_sort_ms DESC, f.id DESC
                 LIMIT ?2;"
            );
            let mut stmt = reader.conn().prepare_cached(&sql).map_err(map_sqlite)?;
            let mapped = stmt
                .query_map(params![missing, limit], row_to_item)
                .map_err(map_sqlite)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)?
        }
        Some((utc_ms, id)) => {
            let sql = format!(
                "SELECT {ITEM_SELECT_COLS} FROM files f
                 WHERE f.status != ?1
                   AND (f.utc_sort_ms, f.id) < (?2, ?3)
                 ORDER BY f.utc_sort_ms DESC, f.id DESC
                 LIMIT ?4;"
            );
            let mut stmt = reader.conn().prepare_cached(&sql).map_err(map_sqlite)?;
            let mapped = stmt
                .query_map(params![missing, utc_ms, id.0, limit], row_to_item)
                .map_err(map_sqlite)?;
            mapped.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)?
        }
    };
    Ok(rows)
}

fn normalize_rel_dir(raw: &str) -> String {
    raw.replace('\\', "/").trim_matches('/').to_owned()
}

fn immediate_child_dir(parent: &str, candidate: &str) -> Option<String> {
    let candidate = normalize_rel_dir(candidate);
    if candidate.is_empty() {
        return None;
    }
    if parent.is_empty() {
        let first = candidate.split('/').next()?;
        return (!first.is_empty()).then(|| first.to_owned());
    }
    let rest = candidate.strip_prefix(parent)?.strip_prefix('/')?;
    let next = rest.split('/').next()?;
    (!next.is_empty()).then(|| format!("{parent}/{next}"))
}

/// Howard Hinnant's proleptic Gregorian days-since-1970-01-01 inverse.
fn civil_from_days(z: i64) -> (i16, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y as i16, m as u8, d as u8)
}

#[cfg(test)]
mod tests {
    use albumen_model::{
        DualTime, FileStatus, ImageFormat, ItemRecord, MediaEntry, MediaKind, Orientation,
        TimeSource,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::IndexDb;

    fn make_item(
        vol: VolumeId,
        rel_path: &str,
        local_wall_ms: i64,
        utc_sort_ms: i64,
        tz_offset_min: Option<i16>,
    ) -> ItemRecord {
        ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: None,
                volume_id: vol,
                kind: MediaKind::Image,
                time: DualTime {
                    local_wall_ms,
                    utc_sort_ms,
                    tz_offset_min,
                    source: TimeSource::ExifWithOffset,
                },
                width: Some(100),
                height: Some(100),
                orientation: Orientation::IDENTITY,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
            },
            rel_path: rel_path.to_owned(),
            file_size: 1000,
            mtime_ns: 1_000_000_000,
            format: ImageFormat::Jpeg,
            grid_thumb: None,
            preview_thumb: None,
        }
    }

    #[test]
    fn groups_by_local_wall_ms_and_lists_folder_hierarchy() {
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("index.db")).unwrap().db;
        let vol = db
            .upsert_volume("vol-q", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();
        db.upsert_dirs(
            vol,
            &[
                ("2026".to_owned(), 10),
                ("2026/kyoto".to_owned(), 20),
                ("2026/kyoto/day1".to_owned(), 30),
                ("2026-backup".to_owned(), 40),
            ],
        )
        .unwrap();

        // 2024-05-02 01:00+09:00 == 2024-05-01 16:00 UTC -> MUST group as 2024-05-02!
        let tokyo_wall = 1_714_611_600_000;
        let tokyo_utc = 1_714_579_200_000;
        let utc_wall = 1_714_575_600_000; // 2024-05-01 15:00 UTC
        db.upsert_items(&[
            make_item(vol, "2026/kyoto/a.jpg", tokyo_wall, tokyo_utc, Some(540)),
            make_item(vol, "2026/kyoto/day1/b.jpg", utc_wall, utc_wall, Some(0)),
            make_item(
                vol,
                "2026-backup/c.jpg",
                utc_wall - 1000,
                utc_wall - 1000,
                Some(0),
            ),
        ])
        .unwrap();

        let reader = db.open_reader().unwrap();
        let groups = timeline_day_groups(&reader).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(
            (
                groups[0].year,
                groups[0].month,
                groups[0].day,
                groups[0].count
            ),
            (2024, 5, 2, 1)
        );
        assert_eq!(
            (
                groups[1].year,
                groups[1].month,
                groups[1].day,
                groups[1].first_index,
                groups[1].count
            ),
            (2024, 5, 1, 1, 2)
        );

        let root_children = list_folder_children(&reader, vol, "").unwrap();
        assert_eq!(root_children.len(), 2);
        assert_eq!(root_children[0].rel_dir, "2026");
        assert_eq!(root_children[1].rel_dir, "2026-backup");
        assert_eq!(root_children[1].direct_file_count, 1);

        let sub = list_folder_children(&reader, vol, "2026").unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].rel_dir, "2026/kyoto");
        assert_eq!(sub[0].direct_file_count, 1);

        assert_eq!(
            query_items_in_dir(&reader, vol, "2026/kyoto", 0, 10)
                .unwrap()
                .len(),
            1
        );
        let found = query_item_by_path(&reader, vol, "2026/kyoto/a.jpg")
            .unwrap()
            .unwrap();
        assert_eq!(
            query_item_by_id(&reader, found.entry.id).unwrap(),
            Some(found)
        );

        let p1 = query_timeline_keyset(&reader, None, 2).unwrap();
        assert_eq!(p1.len(), 2);
        let last = &p1[1];
        let p2 = query_timeline_keyset(
            &reader,
            Some((last.entry.time.utc_sort_ms, last.entry.id)),
            2,
        )
        .unwrap();
        assert_eq!(p2.len(), 1);
        assert_eq!(p2[0].rel_path, "2026-backup/c.jpg");

        // Verify row-value keyset seek uses `idx_files_timeline`.
        let plan: String = reader
            .conn()
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM files
                 WHERE status != 2 AND (utc_sort_ms, id) < (1000, 10)
                 ORDER BY utc_sort_ms DESC, id DESC LIMIT 10;",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("idx_files_timeline"),
            "expected idx_files_timeline in plan: {plan}"
        );
    }

    #[test]
    fn normalizes_backslash_paths_and_splits_interleaved_cross_tz_day_headers() {
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("index.db")).unwrap().db;
        let vol = db
            .upsert_volume("vol-bs", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();
        db.upsert_dirs(vol, &[(r"2026\kyoto".to_owned(), 10)])
            .unwrap();

        // Interleaved UTC order:
        // 1. May 2 00:30+09:00 == May 1 15:30 UTC
        // 2. May 1 08:00-07:00 == May 1 15:00 UTC
        // 3. May 2 00:00+10:00 == May 1 14:00 UTC
        let m1_1530_utc = 1_714_577_400_000;
        let m1_1500_utc = 1_714_575_600_000;
        let m1_1400_utc = 1_714_572_000_000;
        db.upsert_items(&[
            make_item(
                vol,
                r"2026\kyoto\east1.jpg",
                m1_1530_utc + 540 * 60_000,
                m1_1530_utc,
                Some(540),
            ),
            make_item(
                vol,
                r"2026\kyoto\west.jpg",
                m1_1500_utc - 420 * 60_000,
                m1_1500_utc,
                Some(-420),
            ),
            make_item(
                vol,
                r"2026\kyoto\east2.jpg",
                m1_1400_utc + 600 * 60_000,
                m1_1400_utc,
                Some(600),
            ),
        ])
        .unwrap();

        let reader = db.open_reader().unwrap();
        let root = list_folder_children(&reader, vol, "").unwrap();
        assert_eq!(root.len(), 1);
        assert_eq!(root[0].rel_dir, "2026");

        let sub = list_folder_children(&reader, vol, "2026").unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].rel_dir, "2026/kyoto");
        assert_eq!(sub[0].direct_file_count, 3);

        assert_eq!(
            query_items_in_dir(&reader, vol, "2026/kyoto", 0, 10)
                .unwrap()
                .len(),
            3
        );
        assert!(
            query_item_by_path(&reader, vol, "2026/kyoto/east1.jpg")
                .unwrap()
                .is_some()
        );

        let groups = timeline_day_groups(&reader).unwrap();
        let summary: Vec<_> = groups
            .iter()
            .map(|g| (g.year, g.month, g.day, g.first_index, g.count))
            .collect();
        assert_eq!(
            summary,
            vec![(2024, 5, 2, 0, 1), (2024, 5, 1, 1, 1), (2024, 5, 2, 2, 1),]
        );
    }
}
