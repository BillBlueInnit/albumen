//! Thin app-side wrapper around `albumen_core_api::ipc` (M1 WP3, ADR 0016).
//!
//! Forwards a startup file path to an already-running primary instance when one
//! exists, or hosts the per-user pipe server so subsequent Explorer launches
//! open inside this window.
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};

use albumen_core_api::ipc::{
    IpcMessage, IpcSendResult, SingleInstanceClient, SingleInstanceServer,
};

/// Attempts to forward `path` (or window focus when `None`) to a running instance.
///
/// Returns `true` when the message was delivered and this secondary process should exit.
pub(crate) fn try_forward_launch(path: Option<&Path>) -> bool {
    let msg = match path {
        Some(p) => IpcMessage::OpenPath {
            path: p.to_path_buf(),
        },
        None => IpcMessage::FocusWindow,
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

/// Incoming command delivered from a secondary launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchCommand {
    OpenPath(PathBuf),
    FocusWindow,
}

/// Starts the single-instance IPC listener, invoking `on_command` on arrival.
pub(crate) fn start_listener(
    on_command: Box<dyn Fn(LaunchCommand) + Send + 'static>,
) -> io::Result<SingleInstanceServer> {
    SingleInstanceServer::start(Box::new(move |msg| {
        let cmd = match msg {
            IpcMessage::OpenPath { path } => LaunchCommand::OpenPath(path),
            IpcMessage::FocusWindow => LaunchCommand::FocusWindow,
        };
        on_command(cmd);
    }))
}
