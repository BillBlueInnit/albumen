//! SQLite storage for Albumen.
//!
//! Two databases with different durability contracts (ADR 0010):
//!
//! * `library.db` — albums, favorites, tags, user time overrides, pending
//!   metadata edits. Precious: backed up before every migration, never
//!   deleted automatically. Refuses to write if its schema is newer than
//!   this build understands (downgrade protection, ADR 0018).
//! * `index.db` — scan results, extracted metadata, thumbnail pack offsets.
//!   Rebuildable: on corruption or incompatible schema, delete and rescan.
//!
//! Rules: `rusqlite` with hand-written SQL (no ORM, no compile-time-checked
//! query macros), WAL mode, forward-only migrations versioned with
//! `PRAGMA user_version`, a single writer thread (ADR 0012).
#![forbid(unsafe_code)]

use albumen_model as _;
