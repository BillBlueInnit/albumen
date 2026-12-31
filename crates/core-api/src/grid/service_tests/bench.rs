//! Opt-in end-to-end benchmark with a disposable library.
#![forbid(unsafe_code)]

use super::*;

/// cargo test --locked --profile release-fast -p albumen-core-api bench_library_100k -- --ignored --nocapture
#[test]
#[ignore = "creates a temporary library with 100,000 small JPEG files"]
fn bench_library_100k() {
    use crate::search::{SearchFilter, SearchService};
    use crate::{EngineConfig, HeadlessEngine};

    const COUNT: usize = 100_000;
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let favorites = populate(&photos, 3650);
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
    for hash in favorites {
        library.set_favorite(hash, true, 1).unwrap();
    }
    let index = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
    let online = HashSet::from([root]);
    let configured = HashSet::from([photos.clone()]);
    let mut loads = [Duration::ZERO; 5];
    for sample in &mut loads {
        let start = Instant::now();
        let snapshot =
            Snapshot::load(&index, &library, &online, &configured, &Snapshot::default()).unwrap();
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
    let id = handle.albums()[0].id;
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
    open("album", Collection::Album(id), COUNT / 100);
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

fn populate(photos: &Path, full_from: u64) -> Vec<model::ContentHash> {
    use std::time::UNIX_EPOCH;
    let mut small = make_jpeg(8, 8);
    let mut full = make_jpeg(512, 384);
    // JPEG comment with a unique sequence number. Spread times over ten years.
    for jpeg in [&mut small, &mut full] {
        jpeg.splice(2..2, [0xff, 0xfe, 0, 6, 0, 0, 0, 0]);
    }
    let mut favorites = Vec::new();
    for dir in 0..100 {
        let folder = photos.join(format!("year{:02}/trip{dir:02}", dir / 10));
        fs::create_dir_all(&folder).unwrap();
        for n in 0..1000 {
            let id = dir * 1000 + n;
            let day = (id as u64 * 7919) % 3650;
            let jpeg = if day >= full_from {
                &mut full
            } else {
                &mut small
            };
            jpeg[6..10].copy_from_slice(&(id as u32).to_be_bytes());
            if id % 100 == 0 {
                favorites.push(albumen_scan::hash_bytes(jpeg));
            }
            let mut file = File::create(folder.join(format!("IMG_{id:05}.jpg"))).unwrap();
            file.write_all(jpeg).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1_400_000_000 + day * 86400))
                .unwrap();
        }
    }
    favorites
}

/// The newest 100 days have full-size grid JPEGs. The remaining files are tiny
/// so that this can run on a laptop. Keep the scan's allocator out of idle RSS.
#[test]
#[ignore = "scans 100,000 synthetic photos and times 40 pairs of 60-tile viewports"]
fn bench_scroll_100k() {
    const CHILD: &str = "ALBUMEN_BENCH_CACHED_CHILD";
    if std::env::var_os(CHILD).is_some() {
        cached_scroll(&std::env::current_dir().unwrap());
        return;
    }
    let tmp = TempDir::new().unwrap();
    let photos = tmp.path().join("photos");
    populate(&photos, 3550);
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let (mut handle, events) = CoreHandle::start_library(config(&paths, &[&photos]));
    let start = Instant::now();
    let mut generation = 0;
    let mut newest = Duration::ZERO;
    let mut queue = Duration::ZERO;
    let mut ready = 0;
    'scan: loop {
        for event in events.try_iter() {
            match event {
                CoreEvent::ScanFinished { incomplete: false } => break 'scan,
                CoreEvent::ScanFinished { .. } | CoreEvent::LibraryFailed => panic!("scan failed"),
                CoreEvent::ThumbnailReady(_) => ready += 1,
                _ => {}
            }
        }
        // visible is only acquired by publishers. Probe the two locks the UI uses.
        let now = Instant::now();
        let snapshot = handle.shared.newest();
        newest = newest.max(now.elapsed());
        drop(snapshot);
        let now = Instant::now();
        let guard = handle.shared.lock_queue();
        queue = queue.max(now.elapsed());
        drop(guard);
        handle.refresh();
        generation += 1;
        let first = (generation as usize * 8) % 2300;
        request_screen(&handle, first, generation);
        assert!(start.elapsed() < Duration::from_secs(600));
        thread::sleep(Duration::from_millis(8));
    }
    handle.refresh();
    assert_eq!(handle.item_count(), 100_000);
    eprintln!(
        "scan {:?}, {generation} frames, {ready} ready, max newest {newest:?} queue {queue:?}",
        start.elapsed()
    );
    rss("scan");
    handle.shutdown();
    assert!(
        std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(tmp.path())
            .env(CHILD, "1")
            .args(["bench_scroll_100k", "--ignored", "--nocapture"])
            .status()
            .unwrap()
            .success()
    );
}

fn request_screen(handle: &CoreHandle, first: usize, generation: u64) {
    handle.send(CoreCommand::RequestThumbnails {
        generation,
        tier: ThumbTier::Grid,
        target_px: 160,
        visible: handle.query_item_ids(first, 60),
        prefetch: Vec::new(),
    });
}

fn cached_scroll(dir: &Path) {
    let paths = EnginePaths::new(dir.join("data"), dir.join("cache"));
    assert!(paths.index_db_path().is_file());
    rss("empty");
    let start = Instant::now();
    let (mut handle, events) = CoreHandle::start_library(LibraryConfig {
        folders: folders(&[&dir.join("photos")], AutoScanSetting::Off),
        paths: paths.clone(),
    });
    assert!(!wait_for_scan(&mut handle, &events));
    assert_eq!(handle.item_count(), 100_000);
    eprintln!(
        "opened {:?}, row {} bytes, workers {}",
        start.elapsed(),
        size_of::<snapshot::Row>(),
        handle.workers.len() - 1
    );
    rss("loaded");
    // First requests are disjoint (cold in the app, OS cache not controlled).
    let mut samples = [[Duration::ZERO; 40]; 2];
    for i in 0..40 {
        for (pass, times) in samples.iter_mut().enumerate() {
            let generation = (2 * i + pass + 1) as u64;
            let mut expected: HashSet<_> = handle.query_item_ids(i * 60, 60).into_iter().collect();
            let start = Instant::now();
            request_screen(&handle, i * 60, generation);
            for _ in 0..60 {
                let CoreEvent::ThumbnailReady(tile) = events.recv_timeout(TIMEOUT).unwrap() else {
                    panic!("missing picture")
                };
                assert_eq!(tile.generation, generation);
                assert!(expected.remove(&tile.item_id));
                assert_eq!(tile.height, 160);
            }
            times[i] = start.elapsed();
        }
    }
    for (label, mut times) in ["first", "repeat"].into_iter().zip(samples) {
        times.sort_unstable();
        eprintln!("{label} p50 {:?} p95 {:?}", times[19], times[37]);
    }
    rss("scroll");
    thread::sleep(Duration::from_secs(5));
    rss("idle");
    handle.shutdown();
    rss("closed");
}

fn rss(label: &str) {
    #[cfg(target_os = "linux")]
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines().filter(|s| {
            s.starts_with("VmRSS:") || s.starts_with("VmHWM:") || s.starts_with("RssAnon:")
        }) {
            eprintln!("{label} {line}");
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = label;
}
