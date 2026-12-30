//! One controller per feature. They hold its state and talk to the backend, and know nothing
//! about each other. [`crate::shell`] connects them to the window.
#![forbid(unsafe_code)]

pub(crate) mod batch_time;
pub(crate) mod cloud;
pub(crate) mod dedupe;
pub(crate) mod diagnostics;
pub(crate) mod grid;
pub(crate) mod metadata;
pub(crate) mod photo_info;
pub(crate) mod search;
pub(crate) mod settings;
pub(crate) mod video;
pub(crate) mod viewer;
