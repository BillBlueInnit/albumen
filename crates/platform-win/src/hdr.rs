//! Shows a photo brighter than the white of the interface (Advanced Color).
//!
//! The toolkit draws with 8 bits, so the photo gets a surface of its own: a swap chain of half
//! floats in scRGB, which DirectComposition lays over the content of the window. Where the
//! controls are, it lets them through. It takes no part in input, focus or accessibility.
//! See <https://learn.microsoft.com/windows/win32/direct3darticles/high-dynamic-range>.

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_FILL_MODE_ALTERNATE,
    D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT, D2D1CreateDevice, ID2D1Bitmap1,
    ID2D1DeviceContext, ID2D1Geometry,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIFactory1, IDXGIFactory2, IDXGIOutput6, IDXGISurface, IDXGISwapChain1,
    IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::Interface;

/// scRGB counts in steps of 80 cd/m².
const SCRGB_WHITE: f32 = 80.;
/// Textures of Direct3D 11 end here.
const MAX_SIDE: u32 = 16_384;

/// Where the photo is in the window, in pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    /// Left, top, width and height. It can reach beyond the window.
    pub photo: [f32; 4],
    /// Controls above the photo: left, top, width and height, the radius of the corners, and how
    /// much of the control there is while it fades.
    pub cutouts: Vec<([f32; 4], f32, f32)>,
    /// How much of the light there is while it comes and goes.
    pub strength: f32,
}

/// White of the interface and peak of the monitor in cd/m².
#[derive(Debug, Clone, Copy, PartialEq)]
struct Light {
    white: f32,
    peak: f32,
}

/// What the monitor of a window can do right now, or `None` if it shows SDR.
fn light(hwnd: HWND) -> Option<Light> {
    // SAFETY: takes any window and returns the nearest monitor.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    // A factory describes the monitors as they were when it was made.
    // SAFETY: a call without arguments. The result owns its reference.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    // SAFETY: both only read, and end with an error after the last one.
    let mut adapters = (0..).map_while(|n| unsafe { factory.EnumAdapters1(n) }.ok());
    let peak = adapters.find_map(|adapter| {
        // SAFETY: as above.
        let mut outputs = (0..).map_while(|n| unsafe { adapter.EnumOutputs(n) }.ok());
        outputs.find_map(|output| {
            let output: IDXGIOutput6 = output.cast().ok()?;
            // SAFETY: fills a structure that it returns.
            let about = unsafe { output.GetDesc1() }.ok()?;
            (about.Monitor == monitor).then_some(
                (about.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
                    .then_some(about.MaxLuminance),
            )
        })
    })??;
    // A guessed white can make the overlay flash brighter than the SDR photo below it.
    let white = sdr_white(monitor)?;
    (peak.is_finite() && peak > 0.).then_some(Light { white, peak })
}

/// The brightness that the user has chosen for everything that is not HDR.
fn sdr_white(monitor: HMONITOR) -> Option<f32> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: the size says which of the two structures it is.
    if !unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }.as_bool() {
        return None;
    }
    let (mut paths, mut modes) = (0, 0);
    // SAFETY: both counters are valid for the call.
    let found =
        unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) };
    if found != ERROR_SUCCESS {
        return None;
    }
    let mut path = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
    let mut mode = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
    // SAFETY: the counters are the lengths of the buffers, and come back smaller or the same.
    let found = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path.as_mut_ptr(),
            &mut modes,
            mode.as_mut_ptr(),
            None,
        )
    };
    if found != ERROR_SUCCESS {
        return None;
    }
    path.truncate(paths as usize);
    path.iter().find_map(|path| {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: the header is the first field and names the size of the whole.
        let failed = unsafe { DisplayConfigGetDeviceInfo(&raw mut source.header) };
        if failed != 0 || source.viewGdiDeviceName != info.szDevice {
            return None;
        }
        let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: as above.
        let failed = unsafe { DisplayConfigGetDeviceInfo(&raw mut level.header) };
        // A thousandth of the 80 cd/m² that SDR white is by definition.
        (failed == 0 && level.SDRWhiteLevel > 0)
            .then(|| level.SDRWhiteLevel as f32 / 1000. * SCRGB_WHITE)
    })
}

fn half_to_f32(half: u16) -> f32 {
    let sign = if half & 0x8000 == 0 { 1. } else { -1. };
    let (exponent, fraction) = (i32::from(half >> 10 & 31), f32::from(half & 0x3ff));
    sign * match exponent {
        0 => fraction * 2f32.powi(-24),
        // Infinities and NaN have no place in a picture.
        31 => 65_504.,
        _ => (1. + fraction / 1024.) * 2f32.powi(exponent - 15),
    }
}

fn f32_to_half(value: f32) -> u16 {
    let sign = u16::from(value.is_sign_negative()) << 15;
    let value = value.abs();
    if value.is_nan() || value < 2f32.powi(-25) {
        return sign;
    }
    if value >= 65_504. {
        return sign | 0x7bff;
    }
    let exponent = ((value.to_bits() >> 23) as i32 - 127).max(-14);
    // A fraction that is rounded up to the next power of two carries into the exponent.
    let units = (value * 2f32.powi(10 - exponent)).round() as u16;
    sign | (((exponent + 14) as u16) << 10).wrapping_add(units)
}

/// Every half float times `factor`. A photo has far more samples than there are half floats.
fn times(factor: f32) -> Vec<u16> {
    let scaled = |half: u16| f32_to_half(half_to_f32(half) * factor);
    (0..=u16::MAX).map(scaled).collect()
}

/// Belongs to the thread that made it.
pub struct Surface {
    hwnd: HWND,
    device: ID3D11Device,
    context: ID2D1DeviceContext,
    composition: IDCompositionDevice,
    /// Holds the visual in the window.
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    swap_chain: Option<(IDXGISwapChain3, [u32; 2])>,
    photo: Option<ID2D1Bitmap1>,
    /// The photo in the size of the window, without the controls.
    scaled: Option<(ID2D1Bitmap1, [f32; 4])>,
}

impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Surface").finish_non_exhaustive()
    }
}

impl Surface {
    /// How many times brighter than the white of the interface the monitor of this window gets.
    /// 1 without HDR.
    pub fn headroom(hwnd: isize) -> f32 {
        light(HWND(hwnd as *mut _)).map_or(1., |light| (light.peak / light.white).max(1.))
    }

    /// Lays an empty surface over a window of this process.
    pub fn new(hwnd: isize) -> windows::core::Result<Self> {
        Self::on(hwnd, D3D_DRIVER_TYPE_HARDWARE)
    }

    fn on(hwnd: isize, driver: D3D_DRIVER_TYPE) -> windows::core::Result<Self> {
        let hwnd = HWND(hwnd as *mut _);
        let mut device = None;
        // SAFETY: the out pointer is valid for the call. Everything else is optional.
        unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
        }
        let device: ID3D11Device = device.ok_or_else(windows::core::Error::empty)?;
        let dxgi: IDXGIDevice = device.cast()?;
        // SAFETY: all of them take live interfaces and return ones that own their references.
        unsafe {
            let context = D2D1CreateDevice(&dxgi, None)?
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let composition: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            // Above the content of the window, not below it.
            let target = composition.CreateTargetForHwnd(hwnd, true)?;
            let visual = composition.CreateVisual()?;
            target.SetRoot(&visual)?;
            Ok(Self {
                hwnd,
                device,
                context,
                composition,
                _target: target,
                visual,
                swap_chain: None,
                photo: None,
                scaled: None,
            })
        }
    }

    /// Takes linear RGBA in half floats with the primaries of BT.709, in which 1 is the white of
    /// the interface.
    pub fn set_photo(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u16],
    ) -> windows::core::Result<()> {
        self.scaled = None;
        self.photo = None;
        // The display may have changed while the photo was being decoded.
        let light = light(self.hwnd)
            .filter(|light| light.peak > light.white)
            .ok_or_else(windows::core::Error::empty)?;
        self.upload(width, height, pixels, light.white)
    }

    fn upload(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u16],
        white: f32,
    ) -> windows::core::Result<()> {
        let fits = (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height);
        // Check both sides before multiplying, including on 32-bit Windows.
        if !fits || pixels.len() != width as usize * height as usize * 4 {
            return Err(windows::core::Error::empty());
        }
        let table = times(white / SCRGB_WHITE);
        let mut scaled: Vec<u16> = pixels
            .iter()
            .map(|&half| table[usize::from(half)])
            .collect();
        for pixel in scaled.as_chunks_mut::<4>().0 {
            pixel[3] = 0x3c00;
        }
        let size = D2D_SIZE_U { width, height };
        let about = properties(D2D1_BITMAP_OPTIONS_NONE);
        // SAFETY: the buffer holds `height` rows of `width * 8` bytes and is copied.
        self.photo = Some(unsafe {
            self.context
                .CreateBitmap(size, Some(scaled.as_ptr().cast()), width * 8, &about)?
        });
        Ok(())
    }

    /// Shows the photo in its place. Everything beside it lets the window through.
    pub fn draw(&mut self, view: &View) -> windows::core::Result<()> {
        let Some(photo) = self.photo.clone() else {
            return Ok(());
        };
        self.check_device()?;
        let mut client = RECT::default();
        // SAFETY: the out pointer is valid. A window that is gone is an error.
        unsafe { GetClientRect(self.hwnd, &mut client)? };
        let Some([left, top, right, bottom]) = visible(view.photo, [client.right, client.bottom])
        else {
            // Panning back into view must not require a new decode.
            return self.detach();
        };
        let size = [(right - left) as u32, (bottom - top) as u32];
        let place = [
            view.photo[0] - left as f32,
            view.photo[1] - top as f32,
            view.photo[2],
            view.photo[3],
        ];
        let is_new = self.resize(size)?;
        let scaled = self.scale(&photo, size, place)?;
        let Some((swap_chain, _)) = &self.swap_chain else {
            return Ok(());
        };
        // SAFETY: the first buffer is always the one to draw to in this mode, all interfaces are
        // live, and the target is released before the buffer is presented.
        unsafe {
            let surface: IDXGISurface = swap_chain.GetBuffer(0)?;
            let about = properties(D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW);
            let target = self
                .context
                .CreateBitmapFromDxgiSurface(&surface, Some(&about))?;
            self.context.SetTarget(&target);
            self.context.BeginDraw();
            let drawn = self.compose(&scaled, size, [left, top], view);
            let ended = self.context.EndDraw(None, None);
            self.context.SetTarget(None);
            drawn.and(ended)?;
            swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
            self.visual.SetOffsetX2(left as f32)?;
            self.visual.SetOffsetY2(top as f32)?;
            if is_new {
                self.visual.SetContent(swap_chain)?;
            }
            self.composition.Commit()
        }
    }

    /// The photo everywhere but where the controls are, and there as much as they let through.
    fn compose(
        &self,
        scaled: &ID2D1Bitmap1,
        [width, height]: [u32; 2],
        [left, top]: [i32; 2],
        view: &View,
    ) -> windows::core::Result<()> {
        let strength = view.strength.clamp(0., 1.);
        // SAFETY: everything belongs to one factory, and the arrays live during the calls.
        unsafe {
            self.context.Clear(None);
            let factory = self.context.GetFactory()?;
            let brush = self.context.CreateBitmapBrush(scaled, None, None)?;
            let all = D2D_RECT_F {
                left: 0.,
                top: 0.,
                right: width as f32,
                bottom: height as f32,
            };
            let all: ID2D1Geometry = factory.CreateRectangleGeometry(&all)?.cast()?;
            let mut shapes = vec![Some(all)];
            for &([x, y, w, h], radius, _) in &view.cutouts {
                let (x, y) = (x - left as f32, y - top as f32);
                let shape = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: x,
                        top: y,
                        right: x + w,
                        bottom: y + h,
                    },
                    radiusX: radius,
                    radiusY: radius,
                };
                let shape = factory.CreateRoundedRectangleGeometry(&shape)?;
                shapes.push(Some(shape.cast()?));
            }
            // Counted twice is outside, so the controls are holes. They never overlap.
            let around = factory.CreateGeometryGroup(D2D1_FILL_MODE_ALTERNATE, &shapes)?;
            brush.SetOpacity(strength);
            self.context.FillGeometry(&around, &brush, None);
            for (shape, &(_, _, opacity)) in shapes[1..].iter().zip(&view.cutouts) {
                brush.SetOpacity(strength * (1. - opacity.clamp(0., 1.)));
                self.context.FillGeometry(shape.as_ref(), &brush, None);
            }
        }
        Ok(())
    }

    /// Sampling a large photo for every step of a fade would be a waste.
    fn scale(
        &mut self,
        photo: &ID2D1Bitmap1,
        [width, height]: [u32; 2],
        place: [f32; 4],
    ) -> windows::core::Result<ID2D1Bitmap1> {
        if let Some((scaled, at)) = &self.scaled
            && *at == place
        {
            // SAFETY: only reads the size.
            let size = unsafe { scaled.GetPixelSize() };
            if [size.width, size.height] == [width, height] {
                return Ok(scaled.clone());
            }
        }
        let [x, y, w, h] = place;
        let place_in_target = D2D_RECT_F {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        // SAFETY: the target is empty memory of the device, and drawing ends before it is read.
        let scaled = unsafe {
            let size = D2D_SIZE_U { width, height };
            let about = properties(D2D1_BITMAP_OPTIONS_TARGET);
            let scaled = self.context.CreateBitmap(size, None, 0, &about)?;
            self.context.SetTarget(&scaled);
            self.context.BeginDraw();
            self.context.Clear(None);
            self.context.DrawBitmap(
                photo,
                Some(&place_in_target),
                1.,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                None,
                None,
            );
            let ended = self.context.EndDraw(None, None);
            self.context.SetTarget(None);
            ended?;
            scaled
        };
        self.scaled = Some((scaled.clone(), place));
        Ok(scaled)
    }

    /// Returns whether there is another swap chain than before.
    fn resize(&mut self, [width, height]: [u32; 2]) -> windows::core::Result<bool> {
        if matches!(&self.swap_chain, Some((_, size)) if *size == [width, height]) {
            return Ok(false);
        }
        self.swap_chain = None;
        let about = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            ..Default::default()
        };
        // SAFETY: the description lives during the call, and all interfaces are live.
        let swap_chain: IDXGISwapChain1 = unsafe {
            let dxgi: IDXGIDevice = self.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            factory.CreateSwapChainForComposition(&self.device, &about, None)?
        };
        let swap_chain: IDXGISwapChain3 = swap_chain.cast()?;
        // SAFETY: half floats always support linear light.
        unsafe { swap_chain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)? };
        self.swap_chain = Some((swap_chain, [width, height]));
        Ok(true)
    }

    /// Takes the photo off the window and gives its memory back.
    pub fn hide(&mut self) -> windows::core::Result<()> {
        self.photo = None;
        // The presenter also calls hide before opening a photo. Discard a device lost
        // during sleep here, before the next upload tries to reuse its context.
        self.check_device()?;
        self.detach()
    }

    fn check_device(&self) -> windows::core::Result<()> {
        // SAFETY: this thread owns the composition device and the associated DXGI device.
        if unsafe { self.composition.CheckDeviceState()? }.as_bool() {
            Ok(())
        } else {
            Err(DXGI_ERROR_DEVICE_REMOVED.into())
        }
    }

    fn detach(&mut self) -> windows::core::Result<()> {
        // SAFETY: a visual without content shows nothing.
        unsafe {
            self.visual.SetContent(None)?;
            self.composition.Commit()?;
        }
        self.swap_chain = None;
        self.scaled = None;
        Ok(())
    }
}

/// `CannotDraw` belongs to the buffers of the swap chain, which nothing reads.
fn properties(options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.,
        dpiY: 96.,
        bitmapOptions: options,
        ..Default::default()
    }
}

/// The pixels of the window that the photo touches: left, top, right and bottom.
fn visible([x, y, w, h]: [f32; 4], [width, height]: [i32; 2]) -> Option<[i32; 4]> {
    let left = (x.floor() as i32).max(0);
    let top = (y.floor() as i32).max(0);
    let right = ((x + w).ceil() as i32).min(width);
    let bottom = ((y + h).ceil() as i32).min(height);
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats_survive_the_way_there_and_back() {
        for half in 0..=u16::MAX {
            if half >> 10 & 31 != 31 {
                assert_eq!(f32_to_half(half_to_f32(half)), half, "{half:#06x}");
            }
        }
        assert_eq!(f32_to_half(1.), 0x3c00);
        assert_eq!(f32_to_half(1e9), 0x7bff);
        assert_eq!(f32_to_half(f32::NAN), 0);
        let doubled = times(2.);
        assert_eq!(half_to_f32(doubled[usize::from(f32_to_half(3.25))]), 6.5);
        // Rounding carries into the exponent.
        assert_eq!(half_to_f32(f32_to_half(1.999_9)), 2.);
    }

    #[test]
    fn only_what_is_in_the_window_is_shown() {
        assert_eq!(
            visible([10.5, 0., 100., 50.], [80, 40]),
            Some([10, 0, 80, 40])
        );
        assert_eq!(visible([-300., -300., 100., 100.], [80, 40]), None);
        assert_eq!(
            visible([-50., -50., 400., 400.], [80, 40]),
            Some([0, 0, 80, 40])
        );
    }

    /// Draws with the software of Windows and reads the pixels back.
    #[test]
    fn the_photo_is_bright_and_leaves_room_for_the_controls() {
        use windows::Win32::Graphics::Direct2D::{
            D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_MAP_OPTIONS_READ,
        };
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };
        use windows::core::w;

        // SAFETY: a predefined class, and the window belongs to this test.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                64,
                48,
                None,
                None,
                None,
                None,
            )
        }
        .expect("window");
        let mut surface = Surface::on(hwnd.0 as isize, D3D_DRIVER_TYPE_WARP).expect("surface");
        assert!(
            surface
                .upload(u32::MAX, u32::MAX, &[], SCRGB_WHITE)
                .is_err()
        );
        // Four times as bright as the interface.
        let pixel = [4., 2., 1., 1.].map(f32_to_half);
        let pixels = pixel.repeat(48);
        let white = if let Some(light) = light(hwnd).filter(|light| light.peak > light.white) {
            surface.set_photo(8, 6, &pixels).expect("photo");
            light.white / SCRGB_WHITE
        } else {
            // Exercise the full brightness conversion on SDR-only CI with a known white.
            assert!(surface.set_photo(8, 6, &pixels).is_err());
            surface.upload(8, 6, &pixels, 200.).expect("photo");
            200. / SCRGB_WHITE
        };
        let view = View {
            photo: [0., 0., 64., 48.],
            cutouts: vec![([8., 8., 16., 16.], 2., 1.), ([40., 8., 16., 16.], 2., 0.5)],
            strength: 1.,
        };
        surface.draw(&view).expect("drawn");
        surface.draw(&view).expect("drawn again");

        let size = [64, 48];
        let photo = surface.photo.clone().expect("photo");
        let scaled = surface.scale(&photo, size, view.photo).expect("scaled");
        let whole = D2D_SIZE_U {
            width: 64,
            height: 48,
        };
        // SAFETY: all bitmaps belong to one device, and the mapping lives while it is read.
        let rows = unsafe {
            let context = &surface.context;
            let target = context
                .CreateBitmap(whole, None, 0, &properties(D2D1_BITMAP_OPTIONS_TARGET))
                .expect("target");
            context.SetTarget(&target);
            context.BeginDraw();
            surface
                .compose(&scaled, size, [0, 0], &view)
                .expect("composed");
            context.EndDraw(None, None).expect("end");
            context.SetTarget(None);
            let options = D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
            let copy = context
                .CreateBitmap(whole, None, 0, &properties(options))
                .expect("copy");
            copy.CopyFromBitmap(None, &target, None).expect("copied");
            let map = copy.Map(D2D1_MAP_OPTIONS_READ).expect("map");
            let row = |y: usize| {
                let start = map.bits.add(y * map.pitch as usize).cast::<u16>();
                std::slice::from_raw_parts(start, 64 * 4).to_vec()
            };
            let rows: Vec<Vec<u16>> = (0..48).map(row).collect();
            copy.Unmap().expect("unmap");
            rows
        };
        let at = |x: usize, y: usize| [0, 1, 2, 3].map(|i| half_to_f32(rows[y][x * 4 + i]));
        let near = |a: [f32; 4], b: [f32; 4]| {
            let off = (0..4).map(|i| (a[i] - b[i]).abs()).fold(0., f32::max);
            assert!(off < 0.03 * white, "{a:?} is not {b:?}");
        };
        near(at(32, 40), [4. * white, 2. * white, white, 1.]);
        near(at(16, 16), [0.; 4]);
        near(at(48, 16), [2. * white, white, 0.5 * white, 0.5]);
        drop((photo, scaled));
        let offscreen = View {
            photo: [80., 0., 64., 48.],
            ..view.clone()
        };
        surface.draw(&offscreen).expect("off screen");
        assert!(surface.swap_chain.is_none() && surface.photo.is_some());
        surface.draw(&view).expect("back on screen");
        assert!(surface.swap_chain.is_some());
        surface.hide().expect("hidden");
        assert!(
            surface.photo.is_none() && surface.scaled.is_none() && surface.swap_chain.is_none()
        );
        drop(surface);
        // SAFETY: made by this thread above.
        unsafe { DestroyWindow(hwnd) }.expect("destroyed");
    }

    /// Runs on whatever the machine has. Without a graphics card there is no surface, and the
    /// app shows SDR.
    #[test]
    fn a_window_without_hdr_has_no_headroom() {
        let headroom = Surface::headroom(0);
        assert!(headroom >= 1. && headroom.is_finite(), "{headroom}");
    }
}
