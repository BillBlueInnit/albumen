//! The facade between the UI and the core (ADR 0005).
//!
//! `crates/app` depends on this crate only (enforced by `cargo xtask lint`).
//! Keep the surface small, concrete and UI-agnostic:
//! * commands in (open library, add root, request thumbnails for a range,
//!   cancel, edit metadata, add to album, ...);
//! * events out through a channel (scan progress, thumbnail ready, item
//!   changed, error), which the app forwards to the Slint event loop with
//!   `slint::invoke_from_event_loop`;
//! * plain data types re-exported from `albumen-model`; no Slint types, no
//!   generics in public signatures (compile time), no async.
//!
//! Must also be usable from a headless CLI / tests (M0 builds a CLI on it).
#![forbid(unsafe_code)]

pub use albumen_model as model;

use albumen_db as _;
use albumen_decode as _;
use albumen_jobs as _;
use albumen_media as _;
use albumen_metadata as _;
use albumen_scan as _;
use albumen_thumb as _;

/// Application version, from the workspace `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
