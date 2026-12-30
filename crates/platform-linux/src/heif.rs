//! HEIF and AVIF decoding through the system's `libheif` (ADR 0008, ADR 0024).
//!
//! The library is opened on the first HEIF file, so Albumen starts and runs without
//! it. Nothing is linked or bundled: the distribution supplies the codecs and their
//! patent licences, as Windows does through WIC.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::OnceLock;

use libloading::Library;
use thiserror::Error;

const LIBRARY: &str = "libheif.so.1";
/// 1.12, as `0xMMmmpp00`. Rotation and ICC handling are only dependable from this
/// release on.
const MIN_VERSION: u32 = 0x010C_0000;
const MAX_ICC_BYTES: usize = 16 * 1024 * 1024;

// Values from `libheif/heif.h`. They are part of its stable C ABI.
const COLORSPACE_RGB: c_int = 1;
const CHROMA_INTERLEAVED_RGBA: c_int = 11;
const CHROMA_INTERLEAVED_RRGGBBAA_BE: c_int = 13;
const CHANNEL_INTERLEAVED: c_int = 10;
const ERROR_OK: c_int = 0;
const ERROR_UNSUPPORTED_FILETYPE: c_int = 3;
const ERROR_UNSUPPORTED_FEATURE: c_int = 4;
const ERROR_MEMORY: c_int = 6;
const ERROR_PLUGIN_LOADING: c_int = 11;
const SUBERROR_SECURITY_LIMIT: c_int = 1000;
const SUBERROR_UNSUPPORTED_CODEC: c_int = 3000;
/// `heif_color_primaries_SMPTE_EG_432_1`, better known as Display P3.
const PRIMARIES_DISPLAY_P3: c_int = 12;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HeifError {
    #[error("the system HEIF library is missing or too old")]
    LibraryMissing,
    #[error("libheif has no decoder for this file: {0}")]
    CodecMissing(String),
    #[error("image {width}x{height} exceeds the pixel limit")]
    PixelLimit { width: u32, height: u32 },
    #[error("invalid HEIF data: {0}")]
    Invalid(String),
}

/// Upright RGBA8 pixels. `libheif` has already applied rotation and mirroring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeifImage {
    pub width: u32,
    pub height: u32,
    /// Size of the primary image before thumbnail selection or resizing.
    pub source_size: (u32, u32),
    pub rgba8: Vec<u8>,
    pub icc_profile: Option<Vec<u8>>,
    /// Display P3 primaries declared without an ICC profile.
    pub is_display_p3: bool,
}

/// Whether HEIF files can be opened. The first call loads the library.
pub fn is_available() -> bool {
    api().is_some()
}

/// Decodes the primary image, refusing more than `max_pixels` before any pixel
/// buffer is allocated.
///
/// With `min_edge`, an embedded thumbnail at least that long on its shorter side is
/// decoded instead. Phones store one, and it takes a fraction of the time.
pub fn decode(data: &[u8], max_pixels: u64, min_edge: Option<u32>) -> Result<HeifImage, HeifError> {
    decode_with_resize(data, max_pixels, min_edge, |_, _| None)
}

type RgbaResizer =
    for<'a> fn((u32, u32), &dyn Fn(usize) -> &'a [u8]) -> Option<(u32, u32, Vec<u8>)>;

/// As [`decode`], but lets the caller shrink the image while its pixels are still
/// owned by libheif. The callback receives the decoded size and a row accessor.
/// Rows in `0..height` contain exactly `width * 4` bytes without padding.
/// Return the smaller width, height and packed RGBA8 pixels, or `None` to keep
/// the decoded size.
pub fn decode_with_resize(
    data: &[u8],
    max_pixels: u64,
    min_edge: Option<u32>,
    resize: RgbaResizer,
) -> Result<HeifImage, HeifError> {
    match decode_inner(data, max_pixels, min_edge, resize, false)? {
        HeifPixels::Standard(image) => Ok(image),
        HeifPixels::Hdr { .. } => Err(HeifError::Invalid("unexpected HDR output".to_owned())),
    }
}

#[derive(Debug)]
pub enum HeifPixels {
    Standard(HeifImage),
    /// Full-range RGB after libheif's matrix conversion. Each channel
    /// occupies a big-endian word, with `bits` significant low bits.
    Hdr {
        width: u32,
        height: u32,
        bits: u8,
        primaries: u8,
        transfer: u8,
        rgba: Vec<u8>,
    },
}

/// Preserve PQ and HLG samples for the decoder's shared tone mapper.
pub fn decode_samples(
    data: &[u8],
    max_pixels: u64,
    min_edge: Option<u32>,
    resize: RgbaResizer,
) -> Result<HeifPixels, HeifError> {
    decode_inner(data, max_pixels, min_edge, resize, true)
}

fn decode_inner(
    data: &[u8],
    max_pixels: u64,
    min_edge: Option<u32>,
    resize: RgbaResizer,
    preserve_hdr: bool,
) -> Result<HeifPixels, HeifError> {
    let api = api().ok_or(HeifError::LibraryMissing)?;
    let context = Context::new(api)?;
    // SAFETY: `context` is live, `data` outlives it, and null selects default options.
    check(unsafe {
        (api.read_memory)(
            context.ptr.as_ptr(),
            data.as_ptr().cast(),
            data.len(),
            null(),
        )
    })?;
    let handle = Handle::primary(&context)?;
    let source_size = handle.size()?;
    let (width, height) = source_size;
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(HeifError::PixelLimit { width, height });
    }
    let coding = handle.coding();
    if preserve_hdr && let Some((primaries, transfer @ (16 | 18))) = coding {
        // A phone's embedded thumbnail may already be SDR. Never apply the
        // primary image's transfer function to that different rendition.
        let image = Image::decode(&handle, CHROMA_INTERLEAVED_RRGGBBAA_BE)?;
        // SAFETY: the image is live and the interleaved plane belongs to it.
        let bits = unsafe { (api.image_bits)(image.ptr.as_ptr(), CHANNEL_INTERLEAVED) };
        if !(8..=16).contains(&bits) {
            return Err(HeifError::Invalid("invalid HDR precision".to_owned()));
        }
        let (width, height, rgba) = image.pixels(max_pixels, None, None)?;
        return Ok(HeifPixels::Hdr {
            width,
            height,
            rgba,
            bits: bits as u8,
            primaries,
            transfer,
        });
    }
    let icc_profile = handle.icc_profile();
    let is_display_p3 = icc_profile.is_none()
        && coding.is_some_and(|(p, _)| c_int::from(p) == PRIMARIES_DISPLAY_P3);
    let small = min_edge
        .and_then(|edge| handle.thumbnail(source_size, edge))
        .and_then(|(expected, thumbnail)| {
            Image::decode(&thumbnail, CHROMA_INTERLEAVED_RGBA)
                .ok()?
                .pixels(max_pixels, Some(expected), Some(resize))
                .ok()
        });
    let (width, height, rgba8) = match small {
        Some(pixels) => pixels,
        None => Image::decode(&handle, CHROMA_INTERLEAVED_RGBA)?.pixels(
            max_pixels,
            None,
            Some(resize),
        )?,
    };
    Ok(HeifPixels::Standard(HeifImage {
        width,
        height,
        source_size,
        rgba8,
        icc_profile,
        is_display_p3,
    }))
}

fn suitable_thumbnail((w, h): (u32, u32), (full_w, full_h): (u32, u32), min_edge: u32) -> bool {
    // A matching aspect ratio alone would let an oversized embedded image bypass
    // the primary image's pre-decode pixel budget.
    if w > full_w || h > full_h || w.min(h) < min_edge {
        return false;
    }
    let ratio = f64::from(full_w) / f64::from(full_h);
    (f64::from(w) / f64::from(h) / ratio - 1.0).abs() < 0.03
}

fn positive(width: c_int, height: c_int) -> Result<(u32, u32), HeifError> {
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(w), Ok(h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => Err(HeifError::Invalid("image has no pixels".to_owned())),
    }
}

#[repr(C)]
struct RawError {
    code: c_int,
    subcode: c_int,
    message: *const c_char,
}

/// First fields of `heif_color_profile_nclx`, which only grows at the end.
#[repr(C)]
struct NclxHead {
    version: u8,
    primaries: c_int,
    transfer: c_int,
}

fn check(error: RawError) -> Result<(), HeifError> {
    if error.code == ERROR_OK {
        return Ok(());
    }
    let message = if error.message.is_null() {
        String::new()
    } else {
        // SAFETY: libheif returns a NUL-terminated string that is static or owned by
        // the context, which is still alive while its error is being checked.
        unsafe { CStr::from_ptr(error.message) }
            .to_string_lossy()
            .into_owned()
    };
    Err(match (error.code, error.subcode) {
        (_, SUBERROR_UNSUPPORTED_CODEC) | (ERROR_PLUGIN_LOADING, _) => {
            HeifError::CodecMissing(message)
        }
        (ERROR_MEMORY, SUBERROR_SECURITY_LIMIT) => HeifError::PixelLimit {
            width: 0,
            height: 0,
        },
        (ERROR_UNSUPPORTED_FILETYPE | ERROR_UNSUPPORTED_FEATURE, _) => {
            HeifError::CodecMissing(message)
        }
        _ => HeifError::Invalid(message),
    })
}

type Free = unsafe extern "C" fn(*mut c_void);

/// Entry points resolved from the library, which stays loaded for the whole run.
struct Api {
    context_alloc: unsafe extern "C" fn() -> *mut c_void,
    context_free: Free,
    read_memory: unsafe extern "C" fn(*mut c_void, *const c_void, usize, *const c_void) -> RawError,
    primary_handle: unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> RawError,
    handle_release: Free,
    handle_width: unsafe extern "C" fn(*const c_void) -> c_int,
    handle_height: unsafe extern "C" fn(*const c_void) -> c_int,
    thumbnail_ids: unsafe extern "C" fn(*const c_void, *mut u32, c_int) -> c_int,
    thumbnail_handle: unsafe extern "C" fn(*const c_void, u32, *mut *mut c_void) -> RawError,
    icc_size: unsafe extern "C" fn(*const c_void) -> usize,
    icc_read: unsafe extern "C" fn(*const c_void, *mut c_void) -> RawError,
    nclx_get: unsafe extern "C" fn(*const c_void, *mut *mut NclxHead) -> RawError,
    nclx_free: unsafe extern "C" fn(*mut NclxHead),
    decode: unsafe extern "C" fn(
        *const c_void,
        *mut *mut c_void,
        c_int,
        c_int,
        *const c_void,
    ) -> RawError,
    image_release: Free,
    image_storage_bits: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
    image_bits: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
    image_width: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
    image_height: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
    image_plane: unsafe extern "C" fn(*const c_void, c_int, *mut c_int) -> *const u8,
    _library: Library,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref()
}

impl Api {
    fn load() -> Option<Self> {
        // SAFETY: loading runs the library's constructors. `libheif` is the system's
        // own copy, found on the default search path, and has no preconditions.
        let library = unsafe { Library::new(LIBRARY) }.ok()?;
        /// Copies a function pointer out of the library.
        macro_rules! symbol {
            ($name:literal) => {
                // SAFETY: the field type repeats the declaration in `heif.h`, and
                // `_library` keeps the code mapped for as long as the pointer exists.
                *unsafe { library.get($name) }.ok()?
            };
        }
        let version: unsafe extern "C" fn() -> u32 = symbol!(b"heif_get_version_number\0");
        // SAFETY: takes no arguments and only returns a constant.
        if unsafe { version() } < MIN_VERSION {
            return None;
        }
        // Loads codec plugins on distributions that package them separately. Older
        // releases have no such function and need no call.
        // SAFETY: matches `heif.h`; null selects the default parameters.
        unsafe {
            if let Ok(init) =
                library.get::<unsafe extern "C" fn(*mut c_void) -> RawError>(b"heif_init\0")
            {
                check(init(null_mut())).ok()?;
            }
        }
        Some(Self {
            context_alloc: symbol!(b"heif_context_alloc\0"),
            context_free: symbol!(b"heif_context_free\0"),
            read_memory: symbol!(b"heif_context_read_from_memory_without_copy\0"),
            primary_handle: symbol!(b"heif_context_get_primary_image_handle\0"),
            handle_release: symbol!(b"heif_image_handle_release\0"),
            handle_width: symbol!(b"heif_image_handle_get_width\0"),
            handle_height: symbol!(b"heif_image_handle_get_height\0"),
            thumbnail_ids: symbol!(b"heif_image_handle_get_list_of_thumbnail_IDs\0"),
            thumbnail_handle: symbol!(b"heif_image_handle_get_thumbnail\0"),
            icc_size: symbol!(b"heif_image_handle_get_raw_color_profile_size\0"),
            icc_read: symbol!(b"heif_image_handle_get_raw_color_profile\0"),
            nclx_get: symbol!(b"heif_image_handle_get_nclx_color_profile\0"),
            nclx_free: symbol!(b"heif_nclx_color_profile_free\0"),
            decode: symbol!(b"heif_decode_image\0"),
            image_release: symbol!(b"heif_image_release\0"),
            image_storage_bits: symbol!(b"heif_image_get_bits_per_pixel\0"),
            image_bits: symbol!(b"heif_image_get_bits_per_pixel_range\0"),
            image_width: symbol!(b"heif_image_get_width\0"),
            image_height: symbol!(b"heif_image_get_height\0"),
            image_plane: symbol!(b"heif_image_get_plane_readonly\0"),
            _library: library,
        })
    }
}

struct Context {
    api: &'static Api,
    ptr: NonNull<c_void>,
}

impl Context {
    fn new(api: &'static Api) -> Result<Self, HeifError> {
        // SAFETY: has no preconditions. Null means allocation failed.
        NonNull::new(unsafe { (api.context_alloc)() })
            .map(|ptr| Self { api, ptr })
            .ok_or_else(|| HeifError::Invalid("out of memory".to_owned()))
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: allocated by `context_alloc` and freed exactly once, here.
        unsafe { (self.api.context_free)(self.ptr.as_ptr()) }
    }
}

/// The primary image before decoding. Borrows the context it was read from.
struct Handle<'a> {
    context: &'a Context,
    ptr: NonNull<c_void>,
}

impl<'a> Handle<'a> {
    fn primary(context: &'a Context) -> Result<Self, HeifError> {
        let mut raw = null_mut();
        // SAFETY: `context` is live and `raw` is a valid place for the result.
        check(unsafe { (context.api.primary_handle)(context.ptr.as_ptr(), &raw mut raw) })?;
        let ptr =
            NonNull::new(raw).ok_or_else(|| HeifError::Invalid("no primary image".to_owned()))?;
        Ok(Self { context, ptr })
    }

    fn size(&self) -> Result<(u32, u32), HeifError> {
        let api = self.context.api;
        // SAFETY: `self` is live.
        let (width, height) = unsafe {
            (
                (api.handle_width)(self.ptr.as_ptr()),
                (api.handle_height)(self.ptr.as_ptr()),
            )
        };
        positive(width, height)
    }

    /// Smallest embedded thumbnail whose shorter side has at least `min_edge` pixels and
    /// that has the same proportions as the photo.
    fn thumbnail(
        &self,
        source_size: (u32, u32),
        min_edge: u32,
    ) -> Option<((u32, u32), Handle<'a>)> {
        let api = self.context.api;
        let mut ids = [0; 8];
        // SAFETY: `self` is live and `ids` has room for the number of entries given.
        let count =
            unsafe { (api.thumbnail_ids)(self.ptr.as_ptr(), ids.as_mut_ptr(), ids.len() as c_int) };
        let count = usize::try_from(count).ok()?.min(ids.len());
        ids[..count]
            .iter()
            .filter_map(|&id| {
                let mut raw = null_mut();
                // SAFETY: `self` is live, `id` came from it, and `raw` is a valid place.
                check(unsafe { (api.thumbnail_handle)(self.ptr.as_ptr(), id, &raw mut raw) })
                    .ok()?;
                let handle = Handle {
                    context: self.context,
                    ptr: NonNull::new(raw)?,
                };
                let size = handle.size().ok()?;
                suitable_thumbnail(size, source_size, min_edge).then_some((size, handle))
            })
            .min_by_key(|((width, _), _)| *width)
    }

    fn icc_profile(&self) -> Option<Vec<u8>> {
        let api = self.context.api;
        // SAFETY: `self` is live.
        let size = unsafe { (api.icc_size)(self.ptr.as_ptr()) };
        if size == 0 || size > MAX_ICC_BYTES {
            return None;
        }
        let mut icc = vec![0; size];
        // SAFETY: `icc` has exactly the number of bytes libheif said it will write.
        check(unsafe { (api.icc_read)(self.ptr.as_ptr(), icc.as_mut_ptr().cast()) }).ok()?;
        Some(icc)
    }

    fn coding(&self) -> Option<(u8, u8)> {
        let api = self.context.api;
        let mut raw = null_mut();
        // SAFETY: `self` is live and `raw` is a valid place for the result.
        let result = check(unsafe { (api.nclx_get)(self.ptr.as_ptr(), &raw mut raw) });
        if result.is_err() || raw.is_null() {
            return None;
        }
        // SAFETY: libheif returned an allocated profile, freed exactly once below.
        unsafe {
            let head = &*raw;
            let codes = (head.version >= 1).then_some((head.primaries, head.transfer));
            (api.nclx_free)(raw);
            let (p, t) = codes?;
            Some((u8::try_from(p).ok()?, u8::try_from(t).ok()?))
        }
    }
}

impl Drop for Handle<'_> {
    fn drop(&mut self) {
        // SAFETY: returned by `primary_handle` and released exactly once, here.
        unsafe { (self.context.api.handle_release)(self.ptr.as_ptr()) }
    }
}

struct Image {
    api: &'static Api,
    ptr: NonNull<c_void>,
}

impl Image {
    fn decode(handle: &Handle<'_>, chroma: c_int) -> Result<Self, HeifError> {
        let api = handle.context.api;
        let mut raw = null_mut();
        // SAFETY: `handle` is live, `raw` is a valid place, and null options are allowed.
        check(unsafe {
            (api.decode)(
                handle.ptr.as_ptr(),
                &raw mut raw,
                COLORSPACE_RGB,
                chroma,
                null(),
            )
        })?;
        NonNull::new(raw)
            .map(|ptr| Self { api, ptr })
            .ok_or_else(|| HeifError::Invalid("decoder returned no image".to_owned()))
    }

    fn pixels(
        &self,
        max_pixels: u64,
        thumbnail_size: Option<(u32, u32)>,
        resize: Option<RgbaResizer>,
    ) -> Result<(u32, u32, Vec<u8>), HeifError> {
        let api = self.api;
        let mut stride = 0;
        // SAFETY: `self` is live and `stride` is a valid place for the result.
        let (width, height, plane, storage) = unsafe {
            (
                (api.image_width)(self.ptr.as_ptr(), CHANNEL_INTERLEAVED),
                (api.image_height)(self.ptr.as_ptr(), CHANNEL_INTERLEAVED),
                (api.image_plane)(self.ptr.as_ptr(), CHANNEL_INTERLEAVED, &raw mut stride),
                (api.image_storage_bits)(self.ptr.as_ptr(), CHANNEL_INTERLEAVED),
            )
        };
        let (width, height) = positive(width, height)?;
        // The decoded size comes from the bitstream and may differ from the header.
        if u64::from(width) * u64::from(height) > max_pixels {
            return Err(HeifError::PixelLimit { width, height });
        }
        // A smaller or cropped bitstream did not meet the selection criteria.
        // Fall back to the primary image before invoking the resizer.
        if thumbnail_size.is_some_and(|size| size != (width, height)) {
            return Err(HeifError::Invalid("thumbnail size mismatch".to_owned()));
        }
        let pixel_bytes = match (storage, resize.is_some()) {
            (32, true) => 4,
            (64, false) => 8,
            _ => return Err(HeifError::Invalid("unexpected channel depth".to_owned())),
        };
        let row = (width as usize)
            .checked_mul(pixel_bytes)
            .ok_or(HeifError::PixelLimit { width, height })?;
        let stride = usize::try_from(stride).unwrap_or(0);
        if plane.is_null() || stride < row || height as usize > isize::MAX as usize / stride {
            return Err(HeifError::Invalid("unexpected pixel layout".to_owned()));
        }
        let read_row = |y: usize| {
            assert!(y < height as usize);
            // SAFETY: The live image owns the plane. The checks above bound both the
            // row index and its byte offset. Only initialized pixels, never padding,
            // are borrowed, and the callback cannot retain the borrow.
            unsafe { std::slice::from_raw_parts(plane.add(y * stride), row) }
        };
        if let Some(resize) = resize
            && let Some((w, h, pixels)) = resize((width, height), &read_row)
        {
            if w == 0
                || h == 0
                || w > width
                || h > height
                || pixels.len() != w as usize * h as usize * 4
            {
                return Err(HeifError::Invalid("invalid resized image".to_owned()));
            }
            return Ok((w, h, pixels));
        }
        let mut rgba = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            rgba.extend_from_slice(read_row(y));
        }
        Ok((width, height, rgba))
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: returned by `decode` and released exactly once, here.
        unsafe { (self.api.image_release)(self.ptr.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_thumbnail_must_fit_the_source_and_cover_the_requested_edge() {
        let source = (4000, 3000);
        assert!(!suitable_thumbnail((320, 240), source, 352));
        assert!(!suitable_thumbnail((468, 351), source, 352));
        assert!(suitable_thumbnail((470, 352), source, 352));
        assert!(suitable_thumbnail((512, 384), source, 352));
        assert!(!suitable_thumbnail((512, 512), source, 352));
        assert!(!suitable_thumbnail((8000, 6000), source, 352));
        assert!(!suitable_thumbnail((384, 512), source, 352));
        assert!(suitable_thumbnail((384, 512), (3000, 4000), 352));
    }

    #[test]
    fn rejects_data_that_is_not_heif() {
        let expected = |e: &HeifError| match e {
            HeifError::LibraryMissing => !is_available(),
            HeifError::Invalid(_) | HeifError::CodecMissing(_) => is_available(),
            HeifError::PixelLimit { .. } => false,
        };
        for data in [&b""[..], b"not an image", &[0; 64]] {
            let error = decode(data, 1_000_000, None).expect_err("must fail");
            assert!(expected(&error), "{error:?}");
        }
    }

    /// Set `ALBUMEN_HEIF_FIXTURE` to a 64x48 `.heic` or `.avif` whose left half is red.
    #[test]
    #[ignore = "needs libheif and a local fixture"]
    fn local_heif_fixture() {
        let path = std::env::var_os("ALBUMEN_HEIF_FIXTURE").expect("ALBUMEN_HEIF_FIXTURE");
        let data = std::fs::read(path).expect("fixture");
        let image = decode(&data, 1_000_000, None).expect("decode");
        assert_eq!((image.width, image.height), (64, 48));
        assert_eq!(image.rgba8.len(), 64 * 48 * 4);
        let pixel = &image.rgba8[(24 * 64 + 8) * 4..][..4];
        assert!(
            pixel[0] > 200 && pixel[2] < 60 && pixel[3] == 255,
            "{pixel:?}"
        );
        let sampled = decode_with_resize(&data, 1_000_000, None, |size, row| {
            assert_eq!(size, (64, 48));
            assert_eq!(row(47).len(), 64 * 4);
            Some((1, 1, row(24)[8 * 4..9 * 4].to_vec()))
        })
        .expect("sample borrowed pixels");
        assert_eq!(sampled.source_size, (64, 48));
        assert_eq!((sampled.width, sampled.height), (1, 1));
        assert_eq!(sampled.rgba8, pixel);
        assert!(matches!(
            decode_with_resize(&data, 1_000_000, None, |_, _| Some((1, 1, vec![]))),
            Err(HeifError::Invalid(_))
        ));
        assert!(matches!(
            decode_with_resize(&data, 100, Some(32), |_, _| panic!("over budget")),
            Err(HeifError::PixelLimit { .. })
        ));
        assert_eq!(
            decode(&data, 100, None),
            Err(HeifError::PixelLimit {
                width: 64,
                height: 48
            })
        );
    }
}
