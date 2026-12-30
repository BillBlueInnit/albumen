//! Synchronous Media Foundation source reader for background indexing.
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToUInt64};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HRESULT, Interface, PCSTR, PCWSTR, w};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const MAX_PIXELS: u64 = 4096 * 2304;

#[derive(Debug)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration_ms: Option<u64>,
    pub codec: String,
    pub poster: Option<Vec<u8>>,
}

// Media Foundation is optional on Windows N. Resolve only the required
// exports so a missing media feature pack cannot prevent photo browsing.
type Out = *mut *mut c_void;
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type Shutdown = unsafe extern "system" fn() -> HRESULT;
type Attributes = unsafe extern "system" fn(Out, u32) -> HRESULT;
type MediaType = unsafe extern "system" fn(Out) -> HRESULT;
type SourceReader = unsafe extern "system" fn(PCWSTR, *mut c_void, Out) -> HRESULT;
type DeviceManager = unsafe extern "system" fn(*mut u32, Out) -> HRESULT;
type ByteStream = unsafe extern "system" fn(*mut c_void, Out) -> HRESULT;
struct Api {
    startup: Startup,
    shutdown: Shutdown,
    attributes: Attributes,
    media_type: MediaType,
    reader: SourceReader,
    device_manager: DeviceManager,
    byte_stream: ByteStream,
}

fn api() -> Option<&'static Api> {
    static API: std::sync::OnceLock<Option<Api>> = std::sync::OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: Load only System32 DLLs, once per process. Retain their loader
        // references for the lifetime of the function table. Each named export
        // uses its exact Windows SDK ABI and null results abort initialization.
        unsafe {
            let plat = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let rw =
                LoadLibraryExW(w!("mfreadwrite.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            type Proc = unsafe extern "system" fn() -> isize;
            Some(Api {
                startup: std::mem::transmute::<Proc, Startup>(GetProcAddress(
                    plat,
                    PCSTR(c"MFStartup".as_ptr().cast()),
                )?),
                shutdown: std::mem::transmute::<Proc, Shutdown>(GetProcAddress(
                    plat,
                    PCSTR(c"MFShutdown".as_ptr().cast()),
                )?),
                attributes: std::mem::transmute::<Proc, Attributes>(GetProcAddress(
                    plat,
                    PCSTR(c"MFCreateAttributes".as_ptr().cast()),
                )?),
                media_type: std::mem::transmute::<Proc, MediaType>(GetProcAddress(
                    plat,
                    PCSTR(c"MFCreateMediaType".as_ptr().cast()),
                )?),
                reader: std::mem::transmute::<Proc, SourceReader>(GetProcAddress(
                    rw,
                    PCSTR(c"MFCreateSourceReaderFromURL".as_ptr().cast()),
                )?),
                device_manager: std::mem::transmute::<Proc, DeviceManager>(GetProcAddress(
                    plat,
                    PCSTR(c"MFCreateDXGIDeviceManager".as_ptr().cast()),
                )?),
                byte_stream: std::mem::transmute::<Proc, ByteStream>(GetProcAddress(
                    plat,
                    PCSTR(c"MFCreateMFByteStreamOnStream".as_ptr().cast()),
                )?),
            })
        }
    })
    .as_ref()
}

pub(super) struct Runtime(&'static Api);
impl Runtime {
    pub(super) fn start() -> Option<Self> {
        let api = api()?;
        // SAFETY: The resolved function has the SDK ABI. Each successful
        // startup owns one matching shutdown through this guard.
        unsafe { (api.startup)(MF_VERSION, MFSTARTUP_NOSOCKET).ok().ok()? };
        Some(Self(api))
    }

    pub(super) fn attributes(&self, count: u32) -> Option<IMFAttributes> {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: MF is started, and a successful call transfers one owned reference.
        unsafe {
            (self.0.attributes)(&mut ptr, count).ok().ok()?;
            Some(IMFAttributes::from_raw(
                std::ptr::NonNull::new(ptr)?.as_ptr(),
            ))
        }
    }

    pub(super) fn device_manager(&self) -> Option<(IMFDXGIDeviceManager, u32)> {
        let mut token = 0;
        let mut ptr = std::ptr::null_mut();
        // SAFETY: MF is started. Both out pointers are live and the returned COM
        // reference belongs to the caller along with its matching reset token.
        unsafe {
            (self.0.device_manager)(&mut token, &mut ptr).ok().ok()?;
            Some((
                IMFDXGIDeviceManager::from_raw(std::ptr::NonNull::new(ptr)?.as_ptr()),
                token,
            ))
        }
    }

    pub(super) fn byte_stream(
        &self,
        stream: &windows::Win32::System::Com::IStream,
    ) -> Option<IMFByteStream> {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: MF retains the live IStream and transfers one reference on success.
        unsafe {
            (self.0.byte_stream)(stream.as_raw(), &mut ptr).ok().ok()?;
            Some(IMFByteStream::from_raw(
                std::ptr::NonNull::new(ptr)?.as_ptr(),
            ))
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: Constructed only after successful startup, dropped after all MF interfaces.
        unsafe {
            let _ = (self.0.shutdown)();
        }
    }
}

/// Read a local movie's native stream attributes and first decodable frame.
pub fn probe(path: &Path) -> Option<VideoInfo> {
    if !path.is_absolute() {
        return None;
    }
    let _local = crate::fs::open_local_readonly_no_recall(path).ok()?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    let _com = crate::wic::ComGuard::new_mta().ok()?;
    let runtime = Runtime::start()?;
    let attrs = runtime.attributes(1)?;
    // SAFETY: COM is initialized. The NUL-terminated path lives through reader creation.
    // All interface outputs are owned locally, released before MFShutdown and CoUninitialize.
    unsafe {
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .ok()?;
        let mut ptr = std::ptr::null_mut();
        (runtime.0.reader)(PCWSTR(wide.as_ptr()), attrs.as_raw(), &mut ptr)
            .ok()
            .ok()?;
        let reader = IMFSourceReader::from_raw(std::ptr::NonNull::new(ptr)?.as_ptr());
        let native = reader.GetNativeMediaType(VIDEO, 0).ok()?;
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
        let (width, height) = ((size >> 32) as u32, size as u32);
        if width == 0 || height == 0 {
            return None;
        }
        let subtype = native.GetGUID(&MF_MT_SUBTYPE).ok()?;
        let bytes = subtype.data1.to_le_bytes();
        let codec = if bytes.iter().all(u8::is_ascii_graphic) {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            format!("{subtype:?}")
        };
        let duration_ms = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|mut value| {
                let ticks = PropVariantToUInt64(&value).ok();
                let _ = PropVariantClear(&mut value);
                ticks
                    .filter(|&v| v > 0 && v <= i64::MAX as u64)
                    .map(|v| v / 10_000)
            });
        let poster = poster(&reader, width, height);
        Some(VideoInfo {
            width,
            height,
            duration_ms,
            codec,
            poster,
        })
    }
}

struct Locked<'a>(&'a IMFMediaBuffer);
impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: One guard per successful Lock. The buffer outlives the guard.
        unsafe {
            let _ = self.0.Unlock();
        }
    }
}

fn poster(reader: &IMFSourceReader, width: u32, height: u32) -> Option<Vec<u8>> {
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    // SAFETY: Called synchronously while the thread's COM and MF guards are live.
    // The negotiated format and each sample's flags and buffer lengths are checked
    // before copying. No borrowed buffer survives Unlock.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        (api()?.media_type)(&mut ptr).ok().ok()?;
        let output = IMFMediaType::from_raw(std::ptr::NonNull::new(ptr)?.as_ptr());
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).ok()?;
        reader.SetCurrentMediaType(VIDEO, None, &output).ok()?;
        for _ in 0..16 {
            let mut flags = 0;
            let mut sample = None;
            reader
                .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
                .ok()?;
            if flags & ((MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32) != 0 {
                return None;
            }
            let Some(sample) = sample else {
                continue;
            };
            // H.264 readers may report a type change with the first actual sample.
            let current = reader.GetCurrentMediaType(VIDEO).ok()?;
            // A decoder may pad 180 visible lines to a 192-line macroblock surface.
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
            let (surface_w, surface_h) = ((size >> 32) as u32, size as u32);
            if current.GetGUID(&MF_MT_SUBTYPE).ok()? != MFVideoFormat_RGB32
                || !(width..=width + 31).contains(&surface_w)
                || !(height..=height + 31).contains(&surface_h)
            {
                return None;
            }
            let stride = current
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .ok()
                .map(|v| v as i32)
                .unwrap_or((surface_w * 4) as i32);
            let buf = sample.ConvertToContiguousBuffer().ok()?;
            let mut ptr = std::ptr::null_mut();
            let (mut capacity, mut len) = (0, 0);
            buf.Lock(&mut ptr, Some(&mut capacity), Some(&mut len))
                .ok()?;
            let _lock = Locked(&buf);
            if ptr.is_null() || len > capacity || len > 64 * 1024 * 1024 {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr, len as usize);
            let start = if stride < 0 {
                ((surface_h - height) as usize).checked_mul(stride.unsigned_abs() as usize)?
            } else {
                0
            };
            return unpack(
                bytes.get(start..)?,
                width as usize,
                height as usize,
                Some(stride),
            );
        }
    }
    None
}

fn unpack(bytes: &[u8], width: usize, height: usize, stride: Option<i32>) -> Option<Vec<u8>> {
    let row = width.checked_mul(4)?;
    let pitch = stride.map_or(row, |s| s.unsigned_abs() as usize);
    if pitch < row || pitch.checked_mul(height)? > bytes.len() {
        return None;
    }
    let mut rgba = Vec::with_capacity(row * height);
    for y in 0..height {
        let offset = if stride.is_some_and(|s| s < 0) {
            height - 1 - y
        } else {
            y
        } * pitch;
        for p in bytes[offset..offset + row].as_chunks::<4>().0 {
            rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
    }
    Some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a local 320x180 two-second H.264 MP4 fixture"]
    fn local_video_fixture() {
        let path = std::env::var_os("ALBUMEN_VIDEO_FIXTURE").expect("set ALBUMEN_VIDEO_FIXTURE");
        let video = probe(Path::new(&path)).expect("local H264 probe");
        assert_eq!(
            (video.width, video.height, video.duration_ms),
            (320, 180, Some(2000))
        );
        assert_eq!(video.poster.unwrap().len(), 320 * 180 * 4);
    }
    #[test]
    fn checked_bottom_up_padded_rgb32() {
        let rows = [1, 2, 3, 0, 0, 0, 0, 0, 4, 5, 6, 0, 0, 0, 0, 0];
        assert_eq!(
            unpack(&rows, 1, 2, Some(-8)).unwrap(),
            [6, 5, 4, 255, 3, 2, 1, 255]
        );
        assert!(unpack(&rows[..15], 1, 2, Some(-8)).is_none());
        assert!(unpack(&rows, 2, 2, Some(4)).is_none());
    }
}
