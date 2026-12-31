//! HEIF and AVIF through the system's Image I/O on macOS (ADR 0025).
#![forbid(unsafe_code)]

use std::io::Read;

use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, Orientation};
use albumen_platform_mac::image::{self, ImageError};

use crate::{DecodeError, DecodeRequest, DecodedImage, Decoder, open_req_reader};

/// Far above real photos. The whole file is read into memory.
#[cfg(target_pointer_width = "32")]
const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(not(target_pointer_width = "32"))]
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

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
                let file = open_req_reader(req)?;
                let size = file.metadata().map_err(DecodeError::io)?.len();
                if size > MAX_FILE_BYTES {
                    return Err(DecodeError::new(
                        DecodeErrorKind::PixelLimitExceeded,
                        "HEIF file is too large to load",
                    ));
                }
                let cap = usize::try_from(size).map_err(|_| {
                    DecodeError::new(
                        DecodeErrorKind::PixelLimitExceeded,
                        "HEIF file is too large to load",
                    )
                })?;
                let mut data = Vec::with_capacity(cap);
                file.take(MAX_FILE_BYTES.saturating_add(1))
                    .read_to_end(&mut data)
                    .map_err(DecodeError::io)?;
                if data.len() as u64 > MAX_FILE_BYTES {
                    return Err(DecodeError::new(
                        DecodeErrorKind::PixelLimitExceeded,
                        "HEIF file is too large to load",
                    ));
                }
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
