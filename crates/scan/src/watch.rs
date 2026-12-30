//! Debounced live directory watcher filtering self-writes (M1 WP4, ADR 0006, ADR 0009).

#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Sender;
#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
use std::sync::mpsc::{self, RecvTimeoutError};
#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
use std::time::Instant;

#[cfg(target_os = "linux")]
use albumen_platform_linux::watch as os;
#[cfg(windows)]
use albumen_platform_win::watch as os;

#[cfg(target_os = "macos")]
use crate::poll as os;

use crate::ScanError;
use crate::suppress::SelfWriteSuppressor;

/// Coalesced live-watch notification emitted to the library coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirtyNotification {
    /// One or more unique non-self-written paths changed within the debounce window.
    Paths(Vec<PathBuf>),
    /// The OS watcher buffer overflowed; callers should run a full rescan.
    OverflowFullRescan,
    /// The watched root became unreachable; mark volume offline without deleting rows.
    RootOffline,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
const MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum RawWatchMsg {
    #[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
    Changed(PathBuf),
    #[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
    Overflow,
    #[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
    RootUnavailable,
    Stop,
}

/// Live watcher combining OS change notifications, self-write suppression,
/// and 150–300 ms event coalescing.
#[derive(Debug)]
pub struct DirectoryWatcher {
    tx: Sender<RawWatchMsg>,
    thread: Option<JoinHandle<()>>,
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    os_watch: Option<os::WatchHandle>,
}

impl DirectoryWatcher {
    /// Starts watching `root`, suppressing self-writes listed in `suppressor`,
    /// coalescing bursts over `debounce`, and invoking `on_dirty`.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn start(
        root: &Path,
        suppressor: Arc<SelfWriteSuppressor>,
        debounce: Duration,
        on_dirty: impl Fn(DirtyNotification) + Send + 'static,
    ) -> Result<Self, ScanError> {
        let (tx, rx) = mpsc::channel();
        let os_tx = tx.clone();
        let os_watch = os::WatchHandle::start(root, move |ev| {
            let msg = match ev {
                os::WatchEvent::Changed(p) => RawWatchMsg::Changed(p),
                os::WatchEvent::Overflow => RawWatchMsg::Overflow,
                os::WatchEvent::RootUnavailable => RawWatchMsg::RootUnavailable,
            };
            let _ = os_tx.send(msg);
        })?;
        let thread = thread::Builder::new()
            .name("albumen-watch-debounce".to_owned())
            .spawn(move || debounce_loop(rx, &suppressor, debounce, &on_dirty))?;
        Ok(Self {
            tx,
            thread: Some(thread),
            os_watch: Some(os_watch),
        })
    }

    /// Returns `ErrorKind::Unsupported` on other systems.
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    pub fn start(
        _root: &Path,
        _suppressor: Arc<SelfWriteSuppressor>,
        _debounce: Duration,
        _on_dirty: impl Fn(DirtyNotification) + Send + 'static,
    ) -> Result<Self, ScanError> {
        Err(ScanError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory watching is not available on this system",
        )))
    }

    /// Stops OS notifications and joins the debounce thread cleanly.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        drop(self.os_watch.take());
        let _ = self.tx.send(RawWatchMsg::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
fn debounce_loop(
    rx: mpsc::Receiver<RawWatchMsg>,
    suppressor: &SelfWriteSuppressor,
    debounce: Duration,
    on_dirty: &(dyn Fn(DirtyNotification) + Send),
) {
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut saw_overflow = false;
    let mut waiting_since = None;
    loop {
        let msg = if pending.is_empty() && !saw_overflow {
            waiting_since = None;
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            // Report from time to time even if the changes never pause, for example
            // while a card full of photos is being copied.
            let since = *waiting_since.get_or_insert_with(Instant::now);
            rx.recv_timeout(debounce.min(MAX_DELAY.saturating_sub(since.elapsed())))
        };

        match msg {
            Ok(RawWatchMsg::Changed(path)) => {
                if !suppressor.is_suppressed(&path) {
                    pending.insert(path);
                }
            }
            Ok(RawWatchMsg::Overflow) => {
                saw_overflow = true;
            }
            Ok(RawWatchMsg::RootUnavailable) => {
                pending.clear();
                saw_overflow = false;
                on_dirty(DirtyNotification::RootOffline);
            }
            Ok(RawWatchMsg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if saw_overflow {
                    saw_overflow = false;
                    pending.clear();
                    on_dirty(DirtyNotification::OverflowFullRescan);
                } else if !pending.is_empty() {
                    let mut paths: Vec<PathBuf> = pending.drain().collect();
                    paths.sort();
                    on_dirty(DirtyNotification::Paths(paths));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_coalesces_filters_self_writes_and_forwards_overflow_offline() {
        let sup = Arc::new(SelfWriteSuppressor::new());
        sup.register(Path::new(r"C:\Lib\self.jpg"), Duration::from_secs(5));
        let (raw_tx, raw_rx) = mpsc::channel();
        let (out_tx, out_rx) = mpsc::channel();
        let sup_clone = Arc::clone(&sup);
        let handle = thread::spawn(move || {
            debounce_loop(raw_rx, &sup_clone, Duration::from_millis(60), &|n| {
                let _ = out_tx.send(n);
            });
        });

        raw_tx
            .send(RawWatchMsg::Changed(PathBuf::from(r"C:\Lib\self.jpg")))
            .unwrap();
        raw_tx
            .send(RawWatchMsg::Changed(PathBuf::from(r"C:\Lib\b.jpg")))
            .unwrap();
        raw_tx
            .send(RawWatchMsg::Changed(PathBuf::from(r"C:\Lib\b.jpg")))
            .unwrap();
        raw_tx
            .send(RawWatchMsg::Changed(PathBuf::from(r"C:\Lib\a.jpg")))
            .unwrap();
        assert_eq!(
            out_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            DirtyNotification::Paths(vec![
                PathBuf::from(r"C:\Lib\a.jpg"),
                PathBuf::from(r"C:\Lib\b.jpg"),
            ])
        );

        raw_tx.send(RawWatchMsg::Overflow).unwrap();
        assert_eq!(
            out_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            DirtyNotification::OverflowFullRescan
        );
        raw_tx.send(RawWatchMsg::RootUnavailable).unwrap();
        assert_eq!(
            out_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            DirtyNotification::RootOffline
        );

        raw_tx.send(RawWatchMsg::Stop).unwrap();
        handle.join().unwrap();
    }
}
