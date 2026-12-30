use std::collections::HashSet;

use super::*;

#[test]
fn civil_date_round_trip_handles_leap_year() {
    let dates = [
        (2026, 12, 27),
        (2024, 2, 29),
        (2024, 3, 1),
        (2020, 2, 29),
        (2000, 2, 29),
        (1970, 1, 1),
    ];
    for (y, m, d) in dates {
        let days = days_from_civil(i32::from(y), u32::from(m), u32::from(d));
        assert_eq!(civil_from_days(days), (y, m, d));
    }
}

#[test]
fn hundred_k_generation_is_deterministic_and_sums_exact() {
    let cfg = SyntheticConfig {
        worker_threads: 1,
        ..SyntheticConfig::default()
    };
    let (h1, _rx1) = CoreHandle::start_synthetic(cfg);
    let (h2, _rx2) = CoreHandle::start_synthetic(cfg);

    assert_eq!(h1.item_count(), 100_000);
    assert_eq!(h1.sections(), h2.sections());

    let sum: u64 = h1.sections().iter().map(|s| u64::from(s.item_count)).sum();
    assert_eq!(sum, 100_000);

    let mut expected_first = 0u32;
    for (idx, sec) in h1.sections().iter().enumerate() {
        assert_eq!(sec.section_index, idx as u32);
        assert_eq!(sec.first_item_index, expected_first);
        assert!(sec.item_count > 0);
        assert!((1..=12).contains(&sec.month));
        assert!((1..=31).contains(&sec.day));
        expected_first += sec.item_count;
    }
    assert_eq!(expected_first, 100_000);

    // Verify exact determinism across sampled pages and approximate distribution rates.
    assert_eq!(h1.query_items(0, 64), h2.query_items(0, 64));
    assert_eq!(h1.query_items(50_000, 64), h2.query_items(50_000, 64));
    assert_eq!(h1.query_items(99_950, 64), h2.query_items(99_950, 64));

    let all = h1.query_items(0, h1.item_count());
    let videos = all
        .iter()
        .filter(|i| i.kind == model::MediaKind::Video)
        .count();
    let live = all
        .iter()
        .filter(|i| i.kind == model::MediaKind::LivePhoto)
        .count();
    let favs = all.iter().filter(|i| i.is_favorite).count();
    let offline = all.iter().filter(|i| i.is_offline).count();
    let cloud = all.iter().filter(|i| i.is_cloud_placeholder).count();

    assert!((2_500..=3_500).contains(&videos), "videos={videos}");
    assert!((3_500..=4_500).contains(&live), "live={live}");
    assert!((4_500..=5_500).contains(&favs), "favs={favs}");
    assert!((1_600..=2_400).contains(&offline), "offline={offline}");
    assert!((700..=1_300).contains(&cloud), "cloud={cloud}");

    h1.shutdown();
    h2.shutdown();
}

#[test]
fn query_items_paging_bounds_and_file_id_uniqueness() {
    let cfg = SyntheticConfig {
        item_count: 100_000,
        worker_threads: 1,
        ..SyntheticConfig::default()
    };
    let (handle, _rx) = CoreHandle::start_synthetic(cfg);

    assert!(handle.query_items(100_000, 10).is_empty());
    assert!(handle.query_items(150_000, 10).is_empty());
    assert!(handle.query_items(0, 0).is_empty());
    assert!(handle.item_by_index(100_000).is_none());

    let tail = handle.query_items(99_995, 20);
    assert_eq!(tail.len(), 5);
    assert_eq!(Some(tail[0].clone()), handle.item_by_index(99_995));
    assert_eq!(Some(tail[4].clone()), handle.item_by_index(99_999));

    let mut seen = HashSet::with_capacity(handle.item_count());
    let mut cursor = 0usize;
    while cursor < handle.item_count() {
        let page = handle.query_items(cursor, 250);
        assert!(!page.is_empty());
        for item in page {
            assert!(seen.insert(item.id), "duplicate FileId {:?}", item.id);
            let sec = &handle.sections()[item.section_index as usize];
            assert_eq!(
                (item.year, item.month, item.day),
                (sec.year, sec.month, sec.day)
            );
        }
        cursor += 250;
    }
    assert_eq!(seen.len(), 100_000);

    handle.shutdown();
}

#[test]
fn empty_timeline_is_safe() {
    let cfg = SyntheticConfig {
        item_count: 0,
        days_span: 0,
        worker_threads: 0,
        ..SyntheticConfig::default()
    };
    let (handle, _rx) = CoreHandle::start_synthetic(cfg);
    assert_eq!(handle.item_count(), 0);
    assert!(handle.sections().is_empty());
    assert!(handle.query_items(0, 10).is_empty());
    assert!(handle.item_by_index(0).is_none());
    handle.shutdown();
}

#[test]
fn generation_bump_is_synchronous_and_drops_stale_work() {
    let cfg = SyntheticConfig {
        item_count: 100,
        simulated_decode_ms: 40,
        worker_threads: 2,
        ..SyntheticConfig::default()
    };
    let (handle, rx) = CoreHandle::start_synthetic(cfg);

    // Queue a large stale generation (gen 1).
    let stale_ids: Vec<model::FileId> = (0..20).map(model::FileId).collect();
    handle.send(CoreCommand::RequestThumbnails {
        generation: 1,
        tier: ThumbTier::Grid,
        target_px: 32,
        visible: stale_ids,
        prefetch: Vec::new(),
    });
    assert_eq!(handle.latest_generation(), 1);

    // Immediately supersede with gen 2 before workers finish gen 1.
    let fresh_ids = vec![model::FileId(50), model::FileId(51)];
    handle.send(CoreCommand::RequestThumbnails {
        generation: 2,
        tier: ThumbTier::Grid,
        target_px: 32,
        visible: fresh_ids.clone(),
        prefetch: Vec::new(),
    });
    // Synchronous advance on caller thread.
    assert_eq!(handle.latest_generation(), 2);

    // Send an already-stale gen 1 command; must drop immediately without lowering latest.
    handle.send(CoreCommand::RequestThumbnails {
        generation: 1,
        tier: ThumbTier::Grid,
        target_px: 32,
        visible: vec![model::FileId(99)],
        prefetch: Vec::new(),
    });
    assert_eq!(handle.latest_generation(), 2);

    let mut received_fresh = Vec::new();
    while received_fresh.len() < fresh_ids.len() {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(CoreEvent::ThumbnailReady(px)) => {
                assert_eq!(
                    px.generation, 2,
                    "received stale generation {}",
                    px.generation
                );
                received_fresh.push(px.item_id);
            }
            Ok(CoreEvent::ThumbnailFailed { .. }) => {}
            Ok(_) => {
                panic!("unexpected library event")
            }
            Err(err) => panic!("timed out waiting for fresh thumbnails: {err}"),
        }
    }
    received_fresh.sort();
    assert_eq!(received_fresh, fresh_ids);
    assert!(
        handle.stale_dropped_count() >= 19,
        "expected stale drops, got {}",
        handle.stale_dropped_count()
    );

    // CancelThumbnails advances min_generation synchronously.
    handle.send(CoreCommand::CancelThumbnails { min_generation: 5 });
    assert_eq!(handle.latest_generation(), 5);

    handle.shutdown();
}

#[test]
fn procedural_thumbnail_has_exact_size_and_is_non_solid() {
    let target_px = 64u16;
    let a = generate_synthetic_thumbnail(model::FileId(0), target_px, 7);
    let a_repeat = generate_synthetic_thumbnail(model::FileId(0), target_px, 7);
    let b = generate_synthetic_thumbnail(model::FileId(1), target_px, 7);

    let expected_len = usize::from(target_px) * usize::from(target_px) * 4;
    assert_eq!(a.width, u32::from(target_px));
    assert_eq!(a.height, u32::from(target_px));
    assert_eq!(a.generation, 7);
    assert_eq!(a.rgba8.len(), expected_len);
    assert_eq!(a.rgba8, a_repeat.rgba8);
    assert_ne!(a.rgba8, b.rgba8);

    let mut unique_rgb = HashSet::new();
    let (chunks, rem) = a.rgba8.as_chunks::<4>();
    assert!(rem.is_empty());
    for chunk in chunks {
        assert_eq!(chunk[3], 255);
        unique_rgb.insert((chunk[0], chunk[1], chunk[2]));
    }
    assert!(
        unique_rgb.len() > 20,
        "thumbnail should be non-solid, got {} unique colors",
        unique_rgb.len()
    );
}

#[test]
fn query_item_ids_matches_query_items_and_visible_lane_is_lifo() {
    let cfg = SyntheticConfig {
        item_count: 100,
        simulated_decode_ms: 0,
        worker_threads: 1,
        ..SyntheticConfig::default()
    };
    let (handle, rx) = CoreHandle::start_synthetic(cfg);
    let items = handle.query_items(10, 12);
    let ids = handle.query_item_ids(10, 12);
    assert_eq!(ids, items.iter().map(|i| i.id).collect::<Vec<_>>());
    assert!(handle.query_item_ids(100, 5).is_empty());
    assert!(handle.query_item_ids(0, 0).is_empty());

    // Deduplicated visible request with LIFO pop order returns [1, 2, 3] first-to-last.
    handle.send(CoreCommand::RequestThumbnails {
        generation: 1,
        tier: ThumbTier::Grid,
        target_px: 16,
        visible: vec![
            model::FileId(1),
            model::FileId(2),
            model::FileId(1),
            model::FileId(3),
        ],
        prefetch: vec![model::FileId(2)], // duplicate of visible; skipped
    });

    let mut received = Vec::new();
    while let Ok(CoreEvent::ThumbnailReady(px)) = rx.recv_timeout(Duration::from_millis(200)) {
        received.push(px.item_id);
        if received.len() == 3 {
            break;
        }
    }
    assert_eq!(
        received,
        vec![model::FileId(1), model::FileId(2), model::FileId(3)]
    );
    handle.shutdown();
}

/// While photos pass by, only the latest request is worked on, and previews come first.
#[test]
fn replaced_pictures_do_not_pile_up() {
    let (handle, events) = CoreHandle::start_synthetic(SyntheticConfig {
        item_count: 2_000,
        simulated_decode_ms: 4,
        worker_threads: 1,
        ..SyntheticConfig::default()
    });
    let ids = handle.query_item_ids(0, 2_000);
    let replace = |from: usize, count: usize, generation: u64| {
        handle.send(CoreCommand::ReplacePictures {
            items: ids[from..from + count].to_vec(),
            px: 32,
            generation,
        });
    };
    for step in 0..100 {
        replace(step * 10, 40, STRIP_GENERATION);
        replace(step * 10, 7, PREVIEW_GENERATION);
    }
    let mut arrived = Vec::new();
    while let Ok(event) = events.recv_timeout(Duration::from_millis(500)) {
        if let CoreEvent::ThumbnailReady(picture) = event {
            arrived.push((picture.generation, picture.item_id));
        }
    }
    // The last request is complete and in its order, the previews before the strip.
    let last: Vec<_> = ids[990..997]
        .iter()
        .map(|&id| (PREVIEW_GENERATION, id))
        .chain(ids[990..1030].iter().map(|&id| (STRIP_GENERATION, id)))
        .collect();
    assert!(arrived.ends_with(&last), "{} arrived", arrived.len());
    // Of the 4,700 pictures, few more were loaded than the last request asked for.
    assert!(arrived.len() < 150, "{} arrived", arrived.len());
    handle.shutdown();
}
