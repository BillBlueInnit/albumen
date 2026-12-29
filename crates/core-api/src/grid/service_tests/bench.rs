//! Opt-in end-to-end benchmark with a disposable library.
#![forbid(unsafe_code)]

use super::*;

/// cargo test --locked --profile release-fast -p albumen-core-api bench_library_100k -- --ignored --nocapture
#[test]
#[ignore = "creates a temporary library with 100,000 small JPEG files"]
fn bench_library_100k() {
    use crate::search::{SearchFilter, SearchService};
    use crate::{EngineConfig, HeadlessEngine};
    use std::time::UNIX_EPOCH;

    const COUNT: usize = 100_000;
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let mut jpeg = make_jpeg(8, 8);
    // JPEG comment with a unique sequence number. Spread times over ten years.
    jpeg.splice(2..2, [0xff, 0xfe, 0, 6, 0, 0, 0, 0]);
    let mut album = Vec::new();
    let mut favorites = Vec::new();
    for dir in 0..100 {
        let folder = photos.join(format!("year{:02}/trip{dir:02}", dir / 10));
        fs::create_dir_all(&folder).unwrap();
        for n in 0..1000 {
            let id = dir * 1000 + n;
            jpeg[6..10].copy_from_slice(&(id as u32).to_be_bytes());
            if id % 10 == 0 {
                album.push(albumen_scan::hash_bytes(&jpeg));
            }
            if id % 100 == 0 {
                favorites.push(albumen_scan::hash_bytes(&jpeg));
            }
            let mut file = File::create(folder.join(format!("IMG_{id:05}.jpg"))).unwrap();
            file.write_all(&jpeg).unwrap();
            let day = (id as u64 * 7919) % 3650;
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1_400_000_000 + day * 86400))
                .unwrap();
        }
    }
    let engine = HeadlessEngine::open(EngineConfig::new(paths.clone())).unwrap();
    let start = Instant::now();
    let first = engine.scan_and_index(&photos, false, false).unwrap();
    eprintln!("index only {:?}", start.elapsed());
    assert_eq!(first.files_upserted, COUNT);
    let root = first.volume_id;
    let start = Instant::now();
    let rescan = engine.scan_and_index(&photos, false, false).unwrap();
    eprintln!("unchanged {:?}", start.elapsed());
    assert_eq!(rescan.files_upserted, 0);
    let start = Instant::now();
    let built = engine.scan_and_index(&photos, false, true).unwrap();
    eprintln!(
        "build thumbnails {:?} ({})",
        start.elapsed(),
        built.thumbs_built
    );
    assert_eq!(built.thumbs_built, COUNT);
    engine.shutdown().unwrap();

    let mut library = LibraryDb::open(&paths.library_db_path(), &paths.backups_dir()).unwrap();
    let id = library.create_album("Trips", 1).unwrap();
    library.add_album_items(id, &album, 1).unwrap();
    for hash in favorites {
        library.set_favorite(hash, true, 1).unwrap();
    }
    let index = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
    let online = HashSet::from([root]);
    let configured = HashSet::from([photos.clone()]);
    let mut loads = [Duration::ZERO; 5];
    for sample in &mut loads {
        let start = Instant::now();
        let snapshot = Snapshot::load(&index, &library, &online, &configured).unwrap();
        *sample = start.elapsed();
        assert_eq!(snapshot.len(), COUNT);
    }
    loads.sort_unstable();
    eprintln!("Snapshot::load median {:?}", loads[2]);
    drop((index, library));
    let start = Instant::now();
    let (mut handle, events) = CoreHandle::start_library(LibraryConfig {
        folders: folders(&[&photos], AutoScanSetting::Off),
        paths: paths.clone(),
    });
    assert!(!wait_for_scan(&mut handle, &events));
    eprintln!("open cached library {:?}", start.elapsed());
    assert_eq!(handle.item_count(), COUNT);
    let mut open = |label: &str, collection: Collection, count: usize| {
        let mut times = [Duration::ZERO; 31];
        for time in &mut times {
            let next = collection.clone();
            let start = Instant::now();
            assert!(handle.open(next));
            *time = start.elapsed();
            assert_eq!(handle.item_count(), count);
            assert!(handle.open(Collection::All));
        }
        times.sort_unstable();
        eprintln!("open {label} p50 {:?} p95 {:?}", times[15], times[29]);
    };
    open(
        "root",
        Collection::Folder {
            root,
            dir: String::new(),
        },
        COUNT,
    );
    open(
        "folder",
        Collection::Folder {
            root,
            dir: "year03".into(),
        },
        COUNT / 10,
    );
    open("favorites", Collection::Favorites, COUNT / 100);
    open("album", Collection::Album(id), COUNT / 10);
    for (text, count) in [("trip35", 1000), ("IMG", COUNT)] {
        let filter = SearchFilter {
            text: Some(text.into()),
            ..Default::default()
        };
        let start = Instant::now();
        let ids = SearchService::search(&paths.index_db_path(), &filter).unwrap();
        eprintln!("search {text} {:?}", start.elapsed());
        assert_eq!(ids.len(), count);
        open(text, Collection::Items(ids.into()), count);
    }
    #[cfg(target_os = "linux")]
    {
        for line in fs::read_to_string("/proc/self/status").unwrap().lines() {
            if line.starts_with("VmRSS:") || line.starts_with("VmHWM:") {
                eprintln!("{line}");
            }
        }
        let ticks = || {
            fs::read_to_string("/proc/self/stat")
                .unwrap()
                .rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .skip(11)
                .take(2)
                .map(|v| v.parse::<u64>().unwrap())
                .sum::<u64>()
        };
        let start = ticks();
        std::thread::sleep(Duration::from_secs(2));
        eprintln!("idle CPU ticks in 2 s: {}", ticks() - start);
    }
    handle.shutdown();
}
