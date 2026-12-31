use std::fs::File;
use std::io::Write;

use albumen_db::open_index_reader;
use albumen_model::{
    DualTime, ImageFormat, MediaEntry, MediaKind, Orientation, PackId, ThumbLocation, TimeSource,
};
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

/// Photos of different sizes, so that no two thumbnails are alike.
struct Packs {
    tmp: TempDir,
    engine: HeadlessEngine,
}

impl Packs {
    fn with(photos: u32) -> Self {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("photos")).unwrap();
        for i in 0..photos {
            let photo = make_jpeg(400 + i * 8, 400);
            write_bytes(&tmp.path().join(format!("photos/{i}.jpg")), &photo);
        }
        let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
        let engine = HeadlessEngine::open(EngineConfig::new(paths)).unwrap();
        let packs = Self { tmp, engine };
        assert_eq!(packs.scan().thumbs_built, photos as usize);
        packs
    }

    fn scan(&self) -> ScanSummary {
        let root = self.tmp.path().join("photos");
        self.engine.scan_and_index(&root, true, true).unwrap()
    }

    fn delete(&self, i: u32) {
        fs::remove_file(self.tmp.path().join(format!("photos/{i}.jpg"))).unwrap();
    }

    fn compact(&self) -> bool {
        let never = AtomicBool::new(false);
        self.engine.compact_packs(1, &never).unwrap()
    }

    fn sweep(&self) {
        let first = self.engine.current_pack().unwrap();
        self.engine.remove_unused_packs(first).unwrap();
    }

    /// The files that are in the library and their thumbnails.
    fn thumbs(&self) -> Vec<(String, ThumbLocation, Vec<u8>)> {
        let volume = self
            .engine
            .read_index(|index| index.list_volumes())
            .unwrap()[0]
            .id;
        let items = self.engine.read_index(|index| {
            let ids = index.pending_items(volume, None, 100)?;
            assert!(ids.is_empty(), "all have one");
            index.query_items_page(0, 100)
        });
        let mut items = items.unwrap();
        items.retain(|item| item.entry.status == FileStatus::Online);
        let items = items.into_iter().filter_map(|item| {
            let bytes = self.engine.read_thumbnail(item.entry.id, ThumbTier::Grid);
            Some((item.rel_path, item.grid_thumb?, bytes.unwrap()?))
        });
        let mut thumbs: Vec<_> = items.collect();
        thumbs.sort_by(|a, b| a.0.cmp(&b.0));
        thumbs
    }

    fn files(&self) -> Vec<(PackId, u64)> {
        let dir = self.engine.config.paths.thumbs_dir();
        albumen_thumb::list_packs(&dir, ThumbTier::Grid).unwrap()
    }
}

#[test]
fn space_of_deleted_photos_is_taken_back() {
    let packs = Packs::with(9);
    let before = packs.thumbs();
    let [(first, size)] = packs.files()[..] else {
        panic!("one pack");
    };
    // Two of nine are too few to copy the others.
    packs.delete(0);
    packs.delete(1);
    packs.scan();
    assert!(!packs.compact());
    for i in 2..6 {
        packs.delete(i);
    }
    packs.scan();
    assert!(packs.compact());
    // Until everybody knows about the new place, both are there.
    assert_eq!(packs.files().len(), 2);
    packs.sweep();
    let [(second, smaller)] = packs.files()[..] else {
        panic!("one pack");
    };
    assert!(second > first, "a number is never used twice");
    assert!(smaller * 2 < size, "{smaller} of {size}");

    let after = packs.thumbs();
    assert_eq!(after.len(), 3);
    for ((name, place, picture), (old_name, old_place, old_picture)) in
        after.iter().zip(&before[6..])
    {
        assert_eq!((name, picture), (old_name, old_picture));
        assert_ne!(place, old_place);
    }
    assert!(!packs.compact(), "nothing more to do");
    // The same places after a restart, and nothing is made again.
    let paths = packs.engine.config.paths.clone();
    let Packs { tmp, engine } = packs;
    engine.shutdown().unwrap();
    let engine = HeadlessEngine::open(EngineConfig::new(paths)).unwrap();
    let packs = Packs { tmp, engine };
    assert_eq!(packs.scan().thumbs_built, 0);
    assert_eq!(packs.thumbs(), after);
}

#[test]
fn stopping_a_compaction_loses_nothing() {
    let packs = Packs::with(6);
    for i in 0..4 {
        packs.delete(i);
    }
    packs.scan();
    let before = packs.thumbs();
    let at_once = AtomicBool::new(true);
    assert!(!packs.engine.compact_packs(1, &at_once).unwrap());
    packs.sweep();
    assert_eq!(packs.thumbs(), before);
    assert!(packs.compact(), "it goes on later");
    packs.sweep();
    let pictures = |thumbs: Vec<(String, ThumbLocation, Vec<u8>)>| -> Vec<_> {
        thumbs
            .into_iter()
            .map(|(name, _, picture)| (name, picture))
            .collect()
    };
    assert_eq!(pictures(packs.thumbs()), pictures(before));
}

#[test]
fn files_that_share_a_thumbnail_still_share_it_afterwards() {
    let packs = Packs::with(6);
    let shared = packs.thumbs()[4].1;
    let index = rusqlite::Connection::open(packs.engine.config.paths.index_db_path()).unwrap();
    index
        .execute(
            "UPDATE files SET grid_offset = ?1, grid_len = ?2 WHERE rel_path = '5.jpg';",
            [i64::try_from(shared.offset).unwrap(), i64::from(shared.len)],
        )
        .unwrap();
    for i in 0..4 {
        packs.delete(i);
    }
    packs.scan();
    assert!(packs.compact());
    packs.sweep();
    let after = packs.thumbs();
    assert_eq!(after[0].1, after[1].1);
    assert_ne!(after[0].1, shared);
    let one = PACK_HEADER + shared.len as usize + ThumbLocation::HEADER_LEN;
    assert_eq!(packs.files()[0].1, one as u64);
}

const PACK_HEADER: usize = albumen_thumb::PACK_HEADER_LEN;

#[test]
fn damaged_and_lost_thumbnails_are_made_again() {
    let packs = Packs::with(5);
    for i in 0..3 {
        packs.delete(i);
    }
    packs.scan();
    let good = packs.thumbs();
    let [(pack, _)] = packs.files()[..] else {
        panic!("one pack");
    };
    let path = |pack| {
        let dir = packs.engine.config.paths.thumbs_dir();
        dir.join(albumen_thumb::pack_filename(ThumbTier::Grid, pack))
    };
    // One damaged picture must not keep the whole pack alive.
    let mut bytes = fs::read(path(pack)).unwrap();
    let at = usize::try_from(good[0].1.offset).unwrap() + ThumbLocation::HEADER_LEN + 9;
    bytes[at] ^= 0xFF;
    write_bytes(&path(pack), &bytes);
    assert!(packs.compact());
    packs.sweep();
    assert_eq!(packs.scan().thumbs_built, 1);
    let pictures = |thumbs: &[(String, ThumbLocation, Vec<u8>)]| -> Vec<Vec<u8>> {
        thumbs
            .iter()
            .map(|(_, _, picture)| picture.clone())
            .collect()
    };
    assert_eq!(pictures(&packs.thumbs()), pictures(&good));

    // Somebody cut the file off, or a power cut did.
    let [(pack, _)] = packs.files()[..] else {
        panic!("one pack");
    };
    let file = File::options().write(true).open(path(pack)).unwrap();
    file.set_len(PACK_HEADER as u64).unwrap();
    assert!(!packs.compact());
    assert_eq!(packs.scan().thumbs_built, 2);
}

// The scan's progress callback can sweep while workers have appended frames
// whose results have not yet reached Pipeline::commit.
#[test]
fn a_pack_that_the_running_scan_has_filled_stays() {
    let packs = Packs::with(1);
    let engine = &packs.engine;
    let item = engine
        .read_index(|index| index.query_items_page(0, 1))
        .unwrap()
        .pop()
        .unwrap();
    let bytes = engine
        .read_thumbnail(item.entry.id, ThumbTier::Grid)
        .unwrap()
        .unwrap();
    let first = engine.current_pack().unwrap();
    let pending = {
        let mut writer = engine.grid_writer.lock().unwrap();
        // Force the boundaries instead of allocating two full 256 MiB packs.
        writer.rotate().unwrap();
        let location = writer
            .append(item.entry.content_hash.unwrap(), &bytes)
            .unwrap();
        writer.rotate().unwrap();
        location
    };
    engine.remove_unused_packs(first).unwrap();
    let writer = engine.writer().unwrap();
    writer
        .send(DbWriteCmd::UpdateThumbLocation {
            file_id: item.entry.id,
            tier: ThumbTier::Grid,
            location: pending,
        })
        .unwrap();
    writer.flush().unwrap();
    let read = engine.read_thumbnail(item.entry.id, ThumbTier::Grid);
    assert!(
        matches!(read, Ok(Some(ref picture)) if picture == &bytes),
        "a committed location in pack {} no longer resolves",
        pending.pack_id.0
    );
}

#[test]
fn a_lost_pack_does_not_make_a_photo_show_the_picture_of_another() {
    let packs = Packs::with(1);
    let (_, old, picture) = packs.thumbs().pop().unwrap();
    let id = packs
        .engine
        .read_index(|r| r.query_items_page(0, 1))
        .unwrap()[0]
        .entry
        .id;
    let paths = packs.engine.config.paths.clone();
    let dir = paths.thumbs_dir();
    let Packs { tmp: _tmp, engine } = packs;
    engine.shutdown().unwrap();
    fs::remove_file(dir.join(albumen_thumb::pack_filename(ThumbTier::Grid, old.pack_id))).unwrap();

    // A different frame with a valid CRC and the same length as the missing one.
    // A scan writes new frames before the first tidy pass.
    let engine = HeadlessEngine::open(EngineConfig::new(paths)).unwrap();
    let mut other = make_jpeg(8, 8);
    assert!(other.len() < picture.len());
    other.resize(picture.len(), 0);
    assert_ne!(picture, other);
    let replacement = {
        let mut writer = engine.grid_writer.lock().unwrap();
        let place = writer
            .append(albumen_model::ContentHash([42; 32]), &other)
            .unwrap();
        writer.sync_data().unwrap();
        place
    };
    engine.compact_packs(1, &AtomicBool::new(false)).unwrap();
    let read = engine.read_thumbnail(id, ThumbTier::Grid);
    assert!(
        !matches!(read, Ok(Some(ref picture)) if picture == &other),
        "a new frame at {replacement:?} was accepted for old location {old:?}"
    );
}

#[test]
fn a_move_that_the_index_refuses_is_an_error() {
    let packs = Packs::with(3);
    packs.delete(0);
    packs.delete(1);
    packs.scan();
    let index = rusqlite::Connection::open(packs.engine.config.paths.index_db_path()).unwrap();
    // Inject a persistent SQL write error on moves only. This tests error
    // propagation without exhausting the host disk.
    index
        .execute_batch(
            "CREATE TRIGGER refuse_move BEFORE UPDATE OF grid_pack_id ON files
         WHEN NEW.grid_pack_id IS NOT NULL AND NEW.grid_pack_id <> OLD.grid_pack_id
         BEGIN SELECT RAISE(ABORT, 'simulated index write failure'); END;",
        )
        .unwrap();
    let before = packs.thumbs();
    for _ in 0..2 {
        let result = packs.engine.compact_packs(1, &AtomicBool::new(false));
        if !matches!(result, Ok(true)) {
            return;
        }
        packs.sweep();
        assert_eq!(packs.thumbs(), before);
    }
    panic!("two successful passes reported moves without moving one thumbnail");
}

#[test]
fn a_pack_stays_while_somebody_reads_an_older_index() {
    let packs = Packs::with(3);
    packs.delete(0);
    packs.delete(1);
    packs.scan();
    let old = packs.files()[0].0;
    let reader = rusqlite::Connection::open(packs.engine.config.paths.index_db_path()).unwrap();
    reader
        .execute_batch("BEGIN; SELECT grid_pack_id FROM files;")
        .unwrap();
    assert!(packs.compact());
    packs.sweep();
    assert!(packs.files().iter().any(|&(id, _)| id == old));
    reader.execute_batch("COMMIT").unwrap();
    packs.sweep();
    assert!(packs.files().iter().all(|&(id, _)| id != old));
}

#[test]
fn a_deleted_pack_is_closed() {
    let packs = Packs::with(3);
    packs.delete(0);
    packs.delete(1);
    packs.scan();
    let old = packs.thumbs()[0].1;
    assert!(packs.compact());
    packs.sweep();
    assert!(packs.files().iter().all(|&(id, _)| id != old.pack_id));
    assert!(
        packs.engine.grid_reader.read(old).is_err(),
        "a deleted pack is still pinned by the compactor, even with no outstanding reads"
    );
}

#[test]
fn identical_photos_share_one_thumbnail_and_a_moved_one_keeps_it() {
    let packs = Packs::with(3);
    let photos = packs.tmp.path().join("photos");
    let size = packs.files()[0].1;
    fs::create_dir(photos.join("copies")).unwrap();
    for i in 0..3 {
        fs::copy(
            photos.join(format!("{i}.jpg")),
            photos.join(format!("copies/{i}.jpg")),
        )
        .unwrap();
    }
    assert_eq!(packs.scan().thumbs_built, 3);
    assert_eq!(packs.files()[0].1, size, "nothing was written");
    let thumbs = packs.thumbs();
    for i in 0..3 {
        assert_eq!(thumbs[i].1, thumbs[i + 3].1);
    }
    let index = rusqlite::Connection::open(packs.engine.config.paths.index_db_path()).unwrap();
    let known = |name: &str| {
        let sql = "SELECT width, height, dhash FROM files WHERE rel_path = ?1;";
        let row = |row: &rusqlite::Row<'_>| {
            let dhash: Option<i64> = row.get(2)?;
            Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?, dhash))
        };
        index.query_row(sql, [name], row).unwrap()
    };
    assert_eq!(known("1.jpg"), known("copies/1.jpg"));
    assert!(known("1.jpg").2.is_some());

    // To the scan, a photo in another folder is a new file.
    fs::create_dir(photos.join("2026")).unwrap();
    fs::rename(photos.join("1.jpg"), photos.join("2026/1.jpg")).unwrap();
    fs::remove_file(photos.join("copies/1.jpg")).unwrap();
    assert_eq!(packs.scan().thumbs_built, 1);
    assert_eq!(packs.files()[0].1, size);
    let moved = packs.thumbs();
    let moved = moved
        .iter()
        .find(|(name, ..)| name == "2026/1.jpg")
        .unwrap();
    assert_eq!((moved.1, &moved.2), (thumbs[1].1, &thumbs[1].2));
}
