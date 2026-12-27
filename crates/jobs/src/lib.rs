//! Background job scheduling (ADR 0012).
//!
//! * Three priority lanes: `Visible` > `Prefetch` > `Background`.
//! * Every job carries a cancellation token / generation number; jobs for
//!   cells that scrolled off-screen are dropped before they start.
//! * CPU work runs on a dedicated pool (rayon or a small custom pool). No async
//!   runtime in the core.
//! * Poison-file journal: before decoding file X, append "begin X" to a small
//!   journal; on success append "end X". On startup, any "begin" without "end"
//!   means the previous run crashed on X: mark it unreadable and skip it.
//! * Background lanes run with low I/O priority and EcoQoS on Windows 11 (via
//!   `albumen-platform-win`), and slow down on battery or when a full-screen
//!   app is active (ADR 0021).
#![forbid(unsafe_code)]

use albumen_model as _;
