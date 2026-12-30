#![forbid(unsafe_code)]
use std::fs::{self, File};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use albumen_scan::SelfWriteSuppressor;
use tempfile::TempDir;

use super::*;
use crate::metadata_api::PlatformMetadataHooks;

fn jpeg() -> Vec<u8> {
    let mut bytes = Vec::new();
    let pixels = image_pixels();
    bytes.extend(albumen_thumb::encode_srgb_jpeg(16, 16, &pixels, 90).unwrap());
    bytes
}

fn image_pixels() -> Vec<u8> {
    (0..16 * 16u32)
        .flat_map(|n| [n as u8, 90, 200, 255])
        .collect()
}

fn item(path: &Path, format: ImageFormat) -> InfoItem {
    InfoItem {
        path: path.to_path_buf(),
        format,
        is_video: false,
        is_cloud_placeholder: false,
        content_hash: None,
    }
}

fn values(item: &InfoItem, library: &LibraryDb) -> [String; 3] {
    let hash = compute_local_content_hash(&item.path, false).unwrap();
    let snapshot = MetadataService::load_snapshot(
        &item.path,
        item.format,
        Some(hash),
        false,
        TagLocale::En,
        Some(library),
    )
    .unwrap();
    [AUTHOR, DESCRIPTION, KEYWORDS].map(|tag| {
        let field = snapshot.fields.iter().find(|field| field.tag_id == tag);
        field.unwrap().value.clone()
    })
}

#[test]
fn undo_survives_reopen_and_refuses_replacement() {
    let tmp = TempDir::new().unwrap();
    let open =
        || LibraryDb::open(&tmp.path().join("data/library.db"), &tmp.path().join("b")).unwrap();
    let path = tmp.path().join("photo.jpg");
    File::create(&path).unwrap().write_all(&jpeg()).unwrap();
    let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
    let stop = AtomicBool::new(false);
    let mut db = open();
    let mut writer = InfoWriter {
        library: &mut db,
        hooks: &hooks,
        now_ms: 1,
        stop: &stop,
    };
    let request = InfoEdit {
        author: "test".into(),
        ..InfoEdit::default()
    };
    let files = vec![
        item(&path, ImageFormat::Jpeg),
        item(&tmp.path().join("later.jpg"), ImageFormat::Jpeg),
    ];
    let outcome = writer.apply(files, &request, &mut |_| {
        stop.store(true, Ordering::Release)
    });
    assert_eq!(outcome.changed.len(), 1);
    assert_eq!(outcome.failed[0].1, InfoProblem::Stopped);
    drop(db);
    let mut db = open();
    let changes = previous_batch(&db).unwrap();
    assert_eq!(changes.len(), 1);
    let before = fs::read(&path).unwrap();
    File::create(&path)
        .unwrap()
        .write_all(b"replacement")
        .unwrap();
    stop.store(false, Ordering::Release);
    let mut writer = InfoWriter {
        library: &mut db,
        hooks: &hooks,
        now_ms: 2,
        stop: &stop,
    };
    let out = writer.undo(changes, &mut |_| {});
    assert_eq!(out.retry.len(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
    File::create(&path).unwrap().write_all(&before).unwrap();
    assert_eq!(writer.undo(out.retry, &mut |_| {}).changed.len(), 1);
    assert!(previous_batch(&db).unwrap().is_empty());
}

#[test]
fn many_photos_are_changed_and_put_back() {
    let tmp = TempDir::new().unwrap();
    let mut library =
        LibraryDb::open(&tmp.path().join("data/library.db"), &tmp.path().join("b")).unwrap();
    let long_ago = SystemTime::now() - Duration::from_secs(90 * 86_400);
    let mut items = Vec::new();
    for name in ["a.jpg", "b.jpg", "broken.jpg"] {
        let path = tmp.path().join(name);
        let bytes = if name == "broken.jpg" {
            vec![1; 40]
        } else {
            jpeg()
        };
        let mut file = File::create(&path).unwrap();
        file.write_all(&bytes).unwrap();
        file.set_modified(long_ago).unwrap();
        items.push(item(&path, ImageFormat::Jpeg));
    }
    items.push(item(&tmp.path().join("gone.jpg"), ImageFormat::Jpeg));
    items.push(InfoItem {
        is_video: true,
        ..item(&tmp.path().join("clip.mov"), ImageFormat::Unknown)
    });
    let stop = AtomicBool::new(false);
    let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
    let mut writer = InfoWriter {
        library: &mut library,
        hooks: &hooks,
        now_ms: 1,
        stop: &stop,
    };

    let first = InfoEdit {
        keywords: "sea".into(),
        ..InfoEdit::default()
    };
    assert_eq!(
        writer
            .apply(items[..1].to_vec(), &first, &mut |_| {})
            .changed
            .len(),
        1
    );

    let edit = InfoEdit {
        author: " 小明 ".into(),
        keywords: "summer，sea, 2026".into(),
        ..InfoEdit::default()
    };
    assert!(!edit.is_empty() && edit.invalid_field().is_none());
    let mut seen = 0;
    let outcome = writer.apply(items.clone(), &edit, &mut |done| seen = done);
    assert_eq!((outcome.changed.len(), seen), (2, 5));
    let problems: Vec<_> = outcome.failed.iter().map(|failure| failure.1).collect();
    assert_eq!(
        problems,
        [
            InfoProblem::Unsupported,
            InfoProblem::Missing,
            InfoProblem::Video
        ]
    );
    // Nothing else says when the photo was taken, so it stays where it is.
    let changed = fs::metadata(&items[1].path).unwrap().modified().unwrap();
    let later = changed.duration_since(long_ago).unwrap();
    assert!(!later.is_zero() && later < Duration::from_secs(3));
    let after = [&items[0], &items[1]].map(|item| values(item, writer.library));
    assert_eq!(after[0], ["小明", "", "sea, summer, 2026"]);
    assert_eq!(after[1], ["小明", "", "summer, sea, 2026"]);

    // Nothing is left to do, so no file is written.
    let before = fs::metadata(&items[0].path).unwrap().modified().unwrap();
    let again = writer.apply(items[..2].to_vec(), &edit, &mut |_| {});
    assert!(again.changed.is_empty() && again.failed.is_empty());
    assert_eq!(
        fs::metadata(&items[0].path).unwrap().modified().unwrap(),
        before
    );

    let receipts = previous_batch(writer.library).unwrap();
    assert_eq!(receipts.len(), 2);
    let sidecar = sidecar_path_for(&items[0].path);
    File::create(&sidecar)
        .unwrap()
        .write_all(b"changed")
        .unwrap();
    let blocked = writer.undo(vec![outcome.changed[0].clone()], &mut |_| {});
    assert_eq!(blocked.failed[0].1, InfoProblem::Conflict);
    assert_eq!(blocked.retry.len(), 1);
    assert_eq!(previous_batch(writer.library).unwrap().len(), 2);
    fs::remove_file(sidecar).unwrap();
    let undone = writer.undo(receipts, &mut |_| {});
    assert!(previous_batch(writer.library).unwrap().is_empty());
    assert_eq!((undone.changed.len(), undone.failed.len()), (2, 0));
    assert_eq!(values(&items[0], writer.library), ["", "", "sea"]);
    assert_eq!(values(&items[1], writer.library), ["", "", ""]);

    stop.store(true, Ordering::Release);
    let stopped = writer.apply(items, &edit, &mut |_| {});
    assert!(stopped.stopped && stopped.changed.is_empty());
}
