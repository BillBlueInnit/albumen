//! The end of this process.

/// Ends the process at once. `ExitProcess` waits for locks that a thread which hangs in a driver
/// or a shell extension may hold, and then the process stays behind without a window.
#[cfg(windows)]
pub fn exit_now(code: u32) -> ! {
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

    // SAFETY: The pseudo-handle of this process is always valid and needs no access rights.
    // Nothing runs after this, so no invariant can be observed.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code) };
    std::process::exit(code as i32)
}

#[cfg(not(windows))]
pub fn exit_now(code: u32) -> ! {
    std::process::exit(code as i32)
}
