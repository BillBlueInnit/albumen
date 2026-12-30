//! Notices changes by looking at the time of every folder now and then. For systems without
//! a watcher of their own in this app.
//!
//! A folder gets a new time when something is added, removed or renamed in it. Looking at it
//! does not read its contents, so thousands of folders take a few milliseconds.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

const INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// With more changed folders than this, everything is looked at anyway.
const MANY: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WatchEvent {
    Changed(PathBuf),
    Overflow,
    RootUnavailable,
}

/// Looks until it is dropped.
#[derive(Debug)]
pub(crate) struct WatchHandle {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl WatchHandle {
    pub(crate) fn start(
        root: &Path,
        on_event: impl Fn(WatchEvent) + Send + 'static,
    ) -> io::Result<Self> {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let (stop, stopped) = mpsc::channel::<()>();
        let root = root.to_path_buf();
        let thread = thread::Builder::new()
            .name("albumen-dir-poll".into())
            .spawn(move || {
                let mut folders = HashMap::new();
                add(&mut folders, root.clone());
                while stopped.recv_timeout(INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    if !root.is_dir() {
                        return on_event(WatchEvent::RootUnavailable);
                    }
                    let changed = look(&mut folders);
                    if changed.len() > MANY {
                        on_event(WatchEvent::Overflow);
                    } else {
                        changed
                            .into_iter()
                            .map(WatchEvent::Changed)
                            .for_each(&on_event);
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn time_of(folder: &Path) -> Option<SystemTime> {
    let folder = fs::symlink_metadata(folder).ok()?;
    folder.is_dir().then(|| folder.modified().ok())?
}

/// Remembers a folder and all below it. Symbolic links are not followed, like in a scan.
fn add(folders: &mut HashMap<PathBuf, SystemTime>, folder: PathBuf) {
    let mut open = vec![folder];
    while let Some(folder) = open.pop() {
        // Read the time first. What changes afterwards is noticed the next time.
        let Some(time) = time_of(&folder) else {
            continue;
        };
        let entries = fs::read_dir(&folder).into_iter().flatten().flatten();
        let inner = entries.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
        open.extend(
            inner
                .map(|entry| entry.path())
                .filter(|path| !folders.contains_key(path)),
        );
        folders.insert(folder, time);
    }
}

/// Folders that are not as they were the last time.
fn look(folders: &mut HashMap<PathBuf, SystemTime>) -> Vec<PathBuf> {
    let now = |folder: &PathBuf| time_of(folder);
    let changed: Vec<PathBuf> = folders
        .iter()
        .filter(|(folder, time)| now(folder).as_ref() != Some(*time))
        .map(|(folder, _)| folder.clone())
        .collect();
    for folder in &changed {
        folders.remove(folder);
        add(folders, folder.clone());
    }
    changed
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn new_nested_and_removed_files_are_noticed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let nested = root.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        let (tx, events) = mpsc::channel();
        let handle = WatchHandle::start(&root, move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        let next = || events.recv_timeout(Duration::from_secs(10)).unwrap();
        // The first look has to be over, and some file systems count in steps of a moment.
        thread::sleep(Duration::from_millis(100));

        drop(File::create(nested.join("x.jpg")).unwrap());
        assert_eq!(next(), WatchEvent::Changed(nested.clone()));
        let added = root.join("new/deep");
        fs::create_dir_all(&added).unwrap();
        assert_eq!(next(), WatchEvent::Changed(root.clone()));
        thread::sleep(Duration::from_millis(100));
        drop(File::create(added.join("y.jpg")).unwrap());
        assert_eq!(next(), WatchEvent::Changed(added));
        fs::remove_file(nested.join("x.jpg")).unwrap();
        assert_eq!(next(), WatchEvent::Changed(nested));

        fs::rename(&root, tmp.path().join("gone")).unwrap();
        assert_eq!(next(), WatchEvent::RootUnavailable);
        drop(handle);
        assert!(WatchHandle::start(&root, |_| {}).is_err());
    }
}
