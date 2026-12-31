//! H17 audit tests covering `closing::exit_within` interactions with
//! `CoreHandle` edits, `poison.journal`, and `LibraryDb` WAL recovery.
//!
//! Zero `#[ignore]`: child processes are dispatched via env vars using `--exact`.
//! Do NOT modify implementation code to make the failing repro tests pass.
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use albumen_db::LibraryDb;
use albumen_jobs::{PoisonJournal, PoisonKey, read_unmatched_begins};

use super::service::{LibraryConfig, LibraryFolders};
use super::{CoreCommand, CoreEvent, CoreHandle, LibraryEdit};
use crate::EnginePaths;
use crate::closing;
use crate::settings::AutoScanSetting;

const TIMEOUT: Duration = Duration::from_secs(10);
const KILL_AFTER: Duration = Duration::from_millis(200);
const LOCK_HOLD: Duration = Duration::from_millis(1500);

fn make_jpeg(w: u32, h: u32) -> Vec<u8> {
    let rgba: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .flat_map(|(x, y)| [(x * 7) as u8, (y * 5) as u8, 160, 255])
        .collect();
    albumen_thumb::encode_srgb_jpeg(w, h, &rgba, 82).expect("encode jpeg")
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent");
    }
    let mut file = File::create(path).expect("create file");
    file.write_all(bytes).expect("write bytes");
    file.sync_all().expect("sync file");
}

fn wait_for_scan(handle: &mut CoreHandle, events: &Receiver<CoreEvent>) {
    loop {
        match events.recv_timeout(TIMEOUT).expect("scan event") {
            CoreEvent::ScanFinished { .. } => {
                handle.refresh();
                return;
            }
            CoreEvent::LibraryFailed => panic!("library failed"),
            _ => {}
        }
    }
}

fn start_one_photo_library(base: &Path) -> (CoreHandle, Receiver<CoreEvent>, EnginePaths) {
    let photos = base.join("photos");
    fs::create_dir_all(&photos).expect("photos dir");
    write_bytes(&photos.join("first.jpg"), &make_jpeg(32, 24));
    let paths = EnginePaths::new(base.join("data"), base.join("cache"));
    let cfg = LibraryConfig {
        paths: paths.clone(),
        folders: LibraryFolders {
            all_local_disks: false,
            roots: vec![photos],
            auto_scan: AutoScanSetting::Startup,
        },
    };
    let (mut handle, events) = CoreHandle::start_library(cfg);
    wait_for_scan(&mut handle, &events);
    (handle, events, paths)
}

fn run_child(test_exact: &str, env_key: &str, dir: &Path) -> std::process::ExitStatus {
    let mut cmd = Command::new(std::env::current_exe().expect("test exe"));
    cmd.args(["--exact", test_exact, "--nocapture"])
        .env(env_key, dir);
    // Keep any FreeDesktop Trash writes strictly inside the temp dir.
    cmd.env("XDG_DATA_HOME", dir.join("xdg-data"));
    cmd.status().expect("spawn child")
}

/// Mirrors `AppShell::close_within` ordering where `closing::exit_within` starts
/// at `shell/mod.rs:365` BEFORE `shell.grid.borrow_mut().shutdown()` at `:378`.
fn close_with_blocked_visible(handle: CoreHandle, edit: LibraryEdit) {
    let ids = handle.query_item_ids(0, 1);
    assert_eq!(ids.len(), 1);
    let shared = handle.shared.clone();
    let (entered, waiting) = mpsc::channel();
    thread::spawn(move || {
        let _guard = shared.lock_visible();
        let _ = entered.send(());
        thread::sleep(LOCK_HOLD);
    });
    waiting.recv_timeout(TIMEOUT).expect("lock held");
    // A prior Reload (or Edit) waiting to republish holds up `edit_worker` behind `visible`.
    handle.send(CoreCommand::Reload);
    thread::sleep(Duration::from_millis(30));
    handle.send(CoreCommand::Edit(edit));
    closing::exit_within(KILL_AFTER);
    closing::step("library");
    handle.shutdown();
}

/// FAILING repro: `closing::exit_within` kills an accepted favorite with exit code 0
/// when `edit_worker` is delayed past the limit while waiting on `visible`.
#[test]
fn closing_limit_drops_accepted_favorite_when_edit_worker_waits_on_visible() {
    const ENV: &str = "ALBUMEN_H17_FAVORITE_DIR";
    if let Some(dir) = std::env::var_os(ENV) {
        let (handle, _events, _paths) = start_one_photo_library(Path::new(&dir));
        let id = handle.query_item_ids(0, 1)[0];
        close_with_blocked_visible(
            handle,
            LibraryEdit::SetFavorite {
                items: vec![id],
                favorite: true,
            },
        );
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let status = run_child(
        "grid::closing_audit_tests::closing_limit_drops_accepted_favorite_when_edit_worker_waits_on_visible",
        ENV,
        tmp.path(),
    );
    assert!(status.success(), "child exit status: {status}");
    let paths = EnginePaths::new(tmp.path().join("data"), tmp.path().join("cache"));
    let library =
        LibraryDb::open(&paths.library_db_path(), &paths.backups_dir()).expect("open library");
    assert_eq!(
        library.list_favorites().expect("list favorites").len(),
        1,
        "accepted favorite was silently dropped by closing::exit_within with exit code 0"
    );
}

/// FAILING repro: `closing::exit_within` kills an accepted recycle with exit code 0
/// when `edit_worker` is delayed past the limit while waiting on `visible`.
#[test]
fn closing_limit_drops_accepted_recycle_when_edit_worker_waits_on_visible() {
    const ENV: &str = "ALBUMEN_H17_RECYCLE_DIR";
    if let Some(dir) = std::env::var_os(ENV) {
        let (handle, _events, _paths) = start_one_photo_library(Path::new(&dir));
        let id = handle.query_item_ids(0, 1)[0];
        close_with_blocked_visible(handle, LibraryEdit::Recycle { items: vec![id] });
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let status = run_child(
        "grid::closing_audit_tests::closing_limit_drops_accepted_recycle_when_edit_worker_waits_on_visible",
        ENV,
        tmp.path(),
    );
    assert!(status.success(), "child exit status: {status}");
    assert!(
        !tmp.path().join("photos/first.jpg").exists(),
        "accepted recycle was silently dropped by closing::exit_within with exit code 0"
    );
}

/// FAILING repro: killing a healthy slow decoder holding `PoisonGuard` leaves an
/// unmatched `BEGIN2` in `poison.journal`, poisoning the file on next startup.
#[test]
fn closing_limit_leaves_unmatched_poison_begin_for_healthy_file() {
    const ENV: &str = "ALBUMEN_H17_POISON_DIR";
    if let Some(dir) = std::env::var_os(ENV) {
        let journal_path = Path::new(&dir).join("poison.journal");
        let journal = PoisonJournal::open(&journal_path).expect("open journal");
        let key = PoisonKey::from_volume_and_path("vol-test", "healthy.heic", 1234, 5678);
        let _guard = journal.guard(key).expect("begin poison guard");
        closing::exit_within(KILL_AFTER);
        closing::step("decoder");
        thread::sleep(LOCK_HOLD);
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let status = run_child(
        "grid::closing_audit_tests::closing_limit_leaves_unmatched_poison_begin_for_healthy_file",
        ENV,
        tmp.path(),
    );
    assert!(status.success(), "child exit status: {status}");
    let unmatched = read_unmatched_begins(tmp.path().join("poison.journal")).expect("read journal");
    assert!(
        unmatched.is_empty(),
        "healthy file left unmatched BEGIN2 after closing::exit_within and will be poisoned on next startup: {unmatched:?}"
    );
}

/// Passing invariant: a favorite already committed to WAL-mode `library.db` survives
/// `closing::exit_within` killing the process without closing the SQLite connection.
#[test]
fn library_db_wal_recovers_committed_favorite_after_hard_exit() {
    const ENV: &str = "ALBUMEN_H17_WAL_DIR";
    if let Some(dir) = std::env::var_os(ENV) {
        let base = Path::new(&dir);
        let mut library = LibraryDb::open(&base.join("data/library.db"), &base.join("backups"))
            .expect("open library");
        library
            .set_favorite(albumen_model::ContentHash([7u8; 32]), true, 123)
            .expect("commit favorite");
        closing::exit_within(KILL_AFTER);
        closing::step("the rest");
        loop {
            thread::park();
        }
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let status = run_child(
        "grid::closing_audit_tests::library_db_wal_recovers_committed_favorite_after_hard_exit",
        ENV,
        tmp.path(),
    );
    assert!(status.success(), "child exit status: {status}");
    let library = LibraryDb::open(
        &tmp.path().join("data/library.db"),
        &tmp.path().join("backups"),
    )
    .expect("reopen library");
    assert_eq!(
        library.list_favorites().expect("list favorites"),
        vec![albumen_model::ContentHash([7u8; 32])]
    );
}
