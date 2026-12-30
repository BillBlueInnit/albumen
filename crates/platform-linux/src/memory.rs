//! Gives memory that the app has freed back to the system.
//!
//! glibc keeps it for later. After a photo of 32 MB, that is most of what an idle app seems to
//! use.

use std::ffi::{CStr, c_int, c_void};
use std::sync::OnceLock;

/// `M_MMAP_THRESHOLD` in `malloc.h`.
const MMAP_THRESHOLD: c_int = -3;
/// Pictures are larger than this, almost everything else is smaller.
const LARGE_BLOCK: c_int = 256 * 1024;

type Mallopt = unsafe extern "C" fn(c_int, c_int) -> c_int;
type MallocTrim = unsafe extern "C" fn(usize) -> c_int;

/// The functions only exist in glibc, so they are looked up instead of linked.
fn find(name: &CStr) -> Option<*mut c_void> {
    let this = libloading::os::unix::Library::this();
    // SAFETY: The symbol is only read as an address here. Its users give it the type that
    // `malloc.h` declares for the name they asked for.
    let symbol = unsafe { this.get::<*mut c_void>(name.to_bytes_with_nul()) }.ok()?;
    Some(symbol.into_raw())
}

/// Returns pictures to the system as soon as they are freed. Without this, glibc raises the
/// limit by itself with every large block. Call it once at startup.
pub fn return_large_blocks() {
    if let Some(mallopt) = find(c"mallopt") {
        // SAFETY: glibc declares `int mallopt(int, int)`. It may be called at any time, and
        // this parameter only affects later allocations.
        unsafe {
            let mallopt = std::mem::transmute::<*mut c_void, Mallopt>(mallopt);
            mallopt(MMAP_THRESHOLD, LARGE_BLOCK);
        }
    }
}

/// Returns everything that is free. Takes a few milliseconds.
pub fn return_unused() {
    static TRIM: OnceLock<Option<MallocTrim>> = OnceLock::new();
    let trim = TRIM.get_or_init(|| {
        // SAFETY: glibc declares `int malloc_trim(size_t)`.
        find(c"malloc_trim")
            .map(|trim| unsafe { std::mem::transmute::<*mut c_void, MallocTrim>(trim) })
    });
    if let Some(trim) = trim {
        // SAFETY: It takes the locks of the allocator itself and only gives back pages that
        // are not in use.
        unsafe { trim(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_pictures_leave_the_process() {
        let resident = || -> usize {
            let status = std::fs::read_to_string("/proc/self/statm").unwrap();
            status.split(' ').nth(1).unwrap().parse::<usize>().unwrap() * 4096
        };
        return_large_blocks();
        let before = resident();
        for _ in 0..3 {
            let pictures: Vec<Vec<u8>> = (0..8).map(|_| vec![1; 8 << 20]).collect();
            assert!(resident() > before + (60 << 20));
            drop(pictures);
        }
        return_unused();
        assert!(resident() < before + (16 << 20));
    }
}
