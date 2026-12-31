//! The end of the app. Whoever closes the window expects the process to be gone as well, whatever a
//! network, a drive or a driver is still busy with.
#![forbid(unsafe_code)]

use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// What the app is waiting for while it closes, for the log.
static STEP: Mutex<&str> = Mutex::new("the window");

/// Names what comes next.
pub fn step(name: &'static str) {
    *STEP.lock().unwrap_or_else(PoisonError::into_inner) = name;
}

/// Lets the process end by itself for so long, and then ends it. Everything that must not be lost
/// has to be on the disk before. The databases recover by themselves.
pub fn exit_within(limit: Duration) {
    let watch = move || {
        thread::sleep(limit);
        let step = *STEP.lock().unwrap_or_else(PoisonError::into_inner);
        tracing::warn!(step, "closing took too long, so the process was ended");
        // The log is written by another thread.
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
