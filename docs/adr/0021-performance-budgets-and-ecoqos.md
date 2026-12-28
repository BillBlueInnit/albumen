# ADR 0021: Quantified Performance Budgets & Background EcoQoS

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
"Low memory, low overhead, high performance" degrades silently without concrete numbers. Specific desktop pitfalls:
- A single looping spinner or timer in Slint keeps the GPU rendering at 60 fps continuously while minimized or idle.
- Unbounded decoded-image caches or eagerly loading 100,000 SQLite rows into Rust `Vec`s pushes RAM past 1 GB.
- First-time thumbnailing of 100,000 photos on all P-cores spins laptop fans to max, drains battery, and stutters the user's foreground game or browser.

## Decision
Enforce concrete **Resource & Latency Budgets**:
1. **Cold Start to First Frame:** **< 300 ms** on warm SSD (both library launch to timeline skeleton and double-click Viewer Fast Path).
2. **Idle Footprint:** **~0.0 % CPU and 0 GPU frames/sec** within 2 seconds of user interaction + background queue completion.
   - **UI Rule:** No infinite animations without an active job; pause all animations and drop non-essential staging buffers when the window is minimized (`Window::is_minimized` / `WM_SIZE` `SIZE_MINIMIZED`).
3. **Memory Budget (100,000-Photo Library):**
   - Steady browsing working set: **< 200 MB**.
   - Keep timeline rows in SQLite and fetch only lightweight group headers (`(day, count, offset)`) + active viewport pages (~200 items).
   - Enforce explicit byte-capped **LRU budgets** (configurable in `config.toml`): e.g., **64 MB** for decoded RAM thumbnails and **96 MB** for uploaded GPU `slint::Image` textures, evicting off-screen tiles outside `viewport ± 3 screens`.
4. **Good-Citizen Background Indexing (`crates/platform-win::power`):**
   - Apply `SetThreadPriority(THREAD_MODE_BACKGROUND_BEGIN)` (lowers CPU, I/O, and memory page priority) and Windows 11 **EcoQoS** (`SetThreadInformation` `ThreadPowerThrottling` -> schedules onto E-cores) strictly to **`Background`-lane** worker threads (never to `Visible` or `Prefetch` lanes!).
   - Detect battery / power-saver mode (`GetSystemPowerStatus`) and active foreground full-screen apps (`SHQueryUserNotificationState`) to automatically reduce background worker concurrency (e.g., down to 1–2 threads).

## Consequences
- Albumen feels instantaneous in the foreground while staying silent and invisible during multi-hour initial indexing on laptops.

## Re-evaluation Triggers
- Add automated CI smoke benchmarks checking cold-start time and 100k paged query RAM (with generous CI-runner variance margins to catch 2x/5x regressions without flakiness).
