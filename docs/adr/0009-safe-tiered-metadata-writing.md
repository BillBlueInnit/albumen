# ADR 0009: Safe Tiered Metadata (EXIF/XMP) Writing

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
Writing EXIF back into original photo files is the **single highest data-loss risk** in a photo manager:
- In-place overwrites corrupt photos permanently on power loss or crash.
- Camera `MakerNote` TIFF IFDs often contain absolute file-header offsets; shifting or re-serializing unknown IFDs breaks manufacturer tools (Canon DPP, Sony Imaging Edge, Nikon NX).
- HEIF/AVIF uses ISOBMFF boxes (`meta`, `iloc`, `iinf`, `iref`); altering EXIF size requires recalculating extent offsets across `iloc`, where a 1-byte bug renders the HEIC unreadable.
- `exiv2` is GPL (banned by ADR 0003); shelling out to Perl `ExifTool` adds a huge slow runtime.
- Modifying a file changes its `mtime` and emits a `ReadDirectoryChangesW` notification, causing naive watchers to re-hash and re-thumbnail the file endlessly.

## Decision
1. **Reading (`crates/metadata`):** Pure-Rust parsers (`nom-exif` / `kamadak-exif` + lightweight XMP XML reader) for EXIF, GPS, ICC tags, and Motion Photo XMP directories.
2. **Tiered Write Support:**
   - **Direct in-file write-back (v1 / M2):** **JPEG, PNG, WebP** only, restricted to a curated set of standard tags: `DateTimeOriginal` + `OffsetTimeOriginal`, GPS coordinates, `Orientation` (used for lossless 90° rotation), `ImageDescription` / XMP title-description, XMP `Rating`, and XMP `Subject`/keywords.
   - **Byte-preservation rule:** Unknown JPEG APP segments, ICC segments, and raw `MakerNote` payloads (preserving TIFF base-offset invariants or keeping `MakerNote` offsets intact) must be preserved without lossy re-encoding.
   - **HEIF / AVIF / Video in v1:** **Files are strictly read-only.** User edits to time, rating, description, or tags are persisted in `library.db` (and optionally exported as `<file>.xmp` sidecars) until a dedicated, fuzz-tested ISOBMFF writer is built in `v1.x`.
3. **Mandatory 6-Step Atomic Write Pipeline (The ONLY allowed path to touch user files):**
   - `std::fs::write` is banned across the workspace via `clippy.toml`.
   - Step 1: Write modified container to `<dir>\.<filename>.albumen-tmp-<nonce>` in the **same directory** (same filesystem/volume).
   - Step 2: `File::sync_all()` to guarantee durable disk flush.
   - Step 3: **Read-back verification:** Re-open the temp file, parse its container, assert edited tags match expected values, and **assert the compressed pixel bitstream bytes are 100 % identical (BLAKE3 equal) to the original file**. Abort and delete temp file on any mismatch.
   - Step 4: Register target path + expected new `(size, mtime)` in `albumen-scan`'s self-write suppression table.
   - Step 5: Atomic swap via Windows **`ReplaceFileW`** (preserves original file creation timestamp, NTFS ACLs, security descriptors, and alternate data streams; optional backup file or Recycle Bin copy per user setting).
   - Step 6: Update `index.db` directly with the new metadata and `mtime`.
4. **UX Guardrail:** Batch metadata or timezone edits always display a before/after preview table before writing.

## Consequences
- Zero chance of silent pixel corruption or truncated JPEGs on power failure; NTFS permissions and creation dates remain intact.

## Re-evaluation Triggers
- Promote HEIF in-file EXIF write-back in `v1.x` only after passing 100 % pixel-payload preservation and `exiftool -validate` across the multi-vendor HEIC corpus + 48 hours of `cargo-fuzz`.

## Testing the public libraries

Run from the workspace root. Neither target requires the GUI, SQLite or desktop services.

```sh
cargo build --release --locked -p albumen-metadata -p albumen-metadata-ffi
cargo test --locked -p albumen-metadata -p albumen-metadata-ffi
cargo tree --locked -p albumen-metadata-ffi -e normal
bash scripts/test_metadata.sh
```

The last command exercises the public headers on Linux with a C99 reader linked
against the shared library and a C++17 editor linked against the static archive.
The Rust library and the FFI crate also produce rlibs. Keep the ABI version and
status codes in sync with both headers. Only the host owns filesystem replacement
policy. Library indexing, batch journaling and undo belong to the core facade.
