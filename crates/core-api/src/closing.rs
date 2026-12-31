//! The end of the app. Whoever closes the window expects the process to be gone as well, whatever a
//! network, a drive or a driver is still busy with.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Favorites are there at once, but moving a thousand photos to the recycle bin of a slow drive
/// takes a while. After this, something is wrong.
const WRITES_WITHIN: Duration = Duration::from_secs(120);

/// How many changes the user has asked for that are not on the disk yet.
static UNWRITTEN: AtomicUsize = AtomicUsize::new(0);

/// What the app is waiting for while it closes, for the log.
static STEP: Mutex<&str> = Mutex::new("the window");

/// Whether the end has been set.
static IS_CLOSING: AtomicBool = AtomicBool::new(false);

/// Names what comes next.
pub fn step(name: &'static str) {
    tracing::info!(step = name, "closing");
    *STEP.lock().unwrap_or_else(PoisonError::into_inner) = name;
}

/// A change that the user has asked for. The process does not end before this is dropped, so it
/// goes along with the change until that is on the disk.
#[derive(Debug)]
pub struct Unwritten(());

impl Unwritten {
    #[must_use]
    pub fn new() -> Self {
        UNWRITTEN.fetch_add(1, Ordering::AcqRel);
        Self(())
    }
}

impl Default for Unwritten {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Unwritten {
    fn drop(&mut self) {
        UNWRITTEN.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lets the process end by itself for so long, and then ends it. Only changes that the user has
/// asked for may take longer, see [`Unwritten`]. The databases recover by themselves. Only the
/// first call counts, which should come as soon as the user wants to leave.
pub fn exit_within(limit: Duration) {
    if IS_CLOSING.swap(true, Ordering::AcqRel) {
        return;
    }
    let watch = move || {
        thread::sleep(limit);
        let waiting = Instant::now();
        while UNWRITTEN.load(Ordering::Acquire) != 0 && waiting.elapsed() < WRITES_WITHIN {
            thread::sleep(Duration::from_millis(20));
        }
        let step = *STEP.lock().unwrap_or_else(PoisonError::into_inner);
        let unwritten = UNWRITTEN.load(Ordering::Acquire);
        tracing::warn!(
            step,
            unwritten,
            "closing took too long, so the process was ended"
        );
        // A photo that was being decoded is not to blame. Not on this thread, because the drive
        // may be what hangs.
        let forgive = thread::Builder::new().name("albumen-forgive".to_owned());
        let _ = forgive.spawn(albumen_jobs::forgive_unfinished);
        // The log is written by another thread as well.
        thread::sleep(Duration::from_millis(100));
        exit_now();
    };
    let started = thread::Builder::new().name("albumen-closing".to_owned());
    // Without a thread there is no time to wait for anything.
    if started.spawn(watch).is_err() {
        exit_now();
    }
}

fn exit_now() -> ! {
    #[cfg(windows)]
    albumen_platform_win::process::exit_now(0);
    #[cfg(target_os = "linux")]
    albumen_platform_linux::process::exit_now(0);
    #[cfg(target_os = "macos")]
    albumen_platform_mac::process::exit_now(0);
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Instant;

    use super::*;

    /// Runs as a process of its own in the test below.
    #[test]
    #[ignore = "started by a_process_that_hangs_is_ended"]
    fn hangs() {
        if std::env::var_os("ALBUMEN_TEST_HANG").is_some() {
            exit_within(Duration::from_millis(300));
            step("something that never ends");
            loop {
                thread::park();
            }
        }
    }

    #[test]
    fn a_process_that_hangs_is_ended() {
        let started = Instant::now();
        let status = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--ignored", "--exact", "closing::tests::hangs"])
            .env("ALBUMEN_TEST_HANG", "1")
            .status()
            .expect("start");
        assert!(status.success(), "{status}");
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_secs(5),
            "{took:?}"
        );
    }
}
