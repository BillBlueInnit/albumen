//! H17 audit tests verifying the safe (pre-`exit_within` / crash-recoverable)
//! write paths: updater swap guard, storage relocation recovery, batch info stop,
//! album rename rollback, and atomic `config.toml` saves.
//!
//! Zero `#[ignore]`: subprocess cases are dispatched via env vars with `--exact`.
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use albumen_core_api::albums::rename_folder;
use albumen_core_api::batch_info::{InfoEdit, InfoItem, InfoProblem, InfoWriter, previous_batch};
use albumen_core_api::metadata_api::PlatformMetadataHooks;
use albumen_core_api::model::{ContentHash, ImageFormat};
use albumen_core_api::paths::AppPaths;
use albumen_core_api::settings::{AppSettings, ThemeModeSetting, load_settings, save_settings};
use albumen_core_api::storage::{Leftovers, finish_move, move_storage};
use albumen_core_api::updater::{self, UpdaterError};
use albumen_core_api::{AlbumSummary, EditError, LibraryDb, SelfWriteSuppressor, closing};

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    let mut file = File::create(path).expect("create file");
    file.write_all(bytes).expect("write bytes");
    file.sync_all().expect("sync file");
}

fn minimal_jpeg() -> Vec<u8> {
    let mut bytes = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00,
    ];
    // Minimal 1x1 baseline grayscale JPEG frames/tables so img-parts parses and hashes it.
    bytes.extend_from_slice(&[
        0xFF, 0xDB, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06, 0x05, 0x08, 0x07, 0x07, 0x07,
        0x09, 0x09, 0x08, 0x0A, 0x0C, 0x14, 0x0D, 0x0C, 0x0B, 0x0B, 0x0C, 0x19, 0x12, 0x13, 0x0F,
        0x14, 0x1D, 0x1A, 0x1F, 0x1E, 0x1D, 0x1A, 0x1C, 0x1C, 0x20, 0x24, 0x2E, 0x27, 0x20, 0x22,
        0x2C, 0x23, 0x1C, 0x1C, 0x28, 0x37, 0x29, 0x2C, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1F, 0x27,
        0x39, 0x3D, 0x38, 0x32, 0x3C, 0x2E, 0x33, 0x34, 0x32,
    ]);
    bytes.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00,
    ]);
    bytes.extend_from_slice(&[
        0xFF, 0xC4, 0x00, 0x1F, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
        0x09, 0x0A, 0x0B,
    ]);
    bytes.extend_from_slice(&[
        0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    bytes.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0xD2, 0xCF, 0x20, 0xFF, 0xD9,
    ]);
    bytes
}

#[test]
fn updater_stop_prevents_half_replaced_exe_under_closing_limit() {
    const ENV: &str = "ALBUMEN_H17_UPDATER_DIR";
    if let Some(dir) = std::env::var_os(ENV) {
        let base = Path::new(&dir);
        let target = base.join("albumen.exe");
        let staged = base.join("staged.exe");
        write_bytes(&target, b"old-binary");
        write_bytes(&staged, b"new-binary");
        updater::stop();
        closing::exit_within(Duration::from_millis(200));
        let err = updater::stage_replace_exe(&staged, &target).expect_err("stop must abort swap");
        assert!(matches!(err, UpdaterError::Io(_)));
        assert_eq!(fs::read(&target).expect("read target"), b"old-binary");
        let leftovers: Vec<_> = fs::read_dir(base)
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".update-staging-"))
            .collect();
        assert!(leftovers.is_empty(), "staging file should be removed");
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let status = Command::new(std::env::current_exe().expect("test exe"))
        .args([
            "--exact",
            "updater_stop_prevents_half_replaced_exe_under_closing_limit",
            "--nocapture",
        ])
        .env(ENV, tmp.path())
        .status()
        .expect("spawn child");
    assert!(status.success(), "child exit status: {status}");
    assert_eq!(
        fs::read(tmp.path().join("albumen.exe")).expect("exe intact"),
        b"old-binary"
    );
}

#[test]
fn storage_move_interrupted_copy_and_partial_cleanup_recover_safely() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let from = AppPaths {
        data_dir: tmp.path().join("std/data"),
        cache_dir: tmp.path().join("std/cache"),
        is_portable: false,
        custom_cache_active: false,
        unused_data: None,
    };
    let to = AppPaths {
        data_dir: tmp.path().join("port/data"),
        cache_dir: tmp.path().join("port/cache"),
        is_portable: true,
        custom_cache_active: false,
        unused_data: None,
    };
    from.ensure_dirs().expect("from dirs");
    let settings = AppSettings::default();
    save_settings(&from.config_path(), &settings).expect("save config");
    let mut lib =
        LibraryDb::open(&from.library_db_path(), &from.backups_dir()).expect("open library");
    lib.set_favorite(ContentHash([9u8; 32]), true, 42)
        .expect("favorite");
    drop(lib);

    // 1. Interrupted copy before `put_in_place`: source stays intact, `.albumen-moving` removed.
    let partial_data = tmp.path().join("port/data.albumen-moving");
    write_bytes(&partial_data.join("partial.tmp"), b"half-copied");
    assert_eq!(finish_move(&from, Some(&to)), Leftovers::None);
    assert!(!partial_data.exists());
    assert!(from.library_db_path().is_file());

    // 2. Complete `move_storage`, simulate a kill mid-`delete_source`, then finish on next boot.
    move_storage(&from, &to, &settings, &mut |_, _| {}).expect("move storage");
    assert!(to.data_dir.join("moved.toml").is_file());
    fs::remove_file(from.config_path()).expect("simulate partial delete_source");
    assert_eq!(finish_move(&to, Some(&from)), Leftovers::Deleted);
    assert!(!to.data_dir.join("moved.toml").exists());
    let reopened = LibraryDb::open(&to.library_db_path(), &to.backups_dir()).expect("reopen moved");
    assert_eq!(
        reopened.list_favorites().expect("favorites"),
        vec![ContentHash([9u8; 32])]
    );
}

#[test]
fn batch_info_stop_preserves_completed_undo_receipt_and_untouched_photos() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let first = tmp.path().join("one.jpg");
    let second = tmp.path().join("two.jpg");
    let orig = minimal_jpeg();
    write_bytes(&first, &orig);
    write_bytes(&second, &orig);
    let mut library = LibraryDb::open(
        &tmp.path().join("data/library.db"),
        &tmp.path().join("backups"),
    )
    .expect("open library");
    let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
    let stop = AtomicBool::new(false);
    let mut writer = InfoWriter {
        library: &mut library,
        hooks: &hooks,
        now_ms: 1000,
        stop: &stop,
    };
    let item = |path| InfoItem {
        path,
        format: ImageFormat::Jpeg,
        is_video: false,
        is_cloud_placeholder: false,
        content_hash: None,
    };
    let edit = InfoEdit {
        author: "Tester".to_owned(),
        ..InfoEdit::default()
    };
    let out = writer.apply(
        vec![item(first.clone()), item(second.clone())],
        &edit,
        &mut |done| {
            if done == 1 {
                stop.store(true, Ordering::Release);
            }
        },
    );
    assert!(out.stopped);
    assert_eq!(out.changed.len(), 1);
    assert_eq!(out.failed, vec![(second.clone(), InfoProblem::Stopped)]);
    assert_ne!(fs::read(&first).expect("read first"), orig);
    assert_eq!(fs::read(&second).expect("read second"), orig);
    drop(library);

    let reopened = LibraryDb::open(
        &tmp.path().join("data/library.db"),
        &tmp.path().join("backups"),
    )
    .expect("reopen library");
    assert_eq!(previous_batch(&reopened).expect("receipts").len(), 1);
}

#[test]
fn album_rename_rolls_back_when_config_save_fails() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = albumen_scan::resolve_user_root(tmp.path()).expect("canonicalize");
    let old = base.join("photos/trip");
    let cfg_dir = base.join("cfg");
    let config = cfg_dir.join("config.toml");
    write_bytes(&old.join("photo.jpg"), b"bytes");
    let mut settings = AppSettings::default();
    settings.library_roots.push(old.clone());
    save_settings(&config, &settings).expect("save config");

    let album = AlbumSummary {
        root: old.clone(),
        path: old.clone(),
        name: "trip".into(),
        offline: false,
        id: 1,
        count: 1,
        cover: None,
    };
    let taken = base.join("photos/journey");
    fs::create_dir(&taken).expect("create conflict");
    assert_eq!(
        rename_folder(&album, "journey", &config),
        Err(EditError::NameTaken)
    );
    fs::remove_dir(&taken).expect("remove conflict");
    assert!(old.join("photo.jpg").is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Read-only config dir lets load_settings succeed while save_settings fails after rename.
        let mut perms = fs::metadata(&cfg_dir).expect("cfg meta").permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&cfg_dir, perms).expect("chmod ro");
        let result = rename_folder(&album, "journey", &config);
        let mut perms = fs::metadata(&cfg_dir).expect("cfg meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&cfg_dir, perms).expect("chmod rw");
        if result == Err(EditError::Storage) {
            assert!(old.join("photo.jpg").is_file(), "rollback keeps old folder");
            assert!(!taken.exists(), "rollback removes new folder name");
        }
    }
    assert_eq!(
        load_settings(&config).expect("load").settings.library_roots,
        vec![old]
    );
}

#[test]
fn settings_save_preserves_existing_config_alongside_stale_temp() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("config.toml");
    let initial = AppSettings {
        theme_mode: ThemeModeSetting::Dark,
        ..AppSettings::default()
    };
    save_settings(&path, &initial).expect("initial save");
    // Stale orphan temp from a killed earlier save must not affect load or subsequent save.
    write_bytes(
        &tmp.path().join(".config.toml.tmp-999-0"),
        b"schema_version = [broken",
    );
    assert_eq!(
        load_settings(&path).expect("load").settings.theme_mode,
        ThemeModeSetting::Dark
    );
    let updated = AppSettings {
        theme_mode: ThemeModeSetting::Light,
        ..initial
    };
    save_settings(&path, &updated).expect("updated save");
    assert_eq!(
        load_settings(&path).expect("reload").settings.theme_mode,
        ThemeModeSetting::Light
    );
}
