//! The end of this process.

unsafe extern "C" {
    fn _exit(code: std::ffi::c_int) -> !;
}

/// Ends the process at once, without the handlers of libraries that `exit` runs. They can wait for
/// a thread that hangs.
pub fn exit_now(code: u8) -> ! {
    // SAFETY: POSIX declares `void _exit(int)`. It may be called from any thread at any time and
    // does not return.
    unsafe { _exit(code.into()) }
}
