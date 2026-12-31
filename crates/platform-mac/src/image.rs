//! HEIF and AVIF through the system's Image I/O (ADR 0008, ADR 0025).

use std::ffi::c_void;

use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
    CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, CGImageComponentInfo, kCGColorSpaceExtendedLinearSRGB, kCGColorSpaceSRGB,
};
use objc2_image_io::{
    CGImageSource, kCGImagePropertyPixelHeight, kCGImagePropertyPixelWidth,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailWithTransform,
    kCGImageSourceShouldCache, kCGImageSourceThumbnailMaxPixelSize,
};
use thiserror::Error;

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    #[error("the system cannot read this kind of image")]
    Unsupported,
    #[error("image {width}x{height} exceeds the pixel limit")]
    PixelLimit { width: u32, height: u32 },
    #[error("the image is damaged")]
    Invalid,
}

/// Upright RGBA8 pixels in sRGB, not multiplied with their opacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// Size of the upright picture in the file.
    pub source_size: (u32, u32),
    pub rgba8: Vec<u8>,
}

/// Decodes the main picture, refusing more than `max_pixels` before any pixel is read. With
/// `min_edge`, the shorter side has at least that many pixels, but not many more.
pub fn decode(data: &[u8], max_pixels: u64, min_edge: Option<u32>) -> Result<Image, ImageError> {
    let data = CFData::from_bytes(data);
    // SAFETY: there are no options whose types could be wrong.
    let source = unsafe { CGImageSource::with_data(&data, None) }.ok_or(ImageError::Unsupported)?;
    // SAFETY: the source is live.
    let index = unsafe { source.primary_image_index() };
    let (width, height) = stored_size(&source, index).ok_or(ImageError::Unsupported)?;
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(ImageError::PixelLimit { width, height });
    }
    let (long, short) = (width.max(height), width.min(height));
    let longest = match min_edge {
        Some(edge) if edge > 0 && edge < short => {
            let long = u64::from(long) * u64::from(edge);
            u32::try_from(long.div_ceil(u64::from(short))).unwrap_or(u32::MAX)
        }
        _ => long,
    };
    let picture = upright(&source, index, longest).ok_or(ImageError::Invalid)?;
    let (shown_w, shown_h) = (size(&picture).0, size(&picture).1);
    if shown_w == 0 || shown_h == 0 {
        return Err(ImageError::Invalid);
    }
    // Only the turned picture tells which side is which.
    let is_turned = (shown_w > shown_h) != (width > height) && shown_w != shown_h;
    let source_size = if is_turned {
        (height, width)
    } else {
        (width, height)
    };
    let mut rgba8 = draw(&picture, shown_w, shown_h).ok_or(ImageError::Invalid)?;
    if CGImage::alpha_info(Some(&picture)) != CGImageAlphaInfo::NoneSkipLast {
        divide_by_opacity(&mut rgba8);
    }
    Ok(Image {
        width: shown_w,
        height: shown_h,
        source_size,
        rgba8,
    })
}

/// Upright linear extended sRGB (`1.0` = SDR diffuse white) RGBA `f32` pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct HdrImage {
    pub width: u32,
    pub height: u32,
    pub source_size: (u32, u32),
    pub rgba_f32: Vec<f32>,
}

/// Decodes an HDR HEIF/AVIF (PQ, HLG, ISO 21496-1, or Apple gain map) via Image I/O
/// `kCGImageSourceDecodeToHDR` into extended linear sRGB `f32` RGBA pixels.
pub fn decode_hdr_float(
    data: &[u8],
    max_pixels: u64,
    min_edge: Option<u32>,
) -> Result<HdrImage, ImageError> {
    let decode_request = newer_constant(c"kCGImageSourceDecodeRequest");
    let decode_hdr = newer_constant(c"kCGImageSourceDecodeToHDR");
    let (Some(decode_request), Some(decode_hdr)) = (decode_request, decode_hdr) else {
        return Err(ImageError::Unsupported);
    };
    let data = CFData::from_bytes(data);
    // SAFETY: there are no options whose types could be wrong.
    let source = unsafe { CGImageSource::with_data(&data, None) }.ok_or(ImageError::Unsupported)?;
    // SAFETY: the source is live.
    let index = unsafe { source.primary_image_index() };
    let (width, height) = stored_size(&source, index).ok_or(ImageError::Unsupported)?;
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(ImageError::PixelLimit { width, height });
    }
    let (long, short) = (width.max(height), width.min(height));
    let longest = match min_edge {
        Some(edge) if edge > 0 && edge < short => {
            let long = u64::from(long) * u64::from(edge);
            u32::try_from(long.div_ceil(u64::from(short))).unwrap_or(u32::MAX)
        }
        _ => long,
    };
    let longest_num = CFNumber::new_i64(i64::from(longest));
    let (yes, no) = (CFBoolean::new(true), CFBoolean::new(false));
    // SAFETY: framework constants with matching documented types.
    let keys = unsafe {
        [
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceShouldCache,
            kCGImageSourceThumbnailMaxPixelSize,
            decode_request,
        ]
    };
    let values: [&CFType; 5] = [yes, yes, no, &longest_num, decode_hdr];
    let options = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: each option matches the documented type for `CGImageSourceCreateThumbnailAtIndex`.
    let picture = unsafe { source.thumbnail_at_index(index, Some(options.as_opaque())) }
        .ok_or(ImageError::Invalid)?;
    let (shown_w, shown_h) = size(&picture);
    if shown_w == 0 || shown_h == 0 {
        return Err(ImageError::Invalid);
    }
    let is_turned = (shown_w > shown_h) != (width > height) && shown_w != shown_h;
    let source_size = if is_turned {
        (height, width)
    } else {
        (width, height)
    };
    let mut rgba_f32 =
        draw_extended_linear_f32(&picture, shown_w, shown_h).ok_or(ImageError::Invalid)?;
    if CGImage::alpha_info(Some(&picture)) != CGImageAlphaInfo::NoneSkipLast {
        for px in rgba_f32.as_chunks_mut::<4>().0 {
            let a = px[3];
            if a > 0.0 && a != 1.0 && a.is_finite() {
                px[0] /= a;
                px[1] /= a;
                px[2] /= a;
            }
            px[3] = 1.0;
        }
    }
    Ok(HdrImage {
        width: shown_w,
        height: shown_h,
        source_size,
        rgba_f32,
    })
}

/// A constant of Image I/O that came with macOS 14. An app that links to it does not even start
/// on macOS 13, so it is looked up by name.
fn newer_constant(name: &std::ffi::CStr) -> Option<&'static CFString> {
    // SAFETY: the name ends with a zero, and the framework is loaded because this module uses it.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    // SAFETY: the symbol is a variable of the framework that holds a string and never changes.
    unsafe { symbol.cast::<*const CFString>().as_ref()?.as_ref() }
}

fn draw_extended_linear_f32(image: &CGImage, width: u32, height: u32) -> Option<Vec<f32>> {
    let (columns, rows) = (width as usize, height as usize);
    let sample_count = columns.checked_mul(rows)?.checked_mul(4)?;
    let bytes_per_row = columns.checked_mul(16)?;
    let mut pixels = vec![0.0_f32; sample_count];
    // SAFETY: framework constant.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceExtendedLinearSRGB }))?;
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0
        | CGImageComponentInfo::Float.0
        | CGImageByteOrderInfo::Order32Little.0;
    // SAFETY: `pixels` holds `bytes_per_row * rows` bytes and outlives `context`.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast::<c_void>(),
            columns,
            rows,
            32,
            bytes_per_row,
            Some(&space),
            bitmap_info,
        )
    }?;
    let all = CGRect {
        origin: CGPoint { x: 0., y: 0. },
        size: CGSize {
            width: f64::from(width),
            height: f64::from(height),
        },
    };
    CGContext::draw_image(Some(&context), all, Some(image));
    drop(context);
    Some(pixels)
}

fn stored_size(source: &CGImageSource, index: usize) -> Option<(u32, u32)> {
    // SAFETY: there are no options whose types could be wrong.
    let properties = unsafe { source.properties_at_index(index, None) }?;
    // SAFETY: the documentation promises strings as keys and property list types as values.
    let properties: CFRetained<CFDictionary<CFString, CFType>> =
        unsafe { CFRetained::cast_unchecked(properties) };
    let number = |key: &CFString| {
        let value = properties.get(key)?.downcast::<CFNumber>().ok()?;
        u32::try_from(value.as_i64()?).ok().filter(|&side| side > 0)
    };
    // SAFETY: both are constants of the framework.
    let (width, height) = unsafe { (kCGImagePropertyPixelWidth, kCGImagePropertyPixelHeight) };
    Some((number(width)?, number(height)?))
}

/// The picture turned the right way up, with the longer side of at most `longest` pixels.
fn upright(source: &CGImageSource, index: usize, longest: u32) -> Option<CFRetained<CGImage>> {
    let longest = CFNumber::new_i64(i64::from(longest));
    let (yes, no) = (CFBoolean::new(true), CFBoolean::new(false));
    // SAFETY: these are constants of the framework.
    let keys = unsafe {
        [
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceShouldCache,
            kCGImageSourceThumbnailMaxPixelSize,
        ]
    };
    let values: [&CFType; 4] = [yes, yes, no, &longest];
    let options = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: each option has the type that its documentation asks for.
    unsafe { source.thumbnail_at_index(index, Some(options.as_opaque())) }
}

fn size(image: &CGImage) -> (u32, u32) {
    let side = |side: usize| u32::try_from(side).unwrap_or(0);
    (
        side(CGImage::width(Some(image))),
        side(CGImage::height(Some(image))),
    )
}

/// Draws the picture into memory, which also converts its colors to sRGB.
fn draw(image: &CGImage, width: u32, height: u32) -> Option<Vec<u8>> {
    let (columns, rows) = (width as usize, height as usize);
    let mut pixels = vec![0u8; columns.checked_mul(rows)?.checked_mul(4)?];
    // SAFETY: a constant of the framework.
    let srgb = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    // SAFETY: the memory has room for all rows and outlives the context, which is dropped at
    // the end of this function.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast::<c_void>(),
            columns,
            rows,
            8,
            columns * 4,
            Some(&srgb),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    let all = CGRect {
        origin: CGPoint { x: 0., y: 0. },
        size: CGSize {
            width: f64::from(width),
            height: f64::from(height),
        },
    };
    CGContext::draw_image(Some(&context), all, Some(image));
    drop(context);
    Some(pixels)
}

fn divide_by_opacity(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for color in &mut pixel[..3] {
                *color = ((u32::from(*color) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    /// Lets the system's own tool make a HEIF file.
    fn heic(dir: &std::path::Path, width: u32, height: u32) -> Vec<u8> {
        let (bmp, heic) = (dir.join("a.bmp"), dir.join("a.heic"));
        let row = (width * 3).div_ceil(4) * 4;
        let mut bytes = b"BM".to_vec();
        for field in [54 + row * height, 0, 54, 40, width, height] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend([1, 0, 24, 0]);
        bytes.extend([0; 24]);
        // Blue at the bottom, red at the top. Bitmaps begin with the last row.
        for y in 0..height {
            let color: [u8; 3] = if y < height / 2 {
                [255, 0, 0]
            } else {
                [0, 0, 255]
            };
            let start = bytes.len();
            for _ in 0..width {
                bytes.extend(color);
            }
            bytes.resize(start + row as usize, 0);
        }
        std::io::Write::write_all(&mut std::fs::File::create(&bmp).unwrap(), &bytes).unwrap();
        let made = Command::new("/usr/bin/sips")
            .args(["-s", "format", "heic"])
            .args([&bmp, std::path::Path::new("--out"), &heic])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        std::fs::read(heic).unwrap()
    }

    #[test]
    fn heif_is_decoded_whole_and_small() {
        let dir = tempfile::tempdir().unwrap();
        let data = heic(dir.path(), 640, 480);
        let whole = decode(&data, 1 << 30, None).unwrap();
        assert_eq!((whole.width, whole.height), (640, 480));
        assert_eq!(whole.source_size, (640, 480));
        assert_eq!(whole.rgba8.len(), 640 * 480 * 4);
        let top = &whole.rgba8[..4];
        assert!(top[0] > 200 && top[2] < 60 && top[3] == 255, "{top:?}");
        let bottom = &whole.rgba8[whole.rgba8.len() - 4..];
        assert!(bottom[2] > 200 && bottom[0] < 60, "{bottom:?}");

        let small = decode(&data, 1 << 30, Some(120)).unwrap();
        assert_eq!((small.width, small.height), (160, 120));
        assert_eq!(small.source_size, (640, 480));
        assert_eq!(
            decode(&data, 1000, None),
            Err(ImageError::PixelLimit {
                width: 640,
                height: 480
            })
        );
        assert!(decode(b"no picture", 1 << 30, None).is_err());
    }

    #[test]
    fn opacity_is_taken_out_of_colors() {
        let mut pixels = [100, 50, 0, 128, 0, 0, 0, 0, 9, 8, 7, 255];
        divide_by_opacity(&mut pixels);
        assert_eq!(pixels, [199, 100, 0, 128, 0, 0, 0, 0, 9, 8, 7, 255]);
    }
}
