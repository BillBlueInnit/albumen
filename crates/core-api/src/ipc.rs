//! Single-instance IPC client/server facade (M1 WP3, ADR 0016).
//!
//! Uses a JSON message envelope framed inside a per-user DACL-restricted named
//! pipe on Windows and a socket in the private runtime directory on Linux.
#![forbid(unsafe_code)]

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Hard maximum encoded IPC message size (64 KiB).
pub const MAX_IPC_MESSAGE_BYTES: usize = 64 * 1024;

/// Single-instance wire command sent from a secondary launch to the primary window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcMessage {
    OpenPath {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation_token: Option<String>,
    },
    FocusWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation_token: Option<String>,
    },
}

/// Token that lets the running instance take focus on Wayland. Desktops pass it to
/// programs they start. Other systems need none.
pub fn activation_token() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::env::var("XDG_ACTIVATION_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
}

/// Brings `window` to the front with a token from [`activation_token`]. Returns
/// `false` where the window system does not work that way.
#[cfg(target_os = "linux")]
pub fn activate_window(
    window: &dyn raw_window_handle::HasWindowHandle,
    display: &dyn raw_window_handle::HasDisplayHandle,
    token: &str,
) -> bool {
    albumen_platform_linux::activate::activate(window, display, token).is_ok()
}

impl IpcMessage {
    /// Serializes a message to bounded JSON bytes.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| format!("IPC encode failed: {e}"))?;
        if bytes.len() > MAX_IPC_MESSAGE_BYTES {
            return Err(format!(
                "IPC message {} bytes exceeds limit {MAX_IPC_MESSAGE_BYTES}",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    /// Parses a JSON payload, rejecting oversized or malformed messages.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_IPC_MESSAGE_BYTES {
            return Err(format!(
                "IPC message {} bytes exceeds limit {MAX_IPC_MESSAGE_BYTES}",
                bytes.len()
            ));
        }
        serde_json::from_slice(bytes).map_err(|e| format!("IPC decode failed: {e}"))
    }
}

/// Result of attempting to forward a launch command to an existing instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcSendResult {
    Sent,
    NoInstance,
    Error(String),
}

/// Client forwarding startup commands to an already-running Albumen instance.
#[derive(Debug, Default, Clone, Copy)]
pub struct SingleInstanceClient;

impl SingleInstanceClient {
    /// Attempts to deliver `msg` to the running primary instance.
    pub fn try_send(msg: &IpcMessage) -> IpcSendResult {
        let bytes = match msg.encode() {
            Ok(b) => b,
            Err(e) => return IpcSendResult::Error(e),
        };
        send_bytes(&bytes)
    }
}

#[cfg(windows)]
fn send_bytes(bytes: &[u8]) -> IpcSendResult {
    match albumen_platform_win::ipc::try_send_to_existing(bytes) {
        albumen_platform_win::ipc::IpcSendOutcome::Sent => IpcSendResult::Sent,
        albumen_platform_win::ipc::IpcSendOutcome::NoInstance => IpcSendResult::NoInstance,
        albumen_platform_win::ipc::IpcSendOutcome::Error(msg) => IpcSendResult::Error(msg),
    }
}

#[cfg(target_os = "linux")]
fn send_bytes(bytes: &[u8]) -> IpcSendResult {
    use albumen_platform_linux::ipc::{IpcSendOutcome, try_send_to_existing};
    match try_send_to_existing(bytes) {
        IpcSendOutcome::Sent => IpcSendResult::Sent,
        IpcSendOutcome::NoInstance => IpcSendResult::NoInstance,
        IpcSendOutcome::Error(msg) => IpcSendResult::Error(msg),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn send_bytes(_bytes: &[u8]) -> IpcSendResult {
    IpcSendResult::NoInstance
}

/// Running primary-instance IPC server handle.
#[derive(Debug)]
pub struct SingleInstanceServer {
    #[cfg(windows)]
    inner: albumen_platform_win::ipc::PipeServer,
    #[cfg(target_os = "linux")]
    inner: albumen_platform_linux::ipc::SocketServer,
}

impl SingleInstanceServer {
    /// Starts listening on the per-user single-instance endpoint.
    #[cfg(windows)]
    pub fn start(on_message: Box<dyn Fn(IpcMessage) + Send + 'static>) -> io::Result<Self> {
        let inner = albumen_platform_win::ipc::PipeServer::start(Box::new(move |raw| {
            if let Ok(msg) = IpcMessage::decode(raw.as_bytes()) {
                on_message(msg);
            }
        }))?;
        Ok(Self { inner })
    }

    /// Starts listening on the per-user single-instance endpoint.
    #[cfg(target_os = "linux")]
    pub fn start(on_message: Box<dyn Fn(IpcMessage) + Send + 'static>) -> io::Result<Self> {
        let inner = albumen_platform_linux::ipc::SocketServer::start(Box::new(move |raw| {
            if let Ok(msg) = IpcMessage::decode(&raw) {
                on_message(msg);
            }
        }))?;
        Ok(Self { inner })
    }

    /// Starts listening (unsupported stub on other targets).
    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn start(_on_message: Box<dyn Fn(IpcMessage) + Send + 'static>) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "single-instance IPC not implemented on this platform",
        ))
    }

    /// Stops the server cleanly and joins its background thread.
    pub fn shutdown(self) {
        #[cfg(any(windows, target_os = "linux"))]
        self.inner.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_message_round_trip_and_limits() {
        let open = IpcMessage::OpenPath {
            path: PathBuf::from(r"C:\Photos\sunset.jpg"),
            activation_token: Some("token".to_owned()),
        };
        let encoded = open.encode().unwrap();
        assert_eq!(IpcMessage::decode(&encoded).unwrap(), open);

        let focus = IpcMessage::FocusWindow {
            activation_token: None,
        };
        let encoded_focus = focus.encode().unwrap();
        assert_eq!(IpcMessage::decode(&encoded_focus).unwrap(), focus);

        // Messages from versions without tokens still work.
        assert_eq!(
            IpcMessage::decode(br#"{"kind":"focus_window"}"#).unwrap(),
            focus
        );

        let oversized = vec![b' '; MAX_IPC_MESSAGE_BYTES + 1];
        assert!(IpcMessage::decode(&oversized).is_err());
        assert!(IpcMessage::decode(b"{not valid json").is_err());
    }
}
