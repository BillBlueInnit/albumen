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

#[test]
fn undo_matches_windows_verbatim_prefix_receipts() {
    let tmp = TempDir::new().unwrap();
    let mut db =
        LibraryDb::open(&tmp.path().join("data/library.db"), &tmp.path().join("b")).unwrap();
    let expected = FileState {
        hash: [0u8; 32],
        image: [1u8; 32],
        sidecar: None,
        overrides: Vec::new(),
    };

    for (stored, lookup) in [
        (r"\\?\C:\Photos\shot.jpg", r"C:\Photos\shot.jpg"),
        (r"C:\Photos\shot2.jpg", r"\\?\C:\Photos\shot2.jpg"),
        (r"\\?\UNC\nas\share\shot3.jpg", r"\\nas\share\shot3.jpg"),
    ] {
        let receipt = InfoUndo {
            path: PathBuf::from(stored),
            edits: Vec::new(),
            expected: expected.clone(),
        };
        let row = serde_json::to_string(&receipt).unwrap();
        db.record_info_change(stored, &row, true).unwrap();
        let mut stored_keys = load_receipt_keys(&db);
        forget_matching_receipts(&db, &mut stored_keys, Path::new(lookup)).unwrap();
        assert!(
            previous_batch(&db).unwrap().is_empty(),
            "receipt {stored} was not cleared when undoing {lookup}"
        );
    }
    let volume = Path::new(r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\shot.jpg");
    assert_eq!(receipt_key(volume), volume);
}

#[cfg(unix)]
#[test]
fn undo_matches_symlink_and_real_paths() {
    struct FailOnSidecarReplace<'a> {
        inner: &'a dyn MetadataHooks,
        sidecar: PathBuf,
    }

    impl MetadataHooks for FailOnSidecarReplace<'_> {
        fn before_replace(&self, path: &Path) -> Result<(), MetadataError> {
            self.inner.before_replace(path)
        }
        fn replace_atomic(&self, path: &Path, staged: &Path) -> Result<(), MetadataError> {
            if path == self.sidecar {
                return Err(MetadataError::new(
                    MetadataErrorCode::HookFailed,
                    "simulate sidecar replace failure",
                ));
            }
            self.inner.replace_atomic(path, staged)
        }
    }

    let tmp = TempDir::new().unwrap();
    let real_dir = tmp.path().join("real");
    let link_dir = tmp.path().join("link");
    fs::create_dir(&real_dir).unwrap();
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let real_photo = fs::canonicalize(&real_dir).unwrap().join("photo.jpg");
    let link_photo = link_dir.join("photo.jpg");
    File::create(&real_photo)
        .unwrap()
        .write_all(&jpeg())
        .unwrap();

    let mut db =
        LibraryDb::open(&tmp.path().join("data/library.db"), &tmp.path().join("b")).unwrap();
    let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
    let stop = AtomicBool::new(false);
    let edit = InfoEdit {
        author: "alice".into(),
        ..InfoEdit::default()
    };

    // Case 1: applied via symlink path, undone via real path.
    let mut writer = InfoWriter {
        library: &mut db,
        hooks: &hooks,
        now_ms: 1,
        stop: &stop,
    };
    let out = writer.apply(
        vec![item(&link_photo, ImageFormat::Jpeg)],
        &edit,
        &mut |_| {},
    );
    assert_eq!(out.changed.len(), 1);
    let mut undo_via_real = out.changed[0].clone();
    undo_via_real.path = real_photo.clone();
    let undone = writer.undo(vec![undo_via_real], &mut |_| {});
    assert!(undone.failed.is_empty());
    assert!(
        previous_batch(writer.library).unwrap().is_empty(),
        "symlink receipt remained after undoing via real path"
    );

    // Case 2: applied via real path, undone via symlink path.
    let out = writer.apply(
        vec![item(&real_photo, ImageFormat::Jpeg)],
        &edit,
        &mut |_| {},
    );
    assert_eq!(out.changed.len(), 1);
    let mut undo_via_link = out.changed[0].clone();
    undo_via_link.path = link_photo.clone();
    let undone = writer.undo(vec![undo_via_link], &mut |_| {});
    assert!(undone.failed.is_empty());
    assert!(
        previous_batch(writer.library).unwrap().is_empty(),
        "real receipt remained after undoing via symlink path"
    );

    // Case 3: partial undo via real path replaces symlink receipt instead of duplicating it.
    let sidecar = sidecar_path_for(&real_photo);
    File::create(&sidecar)
        .unwrap()
        .write_all(
            br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"/></x:xmpmeta>"#,
        )
        .unwrap();
    let out = writer.apply(
        vec![item(&link_photo, ImageFormat::Jpeg)],
        &edit,
        &mut |_| {},
    );
    assert_eq!(out.changed.len(), 1);
    let mut undo_partial = out.changed[0].clone();
    undo_partial.path = real_photo.clone();
    let partial_hooks = FailOnSidecarReplace {
        inner: &hooks,
        sidecar,
    };
    let mut writer = InfoWriter {
        library: &mut db,
        hooks: &partial_hooks,
        now_ms: 2,
        stop: &stop,
    };
    let undone = writer.undo(vec![undo_partial], &mut |_| {});
    assert_eq!(undone.failed[0].1, InfoProblem::Partial);
    let remaining = previous_batch(writer.library).unwrap();
    assert_eq!(
        remaining.len(),
        1,
        "partial undo duplicated receipt across symlink and real paths"
    );
    assert_eq!(remaining[0].path, real_photo);
}
