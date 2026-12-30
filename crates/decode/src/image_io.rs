//! HEIF and AVIF through the system's Image I/O on macOS (ADR 0025).
#![forbid(unsafe_code)]

use std::io::Read;

use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, Orientation};
use albumen_platform_mac::image::{self, ImageError};

use crate::{DecodeError, DecodeRequest, DecodedImage, Decoder, open_req_reader};

/// Far above real photos. The whole file is read into memory.
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// macOS backend for HEIF and AVIF. The system turns the picture and converts its colors.
#[derive(Debug, Default, Clone, Copy)]
pub struct ImageIoDecoder;

impl Decoder for ImageIoDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        matches!(fmt, ImageFormat::Heif | ImageFormat::Avif)
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        req.check_guards()?;
        let decode = |bytes: &[u8]| image::decode(bytes, req.max_pixels, req.short_edge);
        let image = match &req.bytes {
            Some(bytes) => decode(bytes),
            None => {
                let mut data = Vec::new();
                open_req_reader(req)?
                    .take(MAX_FILE_BYTES)
                    .read_to_end(&mut data)
                    .map_err(DecodeError::io)?;
                decode(&data)
            }
        }
        .map_err(|error| {
            let kind = match error {
                ImageError::Unsupported => DecodeErrorKind::CodecMissing,
                ImageError::PixelLimit { .. } => DecodeErrorKind::PixelLimitExceeded,
                ImageError::Invalid => DecodeErrorKind::CorruptData,
            };
            DecodeError::new(kind, error.to_string())
        })?;
        Ok(DecodedImage {
            width: image.width,
            height: image.height,
            source_size: image.source_size,
            rgba: image.rgba8,
            orientation: Orientation::IDENTITY,
            icc_profile: None,
            color_hint: ColorSpaceHint::Srgb,
        })
    }
}
