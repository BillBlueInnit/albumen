# ADR 0015: Theme, Dark Mode, Windows Chrome & Single-Token Color Enforcement

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Switching Slint's internal `Palette.color-scheme` to dark leaves the Win32 titlebar blindingly white unless `DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE)` is set, and loses Windows 11 Mica backdrop and user accent color unless explicitly synced.
2. Photo viewing has a domain-specific quirk: even users who run Windows in **Light Mode** usually want a dark neutral backdrop (`#111111` or `#000000`) when viewing a photo full-screen.
3. Over months of development (especially with AI coding agents), a single hardcoded `#ffffff` or `Colors.black` in a sub-component breaks Dark Mode or Windows High Contrast accessibility.

## Decision
1. **Three Theme Modes:** `FollowSystem` (default), `Light`, `Dark` — switchable live at runtime without restarting.
   - Listen to `WM_SETTINGCHANGE` (`"ImmersiveColorSet"`) and `WM_SYSCOLORCHANGE` in `crates/platform-win` to update dark state, system accent color, and Windows High Contrast (`SPI_GETHIGHCONTRAST`) in real time.
2. **Native Windows Chrome Sync (`crates/platform-win`):**
   - Sync `DWMWA_USE_IMMERSIVE_DARK_MODE` on the top-level `HWND`.
   - On Windows 11 (build >= 22621), opt into `DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW` (Mica) for chrome surfaces where appropriate; gracefully fall back to solid `Theme.window-background` on Windows 10 22H2 or when High Contrast / transparency-off is active.
3. **Independent Viewer Backdrop:** Separate `ViewerBackground` setting (`Dark` `#111111` default, `PureBlack` `#000000`, `NeutralGrey` `#808080` for color judging, or `FollowTheme`).
4. **Automated Single-Source-of-Truth Lint:**
   - **All** color literals (`#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb()`, `rgba()`, `hsv()`, `hsva()`, `Colors.*`) are strictly restricted to **`crates/app/ui/theme.slint`**.
   - `cargo xtask lint` parses every other `.slint` file under `crates/app/ui/` and fails CI if any hardcoded color appears.

## Consequences
- Dark Mode, Light Mode, and High Contrast cannot silently regress as new views are added.

## Re-evaluation Triggers
- None; expand semantic tokens inside `theme.slint` whenever new UI states (warning badges, offline chips, selection rings) are needed.
