use super::*;

#[test]
fn normalize_shell_parsing_path_handles_prefixes_dots_and_rejections() {
    let drive: Vec<u16> = r"\\?\C:/Photos/./sub/../shot.jpg".encode_utf16().collect();
    assert_eq!(
        String::from_utf16_lossy(&normalize_shell_parsing_wide(&drive).expect("drive")),
        r"C:\Photos\shot.jpg"
    );

    let pin_root: Vec<u16> = r"C:\..\..\img.png".encode_utf16().collect();
    assert_eq!(
        String::from_utf16_lossy(&normalize_shell_parsing_wide(&pin_root).expect("pin root")),
        r"C:\img.png"
    );

    let unc: Vec<u16> = r"\\server/share\a.jpg".encode_utf16().collect();
    assert!(matches!(
        normalize_shell_parsing_wide(&unc),
        Err(FileOpError::NotRecyclable { .. })
    ));

    let ext_unc: Vec<u16> = r"\\?\UNC\server/share\a.jpg".encode_utf16().collect();
    assert!(matches!(
        normalize_shell_parsing_wide(&ext_unc),
        Err(FileOpError::NotRecyclable { .. })
    ));

    let device: Vec<u16> = r"\\.\C:\a.jpg".encode_utf16().collect();
    assert!(matches!(
        normalize_shell_parsing_wide(&device),
        Err(FileOpError::InvalidPath { .. })
    ));

    let device_slash: Vec<u16> = r"//./PhysicalDrive0".encode_utf16().collect();
    assert!(matches!(
        normalize_shell_parsing_wide(&device_slash),
        Err(FileOpError::InvalidPath { .. })
    ));

    let too_long = format!(r"\\?\C:\{}\a.jpg", "x".repeat(260));
    let too_long_w: Vec<u16> = too_long.encode_utf16().collect();
    assert!(matches!(
        normalize_shell_parsing_wide(&too_long_w),
        Err(FileOpError::InvalidPath { .. })
    ));

    let root_only: Vec<u16> = r"C:\".encode_utf16().collect();
    assert!(matches!(
        normalize_shell_parsing_wide(&root_only),
        Err(FileOpError::InvalidPath { .. })
    ));
}

#[test]
fn reject_embedded_nul_catches_interior_zero() {
    let ok: Vec<u16> = "C:\\ok.jpg".encode_utf16().collect();
    assert!(reject_embedded_nul(&ok).is_ok());

    let bad: Vec<u16> = "C:\\bad\0.jpg".encode_utf16().collect();
    assert!(matches!(
        reject_embedded_nul(&bad),
        Err(FileOpError::InvalidPath { .. })
    ));
}

#[test]
fn move_to_recycle_bin_empty_slice_returns_ok() {
    assert!(move_to_recycle_bin(&[]).is_ok());
}

#[test]
fn rename_reparse_dir_allows_cloud_files_and_rejects_links() {
    use crate::fs::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_MOUNT_POINT,
        IO_REPARSE_TAG_SYMLINK,
    };

    let dir = FILE_ATTRIBUTE_DIRECTORY;
    let reparse_dir = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    let onedrive_cloud_tag: u32 = 0x9000_001A;
    let cloud_placeholder_tag: u32 = 0x9000_601A;

    assert!(!is_disallowed_reparse_dir(dir, None));
    assert!(!is_disallowed_reparse_dir(
        dir,
        Some(IO_REPARSE_TAG_SYMLINK)
    ));
    assert!(!is_disallowed_reparse_dir(
        reparse_dir,
        Some(onedrive_cloud_tag)
    ));
    assert!(!is_disallowed_reparse_dir(
        reparse_dir,
        Some(cloud_placeholder_tag)
    ));
    assert!(is_disallowed_reparse_dir(
        reparse_dir,
        Some(IO_REPARSE_TAG_SYMLINK)
    ));
    assert!(is_disallowed_reparse_dir(
        reparse_dir,
        Some(IO_REPARSE_TAG_MOUNT_POINT)
    ));
    assert!(is_disallowed_reparse_dir(reparse_dir, Some(0xA000_001D)));
    assert!(is_disallowed_reparse_dir(reparse_dir, None));
}

#[cfg(windows)]
mod win_tests {
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use windows::Win32::Foundation::E_ABORT;
    use windows::Win32::UI::Shell::TSF_DELETE_RECYCLE_IF_POSSIBLE;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "albumen-fileops-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_bytes(path: &Path, bytes: &[u8]) {
        let mut f = File::create(path).expect("create test file");
        f.write_all(bytes).expect("write test bytes");
        f.sync_all().expect("sync test file");
    }

    fn read_bytes(path: &Path) -> Vec<u8> {
        let mut f = File::open(path).expect("open test file");
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).expect("read test bytes");
        buf
    }

    #[test]
    fn replace_file_atomic_preserves_creation_time_and_backup() {
        let tmp = TempDir::new("replace-backup");
        let target = tmp.0.join("photo.jpg");
        let staged = tmp.0.join("photo.jpg.tmp");
        let backup = tmp.0.join("photo.jpg.bak");

        write_bytes(&target, b"original-contents");
        let orig_created = fs::metadata(&target)
            .expect("target metadata")
            .created()
            .expect("creation time");

        thread::sleep(Duration::from_millis(25));
        write_bytes(&staged, b"replaced-contents");

        replace_file_atomic(&target, &staged, Some(&backup)).expect("replace with backup");

        assert_eq!(read_bytes(&target), b"replaced-contents");
        assert_eq!(read_bytes(&backup), b"original-contents");
        assert!(!staged.exists());

        let new_created = fs::metadata(&target)
            .expect("replaced metadata")
            .created()
            .expect("replaced creation time");
        assert_eq!(new_created, orig_created);

        let staged2 = tmp.0.join("photo.jpg.tmp2");
        write_bytes(&staged2, b"replaced-again");
        replace_file_atomic(&target, &staged2, None).expect("replace without backup");
        assert_eq!(read_bytes(&target), b"replaced-again");
        assert!(!staged2.exists());
    }

    #[test]
    fn replace_file_atomic_preserves_ntfs_ads_when_supported() {
        let tmp = TempDir::new("replace-ads");
        let target = tmp.0.join("item.bin");
        let staged = tmp.0.join("item.bin.tmp");
        let ads = PathBuf::from(format!("{}:albumen_tag", target.display()));

        write_bytes(&target, b"v1");
        if File::create(&ads).is_err() {
            return;
        }
        write_bytes(&ads, b"stream-secret");
        write_bytes(&staged, b"v2");

        replace_file_atomic(&target, &staged, None).expect("replace preserving ADS");
        assert_eq!(read_bytes(&target), b"v2");
        assert_eq!(read_bytes(&ads), b"stream-secret");
    }

    #[test]
    fn replace_file_atomic_missing_staged_leaves_target_untouched() {
        let tmp = TempDir::new("replace-missing");
        let target = tmp.0.join("keep.jpg");
        let missing = tmp.0.join("does-not-exist.tmp");

        write_bytes(&target, b"untouched-original");
        let err = replace_file_atomic(&target, &missing, None).expect_err("missing staged");
        assert!(matches!(
            err,
            FileOpError::Io(_) | FileOpError::UnableToMoveReplacement { .. }
        ));
        assert_eq!(read_bytes(&target), b"untouched-original");
    }

    #[test]
    fn replace_file_atomic_rejects_empty_device_and_directory_paths() {
        let tmp = TempDir::new("replace-invalid");
        let file = tmp.0.join("real.txt");
        write_bytes(&file, b"ok");

        assert!(matches!(
            replace_file_atomic(Path::new(""), &file, None),
            Err(FileOpError::InvalidPath { .. })
        ));
        assert!(matches!(
            replace_file_atomic(&file, Path::new(""), None),
            Err(FileOpError::InvalidPath { .. })
        ));
        assert!(matches!(
            replace_file_atomic(Path::new(r"\\.\NUL"), &file, None),
            Err(FileOpError::InvalidPath { .. })
        ));
        assert!(matches!(
            replace_file_atomic(&tmp.0, &file, None),
            Err(FileOpError::InvalidPath { .. })
        ));
        assert!(matches!(
            replace_file_atomic(&file, &tmp.0, None),
            Err(FileOpError::InvalidPath { .. })
        ));
    }

    #[test]
    fn move_file_new_atomic_moves_new_and_refuses_existing() {
        let tmp = TempDir::new("move-new");
        let target = tmp.0.join("created.xmp");
        let staged1 = tmp.0.join("staged1.tmp");
        let staged2 = tmp.0.join("staged2.tmp");

        write_bytes(&staged1, b"first");
        move_file_new_atomic(&target, &staged1).expect("move to new target");
        assert_eq!(read_bytes(&target), b"first");
        assert!(!staged1.exists());

        write_bytes(&staged2, b"second");
        let err = move_file_new_atomic(&target, &staged2).expect_err("refuse existing");
        assert!(matches!(err, FileOpError::AlreadyExists));
        assert_eq!(read_bytes(&target), b"first");
        assert_eq!(read_bytes(&staged2), b"second");
    }

    #[test]
    fn recycle_only_sink_aborts_when_recycle_flag_missing() {
        let blocked = Arc::new(AtomicBool::new(false));
        let sink = win::new_recycle_only_sink(Arc::clone(&blocked));

        // SAFETY: `sink` is a valid live `IFileOperationProgressSink` created above.
        let allow = unsafe { sink.PreDeleteItem(TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32, None) };
        assert!(allow.is_ok());
        assert!(!blocked.load(Ordering::Relaxed));

        // SAFETY: Same live sink; calling with flags = 0 simulates non-recyclable permanent delete.
        let deny = unsafe { sink.PreDeleteItem(0, None) }.expect_err("must abort");
        assert_eq!(deny.code(), E_ABORT);
        assert!(blocked.load(Ordering::Relaxed));
    }

    #[test]
    fn move_to_recycle_bin_rejects_invalid_and_handles_sta_and_mta_threads() {
        let tmp = TempDir::new("recycle-invalid");
        let keep = tmp.0.join("keep.txt");
        let missing = tmp.0.join("missing.txt");
        write_bytes(&keep, b"must-stay");

        assert!(matches!(
            move_to_recycle_bin(&[Path::new("relative/missing.txt")]),
            Err(FileOpError::InvalidPath { .. })
        ));
        assert!(matches!(
            move_to_recycle_bin(&[Path::new(r"\\server\share\photo.jpg")]),
            Err(FileOpError::NotRecyclable { .. })
        ));
        assert!(matches!(
            move_to_recycle_bin(&[Path::new(r"\\.\C:\photo.jpg")]),
            Err(FileOpError::InvalidPath { .. })
        ));
        assert!(matches!(
            move_to_recycle_bin(&[tmp.0.as_path()]),
            Err(FileOpError::NotRecyclable { .. })
        ));
        assert!(move_to_recycle_bin(&[keep.as_path(), missing.as_path()]).is_err());
        assert_eq!(read_bytes(&keep), b"must-stay");

        // Fresh STA thread: `ComFileOp` drops `op` before `_com` cleanly.
        let missing_sta = missing.clone();
        thread::spawn(move || {
            let com_op = win::create_file_operation_on_sta().expect("IFileOperation on STA");
            drop(com_op);
            assert!(move_to_recycle_bin(&[missing_sta.as_path()]).is_err());
        })
        .join()
        .expect("STA thread join");

        // Existing MTA thread: `create_file_operation_on_sta` refuses MTA directly,
        // while `move_to_recycle_bin` safely rejects missing / hops to STA when needed.
        let missing_mta = missing.clone();
        thread::spawn(move || {
            let _mta = crate::wic::ComGuard::new_mta().expect("MTA init");
            assert!(win::create_file_operation_on_sta().is_err());
            assert!(move_to_recycle_bin(&[missing_mta.as_path()]).is_err());
        })
        .join()
        .expect("MTA thread join");

        assert_eq!(read_bytes(&keep), b"must-stay");
    }
}
