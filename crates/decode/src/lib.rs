//! Image decoding behind a uniform [`Decoder`] trait (ADR 0008).
//!
//! Pure-Rust decoders handle JPEG (`zune-jpeg`), PNG (`png`), WebP
//! (`image-webp`), and GIF (`gif`). On Windows, HEIF/AVIF are delegated to WIC
//! via `albumen-platform-win`, and on Linux to the system's `libheif` via
//! `albumen-platform-linux`.
//!
//! Every decoder enforces two invariants before allocating or reading disk:
//! * **Cloud-placeholder guard (ADR 0007):** requests with
//!   `is_cloud_placeholder == true` fail immediately with
//!   [`DecodeErrorKind::CloudPlaceholderBlocked`] without opening the file.
//! * **Pixel-bomb guard:** requests whose `width * height` exceeds
//!   `max_pixels` fail with [`DecodeErrorKind::PixelLimitExceeded`] before
//!   allocating pixel buffers.
#![forbid(unsafe_code)]

mod cancel;
mod embedded;
mod gif;
pub mod hdr;
mod header;
#[cfg(target_os = "linux")]
mod heif;
#[cfg(target_os = "macos")]
mod image_io;
mod jpeg;
mod orient;
mod png;
mod registry;
mod resize;
mod webp;
#[cfg(windows)]
mod wic;

use std::path::PathBuf;

use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, Orientation};
use thiserror::Error;

pub use embedded::{EMBEDDED_HEAD_BYTES, GainMap, decode_embedded_thumbnail, jpeg_gain_map};
pub use gif::GifDecoder;
pub use header::{ImageHeader, probe_image_header, probe_image_header_bytes};
#[cfg(target_os = "linux")]
pub use heif::HeifDecoder;
#[cfg(target_os = "macos")]
pub use image_io::ImageIoDecoder;
pub use jpeg::{JpegDecoder, JpegSource, ScaledDecode};
pub use orient::parse_exif_orientation;
pub use png::PngDecoder;
pub use registry::DecoderRegistry;
pub use resize::{AreaDownscaler, cover_size, orient_in_place};
pub use webp::WebpDecoder;
#[cfg(windows)]
pub use wic::WicDecoder;

/// Plain owned decode request, ready to cross a process boundary later (ADR 0012).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeRequest {
    /// Filesystem path to decode from when `bytes` is `None`.
    pub path: Option<PathBuf>,
    /// In-memory encoded image bytes (takes precedence over `path` when present).
    pub bytes: Option<Vec<u8>>,
    /// Container format hint used for decoder dispatch.
    pub format: ImageFormat,
    /// The caller needs no more than this many pixels on the shorter side. Backends that
    /// can decode a smaller image directly return one at least this large.
    pub short_edge: Option<u32>,
    /// Maximum allowed decoded pixel count (`width * height`).
    pub max_pixels: u64,
    /// When `true`, decoding is refused immediately without touching disk (ADR 0007).
    pub is_cloud_placeholder: bool,
}

impl DecodeRequest {
    /// Creates a request targeting a filesystem path.
    pub fn from_path(path: PathBuf, format: ImageFormat, max_pixels: u64) -> Self {
        Self {
            path: Some(path),
            bytes: None,
            format,
            short_edge: None,
            max_pixels,
            is_cloud_placeholder: false,
        }
    }

    /// Creates a request targeting in-memory bytes.
    pub fn from_bytes(bytes: Vec<u8>, format: ImageFormat, max_pixels: u64) -> Self {
        Self {
            path: None,
            bytes: Some(bytes),
            format,
            short_edge: None,
            max_pixels,
            is_cloud_placeholder: false,
        }
    }

    pub(crate) fn check_guards(&self) -> Result<(), DecodeError> {
        if self.is_cloud_placeholder {
            return Err(DecodeError::new(
                DecodeErrorKind::CloudPlaceholderBlocked,
                "refusing to open or hydrate cloud placeholder",
            ));
        }
        Ok(())
    }
}

/// Decoded upright-unapplied packed 8-bit RGBA image plus extracted color/orientation metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Decoded pixel width.
    pub width: u32,
    /// Decoded pixel height.
    pub height: u32,
    /// Size of the original before orientation. Differs from `width` and `height` when
    /// `DecodeRequest::short_edge` allowed a smaller decode.
    pub source_size: (u32, u32),
    /// Tightly packed 8-bit RGBA pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    /// Raw EXIF orientation tag normalized to `1..=8`.
    pub orientation: Orientation,
    /// Embedded ICC color profile bytes, when present.
    pub icc_profile: Option<Vec<u8>>,
    /// Coarse source color-space hint derived from metadata.
    pub color_hint: ColorSpaceHint,
}

/// Decoded image metadata returned alongside caller-owned pixel storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedMeta {
    /// Decoded pixel width (before orientation).
    pub width: u32,
    /// Decoded pixel height (before orientation).
    pub height: u32,
    /// Size of the original before orientation.
    pub source_size: (u32, u32),
    /// Raw EXIF orientation tag normalized to `1..=8`.
    pub orientation: Orientation,
    /// Embedded ICC color profile bytes, when present.
    pub icc_profile: Option<Vec<u8>>,
    /// Coarse source color-space hint derived from metadata.
    pub color_hint: ColorSpaceHint,
}

impl DecodedMeta {
    /// Wraps `rgba` into a [`DecodedImage`].
    pub fn with_rgba(self, rgba: Vec<u8>) -> DecodedImage {
        DecodedImage {
            width: self.width,
            height: self.height,
            source_size: self.source_size,
            rgba,
            orientation: self.orientation,
            icc_profile: self.icc_profile,
            color_hint: self.color_hint,
        }
    }
}

/// Destination allocator invoked once a decoder knows the stored output size.
/// Keeping the hot decoder loops behind `&mut dyn PixelSink` ensures they stay
/// non-generic inside `albumen-decode` (`opt-level = 3`) even when called from
/// size-optimized crates (`opt-level = "z"`).
pub trait PixelSink {
    /// Allocates and returns a mutable RGBA8 slice of length at least `width * height * 4`.
    fn alloc(&mut self, width: u32, height: u32, orientation: Orientation) -> Option<&mut [u8]>;
}

pub(crate) struct FnSink<T, F> {
    pub(crate) alloc: Option<F>,
    pub(crate) target: Option<T>,
}

impl<T, F> FnSink<T, F> {
    pub(crate) fn new(alloc: F) -> Self {
        Self {
            alloc: Some(alloc),
            target: None,
        }
    }
}

impl<T: AsMut<[u8]>, F: FnOnce(u32, u32, Orientation) -> T> PixelSink for FnSink<T, F> {
    fn alloc(&mut self, width: u32, height: u32, orientation: Orientation) -> Option<&mut [u8]> {
        let alloc = self.alloc.take()?;
        let slot = self.target.insert(alloc(width, height, orientation));
        Some(slot.as_mut())
    }
}

/// Typed decode failure carrying a stable [`DecodeErrorKind`].
#[derive(Debug, Error)]
#[error("{kind:?}: {message}")]
pub struct DecodeError {
    /// Stable classification shared across layers.
    pub kind: DecodeErrorKind,
    /// Human-readable error context (never logs raw user paths in callers per ADR 0020).
    pub message: String,
}

impl DecodeError {
    /// Creates a new decode error with the given kind and message.
    pub fn new(kind: DecodeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Returns the error classification.
    pub fn kind(&self) -> DecodeErrorKind {
        self.kind
    }

    pub(crate) fn pixel_limit(width: u32, height: u32, max_pixels: u64) -> Self {
        Self::new(
            DecodeErrorKind::PixelLimitExceeded,
            format!("image {width}x{height} exceeds max_pixels {max_pixels}"),
        )
    }

    pub(crate) fn io(err: std::io::Error) -> Self {
        Self::new(DecodeErrorKind::Io, err.to_string())
    }
}

/// Backend decoder interface dispatched by [`DecoderRegistry`].
pub trait Decoder: Send + Sync {
    /// Returns `true` if this decoder handles `fmt`.
    fn supports(&self, fmt: ImageFormat) -> bool;

    /// Decodes `req` into packed 8-bit RGBA pixels.
    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError>;

    /// A native decoder can resize borrowed rows before copying to Rust. Other
    /// backends return their usual image for the caller to resize.
    fn decode_with_resize(
        &self,
        req: &DecodeRequest,
        _resize: RgbaResizer,
    ) -> Result<DecodedImage, DecodeError> {
        self.decode(req)
    }
}

/// Receives the decoded size and a row accessor for straight RGBA8. Return the
/// resized width, height and packed pixels, or `None` to keep the decoded size.
pub type RgbaResizer =
    for<'a> fn((u32, u32), &dyn Fn(usize) -> &'a [u8]) -> Option<(u32, u32, Vec<u8>)>;

pub(crate) fn check_pixel_limit(
    width: u32,
    height: u32,
    max_pixels: u64,
) -> Result<usize, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("invalid zero image dimension: {width}x{height}"),
        ));
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| DecodeError::pixel_limit(width, height, max_pixels))?;
    if pixels > max_pixels {
        return Err(DecodeError::pixel_limit(width, height, max_pixels));
    }
    let pixel_count =
        usize::try_from(pixels).map_err(|_| DecodeError::pixel_limit(width, height, max_pixels))?;
    let _rgba_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| DecodeError::pixel_limit(width, height, max_pixels))?;
    Ok(pixel_count)
}

/// Maximum accepted embedded ICC color profile size (16 MiB).
pub const MAX_ICC_BYTES: usize = 16 * 1024 * 1024;

/// Drops empty or oversized embedded ICC profiles so untrusted blobs are never
/// forwarded to color management (`moxcms`).
pub fn cap_icc_profile(icc: Option<Vec<u8>>) -> Option<Vec<u8>> {
    icc.filter(|bytes| !bytes.is_empty() && bytes.len() <= MAX_ICC_BYTES)
}

pub(crate) fn cap_icc_slice(icc: Option<&[u8]>) -> Option<Vec<u8>> {
    icc.filter(|bytes| !bytes.is_empty() && bytes.len() <= MAX_ICC_BYTES)
        .map(<[u8]>::to_vec)
}

pub(crate) fn validate_rgba_len(
    rgba: Vec<u8>,
    pixel_count: usize,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, DecodeError> {
    let expected = pixel_count
        .checked_mul(4)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "RGBA buffer overflow"))?;
    if rgba.len() != expected {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!(
                "expected {expected} RGBA bytes for {width}x{height}, got {}",
                rgba.len()
            ),
        ));
    }
    Ok(rgba)
}

pub(crate) fn derive_color_hint(icc: Option<&[u8]>, is_explicit_srgb: bool) -> ColorSpaceHint {
    if icc.is_some_and(|bytes| !bytes.is_empty()) {
        ColorSpaceHint::IccEmbedded
    } else if is_explicit_srgb {
        ColorSpaceHint::Srgb
    } else {
        ColorSpaceHint::Unknown
    }
}

pub(crate) fn rgba_from_rgb(rgb: &[u8], pixel_count: usize) -> Result<Vec<u8>, DecodeError> {
    let expected = pixel_count
        .checked_mul(3)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "RGB buffer overflow"))?;
    if rgb.len() != expected {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {expected} RGB bytes, got {}", rgb.len()),
        ));
    }
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for &[r, g, b] in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    Ok(rgba)
}

pub(crate) fn rgba_from_gray(gray: &[u8], pixel_count: usize) -> Result<Vec<u8>, DecodeError> {
    if gray.len() != pixel_count {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {pixel_count} gray bytes, got {}", gray.len()),
        ));
    }
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for &l in gray {
        rgba.extend_from_slice(&[l, l, l, 255]);
    }
    Ok(rgba)
}

pub(crate) fn rgba_from_gray_alpha(ga: &[u8], pixel_count: usize) -> Result<Vec<u8>, DecodeError> {
    let expected = pixel_count
        .checked_mul(2)
        .ok_or_else(|| DecodeError::new(DecodeErrorKind::CorruptData, "gray+alpha overflow"))?;
    if ga.len() != expected {
        return Err(DecodeError::new(
            DecodeErrorKind::CorruptData,
            format!("expected {expected} gray+alpha bytes, got {}", ga.len()),
        ));
    }
    let mut rgba = Vec::with_capacity(pixel_count * 4);
    for &[l, a] in ga.as_chunks::<2>().0 {
        rgba.extend_from_slice(&[l, l, l, a]);
    }
    Ok(rgba)
}

pub(crate) fn open_req_reader(req: &DecodeRequest) -> Result<std::fs::File, DecodeError> {
    let path = req.path.as_deref().ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::CorruptData,
            "decode request has neither bytes nor path",
        )
    })?;
    #[cfg(windows)]
    {
        albumen_platform_win::fs::open_local_readonly_no_recall(path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::Unsupported {
                DecodeError::new(DecodeErrorKind::CloudPlaceholderBlocked, err.to_string())
            } else {
                DecodeError::io(err)
            }
        })
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path).map_err(DecodeError::io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_icc_profile_drops_empty_and_oversized_blobs() {
        assert_eq!(cap_icc_profile(None), None);
        assert_eq!(cap_icc_profile(Some(Vec::new())), None);

        let exact = vec![0x42u8; MAX_ICC_BYTES];
        let kept = cap_icc_profile(Some(exact));
        assert_eq!(kept.as_deref().map(<[u8]>::len), Some(MAX_ICC_BYTES));
        assert_eq!(
            derive_color_hint(kept.as_deref(), false),
            ColorSpaceHint::IccEmbedded
        );

        let oversized = vec![0x42u8; MAX_ICC_BYTES + 1];
        let dropped = cap_icc_profile(Some(oversized));
        assert_eq!(dropped, None);
        assert_eq!(
            derive_color_hint(dropped.as_deref(), false),
            ColorSpaceHint::Unknown
        );
        assert_eq!(
            derive_color_hint(dropped.as_deref(), true),
            ColorSpaceHint::Srgb
        );

        assert_eq!(cap_icc_slice(Some(&[])), None);
        let small = [1u8, 2, 3, 4];
        assert_eq!(cap_icc_slice(Some(&small)), Some(small.to_vec()));
    }

    #[test]
    fn open_req_reader_opens_local_file_and_maps_missing_to_io() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tmp, b"decode-test").unwrap();
        let req = DecodeRequest::from_path(tmp.path().to_path_buf(), ImageFormat::Png, 16);
        let mut file = open_req_reader(&req).unwrap();
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut buf).unwrap();
        assert_eq!(buf, b"decode-test");

        let missing = DecodeRequest::from_path(
            tmp.path().with_file_name("definitely_missing_albumen.png"),
            ImageFormat::Png,
            16,
        );
        let err = open_req_reader(&missing).unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::Io);
    }
}
