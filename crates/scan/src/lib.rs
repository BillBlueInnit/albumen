//! File discovery (ADR 0006, ADR 0007).
//!
//! Tier 0 (all platforms, all file systems, no elevation):
//! * parallel directory walk (on Windows `FindFirstFileExW` with
//!   `FIND_FIRST_EX_LARGE_FETCH` + `FindExInfoBasic`);
//! * incremental rescans prune directories whose mtime is unchanged while
//!   still descending subdirectories;
//! * cloud placeholders (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`,
//!   `RECALL_ON_OPEN`, `OFFLINE`) are never opened, hashed, or decoded;
//! * roots are tracked by volume identity so unplugged drives become offline
//!   instead of deleted.
#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use thiserror::Error;

mod cloud;
mod hash;
#[cfg(any(target_os = "macos", test))]
mod poll;
mod rules;
mod suppress;
mod volume;
mod walk;
mod watch;

pub use cloud::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    cloud_guard_item, is_cloud_placeholder_attrs,
};
pub use hash::{
    FULL_HASH_THRESHOLD, SAMPLE_CHUNK_BYTES, compute_content_hash, compute_content_hash_with_buf,
    hash_bytes, open_local, read_local_file,
};
pub use rules::{NO_MEDIA, RuledReader, ScanRules};
pub use suppress::SelfWriteSuppressor;
pub use volume::{
    ResolvedRoot, VolumeTracker, mark_volume_items_offline, resolve_path_lexical,
    resolve_user_root, strip_verbatim_prefix,
};
#[cfg(not(windows))]
pub use walk::is_dot_name;
pub use walk::{
    DirDeletionSet, DirReader, PlatformDirReader, RawDirEntry, ScanBatch, ScanOptions, ScanStats,
    scan_root, scan_root_default, scan_root_with_stop,
};
pub use watch::{DirectoryWatcher, DirtyNotification};

/// Error returned by scanning and hashing operations.
#[derive(Debug, Error)]
pub enum ScanError {
    /// Holds a redacted path tag (BLAKE3 prefix + optional ASCII extension) so
    /// raw user directories and filenames are never exposed (ADR 0020).
    #[error("refusing to open cloud placeholder file ({0})")]
    CloudPlaceholderBlocked(String),
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
}

pub(crate) fn redact_path_tag(path: &Path) -> String {
    let digest = blake3::hash(path.as_os_str().as_encoded_bytes());
    let mut hex = String::with_capacity(16);
    for &byte in &digest.as_bytes()[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    if let Some(ext) = path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        format!("blake3:{hex}, ext=.{}", ext.to_ascii_lowercase())
    } else {
        format!("blake3:{hex}")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::Path;
    use std::sync::Mutex;

    use albumen_model::{FileStatus, ImageFormat, VolumeId};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn cloud_placeholder_attrs_and_never_opened() {
        assert!(!is_cloud_placeholder_attrs(0));
        assert!(is_cloud_placeholder_attrs(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        assert!(is_cloud_placeholder_attrs(FILE_ATTRIBUTE_RECALL_ON_OPEN));
        assert!(is_cloud_placeholder_attrs(FILE_ATTRIBUTE_OFFLINE));
        // PINNED/UNPINNED alone do not indicate dehydrated data.
        assert!(!is_cloud_placeholder_attrs(0x0008_0000 | 0x0010_0000));

        // Nonexistent path proves compute_content_hash never attempts File::open,
        // and Display/Debug output must not leak raw user path segments (ADR 0020).
        let missing = Path::new(r"Z:\secret-folder\private-vacation.heic");
        let err = compute_content_hash(missing, 1024, true).unwrap_err();
        assert!(matches!(err, ScanError::CloudPlaceholderBlocked(_)));
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(
            !display.contains("secret-folder"),
            "display leaked dir: {display}"
        );
        assert!(
            !display.contains("private-vacation"),
            "display leaked filename: {display}"
        );
        assert!(!display.contains("Z:"), "display leaked drive: {display}");
        assert!(
            display.contains("blake3:"),
            "display missing hash prefix: {display}"
        );
        assert!(display.contains(".heic"), "display missing ext: {display}");
        assert!(
            !debug.contains("secret-folder"),
            "debug leaked dir: {debug}"
        );
        assert!(
            !debug.contains("private-vacation"),
            "debug leaked filename: {debug}"
        );

        // Non-alphanumeric or oversized extensions are omitted from redacted tag.
        let weird = Path::new(r"C:\private\photo.secret with spaces");
        let weird_err = compute_content_hash(weird, 10, true).unwrap_err();
        let weird_display = weird_err.to_string();
        assert!(!weird_display.contains("secret"));
        assert!(!weird_display.contains("ext="));

        let item = cloud_guard_item(
            VolumeId(1),
            "OneDrive/cloud.heic".to_owned(),
            4096,
            1_700_000_000_000_000_000,
            ImageFormat::Heif,
        );
        assert!(item.entry.is_cloud_placeholder);
        assert_eq!(item.entry.status, FileStatus::CloudPlaceholder);
        assert_eq!(item.entry.content_hash, None);
    }

    #[test]
    fn two_level_content_hash_small_and_large_files() {
        use std::io::{Cursor, Seek, SeekFrom};

        let tmp = TempDir::new().unwrap();

        let small_path = tmp.path().join("small.jpg");
        {
            let mut f = File::create(&small_path).unwrap();
            f.write_all(b"albumen-small-payload").unwrap();
        }
        let h1 = compute_content_hash(&small_path, 21, false).unwrap();
        let mut scratch = vec![0u8; SAMPLE_CHUNK_BYTES];
        let scratch_arr: &mut [u8; SAMPLE_CHUNK_BYTES] = scratch.as_mut_slice().try_into().unwrap();
        let h2 = compute_content_hash_with_buf(&small_path, 21, false, scratch_arr).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.0, *blake3::hash(b"albumen-small-payload").as_bytes());

        // Exact 16 MiB boundary uses FULL hashing: mutating an interior byte
        // outside head/mid/tail windows MUST change the hash.
        let exact_path = tmp.path().join("exact_16mib.bin");
        {
            let f = File::create(&exact_path).unwrap();
            f.set_len(FULL_HASH_THRESHOLD).unwrap();
        }
        let exact_before = compute_content_hash(&exact_path, FULL_HASH_THRESHOLD, false).unwrap();
        // Passing a stale caller hint > FULL_HASH_THRESHOLD still full-hashes based on actual len.
        let exact_stale_hint =
            compute_content_hash(&exact_path, FULL_HASH_THRESHOLD + 4096, false).unwrap();
        assert_eq!(exact_before, exact_stale_hint);
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&exact_path)
                .unwrap();
            f.seek(SeekFrom::Start(2 * 1024 * 1024)).unwrap();
            f.write_all(&[0xAB]).unwrap();
        }
        let exact_after = compute_content_hash(&exact_path, FULL_HASH_THRESHOLD, false).unwrap();
        assert_ne!(exact_before, exact_after);

        // Exact 16 MiB + 1 boundary uses SAMPLED hashing (head/mid/tail + actual len).
        let large_size = FULL_HASH_THRESHOLD + 1;
        let large_path = tmp.path().join("large_16mib_plus_1.mov");
        {
            let f = File::create(&large_path).unwrap();
            f.set_len(large_size).unwrap();
        }
        let ha = compute_content_hash(&large_path, large_size, false).unwrap();
        // Passing a stale caller hint <= FULL_HASH_THRESHOLD still samples based on actual len.
        let hb = compute_content_hash(&large_path, 128, false).unwrap();
        assert_eq!(ha, hb);

        // Mutating an interior byte outside head/mid/tail sample windows leaves sampled hash equal.
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&large_path)
                .unwrap();
            f.seek(SeekFrom::Start(2 * 1024 * 1024)).unwrap();
            f.write_all(&[0xCD]).unwrap();
        }
        let after_interior = compute_content_hash(&large_path, large_size, false).unwrap();
        assert_eq!(ha, after_interior);

        // Mutating head byte changes sampled hash.
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&large_path)
                .unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&[0x01]).unwrap();
        }
        let after_head = compute_content_hash(&large_path, large_size, false).unwrap();
        assert_ne!(after_interior, after_head);

        // Mutating middle window byte changes sampled hash.
        let mid_offset = (large_size / 2).saturating_sub((SAMPLE_CHUNK_BYTES as u64) / 2);
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&large_path)
                .unwrap();
            f.seek(SeekFrom::Start(mid_offset + 19)).unwrap();
            f.write_all(&[0x02]).unwrap();
        }
        let after_mid = compute_content_hash(&large_path, large_size, false).unwrap();
        assert_ne!(after_head, after_mid);

        // Mutating tail window byte changes sampled hash.
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&large_path)
                .unwrap();
            f.seek(SeekFrom::Start(large_size - 1)).unwrap();
            f.write_all(&[0x03]).unwrap();
        }
        let after_tail = compute_content_hash(&large_path, large_size, false).unwrap();
        assert_ne!(after_mid, after_tail);

        // Resizing the file on disk changes the sampled hash deterministically,
        // whereas passing a stale caller hint without resizing does NOT.
        let stale_resize = compute_content_hash(&large_path, large_size + 1, false).unwrap();
        assert_eq!(after_tail, stale_resize);
        {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(&large_path)
                .unwrap();
            f.set_len(large_size + 1).unwrap();
        }
        let resized = compute_content_hash(&large_path, large_size, false).unwrap();
        assert_ne!(after_tail, resized);

        // Short read while sampling fails cleanly with UnexpectedEof.
        let mut short_cursor = Cursor::new(vec![0u8; 1024]);
        let short_err =
            hash::hash_sampled_reader(&mut short_cursor, large_size, scratch_arr).unwrap_err();
        match short_err {
            ScanError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof),
            other => panic!("expected UnexpectedEof, got {other:?}"),
        }
    }

    #[test]
    fn walk_prunes_unchanged_dir_but_descends_to_modified_child() {
        let tmp = TempDir::new().unwrap();
        let child = tmp.path().join("2026");
        fs::create_dir_all(&child).unwrap();
        let mut root_img = File::create(tmp.path().join("root.jpg")).unwrap();
        root_img.write_all(b"root-bytes").unwrap();
        drop(root_img);
        let mut child_img = File::create(child.join("child.png")).unwrap();
        child_img.write_all(b"child-bytes").unwrap();
        drop(child_img);

        let vol = VolumeId(3);
        let first = scan_root_default(tmp.path(), vol, &HashMap::new(), &ScanOptions::default());
        assert_eq!(first.stats.dirs_visited, 2);
        assert_eq!(first.stats.dirs_pruned, 0);
        assert_eq!(first.upserts.len(), 2);
        assert!(first.upserts.iter().all(|u| u.entry.content_hash.is_some()));

        // Cache ONLY root dir's exact mtime; simulate child dir having changed mtime.
        let mut cached: HashMap<String, i64> = first.dir_updates.into_iter().collect();
        cached.insert("2026".to_owned(), 123_456);

        let second = scan_root_default(tmp.path(), vol, &cached, &ScanOptions::default());
        assert_eq!(second.stats.dirs_visited, 2);
        assert_eq!(second.stats.dirs_pruned, 1);
        assert_eq!(second.upserts.len(), 1);
        assert_eq!(second.upserts[0].rel_path, "2026/child.png");
        assert_eq!(second.deleted_in_dir.len(), 1);
        assert_eq!(second.deleted_in_dir[0].rel_dir, "2026");
    }

    struct FakeReader {
        entries: HashMap<String, Result<Vec<RawDirEntry>, std::io::ErrorKind>>,
        mtimes: Mutex<HashMap<String, i64>>,
    }

    impl DirReader for FakeReader {
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<RawDirEntry>> {
            let key = path.to_string_lossy().into_owned();
            match self.entries.get(&key) {
                Some(Ok(list)) => Ok(list.clone()),
                Some(Err(kind)) => Err(std::io::Error::new(*kind, "injected error")),
                None => Ok(Vec::new()),
            }
        }

        fn dir_mtime_ns(&self, path: &Path) -> Option<i64> {
            let key = path.to_string_lossy().into_owned();
            self.mtimes.lock().ok()?.get(&key).copied()
        }
    }

    #[test]
    fn walk_skips_symlinks_cloud_open_and_error_dir_deletions() {
        let root = Path::new("V:/photos");
        let broken = root.join("broken").to_string_lossy().into_owned();
        let mut entries = HashMap::new();
        entries.insert(
            root.to_string_lossy().into_owned(),
            Ok(vec![
                RawDirEntry {
                    name: OsString::from("cloud_pic.heic"),
                    is_dir: false,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: true,
                    is_hidden: false,
                    file_size: 9999,
                    mtime_ns: 1_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("notes.txt"),
                    is_dir: false,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 10,
                    mtime_ns: 1_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("loop_link"),
                    is_dir: true,
                    is_symlink_or_junction: true,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 0,
                },
                RawDirEntry {
                    name: OsString::from("broken"),
                    is_dir: true,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 0,
                },
            ]),
        );
        entries.insert(broken, Err(std::io::ErrorKind::PermissionDenied));

        let reader = FakeReader {
            entries,
            mtimes: Mutex::new(HashMap::new()),
        };
        let batch = scan_root(
            root,
            VolumeId(9),
            &HashMap::new(),
            &ScanOptions::default(),
            &reader,
        );

        assert_eq!(batch.stats.cloud_placeholders, 1);
        assert_eq!(batch.stats.symlinks_skipped, 1);
        assert_eq!(batch.stats.unsupported_skipped, 1);
        assert_eq!(batch.stats.dirs_errored, 1);
        assert_eq!(batch.upserts.len(), 1);
        assert!(batch.upserts[0].entry.is_cloud_placeholder);
        assert_eq!(batch.upserts[0].entry.content_hash, None);
        // Only root dir succeeded cleanly; broken dir emitted NO deletion set and NO present_subdirs entry.
        assert_eq!(batch.deleted_in_dir.len(), 1);
        assert_eq!(batch.deleted_in_dir[0].rel_dir, "");
        assert_eq!(
            batch.present_subdirs,
            vec![(String::new(), vec!["broken".to_owned()])]
        );
    }

    #[test]
    fn walk_skips_file_symlinks_and_cloud_dirs_without_opening_or_descending() {
        let root = Path::new("V:/photos");
        let cloud_dir = root.join("onedrive_offline");
        let clean_empty = root.join("2025");
        let broken_dir = root.join("broken");
        let mut entries = HashMap::new();
        entries.insert(
            root.to_string_lossy().into_owned(),
            Ok(vec![
                RawDirEntry {
                    name: OsString::from("link.jpg"),
                    is_dir: false,
                    is_symlink_or_junction: true,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 4096,
                    mtime_ns: 1_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("onedrive_offline"),
                    is_dir: true,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: true,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 2_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("loop_link"),
                    is_dir: true,
                    is_symlink_or_junction: true,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 3_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("2025"),
                    is_dir: true,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 4_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("broken"),
                    is_dir: true,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 0,
                },
                // Invalid traversal/separator names must be ignored.
                RawDirEntry {
                    name: OsString::from(".."),
                    is_dir: true,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 0,
                    mtime_ns: 5_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("a/b.jpg"),
                    is_dir: false,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 100,
                    mtime_ns: 5_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from(r"a\b.jpg"),
                    is_dir: false,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 100,
                    mtime_ns: 5_000_000_000,
                },
                RawDirEntry {
                    name: OsString::from("missing_file.jpg"),
                    is_dir: false,
                    is_symlink_or_junction: false,
                    is_cloud_placeholder: false,
                    is_hidden: false,
                    file_size: 100,
                    mtime_ns: -1,
                },
            ]),
        );
        // If cloud_dir were ever read, it would trigger PermissionDenied and dirs_errored.
        entries.insert(
            cloud_dir.to_string_lossy().into_owned(),
            Err(std::io::ErrorKind::PermissionDenied),
        );
        entries.insert(clean_empty.to_string_lossy().into_owned(), Ok(Vec::new()));
        entries.insert(
            broken_dir.to_string_lossy().into_owned(),
            Err(std::io::ErrorKind::PermissionDenied),
        );

        struct TrackingReader {
            inner: FakeReader,
            read_calls: Mutex<Vec<String>>,
            mtime_calls: Mutex<Vec<String>>,
        }

        impl DirReader for TrackingReader {
            fn read_dir(&self, path: &Path) -> std::io::Result<Vec<RawDirEntry>> {
                self.read_calls
                    .lock()
                    .unwrap()
                    .push(path.to_string_lossy().into_owned());
                self.inner.read_dir(path)
            }

            fn dir_mtime_ns(&self, path: &Path) -> Option<i64> {
                self.mtime_calls
                    .lock()
                    .unwrap()
                    .push(path.to_string_lossy().into_owned());
                self.inner.dir_mtime_ns(path)
            }
        }

        let mut mtimes = HashMap::new();
        mtimes.insert(root.to_string_lossy().into_owned(), 999);
        let reader = TrackingReader {
            inner: FakeReader {
                entries,
                mtimes: Mutex::new(mtimes),
            },
            read_calls: Mutex::new(Vec::new()),
            mtime_calls: Mutex::new(Vec::new()),
        };

        let batch = scan_root(
            root,
            VolumeId(4),
            &HashMap::new(),
            &ScanOptions::default(),
            &reader,
        );

        // File symlink AND dir symlink skipped without opening/hashing or descending.
        assert_eq!(batch.stats.symlinks_skipped, 2);
        // Cloud dir skipped without descending (and never read or statted).
        assert_eq!(batch.stats.cloud_placeholders, 1);
        {
            let read_calls = reader.read_calls.lock().unwrap();
            assert!(!read_calls.contains(&cloud_dir.to_string_lossy().into_owned()));
            // Only root (no parent) and broken (mtime_ns == 0) called dir_mtime_ns;
            // clean_empty ("2025") reused known_mtime_ns from root's RawDirEntry.
            let mtime_calls = reader.mtime_calls.lock().unwrap();
            assert!(mtime_calls.contains(&root.to_string_lossy().into_owned()));
            assert!(mtime_calls.contains(&broken_dir.to_string_lossy().into_owned()));
            assert!(!mtime_calls.contains(&clean_empty.to_string_lossy().into_owned()));
            assert!(!mtime_calls.contains(&cloud_dir.to_string_lossy().into_owned()));
        }

        // missing_file.jpg hash failure is counted instead of silently dropped,
        // and pre-1970 mtime_ns = -1 floors via div_euclid to -1 ms (not 0).
        assert_eq!(batch.stats.hash_errors, 1);
        assert_eq!(batch.upserts.len(), 1);
        assert_eq!(batch.upserts[0].rel_path, "missing_file.jpg");
        assert_eq!(batch.upserts[0].entry.content_hash, None);
        assert_eq!(batch.upserts[0].entry.time.utc_sort_ms, -1);
        assert_eq!(batch.upserts[0].entry.time.local_wall_ms, -1);

        // Errored dir ("broken") emits no present_subdirs entry; root keeps
        // cloud_dir in present_subdirs to protect descendants from false deletion,
        // excludes loop_link and "..", and clean empty "2025" emits empty vec.
        assert_eq!(batch.stats.dirs_errored, 1);
        let subdir_map: HashMap<String, Vec<String>> = batch.present_subdirs.into_iter().collect();
        assert_eq!(subdir_map.len(), 2);
        assert_eq!(
            subdir_map.get("").unwrap(),
            &vec![
                "onedrive_offline".to_owned(),
                "2025".to_owned(),
                "broken".to_owned(),
            ]
        );
        assert_eq!(subdir_map.get("2025").unwrap(), &Vec::<String>::new());
        assert!(!subdir_map.contains_key("broken"));
        assert!(!subdir_map.contains_key("onedrive_offline"));

        // Pruned clean dir still reports present_subdirs while omitting DirDeletionSet.
        let mut cached = HashMap::new();
        cached.insert(String::new(), 999);
        cached.insert("2025".to_owned(), 4_000_000_000);
        let pruned_batch = scan_root(root, VolumeId(4), &cached, &ScanOptions::default(), &reader);
        assert_eq!(pruned_batch.stats.dirs_pruned, 2);
        assert!(pruned_batch.deleted_in_dir.is_empty());
        let pruned_map: HashMap<String, Vec<String>> =
            pruned_batch.present_subdirs.into_iter().collect();
        assert_eq!(
            pruned_map.get("").unwrap(),
            &vec![
                "onedrive_offline".to_owned(),
                "2025".to_owned(),
                "broken".to_owned(),
            ]
        );
        assert_eq!(pruned_map.get("2025").unwrap(), &Vec::<String>::new());
    }

    #[test]
    fn join_rel_rejects_traversal_and_separators() {
        assert_eq!(walk::join_rel("", "img.jpg"), Some("img.jpg".to_owned()));
        assert_eq!(
            walk::join_rel("2026", "img.jpg"),
            Some("2026/img.jpg".to_owned())
        );
        for bad in [
            "", ".", "..", "a/b", r"a\b", "a\0b", "../x", "/abs", r"\abs",
        ] {
            assert_eq!(walk::join_rel("", bad), None, "expected reject for {bad:?}");
            assert_eq!(
                walk::join_rel("2026", bad),
                None,
                "expected reject for {bad:?}"
            );
        }
    }

    #[test]
    fn video_extensions_survive_placeholder_and_local_scans() {
        let dir = TempDir::new().unwrap();
        for name in ["a.MP4", "b.Mov", "c.m4v", "d.mp4.txt"] {
            File::create_new(dir.path().join(name))
                .unwrap()
                .write_all(b"fixture")
                .unwrap();
        }
        let batch = scan_root_default(
            dir.path(),
            VolumeId(1),
            &HashMap::new(),
            &ScanOptions::default(),
        );
        assert_eq!(batch.upserts.len(), 3);
        assert!(
            batch
                .upserts
                .iter()
                .all(|r| r.entry.kind == albumen_model::MediaKind::Video)
        );
        let cloud = cloud_guard_item(VolumeId(1), "clip.MOV".into(), 40, 1, ImageFormat::Unknown);
        assert_eq!(cloud.entry.kind, albumen_model::MediaKind::Video);
        assert!(cloud.entry.content_hash.is_none());
        assert!(cloud.entry.is_cloud_placeholder);
    }

    #[test]
    fn cloud_guard_item_floors_pre_1970_mtime() {
        let neg = cloud_guard_item(VolumeId(1), "old.jpg".to_owned(), 10, -1, ImageFormat::Jpeg);
        assert_eq!(neg.entry.time.utc_sort_ms, -1);
        assert_eq!(neg.entry.time.local_wall_ms, -1);

        let neg2 = cloud_guard_item(
            VolumeId(1),
            "old2.jpg".to_owned(),
            10,
            -1_000_001,
            ImageFormat::Jpeg,
        );
        assert_eq!(neg2.entry.time.utc_sort_ms, -2);
        assert_eq!(neg2.entry.time.local_wall_ms, -2);

        let exact = cloud_guard_item(
            VolumeId(1),
            "old3.jpg".to_owned(),
            10,
            -1_000_000,
            ImageFormat::Jpeg,
        );
        assert_eq!(exact.entry.time.utc_sort_ms, -1);
    }

    #[test]
    fn offline_volume_preserves_items_and_blocks_deletions() {
        let mut tracker = VolumeTracker::new();
        let vol_a = VolumeId(1);
        let vol_b = VolumeId(2);
        tracker.register_volume("guid-a".to_owned(), vol_a);
        tracker.register_volume("guid-b".to_owned(), vol_b);
        tracker.mark_online(vol_a);
        tracker.mark_offline(vol_b);

        assert!(tracker.should_delete_missing(vol_a));
        assert!(!tracker.should_delete_missing(vol_b));
        assert_eq!(tracker.offline_volumes(), vec![vol_b]);

        let mut items = vec![
            cloud_guard_item(vol_a, "a.jpg".to_owned(), 1, 1000, ImageFormat::Jpeg),
            cloud_guard_item(vol_b, "b.heic".to_owned(), 2, 2000, ImageFormat::Heif),
        ];
        mark_volume_items_offline(&mut items, vol_b);
        assert_eq!(items[0].entry.status, FileStatus::CloudPlaceholder);
        assert_eq!(items[1].entry.status, FileStatus::Offline);
        assert!(items[1].entry.is_cloud_placeholder);
    }

    #[cfg(unix)]
    #[test]
    fn platform_dir_reader_does_not_follow_symlinks_or_drop_broken_links() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        File::create(tmp.path().join("real.jpg")).unwrap();
        File::create(outside.path().join("ext.jpg")).unwrap();
        symlink(
            outside.path().join("ext.jpg"),
            tmp.path().join("ext_link.jpg"),
        )
        .unwrap();
        symlink(
            tmp.path().join("missing.jpg"),
            tmp.path().join("broken.jpg"),
        )
        .unwrap();
        symlink(tmp.path(), tmp.path().join("loop_dir")).unwrap();

        let entries = PlatformDirReader.read_dir(tmp.path()).unwrap();
        let names: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.name.to_string_lossy().into_owned(),
                    e.is_symlink_or_junction,
                )
            })
            .collect();
        assert!(names.contains(&("real.jpg".to_owned(), false)));
        assert!(names.contains(&("ext_link.jpg".to_owned(), true)));
        assert!(names.contains(&("broken.jpg".to_owned(), true)));
        assert!(names.contains(&("loop_dir".to_owned(), true)));

        let batch = scan_root_default(
            tmp.path(),
            VolumeId(1),
            &HashMap::new(),
            &ScanOptions {
                full_rescan: true,
                compute_hashes: false,
            },
        );
        assert_eq!(batch.upserts.len(), 1);
        assert_eq!(batch.upserts[0].rel_path, "real.jpg");
        assert_eq!(batch.stats.symlinks_skipped, 3);
    }
}
