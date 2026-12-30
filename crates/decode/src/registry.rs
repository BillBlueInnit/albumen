//! Format-dispatched decoder registry (ADR 0008).

use std::fmt;

use albumen_model::{DecodeErrorKind, ImageFormat};

use crate::{
    DecodeError, DecodeRequest, DecodedImage, Decoder, GifDecoder, JpegDecoder, PngDecoder,
    WebpDecoder,
};

/// Registry selecting the appropriate [`Decoder`] backend for each [`ImageFormat`].
pub struct DecoderRegistry {
    decoders: Vec<Box<dyn Decoder>>,
}

impl DecoderRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            decoders: Vec::new(),
        }
    }

    /// Creates the default registry: pure-Rust JPEG/PNG/WebP/GIF plus the system's
    /// HEIF codecs (WIC on Windows, `libheif` on Linux, Image I/O on macOS).
    pub fn default_registry() -> Self {
        let mut reg = Self::new();
        reg.register(Box::new(JpegDecoder));
        reg.register(Box::new(PngDecoder));
        reg.register(Box::new(WebpDecoder));
        reg.register(Box::new(GifDecoder));
        #[cfg(windows)]
        reg.register(Box::new(crate::WicDecoder));
        #[cfg(target_os = "linux")]
        reg.register(Box::new(crate::HeifDecoder));
        #[cfg(target_os = "macos")]
        reg.register(Box::new(crate::ImageIoDecoder));
        reg
    }

    /// Appends a decoder backend to the registry.
    pub fn register(&mut self, decoder: Box<dyn Decoder>) {
        self.decoders.push(decoder);
    }

    /// Returns `true` if any registered backend claims support for `fmt`.
    pub fn supports(&self, fmt: ImageFormat) -> bool {
        self.decoders.iter().any(|d| d.supports(fmt))
    }

    /// Enforces request guards and dispatches `req` to the first matching backend.
    pub fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        self.decoder(req)?.decode(req)
    }

    /// Offers the first matching backend a chance to shrink its native buffer
    /// without allocating a second copy of the full image.
    pub fn decode_with_resize(
        &self,
        req: &DecodeRequest,
        resize: crate::RgbaResizer,
    ) -> Result<DecodedImage, DecodeError> {
        self.decoder(req)?.decode_with_resize(req, resize)
    }

    fn decoder(&self, req: &DecodeRequest) -> Result<&dyn Decoder, DecodeError> {
        req.check_guards()?;
        for decoder in &self.decoders {
            if decoder.supports(req.format) {
                return Ok(decoder.as_ref());
            }
        }
        let kind = match req.format {
            ImageFormat::Heif | ImageFormat::Avif => DecodeErrorKind::CodecMissing,
            _ => DecodeErrorKind::UnsupportedFormat,
        };
        Err(DecodeError::new(
            kind,
            format!("no decoder registered for {:?}", req.format),
        ))
    }
}

impl Default for DecoderRegistry {
    fn default() -> Self {
        Self::default_registry()
    }
}

impl fmt::Debug for DecoderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecoderRegistry")
            .field("decoder_count", &self.decoders.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn cloud_placeholder_is_blocked_before_opening_disk() {
        let reg = DecoderRegistry::default_registry();
        let mut req = DecodeRequest::from_path(
            PathBuf::from(r"Z:\nonexistent-cloud-dir\never_open.jpg"),
            ImageFormat::Jpeg,
            1024,
        );
        req.is_cloud_placeholder = true;

        let err = reg.decode(&req).unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::CloudPlaceholderBlocked);

        // Also blocked for Unknown formats before dispatch.
        req.format = ImageFormat::Unknown;
        let err_unknown = reg.decode(&req).unwrap_err();
        assert_eq!(err_unknown.kind(), DecodeErrorKind::CloudPlaceholderBlocked);
    }

    #[test]
    fn default_registry_supports_core_formats_and_rejects_unknown() {
        let reg = DecoderRegistry::default_registry();
        assert!(reg.supports(ImageFormat::Jpeg));
        assert!(reg.supports(ImageFormat::Png));
        assert!(reg.supports(ImageFormat::WebP));
        assert!(reg.supports(ImageFormat::Gif));
        #[cfg(any(windows, target_os = "linux"))]
        {
            assert!(reg.supports(ImageFormat::Heif));
            assert!(reg.supports(ImageFormat::Avif));
        }
        assert!(!reg.supports(ImageFormat::Unknown));

        let err = reg
            .decode(&DecodeRequest::from_bytes(
                Vec::new(),
                ImageFormat::Unknown,
                16,
            ))
            .unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::UnsupportedFormat);
    }
}
