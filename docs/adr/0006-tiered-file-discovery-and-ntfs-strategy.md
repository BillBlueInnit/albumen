# ADR 0006: Tiered File Discovery & NTFS MFT/USN Strategy

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
Reading the NTFS Master File Table (`FSCTL_ENUM_USN_DATA`) and USN Change Journal (`FSCTL_READ_USN_JOURNAL`) gives Everything-class instant discovery, **but**:
1. Opening a raw volume handle (`\\.\C:`) requires **Administrator / `SYSTEM` privileges**. Forcing UAC elevation on every launch is unacceptable UX, and shipping a `SYSTEM` Windows service from day one introduces a local-privilege-escalation (LPE) attack surface (arbitrary users on the machine could query filenames outside their ACLs if filtered poorly).
2. MFT/USN only exists on local NTFS volumes — **not** on exFAT/FAT32 SD cards, USB drives, SMB/NAS shares, ReFS, macOS APFS, or Linux ext4/btrfs. A general directory walker is mandatory regardless.

## Decision
Use a **two-tier file discovery architecture** behind `albumen-scan`:
1. **Tier 0 (Mandatory, Default, Zero Elevation — M0/M1):**
   - Parallel directory traversal using Windows `FindFirstFileExW` with `FIND_FIRST_EX_LARGE_FETCH` and `FindExInfoBasic`.
   - **Directory-mtime incremental pruning:** Store each directory's last-seen `mtime` in `index.db`. Because NTFS/APFS/ext4 update a parent directory's `mtime` whenever direct children are created, deleted, or renamed, rescans skip unchanged directory entries rapidly (still checking subdirectories or coupling with saved tree state; verify full-rescan mode exists as a manual fallback).
   - **Live watching:** `ReadDirectoryChangesW` while Albumen is running, with self-write path suppression so Albumen's own EXIF edits do not trigger redundant re-indexing loops.
2. **Tier 1 (Optional Windows NTFS Accelerator — Deferred to `v1.1`):**
   - Separate minimal binary (`crates/accel-service`) running as an opt-in service, communicating over a DACL-protected named pipe.
   - Strictly restricted to enumerating MFT records and reading USN deltas **only within paths the calling user proves read access to**.

## Consequences
- MVP runs with standard user privileges on every filesystem and OS, typically incremental-scanning 100k-photo libraries in a few seconds.
- NTFS MFT/USN speedups arrive cleanly in `v1.1` for million-photo power users without compromising v1 security or simplicity.

## Re-evaluation Triggers
- Build Tier 1 (`accel-service`) after `v1.0` once real users report libraries (> 300k items on spinning HDDs) where Tier 0 cold/incremental scan latency exceeds 5 seconds.
