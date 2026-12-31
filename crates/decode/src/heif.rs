//! HEIF and AVIF through the system's `libheif` on Linux (ADR 0024).

use std::io::Read;

use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, Orientation};
use albumen_platform_linux::heif::{self, HeifError};

use crate::{
    DecodeError, DecodeRequest, DecodedImage, Decoder, cap_icc_profile, derive_color_hint,
    open_req_reader,
};

/// Far above real photos. `libheif` needs the whole file in memory.
#[cfg(target_pointer_width = "32")]
const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(not(target_pointer_width = "32"))]
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Linux backend for HEIF and AVIF. Reports `CodecMissing` without `libheif`.
#[derive(Debug, Default, Clone, Copy)]
pub struct HeifDecoder;

impl Decoder for HeifDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        matches!(fmt, ImageFormat::Heif | ImageFormat::Avif)
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        self.decode_with_resize(req, |_, _| None)
    }

    fn decode_with_resize(
        &self,
        req: &DecodeRequest,
        resize: crate::RgbaResizer,
    ) -> Result<DecodedImage, DecodeError> {
        req.check_guards()?;
        let decode =
            |bytes: &[u8]| heif::decode_samples(bytes, req.max_pixels, req.short_edge, resize);
        let image = match &req.bytes {
            Some(bytes) => decode(bytes),
            None => decode(&read_file(req)?),
        }
        .map_err(map_error)?;
        let image = match image {
            heif::HeifPixels::Standard(image) => image,
            heif::HeifPixels::Hdr {
                width,
                height,
                bits,
                primaries,
                transfer,
                rgba,
            } => {
                let data = if bits == 8 {
                    rgba.as_chunks::<2>().0.iter().map(|word| word[1]).collect()
                } else {
                    rgba
                };
                return crate::hdr::SourceSamples {
                    width,
                    height,
                    bits,
                    channels: 4,
                    data,
                    hdr: crate::hdr::HdrEncoding::from_codes(primaries, transfer, true),
                    orientation: Orientation::IDENTITY,
                    icc_profile: None,
                    color_hint: ColorSpaceHint::Unknown,
                }
                .into_sdr();
            }
        };
        let icc_profile = cap_icc_profile(image.icc_profile);
        let color_hint = if image.is_display_p3 {
            ColorSpaceHint::DisplayP3
        } else {
            derive_color_hint(icc_profile.as_deref(), false)
        };
        Ok(DecodedImage {
            width: image.width,
            height: image.height,
            source_size: image.source_size,
            rgba: image.rgba8,
            orientation: Orientation::IDENTITY,
            icc_profile,
            color_hint,
        })
    }
}

fn read_file(req: &DecodeRequest) -> Result<Vec<u8>, DecodeError> {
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
    Ok(data)
}

fn map_error(error: HeifError) -> DecodeError {
    let kind = match error {
        HeifError::LibraryMissing | HeifError::CodecMissing(_) => DecodeErrorKind::CodecMissing,
        HeifError::PixelLimit { .. } => DecodeErrorKind::PixelLimitExceeded,
        HeifError::Invalid(_) => DecodeErrorKind::CorruptData,
    };
    DecodeError::new(kind, error.to_string())
}
