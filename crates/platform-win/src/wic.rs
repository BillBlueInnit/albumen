//! Safe Windows Imaging Component (WIC) decoder and COM apartment guard
//! (ADR 0008, ADR 0022).

use std::marker::PhantomData;
use std::path::Path;

/// Decoded RGBA8 image returned by [`decode_file_wic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WicDecodedImage {
    /// Original (pre-scale) width of frame 0 in pixels.
    pub source_width: u32,
    /// Original (pre-scale) height of frame 0 in pixels.
    pub source_height: u32,
    /// Width of [`Self::rgba8`] in pixels.
    pub width: u32,
    /// Height of [`Self::rgba8`] in pixels.
    pub height: u32,
    /// Tightly packed 32-bit `RGBA` pixel bytes (`width * height * 4`).
    pub rgba8: Vec<u8>,
    /// EXIF orientation (`1..=8`) if present in frame or container metadata.
    pub orientation: Option<u8>,
    /// Embedded ICC color profile bytes, if present.
    pub icc_profile: Option<Vec<u8>>,
    /// EXIF color-space value from `WICColorContextExifColorSpace` (`1` = sRGB,
    /// `2` = Adobe RGB / uncalibrated), if reported by WIC.
    pub exif_color_space: Option<u32>,
}

/// Typed errors produced by COM initialization and WIC decoding.
#[derive(Debug)]
#[cfg_attr(windows, derive(thiserror::Error))]
pub enum WicError {
    /// OS codec component is missing (mapped from `WINCODEC_ERR_COMPONENTNOTFOUND`).
    #[cfg_attr(
        windows,
        error("WIC codec not installed for this format (HRESULT 0x{hresult:08X})")
    )]
    CodecMissing { hresult: u32 },
    /// Frame dimensions exceed the caller-supplied pixel budget before decoding.
    #[cfg_attr(
        windows,
        error("image dimensions {width}x{height} ({pixels} pixels) exceed limit {max_pixels}")
    )]
    PixelLimitExceeded {
        width: u32,
        height: u32,
        pixels: u64,
        max_pixels: u64,
    },
    /// Frame reported zero width or height.
    #[cfg_attr(windows, error("invalid image dimensions {width}x{height}"))]
    InvalidDimensions { width: u32, height: u32 },
    /// `CoInitializeEx` failed with an HRESULT other than `S_OK`, `S_FALSE`, or `RPC_E_CHANGED_MODE`.
    #[cfg_attr(windows, error("COM initialization failed (HRESULT 0x{hresult:08X})"))]
    ComInit { hresult: u32 },
    /// General WIC or COM failure (preserves the raw Win32/WIC `HRESULT`).
    #[cfg_attr(
        windows,
        error("WIC decode failed during {context} (HRESULT 0x{hresult:08X})")
    )]
    Wic { context: &'static str, hresult: u32 },
    /// Output RGBA buffer size overflowed `u32` or `usize`.
    #[cfg_attr(windows, error("decoded buffer size overflow for {width}x{height}"))]
    BufferOverflow { width: u32, height: u32 },
    /// Called on a non-Windows target.
    #[cfg_attr(windows, error("WIC decoding is only available on Windows"))]
    UnsupportedPlatform,
}

#[cfg(not(windows))]
impl std::fmt::Display for WicError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CodecMissing { hresult } => {
                write!(
                    f,
                    "WIC codec not installed for this format (HRESULT 0x{hresult:08X})"
                )
            }
            Self::PixelLimitExceeded {
                width,
                height,
                pixels,
                max_pixels,
            } => write!(
                f,
                "image dimensions {width}x{height} ({pixels} pixels) exceed limit {max_pixels}"
            ),
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid image dimensions {width}x{height}")
            }
            Self::ComInit { hresult } => {
                write!(f, "COM initialization failed (HRESULT 0x{hresult:08X})")
            }
            Self::Wic { context, hresult } => {
                write!(
                    f,
                    "WIC decode failed during {context} (HRESULT 0x{hresult:08X})"
                )
            }
            Self::BufferOverflow { width, height } => {
                write!(f, "decoded buffer size overflow for {width}x{height}")
            }
            Self::UnsupportedPlatform => f.write_str("WIC decoding is only available on Windows"),
        }
    }
}

#[cfg(not(windows))]
impl std::error::Error for WicError {}

/// RAII guard initializing the current thread in the COM MTA apartment.
///
/// If the thread is already initialized as STA (`RPC_E_CHANGED_MODE`), creation
/// still succeeds and `Drop` skips `CoUninitialize` because COM did not
/// increment the thread's initialization reference count.
///
/// This guard is `!Send` and `!Sync` to enforce thread affinity.
#[derive(Debug)]
pub struct ComGuard {
    needs_uninit: bool,
    changed_mode: bool,
    _not_send: PhantomData<*mut ()>,
}

impl ComGuard {
    /// Initializes COM with `COINIT_MULTITHREADED` on the current thread.
    #[cfg(windows)]
    pub fn new_mta() -> Result<Self, WicError> {
        use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

        // SAFETY: `pvreserved` is `None` as required by `CoInitializeEx`. The
        // returned HRESULT strictly governs whether `Drop` calls `CoUninitialize`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                needs_uninit: true,
                changed_mode: false,
                _not_send: PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                needs_uninit: false,
                changed_mode: true,
                _not_send: PhantomData,
            })
        } else {
            Err(WicError::ComInit {
                hresult: hr.0 as u32,
            })
        }
    }

    /// Non-Windows stub.
    #[cfg(not(windows))]
    pub fn new_mta() -> Result<Self, WicError> {
        Err(WicError::UnsupportedPlatform)
    }

    /// Returns `true` if `Drop` will call `CoUninitialize`.
    pub const fn needs_uninit(&self) -> bool {
        self.needs_uninit
    }

    /// Returns `true` if the thread was already initialized with a different COM
    /// apartment mode (`RPC_E_CHANGED_MODE`).
    pub const fn changed_mode(&self) -> bool {
        self.changed_mode
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.needs_uninit {
            // SAFETY: Paired 1:1 with a successful `S_OK` or `S_FALSE` return
            // from `CoInitializeEx` on this same thread (`ComGuard` is `!Send`).
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

/// Scales a size down until its shorter side has `short_edge` pixels. Smaller images, and
/// all without `short_edge`, keep their size.
pub fn compute_scaled_size(src_w: u32, src_h: u32, short_edge: Option<u32>) -> (u32, u32) {
    let short = src_w.min(src_h);
    let Some(edge) = short_edge.filter(|&edge| edge > 0 && edge < short) else {
        return (src_w, src_h);
    };
    let scaled = |side: u32| {
        let side = u64::from(side) * u64::from(edge) / u64::from(short);
        u32::try_from(side).unwrap_or(u32::MAX)
    };
    (scaled(src_w), scaled(src_h))
}

#[cfg(windows)]
struct ThreadWicState {
    // Field order matters: `factory` MUST drop before `_com` calls `CoUninitialize`.
    factory: windows::Win32::Graphics::Imaging::IWICImagingFactory,
    _com: ComGuard,
}

#[cfg(windows)]
thread_local! {
    static THREAD_WIC: std::cell::RefCell<Option<ThreadWicState>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
fn with_thread_factory<R>(
    f: impl FnOnce(&windows::Win32::Graphics::Imaging::IWICImagingFactory) -> Result<R, WicError>,
) -> Result<R, WicError> {
    use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

    THREAD_WIC.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            let com = ComGuard::new_mta()?;
            // SAFETY: COM is initialized on this thread via `com`, and
            // `CLSID_WICImagingFactory` is the documented in-proc WIC factory class.
            let factory: IWICImagingFactory =
                unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| map_wic_err("CoCreateInstance(IWICImagingFactory)", e))?;
            *guard = Some(ThreadWicState { factory, _com: com });
        }
        let state = guard.as_ref().ok_or(WicError::Wic {
            context: "thread_local(IWICImagingFactory)",
            hresult: 0x8000_4005, // E_FAIL
        })?;
        f(&state.factory)
    })
}

/// Decodes frame 0 of `path` via Windows Imaging Component into tightly packed
/// 32-bit `RGBA` pixels.
///
/// Opens `path` through [`crate::fs::open_local_readonly_no_recall`] first so
/// dehydrated cloud placeholders and symlink targets are rejected atomically
/// (closing scan-to-decode TOCTOU, SAFE-02). Checks `src_w * src_h <= max_pixels`
/// **before** scaling, format conversion, or pixel buffer allocation.
#[cfg(windows)]
pub fn decode_file_wic(
    path: &Path,
    short_edge: Option<u32>,
    max_pixels: u64,
) -> Result<WicDecodedImage, WicError> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppRGBA, IWICBitmapSource, WICBitmapDitherTypeNone,
        WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };
    use windows::core::Interface;

    let file = crate::fs::open_local_readonly_no_recall(path).map_err(|err| {
        let hresult = io_error_to_hresult(&err);
        WicError::Wic {
            context: "open_local_readonly_no_recall",
            hresult,
        }
    })?;
    let raw_handle = file.as_raw_handle() as usize;

    with_thread_factory(|factory| {
        // SAFETY: `file` remains open and alive throughout the decode on this
        // thread, and `factory` is a valid COM-initialized `IWICImagingFactory`.
        let decoder = unsafe {
            factory.CreateDecoderFromFileHandle(
                raw_handle,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )
        }
        .map_err(|e| map_wic_err("CreateDecoderFromFileHandle", e))?;

        // SAFETY: `decoder` is a valid initialized `IWICBitmapDecoder`.
        let frame = unsafe { decoder.GetFrame(0) }.map_err(|e| map_wic_err("GetFrame(0)", e))?;

        let mut src_w = 0u32;
        let mut src_h = 0u32;
        // SAFETY: `frame` is valid and `src_w`/`src_h` are valid writable out-params.
        unsafe { frame.GetSize(&mut src_w, &mut src_h) }.map_err(|e| map_wic_err("GetSize", e))?;

        if src_w == 0 || src_h == 0 {
            return Err(WicError::InvalidDimensions {
                width: src_w,
                height: src_h,
            });
        }

        let pixels = u64::from(src_w) * u64::from(src_h);
        if pixels > max_pixels {
            return Err(WicError::PixelLimitExceeded {
                width: src_w,
                height: src_h,
                pixels,
                max_pixels,
            });
        }

        let orientation = read_orientation(&frame, &decoder);
        let (icc_profile, exif_color_space) = read_color_metadata(factory, &frame);

        let (dst_w, dst_h) = compute_scaled_size(src_w, src_h, short_edge);

        let source: IWICBitmapSource = if (dst_w, dst_h) != (src_w, src_h) {
            // Try fast path (scaler on raw frame -> format converter). If the codec's
            // raw pixel format cannot be scaled directly, fall back to converter -> scaler.
            let frame_as_source: IWICBitmapSource = frame
                .cast()
                .map_err(|e| map_wic_err("cast(IWICBitmapFrameDecode -> IWICBitmapSource)", e))?;
            // SAFETY: `factory` is valid.
            let scaler = unsafe { factory.CreateBitmapScaler() }
                .map_err(|e| map_wic_err("CreateBitmapScaler", e))?;
            // SAFETY: `scaler` and `frame` are valid; `dst_w`/`dst_h` are non-zero.
            let direct_ok =
                unsafe { scaler.Initialize(&frame, dst_w, dst_h, WICBitmapInterpolationModeFant) }
                    .is_ok();
            if direct_ok {
                let scaled_src: IWICBitmapSource = scaler
                    .cast()
                    .map_err(|e| map_wic_err("cast(IWICBitmapScaler -> IWICBitmapSource)", e))?;
                // SAFETY: `factory` is valid.
                let converter = unsafe { factory.CreateFormatConverter() }
                    .map_err(|e| map_wic_err("CreateFormatConverter", e))?;
                // SAFETY: `converter` and `scaled_src` are valid; `GUID_WICPixelFormat32bppRGBA`
                // is a static constant.
                unsafe {
                    converter.Initialize(
                        &scaled_src,
                        &GUID_WICPixelFormat32bppRGBA,
                        WICBitmapDitherTypeNone,
                        None,
                        0.0,
                        WICBitmapPaletteTypeCustom,
                    )
                }
                .map_err(|e| map_wic_err("IWICFormatConverter::Initialize", e))?;
                converter
                    .cast()
                    .map_err(|e| map_wic_err("cast(IWICFormatConverter -> IWICBitmapSource)", e))?
            } else {
                // Fallback: convert to 32bppRGBA first, then scale.
                // SAFETY: `factory` is valid.
                let converter = unsafe { factory.CreateFormatConverter() }
                    .map_err(|e| map_wic_err("CreateFormatConverter(fallback)", e))?;
                // SAFETY: `converter` and `frame_as_source` are valid.
                unsafe {
                    converter.Initialize(
                        &frame_as_source,
                        &GUID_WICPixelFormat32bppRGBA,
                        WICBitmapDitherTypeNone,
                        None,
                        0.0,
                        WICBitmapPaletteTypeCustom,
                    )
                }
                .map_err(|e| map_wic_err("IWICFormatConverter::Initialize(fallback)", e))?;
                // SAFETY: `factory` is valid.
                let fallback_scaler = unsafe { factory.CreateBitmapScaler() }
                    .map_err(|e| map_wic_err("CreateBitmapScaler(fallback)", e))?;
                // SAFETY: `fallback_scaler` and `converter` are valid; `dst_w`/`dst_h` non-zero.
                unsafe {
                    fallback_scaler.Initialize(
                        &converter,
                        dst_w,
                        dst_h,
                        WICBitmapInterpolationModeFant,
                    )
                }
                .map_err(|e| map_wic_err("IWICBitmapScaler::Initialize(fallback)", e))?;
                fallback_scaler.cast().map_err(|e| {
                    map_wic_err("cast(IWICBitmapScaler -> IWICBitmapSource)(fallback)", e)
                })?
            }
        } else {
            // SAFETY: `factory` is valid.
            let converter = unsafe { factory.CreateFormatConverter() }
                .map_err(|e| map_wic_err("CreateFormatConverter", e))?;
            // SAFETY: `converter` and `frame` are valid; `GUID_WICPixelFormat32bppRGBA`
            // is a static constant; no palette is needed for 32bppRGBA.
            unsafe {
                converter.Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppRGBA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
            }
            .map_err(|e| map_wic_err("IWICFormatConverter::Initialize", e))?;
            converter
                .cast()
                .map_err(|e| map_wic_err("cast(IWICFormatConverter -> IWICBitmapSource)", e))?
        };

        let stride = dst_w.checked_mul(4).ok_or(WicError::BufferOverflow {
            width: dst_w,
            height: dst_h,
        })?;
        let buf_len_u64 = u64::from(stride) * u64::from(dst_h);
        // WIC `CopyPixels` takes `cbBufferSize` as `u32`; reject larger buffers
        // explicitly before calling into `windows-0.101.0` (which uses `try_into().unwrap()`).
        let buf_len_u32 = u32::try_from(buf_len_u64).map_err(|_| WicError::BufferOverflow {
            width: dst_w,
            height: dst_h,
        })?;
        let buf_len = usize::try_from(buf_len_u32).map_err(|_| WicError::BufferOverflow {
            width: dst_w,
            height: dst_h,
        })?;

        let mut rgba8 = vec![0u8; buf_len];
        // SAFETY: `source` is initialized to 32bppRGBA at `dst_w x dst_h`,
        // `null()` requests the full image rect, `stride == dst_w * 4`, and `rgba8`
        // holds exactly `stride * dst_h` bytes (fitting in `u32`).
        unsafe { source.CopyPixels(std::ptr::null(), stride, &mut rgba8) }
            .map_err(|e| map_wic_err("CopyPixels", e))?;

        Ok(WicDecodedImage {
            source_width: src_w,
            source_height: src_h,
            width: dst_w,
            height: dst_h,
            rgba8,
            orientation,
            icc_profile,
            exif_color_space,
        })
    })
}

/// High-precision decoded pixel payload returned by [`decode_hdr_wic`].
#[derive(Debug, Clone, PartialEq)]
pub enum WicHdrPixels {
    /// 8-bit straight RGBA (typically SDR base of a gain-map container).
    Rgba8(Vec<u8>),
    /// 16-bit unsigned normalized straight RGBA (preserving 10/12/16-bit PQ/HLG code values).
    Rgba16(Vec<u16>),
    /// 32-bit float straight RGBA (scRGB / extended linear or HDR float source).
    RgbaF32(Vec<f32>),
    /// 10-bit full range PQ in BT.2020, four values for each pixel. The codec converts to this,
    /// whatever the file has.
    Hdr10(Vec<u16>),
}

/// Red is in the lowest bits of `R10G10B10A2`.
pub fn unpack_rgb10a2(pixel: u32) -> [u16; 4] {
    let at = |shift: u32| ((pixel >> shift) & 0x3FF) as u16;
    [at(0), at(10), at(20), (pixel >> 30) as u16]
}

/// The codecs for HEIF and AVIF report 8 bits, for programs that know nothing else, and hand out
/// all of them only if asked for exactly this format. `None` if they cannot.
#[cfg(windows)]
fn copy_hdr10(
    frame: &windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode,
    (width, height): (u32, u32),
) -> Option<Vec<u16>> {
    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppR10G10B10A2HDR10, IWICBitmapSourceTransform,
        WICBitmapTransformRotate0,
    };
    use windows::core::Interface;

    let source: IWICBitmapSourceTransform = frame.cast().ok()?;
    let (mut w, mut h) = (width, height);
    let mut format = GUID_WICPixelFormat32bppR10G10B10A2HDR10;
    // SAFETY: `source` belongs to the live `frame` on this thread, and both calls only write to
    // these variables.
    unsafe {
        source.GetClosestSize(&mut w, &mut h).ok()?;
        source.GetClosestPixelFormat(&mut format).ok()?;
    }
    if (w, h) != (width, height) || format != GUID_WICPixelFormat32bppR10G10B10A2HDR10 {
        return None;
    }
    let stride = width.checked_mul(4)?;
    let size = u32::try_from(u64::from(stride) * u64::from(height)).ok()?;
    let mut raw = vec![0u8; size as usize];
    // SAFETY: the codec has confirmed size and format. `raw` holds `stride * height` bytes, which
    // is the whole picture at 4 bytes for each pixel.
    unsafe {
        source.CopyPixels(
            std::ptr::null(),
            width,
            height,
            &format,
            WICBitmapTransformRotate0,
            stride,
            &mut raw,
        )
    }
    .ok()?;
    let pixels = raw.as_chunks::<4>().0.iter();
    Some(
        pixels
            .flat_map(|&pixel| unpack_rgb10a2(u32::from_le_bytes(pixel)))
            .collect(),
    )
}

/// High-precision frame decoded from WIC without discarding bit depth.
#[derive(Debug, Clone, PartialEq)]
pub struct WicHdrFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: WicHdrPixels,
    pub orientation: Option<u8>,
    pub icc_profile: Option<Vec<u8>>,
}

/// Decodes frame 0 of `path` via WIC while preserving 10/12/16-bit integer or
/// floating-point samples when the source codec exposes a high-precision pixel format.
#[cfg(windows)]
pub fn decode_hdr_wic(path: &Path, max_pixels: u64) -> Result<WicHdrFrame, WicError> {
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppRGBA, GUID_WICPixelFormat32bppRGBA1010102,
        GUID_WICPixelFormat32bppRGBA1010102XR, GUID_WICPixelFormat48bppRGB,
        GUID_WICPixelFormat48bppRGBHalf, GUID_WICPixelFormat64bppPRGBAHalf,
        GUID_WICPixelFormat64bppRGBA, GUID_WICPixelFormat64bppRGBAHalf,
        GUID_WICPixelFormat128bppPRGBAFloat, GUID_WICPixelFormat128bppRGBAFloat,
        WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    };

    let file = crate::fs::open_local_readonly_no_recall(path).map_err(|err| {
        let hresult = io_error_to_hresult(&err);
        WicError::Wic {
            context: "open_local_readonly_no_recall",
            hresult,
        }
    })?;
    let raw_handle = file.as_raw_handle() as usize;

    with_thread_factory(|factory| {
        // SAFETY: `file` remains open throughout decode and `factory` is COM-initialized.
        let decoder = unsafe {
            factory.CreateDecoderFromFileHandle(
                raw_handle,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )
        }
        .map_err(|e| map_wic_err("CreateDecoderFromFileHandle", e))?;
        // SAFETY: `decoder` is a valid initialized decoder.
        let frame = unsafe { decoder.GetFrame(0) }.map_err(|e| map_wic_err("GetFrame(0)", e))?;
        let mut width = 0u32;
        let mut height = 0u32;
        // SAFETY: `frame` is valid and output dimensions are valid writable `u32`s.
        unsafe { frame.GetSize(&mut width, &mut height) }.map_err(|e| map_wic_err("GetSize", e))?;
        if width == 0 || height == 0 {
            return Err(WicError::InvalidDimensions { width, height });
        }
        let pixels_u64 = u64::from(width) * u64::from(height);
        if pixels_u64 > max_pixels {
            return Err(WicError::PixelLimitExceeded {
                width,
                height,
                pixels: pixels_u64,
                max_pixels,
            });
        }
        let orientation = read_orientation(&frame, &decoder);
        let (icc_profile, _) = read_color_metadata(factory, &frame);
        if let Some(pixels) = copy_hdr10(&frame, (width, height)) {
            return Ok(WicHdrFrame {
                width,
                height,
                pixels: WicHdrPixels::Hdr10(pixels),
                orientation,
                icc_profile,
            });
        }
        // SAFETY: `frame` is a valid initialized frame decode object.
        let fmt =
            unsafe { frame.GetPixelFormat() }.map_err(|e| map_wic_err("GetPixelFormat", e))?;

        // SAFETY: `factory` is valid.
        let converter = unsafe { factory.CreateFormatConverter() }
            .map_err(|e| map_wic_err("CreateFormatConverter", e))?;

        let is_float = fmt == GUID_WICPixelFormat64bppRGBAHalf
            || fmt == GUID_WICPixelFormat64bppPRGBAHalf
            || fmt == GUID_WICPixelFormat48bppRGBHalf
            || fmt == GUID_WICPixelFormat128bppRGBAFloat
            || fmt == GUID_WICPixelFormat128bppPRGBAFloat
            || fmt == GUID_WICPixelFormat32bppRGBA1010102XR;
        let is_wide_int = fmt == GUID_WICPixelFormat32bppRGBA1010102
            || fmt == GUID_WICPixelFormat48bppRGB
            || fmt == GUID_WICPixelFormat64bppRGBA;

        let pixels = if is_float {
            let stride = width
                .checked_mul(16)
                .ok_or(WicError::BufferOverflow { width, height })?;
            let total = u32::try_from(u64::from(stride) * u64::from(height))
                .map_err(|_| WicError::BufferOverflow { width, height })?;
            // SAFETY: `converter` and `frame` are valid; static target GUID constant.
            unsafe {
                converter.Initialize(
                    &frame,
                    &GUID_WICPixelFormat128bppRGBAFloat,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
            }
            .map_err(|e| map_wic_err("IWICFormatConverter::Initialize(128bppRGBAFloat)", e))?;
            let mut raw = vec![0u8; total as usize];
            // SAFETY: `raw` holds `stride * height` bytes matching 128bppRGBAFloat.
            unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut raw) }
                .map_err(|e| map_wic_err("CopyPixels(128bppRGBAFloat)", e))?;
            let floats = raw
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| f32::from_le_bytes(b))
                .collect();
            WicHdrPixels::RgbaF32(floats)
        } else if is_wide_int {
            let stride = width
                .checked_mul(8)
                .ok_or(WicError::BufferOverflow { width, height })?;
            let total = u32::try_from(u64::from(stride) * u64::from(height))
                .map_err(|_| WicError::BufferOverflow { width, height })?;
            // SAFETY: `converter` and `frame` are valid; static target GUID constant.
            unsafe {
                converter.Initialize(
                    &frame,
                    &GUID_WICPixelFormat64bppRGBA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
            }
            .map_err(|e| map_wic_err("IWICFormatConverter::Initialize(64bppRGBA)", e))?;
            let mut raw = vec![0u8; total as usize];
            // SAFETY: `raw` holds `stride * height` bytes matching 64bppRGBA.
            unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut raw) }
                .map_err(|e| map_wic_err("CopyPixels(64bppRGBA)", e))?;
            let words = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| u16::from_le_bytes(b))
                .collect();
            WicHdrPixels::Rgba16(words)
        } else {
            let stride = width
                .checked_mul(4)
                .ok_or(WicError::BufferOverflow { width, height })?;
            let total = u32::try_from(u64::from(stride) * u64::from(height))
                .map_err(|_| WicError::BufferOverflow { width, height })?;
            // SAFETY: `converter` and `frame` are valid; static target GUID constant.
            unsafe {
                converter.Initialize(
                    &frame,
                    &GUID_WICPixelFormat32bppRGBA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
            }
            .map_err(|e| map_wic_err("IWICFormatConverter::Initialize(32bppRGBA)", e))?;
            let mut raw = vec![0u8; total as usize];
            // SAFETY: `raw` holds `stride * height` bytes matching 32bppRGBA.
            unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut raw) }
                .map_err(|e| map_wic_err("CopyPixels(32bppRGBA)", e))?;
            WicHdrPixels::Rgba8(raw)
        };

        Ok(WicHdrFrame {
            width,
            height,
            pixels,
            orientation,
            icc_profile,
        })
    })
}

/// Non-Windows stub returning [`WicError::UnsupportedPlatform`].
#[cfg(not(windows))]
pub fn decode_hdr_wic(_path: &Path, _max_pixels: u64) -> Result<WicHdrFrame, WicError> {
    Err(WicError::UnsupportedPlatform)
}

/// Non-Windows stub returning [`WicError::UnsupportedPlatform`].
#[cfg(not(windows))]
pub fn decode_file_wic(
    _path: &Path,
    _short_edge: Option<u32>,
    _max_pixels: u64,
) -> Result<WicDecodedImage, WicError> {
    Err(WicError::UnsupportedPlatform)
}

#[cfg(windows)]
fn io_error_to_hresult(err: &std::io::Error) -> u32 {
    if let Some(code) = err.raw_os_error() {
        let code = code as u32;
        if code <= 0xFFFF {
            return 0x8007_0000 | code;
        }
        return code;
    }
    match err.kind() {
        std::io::ErrorKind::NotFound => 0x8007_0002, // ERROR_FILE_NOT_FOUND
        std::io::ErrorKind::PermissionDenied => 0x8007_0005, // ERROR_ACCESS_DENIED
        std::io::ErrorKind::Unsupported => 0x8007_0032, // ERROR_NOT_SUPPORTED
        std::io::ErrorKind::InvalidInput => 0x8007_0057, // ERROR_INVALID_PARAMETER
        _ => 0x8000_4005,                            // E_FAIL
    }
}

#[cfg(windows)]
fn map_wic_err(context: &'static str, err: windows::core::Error) -> WicError {
    use windows::Win32::Foundation::WINCODEC_ERR_COMPONENTNOTFOUND;

    let code = err.code();
    let hresult = code.0 as u32;
    if code == WINCODEC_ERR_COMPONENTNOTFOUND {
        WicError::CodecMissing { hresult }
    } else {
        WicError::Wic { context, hresult }
    }
}

#[cfg(windows)]
fn read_orientation(
    frame: &windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode,
    decoder: &windows::Win32::Graphics::Imaging::IWICBitmapDecoder,
) -> Option<u8> {
    // SAFETY: `frame` and `decoder` are valid WIC COM objects on this thread.
    if let Ok(reader) = unsafe { frame.GetMetadataQueryReader() }
        && let Some(orient) = query_orientation_reader(&reader)
    {
        return Some(orient);
    }
    // SAFETY: `decoder` is a valid WIC COM object on this thread.
    if let Ok(reader) = unsafe { decoder.GetMetadataQueryReader() } {
        return query_orientation_reader(&reader);
    }
    None
}

#[cfg(windows)]
fn query_orientation_reader(
    reader: &windows::Win32::Graphics::Imaging::IWICMetadataQueryReader,
) -> Option<u8> {
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PropVariantClear, PropVariantToUInt16,
    };
    use windows::core::{PCWSTR, w};

    struct PropVariantGuard(PROPVARIANT);

    impl Drop for PropVariantGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an initialized `PROPVARIANT` (either zeroed
            // `VT_EMPTY` or populated by `GetMetadataByName`).
            let _ = unsafe { PropVariantClear(&mut self.0) };
        }
    }

    const QUERIES: [PCWSTR; 3] = [
        w!("/app1/ifd/{ushort=274}"),
        w!("System.Photo.Orientation"),
        w!("/ifd/{ushort=274}"),
    ];

    for query in QUERIES {
        let mut pv = PropVariantGuard(PROPVARIANT::default());
        // SAFETY: `reader` is valid, `query` is a static null-terminated UTF-16
        // literal, and `pv.0` is initialized and cleared by `PropVariantGuard`.
        if unsafe { reader.GetMetadataByName(query, &mut pv.0) }.is_ok() {
            // SAFETY: `pv.0` is a valid initialized `PROPVARIANT`.
            if let Ok(val) = unsafe { PropVariantToUInt16(&pv.0) }
                && (1..=8).contains(&val)
            {
                return Some(val as u8);
            }
        }
    }
    None
}

#[cfg(windows)]
fn read_color_metadata(
    factory: &windows::Win32::Graphics::Imaging::IWICImagingFactory,
    frame: &windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode,
) -> (Option<Vec<u8>>, Option<u32>) {
    use windows::Win32::Foundation::WINCODEC_ERR_INSUFFICIENTBUFFER;
    use windows::Win32::Graphics::Imaging::{
        IWICColorContext, WICColorContextExifColorSpace, WICColorContextProfile,
    };

    const MAX_COLOR_CONTEXTS: u32 = 64;
    const MAX_ICC_BYTES: u32 = 16 * 1024 * 1024;

    let mut count = 0u32;
    // SAFETY: `frame` is valid; passing an empty slice queries the required count.
    if unsafe { frame.GetColorContexts(&mut [], &mut count) }.is_err() || count == 0 {
        return (None, None);
    }
    let capped = count.min(MAX_COLOR_CONTEXTS);

    let mut contexts: Vec<Option<IWICColorContext>> = Vec::with_capacity(capped as usize);
    for _ in 0..capped {
        // SAFETY: `factory` is valid.
        let Ok(ctx) = (unsafe { factory.CreateColorContext() }) else {
            break;
        };
        contexts.push(Some(ctx));
    }
    if contexts.is_empty() {
        return (None, None);
    }

    let mut actual_count = 0u32;
    // SAFETY: Every slot in `contexts` holds an initialized `IWICColorContext`,
    // and `actual_count` is a valid writable `u32`.
    let res = unsafe { frame.GetColorContexts(&mut contexts, &mut actual_count) };
    if let Err(err) = res {
        if err.code() == WINCODEC_ERR_INSUFFICIENTBUFFER {
            // `count` exceeded `MAX_COLOR_CONTEXTS`; skip cleanly without failing decode.
            return (None, None);
        }
        return (None, None);
    }

    let mut icc_profile = None;
    let mut exif_color_space = None;

    for ctx in contexts.into_iter().take(actual_count as usize).flatten() {
        // SAFETY: `ctx` is an initialized `IWICColorContext`.
        match unsafe { ctx.GetType() }.ok() {
            Some(kind) if kind == WICColorContextProfile && icc_profile.is_none() => {
                let mut byte_len = 0u32;
                // SAFETY: Empty slice queries the required ICC byte buffer size.
                if unsafe { ctx.GetProfileBytes(&mut [], &mut byte_len) }.is_err()
                    || byte_len == 0
                    || byte_len > MAX_ICC_BYTES
                {
                    continue;
                }
                let mut buf = vec![0u8; byte_len as usize];
                let mut actual_len = 0u32;
                // SAFETY: `buf` holds `byte_len` writable bytes (<= `MAX_ICC_BYTES`).
                if unsafe { ctx.GetProfileBytes(&mut buf, &mut actual_len) }.is_ok()
                    && actual_len > 0
                {
                    buf.truncate((actual_len as usize).min(buf.len()));
                    icc_profile = Some(buf);
                }
            }
            Some(kind) if kind == WICColorContextExifColorSpace && exif_color_space.is_none() => {
                // SAFETY: `ctx` is an initialized `IWICColorContext`.
                if let Ok(cs) = unsafe { ctx.GetExifColorSpace() } {
                    exif_color_space = Some(cs);
                }
            }
            _ => {}
        }
    }
    (icc_profile, exif_color_space)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_bits_of_each_color_are_unpacked_in_order() {
        let pixel = 1 | 2 << 10 | 1023 << 20 | 3 << 30;
        assert_eq!(unpack_rgb10a2(pixel), [1, 2, 1023, 3]);
    }

    #[test]
    fn compute_scaled_size_preserves_aspect_and_bounds() {
        assert_eq!(compute_scaled_size(100, 50, None), (100, 50));
        assert_eq!(compute_scaled_size(100, 50, Some(0)), (100, 50));
        assert_eq!(compute_scaled_size(100, 50, Some(200)), (100, 50));
        assert_eq!(compute_scaled_size(4000, 2000, Some(320)), (640, 320));
        assert_eq!(compute_scaled_size(2000, 4000, Some(320)), (320, 640));
        assert_eq!(compute_scaled_size(4000, 1, Some(320)), (4000, 1));
        assert_eq!(compute_scaled_size(1, 4000, Some(320)), (1, 4000));
    }

    #[cfg(windows)]
    mod win_tests {
        use std::fs::{self, File};
        use std::io::Write;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;

        static COUNTER: AtomicU64 = AtomicU64::new(0);

        struct TempFile(PathBuf);

        impl TempFile {
            fn write_bytes(name: &str, bytes: &[u8]) -> Self {
                let id = COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "albumen-platform-win-wic-{}-{id}-{name}",
                    std::process::id()
                ));
                let mut f = File::create(&path).expect("create temp file");
                f.write_all(bytes).expect("write temp bytes");
                f.sync_all().expect("sync temp file");
                Self(path)
            }
        }

        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }

        /// Builds a valid uncompressed 24-bit top-down BMP of solid `(r, g, b)`.
        fn make_bmp(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
            let row_stride = (width * 3).div_ceil(4) * 4;
            let pixel_bytes = row_stride * height;
            let file_size = 54 + pixel_bytes;
            let mut out = Vec::with_capacity(file_size as usize);
            out.extend_from_slice(b"BM");
            out.extend_from_slice(&file_size.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&54u32.to_le_bytes());
            out.extend_from_slice(&40u32.to_le_bytes());
            out.extend_from_slice(&(width as i32).to_le_bytes());
            out.extend_from_slice(&(-(height as i32)).to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&24u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&pixel_bytes.to_le_bytes());
            out.extend_from_slice(&2835u32.to_le_bytes());
            out.extend_from_slice(&2835u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            for _ in 0..height {
                for _ in 0..width {
                    out.extend_from_slice(&[b, g, r]);
                }
                let pad = row_stride - width * 3;
                out.extend(std::iter::repeat_n(0, pad as usize));
            }
            out
        }

        #[test]
        fn com_guard_reentry_and_drop_are_safe() {
            let handle = std::thread::spawn(|| {
                let outer = ComGuard::new_mta().expect("outer MTA init");
                assert!(outer.needs_uninit());
                assert!(!outer.changed_mode());

                // Nested MTA init returns S_FALSE and also uninitializes cleanly.
                let inner = ComGuard::new_mta().expect("inner MTA init");
                assert!(inner.needs_uninit());
                assert!(!inner.changed_mode());
                drop(inner);
                drop(outer);

                // Re-initializing after dropping the last guard also succeeds.
                let again = ComGuard::new_mta().expect("re-init MTA");
                assert!(again.needs_uninit());
            });
            handle.join().expect("thread join");
        }

        #[test]
        fn com_guard_handles_sta_thread_without_uninit() {
            use windows::Win32::Foundation::{S_FALSE, S_OK};
            use windows::Win32::System::Com::{
                COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
            };

            let handle = std::thread::spawn(|| {
                // SAFETY: Initializes this test thread as STA and pairs with
                // `CoUninitialize` below if `S_OK` or `S_FALSE`.
                let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                assert!(hr == S_OK || hr == S_FALSE);

                let guard = ComGuard::new_mta().expect("STA fallback succeeds");
                assert!(guard.changed_mode());
                assert!(!guard.needs_uninit());
                drop(guard);

                // SAFETY: Balanced with `CoInitializeEx` above on this thread.
                unsafe { CoUninitialize() };
            });
            handle.join().expect("STA thread join");
        }

        #[test]
        fn decode_file_wic_decodes_scales_reuses_factory_and_enforces_pixel_limit() {
            let bmp = make_bmp(4, 2, 0x10, 0x80, 0xE0);
            let tmp = TempFile::write_bytes("sample.bmp", &bmp);

            let full = decode_file_wic(&tmp.0, None, 100).expect("decode full");
            assert_eq!(full.source_width, 4);
            assert_eq!(full.source_height, 2);
            assert_eq!(full.width, 4);
            assert_eq!(full.height, 2);
            assert_eq!(full.rgba8.len(), 4 * 2 * 4);
            assert_eq!(&full.rgba8[0..4], &[0x10, 0x80, 0xE0, 0xFF]);

            // The hint is the short edge. Requesting the original short edge
            // keeps both dimensions and reuses the thread-local WIC factory.
            let same = decode_file_wic(&tmp.0, Some(2), 100).expect("decode at source size");
            assert_eq!(same, full);

            let scaled = decode_file_wic(&tmp.0, Some(1), 100).expect("decode scaled");
            assert_eq!(scaled.source_width, 4);
            assert_eq!(scaled.source_height, 2);
            assert_eq!(scaled.width, 2);
            assert_eq!(scaled.height, 1);
            assert_eq!(scaled.rgba8.len(), 2 * 4);

            // The pixel limit applies to the original, even when scaling to 2×1.
            let bomb = decode_file_wic(&tmp.0, Some(1), 7);
            assert!(matches!(
                bomb,
                Err(WicError::PixelLimitExceeded {
                    width: 4,
                    height: 2,
                    pixels: 8,
                    max_pixels: 7,
                })
            ));
        }

        #[test]
        fn decode_file_wic_rejects_corrupt_data_and_missing_file_with_hresult() {
            let tmp = TempFile::write_bytes("corrupt.bin", b"not an image");
            let err = decode_file_wic(&tmp.0, None, 1000).expect_err("corrupt data fails");
            assert!(matches!(
                err,
                WicError::CodecMissing { .. } | WicError::Wic { .. }
            ));

            let missing = std::env::temp_dir().join("albumen-wic-definitely-missing-file.heic");
            let err = decode_file_wic(&missing, None, 1000).expect_err("missing fails");
            assert!(matches!(
                err,
                WicError::Wic { hresult, .. } if hresult == 0x8007_0002
            ));
        }
    }
}
