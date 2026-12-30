//! ICC / wide-gamut to sRGB color conversion via `moxcms` (ADR 0014).

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use albumen_model::ColorSpaceHint;
use moxcms::{ColorProfile, DataColorSpace, Layout, Transform8BitExecutor, TransformOptions};

/// Maximum embedded ICC profile size accepted before falling back (`16 MiB`).
pub const MAX_ICC_BYTES: usize = 16 * 1024 * 1024;
/// Maximum ICC profile byte size retained in the per-thread transform cache.
const MAX_CACHED_ICC_BYTES: usize = 128 * 1024;
/// Maximum number of embedded ICC transforms cached per thread.
const MAX_TRANSFORM_CACHE_ENTRIES: usize = 8;
/// Number of pixels transformed per working-buffer chunk (`16 KiB` RGBA scratch).
const CHUNK_PIXELS: usize = 4096;

/// Outcome of attempting to normalize an RGBA8 buffer to sRGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorConvertOutcome {
    /// Input was already sRGB or untagged; pixels were left untouched.
    Unchanged,
    /// Pixels were successfully transformed into sRGB.
    Converted,
    /// Embedded ICC profile was malformed, empty, or oversized; original pixels were kept.
    FallbackCorruptProfile,
    /// Embedded ICC profile uses a color space unsupported for RGBA8 input (e.g., CMYK, Lab).
    UnsupportedColorSpace,
}

#[derive(Clone)]
enum CachedTransform {
    Rgb(Arc<Transform8BitExecutor>),
    Gray(Arc<Transform8BitExecutor>),
    UnsupportedColorSpace,
    Corrupt,
}

struct IccCacheEntry {
    hash: u64,
    bytes: Vec<u8>,
    transform: CachedTransform,
}

#[derive(Default)]
struct ThreadColorCache {
    display_p3: Option<CachedTransform>,
    adobe_rgb: Option<CachedTransform>,
    icc_entries: Vec<IccCacheEntry>,
}

thread_local! {
    static COLOR_CACHE: RefCell<ThreadColorCache> = RefCell::new(ThreadColorCache::default());
}

fn srgb_profile() -> &'static ColorProfile {
    static SRGB: OnceLock<ColorProfile> = OnceLock::new();
    SRGB.get_or_init(ColorProfile::new_srgb)
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn compile_transform(src_profile: &ColorProfile) -> CachedTransform {
    compile_to(src_profile, srgb_profile())
}

fn compile_to(src_profile: &ColorProfile, dst_profile: &ColorProfile) -> CachedTransform {
    match src_profile.color_space {
        DataColorSpace::Rgb => match src_profile.create_transform_8bit(
            Layout::Rgba,
            dst_profile,
            Layout::Rgba,
            TransformOptions::default(),
        ) {
            Ok(t) => CachedTransform::Rgb(t),
            Err(_) => CachedTransform::Corrupt,
        },
        DataColorSpace::Gray => match src_profile.create_transform_8bit(
            Layout::GrayAlpha,
            dst_profile,
            Layout::Rgba,
            TransformOptions::default(),
        ) {
            Ok(t) => CachedTransform::Gray(t),
            Err(_) => CachedTransform::Corrupt,
        },
        _ => CachedTransform::UnsupportedColorSpace,
    }
}

fn lookup_or_compile_icc(bytes: &[u8]) -> CachedTransform {
    if bytes.is_empty() || bytes.len() > MAX_ICC_BYTES {
        return CachedTransform::Corrupt;
    }

    if bytes.len() > MAX_CACHED_ICC_BYTES {
        return match ColorProfile::new_from_slice(bytes) {
            Ok(profile) => compile_transform(&profile),
            Err(_) => CachedTransform::Corrupt,
        };
    }

    let hash = hash_bytes(bytes);
    COLOR_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache
            .icc_entries
            .iter()
            .position(|entry| entry.hash == hash && entry.bytes.as_slice() == bytes)
        {
            let entry = cache.icc_entries.remove(pos);
            let result = entry.transform.clone();
            cache.icc_entries.push(entry);
            return result;
        }

        let transform = match ColorProfile::new_from_slice(bytes) {
            Ok(profile) => compile_transform(&profile),
            Err(_) => CachedTransform::Corrupt,
        };
        if cache.icc_entries.len() >= MAX_TRANSFORM_CACHE_ENTRIES {
            cache.icc_entries.remove(0);
        }
        cache.icc_entries.push(IccCacheEntry {
            hash,
            bytes: bytes.to_vec(),
            transform: transform.clone(),
        });
        transform
    })
}

fn lookup_or_compile_hint(hint: ColorSpaceHint) -> Option<CachedTransform> {
    match hint {
        ColorSpaceHint::DisplayP3 => Some(COLOR_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            cache
                .display_p3
                .get_or_insert_with(|| compile_transform(&ColorProfile::new_display_p3()))
                .clone()
        })),
        ColorSpaceHint::AdobeRgb => Some(COLOR_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            cache
                .adobe_rgb
                .get_or_insert_with(|| compile_transform(&ColorProfile::new_adobe_rgb()))
                .clone()
        })),
        ColorSpaceHint::Srgb | ColorSpaceHint::Unknown | ColorSpaceHint::IccEmbedded => None,
    }
}

/// Converts an 8-bit `RGBA` pixel buffer in-place to sRGB using `moxcms`.
///
/// When `icc` is `Some`, the embedded ICC profile takes precedence over `hint`.
/// Embedded profiles exceeding [`MAX_ICC_BYTES`], empty profiles, or corrupt
/// profiles preserve `rgba` verbatim and return
/// [`ColorConvertOutcome::FallbackCorruptProfile`]. Profiles with unsupported
/// color spaces (e.g., CMYK or Lab) preserve `rgba` verbatim and return
/// [`ColorConvertOutcome::UnsupportedColorSpace`].
pub fn to_srgb_rgba(
    rgba: &mut [u8],
    icc: Option<&[u8]>,
    hint: ColorSpaceHint,
) -> ColorConvertOutcome {
    if rgba.is_empty() || !rgba.len().is_multiple_of(4) {
        return ColorConvertOutcome::Unchanged;
    }

    let cached = if let Some(bytes) = icc {
        lookup_or_compile_icc(bytes)
    } else if let Some(cached) = lookup_or_compile_hint(hint) {
        cached
    } else {
        return ColorConvertOutcome::Unchanged;
    };

    execute(rgba, cached)
}

fn execute(rgba: &mut [u8], cached: CachedTransform) -> ColorConvertOutcome {
    if rgba.is_empty() || !rgba.len().is_multiple_of(4) {
        return ColorConvertOutcome::Unchanged;
    }
    let total_pixels = rgba.len() / 4;
    let chunk_cap = total_pixels.min(CHUNK_PIXELS);

    match cached {
        CachedTransform::Rgb(transform) => {
            let mut dst = vec![0u8; chunk_cap * 4];
            for src_chunk in rgba.chunks_mut(CHUNK_PIXELS * 4) {
                let dst_slice = &mut dst[..src_chunk.len()];
                if transform.transform(src_chunk, dst_slice).is_err() {
                    return ColorConvertOutcome::FallbackCorruptProfile;
                }
                src_chunk.copy_from_slice(dst_slice);
            }
            ColorConvertOutcome::Converted
        }
        CachedTransform::Gray(transform) => {
            let mut gray_src = vec![0u8; chunk_cap * 2];
            let mut dst = vec![0u8; chunk_cap * 4];
            for src_chunk in rgba.chunks_mut(CHUNK_PIXELS * 4) {
                let px_count = src_chunk.len() / 4;
                let gray_slice = &mut gray_src[..px_count * 2];
                for (i, px) in src_chunk.as_chunks::<4>().0.iter().enumerate() {
                    // Exact identity when R == G == B: (256 * v + 128) >> 8 == v.
                    let luma = ((77u32 * u32::from(px[0])
                        + 150u32 * u32::from(px[1])
                        + 29u32 * u32::from(px[2])
                        + 128)
                        >> 8) as u8;
                    gray_slice[i * 2] = luma;
                    gray_slice[i * 2 + 1] = px[3];
                }
                let dst_slice = &mut dst[..src_chunk.len()];
                if transform.transform(gray_slice, dst_slice).is_err() {
                    return ColorConvertOutcome::FallbackCorruptProfile;
                }
                src_chunk.copy_from_slice(dst_slice);
            }
            ColorConvertOutcome::Converted
        }
        CachedTransform::UnsupportedColorSpace => ColorConvertOutcome::UnsupportedColorSpace,
        CachedTransform::Corrupt => ColorConvertOutcome::FallbackCorruptProfile,
    }
}

/// Only presentation uses this process-wide destination. Indexing, exported
/// images and duplicate comparison never depend on the attached monitor.
struct DisplayProfile {
    bytes: Vec<u8>,
    profile: ColorProfile,
    from_srgb: CachedTransform,
}
static DISPLAY: std::sync::RwLock<Option<Arc<DisplayProfile>>> = std::sync::RwLock::new(None);

pub fn valid_rgb(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= MAX_ICC_BYTES
        && ColorProfile::new_from_slice(bytes)
            .is_ok_and(|p| p.color_space == moxcms::DataColorSpace::Rgb)
}
pub fn set_display(bytes: Option<Vec<u8>>) -> bool {
    let next = bytes
        .filter(|b| b.len() <= MAX_ICC_BYTES)
        .and_then(|bytes| {
            let profile = ColorProfile::new_from_slice(&bytes).ok()?;
            if profile.color_space != DataColorSpace::Rgb {
                return None;
            }
            let from_srgb = compile_to(srgb_profile(), &profile);
            if !matches!(from_srgb, CachedTransform::Rgb(_)) {
                return None;
            }
            Some(Arc::new(DisplayProfile {
                bytes,
                profile,
                from_srgb,
            }))
        });
    let Ok(mut active) = DISPLAY.write() else {
        return false;
    };
    if active.as_ref().map(|p| &p.bytes) == next.as_ref().map(|p| &p.bytes) {
        return false;
    }
    *active = next;
    true
}

pub fn to_display(rgba: &mut [u8], icc: Option<&[u8]>, hint: ColorSpaceHint) {
    let active = DISPLAY.read().ok().and_then(|v| v.clone());
    convert_for_display(rgba, icc, hint, active.as_deref());
}

fn convert_for_display(
    rgba: &mut [u8],
    icc: Option<&[u8]>,
    hint: ColorSpaceHint,
    active: Option<&DisplayProfile>,
) {
    let Some(display) = active else {
        to_srgb_rgba(rgba, icc, hint);
        return;
    };
    let source = match icc {
        Some(bytes) if bytes == display.bytes => return,
        Some(bytes) if bytes.len() <= MAX_ICC_BYTES => ColorProfile::new_from_slice(bytes).ok(),
        None if hint == ColorSpaceHint::DisplayP3 => Some(ColorProfile::new_display_p3()),
        None if hint == ColorSpaceHint::AdobeRgb => Some(ColorProfile::new_adobe_rgb()),
        _ => None,
    };
    let compiled = source.as_ref().map(|s| compile_to(s, &display.profile));
    let transform = match compiled {
        Some(valid @ (CachedTransform::Rgb(_) | CachedTransform::Gray(_))) => valid,
        _ => display.from_srgb.clone(),
    };
    execute(rgba, transform);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_icc_and_p3_hint_target_the_monitor_directly() {
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let profile = ColorProfile::new_adobe_rgb();
        let display = DisplayProfile {
            bytes: profile.encode().unwrap(),
            from_srgb: compile_to(srgb_profile(), &profile),
            profile,
        };
        let sample = [200, 58, 44, 77];
        let mut embedded = sample;
        let mut hinted = sample;
        let mut managed = sample;
        convert_for_display(
            &mut embedded,
            Some(&p3),
            ColorSpaceHint::Unknown,
            Some(&display),
        );
        convert_for_display(&mut hinted, None, ColorSpaceHint::DisplayP3, Some(&display));
        convert_for_display(&mut managed, Some(&p3), ColorSpaceHint::Unknown, None);
        assert!(embedded.iter().zip(hinted).all(|(a, b)| a.abs_diff(b) <= 1));
        assert_ne!(embedded, managed);
        assert_ne!(embedded, sample);
        assert_eq!(embedded[3], 77);
        let mut identity = sample;
        convert_for_display(
            &mut identity,
            Some(&display.bytes),
            ColorSpaceHint::Unknown,
            Some(&display),
        );
        assert_eq!(identity, sample);
        let mut corrupt = sample;
        let mut srgb = sample;
        convert_for_display(
            &mut corrupt,
            Some(b"broken"),
            ColorSpaceHint::DisplayP3,
            Some(&display),
        );
        convert_for_display(&mut srgb, None, ColorSpaceHint::Srgb, Some(&display));
        assert_eq!(corrupt, srgb);
    }

    #[test]
    fn sdr_transform_preserves_alpha_and_wide_gamut_identity() {
        let p3 = ColorProfile::new_display_p3();
        let mut vivid = [240, 25, 30, 93];
        let original = vivid;
        let status = execute(&mut vivid, compile_to(&p3, &p3));
        assert_eq!(status, ColorConvertOutcome::Converted);
        assert_eq!(vivid[3], 93);
        assert!(vivid.iter().zip(original).all(|(a, b)| a.abs_diff(b) <= 1));
    }

    #[test]
    fn srgb_and_unknown_without_icc_are_unchanged() {
        let orig = [120u8, 60, 200, 180];
        let mut buf = orig;
        assert_eq!(
            to_srgb_rgba(&mut buf, None, ColorSpaceHint::Srgb),
            ColorConvertOutcome::Unchanged
        );
        assert_eq!(buf, orig);
        assert_eq!(
            to_srgb_rgba(&mut buf, None, ColorSpaceHint::Unknown),
            ColorConvertOutcome::Unchanged
        );
        assert_eq!(buf, orig);
    }

    #[test]
    fn display_p3_icc_converts_to_srgb_and_preserves_alpha() {
        let p3_icc = ColorProfile::new_display_p3()
            .encode()
            .expect("encode P3 ICC");
        // Pure saturated red-ish P3 pixel shifts in sRGB.
        let mut buf = [200u8, 40, 40, 173];
        let orig = buf;
        let outcome = to_srgb_rgba(&mut buf, Some(&p3_icc), ColorSpaceHint::IccEmbedded);
        assert_eq!(outcome, ColorConvertOutcome::Converted);
        assert_eq!(buf[3], 173, "alpha must be preserved");
        assert_ne!(&buf[0..3], &orig[0..3], "P3 gamut maps into sRGB");
    }

    #[test]
    fn srgb_icc_round_trip_stays_close_and_hints_convert_pixels_and_preserve_alpha() {
        let srgb_icc = ColorProfile::new_srgb().encode().expect("encode sRGB ICC");
        let orig = [64u8, 128, 192, 255];
        let mut buf = orig;
        assert_eq!(
            to_srgb_rgba(&mut buf, Some(&srgb_icc), ColorSpaceHint::IccEmbedded),
            ColorConvertOutcome::Converted
        );
        for i in 0..3 {
            assert!(buf[i].abs_diff(orig[i]) <= 2);
        }
        assert_eq!(buf[3], 255);

        let p3_orig = [200u8, 50, 50, 141];
        let mut p3_hint = p3_orig;
        assert_eq!(
            to_srgb_rgba(&mut p3_hint, None, ColorSpaceHint::DisplayP3),
            ColorConvertOutcome::Converted
        );
        assert_eq!(p3_hint[3], 141, "DisplayP3 hint must preserve alpha");
        assert_ne!(&p3_hint[0..3], &p3_orig[0..3], "DisplayP3 must shift RGB");

        let adobe_orig = [40u8, 200, 40, 99];
        let mut adobe_hint = adobe_orig;
        assert_eq!(
            to_srgb_rgba(&mut adobe_hint, None, ColorSpaceHint::AdobeRgb),
            ColorConvertOutcome::Converted
        );
        assert_eq!(adobe_hint[3], 99, "AdobeRgb hint must preserve alpha");
        assert_ne!(
            &adobe_hint[0..3],
            &adobe_orig[0..3],
            "AdobeRgb must shift RGB"
        );
    }

    #[test]
    fn grayscale_icc_converts_across_chunks_and_preserves_alpha() {
        let gray_icc = ColorProfile::new_gray_with_gamma(1.8)
            .encode()
            .expect("encode gray ICC");
        // Exercise multiple CHUNK_PIXELS chunks.
        let count = CHUNK_PIXELS + 17;
        let mut buf = Vec::with_capacity(count * 4);
        for i in 0..count {
            let alpha = (i % 256) as u8;
            buf.extend_from_slice(&[128, 128, 128, alpha]);
        }
        let outcome = to_srgb_rgba(&mut buf, Some(&gray_icc), ColorSpaceHint::IccEmbedded);
        assert_eq!(outcome, ColorConvertOutcome::Converted);

        // Verify both first chunk and trailing chunk pixels shifted from gamma 1.8 to sRGB.
        for idx in [0, 100, CHUNK_PIXELS, count - 1] {
            let px = &buf[idx * 4..idx * 4 + 4];
            assert_eq!(px[3], (idx % 256) as u8, "alpha preserved at pixel {idx}");
            assert_eq!(px[0], px[1], "neutral gray R==G");
            assert_eq!(px[1], px[2], "neutral gray G==B");
            assert_ne!(px[0], 128, "gamma 1.8 mid-gray should shift under sRGB");
        }
    }

    #[test]
    fn unsupported_color_space_icc_is_distinct_from_corrupt() {
        let lab_icc = ColorProfile::new_lab().encode().expect("encode Lab ICC");
        let orig = [111u8, 122, 133, 210];
        let mut buf = orig;
        assert_eq!(
            to_srgb_rgba(&mut buf, Some(&lab_icc), ColorSpaceHint::IccEmbedded),
            ColorConvertOutcome::UnsupportedColorSpace
        );
        assert_eq!(buf, orig);
    }

    #[test]
    fn corrupt_and_oversized_icc_fall_back_preserving_pixels() {
        let orig = [10u8, 20, 30, 40];
        let mut buf = orig;
        assert_eq!(
            to_srgb_rgba(
                &mut buf,
                Some(b"not-an-icc-profile"),
                ColorSpaceHint::DisplayP3
            ),
            ColorConvertOutcome::FallbackCorruptProfile
        );
        assert_eq!(buf, orig);

        assert_eq!(
            to_srgb_rgba(&mut buf, Some(&[]), ColorSpaceHint::Unknown),
            ColorConvertOutcome::FallbackCorruptProfile
        );
        assert_eq!(buf, orig);

        let oversized = vec![0u8; MAX_ICC_BYTES + 1];
        assert_eq!(
            to_srgb_rgba(&mut buf, Some(&oversized), ColorSpaceHint::DisplayP3),
            ColorConvertOutcome::FallbackCorruptProfile
        );
        assert_eq!(buf, orig);
    }
}
