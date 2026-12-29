//! Background worker priority and Windows 11 EcoQoS thread guard (ADR 0021, ADR 0022).

use std::marker::PhantomData;

/// RAII guard lowering the current thread's CPU, I/O, and memory page priority
/// (`THREAD_MODE_BACKGROUND_BEGIN`) and enabling Windows 11 EcoQoS
/// (`ThreadPowerThrottling`) when supported by the OS.
///
/// Failures (for example on Windows 10 22H2 where EcoQoS scheduling is
/// unavailable, or if the thread is already in background mode) are ignored
/// gracefully so background work still runs. A thread-local nesting counter
/// ensures dropping an inner guard never disables an outer guard's background
/// mode or EcoQoS state.
///
/// Apply strictly to background-lane worker threads, never to visible or
/// prefetch decode lanes (ADR 0021).
///
/// This guard is `!Send` and `!Sync` to enforce thread affinity.
#[derive(Debug)]
pub struct BackgroundThreadGuard {
    background_mode_entered: bool,
    eco_qos_entered: bool,
    eco_qos_restores_on_drop: bool,
    _not_send: PhantomData<*mut ()>,
}

#[cfg(windows)]
mod inner {
    use std::cell::Cell;

    thread_local! {
        pub(super) static ECO_QOS_DEPTH: Cell<usize> = const { Cell::new(0) };
    }
}

impl BackgroundThreadGuard {
    /// Enters background mode and enables EcoQoS execution-speed throttling
    /// on the calling thread, ignoring unsupported OS features gracefully.
    #[cfg(windows)]
    pub fn enter() -> Self {
        use std::ffi::c_void;

        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadInformation, SetThreadPriority,
            THREAD_MODE_BACKGROUND_BEGIN, THREAD_POWER_THROTTLING_CURRENT_VERSION,
            THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
            ThreadPowerThrottling,
        };

        // SAFETY: `GetCurrentThread` returns the calling thread pseudo-handle.
        let thread = unsafe { GetCurrentThread() };

        // SAFETY: `thread` is the current thread pseudo-handle and
        // `THREAD_MODE_BACKGROUND_BEGIN` is a valid Win32 thread priority mode.
        let background_mode_entered =
            unsafe { SetThreadPriority(thread, THREAD_MODE_BACKGROUND_BEGIN) }.is_ok();

        let (eco_qos_entered, eco_qos_restores_on_drop) = inner::ECO_QOS_DEPTH.with(|depth| {
            let cur = depth.get();
            if cur > 0 {
                depth.set(cur + 1);
                return (true, false);
            }

            let state = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            };
            let state_size = size_of::<THREAD_POWER_THROTTLING_STATE>() as u32;
            // SAFETY: `state` is initialized with `THREAD_POWER_THROTTLING_CURRENT_VERSION`
            // and valid flag masks, lives for the duration of the call, and
            // `state_size` equals its exact byte size.
            let ok = unsafe {
                SetThreadInformation(
                    thread,
                    ThreadPowerThrottling,
                    (&state as *const THREAD_POWER_THROTTLING_STATE).cast::<c_void>(),
                    state_size,
                )
            }
            .is_ok();
            if ok {
                depth.set(1);
                (true, true)
            } else {
                (false, false)
            }
        });

        Self {
            background_mode_entered,
            eco_qos_entered,
            eco_qos_restores_on_drop,
            _not_send: PhantomData,
        }
    }

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub fn enter() -> Self {
        Self {
            background_mode_entered: false,
            eco_qos_entered: false,
            eco_qos_restores_on_drop: false,
            _not_send: PhantomData,
        }
    }

    /// Returns `true` if `THREAD_MODE_BACKGROUND_BEGIN` succeeded on entry.
    pub const fn is_background_mode_active(&self) -> bool {
        self.background_mode_entered
    }

    /// Returns `true` if `ThreadPowerThrottling` (EcoQoS) is active on this thread.
    pub const fn is_eco_qos_active(&self) -> bool {
        self.eco_qos_entered
    }

    /// Returns `true` when dropping this guard will restore the OS EcoQoS state.
    pub const fn restores_eco_qos_on_drop(&self) -> bool {
        self.eco_qos_restores_on_drop
    }
}

#[cfg(windows)]
impl Drop for BackgroundThreadGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;

        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadInformation, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
            THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_STATE,
            ThreadPowerThrottling,
        };

        let restore_eco = if self.eco_qos_entered {
            inner::ECO_QOS_DEPTH.with(|depth| {
                let cur = depth.get();
                if cur > 1 {
                    depth.set(cur - 1);
                    false
                } else if cur == 1 {
                    depth.set(0);
                    true
                } else {
                    false
                }
            })
        } else {
            false
        };

        if !self.background_mode_entered && !restore_eco {
            return;
        }

        // SAFETY: `GetCurrentThread` returns the calling thread pseudo-handle.
        let thread = unsafe { GetCurrentThread() };

        if restore_eco {
            // Setting both masks to 0 returns throttling control to the OS default.
            let restore = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: 0,
                StateMask: 0,
            };
            let restore_size = size_of::<THREAD_POWER_THROTTLING_STATE>() as u32;
            // SAFETY: `restore` is a valid initialized `THREAD_POWER_THROTTLING_STATE`
            // matching `restore_size` and lives through the call.
            let _ = unsafe {
                SetThreadInformation(
                    thread,
                    ThreadPowerThrottling,
                    (&restore as *const THREAD_POWER_THROTTLING_STATE).cast::<c_void>(),
                    restore_size,
                )
            };
        }

        if self.background_mode_entered {
            // SAFETY: Paired with a successful `THREAD_MODE_BACKGROUND_BEGIN`
            // call on this same thread (`BackgroundThreadGuard` is `!Send`).
            let _ = unsafe { SetThreadPriority(thread, THREAD_MODE_BACKGROUND_END) };
        }
    }
}

/// Lets the calling thread use a whole core, but only while nothing with normal priority
/// needs it. For work the user is waiting for, where [`BackgroundThreadGuard`] would be
/// several times slower.
pub fn yield_to_interactive_threads() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: `GetCurrentThread` returns the calling thread pseudo-handle, and the
        // priority is a valid Win32 constant.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_thread_guard_enter_and_drop() {
        let handle = std::thread::spawn(|| {
            let guard = BackgroundThreadGuard::enter();
            let _bg = guard.is_background_mode_active();
            let _eco = guard.is_eco_qos_active();
            drop(guard);

            // Second enter/drop cycle should work identically after restoration.
            let second = BackgroundThreadGuard::enter();
            drop(second);
        });
        handle.join().expect("thread join");
    }

    #[cfg(windows)]
    #[test]
    fn nested_background_thread_guard_does_not_end_outer() {
        use std::ffi::c_void;
        use windows::Win32::System::Threading::{
            GetCurrentThread, GetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
            THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
            ThreadPowerThrottling,
        };

        let handle = std::thread::spawn(|| {
            let outer = BackgroundThreadGuard::enter();
            assert!(outer.is_background_mode_active());
            let inner = BackgroundThreadGuard::enter();
            assert!(!inner.is_background_mode_active());

            if outer.is_eco_qos_active() {
                assert!(outer.restores_eco_qos_on_drop());
                assert!(inner.is_eco_qos_active());
                assert!(!inner.restores_eco_qos_on_drop());
            }

            // Dropping inner must keep EcoQoS active on this thread.
            drop(inner);
            if outer.is_eco_qos_active() {
                assert_eq!(inner::ECO_QOS_DEPTH.with(std::cell::Cell::get), 1);
                let mut state = THREAD_POWER_THROTTLING_STATE {
                    Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                    ControlMask: 0,
                    StateMask: 0,
                };
                // SAFETY: Valid thread pseudo-handle and initialized state struct.
                let query_ok = unsafe {
                    GetThreadInformation(
                        GetCurrentThread(),
                        ThreadPowerThrottling,
                        (&mut state as *mut THREAD_POWER_THROTTLING_STATE).cast::<c_void>(),
                        size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
                    )
                }
                .is_ok();
                if query_ok {
                    assert_ne!(
                        state.ControlMask & THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                        0
                    );
                    assert_ne!(state.StateMask & THREAD_POWER_THROTTLING_EXECUTION_SPEED, 0);
                }
            }

            drop(outer);
            assert_eq!(inner::ECO_QOS_DEPTH.with(std::cell::Cell::get), 0);

            // Outer drop must have restored normal mode, allowing re-entry.
            let after = BackgroundThreadGuard::enter();
            assert!(after.is_background_mode_active());
        });
        handle.join().expect("thread join");
    }
}
