use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use albumen_model::ThumbTier;
use albumen_thumb::encode_srgb_jpeg;
use tempfile::TempDir;

use super::*;
use crate::EnginePaths;
use crate::settings::AutoScanSetting;

use super::test_files::{LIVE_ID, live_movie};

mod bench;

const TIMEOUT: Duration = Duration::from_secs(15);

fn write_bytes(path: &Path, bytes: &[u8]) {
    File::create(path).unwrap().write_all(bytes).unwrap();
}

fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
    let rgba: Vec<u8> = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .flat_map(|(x, y)| [(x * 7) as u8, (y * 5) as u8, 160, 255])
        .collect();
    encode_srgb_jpeg(width, height, &rgba, 82).unwrap()
}

/// `make_jpeg` with the note in which an iPhone stores the identifier of a Live Photo.
fn live_jpeg() -> Vec<u8> {
    let mut note = b"Apple iOS\0\0\x01MM\0\x01\0\x11\0\x02\0\0\0\x25\0\0\0\x20\0\0\0\0".to_vec();
    note.extend(LIVE_ID.as_bytes());
    note.push(0);
    let mut tiff = b"MM\0*\0\0\0\x08".to_vec();
    tiff.extend([0, 1, 0x87, 0x69, 0, 4, 0, 0, 0, 1, 0, 0, 0, 26, 0, 0, 0, 0]);
    tiff.extend([0, 1, 0x92, 0x7C, 0, 7, 0, 0, 0, note.len() as u8]);
    tiff.extend([0, 0, 0, 44, 0, 0, 0, 0]);
    tiff.extend(note);
    with_exif(&tiff)
}

/// `make_jpeg` with a capture time.
fn dated_jpeg(date: &str) -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0".to_vec();
    // IFD0 with a pointer to the EXIF folder, which holds only DateTimeOriginal.
    tiff.extend_from_slice(&[1, 0, 0x69, 0x87, 4, 0, 1, 0, 0, 0, 26, 0, 0, 0, 0, 0, 0, 0]);
    tiff.extend_from_slice(&[1, 0, 0x03, 0x90, 2, 0, 20, 0, 0, 0, 44, 0, 0, 0, 0, 0, 0, 0]);
    tiff.extend_from_slice(date.as_bytes());
    tiff.push(0);
    with_exif(&tiff)
}

fn with_exif(tiff: &[u8]) -> Vec<u8> {
    let jpeg = make_jpeg(48, 32);
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

fn folders(roots: &[&Path], auto_scan: AutoScanSetting) -> LibraryFolders {
    LibraryFolders {
        roots: roots.iter().map(|root| root.to_path_buf()).collect(),
        auto_scan,
    }
}

fn config(paths: &EnginePaths, roots: &[&Path]) -> LibraryConfig {
    LibraryConfig {
        paths: paths.clone(),
        folders: folders(roots, AutoScanSetting::Startup),
    }
}

/// Follows a scan to its end and returns whether it was incomplete.
fn wait_for_scan(handle: &mut CoreHandle, events: &Receiver<CoreEvent>) -> bool {
    loop {
        match events.recv_timeout(TIMEOUT).unwrap() {
            CoreEvent::ScanFinished { incomplete } => {
                handle.refresh();
                return incomplete;
            }
            CoreEvent::LibraryFailed => panic!("scan failed"),
            _ => {}
        }
    }
}

fn names(handle: &CoreHandle) -> Vec<String> {
    let items = handle.query_items(0, usize::MAX);
    items.into_iter().map(|item| item.filename).collect()
}

#[test]
fn live_timeline_isolates_roots_indexes_sidecars_and_serves_cached_pixels() {
    let tmp = TempDir::new().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let jpg = make_jpeg(32, 24);
    for folder in [&a, &b] {
        fs::create_dir_all(folder).unwrap();
        write_bytes(&folder.join("same.jpg"), &jpg);
    }
    let mut doc = albumen_metadata::xmp::XmpDocument::default();
    doc.set_property("dc:title", "Orchard");
    doc.set_property("xmp:Rating", "4");
    write_bytes(&a.join("same.jpg.xmp"), &doc.serialize_packet().unwrap());
    let (mut handle, rx) = CoreHandle::start_library(config(&paths, &[&a, &b]));
    assert!(!wait_for_scan(&mut handle, &rx));
    assert_eq!(handle.item_count(), 2);
    let ids = handle.query_item_ids(0, 2);
    assert_ne!(ids[0], ids[1]);
    assert_eq!(
        handle.sections().iter().map(|s| s.item_count).sum::<u32>(),
        2
    );
    let resolved =
        crate::dedupe::DedupeService::resolve_member_paths(&paths.index_db_path(), &ids).unwrap();
    for (i, r) in resolved.iter().enumerate() {
        assert_eq!(handle.local_path(i).as_ref(), Some(&r.path));
        assert!(r.path.is_file());
    }
    assert_ne!(resolved[0].path, resolved[1].path);
    let reader = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
    let hits = albumen_db::search_items(
        &reader,
        &albumen_db::SearchFilter {
            text: Some("Orchard".into()),
            min_rating: Some(4),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        albumen_db::find_exact_duplicates(&reader, false, 2)
            .unwrap()
            .len(),
        1
    );
    handle.send(CoreCommand::RequestThumbnails {
        generation: 1,
        tier: ThumbTier::Grid,
        target_px: 160,
        visible: ids,
        prefetch: Vec::new(),
    });
    for _ in 0..2 {
        let CoreEvent::ThumbnailReady(image) = rx.recv_timeout(TIMEOUT).unwrap() else {
            panic!("expected cached pixels");
        };
        assert_eq!(image.rgba8.len(), (image.width * image.height * 4) as usize);
        assert_ne!(image.width, image.height);
    }
    handle.shutdown();
    // Simulate an unplugged folder by moving only the temporary test fixture.
    let unplugged = tmp.path().join("unplugged");
    fs::rename(&a, &unplugged).unwrap();
    let (mut offline, events) = CoreHandle::start_library(config(&paths, &[&a]));
    assert!(wait_for_scan(&mut offline, &events));
    assert_eq!(offline.item_count(), 1);
    assert!(offline.item_by_index(0).unwrap().is_offline);
    assert!(offline.local_path(0).is_none());
    assert!(b.join("same.jpg").is_file());
    assert_eq!(reader.list_volumes().unwrap().len(), 1);
    assert!(
        albumen_db::find_exact_duplicates(&reader, true, 2)
            .unwrap()
            .is_empty()
    );
    offline.shutdown();
    fs::rename(&unplugged, &a).unwrap();
    let (mut restored, events) = CoreHandle::start_library(config(&paths, &[&a, &b]));
    assert!(!wait_for_scan(&mut restored, &events));
    assert_eq!(restored.item_count(), 2);
    assert!(restored.local_path(0).is_some());
    restored.shutdown();
}

#[test]
fn capture_time_orders_the_timeline_and_the_size_is_known() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    fs::create_dir_all(&photos).unwrap();
    write_bytes(&photos.join("old.jpg"), &dated_jpeg("2009:01:02 03:04:05"));
    write_bytes(&photos.join("new.jpg"), &dated_jpeg("2021:06:07 08:09:10"));
    write_bytes(
        &photos.join("middle.jpg"),
        &dated_jpeg("2015:03:04 23:59:59"),
    );
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut handle, events) = CoreHandle::start_library(config(&paths, &[&photos]));
    wait_for_scan(&mut handle, &events);
    assert_eq!(names(&handle), ["new.jpg", "middle.jpg", "old.jpg"]);
    let middle = handle.item_by_index(1).unwrap();
    assert_eq!((middle.year, middle.month, middle.day), (2015, 3, 4));
    assert_eq!((middle.hour, middle.minute), (23, 59));
    assert_eq!((middle.width, middle.height), (48, 32));
    assert_eq!(handle.index_of(middle.id), Some(1));

    // A correction by the user counts more than the file.
    let mut library =
        albumen_db::LibraryDb::open(&paths.library_db_path(), &paths.backups_dir()).unwrap();
    let reader = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
    let hash = reader
        .get_item_by_id(middle.id)
        .unwrap()
        .unwrap()
        .entry
        .content_hash
        .unwrap();
    library
        .upsert_override(
            hash,
            "exif.date_time_original",
            "\"2024:01:01 10:00:00\"",
            None,
            1,
        )
        .unwrap();
    handle.send(CoreCommand::Rescan(ScanScope::default()));
    wait_for_scan(&mut handle, &events);
    assert_eq!(names(&handle), ["middle.jpg", "new.jpg", "old.jpg"]);
    handle.shutdown();
}

#[test]
fn last_known_library_shows_without_a_scan() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    fs::create_dir_all(&photos).unwrap();
    write_bytes(&photos.join("a.jpg"), &make_jpeg(32, 24));
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut first, events) = CoreHandle::start_library(config(&paths, &[&photos]));
    wait_for_scan(&mut first, &events);
    first.shutdown();

    write_bytes(&photos.join("b.jpg"), &make_jpeg(32, 25));
    let manual = LibraryConfig {
        folders: folders(&[&photos], AutoScanSetting::Off),
        ..config(&paths, &[])
    };
    let (mut handle, events) = CoreHandle::start_library(manual);
    wait_for_scan(&mut handle, &events);
    assert_eq!(names(&handle), ["a.jpg"]);
    assert!(handle.local_path(0).is_some());

    handle.send(CoreCommand::Rescan(ScanScope {
        full: true,
        ..ScanScope::default()
    }));
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 2);
    handle.shutdown();
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn watching_notices_added_edited_and_deleted_photos() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    let trip = photos.join("trip");
    fs::create_dir_all(&trip).unwrap();
    write_bytes(&trip.join("a.jpg"), &make_jpeg(32, 24));
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let live = LibraryConfig {
        folders: folders(&[&photos], AutoScanSetting::Live),
        ..config(&paths, &[])
    };
    let (mut handle, events) = CoreHandle::start_library(live);
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 1);

    let mut wait_until = |what: &str, done: &dyn Fn(&CoreHandle) -> bool| {
        let start = Instant::now();
        while !done(&handle) {
            assert!(start.elapsed() < TIMEOUT, "{what}");
            let _ = events.recv_timeout(Duration::from_millis(50));
            handle.refresh();
        }
    };
    let added = photos.join("new/deep");
    fs::create_dir_all(&added).unwrap();
    write_bytes(&added.join("b.jpg"), &make_jpeg(40, 24));
    wait_until("a photo in a new folder appears", &|h| h.item_count() == 2);

    // Written in place, so the folder's own time stays the same.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(trip.join("a.jpg"))
        .unwrap();
    file.write_all(&make_jpeg(64, 24)).unwrap();
    drop(file);
    wait_until("an edited photo is read again", &|h| {
        h.query_items(0, 2).iter().any(|item| item.width == 64)
    });

    fs::remove_file(added.join("b.jpg")).unwrap();
    wait_until("a deleted photo disappears", &|h| h.item_count() == 1);
    handle.shutdown();
}

/// As if a drive was unplugged and plugged in again.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_folder_that_was_away_comes_back() {
    let tmp = TempDir::new().unwrap();
    let (photos, elsewhere) = (tmp.path().join("photos"), tmp.path().join("elsewhere"));
    fs::create_dir_all(photos.join("trip")).unwrap();
    write_bytes(&photos.join("trip/a.jpg"), &make_jpeg(32, 24));
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let live = LibraryConfig {
        folders: folders(&[&photos], AutoScanSetting::Live),
        ..config(&paths, &[])
    };
    let (mut handle, events) = CoreHandle::start_library(live);
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 1);
    let first = handle.query_items(0, 1)[0].id;
    let mut wait_until = |what: &str, done: &dyn Fn(&CoreHandle) -> bool| {
        let start = Instant::now();
        while !done(&handle) {
            assert!(start.elapsed() < TIMEOUT, "{what}");
            let _ = events.recv_timeout(Duration::from_millis(50));
            handle.refresh();
        }
    };

    // Windows does not rename a folder that is being watched.
    if fs::rename(&photos, &elsewhere).is_ok() {
        // It is still shown, but cannot be opened.
        wait_until("the photo is away", &|h| {
            h.item_count() == 1 && h.query_items(0, 1)[0].is_offline
        });
        write_bytes(&elsewhere.join("b.jpg"), &make_jpeg(40, 24));
        fs::rename(&elsewhere, &photos).unwrap();
        wait_until("both photos are there", &|h| h.item_count() == 2);
        wait_until("the first one is what it was before", &|h| {
            let items = h.query_items(0, 2);
            items
                .iter()
                .any(|item| item.id == first && !item.is_offline)
        });
        write_bytes(&photos.join("trip/c.jpg"), &make_jpeg(48, 24));
        wait_until("it is watched again", &|h| h.item_count() == 3);
    }
    handle.shutdown();
}

/// Photos in folders that cannot be read now are kept, and the others still change.
#[cfg(unix)]
#[test]
fn a_folder_without_permission_keeps_its_photos() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    let (locked, open) = (photos.join("locked"), photos.join("open"));
    for folder in [&locked, &open] {
        fs::create_dir_all(folder.join("deep")).unwrap();
        write_bytes(&folder.join("a.jpg"), &make_jpeg(32, 24));
        write_bytes(&folder.join("deep/b.jpg"), &make_jpeg(40, 24));
    }
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut handle, events) = CoreHandle::start_library(config(&paths, &[&photos]));
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 4);

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let is_locked = fs::read_dir(&locked).is_err();
    fs::remove_file(open.join("deep/b.jpg")).unwrap();
    handle.send(CoreCommand::Rescan(ScanScope {
        full: true,
        ..ScanScope::default()
    }));
    wait_for_scan(&mut handle, &events);
    // The administrator can read everything.
    assert_eq!(handle.item_count(), 3);

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if is_locked {
        fs::remove_file(locked.join("a.jpg")).unwrap();
        handle.send(CoreCommand::Rescan(ScanScope {
            full: true,
            ..ScanScope::default()
        }));
        wait_for_scan(&mut handle, &events);
        assert_eq!(handle.item_count(), 2);
    }
    handle.shutdown();
}

#[test]
fn folders_can_be_added_and_removed_while_the_library_is_open() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    for (folder, count) in [(&a, 3), (&b, 2)] {
        fs::create_dir_all(folder).unwrap();
        for n in 0..count {
            write_bytes(&folder.join(format!("{n}.jpg")), &make_jpeg(32, 24 + n));
        }
    }
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut handle, events) = CoreHandle::start_library(config(&paths, &[&a]));
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 3);

    handle.send(CoreCommand::Configure(folders(
        &[&a, &b],
        AutoScanSetting::Off,
    )));
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 5);

    handle.send(CoreCommand::Configure(folders(&[&b], AutoScanSetting::Off)));
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 2);
    assert!(
        handle
            .local_path(0)
            .is_some_and(|path| path.starts_with(&b))
    );
    handle.shutdown();
}

/// Applies an edit and shows its effect.
fn apply_edit(
    handle: &mut CoreHandle,
    events: &Receiver<CoreEvent>,
    edit: LibraryEdit,
) -> Result<EditOutcome, EditError> {
    handle.send(CoreCommand::Edit(edit));
    loop {
        if let CoreEvent::EditFinished(report) = events.recv_timeout(TIMEOUT).unwrap() {
            handle.refresh();
            return report.result;
        }
    }
}

#[test]
fn collections_share_one_timeline() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("照片");
    let trip = photos.join("旅行/第一天");
    fs::create_dir_all(&trip).unwrap();
    write_bytes(&photos.join("top.jpg"), &dated_jpeg("2020:01:01 10:00:00"));
    write_bytes(&trip.join("a.jpg"), &dated_jpeg("2021:01:01 10:00:00"));
    write_bytes(&trip.join("b.jpg"), &dated_jpeg("2021:01:01 11:00:00"));
    write_bytes(&trip.join("c.jpg"), &dated_jpeg("2021:01:02 11:00:00"));
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut handle, events) = CoreHandle::start_library(config(&paths, &[&photos]));
    wait_for_scan(&mut handle, &events);
    assert_eq!(names(&handle), ["c.jpg", "b.jpg", "a.jpg", "top.jpg"]);
    let ids = handle.query_item_ids(0, 4);

    // Folders, from the configured one down.
    let root = handle.root_folders().remove(0);
    assert_eq!((root.name.as_str(), root.count), ("照片", 4));
    let below = handle.subfolders(root.root, "");
    assert_eq!(below.len(), 1);
    assert_eq!((below[0].dir.as_str(), below[0].count), ("旅行", 3));
    assert_eq!(below[0].cover, Some(ids[0]));
    let deepest = handle.subfolders(root.root, "旅行").remove(0);
    assert_eq!(deepest.dir, "旅行/第一天");
    let tree: Vec<_> = handle.folder_tree();
    let tree: Vec<_> = tree.iter().map(|f| (f.dir.as_str(), f.count)).collect();
    assert_eq!(tree, [("", 4), ("旅行", 3), ("旅行/第一天", 3)]);
    let folder = |dir: &str| Collection::Folder {
        root: root.root,
        dir: dir.to_owned(),
    };
    assert!(handle.open(Collection::Folder {
        root: model::VolumeId(i64::MAX),
        dir: String::new(),
    }));
    assert_eq!(handle.item_count(), 0);
    assert!(handle.open(folder("")));
    assert_eq!(names(&handle), ["c.jpg", "b.jpg", "a.jpg", "top.jpg"]);
    assert!(handle.open(folder("旅行")));
    assert_eq!(names(&handle), ["c.jpg", "b.jpg", "a.jpg"]);
    assert!(!handle.open(folder("旅行/第二天")) || names(&handle).is_empty());
    assert!(handle.open(folder("旅行/第一天")));
    assert_eq!(names(&handle), ["c.jpg", "b.jpg", "a.jpg"]);
    let days: Vec<_> = handle
        .sections()
        .iter()
        .map(|s| (s.first_item_index, s.item_count))
        .collect();
    assert_eq!(days, [(0, 1), (1, 2)]);
    assert_eq!(handle.item_by_index(2).unwrap().section_index, 1);
    assert_eq!(handle.index_of(ids[2]), Some(2));
    assert_eq!(handle.index_of(ids[3]), None);
    assert!(handle.local_path(2).unwrap().ends_with("a.jpg"));

    // Favorites and albums.
    let favorite = LibraryEdit::SetFavorite {
        items: vec![ids[1], ids[3]],
        favorite: true,
    };
    assert_eq!(
        apply_edit(&mut handle, &events, favorite).unwrap().changed,
        2
    );
    assert_eq!(handle.favorites(), (2, Some(ids[1])));
    handle.open(Collection::Favorites);
    assert_eq!(names(&handle), ["b.jpg", "top.jpg"]);

    let create = |name: &str, items: &[model::FileId]| LibraryEdit::CreateAlbum {
        name: name.to_owned(),
        items: items.to_vec(),
    };
    assert_eq!(
        apply_edit(&mut handle, &events, create("  ", &[])),
        Err(EditError::InvalidName)
    );
    let album = apply_edit(&mut handle, &events, create("精选", &ids[..2]))
        .unwrap()
        .created_album
        .unwrap();
    assert_eq!(
        apply_edit(&mut handle, &events, create(" 精选 ", &[])),
        Err(EditError::NameTaken)
    );
    let add = LibraryEdit::AddToAlbum {
        album,
        items: vec![ids[1], ids[3]],
    };
    apply_edit(&mut handle, &events, add).unwrap();
    handle.open(Collection::Album(album));
    assert_eq!(names(&handle), ["c.jpg", "b.jpg", "top.jpg"]);
    let remove = LibraryEdit::RemoveFromAlbum {
        album,
        items: vec![ids[0]],
    };
    apply_edit(&mut handle, &events, remove).unwrap();
    assert_eq!(names(&handle), ["b.jpg", "top.jpg"]);
    let summary = handle.albums().remove(0);
    assert_eq!((summary.name.as_str(), summary.count), ("精选", 2));
    assert_eq!(summary.cover, Some(ids[1]));

    // A search result keeps the order of the timeline.
    handle.open(Collection::Items(
        [ids[3], ids[0], ids[3], model::FileId(i64::MAX)].into(),
    ));
    assert_eq!(names(&handle), ["c.jpg", "top.jpg"]);

    // Covers arrive whatever the timeline shows.
    handle.send(CoreCommand::CancelThumbnails { min_generation: 9 });
    handle.send(CoreCommand::LoadPictures {
        items: vec![ids[2]],
        px: 200,
        generation: COVER_GENERATION,
    });
    let CoreEvent::ThumbnailReady(cover) = events.recv_timeout(TIMEOUT).unwrap() else {
        panic!("expected a cover");
    };
    assert_eq!(
        (cover.item_id, cover.generation),
        (ids[2], COVER_GENERATION)
    );
    handle.shutdown();
}

#[test]
fn a_live_photo_is_one_photo_with_a_moving_part() {
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    fs::create_dir_all(&photos).unwrap();
    let photo = live_jpeg();
    write_bytes(&photos.join("IMG_1.JPG"), &photo);
    write_bytes(&photos.join("IMG_1.MOV"), &live_movie());
    // The movie of another photo, and one that is stored inside of its photo.
    write_bytes(&photos.join("IMG_2.JPG"), &make_jpeg(40, 30));
    let xmp = b"http://ns.adobe.com/xap/1.0/\0<x GCamera:MotionPhoto=\"1\"/>";
    let still = make_jpeg(44, 33);
    let mut motion = still[..2].to_vec();
    motion.extend([0xFF, 0xE1, 0, xmp.len() as u8 + 2]);
    motion.extend(xmp);
    motion.extend(&still[2..]);
    let movie_at = motion.len() as u64;
    motion.extend(live_movie());
    write_bytes(&photos.join("motion.jpg"), &motion);
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut handle, events) = CoreHandle::start_library(config(&paths, &[&photos]));
    wait_for_scan(&mut handle, &events);

    let mut shown = handle.query_items(0, usize::MAX);
    shown.sort_by(|a, b| a.filename.cmp(&b.filename));
    let kinds: Vec<_> = shown
        .iter()
        .map(|item| (item.filename.as_str(), item.kind))
        .collect();
    use model::MediaKind::{Image, LivePhoto, Video};
    assert_eq!(
        kinds,
        [
            ("IMG_1.JPG", LivePhoto),
            ("IMG_2.JPG", Image),
            ("motion.jpg", LivePhoto)
        ]
    );
    assert_eq!(
        handle.live_clip(shown[0].id),
        Some((photos.join("IMG_1.MOV"), None))
    );
    assert_eq!(handle.live_clip(shown[1].id), None);
    let len = live_movie().len() as u64;
    assert_eq!(
        handle.live_clip(shown[2].id),
        Some((
            photos.join("motion.jpg"),
            Some(model::ByteRange {
                offset: movie_at,
                len
            })
        ))
    );

    // Whoever deletes the photo deletes its movie. Here that happens elsewhere.
    let movies =
        crate::dedupe::DedupeService::live_movies(&paths.index_db_path(), &[shown[0].id]).unwrap();
    assert_eq!(movies[&shown[0].id].path, photos.join("IMG_1.MOV"));
    fs::remove_file(photos.join("IMG_1.JPG")).unwrap();
    handle.send(CoreCommand::Rescan(ScanScope {
        full: true,
        ..ScanScope::default()
    }));
    wait_for_scan(&mut handle, &events);
    let left = handle.query_items(0, usize::MAX);
    let movie = left.iter().find(|item| item.filename == "IMG_1.MOV");
    assert_eq!(movie.map(|item| item.kind), Some(Video), "not lost with it");
    write_bytes(&photos.join("IMG_1.JPG"), &photo);
    handle.send(CoreCommand::Rescan(ScanScope::default()));
    wait_for_scan(&mut handle, &events);
    assert_eq!(handle.item_count(), 3);
    handle.shutdown();
}
