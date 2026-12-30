//! Albumen desktop app. See ARCHITECTURE.md for how these modules fit together.
#![deny(unsafe_code)]
// Without this, Windows opens a console next to the window. Debug builds keep it for messages.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chrome;
mod controllers;
mod event_bridge;
mod format;
mod launch;
mod shell;
#[cfg(test)]
mod shell_tests;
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
