# ADR 0008: Hybrid Image Decoding Pipeline

- **Status:** Accepted
- **Date:** 2026-12-27

## Context & Pitfalls
- Pure OS decoding (`WIC` for everything) behaves inconsistently across Windows versions (especially animated WebP, malformed EXIF orientations, and color profiles) and won't match macOS/Linux later.
- Pure bundled decoding (compiling `libheif`, `libde265`, `dav1d`, `libjpeg-turbo` from C/C++) violates our no-`cmake` compile budget (ADR 0004) and triggers HEVC patent issues (ADR 0003).
- User photo folders contain corrupt, truncated, or adversarial files downloaded from the internet; memory-safe decoders drastically reduce RCE/crash risk.

## Decision
Define an OS-agnostic `Decoder` trait in `crates/decode` with format-dispatched backends:
1. **Pure-Rust SIMD Decoders (Cross-Platform Identical, Memory-Safe):**
   - **JPEG:** `zune-jpeg` decodes full images. For in-memory requests with a short-edge hint, `jpeg-decoder` can decode at 1/8, 1/4 or 1/2 resolution. Unsupported variants fall back to full decoding. The grid targets a 384 px short edge, caps panoramas at 1536 px and accepts a short edge of 352 px during decoding. A 4000×3000 JPEG can therefore decode directly to 500×375.
   - **PNG:** `png` or `zune-png`.
   - **WebP:** `image-webp` (static + animated frames).
   - **GIF:** `gif` (static + animated frames).
2. **OS Native Codecs (Hardware-Accelerated, Zero Patent/Compile Burden):**
   - **HEIF / HEIC & AVIF (& initial RAW fallback):** Windows Imaging Component (**WIC**, `IWICImagingFactory` in `crates/platform-win`), which delegates to Media Foundation / Microsoft HEVC & AV1 Video Extensions (using GPU hardware decode when available).
   - Future macOS: `ImageIO`. Linux loads the system’s `libheif.so.1` at runtime (ADR 0024).
3. **Extensibility:** Pure-Rust `rawler` (camera RAW) and `jxl-oxide` (JPEG XL) can be registered behind the same `Decoder` trait in future releases without architectural changes.
4. **Process-Boundary Readiness:** `Decoder` inputs (file handle / byte slice + target max dimensions) and outputs (planar/RGBA buffer + extracted ICC bytes + orientation) are plain value structs so WIC calls can move out-of-process later if needed (ADR 0012).

## Consequences
- Fast pure-Rust compiles, memory safety on 90 %+ of web images, full hardware-backed HEIC/AVIF support on Windows, zero patent liability.
- Must detect missing Windows HEVC/AV1 extensions (`WINCODEC_ERR_COMPONENTNOTFOUND`) and show a helpful one-click link (`ms-windows-store://pdp/?ProductId=9NMZLZ57R3T7` / free AV1 extension `9MVZQVXJBQ9V`).

## Re-evaluation Triggers
- If a pure-Rust AV1 still-image decoder matures with competitive SIMD speed and no C dependencies, AVIF can migrate from WIC to pure Rust.
