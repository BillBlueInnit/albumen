//! Exact duplicate grouping (`file_size` + BLAKE3 `content_hash`) and
//! perceptual-hash candidate listing over `cache/index.db` v2 (M3 WP-M3-3).

use std::collections::BTreeMap;

use albumen_model::{ContentHash, FileId, FileStatus, TimeSource, VolumeId};
use rusqlite::params;

use crate::schema::{file_status_from_i64, file_status_to_i64, time_source_from_i64};
use crate::{DbError, IndexReader, map_sqlite};

/// One file belonging to an exact-duplicate group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMember {
    pub file_id: FileId,
    pub volume_id: VolumeId,
    pub rel_path: String,
    pub file_size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub status: FileStatus,
    pub is_online: bool,
    pub is_cloud_placeholder: bool,
    /// `true` when the item's timestamp is at least EXIF-grade
    /// (`ExifLocalOnly`, `ExifWithGpsOffset`, `ExifWithOffset`, or `UserOverride`).
    pub has_exif_time: bool,
    /// The photo has a moving part, which a copy without it cannot replace.
    pub is_live: bool,
}

/// Group of indexed files sharing identical `file_size` and full `ContentHash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub content_hash: ContentHash,
    pub file_size: u64,
    pub members: Vec<DuplicateMember>,
}

/// Compact `dHash` candidate row loaded from `cache/index.db` for similarity
/// clustering in `albumen-core-api`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhashCandidate {
    pub file_id: FileId,
    pub status: FileStatus,
    /// 64-bit perceptual difference hash (lossless bitcast from SQLite `INTEGER`).
    pub dhash: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub rel_path: String,
    pub is_cloud_placeholder: bool,
    pub is_online: bool,
    pub mtime_ns: i64,
    /// Like [`DuplicateMember::is_live`].
    pub is_live: bool,
}

fn decode_content_hash(blob: &[u8]) -> Result<ContentHash, DbError> {
    let bytes: [u8; 32] = blob.try_into().map_err(|_| DbError::Sqlite {
        message: "corrupt content_hash blob length (expected 32 bytes)".to_owned(),
        code: None,
    })?;
    Ok(ContentHash(bytes))
}

fn reclaimable_bytes_u128(group: &DuplicateGroup) -> u128 {
    let extra = group.members.len().saturating_sub(1) as u128;
    extra.saturating_mul(u128::from(group.file_size))
}

/// Finds exact duplicate groups sharing identical positive `file_size` and
/// 32-byte BLAKE3 `content_hash`, ordered deterministically by reclaimable bytes
/// `(members.len() - 1) * file_size` descending, then `content_hash` ascending.
///
/// * `FileStatus::Missing` rows and zero-byte files are always excluded.
/// * When `include_offline` is `false`, `FileStatus::Offline` rows and rows on
///   offline volumes (`volumes.is_online = 0`) are excluded.
/// * `min_group_size` is clamped to at least `2`.
pub fn find_exact_duplicates(
    reader: &IndexReader,
    include_offline: bool,
    min_group_size: usize,
) -> Result<Vec<DuplicateGroup>, DbError> {
    let min_group = i64::try_from(min_group_size.max(2)).unwrap_or(i64::MAX);
    let missing_code = file_status_to_i64(FileStatus::Missing);
    let offline_code = file_status_to_i64(FileStatus::Offline);

    let (sql, filter_offline) = if include_offline {
        (
            "WITH dup_keys AS (
                 SELECT f.file_size, f.content_hash
                 FROM files f
                 WHERE f.file_size > 0
                   AND typeof(f.content_hash) = 'blob'
                   AND length(f.content_hash) = 32
                   AND f.status != ?1
                   AND f.photo_id IS NULL
                 GROUP BY f.file_size, f.content_hash
                 HAVING COUNT(*) >= ?2
             )
             SELECT
                 f.id, f.volume_id, f.rel_path, f.file_size, f.content_hash,
                 f.width, f.height, f.status, v.is_online,
                 f.is_cloud_placeholder, f.time_source,
                 f.clip_id IS NOT NULL OR f.clip_len IS NOT NULL
             FROM files f
             INNER JOIN volumes v ON v.id = f.volume_id
             INNER JOIN dup_keys d
                 ON d.file_size = f.file_size AND d.content_hash = f.content_hash
             WHERE f.status != ?1
               AND f.photo_id IS NULL
             ORDER BY f.file_size DESC, f.content_hash ASC, f.id ASC;",
            false,
        )
    } else {
        (
            "WITH dup_keys AS (
                 SELECT f.file_size, f.content_hash
                 FROM files f
                 INNER JOIN volumes v ON v.id = f.volume_id
                 WHERE f.file_size > 0
                   AND typeof(f.content_hash) = 'blob'
                   AND length(f.content_hash) = 32
                   AND f.status != ?1
                   AND f.status != ?2
                   AND v.is_online = 1
                   AND f.photo_id IS NULL
                 GROUP BY f.file_size, f.content_hash
                 HAVING COUNT(*) >= ?3
             )
             SELECT
                 f.id, f.volume_id, f.rel_path, f.file_size, f.content_hash,
                 f.width, f.height, f.status, v.is_online,
                 f.is_cloud_placeholder, f.time_source,
                 f.clip_id IS NOT NULL OR f.clip_len IS NOT NULL
             FROM files f
             INNER JOIN volumes v ON v.id = f.volume_id
             INNER JOIN dup_keys d
                 ON d.file_size = f.file_size AND d.content_hash = f.content_hash
             WHERE f.status != ?1
               AND f.status != ?2
               AND v.is_online = 1
               AND f.photo_id IS NULL
             ORDER BY f.file_size DESC, f.content_hash ASC, f.id ASC;",
            true,
        )
    };

    let mut stmt = reader.conn().prepare(sql).map_err(map_sqlite)?;
    let map_row =
        |row: &rusqlite::Row<'_>| -> Result<(u64, ContentHash, DuplicateMember), DbError> {
            let file_id = FileId(row.get::<_, i64>(0).map_err(map_sqlite)?);
            let volume_id = VolumeId(row.get::<_, i64>(1).map_err(map_sqlite)?);
            let rel_path: String = row.get(2).map_err(map_sqlite)?;
            let raw_size: i64 = row.get(3).map_err(map_sqlite)?;
            let file_size = u64::try_from(raw_size).map_err(|_| DbError::Sqlite {
                message: "corrupt negative file_size in index".to_owned(),
                code: None,
            })?;
            let hash_blob: Vec<u8> = row.get(4).map_err(map_sqlite)?;
            let content_hash = decode_content_hash(&hash_blob)?;
            let width = row
                .get::<_, Option<i64>>(5)
                .map_err(map_sqlite)?
                .and_then(|v| u32::try_from(v).ok());
            let height = row
                .get::<_, Option<i64>>(6)
                .map_err(map_sqlite)?
                .and_then(|v| u32::try_from(v).ok());
            let status = file_status_from_i64(row.get::<_, i64>(7).map_err(map_sqlite)?);
            let is_online = row.get::<_, i64>(8).map_err(map_sqlite)? != 0;
            let is_cloud_placeholder = row.get::<_, i64>(9).map_err(map_sqlite)? != 0
                || status == FileStatus::CloudPlaceholder;
            let time_source = time_source_from_i64(row.get::<_, i64>(10).map_err(map_sqlite)?);
            let has_exif_time = time_source.trust_rank() >= TimeSource::ExifLocalOnly.trust_rank();

            Ok((
                file_size,
                content_hash,
                DuplicateMember {
                    file_id,
                    volume_id,
                    rel_path,
                    file_size,
                    width,
                    height,
                    status,
                    is_online,
                    is_cloud_placeholder,
                    has_exif_time,
                    is_live: row.get(11).map_err(map_sqlite)?,
                },
            ))
        };

    let mut rows = if filter_offline {
        stmt.query(params![missing_code, offline_code, min_group])
            .map_err(map_sqlite)?
    } else {
        stmt.query(params![missing_code, min_group])
            .map_err(map_sqlite)?
    };

    let mut grouped: BTreeMap<(u64, ContentHash), Vec<DuplicateMember>> = BTreeMap::new();
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let (file_size, content_hash, member) = map_row(row)?;
        grouped
            .entry((file_size, content_hash))
            .or_default()
            .push(member);
    }

    let mut groups: Vec<DuplicateGroup> = grouped
        .into_iter()
        .filter_map(|((file_size, content_hash), members)| {
            if members.len() >= min_group_size.max(2) {
                Some(DuplicateGroup {
                    content_hash,
                    file_size,
                    members,
                })
            } else {
                None
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        reclaimable_bytes_u128(b)
            .cmp(&reclaimable_bytes_u128(a))
            .then_with(|| a.content_hash.0.cmp(&b.content_hash.0))
    });

    Ok(groups)
}

/// Lists all non-missing indexed items that have a stored 64-bit `dHash`.
///
/// The SQLite `INTEGER` value is bitcast back to `u64` losslessly so all 64 bits
/// (including the sign bit / `u64::MAX`) are preserved verbatim.
pub fn list_dhash_candidates(
    reader: &IndexReader,
    include_offline: bool,
) -> Result<Vec<DhashCandidate>, DbError> {
    let missing_code = file_status_to_i64(FileStatus::Missing);
    let offline_code = file_status_to_i64(FileStatus::Offline);

    let sql = if include_offline {
        "SELECT f.id, f.dhash, f.width, f.height, f.rel_path,
                f.is_cloud_placeholder, f.status, v.is_online, f.mtime_ns,
                f.clip_id IS NOT NULL OR f.clip_len IS NOT NULL
         FROM files f
         INNER JOIN volumes v ON v.id = f.volume_id
         WHERE f.dhash IS NOT NULL
           AND f.photo_id IS NULL
           AND f.status != ?1
         ORDER BY f.id ASC;"
    } else {
        "SELECT f.id, f.dhash, f.width, f.height, f.rel_path,
                f.is_cloud_placeholder, f.status, v.is_online, f.mtime_ns,
                f.clip_id IS NOT NULL OR f.clip_len IS NOT NULL
         FROM files f
         INNER JOIN volumes v ON v.id = f.volume_id
         WHERE f.dhash IS NOT NULL
           AND f.photo_id IS NULL
           AND f.status != ?1
           AND f.status != ?2
           AND v.is_online = 1
         ORDER BY f.id ASC;"
    };

    let mut stmt = reader.conn().prepare(sql).map_err(map_sqlite)?;
    let mut rows = if include_offline {
        stmt.query(params![missing_code]).map_err(map_sqlite)?
    } else {
        stmt.query(params![missing_code, offline_code])
            .map_err(map_sqlite)?
    };

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let file_id = FileId(row.get::<_, i64>(0).map_err(map_sqlite)?);
        let raw_dhash: i64 = row.get(1).map_err(map_sqlite)?;
        let width = row
            .get::<_, Option<i64>>(2)
            .map_err(map_sqlite)?
            .and_then(|v| u32::try_from(v).ok());
        let height = row
            .get::<_, Option<i64>>(3)
            .map_err(map_sqlite)?
            .and_then(|v| u32::try_from(v).ok());
        let rel_path: String = row.get(4).map_err(map_sqlite)?;
        let raw_cloud = row.get::<_, i64>(5).map_err(map_sqlite)? != 0;
        let status = file_status_from_i64(row.get::<_, i64>(6).map_err(map_sqlite)?);
        let is_online = row.get::<_, i64>(7).map_err(map_sqlite)? != 0;
        let mtime_ns: i64 = row.get(8).map_err(map_sqlite)?;

        out.push(DhashCandidate {
            status,
            file_id,
            dhash: raw_dhash as u64,
            width,
            height,
            rel_path,
            is_cloud_placeholder: raw_cloud || status == FileStatus::CloudPlaceholder,
            is_online,
            mtime_ns,
            is_live: row.get(9).map_err(map_sqlite)?,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use albumen_model::{
        DualTime, ImageFormat, ItemRecord, MediaEntry, MediaKind, Orientation, TimeSource, VolumeId,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::IndexDb;

    fn make_item(
        vol: VolumeId,
        rel_path: &str,
        file_size: u64,
        hash: Option<ContentHash>,
        status: FileStatus,
        is_cloud: bool,
        time_source: TimeSource,
    ) -> ItemRecord {
        ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: hash,
                volume_id: vol,
                kind: MediaKind::Image,
                time: DualTime {
                    local_wall_ms: 1_700_000_000_000,
                    utc_sort_ms: 1_700_000_000_000,
                    tz_offset_min: Some(0),
                    source: time_source,
                },
                width: Some(4000),
                height: Some(3000),
                orientation: Orientation::IDENTITY,
                status,
                is_cloud_placeholder: is_cloud,
            },
            rel_path: rel_path.to_owned(),
            file_size,
            mtime_ns: 1_700_000_000_000_000_000,
            format: ImageFormat::Jpeg,
            grid_thumb: None,
            preview_thumb: None,
        }
    }

    #[test]
    fn groups_exact_duplicates_orders_by_reclaimable_and_filters_edge_cases() {
        let tmp = TempDir::new().expect("tempdir");
        let mut db = IndexDb::open(&tmp.path().join("cache/index.db"))
            .expect("open index")
            .db;
        let vol_on = db
            .upsert_volume("vol-on", r"D:\", Some("NTFS"), 100, true)
            .expect("vol online");
        let vol_off = db
            .upsert_volume("vol-off", r"E:\", Some("exFAT"), 100, false)
            .expect("vol offline");

        let h_a = ContentHash([0xAA; 32]);
        let h_b = ContentHash([0xBB; 32]);
        let h_c = ContentHash([0xCC; 32]);
        let h_zero = ContentHash([0x00; 32]);

        let ids = db
            .upsert_items(&[
                // Group B: 2 online copies x 500 = 500 reclaimable (plus 1 missing ignored)
                make_item(
                    vol_on,
                    "b/1.jpg",
                    500,
                    Some(h_b),
                    FileStatus::Online,
                    false,
                    TimeSource::ExifWithOffset,
                ),
                make_item(
                    vol_on,
                    "b/2.jpg",
                    500,
                    Some(h_b),
                    FileStatus::Online,
                    true,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_on,
                    "b/gone.jpg",
                    500,
                    Some(h_b),
                    FileStatus::Missing,
                    false,
                    TimeSource::FileMtime,
                ),
                // Group A: 3 copies x 400 = 800 reclaimable (1 on offline volume)
                make_item(
                    vol_on,
                    "a/1.jpg",
                    400,
                    Some(h_a),
                    FileStatus::Online,
                    false,
                    TimeSource::ExifLocalOnly,
                ),
                make_item(
                    vol_on,
                    "a/2.jpg",
                    400,
                    Some(h_a),
                    FileStatus::Online,
                    false,
                    TimeSource::FileName,
                ),
                make_item(
                    vol_off,
                    "a/off.jpg",
                    400,
                    Some(h_a),
                    FileStatus::Offline,
                    false,
                    TimeSource::ExifWithGpsOffset,
                ),
                // Same hash C but mismatched file_size -> must NOT group
                make_item(
                    vol_on,
                    "c/1.jpg",
                    100,
                    Some(h_c),
                    FileStatus::Online,
                    false,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_on,
                    "c/2.jpg",
                    101,
                    Some(h_c),
                    FileStatus::Online,
                    false,
                    TimeSource::FileMtime,
                ),
                // Zero-byte duplicates -> ignored
                make_item(
                    vol_on,
                    "z/1.jpg",
                    0,
                    Some(h_zero),
                    FileStatus::Online,
                    false,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_on,
                    "z/2.jpg",
                    0,
                    Some(h_zero),
                    FileStatus::Online,
                    false,
                    TimeSource::FileMtime,
                ),
            ])
            .expect("upsert items");

        let reader = db.open_reader().expect("reader");

        // Online only: Group B (500 reclaimable) precedes Group A (400 reclaimable).
        let online = find_exact_duplicates(&reader, false, 0).expect("online dups");
        assert_eq!(online.len(), 2);
        assert_eq!(online[0].content_hash, h_b);
        assert_eq!(online[0].members.len(), 2);
        assert!(online[0].members[0].has_exif_time);
        assert!(!online[0].members[0].is_cloud_placeholder);
        assert!(!online[0].members[1].has_exif_time);
        assert!(online[0].members[1].is_cloud_placeholder);
        assert_eq!(online[1].content_hash, h_a);
        assert_eq!(online[1].members.len(), 2);

        // Including offline: Group A has 3 copies -> 800 reclaimable, moves ahead of B (500).
        let with_off = find_exact_duplicates(&reader, true, 2).expect("all dups");
        assert_eq!(with_off.len(), 2);
        assert_eq!(with_off[0].content_hash, h_a);
        assert_eq!(with_off[0].members.len(), 3);
        assert!(with_off[0].members.iter().any(|m| !m.is_online));
        assert_eq!(with_off[1].content_hash, h_b);

        // `min_group_size = 3` filters out Group B (2 online copies).
        let trios = find_exact_duplicates(&reader, true, 3).expect("trios");
        assert_eq!(trios.len(), 1);
        assert_eq!(trios[0].content_hash, h_a);

        // Verify exact tie-break by content_hash ASC when reclaimable bytes match.
        let h_d = ContentHash([0x01; 32]);
        let h_e = ContentHash([0xFF; 32]);
        db.upsert_items(&[
            make_item(
                vol_on,
                "t/e1.jpg",
                9000,
                Some(h_e),
                FileStatus::Online,
                false,
                TimeSource::FileMtime,
            ),
            make_item(
                vol_on,
                "t/e2.jpg",
                9000,
                Some(h_e),
                FileStatus::Online,
                false,
                TimeSource::FileMtime,
            ),
            make_item(
                vol_on,
                "t/d1.jpg",
                9000,
                Some(h_d),
                FileStatus::Online,
                false,
                TimeSource::FileMtime,
            ),
            make_item(
                vol_on,
                "t/d2.jpg",
                9000,
                Some(h_d),
                FileStatus::Online,
                false,
                TimeSource::FileMtime,
            ),
        ])
        .expect("tie items");
        let tied = find_exact_duplicates(&reader, false, 2).expect("tied dups");
        assert_eq!(tied[0].content_hash, h_d);
        assert_eq!(tied[1].content_hash, h_e);

        // Corrupt 16-byte hash blob is ignored by `length(content_hash) = 32`.
        db.conn()
            .execute(
                "UPDATE files SET content_hash = X'00112233445566778899AABBCCDDEEFF' WHERE id = ?1;",
                [ids[6].0],
            )
            .expect("set short blob");
        assert_eq!(
            find_exact_duplicates(&reader, false, 2)
                .expect("post corrupt")
                .len(),
            4
        );
    }

    #[test]
    fn list_dhash_candidates_preserves_high_bit_and_respects_offline_filter() {
        let tmp = TempDir::new().expect("tempdir");
        let mut db = IndexDb::open(&tmp.path().join("cache/index.db"))
            .expect("open index")
            .db;
        let vol_on = db
            .upsert_volume("vol-on", r"D:\", Some("NTFS"), 100, true)
            .expect("vol online");
        let vol_off = db
            .upsert_volume("vol-off", r"E:\", Some("exFAT"), 100, false)
            .expect("vol offline");

        let ids = db
            .upsert_items(&[
                make_item(
                    vol_on,
                    "d/max.jpg",
                    100,
                    None,
                    FileStatus::Online,
                    false,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_on,
                    "d/cloud.jpg",
                    100,
                    None,
                    FileStatus::CloudPlaceholder,
                    true,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_off,
                    "d/off.jpg",
                    100,
                    None,
                    FileStatus::Offline,
                    false,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_on,
                    "d/missing.jpg",
                    100,
                    None,
                    FileStatus::Missing,
                    false,
                    TimeSource::FileMtime,
                ),
                make_item(
                    vol_on,
                    "d/none.jpg",
                    100,
                    None,
                    FileStatus::Online,
                    false,
                    TimeSource::FileMtime,
                ),
            ])
            .expect("insert items");

        db.update_item_dhash(ids[0], Some(u64::MAX))
            .expect("dhash max");
        db.update_item_dhash(ids[1], Some(0x8000_0000_0000_0001))
            .expect("dhash cloud");
        db.update_item_dhash(ids[2], Some(0x0123_4567_89AB_CDEF))
            .expect("dhash off");
        db.update_item_dhash(ids[3], Some(42))
            .expect("dhash missing");

        let reader = db.open_reader().expect("reader");

        let on_only = list_dhash_candidates(&reader, false).expect("online dhash");
        assert_eq!(on_only.len(), 2);
        assert_eq!(on_only[0].file_id, ids[0]);
        assert_eq!(on_only[0].dhash, u64::MAX);
        assert!(!on_only[0].is_cloud_placeholder);
        assert!(on_only[0].is_online);
        assert_eq!(on_only[1].file_id, ids[1]);
        assert_eq!(on_only[1].dhash, 0x8000_0000_0000_0001);
        assert!(on_only[1].is_cloud_placeholder);

        let all = list_dhash_candidates(&reader, true).expect("all dhash");
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].file_id, ids[2]);
        assert_eq!(all[2].dhash, 0x0123_4567_89AB_CDEF);
        assert!(!all[2].is_online);
    }
}
