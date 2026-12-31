//! Single-instance DACL-restricted named pipe IPC (M1 WP3, ADR 0016, ADR 0022).
//!
//! Creates a per-user named pipe (`\\.\pipe\Albumen-<UserSID>`) protected by a
//! current-user-only DACL (`D:(A;;GA;;;<UserSID>)`), with 4-byte little-endian
//! length framing capped at [`MAX_IPC_MESSAGE_BYTES`] (`64 KiB`).
#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

/// Hard upper bound on a single IPC payload (64 KiB).
pub const MAX_IPC_MESSAGE_BYTES: usize = 64 * 1024;

/// Default connection timeout when forwarding to an existing instance.
pub const DEFAULT_SEND_TIMEOUT_MS: u32 = 250;

const MAX_PIPE_BUSY_RETRIES: u32 = 5;

/// Outcome of attempting to forward a message to an already-running instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcSendOutcome {
    Sent,
    NoInstance,
    Error(String),
}

/// Validates that `user_sid` matches a canonical Windows SID string (`S-\d+(-\d+)+`).
pub fn is_valid_sid_str(user_sid: &str) -> bool {
    let Some(rest) = user_sid.strip_prefix("S-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let Some(rev) = parts.next() else {
        return false;
    };
    if rev.is_empty() || !rev.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut count = 0usize;
    for seg in parts {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        count += 1;
    }
    count >= 1
}

/// Builds the current-user-only SDDL DACL string granting full access strictly
/// to `user_sid`.
///
/// Use [`try_build_user_only_sddl`] when validating untrusted external SID strings.
pub fn build_user_only_sddl(user_sid: &str) -> String {
    format!("D:(A;;GA;;;{user_sid})")
}

/// Validates `user_sid` before constructing the current-user-only SDDL string.
pub fn try_build_user_only_sddl(user_sid: &str) -> io::Result<String> {
    if !is_valid_sid_str(user_sid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Windows SID syntax for SDDL DACL",
        ));
    }
    Ok(build_user_only_sddl(user_sid))
}

/// Builds the canonical named pipe path for `user_sid` and optional `suffix`.
pub fn pipe_path_for_sid(user_sid: &str, suffix: Option<&str>) -> String {
    match suffix {
        Some(s) if !s.is_empty() => format!(r"\\.\pipe\Albumen-{user_sid}-{s}"),
        _ => format!(r"\\.\pipe\Albumen-{user_sid}"),
    }
}

/// Encodes a payload with a 4-byte little-endian length prefix.
pub fn encode_framed_message(payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_IPC_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "IPC payload {} bytes exceeds limit {MAX_IPC_MESSAGE_BYTES}",
                payload.len()
            ),
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "IPC payload too large"))?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decodes a 4-byte little-endian length prefix, rejecting oversized frames.
pub fn decode_frame_len(header: [u8; 4]) -> io::Result<usize> {
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_IPC_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("IPC frame length {len} exceeds limit {MAX_IPC_MESSAGE_BYTES}"),
        ));
    }
    Ok(len)
}

/// Stoppable server listening on a single-instance named pipe.
pub struct PipeServer {
    pipe_name: String,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for PipeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeServer")
            .field("pipe_name", &self.pipe_name)
            .field("stopped", &self.stop_flag.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_NO_DATA,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OPEN_NO_RECALL, FILE_READ_ATTRIBUTES,
        PIPE_ACCESS_INBOUND, ReadFile, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    };
    use windows::Win32::System::IO::CancelSynchronousIo;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::core::{PCWSTR, PWSTR};

    const PIPE_BUFFER_BYTES: u32 = (MAX_IPC_MESSAGE_BYTES + 4) as u32;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CLIENT_OPEN_FLAGS: u32 =
        FILE_FLAG_OPEN_NO_RECALL.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned Win32 handle obtained from a
                // succeeding API call and closed exactly once on drop.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalAllocGuard(*mut c_void);

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by a Win32 API documented to
                // require `LocalFree` (`ConvertSidToStringSidW` /
                // `ConvertStringSecurityDescriptorToSecurityDescriptorW`).
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0)));
                }
            }
        }
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        let mut wide: Vec<u16> = std::ffi::OsStr::new(s).encode_wide().collect();
        wide.push(0);
        wide
    }

    fn query_token_user_buf(token: HANDLE) -> io::Result<Vec<u64>> {
        let mut needed: u32 = 0;
        // SAFETY: Querying required buffer length with `tokeninformation = None`
        // and `length = 0` is documented to write the required size to `needed`.
        unsafe {
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        }
        let min_size = size_of::<TOKEN_USER>();
        if (needed as usize) < min_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GetTokenInformation returned buffer smaller than TOKEN_USER",
            ));
        }

        // 8-byte-aligned backing storage satisfies `TOKEN_USER` alignment (SAF-H2).
        let words = (needed as usize).div_ceil(size_of::<u64>());
        let mut buf = vec![0u64; words];
        let cap = (buf.len() * size_of::<u64>()) as u32;
        let mut returned: u32 = 0;
        // SAFETY: `buf` is 8-byte aligned with `cap` writable bytes and remains
        // alive for as long as callers inspect `TOKEN_USER`.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                cap,
                &mut returned,
            )
            .map_err(win_err_to_io)?;
        }
        if (returned as usize) < min_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "GetTokenInformation populated fewer bytes than TOKEN_USER",
            ));
        }
        // SAFETY: `buf` is 8-byte aligned and holds at least `size_of::<TOKEN_USER>()`
        // bytes initialized by `GetTokenInformation(TokenUser)`.
        let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
        if token_user.User.Sid.0.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TOKEN_USER returned null SID pointer",
            ));
        }
        Ok(buf)
    }

    pub(super) fn current_user_sid() -> io::Result<String> {
        let mut token = HANDLE::default();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the
        // calling process; `token` is a valid out pointer initialized on success.
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                .map_err(win_err_to_io)?;
        }
        let token = OwnedHandle(token);
        let buf = query_token_user_buf(token.0)?;
        // SAFETY: `query_token_user_buf` guarantees 8-byte alignment, size >= `TOKEN_USER`,
        // and a non-null `User.Sid`.
        let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };

        let mut sid_str = PWSTR::null();
        // SAFETY: `token_user.User.Sid` points inside live `buf`; on success
        // `sid_str` is a NUL-terminated UTF-16 string freed via `LocalAllocGuard`.
        unsafe {
            ConvertSidToStringSidW(token_user.User.Sid, &mut sid_str).map_err(win_err_to_io)?;
        }
        let _sid_guard = LocalAllocGuard(sid_str.0.cast::<c_void>());

        // SAFETY: `sid_str` is valid and NUL-terminated per `ConvertSidToStringSidW`.
        let s = unsafe { sid_str.to_string() }
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(s)
    }

    fn verify_pipe_server_same_user(pipe_handle: HANDLE) -> io::Result<()> {
        let mut server_pid: u32 = 0;
        // SAFETY: `pipe_handle` is a connected client pipe handle opened with
        // `FILE_READ_ATTRIBUTES`; `server_pid` is a valid writable `u32`.
        unsafe {
            GetNamedPipeServerProcessId(pipe_handle, &mut server_pid).map_err(win_err_to_io)?;
        }

        // SAFETY: Opens server process strictly for limited token query (no write access).
        let server_proc =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) }
                .map_err(win_err_to_io)?;
        let server_proc = OwnedHandle(server_proc);

        let mut server_token = HANDLE::default();
        // SAFETY: `server_proc.0` is an open process handle with `PROCESS_QUERY_LIMITED_INFORMATION`.
        unsafe {
            OpenProcessToken(server_proc.0, TOKEN_QUERY, &mut server_token)
                .map_err(win_err_to_io)?;
        }
        let server_token = OwnedHandle(server_token);

        let mut cur_token = HANDLE::default();
        // SAFETY: `GetCurrentProcess` returns the calling process pseudo-handle.
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut cur_token)
                .map_err(win_err_to_io)?;
        }
        let cur_token = OwnedHandle(cur_token);

        let srv_buf = query_token_user_buf(server_token.0)?;
        let cur_buf = query_token_user_buf(cur_token.0)?;
        // SAFETY: Both buffers were validated by `query_token_user_buf`.
        let srv_sid = unsafe { (&*srv_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: Same guarantee as `srv_sid`.
        let cur_sid = unsafe { (&*cur_buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };

        // SAFETY: Both SID pointers are valid and backed by live `srv_buf`/`cur_buf`.
        unsafe { EqualSid(cur_sid, srv_sid) }.map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to send IPC message to pipe owned by another user",
            )
        })
    }

    fn build_security_descriptor(
        sddl: &str,
    ) -> io::Result<(PSECURITY_DESCRIPTOR, LocalAllocGuard)> {
        let wide = wide_nul(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `wide` is NUL-terminated; on success `sd.0` is allocated by
        // Windows and freed exactly once by the returned `LocalAllocGuard`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(win_err_to_io)?;
        }
        let guard = LocalAllocGuard(sd.0);
        Ok((sd, guard))
    }

    fn win_err_to_io(err: windows::core::Error) -> io::Error {
        let code = err.code().0;
        let win32 = if (code as u32 & 0xFFFF_0000) == 0x8007_0000 {
            (code as u32 & 0xFFFF) as i32
        } else {
            code
        };
        io::Error::from_raw_os_error(win32)
    }

    pub(super) fn try_send_named(
        pipe_name: &str,
        message: &[u8],
        timeout_ms: u32,
    ) -> IpcSendOutcome {
        let framed = match encode_framed_message(message) {
            Ok(f) => f,
            Err(e) => return IpcSendOutcome::Error(e.to_string()),
        };

        let mut busy_retries = 0u32;
        let mut file = loop {
            match OpenOptions::new()
                .access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES.0)
                .custom_flags(CLIENT_OPEN_FLAGS)
                .open(pipe_name)
            {
                Ok(f) => break f,
                Err(err) => {
                    let raw = err.raw_os_error().unwrap_or(0) as u32;
                    if raw == ERROR_FILE_NOT_FOUND.0 {
                        return IpcSendOutcome::NoInstance;
                    }
                    if raw == ERROR_PIPE_BUSY.0 {
                        if busy_retries >= MAX_PIPE_BUSY_RETRIES {
                            return IpcSendOutcome::Error("pipe busy timeout".to_string());
                        }
                        busy_retries += 1;
                        let wide = wide_nul(pipe_name);
                        // SAFETY: `wide` is a valid NUL-terminated UTF-16 pipe name.
                        let ok = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), timeout_ms) };
                        if ok.as_bool() {
                            continue;
                        }
                        return IpcSendOutcome::Error("pipe busy timeout".to_string());
                    }
                    return IpcSendOutcome::Error(err.to_string());
                }
            }
        };

        // Verify the connected pipe server runs under the same user SID BEFORE sending paths.
        if let Err(err) = verify_pipe_server_same_user(HANDLE(file.as_raw_handle())) {
            return IpcSendOutcome::Error(err.to_string());
        }

        if let Err(err) = file.write_all(&framed) {
            return IpcSendOutcome::Error(err.to_string());
        }
        let _ = file.flush();
        IpcSendOutcome::Sent
    }

    fn wake_server(pipe_name: &str) {
        // Connect anonymously and close immediately to unblock `ConnectNamedPipe`.
        let _ = OpenOptions::new()
            .access_mode(GENERIC_WRITE)
            .custom_flags(CLIENT_OPEN_FLAGS)
            .open(pipe_name);
    }

    fn read_exact_pipe(handle: HANDLE, mut buf: &mut [u8]) -> io::Result<bool> {
        while !buf.is_empty() {
            let mut read_n: u32 = 0;
            // SAFETY: `handle` is an open connected pipe handle; `buf` is valid
            // writable memory for the duration of this synchronous `ReadFile`.
            let res = unsafe { ReadFile(handle, Some(buf), Some(&mut read_n), None) };
            match res {
                Ok(()) => {
                    if read_n == 0 {
                        return Ok(false);
                    }
                    let got = read_n as usize;
                    if got > buf.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "ReadFile returned more bytes than buffer length",
                        ));
                    }
                    buf = &mut buf[got..];
                }
                Err(e) => {
                    let ioe = win_err_to_io(e);
                    if ioe.raw_os_error() == Some(ERROR_BROKEN_PIPE.0 as i32) {
                        return Ok(false);
                    }
                    return Err(ioe);
                }
            }
        }
        Ok(true)
    }

    pub(super) fn start_server(
        pipe_name: String,
        on_message: Box<dyn Fn(String) + Send + 'static>,
    ) -> io::Result<PipeServer> {
        let sid = current_user_sid()?;
        let sddl = try_build_user_only_sddl(&sid)?;
        let (sd, _sd_guard) = build_security_descriptor(&sddl)?;
        let wide_name = wide_nul(&pipe_name);

        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };

        // SAFETY: `wide_name` is NUL-terminated and `sa` points to a live
        // current-user-only `SECURITY_DESCRIPTOR` for the duration of the call.
        // `PIPE_REJECT_REMOTE_CLIENTS` blocks remote SMB connections (SAF-M3).
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_name.as_ptr()),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                PIPE_BUFFER_BYTES,
                DEFAULT_SEND_TIMEOUT_MS,
                Some(ptr::from_ref(&sa)),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // Transfer raw pointer value as usize for `Send` into the server thread.
        let raw_handle = handle.0 as usize;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("albumen-ipc-pipe".to_string())
            .spawn(move || {
                let pipe = OwnedHandle(HANDLE(raw_handle as *mut c_void));
                while !stop_clone.load(Ordering::Acquire) {
                    // SAFETY: `pipe.0` is an owned valid server pipe handle.
                    let connected = unsafe { ConnectNamedPipe(pipe.0, None) };
                    let connect_err = match connected {
                        Ok(()) => None,
                        Err(e) => win_err_to_io(e).raw_os_error().map(|c| c as u32),
                    };
                    let is_ok = match connect_err {
                        None => true,
                        // Client connected before `ConnectNamedPipe`, or already wrote its
                        // framed payload and closed its handle (`ERROR_NO_DATA`); proceed to
                        // `ReadFile` to drain any buffered message before disconnecting.
                        Some(code) if code == ERROR_PIPE_CONNECTED.0 || code == ERROR_NO_DATA.0 => {
                            true
                        }
                        Some(code) if code == ERROR_INVALID_HANDLE.0 => break,
                        Some(_) => false,
                    };
                    if !is_ok {
                        // SAFETY: Reset the pipe instance before backing off to avoid busy-spinning.
                        unsafe {
                            let _ = DisconnectNamedPipe(pipe.0);
                        }
                        thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    if stop_clone.load(Ordering::Acquire) {
                        // SAFETY: `pipe.0` is connected and owned by this thread.
                        unsafe {
                            let _ = DisconnectNamedPipe(pipe.0);
                        }
                        break;
                    }

                    let mut hdr = [0u8; 4];
                    if matches!(read_exact_pipe(pipe.0, &mut hdr), Ok(true))
                        && let Ok(len) = decode_frame_len(hdr)
                        && len > 0
                    {
                        let mut payload = vec![0u8; len];
                        if matches!(read_exact_pipe(pipe.0, &mut payload), Ok(true))
                            && let Ok(text) = String::from_utf8(payload)
                        {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                on_message(text);
                            }));
                        }
                    }

                    // SAFETY: Disconnects client instance so the loop can accept the next.
                    unsafe {
                        let _ = DisconnectNamedPipe(pipe.0);
                    }
                }
            })?;

        Ok(PipeServer {
            pipe_name,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub(super) fn stop_server(server: &mut PipeServer) {
        if server.worker.is_none() {
            return;
        }
        server.stop_flag.store(true, Ordering::Release);
        let Some(worker) = server.worker.take() else {
            return;
        };
        // One wakeup is not enough. The thread can be on its way back to waiting, when nothing can
        // connect, or wait for a program that has connected and says nothing.
        let started = std::time::Instant::now();
        while !worker.is_finished() {
            if started.elapsed() > STOPS_WITHIN {
                return;
            }
            // SAFETY: `worker` owns the handle of its thread, which stays valid while it is
            // borrowed here. The call only cancels a read or a wait of that thread, and it does
            // nothing if there is none.
            let _ = unsafe { CancelSynchronousIo(HANDLE(worker.as_raw_handle())) };
            wake_server(&server.pipe_name);
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = worker.join();
    }

    /// The thread holds nothing that would be missed after this.
    const STOPS_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);
}

#[cfg(not(windows))]
mod win_impl {
    use super::*;

    pub(super) fn current_user_sid() -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "named pipe IPC is Windows-only",
        ))
    }

    pub(super) fn try_send_named(
        _pipe_name: &str,
        _message: &[u8],
        _timeout_ms: u32,
    ) -> IpcSendOutcome {
        IpcSendOutcome::NoInstance
    }

    pub(super) fn start_server(
        _pipe_name: String,
        _on_message: Box<dyn Fn(String) + Send + 'static>,
    ) -> io::Result<PipeServer> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "named pipe IPC is Windows-only",
        ))
    }

    pub(super) fn stop_server(server: &mut PipeServer) {
        server.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = server.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Returns the calling user's Windows SID string (e.g. `S-1-5-21-...`).
pub fn current_user_sid() -> io::Result<String> {
    win_impl::current_user_sid()
}

/// Attempts to send a framed message to the running Albumen instance.
pub fn try_send_to_existing(message: &[u8]) -> IpcSendOutcome {
    try_send_to_pipe(None, message, DEFAULT_SEND_TIMEOUT_MS)
}

/// Attempts to send a framed message to the pipe with optional test `suffix`.
pub fn try_send_to_pipe(suffix: Option<&str>, message: &[u8], timeout_ms: u32) -> IpcSendOutcome {
    let Ok(sid) = current_user_sid() else {
        return IpcSendOutcome::NoInstance;
    };
    let name = pipe_path_for_sid(&sid, suffix);
    win_impl::try_send_named(&name, message, timeout_ms)
}

impl PipeServer {
    /// Starts the default per-user Albumen single-instance pipe server.
    pub fn start(on_message: Box<dyn Fn(String) + Send + 'static>) -> io::Result<Self> {
        Self::start_with_suffix(None, on_message)
    }

    /// Starts a per-user pipe server with an optional unique `suffix` (for tests).
    pub fn start_with_suffix(
        suffix: Option<&str>,
        on_message: Box<dyn Fn(String) + Send + 'static>,
    ) -> io::Result<Self> {
        let sid = current_user_sid()?;
        let name = pipe_path_for_sid(&sid, suffix);
        win_impl::start_server(name, on_message)
    }

    /// Returns the pipe path bound by this server.
    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Signals shutdown, wakes `ConnectNamedPipe`, and joins the server thread.
    pub fn shutdown(mut self) {
        win_impl::stop_server(&mut self);
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        win_impl::stop_server(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dacl_and_pipe_path_helpers() {
        let sddl = build_user_only_sddl("S-1-5-21-100-200-300-1001");
        assert_eq!(sddl, "D:(A;;GA;;;S-1-5-21-100-200-300-1001)");
        assert!(is_valid_sid_str("S-1-5-21-100-200-300-1001"));
        assert!(!is_valid_sid_str("S-1-5;evil"));
        assert!(!is_valid_sid_str("not-a-sid"));
        assert!(try_build_user_only_sddl("S-1-5-21-1)(A;;GA;;;WD").is_err());
        assert_eq!(
            pipe_path_for_sid("S-1-5-21-1", None),
            r"\\.\pipe\Albumen-S-1-5-21-1"
        );
        assert_eq!(
            pipe_path_for_sid("S-1-5-21-1", Some("test-42")),
            r"\\.\pipe\Albumen-S-1-5-21-1-test-42"
        );
    }

    #[test]
    fn frame_encoding_and_size_limit() {
        let encoded = encode_framed_message(b"hello").unwrap();
        assert_eq!(&encoded[..4], &5u32.to_le_bytes());
        assert_eq!(&encoded[4..], b"hello");
        assert_eq!(decode_frame_len([5, 0, 0, 0]).unwrap(), 5);

        let too_big = vec![0u8; MAX_IPC_MESSAGE_BYTES + 1];
        assert!(encode_framed_message(&too_big).is_err());
        let bad_hdr = ((MAX_IPC_MESSAGE_BYTES + 1) as u32).to_le_bytes();
        assert!(decode_frame_len(bad_hdr).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn pipe_server_round_trip_and_clean_shutdown() {
        use std::sync::mpsc;
        use std::time::Duration;

        let suffix = format!(
            "unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let (tx, rx) = mpsc::channel();
        let server = PipeServer::start_with_suffix(
            Some(&suffix),
            Box::new(move |msg| {
                let _ = tx.send(msg);
            }),
        )
        .unwrap();

        let outcome = try_send_to_pipe(Some(&suffix), br#"{"kind":"focus_window"}"#, 1000);
        assert_eq!(outcome, IpcSendOutcome::Sent);

        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(received, r#"{"kind":"focus_window"}"#);

        server.shutdown();
        assert_eq!(
            try_send_to_pipe(Some(&suffix), b"after", 50),
            IpcSendOutcome::NoInstance
        );
    }
}
