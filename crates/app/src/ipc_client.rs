//! Thin app-side wrapper around `albumen_core_api::ipc` (M1 WP3, ADR 0016).
//!
//! Forwards a startup file path to an already-running primary instance when one
//! exists, or hosts the per-user pipe server so subsequent Explorer launches
//! open inside this window.
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};

use albumen_core_api::ipc::{
    IpcMessage, IpcSendResult, SingleInstanceClient, SingleInstanceServer, activation_token,
};

/// Attempts to forward `path` (or window focus when `None`) to a running instance.
///
/// Returns `true` when the message was delivered and this secondary process should exit.
pub(crate) fn try_forward_launch(path: Option<&Path>) -> bool {
    let activation_token = activation_token();
    let msg = match path {
        Some(p) => IpcMessage::OpenPath {
            path: p.to_path_buf(),
            activation_token,
        },
        None => IpcMessage::FocusWindow { activation_token },
    };
    match SingleInstanceClient::try_send(&msg) {
        IpcSendResult::Sent => true,
        IpcSendResult::NoInstance => false,
        IpcSendResult::Error(err) => {
            eprintln!("albumen ipc: forward failed: {err}");
            false
        }
    }
}

/// What a later launch asked this instance to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchRequest {
    /// File to open, or `None` to only show the window.
    pub path: Option<PathBuf>,
    /// Lets the window take focus where programs may not do so by themselves.
    pub activation_token: Option<String>,
}

/// Starts the single-instance IPC listener, invoking `on_request` on arrival.
pub(crate) fn start_listener(
    on_request: Box<dyn Fn(LaunchRequest) + Send + 'static>,
) -> io::Result<SingleInstanceServer> {
    SingleInstanceServer::start(Box::new(move |msg| {
        on_request(match msg {
            IpcMessage::OpenPath {
                path,
                activation_token,
            } => LaunchRequest {
                path: Some(path),
                activation_token,
            },
            IpcMessage::FocusWindow { activation_token } => LaunchRequest {
                path: None,
                activation_token,
            },
        });
    }))
}
