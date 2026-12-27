//! Thumbnail pipeline (ADR 0010, ADR 0014, ADR 0021).
//!
//! decode -> apply embedded ICC and convert to sRGB (`moxcms`, pure Rust)
//! -> apply EXIF orientation -> scale -> encode (JPEG or WebP) -> append to a
//! pack file.
//!
//! * Two sizes: grid (~320 px long edge) and preview (~1600 px).
//! * Append-only pack files of ~256 MB in `cache/thumbs/`, offsets stored in
//!   index.db, read through memory mapping. No one-file-per-thumbnail (slow on
//!   NTFS, AV scanning) and no thumbnails as SQLite BLOBs (DB bloat).
//! * Cloud placeholders: ask the shell (`IShellItemImageFactory`) for the
//!   provider's cached thumbnail instead of reading the file (ADR 0007).
//! * Decoded-pixel and GPU-texture caches are LRU with configurable budgets.
#![forbid(unsafe_code)]

use albumen_decode as _;
use albumen_model as _;
