//! Safe overlapped `ReadDirectoryChangesW` directory watcher (M1 WP4, ADR 0006).

use std::io;
use std::path::{Path, PathBuf};

/// Filesystem change notification emitted by [`WatchHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// A file or directory beneath the watched root was added, modified, renamed, or removed.
    Changed(PathBuf),
    /// The kernel notification buffer overflowed; callers must schedule a full rescan.
    Overflow,
    /// The watched root became unavailable (e.g., removable drive ejected or share dropped).
    RootUnavailable,
}

/// Active directory watcher handle; stops and joins its worker thread on drop.
#[derive(Debug)]
pub struct WatchHandle {
    #[cfg(windows)]
    inner: Option<win::InnerWatch>,
}

impl WatchHandle {
    /// Starts recursively watching `root`, invoking `on_event` on a background thread.
    #[cfg(windows)]
    pub fn start(root: &Path, on_event: impl Fn(WatchEvent) + Send + 'static) -> io::Result<Self> {
        let inner = win::start(root, Box::new(on_event))?;
        Ok(Self { inner: Some(inner) })
    }

    /// Non-Windows stub returning `ErrorKind::Unsupported`.
    #[cfg(not(windows))]
    pub fn start(
        _root: &Path,
        _on_event: impl Fn(WatchEvent) + Send + 'static,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ReadDirectoryChangesW watcher is only available on Windows",
        ))
    }

    /// Signals the watcher thread to cancel promptly and joins it.
    pub fn stop(mut self) {
        #[cfg(windows)]
        if let Some(inner) = self.inner.take() {
            inner.stop();
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(inner) = self.inner.take() {
            inner.stop();
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::{OsString, c_void};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_DEVICE_REMOVED, ERROR_INVALID_HANDLE,
        ERROR_INVALID_PARAMETER, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NETNAME_DELETED,
        ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND, HANDLE,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        ReadDirectoryChangesW,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{
        CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
    };

    use super::WatchEvent;
    use crate::fs::to_extended_length_path;

    const NOTIFY_BUF_U64_LEN: usize = 8192; // 64 KiB, 8-byte aligned

    #[derive(Debug)]
    struct OwnedEvent(HANDLE);

    // SAFETY: Win32 event kernel objects are safe to signal/close from another thread
    // while `OwnedEvent` enforces unique ownership and closes once on drop.
    unsafe impl Send for OwnedEvent {}
    // SAFETY: `SetEvent` is thread-safe on a valid Win32 event handle.
    unsafe impl Sync for OwnedEvent {}

    impl OwnedEvent {
        fn new_manual_reset() -> io::Result<Self> {
            // SAFETY: No security attributes or name; creates a valid manual-reset unsignaled event.
            let handle = unsafe { CreateEventW(None, true, false, None) }.map_err(win_err_to_io)?;
            Ok(Self(handle))
        }

        fn handle(&self) -> HANDLE {
            self.0
        }

        fn set(&self) {
            // SAFETY: `self.0` is a valid event handle owned by `self`.
            let _ = unsafe { SetEvent(self.0) };
        }

        fn reset(&self) {
            // SAFETY: `self.0` is a valid event handle owned by `self`.
            let _ = unsafe { ResetEvent(self.0) };
        }
    }

    impl Drop for OwnedEvent {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is owned exclusively by `self` and closed once on drop.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    #[derive(Debug)]
    pub(super) struct InnerWatch {
        stop_flag: Arc<AtomicBool>,
        stop_event: Arc<OwnedEvent>,
        thread: Option<JoinHandle<()>>,
    }

    impl InnerWatch {
        pub(super) fn stop(mut self) {
            self.stop_flag.store(true, Ordering::Release);
            self.stop_event.set();
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    pub(super) fn start(
        root: &Path,
        on_event: Box<dyn Fn(WatchEvent) + Send + 'static>,
    ) -> io::Result<InnerWatch> {
        let extended = to_extended_length_path(root);
        let dir_file = OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .custom_flags(
                (FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED | FILE_FLAG_OPEN_REPARSE_POINT)
                    .0,
            )
            .open(&extended)?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_event = Arc::new(OwnedEvent::new_manual_reset()?);
        let io_event = OwnedEvent::new_manual_reset()?;
        let root_owned = root.to_path_buf();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<()>>(1);

        let thread_stop = Arc::clone(&stop_flag);
        let thread_stop_ev = Arc::clone(&stop_event);
        let thread = thread::Builder::new()
            .name("albumen-dir-watch".to_owned())
            .spawn(move || {
                watch_loop(
                    dir_file,
                    &root_owned,
                    io_event,
                    &thread_stop,
                    &thread_stop_ev,
                    &*on_event,
                    ready_tx,
                );
            })?;

        // Wait until the first `ReadDirectoryChangesW` request is queued in the
        // kernel so changes made right after `start()` returns are never missed (arch H-04).
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(InnerWatch {
                stop_flag,
                stop_event,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(io::Error::other(
                    "watcher thread exited before becoming ready",
                ))
            }
        }
    }

    fn watch_loop(
        dir_file: File,
        root: &Path,
        io_event: OwnedEvent,
        stop_flag: &AtomicBool,
        stop_event: &OwnedEvent,
        on_event: &(dyn Fn(WatchEvent) + Send),
        ready_tx: mpsc::SyncSender<io::Result<()>>,
    ) {
        let dir_handle = HANDLE(dir_file.as_raw_handle());
        let mut buf = vec![0u64; NOTIFY_BUF_U64_LEN];
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_SIZE;
        let mut ready_tx = Some(ready_tx);

        while !stop_flag.load(Ordering::Acquire) {
            io_event.reset();
            let mut overlapped = OVERLAPPED {
                hEvent: io_event.handle(),
                ..OVERLAPPED::default()
            };
            let buf_bytes_len = std::mem::size_of_val(buf.as_slice()) as u32;

            // SAFETY: `dir_handle` is a valid overlapped directory handle held alive by
            // `dir_file`; `buf` stays allocated and unmoved until `GetOverlappedResult`
            // completes or `CancelIoEx` finishes; `overlapped` remains valid on this stack
            // frame until completion is awaited.
            let issue_res = unsafe {
                ReadDirectoryChangesW(
                    dir_handle,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes_len,
                    true,
                    filter,
                    None,
                    Some(&mut overlapped),
                    None,
                )
            };

            if let Err(err) = issue_res {
                let code = err.code().0 as u32;
                if code != ERROR_IO_PENDING.to_hresult().0 as u32 {
                    if is_overflow(code) {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                        on_event(WatchEvent::Overflow);
                        continue;
                    }
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(win_err_to_io(err)));
                    } else {
                        handle_watch_error(code, on_event);
                    }
                    break;
                }
            }

            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Ok(()));
            }

            let handles = [io_event.handle(), stop_event.handle()];
            // SAFETY: Both handles are valid event handles kept alive for the wait.
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let mut bytes_returned: u32 = 0;
                // SAFETY: `dir_handle` and `overlapped` match the active request issued above.
                match unsafe {
                    GetOverlappedResult(dir_handle, &overlapped, &mut bytes_returned, false)
                } {
                    Ok(()) => {
                        if bytes_returned == 0 {
                            on_event(WatchEvent::Overflow);
                        } else {
                            let byte_slice = as_bytes(&buf, bytes_returned as usize);
                            parse_notify_buffer(byte_slice, root, on_event);
                        }
                    }
                    Err(err) => {
                        let code = err.code().0 as u32;
                        if code == ERROR_IO_INCOMPLETE.to_hresult().0 as u32 {
                            // Defensive drain so `overlapped`/`buf` never leave scope while pending (SAF-L2).
                            // SAFETY: `dir_handle` and `overlapped` match the pending request above.
                            let _ = unsafe { CancelIoEx(dir_handle, Some(&overlapped)) };
                            let mut discarded: u32 = 0;
                            // SAFETY: Blocking wait releases kernel references to `overlapped`/`buf`.
                            let _ = unsafe {
                                GetOverlappedResult(dir_handle, &overlapped, &mut discarded, true)
                            };
                            continue;
                        }
                        if code == ERROR_OPERATION_ABORTED.to_hresult().0 as u32 {
                            break;
                        }
                        handle_watch_error(code, on_event);
                        if !is_overflow(code) {
                            break;
                        }
                    }
                }
            } else {
                // Stop requested (or wait failure): cancel the pending I/O and drain
                // completion before `overlapped` and `buf` leave scope.
                // SAFETY: `dir_handle` and `overlapped` match the active request issued above.
                let _ = unsafe { CancelIoEx(dir_handle, Some(&overlapped)) };
                let mut discarded: u32 = 0;
                // SAFETY: Waits until kernel releases `overlapped` and `buf`.
                let _ =
                    unsafe { GetOverlappedResult(dir_handle, &overlapped, &mut discarded, true) };
                break;
            }
        }
    }

    fn as_bytes(buf: &[u64], bytes_returned: usize) -> &[u8] {
        let cap = std::mem::size_of_val(buf);
        let len = bytes_returned.min(cap);
        // SAFETY: `buf` is initialized `Vec<u64>`, so reading `len <= cap` bytes is valid.
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) }
    }

    fn parse_notify_buffer(bytes: &[u8], root: &Path, on_event: &(dyn Fn(WatchEvent) + Send)) {
        let mut offset = 0usize;
        // Fixed prefix before `FileName`: NextEntryOffset (4) + Action (4) + FileNameLength (4).
        // Do not compare against `size_of::<FILE_NOTIFY_INFORMATION>()` (16 bytes with padding),
        // which would skip a 1-character filename (14 bytes total).
        while offset + 12 <= bytes.len() {
            let next_off = u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as usize;
            let name_len = u32::from_le_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
            ]) as usize;
            let name_start = offset + 12;
            let Some(name_end) = name_start.checked_add(name_len) else {
                break;
            };
            if name_end > bytes.len() || !name_len.is_multiple_of(2) {
                break;
            }
            let wide: Vec<u16> = bytes[name_start..name_end]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let rel = OsString::from_wide(&wide);
            on_event(WatchEvent::Changed(root.join(rel)));

            if next_off == 0 {
                break;
            }
            let Some(next) = offset.checked_add(next_off) else {
                break;
            };
            if next <= offset || next >= bytes.len() {
                break;
            }
            offset = next;
        }
    }

    fn is_overflow(hr: u32) -> bool {
        hr == ERROR_NOTIFY_ENUM_DIR.to_hresult().0 as u32
    }

    fn handle_watch_error(hr: u32, on_event: &(dyn Fn(WatchEvent) + Send)) {
        if is_overflow(hr) {
            on_event(WatchEvent::Overflow);
        } else if hr == ERROR_DEVICE_REMOVED.to_hresult().0 as u32
            || hr == ERROR_NETNAME_DELETED.to_hresult().0 as u32
            || hr == ERROR_ACCESS_DENIED.to_hresult().0 as u32
            || hr == ERROR_INVALID_HANDLE.to_hresult().0 as u32
            || hr == ERROR_INVALID_PARAMETER.to_hresult().0 as u32
            || hr == ERROR_PATH_NOT_FOUND.to_hresult().0 as u32
        {
            on_event(WatchEvent::RootUnavailable);
        }
    }

    fn win_err_to_io(err: windows::core::Error) -> io::Error {
        let raw = err.code().0;
        if (raw as u32 & 0xFFFF_0000) == 0x8007_0000 {
            io::Error::from_raw_os_error(raw & 0xFFFF)
        } else {
            io::Error::other(format!("Win32 error HRESULT 0x{:08X}", raw as u32))
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn watches_create_modify_rename_delete_and_stops_quickly() {
        let tmp_dir =
            std::env::temp_dir().join(format!("albumen-watch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let (tx, rx) = mpsc::channel();
        let handle = WatchHandle::start(&tmp_dir, move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();

        let a = tmp_dir.join("a.jpg");
        let b = tmp_dir.join("b.jpg");
        {
            let mut f = File::create(&a).unwrap();
            f.write_all(b"first").unwrap();
        }
        {
            let mut f = fs::OpenOptions::new().append(true).open(&a).unwrap();
            f.write_all(b"-more").unwrap();
        }
        fs::rename(&a, &b).unwrap();
        fs::remove_file(&b).unwrap();

        let mut saw_event = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(WatchEvent::Changed(_)) = rx.recv_timeout(Duration::from_millis(100)) {
                saw_event = true;
                break;
            }
        }
        assert!(saw_event, "expected at least one filesystem change event");

        let stop_start = Instant::now();
        handle.stop();
        assert!(
            stop_start.elapsed() < Duration::from_millis(1000),
            "watcher stop exceeded 1000 ms: {:?}",
            stop_start.elapsed()
        );
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
