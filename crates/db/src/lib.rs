//! SQLite storage for Albumen.
//!
//! Two databases with different durability contracts (ADR 0010):
//!
//! * `library.db` — favorites, tags, user time overrides, pending
//!   metadata edits. Precious: backed up before every migration, never
//!   deleted automatically. Refuses to write if its schema is newer than
//!   this build understands (downgrade protection, ADR 0018).
//! * `index.db` — scan results, extracted metadata, thumbnail pack offsets.
//!   Rebuildable: on corruption or incompatible schema, delete and rescan.
//!
//! Rules: `rusqlite` with hand-written SQL (no ORM, no compile-time-checked
//! query macros), WAL mode, forward-only migrations versioned with
//! `PRAGMA user_version`, a single writer thread (ADR 0012).
#![forbid(unsafe_code)]

use std::io;

use thiserror::Error;

pub mod albums;
mod backup;
pub mod dedupe;
mod index;
mod library;
mod live;
mod schema;
pub mod search;
mod writer;

pub use backup::MAX_BACKUPS;
pub use dedupe::{
    DhashCandidate, DuplicateGroup, DuplicateMember, find_exact_duplicates, list_dhash_candidates,
};
pub use index::{
    FileContents, IndexDb, IndexOpenOutcome, IndexReader, IndexStats, ItemSearchMeta, KnownPicture,
    PackUse, PendingItem, VideoContents, forget_cached_previews, open_index_reader,
};
pub use library::{LibraryDb, probe_library_schema_version};
pub use live::LiveClip;
pub use schema::{INDEX_SCHEMA_VERSION, LIBRARY_SCHEMA_VERSION};
pub use search::{SearchFilter, highest_rating, search_items};
pub use writer::{DbWriteCmd, DbWriterHandle, ThumbMove};

/// Identify our databases before a user-requested reset. Never open an arbitrary
/// database through the normal writer, which can migrate or rebuild it.
pub fn is_albumen_database(path: &std::path::Path, library: bool) -> bool {
    let Ok(db) =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let check = if library {
        "SELECT favorites.content_hash, roots.rel_root, user_overrides.local_wall_ms FROM favorites, roots, user_overrides LIMIT 0"
    } else {
        "SELECT volumes.volume_key, dirs.rel_dir, files.grid_pack_id, files.is_cloud_placeholder FROM volumes, dirs, files LIMIT 0"
    };
    db.prepare(check).is_ok()
}

/// Error returned by database operations (no `rusqlite` types leak publicly,
/// and no raw user filesystem paths appear in `Display` output per ADR 0020).
#[derive(Debug, Error)]
pub enum DbError {
    #[error(
        "database schema version {db_version} is newer than supported version {binary_version}"
    )]
    SchemaTooNew {
        db_version: u32,
        binary_version: u32,
    },
    #[error("missing database migration path from version {from} to {to}")]
    MissingMigration { from: u32, to: u32 },
    #[error("sqlite error: {message}")]
    Sqlite { message: String, code: Option<i32> },
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
    #[error("database path is not valid UTF-8")]
    InvalidPath,
    #[error("database writer thread stopped")]
    WriterStopped,
    #[error("database writer thread panicked")]
    WriterPanicked,
}

pub(crate) fn map_sqlite(err: rusqlite::Error) -> DbError {
    let code = err.sqlite_error().map(|e| e.extended_code.get());
    DbError::Sqlite {
        message: err.to_string(),
        code,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::Path;

    use albumen_model::{
        ContentHash, DualTime, FileStatus, ImageFormat, ItemRecord, MediaEntry, MediaKind,
        Orientation, PackId, ThumbLocation, ThumbTier, TimeSource, VolumeId,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::backup::{backup_library, prune_old_backups};
    use crate::index::index_is_healthy;
    use crate::library::{file_uri_immutable, sidecar_path};

    fn sample_item(volume_id: VolumeId, rel_path: &str, utc_ms: i64, hash_byte: u8) -> ItemRecord {
        ItemRecord {
            entry: MediaEntry {
                id: albumen_model::FileId(0),
                content_hash: Some(ContentHash([hash_byte; 32])),
                volume_id,
                kind: MediaKind::Image,
                time: DualTime {
                    local_wall_ms: utc_ms,
                    utc_sort_ms: utc_ms,
                    tz_offset_min: Some(480),
                    source: TimeSource::ExifWithOffset,
                },
                width: Some(4000),
                height: Some(3000),
                orientation: Orientation::IDENTITY,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
            },
            rel_path: rel_path.to_owned(),
            file_size: 2_048_000,
            mtime_ns: 1_700_000_000_000_000_000,
            format: ImageFormat::Jpeg,
            grid_thumb: None,
            preview_thumb: None,
        }
    }

    #[test]
    fn video_index_preserves_container_time_until_file_changes() {
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("index.db")).unwrap().db;
        let volume = db.upsert_volume("test", "test", None, 0, true).unwrap();
        let mut item = sample_item(volume, "film.mov", 123, 1);
        item.entry.kind = MediaKind::Video;
        item.entry.width = None;
        item.entry.height = None;
        item.entry.time.source = TimeSource::FileMtime;
        item.entry.time.tz_offset_min = None;
        item.format = ImageFormat::Unknown;
        let id = db.upsert_items(std::slice::from_ref(&item)).unwrap()[0];
        let reader = db.open_reader().unwrap();
        let writer = DbWriterHandle::spawn(db).unwrap();
        writer
            .send(DbWriteCmd::StoreContents {
                id,
                contents: Box::new(FileContents {
                    content_hash: item.entry.content_hash.unwrap(),
                    size: Some((320, 180)),
                    orientation: Orientation::IDENTITY,
                    time: Some(DualTime {
                        local_wall_ms: 456,
                        utc_sort_ms: 456,
                        tz_offset_min: None,
                        source: TimeSource::Container,
                    }),
                    dhash: None,
                    search: ItemSearchMeta::default(),
                    grid_thumb: None,
                    video: Some(VideoContents {
                        duration_ms: Some(2000),
                        codec: "H264".into(),
                        created_ms: Some(456),
                    }),
                    live_id: None,
                    clip: None,
                    status: FileStatus::Online,
                }),
            })
            .unwrap();
        writer
            .send(DbWriteCmd::UpsertItems {
                items: vec![item.clone()],
            })
            .unwrap();
        writer.flush().unwrap();
        let row = reader.get_item_by_id(id).unwrap().unwrap();
        assert_eq!(row.entry.time.utc_sort_ms, 456);
        assert_eq!(row.entry.time.source, TimeSource::Container);
        assert_eq!(row.entry.width, Some(320));
        assert_eq!(reader.video_durations(volume).unwrap()[&id], 2000);
        item.mtime_ns += 1;
        writer
            .send(DbWriteCmd::UpsertItems { items: vec![item] })
            .unwrap();
        writer.shutdown().unwrap();
        assert!(reader.video_durations(volume).unwrap().is_empty());
        assert_eq!(
            reader
                .get_item_by_id(id)
                .unwrap()
                .unwrap()
                .entry
                .time
                .utc_sort_ms,
            123
        );
    }

    #[test]
    fn library_round_trip_favorites_deterministic_order() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data/library.db");
        let backups = tmp.path().join("data/backups");

        let mut lib = LibraryDb::open(&db_path, &backups).unwrap();
        assert_eq!(lib.schema_version(), LIBRARY_SCHEMA_VERSION);
        let h_a = ContentHash([1u8; 32]);
        let h_b = ContentHash([2u8; 32]);
        assert!(!lib.is_favorite(h_a).unwrap());
        lib.set_favorite(h_b, true, 1234).unwrap();
        lib.set_favorite(h_a, true, 1234).unwrap();
        assert!(lib.is_favorite(h_a).unwrap());
        // Tie-breaker orders content_hash ASC when added_at_ms matches.
        assert_eq!(lib.list_favorites().unwrap(), vec![h_a, h_b]);
        lib.set_favorite(h_a, false, 1235).unwrap();
        assert!(!lib.is_favorite(h_a).unwrap());
    }

    #[test]
    fn library_downgrade_guard_refuses_and_creates_no_wal() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data/library.db");
        let backups = tmp.path().join("data/backups");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE future_tbl(x INT); PRAGMA user_version = 99;")
                .unwrap();
        }
        let before = fs::read(&db_path).unwrap();
        assert!(!sidecar_path(&db_path, "-wal").exists());

        let err = LibraryDb::open(&db_path, &backups).unwrap_err();
        assert!(matches!(
            err,
            DbError::SchemaTooNew {
                db_version: 99,
                binary_version: LIBRARY_SCHEMA_VERSION,
            }
        ));
        assert!(!sidecar_path(&db_path, "-wal").exists());
        assert_eq!(fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn file_uri_immutable_handles_special_chars_unc_extended_and_relative() {
        let rel_uri = file_uri_immutable(Path::new("data/library.db")).unwrap();
        assert!(rel_uri.starts_with("file:///"));
        assert!(rel_uri.ends_with("?mode=ro&immutable=1"));
        assert!(!rel_uri.starts_with("file:/data/"));

        let amp_uri =
            file_uri_immutable(&Path::new("Photos & Videos").join("a+b;c#1%2/library.db")).unwrap();
        assert!(amp_uri.contains("%20%26%20"));
        assert!(amp_uri.contains("a%2Bb%3Bc%231%252"));

        #[cfg(windows)]
        {
            let ext_uri = file_uri_immutable(Path::new(r"\\?\C:\Photos\library.db")).unwrap();
            assert_eq!(ext_uri, "file:///C:/Photos/library.db?mode=ro&immutable=1");

            let unc_uri =
                file_uri_immutable(Path::new(r"\\server\share\Photos\library.db")).unwrap();
            assert_eq!(
                unc_uri,
                "file:////server/share/Photos/library.db?mode=ro&immutable=1"
            );

            let ext_unc_uri =
                file_uri_immutable(Path::new(r"\\?\UNC\server\share\Photos\library.db")).unwrap();
            assert_eq!(
                ext_unc_uri,
                "file:////server/share/Photos/library.db?mode=ro&immutable=1"
            );
        }

        let chinese = file_uri_immutable(Path::new("照片/library.db")).unwrap();
        assert!(chinese.ends_with("/照片/library.db?mode=ro&immutable=1"));

        // Smoke-check InvalidPath redacts paths.
        assert!(!DbError::InvalidPath.to_string().contains('\\'));
    }

    #[test]
    fn library_reopens_under_a_non_ascii_path() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("用户/照片 é/library.db");
        let backups = tmp.path().join("用户/照片 é/backups");
        let hash = ContentHash([7; 32]);
        let mut library = LibraryDb::open(&db_path, &backups).unwrap();
        library.set_favorite(hash, true, 1).unwrap();
        drop(library);
        let reopened = LibraryDb::open(&db_path, &backups).expect("second launch");
        assert_eq!(reopened.list_favorites().unwrap(), [hash]);
    }

    #[test]
    fn library_migration_creates_backup_zero_padded_sort_and_tmp_prune() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("data/library.db");
        let backups = tmp.path().join("data/backups");

        let mut lib = LibraryDb::open_to_version(&db_path, &backups, 1, &[]).unwrap();
        let h = ContentHash([42u8; 32]);
        lib.set_favorite(h, true, 999).unwrap();
        drop(lib);

        let upgraded = LibraryDb::open_to_version(
            &db_path,
            &backups,
            2,
            &[(2, "CREATE TABLE extra_v2 (id INTEGER PRIMARY KEY);")],
        )
        .unwrap();
        assert_eq!(upgraded.schema_version(), 2);
        assert!(upgraded.is_favorite(h).unwrap());

        let backup_files: Vec<_> = fs::read_dir(&backups)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(backup_files.len(), 1);
        let snap_path = backup_files[0].path();
        assert_eq!(probe_library_schema_version(&snap_path).unwrap(), 1);

        // Verify zero-padded sorting keeps the highest collision sequence (not -2 > -10).
        let synthetic_dir = tmp.path().join("synthetic_backups");
        fs::create_dir_all(&synthetic_dir).unwrap();
        let stamp = "20261228T000000000Z";
        for seq in 0..=12u32 {
            let name = if seq == 0 {
                format!("library-v1-{stamp}.db")
            } else {
                format!("library-v1-{stamp}-{seq:04}.db")
            };
            let mut f = fs::File::create(synthetic_dir.join(name)).unwrap();
            f.write_all(b"x").unwrap();
        }
        let orphan_tmp = synthetic_dir.join(format!("library-v1-{stamp}-0099.db.tmp"));
        fs::File::create(&orphan_tmp).unwrap();

        prune_old_backups(&synthetic_dir, 3).unwrap();
        assert!(!orphan_tmp.exists());
        let mut kept: Vec<String> = fs::read_dir(&synthetic_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            vec![
                format!("library-v1-{stamp}-0010.db"),
                format!("library-v1-{stamp}-0011.db"),
                format!("library-v1-{stamp}-0012.db"),
            ]
        );

        let live_conn = rusqlite::Connection::open(&db_path).unwrap();
        for _ in 0..(MAX_BACKUPS + 3) {
            backup_library(&live_conn, &backups, 1, MAX_BACKUPS).unwrap();
        }
        assert_eq!(fs::read_dir(&backups).unwrap().count(), MAX_BACKUPS);
    }

    #[test]
    fn on_conflict_preserves_poisoned_and_resets_stale_thumb_on_edit() {
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("cache/index.db"))
            .unwrap()
            .db;
        let vol = db
            .upsert_volume("vol-1", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();

        let loc = ThumbLocation {
            pack_id: PackId(1),
            offset: 16,
            len: 500,
        };
        let mut orig = sample_item(vol, "2026/a.jpg", 2000, 1);
        orig.grid_thumb = Some(loc);
        let id = db.upsert_items(&[orig.clone()]).unwrap()[0];
        db.mark_poisoned(vol, "2026/a.jpg", orig.file_size, orig.mtime_ns)
            .unwrap();

        // Rescan with unchanged (file_size, mtime_ns) preserves Poisoned, hash, and thumb.
        let mut unchanged = sample_item(vol, "2026/a.jpg", 2000, 1);
        unchanged.entry.content_hash = None;
        unchanged.entry.width = None;
        unchanged.entry.height = None;
        unchanged.grid_thumb = None;
        db.upsert_items(&[unchanged]).unwrap();

        let kept = db.get_item_by_id(id).unwrap().unwrap();
        assert_eq!(kept.entry.status, FileStatus::Poisoned);
        assert_eq!(kept.grid_thumb, Some(loc));
        assert_eq!(kept.entry.content_hash, Some(ContentHash([1u8; 32])));
        assert_eq!(kept.entry.width, Some(4000));
        assert_eq!(
            db.list_poisoned_tuples(vol).unwrap(),
            vec![("2026/a.jpg".to_owned(), orig.file_size, orig.mtime_ns)]
        );

        // Modified file (different size/mtime) clears Poisoned, stale thumb, hash, and dims.
        let mut modified = sample_item(vol, "2026/a.jpg", 2001, 9);
        modified.file_size += 123;
        modified.mtime_ns += 5000;
        modified.entry.width = None;
        modified.entry.height = None;
        modified.grid_thumb = None;
        db.upsert_items(&[modified.clone()]).unwrap();

        let updated = db.get_item_by_id(id).unwrap().unwrap();
        assert_eq!(updated.entry.status, FileStatus::Online);
        assert_eq!(updated.grid_thumb, None);
        assert_eq!(updated.entry.content_hash, Some(ContentHash([9u8; 32])));
        assert_eq!(updated.entry.width, None);
        assert_eq!(updated.entry.height, None);
        assert!(db.list_poisoned_tuples(vol).unwrap().is_empty());

        // Unsupported status is likewise preserved on unchanged (size, mtime_ns)
        // and reset to Online when the file is replaced/edited.
        let mut bad = sample_item(vol, "2026/bad.jpg", 3000, 3);
        let bad_id = db.upsert_items(&[bad.clone()]).unwrap()[0];
        db.update_item_status(bad_id, FileStatus::Unsupported)
            .unwrap();
        db.upsert_items(&[bad.clone()]).unwrap();
        assert_eq!(
            db.get_item_by_id(bad_id).unwrap().unwrap().entry.status,
            FileStatus::Unsupported
        );
        bad.file_size += 77;
        db.upsert_items(&[bad]).unwrap();
        assert_eq!(
            db.get_item_by_id(bad_id).unwrap().unwrap().entry.status,
            FileStatus::Online
        );
    }

    /// Turns an index into one that 0.0.1-beta.4 has left behind.
    fn like_version_7(db_path: &std::path::Path) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(
            "DROP INDEX idx_files_no_grid;
             ALTER TABLE files DROP COLUMN grid_stale;
             ALTER TABLE volumes DROP COLUMN scan_rules;
             DROP TABLE thumb_recipe;
             CREATE INDEX idx_files_missing_grid ON files(volume_id, id)
                 WHERE grid_pack_id IS NULL AND is_cloud_placeholder = 0;
             PRAGMA user_version = 7;",
        )
        .unwrap();
    }

    #[test]
    fn concurrent_initializers_leave_just_one_recipe() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("index.db");
        let open = || {
            let conn = rusqlite::Connection::open(&path).unwrap();
            crate::schema::apply_common_pragmas(&conn).unwrap();
            // Both openers have chosen the version-zero branch in IndexDb::open.
            assert_eq!(crate::schema::read_user_version(&conn).unwrap(), 0);
            conn
        };
        let (mut first, mut second) = (open(), open());
        crate::schema::init_index(&mut first).unwrap();
        crate::schema::init_index(&mut second).unwrap();
        let count: i64 = first
            .query_row("SELECT COUNT(*) FROM thumb_recipe", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn a_waiting_opener_does_not_invalidate_a_fresh_thumbnail() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("index.db");
        let mut db = IndexDb::open(&path).unwrap().db;
        let volume = db.upsert_volume("test", "D:\\", None, 1, true).unwrap();
        let mut item = sample_item(volume, "sample.png", 10, 1);
        item.grid_thumb = Some(ThumbLocation {
            pack_id: PackId(1),
            offset: 16,
            len: 100,
        });
        let id = db.upsert_items(&[item]).unwrap()[0];
        drop(db);
        like_version_7(&path);

        let mut first = rusqlite::Connection::open(&path).unwrap();
        crate::schema::apply_common_pragmas(&first).unwrap();
        crate::schema::upgrade_index(&mut first).unwrap();
        let mut second = rusqlite::Connection::open(&path).unwrap();
        crate::schema::apply_common_pragmas(&second).unwrap();
        // Two WAL connections and a busy handler force the exact order without sleeps.
        // A holds the write lock while B checks the recipe. Before B acquires it,
        // A finishes the upgrade and replaces the thumbnail.
        first.execute_batch("BEGIN IMMEDIATE").unwrap();
        let fresh = ThumbLocation {
            pack_id: PackId(2),
            offset: 16,
            len: 100,
        };
        second
            .busy_handler(Some(move |attempt| {
                if attempt != 0 {
                    return false;
                }
                first.execute_batch("ROLLBACK").unwrap();
                crate::schema::mark_stale_thumbnails(&mut first, ThumbTier::RECIPE).unwrap();
                crate::index::update_thumb_location_conn(&first, id, ThumbTier::Grid, fresh)
                    .unwrap();
                true
            }))
            .unwrap();
        crate::schema::mark_stale_thumbnails(&mut second, ThumbTier::RECIPE).unwrap();
        let reader = open_index_reader(&path).unwrap();
        assert_eq!(
            reader.get_item_by_id(id).unwrap().unwrap().grid_thumb,
            Some(fresh)
        );
        assert_eq!(reader.pending_count(volume).unwrap(), 0);
    }

    #[test]
    fn reopening_after_schema_commit_finishes_marking_old_thumbnails() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("index.db");
        let mut db = IndexDb::open(&path).unwrap().db;
        let volume = db.upsert_volume("test", "D:\\", None, 1, true).unwrap();
        let mut item = sample_item(volume, "sample.png", 10, 1);
        item.grid_thumb = Some(ThumbLocation {
            pack_id: PackId(1),
            offset: 16,
            len: 100,
        });
        db.upsert_items(&[item]).unwrap();
        drop(db);
        like_version_7(&path);
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        crate::schema::upgrade_index(&mut conn).unwrap();
        drop(conn); // Exit between the two transactions.
        let reopened = IndexDb::open(&path).unwrap();
        assert!(!reopened.was_rebuilt);
        assert_eq!(
            reopened
                .db
                .open_reader()
                .unwrap()
                .pending_count(volume)
                .unwrap(),
            1
        );
    }

    #[test]
    fn an_update_keeps_the_library_and_makes_old_thumbnails_again() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        let mut db = IndexDb::open(&db_path).unwrap().db;
        let vol = db.upsert_volume("v", "D:\\", None, 1, true).unwrap();
        let old = ThumbLocation {
            pack_id: PackId(1),
            offset: 16,
            len: 500,
        };
        let mut photo = sample_item(vol, "hdr.png", 3000, 1);
        photo.grid_thumb = Some(old);
        let mut film = sample_item(vol, "film.mp4", 2000, 2);
        film.entry.kind = MediaKind::Video;
        film.grid_thumb = Some(old);
        let new = sample_item(vol, "new.jpg", 1000, 3);
        let ids = db.upsert_items(&[photo, film, new]).unwrap();
        assert_eq!(db.open_reader().unwrap().pending_count(vol).unwrap(), 1);
        drop(db);
        like_version_7(&db_path);

        let outcome = IndexDb::open(&db_path).unwrap();
        assert!(!outcome.was_rebuilt, "the timeline must not become empty");
        let mut db = outcome.db;
        let shown = db.get_item_by_id(ids[0]).unwrap().unwrap();
        assert_eq!(shown.grid_thumb, Some(old), "shown until there is another");
        let reader = db.open_reader().unwrap();
        let pending = || -> Vec<_> {
            let items = reader.pending_items(vol, None, 10).unwrap();
            assert_eq!(items.len(), reader.pending_count(vol).unwrap());
            items.iter().map(|item| item.id).collect()
        };
        let mut found = pending();
        found.sort_unstable();
        // The system makes the pictures of videos.
        assert_eq!(found, [ids[0], ids[2]]);

        // A rescan does not forget about it, and the new thumbnail settles it.
        let mut seen = sample_item(vol, "hdr.png", 3000, 1);
        seen.entry.content_hash = None;
        db.upsert_items(&[seen]).unwrap();
        assert!(pending().contains(&ids[0]));
        let renewed = ThumbLocation {
            pack_id: PackId(2),
            ..old
        };
        db.update_thumb_location(ids[0], ThumbTier::Grid, renewed)
            .unwrap();
        assert_eq!(pending(), [ids[2]]);
        drop((reader, db));

        // It happens once for each recipe.
        let db = IndexDb::open(&db_path).unwrap().db;
        assert_eq!(db.open_reader().unwrap().pending_count(vol).unwrap(), 1);
        drop(db);
        let mut conn = rusqlite::Connection::open(&db_path).unwrap();
        crate::schema::mark_stale_thumbnails(&mut conn, ThumbTier::RECIPE + 1).unwrap();
        let stale: i64 = conn
            .query_row("SELECT SUM(grid_stale) FROM files;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stale, 1);
    }

    /// Asked at every scan, also in a library that has nothing new.
    #[test]
    fn looking_for_thumbnails_to_make_reads_no_other_rows() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        drop(IndexDb::open(&db_path).unwrap());
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let plan = |sql: &str| -> String {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows = stmt.query_map([], |row| row.get::<_, String>(3)).unwrap();
            rows.map(Result::unwrap).collect::<Vec<_>>().join("; ")
        };
        let wanted = "volume_id = 1 AND (grid_pack_id IS NULL OR grid_stale = 1)
            AND is_cloud_placeholder = 0 AND status = 0 AND video_codec IS NULL";
        let count = plan(&format!("SELECT COUNT(*) FROM files WHERE {wanted}"));
        assert!(count.contains("idx_files_no_grid"), "{count}");
        let page = plan(&format!(
            "SELECT id FROM files WHERE {wanted} AND (mtime_ns, id) < (9, 9)
             ORDER BY mtime_ns DESC, id DESC LIMIT 5"
        ));
        assert!(page.contains("idx_files_no_grid"), "{page}");
        assert!(!page.contains("TEMP B-TREE"), "{page}");
    }

    #[test]
    fn deleting_a_folder_keeps_its_siblings() {
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("cache/index.db"))
            .unwrap()
            .db;
        let vol = db
            .upsert_volume("vol-dirs", "D:\\", Some("NTFS"), 1000, true)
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

        let mut dir_mtimes = db.list_dir_mtimes(vol).unwrap();
        dir_mtimes.sort();
        assert_eq!(dir_mtimes.len(), 4);

        let ids = db
            .upsert_items(&[
                sample_item(vol, "2026/ramen-shop.jpg", 1000, 1),
                sample_item(vol, "2026-backup/keep_me.jpg", 2000, 2),
                sample_item(vol, "2026/kyoto/day1/temple.png", 3000, 3),
            ])
            .unwrap();

        // `mark_deleted_in_dir` must NOT touch sibling-prefix dir `2026-backup`.
        assert_eq!(db.mark_deleted_in_dir(vol, "2026", &[]).unwrap(), 1);
        assert_eq!(
            db.get_item_by_id(ids[0]).unwrap().unwrap().entry.status,
            FileStatus::Missing
        );
        assert_eq!(
            db.get_item_by_id(ids[1]).unwrap().unwrap().entry.status,
            FileStatus::Online
        );

        // `mark_subdir_deleted` removes `2026/kyoto` + descendants, not `2026-backup`.
        assert_eq!(db.mark_subdir_deleted(vol, "2026/kyoto").unwrap(), 1);
        assert_eq!(
            db.get_item_by_id(ids[2]).unwrap().unwrap().entry.status,
            FileStatus::Missing
        );
        assert_eq!(db.get_dir_mtime(vol, "2026/kyoto/day1").unwrap(), None);
        assert_eq!(db.get_dir_mtime(vol, "2026-backup").unwrap(), Some(40));
    }

    #[test]
    fn timeline_pages_keep_one_snapshot_while_a_scan_commits() {
        use albumen_model::FileId;
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("index.db")).unwrap().db;
        let volume = db.upsert_volume("main", "photos", None, 1, true).unwrap();
        let other = db.upsert_volume("other", "more", None, 1, true).unwrap();
        let items: Vec<_> = (0..1030)
            .map(|n| sample_item(volume, &format!("dir{}/image{n}.jpg", n % 3), n, 1))
            .collect();
        let original = db.upsert_items(&items).unwrap();
        db.upsert_items(&[sample_item(other, "other.jpg", 1, 2)])
            .unwrap();
        let reader = db.open_reader().unwrap();
        let read_pages = |index: &IndexReader| -> Result<Vec<FileId>, DbError> {
            let page = index.timeline_batch(volume, FileId(0))?;
            assert_eq!(page.len(), 1024);
            let cursor = page.last().unwrap().entry.id;
            // A different connection commits on both sides of the cursor.
            db.update_item_status(original[0], FileStatus::Missing)?;
            db.update_item_status(original[1024], FileStatus::Missing)?;
            db.upsert_items(&[sample_item(volume, "new.jpg", 0, 3)])?;
            let next = index.timeline_batch(volume, cursor)?;
            Ok(page.into_iter().chain(next).map(|r| r.entry.id).collect())
        };
        let observed = reader.with_snapshot(read_pages).unwrap();
        assert_eq!(&observed[..1024], &original[..1024]);
        assert_eq!(&observed[1024..], &original[1024..]);
        let next = reader.timeline_batch(volume, original[1023]).unwrap();
        assert_eq!(next[0].entry.id, original[1025]);
        assert_eq!(next.last().unwrap().rel_path, "new.jpg");
    }

    #[test]
    fn targeted_reader_queries_stats_thumb_loc_and_keyset_missing() {
        let tmp = TempDir::new().unwrap();
        let mut db = IndexDb::open(&tmp.path().join("cache/index.db"))
            .unwrap()
            .db;
        let vol = db
            .upsert_volume("vol-q", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();

        let loc = ThumbLocation {
            pack_id: PackId(2),
            offset: 64,
            len: 900,
        };
        let mut has_thumb = sample_item(vol, "a/thumb.jpg", 100, 1);
        has_thumb.grid_thumb = Some(loc);
        let need_1 = sample_item(vol, "a/need1.jpg", 200, 2);
        let need_2 = sample_item(vol, "a/need2.jpg", 300, 3);
        let mut cloud = sample_item(vol, "a/cloud.heic", 400, 4);
        cloud.entry.is_cloud_placeholder = true;
        cloud.entry.status = FileStatus::CloudPlaceholder;

        let ids = db
            .upsert_items(&[has_thumb, need_1, need_2, cloud])
            .unwrap();

        let reader = db.open_reader().unwrap();
        assert_eq!(
            reader.get_thumb_location(ids[0], ThumbTier::Grid).unwrap(),
            Some(loc)
        );
        assert_eq!(
            reader.get_thumb_location(ids[1], ThumbTier::Grid).unwrap(),
            None
        );

        let st = reader.stats().unwrap();
        assert_eq!(st.volume_count, 1);
        assert_eq!(st.item_count, 4);
        assert_eq!(st.grid_thumb_count, 1);
        assert_eq!(st.cloud_placeholder_count, 1);

        assert_eq!(reader.pending_count(vol).unwrap(), 2);
        let first = reader.pending_items(vol, None, 1).unwrap();
        let rest = reader.pending_items(vol, first.last(), 10).unwrap();
        let mut found: Vec<_> = first.iter().chain(&rest).map(|item| item.id).collect();
        found.sort_unstable();
        assert_eq!(found, [ids[1], ids[2]]);
        assert!(first[0].mtime_ns >= rest[0].mtime_ns);
    }

    #[test]
    fn index_rebuilds_on_corruption_and_keeps_healthy_db_on_busy_error() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        // Corrupt bytes -> healthy returns Ok(false) -> rebuild.
        {
            let mut f = fs::File::create(&db_path).unwrap();
            f.write_all(b"not a valid sqlite database file at all")
                .unwrap();
        }
        assert!(!index_is_healthy(&db_path).unwrap());
        let outcome = IndexDb::open(&db_path).unwrap();
        assert!(outcome.was_rebuilt);
        drop(outcome);

        // Wrong schema version -> rebuild.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 777;").unwrap();
        }
        let outcome = IndexDb::open(&db_path).unwrap();
        assert!(outcome.was_rebuilt);
        drop(outcome);

        // Stray sidecars with no DB file are cleaned up safely before WAL re-opens.
        fs::remove_file(&db_path).unwrap();
        let stray_wal = sidecar_path(&db_path, "-wal");
        {
            let mut f = fs::File::create(&stray_wal).unwrap();
            f.write_all(b"stale wal garbage").unwrap();
        }
        let outcome = IndexDb::open(&db_path).unwrap();
        assert!(!outcome.was_rebuilt);
        assert_eq!(outcome.db.item_count().unwrap(), 0);
        // The stale garbage file was removed before SQLite created a fresh WAL.
        let wal_bytes = fs::read(&stray_wal).unwrap_or_default();
        assert!(!wal_bytes.starts_with(b"stale wal garbage"));

        // Missing path under health check returns Err (not Ok(false) rebuild signal).
        let bogus = tmp.path().join("no_such_dir/index.db");
        assert!(index_is_healthy(&bogus).is_err());
    }

    #[test]
    fn writer_drains_over_256_commands_on_shutdown() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        let outcome = IndexDb::open(&db_path).unwrap();
        let reader = outcome.db.open_reader().unwrap();
        let writer = DbWriterHandle::spawn(outcome.db).unwrap();

        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        writer
            .send(DbWriteCmd::UpsertVolume {
                volume_key: "vol-drain".to_owned(),
                mount_point: "E:\\".to_owned(),
                fs_type: Some("exFAT".to_owned()),
                last_seen_ms: 100,
                is_online: true,
                reply: reply_tx,
            })
            .unwrap();
        let vol = reply_rx.recv().unwrap().unwrap();

        // Queue > MAX_BATCH_COMMANDS (256) single-item upserts, then immediately shut down.
        for i in 0..320u32 {
            let item = sample_item(vol, &format!("trip/p_{i:04}.jpg"), i64::from(i), i as u8);
            writer
                .send(DbWriteCmd::UpsertItems { items: vec![item] })
                .unwrap();
        }
        writer.shutdown().unwrap();

        assert_eq!(reader.item_count().unwrap(), 320);
    }

    #[test]
    fn writer_batches_with_concurrent_reader() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        let outcome = IndexDb::open(&db_path).unwrap();
        let reader = outcome.db.open_reader().unwrap();
        let writer = DbWriterHandle::spawn(outcome.db).unwrap();

        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        writer
            .send(DbWriteCmd::UpsertVolume {
                volume_key: "vol-writer-1".to_owned(),
                mount_point: "E:\\".to_owned(),
                fs_type: Some("exFAT".to_owned()),
                last_seen_ms: 100,
                is_online: true,
                reply: reply_tx,
            })
            .unwrap();
        let vol = reply_rx.recv().unwrap().unwrap();

        let items: Vec<ItemRecord> = (0..50)
            .map(|i| {
                sample_item(
                    vol,
                    &format!("trip/photo_{i:03}.jpg"),
                    i64::from(i) * 100,
                    i,
                )
            })
            .collect();
        writer.send(DbWriteCmd::UpsertItems { items }).unwrap();
        writer.flush().unwrap();

        assert_eq!(reader.item_count().unwrap(), 50);
        assert_eq!(reader.list_volumes().unwrap().len(), 1);

        writer.shutdown().unwrap();
    }
}
