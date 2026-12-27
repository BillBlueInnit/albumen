//! File discovery (ADR 0006, ADR 0007).
//!
//! Tier 0 (all platforms, all file systems, no elevation):
//! * parallel directory walk (on Windows `FindFirstFileExW` with
//!   `FIND_FIRST_EX_LARGE_FETCH` + `FindExInfoBasic`);
//! * incremental rescans prune directories whose mtime is unchanged
//!   (creating/deleting/renaming an entry updates the parent's mtime);
//! * live changes via `ReadDirectoryChangesW` / FSEvents / inotify, with
//!   suppression of events caused by Albumen's own writes.
//!
//! Tier 1 (Windows NTFS, optional, v1.x): MFT enumeration + USN journal via
//! the separate elevated `albumen-accel` service. Not part of this crate.
//!
//! Hard rules:
//! * Never read the content of cloud placeholders
//!   (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` / `RECALL_ON_OPEN`): that triggers
//!   a download. Index name + attributes only.
//! * Track roots by volume identity (serial / GUID), not drive letter. A file
//!   is "deleted" only if its volume is online and the file is gone; an
//!   unplugged drive makes its items "offline", never deleted.
#![forbid(unsafe_code)]

use albumen_model as _;
#[cfg(windows)]
use albumen_platform_win as _;
