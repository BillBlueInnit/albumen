//! Keeps the library up to date on a thread of its own.
//!
//! The last known library is shown at once. Scans replace it step by step, so photos
//! appear while the rest is still being read. Between scans the thread sleeps, and with
//! it the index is closed.
#![forbid(unsafe_code)]

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use albumen_model::{self as model, VolumeId};
use albumen_scan::{
    DirReader, DirectoryWatcher, DirtyNotification, ScanRules, SelfWriteSuppressor, VolumeTracker,
};

use super::snapshot::reachable_volumes;
use super::{CoreEvent, SharedState};
use crate::engine::tidy::LEAST_WASTE;
use crate::engine::{BuildCounts, Pace, ScanScope, clear_missing_codecs, step_aside};
use crate::settings::AutoScanSetting;
use crate::{EngineConfig, EngineError, EnginePaths, HeadlessEngine};

/// Changes that arrive within this time are handled by one scan.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(700);
/// The first pictures of a scan appear quickly, later ones in larger steps.
const FIRST_UPDATE: Duration = Duration::from_millis(400);
const UPDATE_INTERVAL: Duration = Duration::from_millis(1500);
/// How often to look for a folder that is gone, such as one on a drive that was unplugged.
const RETURN_CHECK: Duration = Duration::from_secs(3);
/// A few new files are read quietly. For more, somebody is likely waiting.
const QUIET_FILES: usize = 64;
/// New thumbnails after which the packs are looked through for old ones.
const TIDY_AFTER: usize = 1000;
/// After an update, all thumbnails are made again. Every so many, about 130 MB, the packs that
/// are not needed any more go away, so that a large library does not take up twice the space.
const SWEEP_AFTER: usize = 4000;

/// Where a library is stored and which folders it shows.
#[derive(Debug, Clone)]
pub struct LibraryConfig {
    pub paths: EnginePaths,
    pub folders: LibraryFolders,
}

impl LibraryFolders {
    /// One explicit rebuild on reopen. Never start a second scan or enable
    /// watchers for someone who disabled automatic scanning.
    pub fn rebuild_once(&mut self) {
        if self.auto_scan == AutoScanSetting::Off {
            self.auto_scan = AutoScanSetting::Startup;
        }
    }
}

/// The folders of a library and how it follows changes in them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryFolders {
    /// Explicit consent is required independently of an empty roots list.
    pub all_local_disks: bool,
    pub roots: Vec<PathBuf>,
    /// What to leave out in them.
    pub rules: ScanRules,
    pub auto_scan: AutoScanSetting,
}

#[derive(Debug)]
pub(super) enum Request {
    /// The user asked for it.
    Scan(ScanScope),
    /// Something changed in a watched folder.
    Changed(ScanScope),
    Configure(LibraryFolders),
    /// A folder that was gone is there again.
    Returned,
    Stop,
}

pub(super) struct Service {
    pub(super) paths: EnginePaths,
    pub(super) folders: LibraryFolders,
    pub(super) shared: Arc<SharedState>,
    pub(super) discover: Box<dyn Fn() -> crate::disks::Disks + Send>,
    pub(super) requests: Sender<Request>,
    /// Folders that should be watched but are gone.
    pub(super) away: Arc<Mutex<HashSet<PathBuf>>>,
    /// Thumbnails that were made since the packs were last looked through. More than any limit at
    /// the start, as nobody counted the files that were deleted before.
    pub(super) made_since_tidy: Cell<usize>,
}

/// Requests that arrived together and are answered by one scan.
#[derive(Default)]
struct Work {
    scope: ScanScope,
    /// The user is waiting for the result.
    asked: bool,
    folders: Option<LibraryFolders>,
    returned: bool,
}

impl Work {
    /// Returns `None` when the library closes.
    fn collect(first: Request, inbox: &Receiver<Request>) -> Option<Self> {
        let mut work = Self::default();
        let mut next = Some(first);
        while let Some(request) = next {
            match request {
                Request::Scan(scope) => {
                    work.asked = true;
                    work.add(scope);
                }
                Request::Changed(scope) => work.add(scope),
                Request::Configure(folders) => work.folders = Some(folders),
                Request::Returned => work.returned = true,
                Request::Stop => return None,
            }
            next = inbox.try_recv().ok();
        }
        Some(work)
    }

    fn add(&mut self, scope: ScanScope) {
        self.scope.full |= scope.full;
        self.scope.changed.extend(scope.changed);
    }
}

pub(super) fn should_skip_reconfigure(
    previous: &LibraryFolders,
    next: &LibraryFolders,
    asked: bool,
) -> bool {
    !asked
        && next.auto_scan == AutoScanSetting::Off
        && previous.rules == next.rules
        && ((previous.roots == next.roots && previous.all_local_disks == next.all_local_disks)
            || (previous.all_local_disks && next.all_local_disks))
}

impl Service {
    pub(super) fn run(mut self, inbox: &Receiver<Request>) {
        if self.shutting_down() {
            return;
        }
        self.resolve_disks();
        if self.shutting_down() {
            return;
        }
        if self.show_last_known().is_err() {
            self.emit(CoreEvent::LibraryFailed);
        }
        if self.shutting_down() {
            return;
        }
        // Watch first, so that changes during the first scan are not missed.
        let mut watchers = self.watch();
        if self.folders.auto_scan == AutoScanSetting::Off {
            self.emit(CoreEvent::ScanFinished { incomplete: false });
        } else {
            self.scan(&ScanScope::default(), true);
        }
        while !self.shutting_down()
            && let Some(request) = self.next(inbox)
        {
            let Some(mut work) = Work::collect(request, inbox) else {
                return;
            };
            if let Some(folders) = work.folders.take() {
                self.shared
                    .interrupt
                    .store(self.shutting_down(), Ordering::Release);
                let previous = std::mem::replace(&mut self.folders, folders);
                self.resolve_disks();
                if self.shutting_down() {
                    return;
                }
                drop(watchers);
                watchers = self.watch();
                if should_skip_reconfigure(&previous, &self.folders, work.asked) {
                    self.emit(CoreEvent::ScanFinished { incomplete: false });
                    continue;
                }
                work.asked = true;
            } else if work.returned {
                drop(watchers);
                watchers = self.watch();
            }
            self.resolve_disks();
            self.scan(&work.scope, work.asked);
        }
    }

    fn resolve_disks(&mut self) {
        if self.folders.all_local_disks {
            self.folders.roots = (self.discover)().roots;
        }
    }

    /// Waits for something to do. Nothing announces that a drive was plugged in again or
    /// that a server can be reached, so folders that are gone are looked for.
    fn next(&self, inbox: &Receiver<Request>) -> Option<Request> {
        if self.folders.all_local_disks && self.folders.auto_scan == AutoScanSetting::Live {
            // Never attach recursive watchers above protected or network
            // mount boundaries. Watch mount changes and periodically reconcile.
            let started = Instant::now();
            loop {
                match inbox.recv_timeout(Duration::from_secs(30)) {
                    Ok(request) => return Some(request),
                    Err(RecvTimeoutError::Disconnected) => return None,
                    Err(RecvTimeoutError::Timeout) => {
                        if started.elapsed() >= Duration::from_secs(600)
                            || (self.discover)().roots != self.folders.roots
                        {
                            return Some(Request::Returned);
                        }
                    }
                }
            }
        }
        loop {
            if self.away().is_empty() {
                return inbox.recv().ok();
            }
            match inbox.recv_timeout(RETURN_CHECK) {
                Ok(request) => return Some(request),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {
                    if self.away().iter().any(|root| root.is_dir()) {
                        return Some(Request::Returned);
                    }
                }
            }
        }
    }

    fn away(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.away.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn watch(&self) -> Vec<DirectoryWatcher> {
        self.away().clear();
        if self.folders.all_local_disks || self.folders.auto_scan != AutoScanSetting::Live {
            return Vec::new();
        }
        let mut watched = HashSet::new();
        let start = |root: &PathBuf| {
            let Ok(real_root) = albumen_scan::resolve_user_root(root) else {
                self.away().insert(root.clone());
                return None;
            };
            if crate::paths::is_drive(&real_root) || !watched.insert(real_root.clone()) {
                return None;
            }
            let requests = self.requests.clone();
            let (root_path, away) = (root.clone(), self.away.clone());
            let suppressor = Arc::new(SelfWriteSuppressor::new());
            let (rules, watched_root) = (self.folders.rules.clone(), real_root.clone());
            DirectoryWatcher::start(&real_root, suppressor, WATCH_DEBOUNCE, move |change| {
                let mut scope = ScanScope::default();
                match change {
                    DirtyNotification::Paths(mut paths) => {
                        paths.retain(|path| !rules.leaves_out(&watched_root, path));
                        if paths.is_empty() {
                            return;
                        }
                        for path in paths {
                            scope.changed.extend(path.parent().map(PathBuf::from));
                            scope.changed.insert(path);
                        }
                    }
                    DirtyNotification::OverflowFullRescan => scope.full = true,
                    DirtyNotification::RootOffline => {
                        let mut away = away.lock().unwrap_or_else(PoisonError::into_inner);
                        away.insert(root_path.clone());
                    }
                }
                let _ = requests.send(Request::Changed(scope));
            })
            .ok()
        };
        self.folders.roots.iter().filter_map(start).collect()
    }

    fn shutting_down(&self) -> bool {
        self.shared.shutdown_flag.load(Ordering::Acquire)
    }

    /// Whether the running scan was overtaken by a request that needs another one.
    fn stopping(&self) -> bool {
        self.shared.interrupt.load(Ordering::Acquire)
    }

    fn emit(&self, event: CoreEvent) {
        self.shared.emit(event, None);
    }

    fn open_engine(&self) -> Result<HeadlessEngine, EngineError> {
        HeadlessEngine::open(EngineConfig::new(self.paths.clone()))
    }

    /// The folders whose photos are shown. With all local disks, that includes the drives
    /// that were found before and are not there now.
    fn configured(&self, engine: &HeadlessEngine) -> Result<HashSet<PathBuf>, EngineError> {
        if self.folders.all_local_disks {
            let mut folders: HashSet<PathBuf> = self.folders.roots.iter().cloned().collect();
            let volumes = engine.read_index(|index| index.list_volumes())?;
            folders.extend(volumes.iter().filter(|v| is_away(v)).map(mount_of));
            return Ok(folders);
        }
        if self.folders.roots.is_empty() {
            return Ok(HashSet::new());
        }
        let mut folders: HashSet<PathBuf> = self
            .folders
            .roots
            .iter()
            .filter_map(|root| resolve_custom_root_or_lexical(root))
            .collect();
        let resolved_roots: HashSet<PathBuf> = folders.iter().map(|root| spelled(root)).collect();
        let volumes = engine.read_index(|index| index.list_volumes())?;
        let exact_mounts: HashSet<PathBuf> =
            volumes.iter().map(|v| spelled(&mount_of(v))).collect();
        let mut claimed_targets = HashSet::new();
        // Match a pre-existing symlink-keyed volume row before the first rescan (or while
        // its target drive is offline) without showing duplicates once a real row exists.
        for volume in volumes {
            let vol_path = mount_of(&volume);
            if resolved_roots.contains(&spelled(&vol_path)) {
                folders.insert(vol_path);
                continue;
            }
            if let Some(target) = resolve_custom_root_or_lexical(&vol_path).map(|p| spelled(&p))
                && resolved_roots.contains(&target)
                && !exact_mounts.contains(&target)
                && claimed_targets.insert(target)
            {
                folders.insert(vol_path);
            }
        }
        Ok(folders)
    }

    /// Publishes what the index says without looking at the folders.
    fn show_last_known(&self) -> Result<(), EngineError> {
        let engine = self.open_engine()?;
        engine.retry_videos()?;
        let configured = self.configured(&engine)?;
        let online = engine.read_index(|index| reachable_volumes(index, &configured))?;
        self.publish(&engine, &online)?;
        engine.shutdown()
    }

    fn publish(
        &self,
        engine: &HeadlessEngine,
        online: &HashSet<VolumeId>,
    ) -> Result<(), EngineError> {
        let configured = self.configured(engine)?;
        let mut visible = self.shared.lock_visible();
        visible.online.clone_from(online);
        visible.configured = configured;
        let changed = engine.read_index(|index| {
            engine
                .read_library(|library| Ok(self.shared.publish(&visible, index, library)))
                .unwrap_or(Ok(false))
        })?;
        drop(visible);
        if changed {
            self.emit(CoreEvent::LibraryChanged);
        }
        Ok(())
    }

    /// Takes back the space of thumbnails that are not needed any more. Whether that succeeds
    /// makes no difference to anybody, and the next time will do.
    fn tidy(&self) -> Result<(), EngineError> {
        let _guard = step_aside();
        let engine = self.open_engine()?;
        let mut moves = true;
        while moves && !self.stopping() {
            moves = engine.compact_packs(LEAST_WASTE, &self.shared.interrupt)?;
            if moves {
                let configured = self.configured(&engine)?;
                let online = engine.read_index(|index| reachable_volumes(index, &configured))?;
                self.publish(&engine, &online)?;
            }
            self.remove_unused_packs(&engine, engine.current_pack()?)?;
        }
        engine.shutdown()
    }

    fn remove_unused_packs(
        &self,
        engine: &HeadlessEngine,
        first: model::PackId,
    ) -> Result<(), EngineError> {
        let removed = engine.remove_unused_packs(first)?;
        if let Some(thumbs) = &self.shared.thumbs {
            thumbs.packs.close(&removed);
        }
        Ok(())
    }

    fn scan(&self, scope: &ScanScope, asked: bool) {
        if self.stopping() {
            return;
        }
        self.emit(CoreEvent::ScanProgress { done: 0, total: 0 });
        match self.try_scan(scope, asked) {
            Ok(_) | Err(_) if self.stopping() => {}
            Ok(incomplete) => {
                self.emit(CoreEvent::ScanFinished { incomplete });
                if self.made_since_tidy.get() >= TIDY_AFTER {
                    let _ = self.tidy();
                    // If it failed, as on a full disk, trying again at once would not help.
                    if !self.stopping() {
                        self.made_since_tidy.set(0);
                    }
                }
            }
            Err(_) => self.emit(CoreEvent::LibraryFailed),
        }
    }

    /// Returns whether some folders could not be read.
    fn try_scan(&self, scope: &ScanScope, asked: bool) -> Result<bool, EngineError> {
        if !self.folders.all_local_disks && self.folders.roots.is_empty() {
            // Publish the empty selection without retiring offline volumes or favorites.
            let engine = self.open_engine()?;
            self.publish(&engine, &HashSet::new())?;
            engine.shutdown()?;
            return Ok(false);
        }
        if asked {
            // A codec may have been installed since the last scan.
            clear_missing_codecs();
        }
        let engine = self.open_engine()?;
        let stop = &self.shared.interrupt;
        let mut incomplete = false;
        let mut roots = Vec::new();
        let disks = self.folders.all_local_disks.then(&self.discover);
        if self.stopping() {
            return engine.shutdown().map(|()| incomplete);
        }
        if disks.is_some() && self.folders.roots.is_empty() {
            incomplete = true;
        }
        let mut seen_roots = HashSet::new();
        let mut online_paths = HashSet::new();
        for root in &self.folders.roots {
            if let Some(disks) = &disks {
                if !disks.roots.contains(root) {
                    incomplete = true;
                    continue;
                }
                let reader = disks.reader(root, &self.paths);
                let usable = root.is_absolute()
                    && root.is_dir()
                    && crate::albums::safe_ancestors(&root.join("entry"));
                let reader = (&reader as &dyn DirReader, &self.folders.rules);
                match usable.then(|| engine.index_root(root, scope, stop, reader)) {
                    Some(Ok(indexed)) => {
                        incomplete |= indexed.stats.dirs_errored != 0;
                        roots.push(indexed);
                    }
                    _ => incomplete = true,
                }
            } else {
                let Ok(real_root) = albumen_scan::resolve_user_root(root) else {
                    incomplete = true;
                    continue;
                };
                if !seen_roots.insert(real_root.clone()) {
                    continue;
                }
                let usable = crate::albums::safe_ancestors(&real_root.join("entry"));
                // Selecting a drive explicitly still has the same protected
                // directories and mount boundaries as selecting all drives.
                let local;
                let disk;
                let reader: &dyn DirReader = if crate::paths::is_drive(&real_root) {
                    local = (self.discover)();
                    if !local.roots.contains(&real_root) {
                        incomplete = true;
                        continue;
                    }
                    disk = local.reader(&real_root, &self.paths);
                    &disk
                } else {
                    &albumen_scan::PlatformDirReader
                };
                let reader = (reader, &self.folders.rules);
                match usable.then(|| engine.index_root(&real_root, scope, stop, reader)) {
                    Some(Ok(indexed)) => {
                        incomplete |= indexed.stats.dirs_errored != 0;
                        online_paths.insert(spelled(&real_root));
                        roots.push(indexed);
                    }
                    _ => incomplete = true,
                }
            }
            if self.stopping() {
                return engine.shutdown().map(|()| incomplete);
            }
        }
        let online: HashSet<VolumeId> = roots.iter().map(|root| root.volume_id).collect();
        let configured = self.configured(&engine)?;
        let resolved_configured: HashSet<PathBuf> = if self.folders.all_local_disks {
            HashSet::new()
        } else {
            self.folders
                .roots
                .iter()
                .filter_map(|r| resolve_custom_root_or_lexical(r))
                .map(|r| spelled(&r))
                .collect()
        };
        for volume in engine.read_index(|reader| reader.list_volumes())? {
            if !online.contains(&volume.id) {
                let removed = if self.folders.all_local_disks {
                    false
                } else {
                    let vol_path = PathBuf::from(&volume.mount_point);
                    let vol_resolved =
                        resolve_custom_root_or_lexical(&vol_path).map(|path| spelled(&path));
                    let superseded = vol_resolved
                        .as_ref()
                        .is_some_and(|p| online_paths.contains(p));
                    let still_configured = !superseded
                        && (configured.contains(&vol_path)
                            || vol_resolved
                                .as_ref()
                                .is_some_and(|p| resolved_configured.contains(p)));
                    !still_configured
                };
                engine.deactivate_root(volume.id, removed)?;
            }
        }
        let pair = || {
            online
                .iter()
                .try_for_each(|&volume| engine.pair_live_photos(volume))
        };
        pair()?;
        self.publish(&engine, &online)?;

        let mut pending = 0;
        for root in &roots {
            pending += engine.read_index(|reader| reader.pending_count(root.volume_id))?;
        }
        let pace = if asked || pending > QUIET_FILES {
            Pace::Fast
        } else {
            Pace::Quiet
        };
        let mut next_update = Instant::now() + FIRST_UPDATE;
        let mut next_sweep = SWEEP_AFTER;
        let first_new = engine.current_pack()?;
        let counts = engine.build_pending(&roots, pace, stop, &mut |counts: &BuildCounts| {
            self.emit(CoreEvent::ScanProgress {
                done: counts.done(),
                total: counts.total,
            });
            let started = Instant::now();
            if !self.stopping() && started >= next_update && counts.done() < counts.total {
                let published = pair().and_then(|()| self.publish(&engine, &online));
                if published.is_ok() && counts.built >= next_sweep {
                    let _ = self.remove_unused_packs(&engine, first_new);
                    next_sweep = counts.built + SWEEP_AFTER;
                }
                // Stay well below the cost of the scan, however large the library is.
                next_update = Instant::now() + UPDATE_INTERVAL.max(started.elapsed() * 8);
            }
        })?;
        let made = self.made_since_tidy.get().saturating_add(counts.built);
        self.made_since_tidy.set(made);
        if self.stopping() {
            return engine.shutdown().map(|()| incomplete);
        }
        pair()?;
        self.publish(&engine, &online)?;
        engine.shutdown()?;
        Ok(incomplete)
    }
}

fn resolve_custom_root_or_lexical(root: &Path) -> Option<PathBuf> {
    if let Ok(real) = albumen_scan::resolve_user_root(root) {
        return Some(real);
    }
    // Only what is there has a real name. A folder that is away keeps the last part as it is
    // written, but on Windows, the rest of the path may be spelled with short names.
    let written = albumen_scan::resolve_path_lexical(root)?;
    let real = written.ancestors().skip(1).find_map(|above| {
        let real = albumen_scan::resolve_user_root(above).ok()?;
        Some(real.join(written.strip_prefix(above).ok()?))
    });
    Some(real.unwrap_or(written))
}

/// Two spellings of one folder are the same here, so that a drive that is away is found again.
fn spelled(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn mount_of(volume: &model::VolumeInfo) -> PathBuf {
    PathBuf::from(&volume.mount_point)
}

/// Whether the drive of `volume` is not where it was. A folder that was chosen by itself
/// before is still there, and its photos are found on the disk around it.
pub(super) fn is_away(volume: &model::VolumeInfo) -> bool {
    let path = mount_of(volume);
    path.is_absolute()
        && !(path.is_dir()
            && VolumeTracker::resolve_root(&path)
                .is_ok_and(|now| now.volume_key == volume.volume_key))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    mod unix {
        use super::super::*;
        use crate::grid::{CoreCommand, CoreHandle, LibraryEdit};
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc::Receiver;

        const TEST_TIMEOUT: Duration = Duration::from_secs(10);

        fn make_jpeg(w: u32, h: u32) -> Vec<u8> {
            let rgba: Vec<u8> = (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .flat_map(|(x, y)| [(x * 7) as u8, (y * 5) as u8, 160, 255])
                .collect();
            albumen_thumb::encode_srgb_jpeg(w, h, &rgba, 82).unwrap()
        }

        fn write_bytes(path: &Path, bytes: &[u8]) {
            use std::io::Write;
            let mut f = fs::File::create(path).unwrap();
            f.write_all(bytes).unwrap();
            f.sync_all().unwrap();
        }

        fn wait_for_scan(handle: &mut CoreHandle, events: &Receiver<CoreEvent>) -> bool {
            loop {
                match events.recv_timeout(TEST_TIMEOUT).unwrap() {
                    CoreEvent::ScanFinished { incomplete } => {
                        handle.refresh();
                        return incomplete;
                    }
                    CoreEvent::LibraryFailed => panic!("library failed"),
                    _ => {}
                }
            }
        }

        fn wait_for_edit(handle: &mut CoreHandle, events: &Receiver<CoreEvent>) {
            loop {
                if let CoreEvent::EditFinished(report) = events.recv_timeout(TEST_TIMEOUT).unwrap()
                {
                    assert!(report.result.is_ok());
                    handle.refresh();
                    return;
                }
            }
        }

        fn cfg(paths: &EnginePaths, roots: &[&Path], auto_scan: AutoScanSetting) -> LibraryConfig {
            LibraryConfig {
                paths: paths.clone(),
                folders: LibraryFolders {
                    all_local_disks: false,
                    roots: roots.iter().map(|p| p.to_path_buf()).collect(),
                    auto_scan,
                    ..Default::default()
                },
            }
        }

        #[test]
        fn symlinked_root_ancestor_dedup_and_interior_symlinks() {
            let tmp_dir = tempfile::tempdir().unwrap();
            let tmp = tmp_dir.path().canonicalize().unwrap();
            let real_parent = tmp.join("real-parent");
            let real_root = real_parent.join("photos");
            let outside = tmp.join("outside");
            fs::create_dir_all(&real_root).unwrap();
            fs::create_dir_all(&outside).unwrap();
            write_bytes(&real_root.join("ok.jpg"), &make_jpeg(32, 24));
            write_bytes(&outside.join("secret.jpg"), &make_jpeg(32, 24));

            // Interior symlinks must stay unfollowed during scanning.
            symlink(&outside, real_root.join("ext_dir")).unwrap();
            symlink(outside.join("secret.jpg"), real_root.join("ext.jpg")).unwrap();
            symlink(&real_root, real_root.join("loop_dir")).unwrap();
            symlink(
                real_root.join("missing.jpg"),
                real_root.join("dangling.jpg"),
            )
            .unwrap();

            // Both symlinked root and symlinked ancestor, plus a relative symlink chain.
            let ancestor_link = tmp.join("ancestor-link");
            symlink(&real_parent, &ancestor_link).unwrap();
            let direct_link = tmp.join("photos-link");
            symlink(Path::new("real-parent/photos"), &direct_link).unwrap();
            let chained_link = tmp.join("chain-link");
            symlink(&direct_link, &chained_link).unwrap();

            let paths = EnginePaths::new(tmp.join("data"), tmp.join("cache"));
            let via_ancestor = ancestor_link.join("photos");
            let (mut handle, events) = CoreHandle::start_library(cfg(
                &paths,
                &[&via_ancestor, &direct_link, &chained_link, &real_root],
                AutoScanSetting::Live,
            ));
            assert!(!wait_for_scan(&mut handle, &events));
            assert_eq!(handle.item_count(), 1);
            assert_eq!(handle.item_by_index(0).unwrap().filename, "ok.jpg");
            assert_eq!(handle.local_path(0), Some(real_root.join("ok.jpg")));

            // Verify duplicate `[link, real]` roots produced only one volume row.
            let reader = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
            let volumes = reader.list_volumes().unwrap();
            assert_eq!(volumes.len(), 1);
            assert_eq!(PathBuf::from(&volumes[0].mount_point), real_root);
            drop(reader);

            // Mark favorite and verify live watcher picks up a new file through the symlink.
            let id = handle.item_by_index(0).unwrap().id;
            handle.send(CoreCommand::Edit(LibraryEdit::SetFavorite {
                items: vec![id],
                favorite: true,
            }));
            wait_for_edit(&mut handle, &events);
            write_bytes(&real_root.join("added.jpg"), &make_jpeg(24, 24));
            if !cfg!(target_os = "linux") {
                // Folders are not watched on macOS.
                handle.send(CoreCommand::Rescan(ScanScope {
                    full: true,
                    ..ScanScope::default()
                }));
            }
            assert!(!wait_for_scan(&mut handle, &events));
            assert_eq!(handle.item_count(), 2);
            handle.shutdown();

            // Reopen with only chained symlink; favorite still matches.
            let (mut reopened, events) =
                CoreHandle::start_library(cfg(&paths, &[&chained_link], AutoScanSetting::Startup));
            assert!(!wait_for_scan(&mut reopened, &events));
            assert_eq!(reopened.item_count(), 2);
            let fav_count = (0..reopened.item_count())
                .filter(|&i| reopened.item_by_index(i).unwrap().is_favorite)
                .count();
            assert_eq!(fav_count, 1);
            reopened.shutdown();
        }

        #[test]
        fn legacy_symlink_index_row_shows_before_rescan_and_retires_without_duplicates() {
            let tmp_dir = tempfile::tempdir().unwrap();
            let tmp = tmp_dir.path().canonicalize().unwrap();
            let real_root = tmp.join("real");
            let link_root = tmp.join("link");
            fs::create_dir_all(&real_root).unwrap();
            symlink(&real_root, &link_root).unwrap();
            let img = make_jpeg(32, 24);
            write_bytes(&real_root.join("keep.jpg"), &img);
            let hash = albumen_scan::hash_bytes(&img);

            let paths = EnginePaths::new(tmp.join("data"), tmp.join("cache"));
            let mut idx = albumen_db::IndexDb::open(&paths.index_db_path())
                .unwrap()
                .db;
            let legacy_vol = idx
                .upsert_volume(
                    &format!("path:{}", link_root.display()),
                    link_root.to_str().unwrap(),
                    None,
                    1000,
                    true,
                )
                .unwrap();
            idx.upsert_items(&[model::ItemRecord {
                entry: model::MediaEntry {
                    id: model::FileId(0),
                    content_hash: Some(hash),
                    volume_id: legacy_vol,
                    kind: model::MediaKind::Image,
                    time: model::DualTime {
                        local_wall_ms: 1000,
                        utc_sort_ms: 1000,
                        tz_offset_min: Some(0),
                        source: model::TimeSource::FileMtime,
                    },
                    width: Some(32),
                    height: Some(24),
                    orientation: model::Orientation::IDENTITY,
                    status: model::FileStatus::Online,
                    is_cloud_placeholder: false,
                },
                rel_path: "keep.jpg".to_owned(),
                file_size: img.len() as u64,
                mtime_ns: 1_000_000_000,
                format: model::ImageFormat::Jpeg,
                grid_thumb: None,
                preview_thumb: None,
            }])
            .unwrap();
            drop(idx);
            let mut lib =
                albumen_db::LibraryDb::open(&paths.library_db_path(), &paths.backups_dir())
                    .unwrap();
            lib.set_favorite(hash, true, 10).unwrap();
            drop(lib);

            // Before first rescan (`AutoScanSetting::Off`), legacy row is still visible with favorite.
            let (mut off, events) =
                CoreHandle::start_library(cfg(&paths, &[&link_root], AutoScanSetting::Off));
            assert!(!wait_for_scan(&mut off, &events));
            assert_eq!(off.item_count(), 1);
            assert!(off.item_by_index(0).unwrap().is_favorite);
            off.shutdown();

            // Once scanned, legacy row is cleanly retired and replaced by canonical row (no duplicate).
            let (mut live, events) =
                CoreHandle::start_library(cfg(&paths, &[&link_root], AutoScanSetting::Startup));
            assert!(!wait_for_scan(&mut live, &events));
            assert_eq!(live.item_count(), 1);
            assert!(live.item_by_index(0).unwrap().is_favorite);
            assert_eq!(live.local_path(0), Some(real_root.join("keep.jpg")));
            live.shutdown();

            let reader = albumen_db::open_index_reader(&paths.index_db_path()).unwrap();
            let volumes = reader.list_volumes().unwrap();
            assert_eq!(volumes.len(), 1);
            assert_eq!(PathBuf::from(&volumes[0].mount_point), real_root);
        }

        #[test]
        fn unplugged_symlinked_root_stays_offline_and_invalid_roots_are_rejected() {
            let tmp_dir = tempfile::tempdir().unwrap();
            let tmp = tmp_dir.path().canonicalize().unwrap();
            let real_root = tmp.join("usb");
            let unplugged = tmp.join("usb-unplugged");
            let link_root = tmp.join("usb-link");
            fs::create_dir_all(&real_root).unwrap();
            symlink(&real_root, &link_root).unwrap();
            write_bytes(&real_root.join("trip.jpg"), &make_jpeg(32, 24));

            let paths = EnginePaths::new(tmp.join("data"), tmp.join("cache"));
            let (mut first, events) =
                CoreHandle::start_library(cfg(&paths, &[&link_root], AutoScanSetting::Startup));
            assert!(!wait_for_scan(&mut first, &events));
            assert_eq!(first.item_count(), 1);
            let original_id = first.item_by_index(0).unwrap().id;
            first.shutdown();

            // Unplug target behind the symlink: volume MUST stay offline, not retired.
            fs::rename(&real_root, &unplugged).unwrap();
            let (mut offline, events) =
                CoreHandle::start_library(cfg(&paths, &[&link_root], AutoScanSetting::Startup));
            assert!(wait_for_scan(&mut offline, &events));
            assert_eq!(offline.item_count(), 1);
            let offline_item = offline.item_by_index(0).unwrap();
            assert_eq!(offline_item.id, original_id);
            assert!(offline_item.is_offline);
            offline.shutdown();

            // Reconnect target: same volume ID comes back online.
            fs::rename(&unplugged, &real_root).unwrap();
            let (mut back, events) =
                CoreHandle::start_library(cfg(&paths, &[&link_root], AutoScanSetting::Startup));
            assert!(!wait_for_scan(&mut back, &events));
            let restored = back.item_by_index(0).unwrap();
            assert_eq!(restored.id, original_id);
            assert!(!restored.is_offline);
            back.shutdown();

            // Symlink loop, dangling symlink, symlink-to-file, relative, and `..` roots fail cleanly.
            let loop_a = tmp.join("loop-a");
            let loop_b = tmp.join("loop-b");
            symlink(&loop_b, &loop_a).unwrap();
            symlink(&loop_a, &loop_b).unwrap();
            let dangling = tmp.join("dangling");
            symlink(tmp.join("nowhere"), &dangling).unwrap();
            let file_target = tmp.join("photo.jpg");
            write_bytes(&file_target, &make_jpeg(8, 8));
            let file_link = tmp.join("file-link");
            symlink(&file_target, &file_link).unwrap();
            let parent_seg = tmp.join("real").join("..").join("usb");
            let rel = PathBuf::from("relative-folder");

            let bad_paths = EnginePaths::new(tmp.join("bad-data"), tmp.join("bad-cache"));
            let (mut bad, events) = CoreHandle::start_library(cfg(
                &bad_paths,
                &[&loop_a, &dangling, &file_link, &parent_seg, &rel],
                AutoScanSetting::Startup,
            ));
            assert!(wait_for_scan(&mut bad, &events));
            assert_eq!(bad.item_count(), 0);
            bad.shutdown();
        }
    }
}
