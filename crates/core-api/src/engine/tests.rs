use std::fs::File;
use std::io::Write;

use albumen_db::open_index_reader;
use albumen_model::{DualTime, ImageFormat, MediaEntry, MediaKind, Orientation, TimeSource};
use albumen_scan::VolumeTracker;
use albumen_thumb::{crc32_ieee, encode_srgb_jpeg};
use tempfile::TempDir;

use super::*;

fn write_bytes(path: &Path, bytes: &[u8]) {
    let mut f = File::create(path).unwrap();
    f.write_all(bytes).unwrap();
}

fn make_jpeg(w: u32, h: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            rgba[i] = ((x * 255) / w.max(1)) as u8;
            rgba[i + 1] = ((y * 255) / h.max(1)) as u8;
            rgba[i + 2] = 160;
            rgba[i + 3] = 255;
        }
    }
    encode_srgb_jpeg(w, h, &rgba, 82).unwrap()
}

fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc_in = Vec::with_capacity(4 + data.len());
    crc_in.extend_from_slice(chunk_type);
    crc_in.extend_from_slice(data);
    out.extend_from_slice(&crc32_ieee(&crc_in).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    (s2 << 16) | s1
}

fn make_png_2x2() -> Vec<u8> {
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&2u32.to_be_bytes());
    ihdr.extend_from_slice(&2u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    let raw = [
        0, 255, 0, 0, 255, 0, 255, 0, 255, // row 0
        0, 0, 0, 255, 255, 255, 255, 0, 255, // row 1
    ];
    let mut zlib = vec![0x78, 0x01, 0x01];
    let len = raw.len() as u16;
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    out.extend_from_slice(&png_chunk(b"IDAT", &zlib));
    out.extend_from_slice(&png_chunk(b"IEND", &[]));
    out
}

fn make_gif_1x1() -> Vec<u8> {
    vec![
        b'G', b'I', b'F', b'8', b'9', b'a', 1, 0, 1, 0, 0x80, 0, 0, 0x10, 0x80, 0xE0, 0, 0, 0,
        0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 0x01, 0, 0x3B,
    ]
}

fn make_webp_1x1_lossless() -> Vec<u8> {
    let vp8l: [u8; 8] = [0x2F, 0x00, 0x00, 0x00, 0x00, 0x88, 0x88, 0x08];
    let riff_len = 4 + 8 + vp8l.len() as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
    out.extend_from_slice(&vp8l);
    out
}

#[test]
fn end_to_end_restart_pruning_permanent_failure_and_deleted_subdir() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    let nested = photos.join("kyoto");
    fs::create_dir_all(&nested).unwrap();

    write_bytes(&photos.join("alpha.jpg"), &make_jpeg(32, 24));
    write_bytes(&photos.join("beta.png"), &make_png_2x2());
    write_bytes(&nested.join("gamma.gif"), &make_gif_1x1());
    write_bytes(&nested.join("delta.webp"), &make_webp_1x1_lossless());
    write_bytes(&nested.join("corrupt.jpg"), b"definitely-not-a-jpeg");

    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    // Initial metadata pass settles NTFS's cached parent-dir `DUP_INFO` mtime
    // for the newly populated `kyoto` subdirectory before thumbnailing.
    let _ = engine.scan_and_index(&photos, false, false).unwrap();

    let first = engine.scan_and_index(&photos, false, true).unwrap();
    assert_eq!(first.thumbs_built, 4);
    assert_eq!(first.thumbs_failed, 1);

    let items = engine.read_index(|r| r.query_items_page(0, 10)).unwrap();
    let alpha = items.iter().find(|i| i.rel_path == "alpha.jpg").unwrap();
    let thumb = engine
        .read_thumbnail(alpha.entry.id, ThumbTier::Grid)
        .unwrap()
        .unwrap();
    assert!(thumb.starts_with(&[0xFF, 0xD8]));
    assert!(thumb.ends_with(&[0xFF, 0xD9]));
    engine.shutdown().unwrap();

    // Reopen engine: cached_dir_mtimes MUST hydrate from index.db, and
    // permanent-failed corrupt.jpg MUST NOT be retried!
    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    let second = engine.scan_and_index(&photos, false, true).unwrap();
    assert_eq!(second.dirs_pruned, 2);
    assert_eq!(second.files_upserted, 0);
    assert_eq!(second.thumbs_failed, 0);

    // Delete entire `kyoto` subdirectory: descendants must become Missing!
    fs::remove_dir_all(&nested).unwrap();
    let third = engine.scan_and_index(&photos, false, false).unwrap();
    assert!(third.dirs_visited >= 1);
    assert_eq!(engine.stats().unwrap().missing_count, 3);

    // Edit alpha.jpg in place with a larger valid JPEG -> stale thumb resets and rebuilds!
    let bigger = make_jpeg(64, 48);
    assert!(bigger.len() != make_jpeg(32, 24).len());
    write_bytes(&photos.join("alpha.jpg"), &bigger);
    let fourth = engine.scan_and_index(&photos, true, true).unwrap();
    assert_eq!(fourth.thumbs_built, 1);
    engine.shutdown().unwrap();
}

/// Photos and their thumbnails have to look alike after an update as well.
#[test]
fn a_new_way_to_make_thumbnails_replaces_the_old_ones() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    fs::create_dir_all(&photos).unwrap();
    write_bytes(&photos.join("a.jpg"), &make_jpeg(32, 24));
    write_bytes(&photos.join("b.jpg"), &make_jpeg(48, 32));
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let thumbnails = || -> Vec<_> {
        let reader = open_index_reader(&paths.index_db_path()).unwrap();
        let items = reader.query_items_page(0, 10).unwrap().into_iter();
        items.map(|item| item.grid_thumb.unwrap()).collect()
    };
    let scan = || {
        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        let summary = engine.scan_and_index(&photos, false, true).unwrap();
        for location in thumbnails() {
            assert!(engine.grid_reader.read(location).is_ok());
        }
        engine.shutdown().unwrap();
        summary.thumbs_built
    };
    assert_eq!(scan(), 2);
    let before = thumbnails();
    assert_eq!(scan(), 0, "nothing has changed");

    let index = rusqlite::Connection::open(paths.index_db_path()).unwrap();
    index
        .execute_batch("UPDATE thumb_recipe SET version = 0;")
        .unwrap();
    drop(index);
    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    assert!(!engine.stats().unwrap().index_was_rebuilt);
    engine.shutdown().unwrap();
    assert_eq!(thumbnails(), before, "the old ones are shown meanwhile");
    assert_eq!(scan(), 2, "although no file has changed");
    assert!(thumbnails().iter().all(|new| !before.contains(new)));
    assert_eq!(scan(), 0);
}

#[test]
fn poison_journal_v2_survives_index_db_rebuild() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    fs::create_dir_all(&photos).unwrap();
    write_bytes(&photos.join("crasher.jpg"), &make_jpeg(16, 16));
    write_bytes(&photos.join("healthy.jpg"), &make_jpeg(16, 16));

    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));

    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    engine.scan_and_index(&photos, false, false).unwrap();
    engine.shutdown().unwrap();

    let reader = open_index_reader(&paths.index_db_path()).unwrap();
    let vol_key = reader.list_volumes().unwrap()[0].volume_key.clone();
    let crasher = reader
        .query_items_page(0, 10)
        .unwrap()
        .into_iter()
        .find(|i| i.rel_path == "crasher.jpg")
        .unwrap();
    drop(reader);

    // Write unmatched BEGIN2 keyed by stable volume_key_hash, then CORRUPT index.db!
    let journal = PoisonJournal::open(paths.poison_journal_path()).unwrap();
    journal
        .begin_attempt(PoisonKey::from_volume_and_path(
            &vol_key,
            &crasher.rel_path,
            crasher.file_size,
            crasher.mtime_ns,
        ))
        .unwrap();
    drop(journal);
    // Overwrite `index.db` AND remove any stale WAL/SHM left by the read-only reader
    // so SQLite cannot recover Page 1 from the old WAL frames.
    let _ = fs::remove_file(format!("{}-wal", paths.index_db_path().display()));
    let _ = fs::remove_file(format!("{}-shm", paths.index_db_path().display()));
    write_bytes(&paths.index_db_path(), b"corrupt index bytes");

    // Reopen: index.db rebuilds empty, poison key MUST stay deferred (NOT wiped!),
    // and scanning rediscovers crasher.jpg and marks it Poisoned!
    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    assert!(engine.stats().unwrap().index_was_rebuilt);
    let summary = engine.scan_and_index(&photos, false, true).unwrap();
    assert_eq!(summary.thumbs_built, 1);
    assert_eq!(summary.thumbs_skipped_poisoned, 1);
    assert_eq!(engine.stats().unwrap().poisoned_count, 1);
    engine.shutdown().unwrap();

    // After matching & persisting, poison.journal has been compacted empty.
    assert_eq!(fs::metadata(paths.poison_journal_path()).unwrap().len(), 0);
}

#[test]
fn cloud_placeholder_item_is_never_opened_or_thumbnailed() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    fs::create_dir_all(&photos).unwrap();
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));

    let mut idx = IndexDb::open(&paths.index_db_path()).unwrap().db;
    let resolved = VolumeTracker::resolve_root(&photos).unwrap();
    let vol = idx
        .upsert_volume(
            &resolved.volume_key,
            &resolved.mount_point,
            resolved.fs_type.as_deref(),
            1000,
            true,
        )
        .unwrap();
    idx.upsert_items(&[albumen_model::ItemRecord {
        entry: MediaEntry {
            id: FileId(0),
            content_hash: None,
            volume_id: vol,
            kind: MediaKind::Image,
            time: DualTime {
                local_wall_ms: 1000,
                utc_sort_ms: 1000,
                tz_offset_min: None,
                source: TimeSource::FileMtime,
            },
            width: None,
            height: None,
            orientation: Orientation::IDENTITY,
            status: FileStatus::CloudPlaceholder,
            is_cloud_placeholder: false, // Even if flag mismatched, status guards it!
        },
        rel_path: "never_open_me.heic".to_owned(),
        file_size: 4096,
        mtime_ns: 1_000_000_000,
        format: ImageFormat::Heif,
        grid_thumb: None,
        preview_thumb: None,
    }])
    .unwrap();
    drop(idx);

    let engine = HeadlessEngine::open(EngineConfig::new(paths)).unwrap();
    let summary = engine.scan_and_index(&photos, false, true).unwrap();
    assert_eq!(summary.thumbs_built, 0);
    assert_eq!(summary.thumbs_failed, 0);
    engine.shutdown().unwrap();
}

#[test]
fn rel_path_traversal_is_rejected() {
    assert!(validate_rel_path("../escape.jpg").is_none());
    assert!(validate_rel_path("a/../b.jpg").is_none());
    assert!(validate_rel_path("/abs.jpg").is_none());
    assert!(validate_rel_path(r"\abs.jpg").is_none());
    assert!(validate_rel_path("C:/drive.jpg").is_none());
    assert!(validate_rel_path("").is_none());
    assert!(validate_rel_path("a//b.jpg").is_none());
    assert_eq!(
        validate_rel_path("2026/kyoto/a.jpg"),
        Some(PathBuf::from("2026").join("kyoto").join("a.jpg"))
    );
}

#[test]
fn library_downgrade_refuses_engine_open_without_touching_cache_or_db() {
    let tmp = TempDir::new().unwrap();
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    {
        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
        engine.shutdown().unwrap();
    }
    let mut bytes = fs::read(paths.library_db_path()).unwrap();
    bytes[60..64].copy_from_slice(&999u32.to_be_bytes());
    write_bytes(&paths.library_db_path(), &bytes);
    let cache_dir = tmp.path().join("cache-fresh");
    let fresh_paths = EnginePaths::new(paths.data_dir.clone(), cache_dir.clone());

    let err = HeadlessEngine::open(EngineConfig::new(fresh_paths)).unwrap_err();
    assert!(matches!(
        err,
        EngineError::SchemaTooNew {
            db_version: 999,
            binary_version: albumen_db::LIBRARY_SCHEMA_VERSION,
        }
    ));
    assert!(!cache_dir.exists());
    assert_eq!(fs::read(paths.library_db_path()).unwrap(), bytes);
}

#[test]
fn mark_volume_offline_preserves_rows_and_cloud_flag() {
    let tmp = TempDir::new().unwrap();
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let mut idx = IndexDb::open(&paths.index_db_path()).unwrap().db;
    let vol = idx
        .upsert_volume("vol-offline", "Z:\\", Some("NTFS"), 1000, true)
        .unwrap();
    idx.upsert_items(&[albumen_model::ItemRecord {
        entry: MediaEntry {
            id: FileId(0),
            content_hash: None,
            volume_id: vol,
            kind: MediaKind::Image,
            time: DualTime {
                local_wall_ms: 1000,
                utc_sort_ms: 1000,
                tz_offset_min: None,
                source: TimeSource::FileMtime,
            },
            width: None,
            height: None,
            orientation: Orientation::IDENTITY,
            status: FileStatus::CloudPlaceholder,
            is_cloud_placeholder: true,
        },
        rel_path: "remote.heic".to_owned(),
        file_size: 100,
        mtime_ns: 1000,
        format: ImageFormat::Heif,
        grid_thumb: None,
        preview_thumb: None,
    }])
    .unwrap();
    drop(idx);

    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    engine.mark_volume_offline(vol).unwrap();
    engine.shutdown().unwrap();

    let reader = open_index_reader(&paths.index_db_path()).unwrap();
    let vols = reader.list_volumes().unwrap();
    assert!(!vols[0].is_online);
    let item = &reader.query_items_page(0, 10).unwrap()[0];
    assert_eq!(item.entry.status, FileStatus::Offline);
    assert!(item.entry.is_cloud_placeholder);
}
