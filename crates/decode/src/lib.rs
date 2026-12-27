//! Image decoding (ADR 0008).
//!
//! A `Decoder` trait with implementations registered per (format, platform):
//!
//! | Format      | Implementation                                   |
//! |-------------|--------------------------------------------------|
//! | JPEG        | `zune-jpeg` (SIMD, pure Rust)                    |
//! | PNG         | `png` / `zune-png`                               |
//! | WebP        | `image-webp`                                     |
//! | GIF         | `gif`                                            |
//! | HEIF / AVIF | Windows: WIC (+ HEVC/AV1 extensions); macOS: ImageIO; Linux: system libheif loaded dynamically |
//! | RAW, JXL    | later (`rawler`, `jxl-oxide`) — no architecture change needed |
//!
//! Rules: no C/C++ libraries compiled from source (no libheif/libavif/dav1d
//! via cmake). HEVC patent licensing is delegated to the OS codec. Inputs are
//! untrusted: decoders must never panic on malformed data (fuzzed in CI).
//! Requests/responses are plain messages so system-codec decoding can later
//! move into an out-of-process, low-integrity `thumb-worker.exe`.
#![forbid(unsafe_code)]

use albumen_model as _;
#[cfg(windows)]
use albumen_platform_win as _;
