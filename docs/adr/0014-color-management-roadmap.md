# ADR 0014: Color Management Roadmap (Embedded ICC -> sRGB First)

> **Beta 3 update.** Monitor-aware SDR conversion supersedes the original sRGB-only viewer plan. Keep thumbnails portable and use compositor-managed sRGB where appropriate. Native HDR requires high-precision source samples, a negotiated display surface and hardware verification. Never infer HDR output from a file tag, EDID or an 8-bit screenshot. The original decision follows for context.

> **Beta 4 update.** Phase 3 has begun without another renderer. The interface keeps its 8 bits, and the system lays the bright version of a resting photo over the window: a scRGB swap chain with DirectComposition on Windows, a layer with extended dynamic range on macOS 14 and a subsurface with `color-management-v1` on Wayland. A surface above the window with holes for the controls was chosen over a transparent window with the photo below it, because it leaves input methods, accessibility, window transparency and the renderers alone and works the same everywhere. How it looks is described in [NATIVE-UI.md](../NATIVE-UI.md#hdr-照片怎样显示). None of it has been seen on an HDR screen yet.

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
iPhones and modern cameras shoot in **Display P3** or **Adobe RGB**, embedding an ICC profile (or CICP tags in HEIF/AVIF). Most lightweight Windows viewers ignore ICC profiles and dump raw pixel values straight into an sRGB window, making P3 skin tones look dull/desaturated and Adobe RGB greens look radioactive — immediately failing the "looks like my phone gallery" expectation. Conversely, full end-to-end wide-gamut swapchain + HDR composition across OpenGL/FemtoVG on day one is complex.

## Decision
Stage color management in three clean phases:
1. **Phase 1 (`v0.1` — `v1.0`, Mandatory):**
   - Extract embedded ICC profiles (from JPEG APP2, PNG `iCCP`/`sRGB`, WebP `ICCP`, WIC `IWICColorContext` for HEIF/AVIF) or CICP/EXIF `ColorSpace` tags.
   - Transform pixels to **sRGB** using pure-Rust **`moxcms`** (fast SIMD, permissive license, zero C code — no `lcms2-sys`).
   - Perform the conversion **once during thumbnail generation** (so cached `grid` and `preview` packs are already normalized sRGB — zero runtime scroll cost) and once when decoding full-resolution images for the viewer.
2. **Phase 2 (`v1.x` — Monitor Profile Output):**
   - Query the active monitor's ICC profile on Windows (`WcsGetDefaultColorProfile` / `GetICMProfileW`, listening to `WM_DISPLAYCHANGE` and cross-monitor window moves) and transform full-screen viewer images from source space -> monitor space.
3. **Phase 3 (`v2.0` — HDR & Gain Maps):**
   - Support ISO 21496-1 / Apple / Android Ultra HDR gain-map images and 10-bit scRGB/HDR10 swapchains when running on an HDR-enabled display (likely paired with a `wgpu`/DirectComposition presentation path).

## Consequences
- iPhone Display P3 and DSLR Adobe RGB photos immediately render with accurate, non-washed-out colors on every monitor with zero C dependencies and zero scroll overhead.

## Re-evaluation Triggers
- Advance Phase 2/3 once Slint exposes wide-gamut / 10-bit surface formats cleanly.
