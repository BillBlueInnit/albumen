# ADR 0012: Concurrency Model, No Async Runtime, Priority Jobs & Poison-File Isolation

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. **Slint Main-Thread Rule:** Slint components are `!Send` and live on the main (STA) UI thread. Any I/O, SQLite write, or image decode on the UI thread drops frames below 60 fps.
2. **Async Runtime Bloat:** Pulling `tokio` into a CPU- and disk-bound desktop app slows compilation, infects traits with `async` / `'static + Send` bounds, and adds zero benefit over OS thread pools for local file decoding and SQLite.
3. **Scroll Starvation:** Flinging a 100,000-photo scrollbar queues thousands of visible-cell requests in milliseconds. Without LIFO/generation cancellation, the user waits seconds staring at placeholders while workers decode thumbnails from 50 screens ago.
4. **Poison-File Crash Loop:** A single corrupted HEIC or MOV file that triggers an access violation inside Windows's C++ WIC/Media Foundation codec crashes the whole process. On next launch, background indexing hits the exact same file and crashes again forever.

## Decision
1. **Single Process, Zero `tokio` (`crates/jobs`):**
   - Ban `tokio` in `deny.toml` and `xtask lint`.
   - **Main Thread (STA):** Runs Slint UI event loop only; receives updates via `slint::invoke_from_event_loop` / `Weak<AppWindow>`.
   - **CPU / Decode Pool (`rayon` or custom bounded pool, COM MTA-initialized on Windows):** Executes directory walks, BLAKE3 hashing, pure-Rust & WIC decoding, `moxcms` ICC conversion, and thumbnail scaling.
   - **Dedicated SQLite Writer Thread:** Single writer channel batches inserts/updates in explicit transactions (`WAL` mode) so writers never contend on `SQLITE_BUSY`, while read-only query connections serve paged UI reads concurrently.
2. **3-Lane Priority Scheduler with Generation Cancellation:**
   - Lanes: **`Visible`** (highest, LIFO within current viewport generation) > **`Prefetch`** (1–2 screens ahead / adjacent viewer items) > **`Background`** (library scan, bulk thumbs, phash).
   - Each viewport scroll updates an atomic `viewport_generation: AtomicU64` (or per-tile `CancelToken`). Workers check cancellation immediately when popping a job and between decode stages.
3. **Poison-File Crash Journal (`cache/poison.journal`):**
   - Before invoking any decoder/extractor on `(volume_id, rel_path, size, mtime)`, synchronously write & flush `BEGIN <key>\n` to an append-only journal; write `END <key>\n` upon return.
   - On startup, replay `poison.journal`: any key with an unmatched `BEGIN` crashed the previous run. Record it as `status = Poisoned` in `index.db`, render a safe *"Cannot preview damaged file"* tile in the UI, and never auto-decode it again unless the file's `(size, mtime)` changes or the user explicitly clicks *"Retry"*.
4. **Out-of-Process Escape Hatch:** Keep `albumen-decode`'s request/response types serializable value structs so OS codecs can later move into a sandboxed `thumb-worker.exe` without refactoring `core-api` or `app`.

## Consequences
- Instant response on scroll bursts, fast compile times without async proc-macros, and immunity to infinite crash loops on corrupt media.

## Re-evaluation Triggers
- Introduce an out-of-process low-integrity `thumb-worker.exe` in `v1.x` if real-world WIC/MF crashes occur frequently enough that surviving the crash without restarting the UI window becomes important.
