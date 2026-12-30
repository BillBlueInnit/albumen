# ADR 0019: Testing Strategy — Metadata Round-Trips, External Sample Corpus, Fuzzing & Benchmarks

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
The two bugs that kill a photo manager's reputation are:
1. Corrupting EXIF / `MakerNote` / pixels on a specific camera brand's files.
2. Gradual performance regressions where a 100k library goes from 50 ms queries to 2 s stalls.
Committing hundreds of megabytes of real HEIC/RAW/Motion Photo camera samples directly into the main source repo bloats `git clone` forever, while full GUI automation for a solo developer has poor ROI compared to testing `core-api` headlessly.

## Decision
Use a **five-layer automated testing pyramid**:
1. **Unit & Property Tests (`proptest`):**
   - Dual-time resolution & filename date parsing (`ADR 0011`), semver updater parsing (`ADR 0017`), pack-file framing/compaction (`ADR 0010`), volume path remapping (`ADR 0007`), job cancellation & poison-journal recovery (`ADR 0012`).
2. **External Real-World Sample Corpus (`samples/`, gitignored in main repo):**
   - Maintain a separate sample repository / release asset bundle (sourced from permissively licensed `ExifTool` / `libheif` / self-captured fixtures — verify license of every sample!) covering: iPhone Display P3 HEIC + Live Photo MOV, Android Motion Photo JPEG, Sony/Canon/Nikon/Fuji JPEGs with `MakerNote`, ICC-tagged PNGs, animated WebP/GIF, and intentionally truncated/corrupt files.
3. **Metadata Round-Trip & `exiftool` Oracle Tests (CI Gate for M2+):**
   - For every writable sample: read -> mutate each supported field -> atomic write -> re-read -> assert compressed image bitstream hash is unchanged **and** invoke `exiftool -validate -warning -error` in CI as an independent oracle to confirm no broken IFD offsets.
4. **Scheduled Fuzzing (`cargo-fuzz`):**
   - Fuzz targets on EXIF/XMP parsers & writers, filename/container parsers, and pack-file readers; run on a scheduled nightly/weekly GitHub Actions workflow and for 72 hours pre-`v1.0`.
5. **100k Synthetic Library Benchmarks + `--smoke-test`:**
   - `cargo test --locked --profile release-fast -p albumen-core-api bench_library_100k -- --ignored --nocapture` creates a temporary library of 100,000 generated JPEGs and measures indexing, unchanged scans, snapshot loading, substring search and collection changes. Linux also reports process memory and idle CPU ticks. Use `--bench-grid` separately for UI rendering.
   - GUI verification uses `./albumen.exe --smoke-test` in CI on both `x64` and `arm64` (starts window, initializes renderer/fallback, exits 0), paired with a short manual pre-release checklist.

## Consequences
- Main git repo stays tiny and fast to clone while real-world camera quirks and pixel-integrity invariants are mechanically verified.

## Re-evaluation Triggers
- Add headless Slint testing-backend UI interaction tests only for complex stateful widgets (e.g., virtual grid scroll math) where unit testing the pure layout model isn't enough.
