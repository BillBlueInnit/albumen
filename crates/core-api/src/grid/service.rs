//! Keeps the library up to date on a thread of its own.
//!
//! The last known library is shown at once. Scans replace it step by step, so photos
//! appear while the rest is still being read. Between scans the thread sleeps, and with
//! it the index is closed.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use albumen_model::{self as model, VolumeId};
use albumen_scan::{DirectoryWatcher, DirtyNotification, SelfWriteSuppressor, VolumeTracker};

use super::snapshot::reachable_volumes;
use super::{CoreEvent, SharedState};
use crate::engine::{BuildCounts, Pace, ScanScope};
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

/// Where a library is stored and which folders it shows.
#[derive(Debug, Clone)]
pub struct LibraryConfig {
    pub paths: EnginePaths,
    pub folders: LibraryFolders,
}

/// The folders of a library and how it follows changes in them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryFolders {
    /// Explicit consent is required independently of an empty roots list.
    pub all_local_disks: bool,
    pub roots: Vec<PathBuf>,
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
    pub(super) events: SyncSender<CoreEvent>,
    pub(super) requests: Sender<Request>,
    /// Folders that should be watched but are gone.
    pub(super) away: Arc<Mutex<HashSet<PathBuf>>>,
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
        && ((previous.roots == next.roots && previous.all_local_disks == next.all_local_disks)
            || (previous.all_local_disks && next.all_local_disks))
}

impl Service {
    pub(super) fn run(mut self, inbox: &Receiver<Request>) {
        self.resolve_disks();
        if self.show_last_known().is_err() {
            self.emit(CoreEvent::LibraryFailed);
        }
        // Watch first, so that changes during the first scan are not missed.
        let mut watchers = self.watch();
        if self.folders.auto_scan == AutoScanSetting::Off {
            self.emit(CoreEvent::ScanFinished { incomplete: false });
        } else {
            self.scan(&ScanScope::default(), true);
        }
        while let Some(request) = self.next(inbox) {
            let Some(mut work) = Work::collect(request, inbox) else {
                return;
            };
            if let Some(folders) = work.folders.take() {
                self.shared
                    .interrupt
                    .store(self.shutting_down(), Ordering::Release);
                let previous = std::mem::replace(&mut self.folders, folders);
                self.resolve_disks();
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
            self.folders.roots = crate::disks::Disks::discover().roots;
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
                            || crate::disks::Disks::discover().roots != self.folders.roots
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
        let start = |root: &PathBuf| {
            if !root.is_dir() {
                self.away().insert(root.clone());
                return None;
            }
            let requests = self.requests.clone();
            let (root_path, away) = (root.clone(), self.away.clone());
            let suppressor = Arc::new(SelfWriteSuppressor::new());
            DirectoryWatcher::start(root, suppressor, WATCH_DEBOUNCE, move |change| {
                let mut scope = ScanScope::default();
                match change {
                    DirtyNotification::Paths(paths) => {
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
        self.shared.emit(&self.events, event, None);
    }

    fn open_engine(&self) -> Result<HeadlessEngine, EngineError> {
        HeadlessEngine::open(EngineConfig::new(self.paths.clone()))
    }

    /// The folders whose photos are shown. With all local disks, that includes the drives
    /// that were found before and are not there now.
    fn configured(&self, engine: &HeadlessEngine) -> Result<HashSet<PathBuf>, EngineError> {
        let mut folders: HashSet<PathBuf> = self.folders.roots.iter().cloned().collect();
        if self.folders.all_local_disks {
            let volumes = engine.read_index(|index| index.list_volumes())?;
            folders.extend(volumes.iter().filter(|v| is_away(v)).map(mount_of));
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
        let mut visible = self
            .shared
            .visible
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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

    fn scan(&self, scope: &ScanScope, asked: bool) {
        if self.stopping() {
            return;
        }
        self.emit(CoreEvent::ScanProgress { done: 0, total: 0 });
        match self.try_scan(scope, asked) {
            Ok(_) | Err(_) if self.stopping() => {}
            Ok(incomplete) => self.emit(CoreEvent::ScanFinished { incomplete }),
            Err(_) => self.emit(CoreEvent::LibraryFailed),
        }
    }

    /// Returns whether some folders could not be read.
    fn try_scan(&self, scope: &ScanScope, asked: bool) -> Result<bool, EngineError> {
        if !self.folders.all_local_disks && self.folders.roots.is_empty() {
            return Ok(false);
        }
        let engine = self.open_engine()?;
        let stop = &self.shared.interrupt;
        let mut incomplete = false;
        let mut roots = Vec::new();
        let disks = self
            .folders
            .all_local_disks
            .then(crate::disks::Disks::discover);
        if disks.is_some() && self.folders.roots.is_empty() {
            incomplete = true;
        }
        for root in &self.folders.roots {
            if let Some(disks) = &disks
                && !disks.roots.contains(root)
            {
                incomplete = true;
                continue;
            }
            let reader = disks.as_ref().map(|d| d.reader(root, &self.paths));
            let reader = reader
                .as_ref()
                .map(|r| r as &dyn albumen_scan::DirReader)
                .unwrap_or(&albumen_scan::PlatformDirReader);
            let usable = root.is_absolute()
                && root.is_dir()
                && crate::albums::safe_ancestors(&root.join("entry"));
            match usable.then(|| engine.index_root(root, scope, stop, reader)) {
                Some(Ok(indexed)) => {
                    incomplete |= indexed.stats.dirs_errored != 0;
                    roots.push(indexed);
                }
                _ => incomplete = true,
            }
            if self.stopping() {
                return engine.shutdown().map(|()| incomplete);
            }
        }
        let online: HashSet<VolumeId> = roots.iter().map(|root| root.volume_id).collect();
        let configured = self.configured(&engine)?;
        for volume in engine.read_index(|reader| reader.list_volumes())? {
            if !online.contains(&volume.id) {
                let removed = !self.folders.all_local_disks
                    && !configured.contains(&PathBuf::from(volume.mount_point));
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
        engine.build_pending(&roots, pace, stop, &mut |counts: &BuildCounts| {
            self.emit(CoreEvent::ScanProgress {
                done: counts.done(),
                total: counts.total,
            });
            let started = Instant::now();
            if started >= next_update && counts.done() < counts.total {
                let _ = pair().and_then(|()| self.publish(&engine, &online));
                // Stay well below the cost of the scan, however large the library is.
                next_update = Instant::now() + UPDATE_INTERVAL.max(started.elapsed() * 8);
            }
        })?;
        pair()?;
        self.publish(&engine, &online)?;
        engine.shutdown()?;
        Ok(incomplete)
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
