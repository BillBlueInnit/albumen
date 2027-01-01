//! Windows Imaging Component (WIC) decoder adapter for HEIF/AVIF (ADR 0008).

use albumen_model::{DecodeErrorKind, ImageFormat, Orientation};
use albumen_platform_win::wic::{WicError, decode_file_wic};

use crate::{
    DecodeError, DecodeRequest, DecodedImage, Decoder, cap_icc_profile, derive_color_hint,
};

/// The system's codecs scale by themselves, each in its own way, and what they do with HDR on the
/// way depends on the size. So a small picture is made from as many pixels as the viewer asks for.
/// It looks like the open photo then, whatever the codec does.
const LEAST_EDGE: u32 = 1080;

fn edge_to_ask_for(short_edge: Option<u32>) -> Option<u32> {
    short_edge.map(|edge| edge.max(LEAST_EDGE))
}

/// Windows WIC backend delegating HEIF and AVIF decoding to OS codecs.
#[derive(Debug, Default, Clone, Copy)]
pub struct WicDecoder;

impl Decoder for WicDecoder {
    fn supports(&self, fmt: ImageFormat) -> bool {
        matches!(fmt, ImageFormat::Heif | ImageFormat::Avif)
    }

    fn decode(&self, req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
        req.check_guards()?;
        let path = req.path.as_deref().ok_or_else(|| {
            DecodeError::new(
                DecodeErrorKind::UnsupportedFormat,
                "WIC decoder requires a filesystem path",
            )
        })?;

        let short_edge = edge_to_ask_for(req.short_edge);
        let img = decode_file_wic(path, short_edge, req.max_pixels).map_err(map_wic_error)?;
        let icc_profile = cap_icc_profile(img.icc_profile);
        let color_hint = derive_color_hint(icc_profile.as_deref(), false);
        Ok(DecodedImage {
            width: img.width,
            height: img.height,
            source_size: (img.source_width, img.source_height),
            rgba: img.rgba8,
            orientation: Orientation::from_exif(img.orientation.unwrap_or(1)),
            icc_profile,
            color_hint,
        })
    }
}

fn map_wic_error(err: WicError) -> DecodeError {
    let kind = match &err {
        WicError::CodecMissing { .. } => DecodeErrorKind::CodecMissing,
        WicError::PixelLimitExceeded { .. } => DecodeErrorKind::PixelLimitExceeded,
        WicError::UnsupportedPlatform => DecodeErrorKind::UnsupportedFormat,
        WicError::Wic { hresult, .. } if (*hresult & 0xFFFF_0000) == 0x8007_0000 => {
            DecodeErrorKind::Io
        }
        WicError::InvalidDimensions { .. }
        | WicError::BufferOverflow { .. }
        | WicError::ComInit { .. }
        | WicError::Wic { .. } => DecodeErrorKind::CorruptData,
    };
    DecodeError::new(kind, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_picture_comes_from_the_pixels_of_the_viewer() {
        let grid = albumen_model::ThumbTier::GRID_DECODE_EDGE;
        assert_eq!(edge_to_ask_for(Some(grid)), Some(LEAST_EDGE));
        assert_eq!(edge_to_ask_for(Some(1440)), Some(1440));
        assert_eq!(edge_to_ask_for(None), None);
    }

    #[test]
    fn maps_win32_io_hresults_to_io_error_kind() {
        for hr in [0x8007_0002, 0x8007_0005, 0x8007_0020] {
            let err = map_wic_error(WicError::Wic {
                context: "CreateDecoderFromFilename",
                hresult: hr,
            });
            assert_eq!(err.kind(), DecodeErrorKind::Io);
        }

        let decode_err = map_wic_error(WicError::Wic {
            context: "CopyPixels",
            hresult: 0x8898_2F61,
        });
        assert_eq!(decode_err.kind(), DecodeErrorKind::CorruptData);
    }
}
