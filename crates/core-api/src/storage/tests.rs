use super::*;

struct Place {
    _dir: tempfile::TempDir,
    exe_dir: PathBuf,
    user: PathBuf,
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::create(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

impl Place {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (exe_dir, user) = (dir.path().join("app"), dir.path().join("user"));
        fs::create_dir_all(&exe_dir).unwrap();
        write(&exe_dir.join("albumen.exe"), "program");
        Self {
            _dir: dir,
            exe_dir,
            user,
        }
    }

    /// What the app would find if it started now.
    fn start(&self) -> AppPaths {
        AppPaths::resolve(&self.exe_dir.join("albumen.exe"), Some(&self.user), None).unwrap()
    }

    fn mode(&self, is_portable: bool) -> AppPaths {
        let base = self.user.join("Albumen");
        let standard = (base.join("data"), base.join("cache"));
        AppPaths::at(is_portable, &self.exe_dir, Some(standard), None).unwrap()
    }

    fn fill(&self, is_portable: bool) -> AppPaths {
        let paths = self.mode(is_portable);
        save_settings(&paths.config_path(), &AppSettings::default()).unwrap();
        write(&paths.library_db_path(), "albums");
        write(&paths.backups_dir().join("library-1.db"), "older albums");
        write(&paths.index_db_path(), "index");
        write(&paths.thumbs_dir().join("grid-0001.pack"), "pictures");
        write(&paths.logs_dir().join("albumen.log"), "log");
        paths
    }
}

fn assert_filled(paths: &AppPaths) {
    assert_eq!(read(paths.library_db_path()), "albums");
    assert_eq!(
        read(paths.backups_dir().join("library-1.db")),
        "older albums"
    );
    assert_eq!(read(paths.index_db_path()), "index");
    assert_eq!(read(paths.thumbs_dir().join("grid-0001.pack")), "pictures");
    assert!(has_data(&paths.data_dir));
}

fn move_now(from: &AppPaths, to: &AppPaths) -> Result<(), StorageError> {
    let settings = AppSettings {
        shell_integration_enabled: false,
        ..AppSettings::default()
    };
    let mut last = (0, 0);
    let moved = move_storage(from, to, &settings, &mut |done, total| last = (done, total));
    assert!(moved.is_err() || last.0 == last.1 && last.1 > 0);
    moved
}

#[test]
fn everything_moves_there_and_back_and_nothing_is_left() {
    let place = Place::new();
    let standard = place.fill(false);
    let portable = place.mode(true);
    assert!(!place.start().is_portable);

    move_now(&standard, &portable).unwrap();
    // Without having started again, both are there and the new one already counts.
    let started = place.start();
    assert_eq!((started.is_portable, &started.unused_data), (true, &None));
    assert_eq!(finish_move(&started, Some(&standard)), Leftovers::Deleted);
    assert_filled(&started);
    assert!(!place.user.join("Albumen").exists());
    assert!(!place.exe_dir.join(PORTABLE_MARKER_FILE).exists());
    assert_eq!(finish_move(&started, Some(&standard)), Leftovers::None);

    // The other way, from a folder that an earlier version made portable.
    write(&place.exe_dir.join(PORTABLE_MARKER_FILE), "");
    move_now(&portable, &standard).unwrap();
    let started = place.start();
    assert_eq!((started.is_portable, &started.unused_data), (false, &None));
    assert_eq!(finish_move(&started, Some(&portable)), Leftovers::Deleted);
    assert_filled(&started);
    let left: Vec<_> = fs::read_dir(&place.exe_dir).unwrap().collect();
    assert_eq!(left.len(), 1, "only the program: {left:?}");
    assert!(!place.start().is_portable);
}

#[test]
fn a_target_that_is_in_use_is_left_alone() {
    let place = Place::new();
    let standard = place.fill(false);
    let portable = place.mode(true);
    // Two libraries are never merged.
    write(&portable.library_db_path(), "other albums");
    assert!(matches!(
        move_now(&standard, &portable),
        Err(StorageError::Occupied(dir)) if dir == portable.data_dir
    ));
    assert_eq!(read(portable.library_db_path()), "other albums");
    fs::remove_file(portable.library_db_path()).unwrap();

    // `cache` next to the program may belong to another one.
    write(&portable.cache_dir.join("theirs.bin"), "x");
    assert!(matches!(
        move_now(&standard, &portable),
        Err(StorageError::Occupied(dir)) if dir == portable.cache_dir
    ));
    assert_eq!(read(portable.cache_dir.join("theirs.bin")), "x");
    fs::remove_dir_all(&portable.cache_dir).unwrap();

    // What is left of our own does not matter.
    write(&portable.thumbs_dir().join("grid-0001.pack"), "outdated");
    move_now(&standard, &portable).unwrap();
    assert_filled(&portable);
}

#[test]
fn a_failed_move_leaves_the_source_and_no_trace() {
    let place = Place::new();
    let standard = place.fill(false);
    let portable = place.mode(true);
    // Settings of a newer version cannot be saved, which happens in the middle.
    let newer = AppSettings {
        schema_version: u32::MAX,
        ..AppSettings::default()
    };
    assert!(move_storage(&standard, &portable, &newer, &mut |_, _| {}).is_err());
    assert_filled(&standard);
    let left: Vec<_> = fs::read_dir(&place.exe_dir).unwrap().collect();
    assert_eq!(left.len(), 1, "{left:?}");

    // Interrupted while copying: the next start cleans up and nothing has changed.
    write(&unfinished(&portable.data_dir).join("library.db"), "half");
    let started = place.start();
    assert!(!started.is_portable);
    assert_eq!(finish_move(&started, Some(&portable)), Leftovers::None);
    assert!(!unfinished(&portable.data_dir).exists());
}

#[cfg(unix)]
#[test]
fn a_folder_without_write_access_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let place = Place::new();
    let standard = place.fill(false);
    let portable = place.mode(true);
    fs::set_permissions(&place.exe_dir, fs::Permissions::from_mode(0o555)).unwrap();
    // Root may write everywhere.
    if !can_move_to(&portable) {
        let moved = move_now(&standard, &portable);
        assert!(matches!(moved, Err(StorageError::NotWritable)));
        assert_filled(&standard);
    }
    fs::set_permissions(&place.exe_dir, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn data_that_changed_after_the_move_is_kept() {
    let place = Place::new();
    let standard = place.fill(false);
    let portable = place.mode(true);
    move_now(&standard, &portable).unwrap();
    // An older version was started in between, or this is another computer with the same
    // user name.
    write(&standard.library_db_path(), "albums and one more");
    let started = place.start();
    assert!(started.is_portable);
    let left = finish_move(&started, Some(&standard));
    assert_eq!(left, Leftovers::Changed(standard.data_dir.clone()));
    assert_eq!(read(standard.library_db_path()), "albums and one more");
    assert_eq!(read(standard.index_db_path()), "index");
}

#[test]
fn a_cache_in_a_place_of_its_own_stays_there() {
    let place = Place::new();
    let mut standard = place.fill(false);
    let elsewhere = place.user.join("fast");
    write(&elsewhere.join("index.db"), "index elsewhere");
    let mut portable = place.mode(true);
    for paths in [&mut standard, &mut portable] {
        paths.cache_dir = elsewhere.clone();
        paths.custom_cache_active = true;
    }
    move_now(&standard, &portable).unwrap();
    assert_eq!(finish_move(&portable, None), Leftovers::Deleted);
    assert_eq!(read(elsewhere.join("index.db")), "index elsewhere");
    assert!(!place.exe_dir.join("cache").exists());
}

#[test]
fn clearing_keeps_what_cannot_be_made_again() {
    let place = Place::new();
    let paths = place.mode(false);
    paths.ensure_dirs().unwrap();
    save_settings(&paths.config_path(), &AppSettings::default()).unwrap();
    write(&paths.library_db_path(), "albums");
    write(&paths.logs_dir().join("albumen.log"), "log");
    drop(albumen_db::IndexDb::open(&paths.index_db_path()).unwrap());
    let pack = paths.thumbs_dir().join("grid-0001.pack");
    write(&pack, "ABPKpictures");
    write(
        &paths
            .cache_dir
            .join("updates/albumen-0.1.0-windows-x64.zip"),
        "PKupdate",
    );
    write(&paths.thumbs_dir().join("my.jpg"), "original");
    write(&paths.poison_journal_path(), "");
    let size = ("ABPKpictures".len() + "PKupdate".len()) as u64;
    let lock = File::options().read(true).write(true).open(&pack).unwrap();
    lock.lock().unwrap();
    assert!(clear_cache(&paths).is_err());
    drop(lock);
    assert_eq!(read(pack.clone()), "ABPKpictures");
    assert_eq!(cache_bytes(&paths), size);
    assert_eq!(clear_cache(&paths).unwrap(), size);
    assert_eq!(cache_bytes(&paths), 0);
    assert!(!pack.exists() && paths.thumbs_dir().is_dir());
    assert_eq!(read(paths.thumbs_dir().join("my.jpg")), "original");
    assert_eq!(clear_cache(&paths).unwrap(), 0, "nothing left to do");
    assert_eq!(read(paths.library_db_path()), "albums");
    assert_eq!(read(paths.logs_dir().join("albumen.log")), "log");
    assert!(paths.config_path().is_file() && paths.poison_journal_path().is_file());
}

#[test]
fn reset_only_clears_the_active_library_and_preserves_originals_and_parked_data() {
    for portable in [true, false] {
        let place = Place::new();
        let mut paths = place.mode(portable);
        let parked = place.fill(!portable);
        let custom = place.user.join("shared");
        paths.cache_dir = custom.clone();
        paths.custom_cache_active = true;
        paths.unused_data = Some(parked.data_dir.clone());
        paths.ensure_dirs().unwrap();
        let media = custom.join("pictures");
        let original = media.join("original.jpg");
        write(&original, "unchanged");
        write(&custom.join("thumbs/other.jpg"), "keep");
        write(&custom.join("thumbs/grid-1234.pack"), "unrelated");
        write(&custom.join("thumbs/grid-0001.pack"), "ABPKtest");
        write(&custom.join("logs/albumen.log"), "log");
        let settings = AppSettings {
            library_roots: vec![media],
            custom_cache_dir: Some(custom.clone()),
            ..Default::default()
        };
        save_settings(&paths.config_path(), &settings).unwrap();
        drop(albumen_db::LibraryDb::open(&paths.library_db_path(), &paths.backups_dir()).unwrap());
        drop(albumen_db::IndexDb::open(&paths.index_db_path()).unwrap());
        let receipt = Receipt {
            data: parked.data_dir.clone(),
            cache: None,
            marker: None,
            files: Default::default(),
        };
        write(
            &paths.data_dir.join(RECEIPT),
            &toml::to_string(&receipt).unwrap(),
        );
        assert!(was_moved_from(&paths.data_dir, &parked.data_dir));
        let lock = File::options()
            .read(true)
            .write(true)
            .open(paths.config_path())
            .unwrap();
        lock.lock().unwrap();
        assert!(reset_app(&paths).is_err());
        assert!(paths.library_db_path().is_file() && paths.index_db_path().is_file());
        drop(lock);
        assert!(clear_cache(&paths).unwrap() > 0);
        assert!(paths.library_db_path().is_file() && paths.config_path().is_file());
        assert!(original.is_file() && custom.join("thumbs/other.jpg").is_file());
        drop(albumen_db::IndexDb::open(&paths.index_db_path()).unwrap());
        write(&custom.join("thumbs/grid-0001.pack"), "ABPKtest");
        reset_app(&paths).unwrap();
        assert!(!paths.config_path().exists() && !paths.library_db_path().exists());
        assert!(!paths.index_db_path().exists() && !custom.join("thumbs/grid-0001.pack").exists());
        assert_eq!(read(custom.join("thumbs/grid-1234.pack")), "unrelated");
        assert_eq!(read(custom.join("thumbs/other.jpg")), "keep");
        assert_eq!(read(original), "unchanged");
        assert_eq!(read(place.exe_dir.join("albumen.exe")), "program");
        assert_eq!(read(parked.library_db_path()), "albums");
        assert!(!paths.data_dir.join(RECEIPT).exists());
        assert_eq!(place.start().is_portable, portable);
        assert!(
            crate::settings::load_settings(&place.start().config_path())
                .unwrap()
                .was_missing
        );
    }
}

#[test]
fn reset_refuses_unrecognized_databases_or_redirected_cache_folders() {
    let place = Place::new();
    let paths = place.mode(false);
    paths.ensure_dirs().unwrap();
    write(&paths.index_db_path(), "unrelated");
    assert!(reset_app(&paths).is_err());
    assert_eq!(read(paths.index_db_path()), "unrelated");
    #[cfg(unix)]
    {
        fs::remove_file(paths.index_db_path()).unwrap();
        fs::remove_dir(paths.thumbs_dir()).unwrap();
        std::os::unix::fs::symlink(&place.exe_dir, paths.thumbs_dir()).unwrap();
        write(&place.exe_dir.join("grid-0001.pack"), "ABPKredirected");
        assert!(reset_app(&paths).is_err());
        assert_eq!(read(place.exe_dir.join("grid-0001.pack")), "ABPKredirected");
    }
}
