//! macOS desktop services behind safe APIs (ADR 0022, ADR 0025).
//!
//! `image`, `trash`, `dialog`, `window` and `open_files` call the system's Objective-C and C
//! interfaces and may contain `unsafe`. Every other module forbids it.
//! On other targets this crate is empty.
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg(target_os = "macos")]

pub mod dialog;
pub mod finder;
pub mod image;
pub mod open_files;
pub mod trash;
pub mod window;
