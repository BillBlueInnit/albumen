//! Domain types shared by every Albumen crate.
//!
//! This crate has no dependencies on other Albumen crates and no I/O. Keep it
//! small: it sits at the bottom of the dependency graph, so every change here
//! recompiles the whole workspace.
//!
//! See `ARCHITECTURE.md` and ADR 0010 (identity) / ADR 0011 (time model).
#![forbid(unsafe_code)]

/// Stable identity of a photo's *content* (BLAKE3, possibly of sampled ranges).
///
/// Survives moves and renames, so album membership is not lost. Also the key a
/// future sync feature would use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentHash(pub [u8; 32]);

/// Where a photo's capture time came from, in decreasing order of trust.
///
/// The indexer walks this chain and stores both the chosen time and its
/// source, so the UI can flag guesses and the user can batch-correct them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TimeSource {
    /// `DateTimeOriginal` together with `OffsetTimeOriginal`.
    ExifWithOffset,
    /// `DateTimeOriginal`, offset derived from the GPS timestamp.
    ExifWithGpsOffset,
    /// `DateTimeOriginal` without any offset: local wall clock, zone unknown.
    ExifLocalOnly,
    /// Creation time from a video container (UTC).
    Container,
    /// A date parsed from the file name, e.g. `IMG_20240501_123456.jpg`.
    FileName,
    /// File system modification time (last resort).
    FileMtime,
    /// Set by the user in Albumen (stored in library.db, undoable).
    UserOverride,
}

/// Kind of media item in the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Video,
    /// Still image with a paired or embedded motion clip
    /// (Apple Live Photo pair, Google/Samsung Motion Photo).
    LivePhoto,
}
