# ADR 0011: Dual-Time Model & Capture Time Priority Chain

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
Time in photo libraries is notoriously broken:
- Classic EXIF `DateTimeOriginal` (`"2024:05:01 20:15:00"`) has **no timezone**; `OffsetTimeOriginal` (`"+09:00"`) was only added in EXIF 2.31 and is missing on millions of DSLR photos.
- On an overseas trip, a user's iPhone records local Tokyo time (`+09:00`) while their mirrorless camera is still set to Beijing (`+08:00`) — naive sorting scrambles every day's events.
- MP4/MOV video containers store creation timestamps in **UTC**, whereas paired Live Photo stills store local wall-clock time without offset in older files.
- Chat apps (WeChat, Telegram) strip EXIF completely, leaving only filename patterns (`mmexport1714560000`, `IMG_20240501_201500.jpg`) or filesystem `mtime`.
- Converting everything to the PC's *current* timezone shifts a Tokyo 23:30 dinner photo into "the next day" or "the previous day" whenever the user travels.

## Decision
1. **Dual-Time Representation (implemented with pure-Rust `jiff`):**
   Every indexed media item stores three time fields + provenance:
   - **`local_wall_ms` (civil date-time encoded as epoch-like ms):** The capture location's wall clock. Used for **Timeline Day / Month / Year grouping headers** ("2024-05-01" stays May 1st regardless of where the user's laptop currently is).
   - **`utc_sort_ms` (UTC instant ms):** Best-effort true UTC timestamp. Used for **chronological ordering** across mixed cameras, videos, and Live Photo pairing.
   - **`tz_offset_min: Option<i16>`** and **`time_source: TimeSource`**.
2. **Resolution Priority Chain (`TimeSource`):**
   1. `UserOverride` (manual correction in `library.db`)
   2. `ExifWithOffset` (`DateTimeOriginal` + `OffsetTimeOriginal`)
   3. `ExifWithGpsOffset` (`DateTimeOriginal` + offset derived from `GPSTimeStamp`/`GPSDateStamp` delta, rounded to nearest 15-min timezone)
   4. `ExifLocalOnly` (`DateTimeOriginal` without offset; `utc_sort_ms` assumes capture default/system zone, flagged as unknown offset)
   5. `Container` (MP4/MOV `mvhd` UTC creation time; if GPS or paired Live Photo offset exists, compute `local_wall_ms`, else machine zone)
   6. `FileName` (deterministic parser for common camera/screenshot/messenger patterns: `IMG_YYYYMMDD_HHMMSS`, `Screenshot_YYYY-MM-DD-...`, Unix ms prefixes)
   7. `FileMtime` (filesystem modification time — lowest confidence)
3. **Batch Time & Timezone Correction Tool (M2):**
   - Users can select a camera's photos from a trip and apply "assign timezone `+09:00`" or "shift clock by `-1h 03m`", saved immediately and undoably in `library.db`, with optional batch EXIF write-back (ADR 0009).

## Consequences
- Travel timelines group days the way humans remember them while sorting mixed phone + DSLR + video clips accurately.

## Re-evaluation Triggers
- Offline GPS-coordinates-to-IANA-timezone polygon lookup (`tzf-rs` or compact lookup grid) can be evaluated in `v1.x` if `GPSTimeStamp` is absent on geotagged photos, provided binary size increase stays < 2 MB.
