//! Appearance reported by the Linux desktop portal, kept current by one thread.
#![forbid(unsafe_code)]

use std::sync::{Condvar, Mutex, MutexGuard, Once, PoisonError};
use std::thread;
use std::time::Duration;

use albumen_platform_linux::portal::{self, Appearance};

use crate::PlatformAppearance;

/// The first answer normally takes a few milliseconds. Startup does not wait longer
/// for a slow portal: the answer is applied when it arrives.
const FIRST_ANSWER: Duration = Duration::from_millis(120);

type Listener = Box<dyn Fn(PlatformAppearance) + Send>;

struct State {
    current: PlatformAppearance,
    /// Set once the portal answered or turned out to be missing.
    settled: bool,
    listener: Option<Listener>,
}

static STATE: Mutex<State> = Mutex::new(State {
    current: PlatformAppearance {
        is_dark: false,
        high_contrast: false,
        accent_rgba: None,
        reduced_motion: false,
        reduced_transparency: false,
        high_contrast_palette: None,
    },
    settled: false,
    listener: None,
});
static SETTLED: Condvar = Condvar::new();
static WATCHER: Once = Once::new();

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Last known desktop appearance. The first call starts the watcher.
pub fn query_os_appearance() -> PlatformAppearance {
    WATCHER.call_once(|| {
        // Runs until the process ends, so nothing joins it.
        let started = thread::Builder::new()
            .name("albumen-appearance".to_owned())
            .spawn(|| {
                let _ = portal::watch_appearance(update);
                settle(|_| {});
            });
        if started.is_err() {
            settle(|_| {});
        }
    });
    let state = SETTLED
        .wait_timeout_while(lock(), FIRST_ANSWER, |state| !state.settled)
        .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
    state.current
}

/// Calls `listener` on the watcher thread after every change.
pub fn on_change(listener: impl Fn(PlatformAppearance) + Send + 'static) {
    lock().listener = Some(Box::new(listener));
}

fn settle(change: impl FnOnce(&mut State)) {
    let mut state = lock();
    change(&mut state);
    state.settled = true;
    SETTLED.notify_all();
}

fn update(appearance: Appearance) {
    let current = PlatformAppearance {
        is_dark: appearance.is_dark,
        high_contrast: appearance.high_contrast,
        accent_rgba: appearance.accent_rgba,
        reduced_motion: appearance.reduced_motion,
        ..PlatformAppearance::default()
    };
    settle(|state| {
        state.current = current;
        if let Some(listener) = &state.listener {
            listener(current);
        }
    });
}
