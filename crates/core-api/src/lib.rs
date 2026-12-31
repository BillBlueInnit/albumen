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

pub mod albums;
pub mod appearance;
pub mod batch_info;
pub mod batch_time;
mod capture_time;
pub mod closing;
pub mod cloud;
pub mod dedupe;
pub mod diag_bundle;
pub mod diagnostics;
mod disks;
pub mod editor;
pub mod engine;
pub mod grid;
pub mod hdr;
pub mod ipc;
pub mod live;
pub mod metadata_api;
pub mod paths;
pub mod playback;
pub mod pointer;
pub mod search;
pub mod settings;
pub mod shell_integration;
pub mod similar;
pub mod storage;
pub mod updater;
pub mod viewer;

pub use albumen_db::LibraryDb;
pub use albumen_model as model;
pub use albumen_scan::{ScanRules, SelfWriteSuppressor};
pub use capture_time::{local_time_of_day, local_today};
pub use engine::{
    EngineConfig, EngineError, EnginePaths, EngineStats, HeadlessEngine, ScanScope, ScanSummary,
};
pub use grid::{
    AlbumSummary, COVER_GENERATION, Collection, CoreCommand, CoreEvent, CoreHandle, EditError,
    EditOutcome, EditReport, FolderFiles, FolderSummary, LibraryChange, LibraryConfig, LibraryEdit,
    LibraryFolders, PREVIEW_GENERATION, STRIP_GENERATION, SyntheticConfig, ThumbnailErrorKind,
    ThumbnailPixels, TimelineItem, TimelineSection,
};

/// Application version, from the workspace `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The project's page, where people find help and the source code.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// Prepares the allocator for an app that handles large pictures. Call it once, first.
pub fn return_large_blocks() {
    #[cfg(target_os = "linux")]
    albumen_platform_linux::memory::return_large_blocks();
}

/// Gives memory that the app has freed back to the system. For moments without work.
pub fn return_unused_memory() {
    #[cfg(target_os = "linux")]
    albumen_platform_linux::memory::return_unused();
    #[cfg(windows)]
    albumen_platform_win::return_unused_memory();
}

/// Plain-data OS high-contrast system color overrides matching `theme.slint` `hc-*` slots (ADR 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HighContrastPalette {
    pub window: [u8; 4],
    pub window_text: [u8; 4],
    pub highlight: [u8; 4],
    pub highlight_text: [u8; 4],
    pub button_face: [u8; 4],
    pub button_text: [u8; 4],
    pub gray_text: [u8; 4],
    pub hotlight: [u8; 4],
}

/// Plain-data OS appearance snapshot forwarded from platform layers to the UI (M1 hook).
///
/// Keeps Win32/AppKit/GTK types out of `crates/app` while preserving live dark-mode,
/// high-contrast, accent, and accessibility motion/transparency preferences (ADR 0005, 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlatformAppearance {
    pub is_dark: bool,
    pub high_contrast: bool,
    pub accent_rgba: Option<[u8; 4]>,
    pub reduced_motion: bool,
    pub reduced_transparency: bool,
    pub high_contrast_palette: Option<HighContrastPalette>,
}

/// Plain-data platform layout metrics forwarded to `theme.slint` (M1 hook).
///
/// Defaults match Windows 11 Fluent 2 / WinUI 3; macOS HIG and GNOME Adwaita presets
/// can override these without changing UI components.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlatformMetrics {
    pub control_radius_px: f32,
    pub overlay_radius_px: f32,
    pub spacing_unit_px: f32,
    pub section_header_height_px: f32,
    pub titlebar_height_px: f32,
}

impl Default for PlatformMetrics {
    fn default() -> Self {
        Self {
            control_radius_px: 4.0,
            overlay_radius_px: 8.0,
            spacing_unit_px: 4.0,
            section_header_height_px: 40.0,
            titlebar_height_px: 48.0,
        }
    }
}
