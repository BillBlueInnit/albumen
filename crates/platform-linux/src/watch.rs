//! Watches a folder and everything below it with inotify.
//!
//! The kernel wakes the thread only when something changes, so watching is free while
//! the folder is idle. inotify watches single directories, so every subfolder gets a
//! watch of its own, also those that appear later.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// A file or folder was added, finished being written, renamed or removed.
    Changed(PathBuf),
    /// Some changes were lost, so anything may have changed.
    Overflow,
    /// The watched folder itself is gone, for example because its drive was removed.
    RootUnavailable,
}

/// Stops watching when dropped.
#[derive(Debug)]
pub struct WatchHandle {
    inotify: Arc<OwnedFd>,
    root_watch: i32,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WatchHandle {
    /// Watches `root` and calls `on_event` on a thread of its own.
    pub fn start(root: &Path, on_event: impl Fn(WatchEvent) + Send + 'static) -> io::Result<Self> {
        let inotify = Arc::new(inotify::init(CreateFlags::CLOEXEC)?);
        let root_watch = inotify::add_watch(&inotify, root, watch_flags())?;
        let stop = Arc::new(AtomicBool::new(false));
        let mut watcher = Watcher {
            inotify: Arc::clone(&inotify),
            folders: HashMap::from([(root_watch, root.to_path_buf())]),
            root_watch,
            stop: Arc::clone(&stop),
        };
        let thread = thread::Builder::new()
            .name("albumen-watch".to_owned())
            .spawn(move || watcher.run(&on_event))?;
        Ok(Self {
            inotify,
            root_watch,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Removing a watch queues an event, which wakes the blocked read. If the watch is
        // already gone, the thread has seen that and ended.
        let _ = inotify::remove_watch(&self.inotify, self.root_watch);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `CLOSE_WRITE` instead of `MODIFY`: a file that is still being copied is of no use.
fn watch_flags() -> WatchFlags {
    WatchFlags::CREATE
        | WatchFlags::CLOSE_WRITE
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::DELETE
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::ONLYDIR
        | WatchFlags::DONT_FOLLOW
}

struct Watcher {
    inotify: Arc<OwnedFd>,
    folders: HashMap<i32, PathBuf>,
    root_watch: i32,
    stop: Arc<AtomicBool>,
}

impl Watcher {
    fn run(&mut self, on_event: &dyn Fn(WatchEvent)) {
        let root = self.folders[&self.root_watch].clone();
        self.watch_below(&root, on_event);
        let inotify = Arc::clone(&self.inotify);
        let mut buffer = [MaybeUninit::uninit(); 16 * 1024];
        let mut events = inotify::Reader::new(&*inotify, &mut buffer);
        while !self.stop.load(Ordering::Acquire) {
            let event = match events.next() {
                Ok(event) => event,
                Err(Errno::INTR) => continue,
                Err(_) => return,
            };
            let flags = event.events();
            if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                on_event(WatchEvent::Overflow);
                // Folders that were added meanwhile were lost as well.
                self.watch_below(&root, on_event);
                continue;
            }
            let ends = ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::UNMOUNT;
            if event.wd() == self.root_watch && flags.intersects(ends | ReadFlags::IGNORED) {
                if !self.stop.load(Ordering::Acquire) {
                    on_event(WatchEvent::RootUnavailable);
                }
                return;
            }
            if flags.contains(ReadFlags::IGNORED) {
                self.folders.remove(&event.wd());
                continue;
            }
            let Some(folder) = self.folders.get(&event.wd()) else {
                continue;
            };
            let Some(name) = event.file_name() else {
                continue;
            };
            let path = folder.join(OsStr::from_bytes(name.to_bytes()));
            if flags.contains(ReadFlags::ISDIR) {
                if flags.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO) {
                    self.watch_folder(&path, on_event);
                    self.watch_below(&path, on_event);
                }
            } else if flags.contains(ReadFlags::CREATE) {
                // The event for the finished file follows.
                continue;
            }
            on_event(WatchEvent::Changed(path));
        }
    }

    /// Adds the folders below `folder`. Symbolic links are not followed, like in a scan.
    fn watch_below(&mut self, folder: &Path, on_event: &dyn Fn(WatchEvent)) {
        let mut open = vec![folder.to_path_buf()];
        while let Some(folder) = open.pop() {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let Ok(entries) = fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    let path = entry.path();
                    if !self.watch_folder(&path, on_event) {
                        return;
                    }
                    open.push(path);
                }
            }
        }
    }

    /// Returns `false` when the system allows no more watches. Folders without one are
    /// updated by the next scan.
    fn watch_folder(&mut self, path: &Path, on_event: &dyn Fn(WatchEvent)) -> bool {
        match inotify::add_watch(&self.inotify, path, watch_flags()) {
            Ok(watch) => {
                self.folders.insert(watch, path.to_path_buf());
                true
            }
            Err(Errno::NOSPC | Errno::NOMEM) => {
                on_event(WatchEvent::Overflow);
                false
            }
            Err(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    use super::*;

    fn next(events: &Receiver<WatchEvent>) -> WatchEvent {
        events.recv_timeout(Duration::from_secs(5)).expect("event")
    }

    /// Waits until the thread has added its watches for existing folders.
    fn wait_until_watched(folder: &Path, events: &Receiver<WatchEvent>) {
        let marker = folder.join("marker");
        for _ in 0..500 {
            drop(File::create(&marker).expect("marker"));
            if events.recv_timeout(Duration::from_millis(10)).is_ok() {
                while events.recv_timeout(Duration::from_millis(50)).is_ok() {}
                return;
            }
        }
        panic!("{} is not watched", folder.display());
    }

    #[test]
    fn reports_changes_in_new_and_nested_folders_and_a_lost_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("照片");
        let nested = root.join("2026/春");
        fs::create_dir_all(&nested).expect("folders");
        let (tx, events) = mpsc::channel();
        let handle = WatchHandle::start(&root, move |event| {
            let _ = tx.send(event);
        })
        .expect("watch");
        wait_until_watched(&nested, &events);

        let photo = nested.join("a.jpg");
        let mut file = File::create(&photo).expect("create");
        file.write_all(b"half").expect("write");
        assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
        drop(file);
        assert_eq!(next(&events), WatchEvent::Changed(photo.clone()));

        let added = root.join("new");
        fs::create_dir(&added).expect("folder");
        assert_eq!(next(&events), WatchEvent::Changed(added.clone()));
        wait_until_watched(&added, &events);

        fs::remove_file(&photo).expect("remove");
        assert_eq!(next(&events), WatchEvent::Changed(photo));

        fs::rename(&root, tmp.path().join("moved")).expect("rename");
        assert_eq!(next(&events), WatchEvent::RootUnavailable);
        drop(handle);
    }

    #[test]
    fn dropping_an_idle_watch_ends_its_thread() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let handle = WatchHandle::start(tmp.path(), |_| {}).expect("watch");
        drop(handle);
    }
}
