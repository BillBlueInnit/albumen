//! Native crash minidump capture and privacy-safe OS build metadata (ADR 0020, ADR 0022).
//!
//! Installs a process-wide Windows SEH unhandled exception filter that loads
//! `dbghelp.dll` **ahead of time** during initialization and writes a compact
//! `MiniDumpNormal` `.dmp` into `cache/crashes/` using a pre-allocated static
//! UTF-16 buffer (zero heap allocations and zero locks inside the crash handler).
//! Older dumps are pruned to keep at most [`MAX_CRASH_DUMPS`] files.
//!
//! On non-Windows platforms this module compiles to clean no-op stubs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum number of retained `.dmp` minidump files in `cache/crashes/`.
pub const MAX_CRASH_DUMPS: usize = 5;

const DUMP_FILE_PREFIX: &str = "albumen-";
const DUMP_FILE_SUFFIX: &str = ".dmp";

/// Privacy-safe OS version summary (contains zero paths, hostnames, or user info).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsBuildInfo {
    /// Major OS version (e.g. `10` on Windows 10/11).
    pub major: u32,
    /// Minor OS version (e.g. `0` on Windows 10/11).
    pub minor: u32,
    /// OS build number (e.g. `22631` / `26100` on Windows 11).
    pub build: u32,
    /// Target CPU architecture (`std::env::consts::ARCH`).
    pub arch: &'static str,
}

/// Outcome returned by [`install_crash_handler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashHandlerStatus {
    /// `true` when the native SEH minidump filter was installed for this run.
    pub installed: bool,
    /// Pre-selected target dump file name (filename only, no directory path).
    pub planned_dump_name: Option<String>,
    /// Number of stale `.dmp` files removed during startup pruning.
    pub pruned_old_dumps: usize,
}

/// Builds a deterministic crash dump filename containing only PID and Unix timestamp.
pub fn build_dump_file_name(pid: u32, unix_secs: u64) -> String {
    format!("{DUMP_FILE_PREFIX}{pid}-{unix_secs}{DUMP_FILE_SUFFIX}")
}

/// Returns `true` if `file_name` matches Albumen's crash dump naming pattern.
fn is_albumen_dump_name(file_name: &str) -> bool {
    file_name.starts_with(DUMP_FILE_PREFIX) && file_name.ends_with(DUMP_FILE_SUFFIX)
}

/// Returns the newest Albumen `.dmp` file in `crashes_dir`, if any exists.
pub fn latest_crash_dump(crashes_dir: &Path) -> io::Result<Option<PathBuf>> {
    let mut dumps = list_crash_dumps_newest_first(crashes_dir)?;
    Ok(dumps.drain(..).next().map(|(_, _, path)| path))
}

/// Removes older Albumen `.dmp` files in `crashes_dir`, keeping at most
/// `max_keep` newest dumps.
///
/// Missing directories are treated as empty (`Ok(0)`).
pub fn prune_crash_dumps(crashes_dir: &Path, max_keep: usize) -> io::Result<usize> {
    let dumps = list_crash_dumps_newest_first(crashes_dir)?;
    let mut removed = 0usize;
    for (_, _, path) in dumps.into_iter().skip(max_keep) {
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(removed)
}

fn list_crash_dumps_newest_first(
    crashes_dir: &Path,
) -> io::Result<Vec<(SystemTime, String, PathBuf)>> {
    let entries = match fs::read_dir(crashes_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut dumps = Vec::new();
    for entry_res in entries {
        let entry = entry_res?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !is_albumen_dump_name(name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        dumps.push((mtime, name.to_owned(), entry.path()));
    }

    dumps.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    Ok(dumps)
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Queries privacy-safe OS version metadata.
#[cfg(windows)]
pub fn os_build_info() -> OsBuildInfo {
    win_impl::query_os_build_info()
}

/// Non-Windows stub returning compile-time architecture and zeroed version fields.
#[cfg(not(windows))]
pub fn os_build_info() -> OsBuildInfo {
    OsBuildInfo {
        major: 0,
        minor: 0,
        build: 0,
        arch: std::env::consts::ARCH,
    }
}

/// Installs the Windows SEH unhandled exception minidump filter after ensuring
/// `crashes_dir` exists and pruning older dumps.
///
/// Safe to call more than once: subsequent calls return `installed: false`
/// without overwriting the active handler.
#[cfg(windows)]
pub fn install_crash_handler(crashes_dir: &Path) -> io::Result<CrashHandlerStatus> {
    win_impl::install(crashes_dir)
}

/// Non-Windows no-op stub (still ensures pruning works cleanly when directory exists).
#[cfg(not(windows))]
pub fn install_crash_handler(crashes_dir: &Path) -> io::Result<CrashHandlerStatus> {
    let pruned_old_dumps = prune_crash_dumps(crashes_dir, MAX_CRASH_DUMPS)?;
    Ok(CrashHandlerStatus {
        installed: false,
        planned_dump_name: None,
        pruned_old_dumps,
    })
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;
    use std::fs;
    use std::io;
    use std::mem::{size_of, transmute};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};

    use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
    };
    use windows::Win32::System::Diagnostics::Debug::EXCEPTION_CONTINUE_SEARCH;
    use windows::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
    };
    use windows::core::{PCSTR, PCWSTR};

    use super::{
        CrashHandlerStatus, MAX_CRASH_DUMPS, OsBuildInfo, build_dump_file_name, current_unix_secs,
        prune_crash_dumps,
    };

    const MAX_DUMP_PATH_UTF16: usize = 520;
    const MINI_DUMP_NORMAL: u32 = 0x0000_0000;

    static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);
    static CRASH_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
    static MINIDUMP_FN_ADDR: AtomicUsize = AtomicUsize::new(0);
    static DUMP_PATH_LEN: AtomicUsize = AtomicUsize::new(0);
    static DUMP_PATH_UTF16: [AtomicU16; MAX_DUMP_PATH_UTF16] =
        [const { AtomicU16::new(0) }; MAX_DUMP_PATH_UTF16];

    #[repr(C)]
    struct MiniDumpExceptionInformation {
        thread_id: u32,
        exception_pointers: *const c_void,
        client_pointers: i32,
    }

    type UnhandledExceptionFilterFn = unsafe extern "system" fn(*const c_void) -> i32;
    type SetUnhandledExceptionFilterFn =
        unsafe extern "system" fn(
            Option<UnhandledExceptionFilterFn>,
        ) -> Option<UnhandledExceptionFilterFn>;

    type MiniDumpWriteDumpFn = unsafe extern "system" fn(
        h_process: HANDLE,
        process_id: u32,
        h_file: HANDLE,
        dump_type: u32,
        exception_param: *const MiniDumpExceptionInformation,
        user_stream_param: *const c_void,
        callback_param: *const c_void,
    ) -> i32;

    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;

    pub(super) fn query_os_build_info() -> OsBuildInfo {
        if let Some(info) = query_rtl_get_version() {
            return info;
        }
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is fully initialized with `dwOSVersionInfoSize` set to
        // its exact byte size and lives for the duration of the call.
        let ok = unsafe { GetVersionExW(&mut info) }.is_ok();
        if ok {
            OsBuildInfo {
                major: info.dwMajorVersion,
                minor: info.dwMinorVersion,
                build: info.dwBuildNumber,
                arch: std::env::consts::ARCH,
            }
        } else {
            OsBuildInfo {
                major: 0,
                minor: 0,
                build: 0,
                arch: std::env::consts::ARCH,
            }
        }
    }

    fn query_rtl_get_version() -> Option<OsBuildInfo> {
        let ntdll: [u16; 10] = [
            b'n' as u16,
            b't' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `ntdll.dll` is always mapped in every Win32 process and `ntdll` is NUL-terminated.
        let module = unsafe { GetModuleHandleW(PCWSTR(ntdll.as_ptr())) }.ok()?;
        let proc_name = b"RtlGetVersion\0";
        // SAFETY: `module` is a valid loaded module handle and `proc_name` is a
        // valid null-terminated ASCII export name.
        let proc_addr = unsafe { GetProcAddress(module, PCSTR(proc_name.as_ptr())) }?;
        // SAFETY: `RtlGetVersion` has signature `extern "system" fn(*mut OSVERSIONINFOW) -> NTSTATUS (i32)`.
        let rtl_get_version: RtlGetVersionFn = unsafe { transmute(proc_addr) };

        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is initialized with the exact struct size and lives for the call.
        let status = unsafe { rtl_get_version(&mut info) };
        if status == 0 {
            Some(OsBuildInfo {
                major: info.dwMajorVersion,
                minor: info.dwMinorVersion,
                build: info.dwBuildNumber,
                arch: std::env::consts::ARCH,
            })
        } else {
            None
        }
    }

    pub(super) fn install(crashes_dir: &Path) -> io::Result<CrashHandlerStatus> {
        fs::create_dir_all(crashes_dir)?;
        // Reserve one slot for a potential crash during this session.
        let pruned_old_dumps = prune_crash_dumps(crashes_dir, MAX_CRASH_DUMPS.saturating_sub(1))?;

        if HANDLER_INSTALLED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(CrashHandlerStatus {
                installed: false,
                planned_dump_name: None,
                pruned_old_dumps,
            });
        }

        // Roll back `HANDLER_INSTALLED` on early error so a later retry isn't wedged.
        struct InstallGuard(bool);
        impl Drop for InstallGuard {
            fn drop(&mut self) {
                if !self.0 {
                    HANDLER_INSTALLED.store(false, Ordering::Release);
                }
            }
        }
        let mut install_guard = InstallGuard(false);

        let pid = std::process::id();
        let file_name = build_dump_file_name(pid, current_unix_secs());
        let full_path = crashes_dir.join(&file_name);
        let wide: Vec<u16> = full_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        if wide.len() > MAX_DUMP_PATH_UTF16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "crash dump path exceeds static UTF-16 buffer",
            ));
        }

        let dbghelp: [u16; 12] = [
            b'd' as u16,
            b'b' as u16,
            b'g' as u16,
            b'h' as u16,
            b'e' as u16,
            b'l' as u16,
            b'p' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `dbghelp` is a valid null-terminated UTF-16 DLL name. Restricting
        // search strictly to System32 prevents DLL search-order hijacking (SAF-H1).
        // Keeping the loaded module handle alive avoids acquiring the loader lock
        // inside the unhandled exception filter.
        let module =
            unsafe { LoadLibraryExW(PCWSTR(dbghelp.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|err| io::Error::other(format!("failed to load dbghelp.dll: {err}")))?;
        let sym = b"MiniDumpWriteDump\0";
        // SAFETY: `module` is valid and `sym` is a valid null-terminated ASCII export name.
        let proc = unsafe { GetProcAddress(module, PCSTR(sym.as_ptr())) }.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MiniDumpWriteDump export missing in dbghelp.dll",
            )
        })?;

        // Resolve `SetUnhandledExceptionFilter` from `kernel32.dll` directly so
        // `crates/platform-win` does not require the extra `Win32_System_Kernel` feature.
        let kernel32: [u16; 13] = [
            b'k' as u16,
            b'e' as u16,
            b'r' as u16,
            b'n' as u16,
            b'e' as u16,
            b'l' as u16,
            b'3' as u16,
            b'2' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `kernel32.dll` is always mapped in every Win32 process and NUL-terminated.
        let k32 = unsafe { GetModuleHandleW(PCWSTR(kernel32.as_ptr())) }
            .map_err(|err| io::Error::other(format!("failed to get kernel32.dll: {err}")))?;
        let set_filter_sym = b"SetUnhandledExceptionFilter\0";
        // SAFETY: `k32` is valid and `set_filter_sym` is a valid null-terminated ASCII export name.
        let set_filter_proc = unsafe { GetProcAddress(k32, PCSTR(set_filter_sym.as_ptr())) }
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "SetUnhandledExceptionFilter export missing in kernel32.dll",
                )
            })?;
        // SAFETY: `SetUnhandledExceptionFilter` matches `SetUnhandledExceptionFilterFn`.
        let set_filter: SetUnhandledExceptionFilterFn = unsafe { transmute(set_filter_proc) };

        for (dst, &unit) in DUMP_PATH_UTF16.iter().zip(wide.iter()) {
            dst.store(unit, Ordering::Relaxed);
        }
        DUMP_PATH_LEN.store(wide.len(), Ordering::Release);
        MINIDUMP_FN_ADDR.store(proc as usize, Ordering::Release);
        install_guard.0 = true;

        // SAFETY: `unhandled_exception_filter` uses the required `extern "system"`
        // ABI, performs zero heap allocations, acquires zero locks, and returns
        // `EXCEPTION_CONTINUE_SEARCH`.
        let _prev = unsafe { set_filter(Some(unhandled_exception_filter)) };

        Ok(CrashHandlerStatus {
            installed: true,
            planned_dump_name: Some(file_name),
            pruned_old_dumps,
        })
    }

    unsafe extern "system" fn unhandled_exception_filter(exception_info: *const c_void) -> i32 {
        // Guard against recursive faults while writing the dump.
        if CRASH_IN_PROGRESS.swap(true, Ordering::AcqRel) {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        let fn_addr = MINIDUMP_FN_ADDR.load(Ordering::Acquire);
        let path_len = DUMP_PATH_LEN.load(Ordering::Acquire);
        if fn_addr == 0 || path_len == 0 || path_len > MAX_DUMP_PATH_UTF16 {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        let mut stack_path = [0u16; MAX_DUMP_PATH_UTF16];
        for (dst, src) in stack_path[..path_len]
            .iter_mut()
            .zip(DUMP_PATH_UTF16[..path_len].iter())
        {
            *dst = src.load(Ordering::Relaxed);
        }
        stack_path[path_len - 1] = 0;

        // SAFETY: `stack_path` is a valid null-terminated UTF-16 path copied onto
        // the stack with zero heap allocation.
        let Ok(file_handle) = (unsafe {
            CreateFileW(
                PCWSTR(stack_path.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ,
                None,
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }) else {
            return EXCEPTION_CONTINUE_SEARCH;
        };

        if file_handle.is_invalid() || file_handle == HANDLE(null_mut()) {
            return EXCEPTION_CONTINUE_SEARCH;
        }

        // SAFETY: `fn_addr` was resolved from `dbghelp.dll!MiniDumpWriteDump`
        // during startup with the exact `MiniDumpWriteDumpFn` ABI.
        let write_dump: MiniDumpWriteDumpFn = unsafe { transmute(fn_addr) };

        // SAFETY: `GetCurrentProcess` is a lock-free pseudo-handle accessor valid during exception handling.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: `GetCurrentProcessId` is a lock-free accessor valid during exception handling.
        let pid = unsafe { GetCurrentProcessId() };
        // SAFETY: `GetCurrentThreadId` is a lock-free accessor valid during exception handling.
        let tid = unsafe { GetCurrentThreadId() };

        let exc_param = MiniDumpExceptionInformation {
            thread_id: tid,
            exception_pointers: exception_info,
            client_pointers: 0,
        };
        let exc_ptr = if exception_info.is_null() {
            null()
        } else {
            &exc_param
        };

        // SAFETY: `process` and `file_handle` are valid handles; `exc_ptr` is
        // either null or points to a live stack `MiniDumpExceptionInformation`.
        let _ = unsafe {
            write_dump(
                process,
                pid,
                file_handle,
                MINI_DUMP_NORMAL,
                exc_ptr,
                null(),
                null(),
            )
        };

        // SAFETY: `file_handle` was opened by `CreateFileW` above and is closed once.
        let _ = unsafe { CloseHandle(file_handle) };

        EXCEPTION_CONTINUE_SEARCH
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("albumen-{label}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn build_dump_file_name_contains_no_paths() {
        let name = build_dump_file_name(4242, 1_700_000_123);
        assert_eq!(name, "albumen-4242-1700000123.dmp");
        assert!(is_albumen_dump_name(&name));
        assert!(!name.contains('\\'));
        assert!(!name.contains('/'));
    }

    #[test]
    fn prune_crash_dumps_keeps_five_newest_and_ignores_other_files() {
        let dir = TempDirGuard::new("crash-prune");
        let keep_unrelated = dir.0.join("notes.txt");
        File::create(&keep_unrelated)
            .and_then(|mut f| f.write_all(b"keep"))
            .expect("write unrelated");

        for i in 0..8u64 {
            let path = dir.0.join(build_dump_file_name(100, 1_700_000_000 + i));
            File::create(&path)
                .and_then(|mut f| f.write_all(b"dmp"))
                .expect("write dump");
            thread::sleep(Duration::from_millis(15));
        }

        let removed = prune_crash_dumps(&dir.0, MAX_CRASH_DUMPS).expect("prune");
        assert_eq!(removed, 3);
        assert!(keep_unrelated.exists());

        let remaining = list_crash_dumps_newest_first(&dir.0).expect("list");
        assert_eq!(remaining.len(), MAX_CRASH_DUMPS);
        assert_eq!(remaining[0].1, "albumen-100-1700000007.dmp");
        assert_eq!(remaining[4].1, "albumen-100-1700000003.dmp");

        let latest = latest_crash_dump(&dir.0)
            .expect("latest")
            .expect("some dump");
        assert_eq!(
            latest.file_name().and_then(|s| s.to_str()),
            Some("albumen-100-1700000007.dmp")
        );
    }

    #[test]
    fn os_build_info_is_populated_and_privacy_safe() {
        let info = os_build_info();
        assert!(!info.arch.is_empty());
        #[cfg(windows)]
        assert!(info.major >= 10, "unexpected Windows major: {}", info.major);
    }
}
