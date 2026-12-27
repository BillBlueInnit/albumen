//! Cached `IShellItemImageFactory` thumbnails for cloud placeholders (M1 WP2, ADR 0007).
//!
//! Strictly passes `SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY` so the Windows
//! Cloud Files filter (`cldflt.sys`) NEVER downloads/hydrates a dehydrated
//! placeholder. Missing cache entries return [`ShellThumbOutcome::NotCached`]
//! and must never trigger a `File::open` fallback.

#![deny(unsafe_op_in_unsafe_fn)]

use std::path::Path;

/// Maximum thumbnail edge length requested from or accepted from Shell cache.
pub const MAX_SHELL_THUMB_EDGE: u32 = 4096;

/// Result of querying the Windows Shell thumbnail cache without hydration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellThumbOutcome {
    /// Tightly packed top-down sRGB `RGBA8` pixels read from the Shell cache.
    Cached {
        width: u32,
        height: u32,
        rgba8: Vec<u8>,
    },
    /// No cached thumbnail is currently available; callers must NOT open the file.
    NotCached,
    /// Platform/COM/GDI cannot satisfy the request (also returned on non-Windows).
    Unsupported,
}

/// Queries the Windows Shell thumbnail cache for `path` without hydrating cloud
/// placeholders (`SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY`).
///
/// This function is 100% safe, initializes COM MTA via [`crate::wic::ComGuard`]
/// if needed, frees all GDI handles deterministically on exit, and never falls
/// back to opening the file stream.
#[cfg(windows)]
pub fn fetch_cached_shell_thumbnail(path: &Path, max_edge: u32) -> ShellThumbOutcome {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{
        E_NOINTERFACE, E_NOTIMPL, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, SIZE,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
    };
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_INCACHEONLY,
        SIIGBF_THUMBNAILONLY, WTS_E_DATAFILEUNAVAILABLE, WTS_E_EXTRACTIONBLOCKED,
        WTS_E_EXTRACTIONPENDING, WTS_E_EXTRACTIONTIMEDOUT, WTS_E_FAILEDEXTRACTION,
        WTS_E_NOSTORAGEPROVIDERTHUMBNAILHANDLER, WTS_E_SURROGATEUNAVAILABLE,
    };
    use windows::core::{HRESULT, PCWSTR};

    // `E_PENDING` (`0x8000_000A`) is not re-exported from `Win32::Foundation` in `windows 0.101.0`.
    const E_PENDING_HR: HRESULT = HRESULT(0x8000_000A_u32 as i32);

    struct BitmapGuard(HBITMAP);

    impl Drop for BitmapGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: `self.0` is an owned `HBITMAP` returned by
                // `IShellItemImageFactory::GetImage` and deleted exactly once.
                let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
            }
        }
    }

    struct DcGuard(HDC);

    impl Drop for DcGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: `self.0` is an owned memory DC returned by
                // `CreateCompatibleDC` and deleted exactly once.
                let _ = unsafe { DeleteDC(self.0) };
            }
        }
    }

    if max_edge == 0 {
        return ShellThumbOutcome::Unsupported;
    }
    let edge = max_edge.min(MAX_SHELL_THUMB_EDGE) as i32;

    let Ok(_com) = crate::wic::ComGuard::new_mta() else {
        return ShellThumbOutcome::Unsupported;
    };

    // Shell parsing names reject `\\?\` extended drive prefixes on several Windows
    // builds; strip only local drive `\\?\X:\` prefixes on raw UTF-16 code units
    // (preserving unpaired surrogates, without opening the path).
    let abs_path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let raw_wide: Vec<u16> = abs_path.as_os_str().encode_wide().collect();
    let stripped = strip_extended_drive_wide(&raw_wide);
    let mut wide_path = Vec::with_capacity(stripped.len() + 1);
    wide_path.extend_from_slice(stripped);
    wide_path.push(0);

    // SAFETY: `wide_path` is null-terminated UTF-16 for the duration of the call;
    // `pbc` is `None` (no bind context); `IShellItemImageFactory` IID is valid.
    let factory: IShellItemImageFactory =
        match unsafe { SHCreateItemFromParsingName(PCWSTR(wide_path.as_ptr()), None) } {
            Ok(f) => f,
            Err(err) => {
                let hr = err.code();
                if hr == E_NOINTERFACE || hr == E_NOTIMPL {
                    return ShellThumbOutcome::Unsupported;
                }
                return ShellThumbOutcome::NotCached;
            }
        };

    // STRICTLY require `SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY` so `cldflt.sys`
    // never triggers cloud hydration on a dehydrated placeholder (ADR 0007).
    let flags = SIIGBF(SIIGBF_THUMBNAILONLY.0 | SIIGBF_INCACHEONLY.0);
    let desired = SIZE { cx: edge, cy: edge };

    // SAFETY: `factory` is a valid COM interface pointer initialized on this
    // thread while `_com` is alive; `desired` and `flags` are plain values.
    let hbitmap = match unsafe { factory.GetImage(desired, flags) } {
        Ok(bm) if !bm.0.is_null() => BitmapGuard(bm),
        Ok(_) => return ShellThumbOutcome::NotCached,
        Err(err) => {
            let hr = err.code();
            if hr == E_NOINTERFACE || hr == E_NOTIMPL {
                return ShellThumbOutcome::Unsupported;
            }
            // Known cache-miss codes (`WTS_E_*`, `E_PENDING`, `ERROR_FILE_NOT_FOUND`,
            // `ERROR_PATH_NOT_FOUND`) and any other extraction failure stay `NotCached`
            // so callers never fall back to opening/hydrating the placeholder (ADR 0007).
            let _known_miss = hr == WTS_E_EXTRACTIONPENDING
                || hr == WTS_E_DATAFILEUNAVAILABLE
                || hr == WTS_E_FAILEDEXTRACTION
                || hr == WTS_E_EXTRACTIONBLOCKED
                || hr == WTS_E_EXTRACTIONTIMEDOUT
                || hr == WTS_E_NOSTORAGEPROVIDERTHUMBNAILHANDLER
                || hr == WTS_E_SURROGATEUNAVAILABLE
                || hr == E_PENDING_HR
                || hr == ERROR_FILE_NOT_FOUND.to_hresult()
                || hr == ERROR_PATH_NOT_FOUND.to_hresult();
            return ShellThumbOutcome::NotCached;
        }
    };

    let mut bm = BITMAP::default();
    // SAFETY: `hbitmap.0` is a live `HBITMAP` and `bm` is a valid writable
    // `BITMAP` matching the supplied byte size.
    let obj_bytes = unsafe {
        GetObjectW(
            HGDIOBJ(hbitmap.0.0),
            size_of::<BITMAP>() as i32,
            Some((&mut bm as *mut BITMAP).cast::<c_void>()),
        )
    };
    if obj_bytes <= 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        return ShellThumbOutcome::Unsupported;
    }

    let width = bm.bmWidth as u32;
    let height = bm.bmHeight as u32;
    if width > MAX_SHELL_THUMB_EDGE || height > MAX_SHELL_THUMB_EDGE {
        return ShellThumbOutcome::Unsupported;
    }
    let Some(byte_len) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return ShellThumbOutcome::Unsupported;
    };

    // SAFETY: `None` requests a memory DC compatible with the application's
    // current screen; freed on exit by `DcGuard`.
    let dc = DcGuard(unsafe { CreateCompatibleDC(None) });
    if dc.0.0.is_null() {
        return ShellThumbOutcome::Unsupported;
    }

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative height requests top-down scanline order.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [Default::default()],
    };

    let mut pixels = vec![0u8; byte_len];
    // SAFETY: `dc.0` and `hbitmap.0` are valid owned GDI handles; `pixels` is a
    // writable buffer sized for exactly `width * height * 4` bytes matching the
    // 32bpp `BITMAPINFOHEADER`; `hbitmap.0` is not selected into `dc.0`.
    let copied_lines = unsafe {
        GetDIBits(
            dc.0,
            hbitmap.0,
            0,
            height,
            Some(pixels.as_mut_ptr().cast::<c_void>()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if copied_lines != height as i32 {
        return ShellThumbOutcome::Unsupported;
    }

    swizzle_bgra_to_rgba(&mut pixels);

    ShellThumbOutcome::Cached {
        width,
        height,
        rgba8: pixels,
    }
}

/// Non-Windows stub returning [`ShellThumbOutcome::Unsupported`].
#[cfg(not(windows))]
pub fn fetch_cached_shell_thumbnail(_path: &Path, _max_edge: u32) -> ShellThumbOutcome {
    ShellThumbOutcome::Unsupported
}

#[cfg(any(windows, test))]
fn strip_extended_drive_wide(wide: &[u16]) -> &[u16] {
    if let Some(rest) = wide.strip_prefix(&[
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ]) && rest.len() >= 3
        && ((u16::from(b'A')..=u16::from(b'Z')).contains(&rest[0])
            || (u16::from(b'a')..=u16::from(b'z')).contains(&rest[0]))
        && rest[1] == u16::from(b':')
        && rest[2] == u16::from(b'\\')
    {
        rest
    } else {
        wide
    }
}

/// Swizzles tightly packed 32bpp `BGRA` pixels to `RGBA` in place.
///
/// Windows Shell handlers frequently return opaque `BGRX` bitmaps with every
/// alpha byte set to `0`; when all alpha bytes are `0`, alpha is promoted to
/// `255` so thumbnails do not render invisible. Real transparency is preserved.
pub(crate) fn swizzle_bgra_to_rgba(pixels: &mut [u8]) {
    let (chunks, _) = pixels.as_chunks_mut::<4>();
    let all_alpha_zero = chunks.iter().all(|px| px[3] == 0);
    for px in chunks {
        px.swap(0, 2);
        if all_alpha_zero {
            px[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swizzle_fixes_zeroed_alpha_and_preserves_real_alpha() {
        let mut opaque_bgrx = vec![10, 20, 30, 0, 40, 50, 60, 0];
        swizzle_bgra_to_rgba(&mut opaque_bgrx);
        assert_eq!(opaque_bgrx, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        let mut real_alpha = vec![10, 20, 30, 0, 40, 50, 60, 128];
        swizzle_bgra_to_rgba(&mut real_alpha);
        assert_eq!(real_alpha, vec![30, 20, 10, 0, 60, 50, 40, 128]);
    }

    #[test]
    fn strip_extended_drive_wide_handles_drive_and_unc() {
        let drive: Vec<u16> = r"\\?\C:\Photos\a.heic".encode_utf16().collect();
        let expected: Vec<u16> = r"C:\Photos\a.heic".encode_utf16().collect();
        assert_eq!(strip_extended_drive_wide(&drive), expected.as_slice());

        let unc: Vec<u16> = r"\\?\UNC\nas\share\a.heic".encode_utf16().collect();
        assert_eq!(strip_extended_drive_wide(&unc), unc.as_slice());

        // Preserves unpaired UTF-16 surrogates intact.
        let mut surrogate: Vec<u16> = r"\\?\D:\".encode_utf16().collect();
        surrogate.push(0xD800);
        assert_eq!(strip_extended_drive_wide(&surrogate), &surrogate[4..]);
    }

    #[test]
    fn zero_max_edge_returns_unsupported() {
        let outcome = fetch_cached_shell_thumbnail(Path::new(r"Z:\missing\cloud.heic"), 0);
        assert_eq!(outcome, ShellThumbOutcome::Unsupported);
    }

    #[cfg(windows)]
    #[test]
    fn missing_path_never_panics_or_opens_file() {
        let outcome = fetch_cached_shell_thumbnail(Path::new(r"Z:\does-not-exist\cloud.heic"), 256);
        assert!(matches!(
            outcome,
            ShellThumbOutcome::NotCached | ShellThumbOutcome::Unsupported
        ));
    }
}
