//! Albumen desktop app. See ARCHITECTURE.md for how these modules fit together.
#![deny(unsafe_code)]

mod batch_time_controller;
mod chrome;
mod cli;
mod cloud_ui;
mod dedupe_controller;
mod diag_ui;
mod event_bridge;
#[cfg(target_os = "linux")]
mod fonts;
mod format;
mod grid_controller;
mod grid_layout;
mod harness;
mod ipc_client;
mod launch;
mod metadata_controller;
mod photo_info;
mod search_controller;
mod selection;
mod settings_controller;
mod shell;
#[cfg(test)]
mod shell_tests;
mod thumb_cache;
mod video_controller;
mod viewer_controller;
mod worker;

#[allow(
    unsafe_code,
    unreachable_pub,
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::todo,
    reason = "Slint 1.19 generated code (ItemTreeVTable_static! emits #[allow(unsafe_code)])"
)]
mod slint_ui {
    slint::include_modules!();
}

use slint_ui::*;

fn main() -> std::process::ExitCode {
    launch::run()
}
