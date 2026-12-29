//! Single instance over a Unix socket in `$XDG_RUNTIME_DIR` (ADR 0016, ADR 0024).
//!
//! The holder of a lock file owns the socket. The kernel drops the lock when the
//! process ends, so a socket left behind by a crash is safe to replace.
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::xdg;

const MAX_MESSAGE_BYTES: u64 = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
/// Sent back once a message has been handed to the window.
const ACK: u8 = 1;

/// Outcome of handing a launch to a running instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcSendOutcome {
    Sent,
    NoInstance,
    Error(String),
}

fn socket_path() -> Option<PathBuf> {
    Some(xdg::runtime_dir()?.join(format!("{}.socket", crate::APP_ID)))
}

/// Delivers `message` to the running instance, if there is one.
pub fn try_send_to_existing(message: &[u8]) -> IpcSendOutcome {
    match socket_path() {
        Some(path) => send_to(&path, message),
        None => IpcSendOutcome::NoInstance,
    }
}

fn send_to(path: &Path, message: &[u8]) -> IpcSendOutcome {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    let mut stream = match UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(err) if matches!(err.kind(), NotFound | ConnectionRefused) => {
            return IpcSendOutcome::NoInstance;
        }
        Err(err) => return IpcSendOutcome::Error(err.to_string()),
    };
    let mut ack = [0];
    let sent = stream
        .set_read_timeout(Some(TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
        .and_then(|()| stream.write_all(message))
        .and_then(|()| stream.shutdown(Shutdown::Write))
        .and_then(|()| stream.read_exact(&mut ack));
    match sent {
        Ok(()) if ack == [ACK] => IpcSendOutcome::Sent,
        Ok(()) => IpcSendOutcome::Error("unexpected reply".to_owned()),
        Err(err) => IpcSendOutcome::Error(err.to_string()),
    }
}

/// Receives messages from later launches until it is shut down.
#[derive(Debug)]
pub struct SocketServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _lock: File,
}

impl SocketServer {
    /// Fails with `AddrInUse` while another instance is running.
    pub fn start(on_message: Box<dyn Fn(Vec<u8>) + Send + 'static>) -> io::Result<Self> {
        let path = socket_path().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not available")
        })?;
        Self::start_at(path, on_message)
    }

    fn start_at(
        path: PathBuf,
        on_message: Box<dyn Fn(Vec<u8>) + Send + 'static>,
    ) -> io::Result<Self> {
        let lock = File::create(path.with_extension("lock"))?;
        lock.try_lock()
            .map_err(|_| io::Error::from(io::ErrorKind::AddrInUse))?;
        match fs::remove_file(&path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let listener = UnixListener::bind(&path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("albumen-ipc".to_owned())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some((stream, message)) = stream.ok().and_then(receive) {
                        on_message(message);
                        acknowledge(stream);
                    }
                }
            })?;
        Ok(Self {
            path,
            stop,
            thread: Some(thread),
            _lock: lock,
        })
    }

    /// Stops listening and waits for the thread to finish.
    pub fn shutdown(self) {}
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // `accept` has no timeout. A last connection wakes it so it sees the flag.
        if UnixStream::connect(&self.path).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

fn receive(mut stream: UnixStream) -> Option<(UnixStream, Vec<u8>)> {
    stream.set_read_timeout(Some(TIMEOUT)).ok()?;
    let mut message = Vec::new();
    let limit = MAX_MESSAGE_BYTES + 1;
    let read = (&mut stream).take(limit).read_to_end(&mut message).ok()?;
    (read > 0 && (read as u64) < limit).then_some((stream, message))
}

fn acknowledge(mut stream: UnixStream) {
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    let _ = stream.write_all(&[ACK]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn one_server_receives_until_shutdown_and_survives_stale_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.socket");
        assert_eq!(send_to(&path, b"x"), IpcSendOutcome::NoInstance);
        // A crash leaves the socket file but releases the lock.
        drop(UnixListener::bind(&path).unwrap());
        assert_eq!(send_to(&path, b"x"), IpcSendOutcome::NoInstance);

        let (tx, rx) = mpsc::channel();
        let forward = Box::new(move |message| tx.send(message).unwrap());
        let server = SocketServer::start_at(path.clone(), forward).unwrap();
        assert_eq!(send_to(&path, b"open"), IpcSendOutcome::Sent);
        assert_eq!(rx.recv().unwrap(), b"open");
        let second = SocketServer::start_at(path.clone(), Box::new(|_| {}));
        assert_eq!(second.unwrap_err().kind(), io::ErrorKind::AddrInUse);

        let oversized = vec![b'x'; MAX_MESSAGE_BYTES as usize + 1];
        assert!(matches!(
            send_to(&path, &oversized),
            IpcSendOutcome::Error(_)
        ));
        server.shutdown();
        assert!(rx.try_recv().is_err());
        assert_eq!(send_to(&path, b"late"), IpcSendOutcome::NoInstance);
        SocketServer::start_at(path, Box::new(|_| {})).unwrap();
    }
}
