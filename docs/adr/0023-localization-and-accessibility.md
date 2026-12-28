# ADR 0023: Localization (`@tr()` + `.po`) & Accessibility (AccessKit)

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
1. Hardcoding translations inside `.rs` match tables (as done in BoxPilot's `src/i18n/*.rs`) forces a Rust recompile for every typo fix — violating ADR 0004 — and prevents non-programmer translators from contributing via standard localization tools.
2. Pulling in the full `icu4x` suite for date/number formatting adds heavy data blobs and compile time, whereas a photo gallery only formats a handful of domain strings (Year/Month/Day headers, byte sizes `12.4 MB`, shutter speed `1/250 s`, `f/1.8`, `ISO 400`).
3. Custom virtualized canvas/grid widgets in custom UI frameworks are completely invisible to screen readers and keyboard users unless accessibility semantics are wired in from the start.

## Decision
1. **Slint `@tr()` + Bundled Gettext `.po` Catalogs:**
   - Wrap every user-visible string in `.slint` files with `@tr("...")` (and use a lightweight lookup table over the same `.po` catalog for the few dynamic strings formatted in Rust).
   - Store translations under `crates/app/translations/<locale>/LC_MESSAGES/albumen.po`, bundled into the binary at build time (`slint-build` bundled translations — single `.exe` portability preserved).
   - **Initial locales:** **Simplified Chinese (`zh_CN`)** and **English (`en`)**; default to OS locale with an instant manual override in Settings.
2. **Lightweight Locale Formatting (No Direct `icu4x` Deps):**
   - Albumen's own crates must **not** add direct `icu4x` dependencies. Implement a tiny formatting module (~100 lines) for locale-specific timeline headers (e.g., `2026年12月27日` vs `Dec 27, 2026`), file sizes, and photographic exposure values.
   - Note: `slint` `1.19.1` itself transitively pulls `icu_*` `2.4.0` crates (`icu_locale_core`, `icu_normalizer`, `icu_plurals`, `icu_properties`, `icu_provider`, `icu_segmenter`, `icu_decimal`, etc.) for text shaping, bidi, and formatting; those transitive dependencies come solely from Slint and are not consumed directly by Albumen crates.
3. **Accessibility (`AccessKit` via Slint):**
   - Custom thumbnail tiles, section headers, and toolbar icon buttons in `.slint` MUST declare `accessible-role` and `accessible-label` (e.g., filename + capture date + favorite/video/offline state) and full keyboard navigation (Arrow keys in grid, Enter to open, Esc to return, Space to play/toggle, F2/Ctrl+I for metadata).

## Consequences
- Zero Rust recompile for translation edits, Weblate-ready `.po` files for future community languages, compact binary size, and first-class keyboard + screen-reader usability.

## Re-evaluation Triggers
- Revisit `icu4x` only if RTL languages or complex plural/calendar rules are requested post-`v1.0`.
