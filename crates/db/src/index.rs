use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use albumen_model::{
    ByteRange, ContentHash, DualTime, FileId, FileStatus, ImageFormat, ItemRecord, LiveId,
    MediaEntry, MediaKind, Orientation, PackId, ThumbLocation, ThumbTier, VolumeId, VolumeInfo,
};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};

use crate::library::sidecar_path;
use crate::schema::{
    INDEX_SCHEMA_VERSION, apply_common_pragmas, file_status_from_i64, file_status_to_i64,
    image_format_from_i64, image_format_to_i64, init_index, is_usable_index, mark_stale_thumbnails,
    media_kind_from_i64, media_kind_to_i64, read_user_version, time_source_from_i64,
    time_source_to_i64, upgrade_index,
};
use crate::writer::ThumbMove;
use crate::{DbError, map_sqlite};

pub(crate) const ITEM_SELECT_COLS: &str = "
    f.id, f.volume_id, f.rel_path, f.file_size, f.mtime_ns, f.content_hash,
    f.media_kind, f.format, f.width, f.height, f.orientation,
    f.local_wall_ms, f.utc_sort_ms, f.tz_offset_min, f.time_source,
    f.status, f.is_cloud_placeholder,
    f.grid_pack_id, f.grid_offset, f.grid_len,
    f.prev_pack_id, f.prev_offset, f.prev_len,
    f.clip_id IS NOT NULL OR f.clip_len IS NOT NULL
";

/// Additive searchable metadata columns stored on `files` in `index.db` (M3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemSearchMeta {
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub keywords: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub rating: Option<i8>,
}

/// Single-query aggregate diagnostics for `cache/index.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexStats {
    pub volume_count: usize,
    pub item_count: u64,
    pub cloud_placeholder_count: u64,
    pub poisoned_count: u64,
    pub missing_count: u64,
    pub grid_thumb_count: u64,
    pub preview_thumb_count: u64,
}

/// What files with the same content can share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownPicture {
    pub thumb: ThumbLocation,
    pub dhash: Option<u64>,
    /// Pixel size before orientation.
    pub size: (u32, u32),
}

/// What is in use of a pack file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackUse {
    pub id: PackId,
    /// Bytes of all thumbnails that some file refers to.
    pub bytes: u64,
    /// Where the last of them ends.
    pub end: u64,
}

/// Result of opening `cache/index.db`.
#[derive(Debug)]
pub struct IndexOpenOutcome {
    pub db: IndexDb,
    /// `true` if a corrupt or incompatible `index.db` was dropped and recreated.
    pub was_rebuilt: bool,
}

/// Read-write handle to the rebuildable `cache/index.db` database.
#[derive(Debug)]
pub struct IndexDb {
    conn: Connection,
    path: PathBuf,
}

/// Concurrent read-only handle to `cache/index.db` for paged UI/search queries.
#[derive(Debug)]
pub struct IndexReader {
    conn: Connection,
}

impl IndexDb {
    /// Update only the existing index, without opening the rebuild/migration path.
    pub fn mark_items_missing_by_ids(path: &Path, ids: &[FileId]) -> Result<(), DbError> {
        let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(map_sqlite)?;
        let tx = conn.transaction().map_err(map_sqlite)?;
        {
            let mut stmt = tx
                .prepare("UPDATE files SET status = ?1 WHERE id = ?2")
                .map_err(map_sqlite)?;
            for id in ids {
                stmt.execute(params![file_status_to_i64(FileStatus::Missing), id.0])
                    .map_err(map_sqlite)?;
            }
        }
        tx.commit().map_err(map_sqlite)
    }

    /// Opens `cache/index.db`, rebuilding it automatically ONLY on corruption
    /// or schema version mismatch (never on transient lock/permission errors;
    /// ADR 0010, ADR 0018).
    pub fn open(db_path: &Path) -> Result<IndexOpenOutcome, DbError> {
        let mut was_rebuilt = false;

        if db_path.exists() {
            if !index_is_healthy(db_path)? {
                remove_db_files(db_path)?;
                was_rebuilt = true;
            }
        } else {
            // Remove stray WAL/SHM sidecars if `index.db` itself is missing.
            remove_sidecars(db_path)?;
        }

        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(map_sqlite)?;
        apply_common_pragmas(&conn)?;

        let version = read_user_version(&conn)?;
        if version == 0 {
            init_index(&mut conn)?;
        } else if is_usable_index(version) {
            if version != INDEX_SCHEMA_VERSION {
                upgrade_index(&mut conn)?;
            }
            mark_stale_thumbnails(&mut conn, ThumbTier::RECIPE)?;
        } else {
            drop(conn);
            remove_db_files(db_path)?;
            let mut recreated = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            )
            .map_err(map_sqlite)?;
            apply_common_pragmas(&recreated)?;
            init_index(&mut recreated)?;
            return Ok(IndexOpenOutcome {
                db: Self {
                    conn: recreated,
                    path: db_path.to_path_buf(),
                },
                was_rebuilt: true,
            });
        }

        Ok(IndexOpenOutcome {
            db: Self {
                conn,
                path: db_path.to_path_buf(),
            },
            was_rebuilt,
        })
    }

    /// Returns the filesystem path of `index.db`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens an independent read-only connection against the same `index.db`.
    pub fn open_reader(&self) -> Result<IndexReader, DbError> {
        open_index_reader(&self.path)
    }

    /// Inserts or updates a volume identity row and returns its [`VolumeId`].
    pub fn upsert_volume(
        &mut self,
        volume_key: &str,
        mount_point: &str,
        fs_type: Option<&str>,
        last_seen_ms: i64,
        is_online: bool,
    ) -> Result<VolumeId, DbError> {
        upsert_volume_conn(
            &self.conn,
            volume_key,
            mount_point,
            fs_type,
            last_seen_ms,
            is_online,
        )
    }

    /// Updates online status for a tracked volume without deleting offline items.
    pub fn mark_volume_online(
        &mut self,
        volume_id: VolumeId,
        is_online: bool,
        last_seen_ms: i64,
    ) -> Result<(), DbError> {
        mark_volume_online_conn(&self.conn, volume_id, is_online, last_seen_ms)
    }

    /// Upserts directory modification timestamps inside a single transaction.
    pub fn upsert_dirs(
        &mut self,
        volume_id: VolumeId,
        dirs: &[(String, i64)],
    ) -> Result<(), DbError> {
        let tx = self.conn.transaction().map_err(map_sqlite)?;
        upsert_dirs_conn(&tx, volume_id, dirs)?;
        tx.commit().map_err(map_sqlite)
    }

    /// Looks up the cached directory `mtime_ns` for incremental scan pruning.
    pub fn get_dir_mtime(
        &self,
        volume_id: VolumeId,
        rel_dir: &str,
    ) -> Result<Option<i64>, DbError> {
        get_dir_mtime_conn(&self.conn, volume_id, rel_dir)
    }

    /// Lists all cached `(rel_dir, mtime_ns)` rows for `volume_id`.
    pub fn list_dir_mtimes(&self, volume_id: VolumeId) -> Result<Vec<(String, i64)>, DbError> {
        list_dir_mtimes_conn(&self.conn, volume_id)
    }

    /// Upserts a batch of [`ItemRecord`] rows in a single transaction, returning their [`FileId`]s.
    pub fn upsert_items(&mut self, items: &[ItemRecord]) -> Result<Vec<FileId>, DbError> {
        let tx = self.conn.transaction().map_err(map_sqlite)?;
        let ids = upsert_items_conn(&tx, items)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(ids)
    }

    /// Marks files inside `(volume_id, rel_dir)` that are absent from `present_rel_paths`
    /// as [`FileStatus::Missing`]. Call only for online volumes whose directory read succeeded.
    pub fn mark_deleted_in_dir(
        &mut self,
        volume_id: VolumeId,
        rel_dir: &str,
        present_rel_paths: &[String],
    ) -> Result<usize, DbError> {
        let tx = self.conn.transaction().map_err(map_sqlite)?;
        let count = mark_deleted_in_dir_conn(&tx, volume_id, rel_dir, present_rel_paths)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(count)
    }

    /// Marks all files in `rel_dir_prefix` and its descendant subdirectories as
    /// [`FileStatus::Missing`] and removes their rows from `dirs`.
    pub fn mark_subdir_deleted(
        &mut self,
        volume_id: VolumeId,
        rel_dir_prefix: &str,
    ) -> Result<usize, DbError> {
        let tx = self.conn.transaction().map_err(map_sqlite)?;
        let count = mark_subdir_deleted_conn(&tx, volume_id, rel_dir_prefix)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(count)
    }

    /// Stores the append-only thumbnail pack pointer for `file_id` and `tier`.
    pub fn update_thumb_location(
        &mut self,
        file_id: FileId,
        tier: ThumbTier,
        location: ThumbLocation,
    ) -> Result<(), DbError> {
        update_thumb_location_conn(&self.conn, file_id, tier, location)
    }

    /// Updates a single item's [`FileStatus`].
    pub fn update_item_status(
        &mut self,
        file_id: FileId,
        status: FileStatus,
    ) -> Result<(), DbError> {
        update_item_status_conn(&self.conn, file_id, status)
    }

    /// Marks a matching `(volume_id, rel_path, file_size, mtime_ns)` item as [`FileStatus::Poisoned`].
    pub fn mark_poisoned(
        &mut self,
        volume_id: VolumeId,
        rel_path: &str,
        file_size: u64,
        mtime_ns: i64,
    ) -> Result<usize, DbError> {
        mark_poisoned_conn(&self.conn, volume_id, rel_path, file_size, mtime_ns)
    }

    /// Marks a batch of `(volume_id, rel_path, file_size, mtime_ns)` tuples as
    /// [`FileStatus::Poisoned`] inside a single transaction.
    pub fn mark_poisoned_batch(
        &mut self,
        entries: &[(VolumeId, String, u64, i64)],
    ) -> Result<usize, DbError> {
        let tx = self.conn.transaction().map_err(map_sqlite)?;
        let count = mark_poisoned_batch_conn(&tx, entries)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(count)
    }

    /// Fetches a single item by primary key.
    pub fn get_item_by_id(&self, file_id: FileId) -> Result<Option<ItemRecord>, DbError> {
        get_item_by_id_conn(&self.conn, file_id)
    }

    /// Fetches a single item's thumbnail pack pointer without scanning `files`.
    pub fn get_thumb_location(
        &self,
        file_id: FileId,
        tier: ThumbTier,
    ) -> Result<Option<ThumbLocation>, DbError> {
        get_thumb_location_conn(&self.conn, file_id, tier)
    }

    /// Lists `(rel_path, file_size, mtime_ns)` tuples currently marked [`FileStatus::Poisoned`].
    pub fn list_poisoned_tuples(
        &self,
        volume_id: VolumeId,
    ) -> Result<Vec<(String, u64, i64)>, DbError> {
        list_poisoned_tuples_conn(&self.conn, volume_id)
    }

    /// Queries a page of timeline items ordered by `utc_sort_ms DESC, id DESC`.
    pub fn query_items_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ItemRecord>, DbError> {
        query_items_page_conn(&self.conn, offset, limit)
    }

    /// Returns total indexed row count.
    pub fn item_count(&self) -> Result<u64, DbError> {
        item_count_conn(&self.conn)
    }

    /// Returns aggregate index counters in a single SQL query.
    pub fn stats(&self) -> Result<IndexStats, DbError> {
        stats_conn(&self.conn)
    }

    /// Lists all tracked storage volumes.
    pub fn list_volumes(&self) -> Result<Vec<VolumeInfo>, DbError> {
        list_volumes_conn(&self.conn)
    }

    /// Updates searchable metadata columns for `file_id`.
    pub fn update_item_search_meta(
        &mut self,
        file_id: FileId,
        meta: &ItemSearchMeta,
    ) -> Result<(), DbError> {
        update_item_search_meta_conn(&self.conn, file_id, meta)
    }

    /// Files get their perceptual hash with everything else that was read from them.
    #[cfg(test)]
    pub(crate) fn update_item_dhash(&self, id: FileId, dhash: Option<u64>) -> Result<(), DbError> {
        let bits = dhash.map(u64::cast_signed);
        self.conn
            .execute("UPDATE files SET dhash = ?1 WHERE id = ?2;", (bits, id.0))
            .map_err(map_sqlite)?;
        Ok(())
    }

    /// Copies everything that was committed from the log to the database and syncs both. Returns
    /// `false` if some of it has to stay in the log for a reader.
    pub(crate) fn checkpoint(&self) -> Result<bool, DbError> {
        let sql = "PRAGMA wal_checkpoint(PASSIVE);";
        let row = |row: &Row<'_>| Ok((row.get(0)?, row.get(1)?, row.get(2)?));
        let (busy, logged, copied): (i64, i64, i64) =
            self.conn.query_row(sql, [], row).map_err(map_sqlite)?;
        // Without a log, on a file system that cannot have one, both are -1, and every commit has
        // been synced by itself.
        Ok(busy == 0 && logged == copied)
    }

    pub(crate) fn begin_immediate(&mut self) -> Result<rusqlite::Transaction<'_>, DbError> {
        self.conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(map_sqlite)
    }

    #[cfg(test)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

/// Invalidate both tiers in one committed transaction before deleting any packs.
/// Keep photo identities, poison records and offline rows until their drives return.
/// This maintenance operation never creates, upgrades or replaces an index.
pub fn forget_cached_previews(path: &Path) -> Result<(), DbError> {
    let mut conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(map_sqlite)?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(map_sqlite)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(map_sqlite)?;
    let version: u32 = tx
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(map_sqlite)?;
    if version != crate::INDEX_SCHEMA_VERSION {
        return Err(DbError::MissingMigration {
            from: version,
            to: crate::INDEX_SCHEMA_VERSION,
        });
    }
    tx.execute_batch(
        "UPDATE files SET grid_pack_id=NULL, grid_offset=NULL, grid_len=NULL, grid_stale=0,
                          prev_pack_id=NULL, prev_offset=NULL, prev_len=NULL, video_codec=NULL;
         DELETE FROM dirs;
         UPDATE volumes SET scan_rules=NULL;",
    )
    .map_err(map_sqlite)?;
    tx.commit().map_err(map_sqlite)
}

/// Opens a concurrent read-only connection to `cache/index.db` with a 2 MiB page cache.
/// Timeline reads stream in rowid order. Avoid retaining a writer-sized cache
/// alongside the in-memory snapshot on every reader.
pub fn open_index_reader(db_path: &Path) -> Result<IndexReader, DbError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(map_sqlite)?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -2048;",
    )
    .map_err(map_sqlite)?;
    Ok(IndexReader { conn })
}

impl IndexReader {
    /// Run related reads against one WAL snapshot, starting at the first query.
    /// The writer can continue committing. Finish the read before doing CPU work
    /// so that old WAL pages can be reclaimed. Do not nest on the same reader.
    pub fn with_snapshot<T>(
        &self,
        read: impl FnOnce(&Self) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let tx = self.conn.unchecked_transaction().map_err(map_sqlite)?;
        let value = read(self)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(value)
    }

    /// Fetch durations once per volume instead of querying SQLite per tile.
    pub fn video_durations(
        &self,
        volume: VolumeId,
    ) -> Result<std::collections::HashMap<FileId, i64>, DbError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT id,duration_ms FROM files WHERE volume_id=?1 AND duration_ms>=0",
            )
            .map_err(map_sqlite)?;
        stmt.query_map([volume.0], |r| Ok((FileId(r.get(0)?), r.get(1)?)))
            .map_err(map_sqlite)?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite)
    }

    /// Keyset pagination for assembling an indexed timeline without repeated OFFSET scans.
    /// Leaves out the movies of Live Photos, which are part of their photo.
    pub fn timeline_batch(
        &self,
        volume: VolumeId,
        after: FileId,
    ) -> Result<Vec<ItemRecord>, DbError> {
        let mut items = Vec::new();
        self.visit_page(volume, after, |row| {
            items.push(row_to_item(row)?);
            Ok(())
        })?;
        Ok(items)
    }

    /// Stream a page into the timeline without allocating a path, hash and
    /// full ItemRecord per photo. The cursor always advances past skipped rows.
    pub fn visit_timeline_page(
        &self,
        volume: VolumeId,
        after: FileId,
        mut visit: impl FnMut(MediaEntry, &str, Option<ThumbLocation>, Option<u32>),
    ) -> Result<Option<FileId>, DbError> {
        let mut last = None;
        self.visit_page(volume, after, |row| {
            let entry = row_to_entry(row)?;
            last = Some(entry.id);
            visit(
                entry,
                row.get_ref(2)?.as_str()?,
                read_thumb_loc(row, 17, 18, 19)?,
                row.get::<_, Option<i64>>(24)?
                    .and_then(|ms| u32::try_from(ms).ok()),
            );
            Ok(())
        })?;
        Ok(last)
    }

    fn visit_page(
        &self,
        volume: VolumeId,
        after: FileId,
        mut visit: impl FnMut(&Row<'_>) -> rusqlite::Result<()>,
    ) -> Result<(), DbError> {
        // Without this hint SQLite can choose idx_files_dir, then sort the
        // remaining volume into a temporary B-tree for every page. The integer
        // primary key is the rowid, so NOT INDEXED still permits a range seek.
        let sql = format!(
            "SELECT {ITEM_SELECT_COLS}, f.duration_ms FROM files f NOT INDEXED WHERE f.volume_id=?1 AND f.id>?2 AND f.status != ?3 AND f.photo_id IS NULL ORDER BY f.id LIMIT 1024"
        );
        let mut stmt = self.conn.prepare_cached(&sql).map_err(map_sqlite)?;
        let mut rows = stmt
            .query(params![
                volume.0,
                after.0,
                file_status_to_i64(FileStatus::Missing)
            ])
            .map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            visit(row).map_err(map_sqlite)?;
        }
        Ok(())
    }

    /// Looks up the cached directory `mtime_ns` for incremental scan pruning.
    pub fn get_dir_mtime(
        &self,
        volume_id: VolumeId,
        rel_dir: &str,
    ) -> Result<Option<i64>, DbError> {
        get_dir_mtime_conn(&self.conn, volume_id, rel_dir)
    }

    /// Lists all cached `(rel_dir, mtime_ns)` rows for `volume_id`.
    pub fn list_dir_mtimes(&self, volume_id: VolumeId) -> Result<Vec<(String, i64)>, DbError> {
        list_dir_mtimes_conn(&self.conn, volume_id)
    }

    /// Fetches a single item by primary key.
    pub fn get_item_by_id(&self, file_id: FileId) -> Result<Option<ItemRecord>, DbError> {
        get_item_by_id_conn(&self.conn, file_id)
    }

    /// Fetches a single item's thumbnail pack pointer without scanning `files`.
    pub fn get_thumb_location(
        &self,
        file_id: FileId,
        tier: ThumbTier,
    ) -> Result<Option<ThumbLocation>, DbError> {
        get_thumb_location_conn(&self.conn, file_id, tier)
    }

    /// Lists `(rel_path, file_size, mtime_ns)` tuples currently marked [`FileStatus::Poisoned`].
    pub fn list_poisoned_tuples(
        &self,
        volume_id: VolumeId,
    ) -> Result<Vec<(String, u64, i64)>, DbError> {
        list_poisoned_tuples_conn(&self.conn, volume_id)
    }

    /// Lists files that still have to be read, most recently modified first. Pass the last
    /// item of one page to get the next.
    pub fn pending_items(
        &self,
        volume_id: VolumeId,
        before: Option<&PendingItem>,
        limit: usize,
    ) -> Result<Vec<PendingItem>, DbError> {
        pending_items_conn(&self.conn, volume_id, before, limit)
    }

    /// Counts the files that [`Self::pending_items`] would list.
    pub fn pending_count(&self, volume_id: VolumeId) -> Result<usize, DbError> {
        pending_count_conn(&self.conn, volume_id)
    }

    /// Queries a page of timeline items ordered by `utc_sort_ms DESC, id DESC`.
    pub fn query_items_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ItemRecord>, DbError> {
        query_items_page_conn(&self.conn, offset, limit)
    }

    /// Returns total indexed row count.
    pub fn item_count(&self) -> Result<u64, DbError> {
        item_count_conn(&self.conn)
    }

    /// Returns aggregate index counters in a single SQL query.
    pub fn stats(&self) -> Result<IndexStats, DbError> {
        stats_conn(&self.conn)
    }

    /// Lists all tracked storage volumes.
    pub fn list_volumes(&self) -> Result<Vec<VolumeInfo>, DbError> {
        list_volumes_conn(&self.conn)
    }

    /// What was made from a photo with this content before, also if that file is gone by now.
    pub fn picture_of(&self, content: ContentHash) -> Result<Option<KnownPicture>, DbError> {
        let sql = "SELECT grid_pack_id, grid_offset, grid_len, dhash, width, height FROM files
             WHERE content_hash = ?1 AND grid_pack_id IS NOT NULL AND grid_stale = 0
               AND media_kind <> ?2 AND width IS NOT NULL AND height IS NOT NULL
             LIMIT 1;";
        let mut stmt = self.conn.prepare_cached(sql).map_err(map_sqlite)?;
        let video = media_kind_to_i64(MediaKind::Video);
        let found = stmt
            .query_row(params![content.0.as_slice(), video], |row| {
                let picture = read_thumb_loc(row, 0, 1, 2)?.map(|thumb| {
                    Ok(KnownPicture {
                        thumb,
                        dhash: row.get::<_, Option<i64>>(3)?.map(i64::cast_unsigned),
                        size: (row.get(4)?, row.get(5)?),
                    })
                });
                picture.transpose()
            })
            .optional()
            .map_err(map_sqlite)?;
        Ok(found.flatten())
    }

    /// How much of each grid pack is in use.
    pub fn grid_packs(&self) -> Result<Vec<PackUse>, DbError> {
        // Files with the same content may share a thumbnail.
        let sql = "SELECT grid_pack_id, SUM(grid_len + ?1), MAX(grid_offset + grid_len + ?1)
             FROM (SELECT DISTINCT grid_pack_id, grid_offset, grid_len FROM files
                   WHERE grid_pack_id IS NOT NULL)
             GROUP BY grid_pack_id;";
        let mut stmt = self.conn.prepare_cached(sql).map_err(map_sqlite)?;
        let rows = stmt
            .query_map([ThumbLocation::HEADER_LEN as i64], |row| {
                Ok(PackUse {
                    id: PackId(u32::try_from(row.get::<_, i64>(0)?).unwrap_or(u32::MAX)),
                    bytes: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    end: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                })
            })
            .map_err(map_sqlite)?;
        rows.collect::<Result<_, _>>().map_err(map_sqlite)
    }

    /// The newest pack that a file refers to, and where the last of its thumbnails ends.
    pub fn last_grid_pack(&self) -> Result<Option<(PackId, u64)>, DbError> {
        let sql = "SELECT grid_pack_id, grid_offset + grid_len + ?1 FROM files
             WHERE grid_pack_id IS NOT NULL
             ORDER BY grid_pack_id DESC, grid_offset DESC, grid_len DESC LIMIT 1;";
        let row = |row: &Row<'_>| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?));
        let last = self
            .conn
            .query_row(sql, [ThumbLocation::HEADER_LEN as i64], row)
            .optional()
            .map_err(map_sqlite)?;
        Ok(last.map(|(pack, end)| {
            let pack = PackId(u32::try_from(pack).unwrap_or(u32::MAX));
            (pack, u64::try_from(end).unwrap_or(0))
        }))
    }

    /// The files whose grid thumbnail is in `pack`, in the order of the pack.
    pub fn grid_thumbs_in(&self, pack: PackId) -> Result<Vec<(FileId, ThumbLocation)>, DbError> {
        let sql = "SELECT grid_pack_id, grid_offset, grid_len, id FROM files
             WHERE grid_pack_id = ?1 ORDER BY grid_offset, id;";
        let mut stmt = self.conn.prepare_cached(sql).map_err(map_sqlite)?;
        let rows = stmt
            .query_map([i64::from(pack.0)], |row| {
                let id = FileId(row.get(3)?);
                Ok(read_thumb_loc(row, 0, 1, 2)?.map(|location| (id, location)))
            })
            .map_err(map_sqlite)?;
        rows.filter_map(Result::transpose)
            .collect::<Result<_, _>>()
            .map_err(map_sqlite)
    }

    /// By which rules all folders of a volume were read, if they ever were.
    pub fn scan_rules(&self, volume_id: VolumeId) -> Result<Option<String>, DbError> {
        let sql = "SELECT scan_rules FROM volumes WHERE id = ?1;";
        let found = self
            .conn
            .query_row(sql, [volume_id.0], |row| row.get(0))
            .optional()
            .map_err(map_sqlite)?;
        Ok(found.flatten())
    }

    /// Reads the additive searchable metadata columns for `file_id`.
    pub fn get_item_search_meta(&self, file_id: FileId) -> Result<Option<ItemSearchMeta>, DbError> {
        get_item_search_meta_conn(&self.conn, file_id)
    }

    #[cfg(test)]
    pub(crate) fn get_item_dhash(&self, id: FileId) -> Result<Option<u64>, DbError> {
        let bits: Option<Option<i64>> = self
            .conn
            .query_row("SELECT dhash FROM files WHERE id = ?1;", [id.0], |row| {
                row.get(0)
            })
            .optional()
            .map_err(map_sqlite)?;
        Ok(bits.flatten().map(i64::cast_unsigned))
    }

    /// Exposes the underlying read-only connection for intra-crate query modules.
    #[allow(dead_code, reason = "consumed by M1 queries module")]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

pub(crate) fn upsert_volume_conn(
    conn: &Connection,
    volume_key: &str,
    mount_point: &str,
    fs_type: Option<&str>,
    last_seen_ms: i64,
    is_online: bool,
) -> Result<VolumeId, DbError> {
    let id: i64 = conn
        .query_row(
            "INSERT INTO volumes(volume_key, mount_point, fs_type, last_seen_ms, is_online)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(volume_key) DO UPDATE SET
                 mount_point = excluded.mount_point,
                 fs_type = excluded.fs_type,
                 last_seen_ms = excluded.last_seen_ms,
                 is_online = excluded.is_online
             RETURNING id;",
            params![
                volume_key,
                mount_point,
                fs_type,
                last_seen_ms,
                i64::from(is_online),
            ],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    Ok(VolumeId(id))
}

pub(crate) fn mark_volume_online_conn(
    conn: &Connection,
    volume_id: VolumeId,
    is_online: bool,
    last_seen_ms: i64,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE volumes SET is_online = ?1, last_seen_ms = ?2 WHERE id = ?3;",
        params![i64::from(is_online), last_seen_ms, volume_id.0],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

pub(crate) fn upsert_dirs_conn(
    conn: &Connection,
    volume_id: VolumeId,
    dirs: &[(String, i64)],
) -> Result<(), DbError> {
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO dirs(volume_id, rel_dir, mtime_ns)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(volume_id, rel_dir) DO UPDATE SET mtime_ns = excluded.mtime_ns;",
        )
        .map_err(map_sqlite)?;
    for (rel_dir, mtime_ns) in dirs {
        stmt.execute(params![volume_id.0, rel_dir, mtime_ns])
            .map_err(map_sqlite)?;
    }
    Ok(())
}

pub(crate) fn get_dir_mtime_conn(
    conn: &Connection,
    volume_id: VolumeId,
    rel_dir: &str,
) -> Result<Option<i64>, DbError> {
    conn.query_row(
        "SELECT mtime_ns FROM dirs WHERE volume_id = ?1 AND rel_dir = ?2;",
        params![volume_id.0, rel_dir],
        |row| row.get(0),
    )
    .optional()
    .map_err(map_sqlite)
}

fn list_dir_mtimes_conn(
    conn: &Connection,
    volume_id: VolumeId,
) -> Result<Vec<(String, i64)>, DbError> {
    let mut stmt = conn
        .prepare_cached("SELECT rel_dir, mtime_ns FROM dirs WHERE volume_id = ?1;")
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map([volume_id.0], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

/// The file on disk is the one that is already in the index.
const SAME_FILE: &str =
    "files.file_size = excluded.file_size AND files.mtime_ns = excluded.mtime_ns";

/// Columns read from the file's content. They stay valid until the content changes.
const CONTENT_COLS: [&str; 14] = [
    "dhash",
    "camera_make",
    "camera_model",
    "lens_model",
    "keywords",
    "title",
    "description",
    "rating",
    "duration_ms",
    "video_codec",
    "video_created_ms",
    "live_id",
    "clip_offset",
    "clip_len",
];

fn upsert_items_sql() -> String {
    let mut set = String::new();
    for col in CONTENT_COLS {
        set.push_str(&format!(
            "{col} = CASE WHEN {SAME_FILE} AND (excluded.content_hash IS NULL
                OR files.content_hash IS NULL OR files.content_hash = excluded.content_hash)
                THEN files.{col} END,"
        ));
    }
    // A walk knows neither the size in pixels nor the capture time.
    for col in ["content_hash", "width", "height"] {
        set.push_str(&format!(
            "{col} = CASE WHEN {SAME_FILE} THEN COALESCE(excluded.{col}, files.{col})
                ELSE excluded.{col} END,"
        ));
    }
    set.push_str(&format!(
        "orientation = CASE WHEN {SAME_FILE} AND excluded.width IS NULL
            THEN files.orientation ELSE excluded.orientation END,"
    ));
    for col in [
        "local_wall_ms",
        "utc_sort_ms",
        "tz_offset_min",
        "time_source",
    ] {
        set.push_str(&format!(
            "{col} = CASE WHEN {SAME_FILE} AND files.time_source != 0
                AND excluded.time_source = 0 THEN files.{col} ELSE excluded.{col} END,"
        ));
    }
    for tier in ["grid", "prev"] {
        for col in ["pack_id", "offset", "len"] {
            set.push_str(&format!(
                "{tier}_{col} = CASE WHEN {SAME_FILE} AND (excluded.{tier}_pack_id IS NULL
                    OR excluded.{tier}_offset IS NULL OR excluded.{tier}_len IS NULL)
                    THEN files.{tier}_{col} ELSE excluded.{tier}_{col} END,"
            ));
        }
    }
    // Poisoned (4) and unsupported (5) files are retried only after they change. Rows
    // that a rescan would leave as they are skip the write entirely.
    format!(
        "INSERT INTO files(
            volume_id, rel_path, dir_path, file_name, file_size, mtime_ns,
            content_hash, media_kind, format, width, height, orientation,
            local_wall_ms, utc_sort_ms, tz_offset_min, time_source,
            status, is_cloud_placeholder,
            grid_pack_id, grid_offset, grid_len,
            prev_pack_id, prev_offset, prev_len
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
            ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24
         )
         ON CONFLICT(volume_id, rel_path) DO UPDATE SET
            {set}
            file_size = excluded.file_size,
            mtime_ns = excluded.mtime_ns,
            media_kind = excluded.media_kind,
            format = excluded.format,
            status = CASE WHEN files.status IN (4, 5) AND {SAME_FILE}
                THEN files.status ELSE excluded.status END,
            is_cloud_placeholder = excluded.is_cloud_placeholder
         WHERE NOT ({SAME_FILE}
            AND files.status IN (excluded.status, 4, 5)
            AND files.is_cloud_placeholder = excluded.is_cloud_placeholder
            AND files.media_kind = excluded.media_kind
            AND files.format = excluded.format
            AND excluded.content_hash IS NULL
            AND excluded.width IS NULL
            AND excluded.time_source = 0
            AND (files.time_source != 0 OR files.local_wall_ms = excluded.local_wall_ms)
            AND excluded.grid_pack_id IS NULL
            AND excluded.prev_pack_id IS NULL)
         RETURNING id;"
    )
}

pub(crate) fn upsert_items_conn(
    conn: &Connection,
    items: &[ItemRecord],
) -> Result<Vec<FileId>, DbError> {
    let mut stmt = conn
        .prepare_cached(&upsert_items_sql())
        .map_err(map_sqlite)?;
    let mut find = conn
        .prepare_cached("SELECT id FROM files WHERE volume_id = ?1 AND rel_path = ?2;")
        .map_err(map_sqlite)?;

    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let (dir_path, file_name) = split_rel_path(&item.rel_path);
        let hash_slice = item.entry.content_hash.as_ref().map(|h| h.0.as_slice());
        let file_size = i64::try_from(item.file_size).unwrap_or(i64::MAX);
        let grid_pack = item.grid_thumb.map(|t| i64::from(t.pack_id.0));
        let grid_off = item
            .grid_thumb
            .map(|t| i64::try_from(t.offset).unwrap_or(i64::MAX));
        let grid_len = item.grid_thumb.map(|t| i64::from(t.len));
        let prev_pack = item.preview_thumb.map(|t| i64::from(t.pack_id.0));
        let prev_off = item
            .preview_thumb
            .map(|t| i64::try_from(t.offset).unwrap_or(i64::MAX));
        let prev_len = item.preview_thumb.map(|t| i64::from(t.len));

        let written: Option<i64> = stmt
            .query_row(
                params![
                    item.entry.volume_id.0,
                    item.rel_path,
                    dir_path,
                    file_name,
                    file_size,
                    item.mtime_ns,
                    hash_slice,
                    media_kind_to_i64(item.entry.kind),
                    image_format_to_i64(item.format),
                    item.entry.width.map(i64::from),
                    item.entry.height.map(i64::from),
                    i64::from(item.entry.orientation.as_u8()),
                    item.entry.time.local_wall_ms,
                    item.entry.time.utc_sort_ms,
                    item.entry.time.tz_offset_min.map(i64::from),
                    time_source_to_i64(item.entry.time.source),
                    file_status_to_i64(item.entry.status),
                    i64::from(item.entry.is_cloud_placeholder),
                    grid_pack,
                    grid_off,
                    grid_len,
                    prev_pack,
                    prev_off,
                    prev_len,
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        let id = match written {
            Some(id) => id,
            None => find
                .query_row(params![item.entry.volume_id.0, item.rel_path], |row| {
                    row.get(0)
                })
                .map_err(map_sqlite)?,
        };
        ids.push(FileId(id));
    }
    Ok(ids)
}

pub(crate) fn mark_deleted_in_dir_conn(
    conn: &Connection,
    volume_id: VolumeId,
    rel_dir: &str,
    present_rel_paths: &[String],
) -> Result<usize, DbError> {
    let present: HashSet<&str> = present_rel_paths.iter().map(String::as_str).collect();
    let mut existing = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, rel_path FROM files
                 WHERE volume_id = ?1 AND dir_path = ?2 AND status != ?3;",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map(
                params![
                    volume_id.0,
                    rel_dir,
                    file_status_to_i64(FileStatus::Missing),
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(map_sqlite)?;
        for row in rows {
            existing.push(row.map_err(map_sqlite)?);
        }
    }

    let mut update_stmt = conn
        .prepare_cached("UPDATE files SET status = ?1 WHERE id = ?2;")
        .map_err(map_sqlite)?;
    let missing_code = file_status_to_i64(FileStatus::Missing);
    let mut updated = 0usize;
    for (id, rel_path) in existing {
        if !present.contains(rel_path.as_str()) {
            update_stmt
                .execute(params![missing_code, id])
                .map_err(map_sqlite)?;
            updated += 1;
        }
    }
    Ok(updated)
}

pub(crate) fn mark_subdir_deleted_conn(
    conn: &Connection,
    volume_id: VolumeId,
    rel_dir_prefix: &str,
) -> Result<usize, DbError> {
    if rel_dir_prefix.is_empty() {
        return Ok(0);
    }
    let like_pattern = format!("{}/%", escape_like(rel_dir_prefix));
    let missing_code = file_status_to_i64(FileStatus::Missing);
    let updated = conn
        .execute(
            "UPDATE files SET status = ?1
             WHERE volume_id = ?2
               AND status != ?1
               AND (dir_path = ?3 OR dir_path LIKE ?4 ESCAPE '\\');",
            params![missing_code, volume_id.0, rel_dir_prefix, like_pattern],
        )
        .map_err(map_sqlite)?;
    conn.execute(
        "DELETE FROM dirs
         WHERE volume_id = ?1
           AND (rel_dir = ?2 OR rel_dir LIKE ?3 ESCAPE '\\');",
        params![volume_id.0, rel_dir_prefix, like_pattern],
    )
    .map_err(map_sqlite)?;
    Ok(updated)
}

pub(crate) fn update_thumb_location_conn(
    conn: &Connection,
    file_id: FileId,
    tier: ThumbTier,
    location: ThumbLocation,
) -> Result<(), DbError> {
    let sql = match tier {
        ThumbTier::Grid => {
            "UPDATE files SET grid_pack_id = ?1, grid_offset = ?2, grid_len = ?3, grid_stale = 0
             WHERE id = ?4;"
        }
        ThumbTier::Preview => {
            "UPDATE files SET prev_pack_id = ?1, prev_offset = ?2, prev_len = ?3 WHERE id = ?4;"
        }
    };
    let offset = i64::try_from(location.offset).unwrap_or(i64::MAX);
    conn.execute(
        sql,
        params![
            i64::from(location.pack_id.0),
            offset,
            i64::from(location.len),
            file_id.0,
        ],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

/// Returns how many files have followed.
pub(crate) fn move_thumbs_conn(conn: &Connection, moves: &[ThumbMove]) -> Result<usize, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "UPDATE files SET grid_pack_id = ?1, grid_offset = ?2, grid_len = ?3
             WHERE id = ?4 AND grid_pack_id = ?5 AND grid_offset = ?6;",
        )
        .map_err(map_sqlite)?;
    let offset = |place: &ThumbLocation| i64::try_from(place.offset).unwrap_or(i64::MAX);
    let mut moved = 0;
    for ThumbMove { id, from, to } in moves {
        moved += stmt
            .execute(params![
                to.map(|to| i64::from(to.pack_id.0)),
                to.as_ref().map(offset),
                to.map(|to| i64::from(to.len)),
                id.0,
                i64::from(from.pack_id.0),
                offset(from),
            ])
            .map_err(map_sqlite)?;
    }
    Ok(moved)
}

pub(crate) fn forget_missing_thumbs_conn(conn: &Connection) -> Result<(), DbError> {
    conn.execute(
        "UPDATE files SET grid_pack_id = NULL, grid_offset = NULL, grid_len = NULL
         WHERE status = ?1 AND grid_pack_id IS NOT NULL;",
        [file_status_to_i64(FileStatus::Missing)],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

pub(crate) fn forget_thumbs_beyond_conn(
    conn: &Connection,
    pack: PackId,
    size: u64,
) -> Result<(), DbError> {
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    conn.execute(
        "UPDATE files SET grid_pack_id = NULL, grid_offset = NULL, grid_len = NULL
         WHERE grid_pack_id = ?1 AND grid_offset + grid_len + ?2 > ?3;",
        params![i64::from(pack.0), ThumbLocation::HEADER_LEN as i64, size],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

pub(crate) fn update_item_status_conn(
    conn: &Connection,
    file_id: FileId,
    status: FileStatus,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE files SET status = ?1 WHERE id = ?2;",
        params![file_status_to_i64(status), file_id.0],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

pub(crate) fn mark_poisoned_conn(
    conn: &Connection,
    volume_id: VolumeId,
    rel_path: &str,
    file_size: u64,
    mtime_ns: i64,
) -> Result<usize, DbError> {
    let file_size = i64::try_from(file_size).unwrap_or(i64::MAX);
    conn.execute(
        "UPDATE files SET status = ?1
         WHERE volume_id = ?2 AND rel_path = ?3 AND file_size = ?4 AND mtime_ns = ?5;",
        params![
            file_status_to_i64(FileStatus::Poisoned),
            volume_id.0,
            rel_path,
            file_size,
            mtime_ns,
        ],
    )
    .map_err(map_sqlite)
}

pub(crate) fn mark_poisoned_batch_conn(
    conn: &Connection,
    entries: &[(VolumeId, String, u64, i64)],
) -> Result<usize, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "UPDATE files SET status = ?1
             WHERE volume_id = ?2 AND rel_path = ?3 AND file_size = ?4 AND mtime_ns = ?5;",
        )
        .map_err(map_sqlite)?;
    let poisoned = file_status_to_i64(FileStatus::Poisoned);
    let mut updated = 0usize;
    for (volume_id, rel_path, file_size, mtime_ns) in entries {
        let size = i64::try_from(*file_size).unwrap_or(i64::MAX);
        updated += stmt
            .execute(params![poisoned, volume_id.0, rel_path, size, mtime_ns])
            .map_err(map_sqlite)?;
    }
    Ok(updated)
}

fn get_item_by_id_conn(conn: &Connection, file_id: FileId) -> Result<Option<ItemRecord>, DbError> {
    let sql = format!("SELECT {ITEM_SELECT_COLS} FROM files f WHERE f.id = ?1;");
    let mut stmt = conn.prepare_cached(&sql).map_err(map_sqlite)?;
    stmt.query_row([file_id.0], row_to_item)
        .optional()
        .map_err(map_sqlite)
}

fn get_thumb_location_conn(
    conn: &Connection,
    file_id: FileId,
    tier: ThumbTier,
) -> Result<Option<ThumbLocation>, DbError> {
    let sql = match tier {
        ThumbTier::Grid => "SELECT grid_pack_id, grid_offset, grid_len FROM files WHERE id = ?1;",
        ThumbTier::Preview => {
            "SELECT prev_pack_id, prev_offset, prev_len FROM files WHERE id = ?1;"
        }
    };
    let mut stmt = conn.prepare_cached(sql).map_err(map_sqlite)?;
    let found = stmt
        .query_row([file_id.0], |row| read_thumb_loc(row, 0, 1, 2))
        .optional()
        .map_err(map_sqlite)?;
    Ok(found.flatten())
}

fn list_poisoned_tuples_conn(
    conn: &Connection,
    volume_id: VolumeId,
) -> Result<Vec<(String, u64, i64)>, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT rel_path, file_size, mtime_ns FROM files
             WHERE volume_id = ?1 AND status = ?2;",
        )
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map(
            params![volume_id.0, file_status_to_i64(FileStatus::Poisoned)],
            |row| {
                let rel_path: String = row.get(0)?;
                let size_i64: i64 = row.get(1)?;
                let mtime_ns: i64 = row.get(2)?;
                Ok((rel_path, u64::try_from(size_i64).unwrap_or(0), mtime_ns))
            },
        )
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

/// A file whose content has not been read yet, or whose thumbnail is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingItem {
    pub id: FileId,
    pub rel_path: String,
    pub file_size: u64,
    pub mtime_ns: i64,
    pub kind: MediaKind,
    pub format: ImageFormat,
    /// Known when an earlier attempt already read this file.
    pub content_hash: Option<ContentHash>,
}

fn pending_items_conn(
    conn: &Connection,
    volume_id: VolumeId,
    before: Option<&PendingItem>,
    limit: usize,
) -> Result<Vec<PendingItem>, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, rel_path, file_size, mtime_ns, media_kind, format, content_hash
             FROM files
             WHERE volume_id = ?1
               AND (grid_pack_id IS NULL OR grid_stale = 1)
               AND is_cloud_placeholder = 0
               AND status = 0
               AND video_codec IS NULL
               AND (mtime_ns, id) < (?2, ?3)
             ORDER BY mtime_ns DESC, id DESC
             LIMIT ?4;",
        )
        .map_err(map_sqlite)?;
    let (mtime_ns, id) = before.map_or((i64::MAX, i64::MAX), |item| (item.mtime_ns, item.id.0));
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(params![volume_id.0, mtime_ns, id, limit], |row| {
            Ok(PendingItem {
                id: FileId(row.get(0)?),
                rel_path: row.get(1)?,
                file_size: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                mtime_ns: row.get(3)?,
                kind: media_kind_from_i64(row.get(4)?),
                format: image_format_from_i64(row.get(5)?),
                content_hash: row
                    .get::<_, Option<Vec<u8>>>(6)?
                    .and_then(|hash| hash.try_into().ok())
                    .map(ContentHash),
            })
        })
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

/// A video with an empty codec was looked at without success.
pub(crate) fn retry_videos_conn(conn: &Connection) -> Result<(), DbError> {
    conn.execute(
        "UPDATE files SET video_codec = NULL WHERE video_codec = '';",
        [],
    )
    .map_err(map_sqlite)?;
    Ok(())
}

fn pending_count_conn(conn: &Connection, volume_id: VolumeId) -> Result<usize, DbError> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE volume_id = ?1
               AND (grid_pack_id IS NULL OR grid_stale = 1)
               AND is_cloud_placeholder = 0 AND status = 0 AND video_codec IS NULL;",
            [volume_id.0],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    Ok(usize::try_from(count).unwrap_or(0))
}

/// Everything learned from reading one file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileContents {
    pub content_hash: ContentHash,
    /// Pixel size before orientation, if the image header was readable.
    pub size: Option<(u32, u32)>,
    pub orientation: Orientation,
    /// Capture time. `None` keeps the time that the walk recorded.
    pub time: Option<DualTime>,
    pub dhash: Option<u64>,
    pub search: ItemSearchMeta,
    pub grid_thumb: Option<ThumbLocation>,
    pub video: Option<VideoContents>,
    pub live_id: Option<LiveId>,
    /// The movie inside of a Motion Photo.
    pub clip: Option<ByteRange>,
    pub status: FileStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoContents {
    pub duration_ms: Option<i64>,
    pub codec: String,
    pub created_ms: Option<i64>,
}

/// Stores the result of reading a file with a single row update.
pub(crate) fn store_contents_conn(
    conn: &Connection,
    id: FileId,
    contents: &FileContents,
) -> Result<(), DbError> {
    let mut stmt = conn
        .prepare_cached(
            "UPDATE files SET
                 content_hash = ?2,
                 width = COALESCE(?3, width),
                 height = COALESCE(?4, height),
                 orientation = ?5,
                 local_wall_ms = COALESCE(?6, local_wall_ms),
                 utc_sort_ms = COALESCE(?7, utc_sort_ms),
                 tz_offset_min = CASE WHEN ?6 IS NULL THEN tz_offset_min ELSE ?8 END,
                 time_source = COALESCE(?9, time_source),
                 dhash = ?10,
                 grid_pack_id = ?11, grid_offset = ?12, grid_len = ?13, grid_stale = 0,
                 camera_make = ?14, camera_model = ?15, lens_model = ?16,
                 keywords = ?17, title = ?18, description = ?19, rating = ?20,
                 duration_ms = ?21, video_codec = ?22, video_created_ms = ?23,
                 status = ?24, live_id = ?25, clip_offset = ?26, clip_len = ?27
             WHERE id = ?1;",
        )
        .map_err(map_sqlite)?;
    let time = contents.time;
    let thumb = contents.grid_thumb;
    let meta = &contents.search;
    let video = contents.video.as_ref();
    stmt.execute(params![
        id.0,
        contents.content_hash.0.as_slice(),
        contents.size.map(|(width, _)| width),
        contents.size.map(|(_, height)| height),
        i64::from(contents.orientation.as_u8()),
        time.map(|t| t.local_wall_ms),
        time.map(|t| t.utc_sort_ms),
        time.and_then(|t| t.tz_offset_min).map(i64::from),
        time.map(|t| time_source_to_i64(t.source)),
        contents.dhash.map(u64::cast_signed),
        thumb.map(|t| i64::from(t.pack_id.0)),
        thumb.map(|t| i64::try_from(t.offset).unwrap_or(i64::MAX)),
        thumb.map(|t| i64::from(t.len)),
        meta.camera_make.as_deref(),
        meta.camera_model.as_deref(),
        meta.lens_model.as_deref(),
        meta.keywords.as_deref(),
        meta.title.as_deref(),
        meta.description.as_deref(),
        meta.rating,
        video.and_then(|v| v.duration_ms),
        video.map(|v| v.codec.as_str()),
        video.and_then(|v| v.created_ms),
        file_status_to_i64(contents.status),
        contents.live_id.as_ref().map(|id| id.0.as_slice()),
        contents
            .clip
            .and_then(|clip| i64::try_from(clip.offset).ok()),
        contents.clip.and_then(|clip| i64::try_from(clip.len).ok()),
    ])
    .map_err(map_sqlite)?;
    Ok(())
}

fn query_items_page_conn(
    conn: &Connection,
    offset: usize,
    limit: usize,
) -> Result<Vec<ItemRecord>, DbError> {
    let sql = format!(
        "SELECT {ITEM_SELECT_COLS} FROM files f
         ORDER BY f.utc_sort_ms DESC, f.id DESC
         LIMIT ?1 OFFSET ?2;"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(map_sqlite)?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let offset = i64::try_from(offset).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(params![limit, offset], row_to_item)
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

fn item_count_conn(conn: &Connection) -> Result<u64, DbError> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM files;", [], |row| row.get(0))
        .map_err(map_sqlite)?;
    Ok(u64::try_from(count).unwrap_or(0))
}

fn stats_conn(conn: &Connection) -> Result<IndexStats, DbError> {
    let volume_count_i64: i64 = conn
        .query_row("SELECT COUNT(*) FROM volumes;", [], |row| row.get(0))
        .map_err(map_sqlite)?;
    let (item_count, cloud, poisoned, missing, grid, prev) = conn
        .query_row(
            "SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN is_cloud_placeholder != 0 THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN status = 4 THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN status = 2 THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN grid_pack_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN prev_pack_id IS NOT NULL THEN 1 ELSE 0 END), 0)
             FROM files;",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .map_err(map_sqlite)?;
    Ok(IndexStats {
        volume_count: usize::try_from(volume_count_i64).unwrap_or(0),
        item_count: u64::try_from(item_count).unwrap_or(0),
        cloud_placeholder_count: u64::try_from(cloud).unwrap_or(0),
        poisoned_count: u64::try_from(poisoned).unwrap_or(0),
        missing_count: u64::try_from(missing).unwrap_or(0),
        grid_thumb_count: u64::try_from(grid).unwrap_or(0),
        preview_thumb_count: u64::try_from(prev).unwrap_or(0),
    })
}

fn list_volumes_conn(conn: &Connection) -> Result<Vec<VolumeInfo>, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, volume_key, mount_point, fs_type, is_online FROM volumes WHERE mount_point != '' ORDER BY id;",
        )
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(VolumeInfo {
                id: VolumeId(row.get(0)?),
                volume_key: row.get(1)?,
                mount_point: row.get(2)?,
                fs_type: row.get(3)?,
                is_online: row.get::<_, i64>(4)? != 0,
            })
        })
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

pub(crate) fn update_item_search_meta_conn(
    conn: &Connection,
    file_id: FileId,
    meta: &ItemSearchMeta,
) -> Result<(), DbError> {
    let mut stmt = conn
        .prepare_cached(
            "UPDATE files SET
                 camera_make = ?1,
                 camera_model = ?2,
                 lens_model = ?3,
                 keywords = ?4,
                 title = ?5,
                 description = ?6,
                 rating = ?7
             WHERE id = ?8;",
        )
        .map_err(map_sqlite)?;
    stmt.execute(params![
        meta.camera_make.as_deref(),
        meta.camera_model.as_deref(),
        meta.lens_model.as_deref(),
        meta.keywords.as_deref(),
        meta.title.as_deref(),
        meta.description.as_deref(),
        meta.rating.map(i64::from),
        file_id.0,
    ])
    .map_err(map_sqlite)?;
    Ok(())
}

pub(crate) fn get_item_search_meta_conn(
    conn: &Connection,
    file_id: FileId,
) -> Result<Option<ItemSearchMeta>, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT camera_make, camera_model, lens_model, keywords, title, description, rating
             FROM files WHERE id = ?1;",
        )
        .map_err(map_sqlite)?;
    stmt.query_row([file_id.0], |row| {
        let rating_raw: Option<i64> = row.get(6)?;
        Ok(ItemSearchMeta {
            camera_make: row.get(0)?,
            camera_model: row.get(1)?,
            lens_model: row.get(2)?,
            keywords: row.get(3)?,
            title: row.get(4)?,
            description: row.get(5)?,
            rating: rating_raw.and_then(|v| i8::try_from(v).ok()),
        })
    })
    .optional()
    .map_err(map_sqlite)
}

fn row_to_entry(row: &Row<'_>) -> rusqlite::Result<MediaEntry> {
    let content_hash = row
        .get_ref(5)?
        .as_blob_or_null()?
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .map(ContentHash);
    let orient_raw: i64 = row.get(10)?;
    let orient_u8 = u8::try_from(orient_raw).unwrap_or(1);
    let tz_raw: Option<i64> = row.get(13)?;
    let tz_offset_min = tz_raw.and_then(|v| i16::try_from(v).ok());

    let entry = MediaEntry {
        id: FileId(row.get(0)?),
        content_hash,
        volume_id: VolumeId(row.get(1)?),
        kind: match media_kind_from_i64(row.get(6)?) {
            MediaKind::Image if row.get(23)? => MediaKind::LivePhoto,
            kind => kind,
        },
        time: DualTime {
            local_wall_ms: row.get(11)?,
            utc_sort_ms: row.get(12)?,
            tz_offset_min,
            source: time_source_from_i64(row.get(14)?),
        },
        width: row
            .get::<_, Option<i64>>(8)?
            .and_then(|v| u32::try_from(v).ok()),
        height: row
            .get::<_, Option<i64>>(9)?
            .and_then(|v| u32::try_from(v).ok()),
        orientation: Orientation::from_exif(orient_u8),
        status: file_status_from_i64(row.get(15)?),
        is_cloud_placeholder: row.get::<_, i64>(16)? != 0,
    };

    Ok(entry)
}

pub(crate) fn row_to_item(row: &Row<'_>) -> rusqlite::Result<ItemRecord> {
    let entry = row_to_entry(row)?;
    let grid_thumb = read_thumb_loc(row, 17, 18, 19)?;
    let preview_thumb = read_thumb_loc(row, 20, 21, 22)?;

    Ok(ItemRecord {
        entry,
        rel_path: row.get(2)?,
        file_size: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        mtime_ns: row.get(4)?,
        format: image_format_from_i64(row.get(7)?),
        grid_thumb,
        preview_thumb,
    })
}

fn read_thumb_loc(
    row: &Row<'_>,
    pack_col: usize,
    off_col: usize,
    len_col: usize,
) -> rusqlite::Result<Option<ThumbLocation>> {
    let pack: Option<i64> = row.get(pack_col)?;
    let off: Option<i64> = row.get(off_col)?;
    let len: Option<i64> = row.get(len_col)?;
    match (pack, off, len) {
        (Some(p), Some(o), Some(l)) => {
            let (Ok(pack_id), Ok(offset), Ok(len)) =
                (u32::try_from(p), u64::try_from(o), u32::try_from(l))
            else {
                return Ok(None);
            };
            Ok(Some(ThumbLocation {
                pack_id: PackId(pack_id),
                offset,
                len,
            }))
        }
        _ => Ok(None),
    }
}

fn split_rel_path(rel_path: &str) -> (&str, &str) {
    match rel_path.rfind(['/', '\\']) {
        Some(idx) => (&rel_path[..idx], &rel_path[idx + 1..]),
        None => ("", rel_path),
    }
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn is_corruption_error(err: &rusqlite::Error) -> bool {
    err.sqlite_error()
        .is_some_and(|e| matches!(e.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

/// Checks whether an existing `index.db` is healthy and has a version that can be used.
/// Returns `Ok(false)` only for corruption or schema mismatch; returns `Err` for
/// lock contention (`SQLITE_BUSY`/`SQLITE_LOCKED`), permission, or transient open errors
/// so callers never delete a healthy database under contention.
pub(crate) fn index_is_healthy(db_path: &Path) -> Result<bool, DbError> {
    let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(err) if is_corruption_error(&err) => return Ok(false),
        Err(err) => return Err(map_sqlite(err)),
    };
    if let Err(err) = conn.busy_timeout(Duration::from_secs(5)) {
        return Err(map_sqlite(err));
    }

    let check = match conn.query_row("PRAGMA quick_check(1);", [], |row| row.get::<_, String>(0)) {
        Ok(s) => s,
        Err(err) if is_corruption_error(&err) => return Ok(false),
        Err(err) => return Err(map_sqlite(err)),
    };
    if !check.eq_ignore_ascii_case("ok") {
        return Ok(false);
    }

    let version = read_user_version(&conn)?;
    if !is_usable_index(version) {
        return Ok(false);
    }

    match conn.query_row("SELECT 1 FROM files LIMIT 1;", [], |_| Ok(())) {
        Ok(()) | Err(rusqlite::Error::QueryReturnedNoRows) => Ok(true),
        Err(err) if is_corruption_error(&err) => Ok(false),
        Err(err) => Err(map_sqlite(err)),
    }
}

fn remove_sidecars(db_path: &Path) -> Result<(), DbError> {
    for suffix in ["-wal", "-shm"] {
        let path = sidecar_path(db_path, suffix);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(DbError::Io(err)),
        }
    }
    Ok(())
}

fn remove_db_files(db_path: &Path) -> Result<(), DbError> {
    match fs::remove_file(db_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(DbError::Io(err)),
    }
    remove_sidecars(db_path)
}
