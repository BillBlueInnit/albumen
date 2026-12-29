//! Priority of threads that work in the background.
#![forbid(unsafe_code)]

/// Lets the calling thread use a whole core, but only while nothing with normal priority
/// needs it. Linux applies the value to the thread alone, not to the process.
pub fn yield_to_interactive_threads() {
    let _ = rustix::process::nice(10);
}
