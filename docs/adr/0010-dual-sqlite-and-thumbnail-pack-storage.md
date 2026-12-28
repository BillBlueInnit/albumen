# ADR 0010: Storage Split — Dual SQLite Databases, BLAKE3 Identity & Thumbnail Pack Files

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Mixing irreplaceable user curation (manual albums, favorites, tags, manual date fixes) with regenerable scan cache in one database means any index corruption or aggressive schema rebuild destroys user work.
2. Keying albums purely by file path breaks the moment a user renames a folder in Explorer.
3. Storing 100,000 thumbnails as 100,000 loose `.jpg` files on NTFS wastes cluster slack, slows cold directory lookups, makes cache deletion agonizingly slow, and triggers heavy Windows Defender per-file hooks. Conversely, storing multi-gigabyte thumbnail BLOBs inside SQLite bloats the main B-tree and makes `VACUUM` freeze.

## Decision
1. **Two SQLite Databases (`rusqlite`, WAL mode, `synchronous = NORMAL`, hand-written SQL, zero ORM):**
   - **`data/library.db` (Precious):** Manual albums, album items, favorites, user tags, user time/metadata overrides, watched root configurations. Automatically snapshotted to `data/backups/` before every schema migration; never auto-deleted.
   - **`cache/index.db` (Rebuildable):** Volume table, discovered file paths, `(size, mtime)`, `ContentHash`, extracted EXIF columns, FTS5 search index, perceptual hashes, and thumbnail pack pointers `(pack_id, offset, byte_len)`. Can be `ATTACH`ed read-only to `library.db` for joined timeline/album queries, and dropped + rebuilt cleanly if corrupted.
2. **Two-Level Photo Identity:**
   - **Fast path check:** `(volume_id, relative_path, file_size, mtime_ns)` avoids re-reading unchanged files on rescan.
   - **Stable content identity (`ContentHash`):** 32-byte **BLAKE3** hash (computed on full content for files <= 16 MB, or deterministic head/middle/tail chunks + byte length for huge videos, documented clearly; exact-duplicate finder in M3 verifies full-file BLAKE3 when chunk hashes collide). `library.db` binds favorites/albums to `ContentHash` so moving or renaming files preserves curation.
3. **Append-Only Thumbnail Pack Files (`crates/thumb`):**
   - Two tiers: **Grid** (~320 px long edge) and **Preview** (~1600 px long edge, shown instantly before full-res decode finishes), encoded as sRGB JPEG or WebP.
   - Packed into append-only files (`grid-0001.pack`, `prev-0001.pack`) capped at **~256 MB** each, with a simple magic header + per-record framing (`content_hash`, `tier`, `len`, `crc32`, `payload`) so packs can even re-index themselves if `index.db` is rebuilt.
   - Read zero-copy via memory mapping (`memmap2` — keep safety wrapper inside an isolated module or use safe pread `FileExt::seek_read` on Windows if `#![forbid(unsafe_code)]` is kept strict in `thumb`, routing any `MapViewOfFile` through `platform-win`!). *Note: routing `mmap` or `ReadFile` overlapped offset reads (`FileExt::seek_read`) avoids `unsafe` in `albumen-thumb` completely; benchmark `seek_read` vs `platform-win` mmap in M0.*
   - Background compaction rewrites a pack file during idle time only when stale/orphaned bytes exceed ~30 %.

## Consequences
- Instant cache clearing/relocation, no NTFS small-file thrashing, resilient user albums across file moves, and zero proc-macro SQL compile penalty.

## Re-evaluation Triggers
- In M0, benchmark Windows `FileExt::seek_read` (safe, zero `unsafe`, OS page-cache backed) against `platform-win` memory mapping for random 15 KB reads from 256 MB pack files; pick whichever gives simpler safety with >= equivalent frame time.
