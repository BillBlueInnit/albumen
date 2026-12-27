//! Albumen desktop app entry point.
//!
//! M0 replaces this placeholder with the Slint window. Keep `--smoke-test`:
//! CI runs it to prove the app starts (and, once the UI exists, opens its
//! window and exits).
#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::args().any(|arg| arg == "--smoke-test") {
        eprintln!("albumen {} smoke test: ok", albumen_core_api::VERSION);
        return ExitCode::SUCCESS;
    }
    eprintln!(
        "albumen {}: UI not implemented yet (see docs/ROADMAP.md, M0)",
        albumen_core_api::VERSION
    );
    ExitCode::SUCCESS
}
