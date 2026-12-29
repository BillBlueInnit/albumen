//! Reuse a GPU render target and a CPU-readable staging texture for a movie.
use windows::Win32::Foundation::{E_FAIL, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Interface, Result};

use super::Frame;

const MAX_EDGE: u32 = 1920;
const FORMAT: u32 = DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32;

pub(super) struct Graphics {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    surfaces: Option<Surfaces>,
}

struct Surfaces {
    width: u32,
    height: u32,
    render: ID3D11Texture2D,
    staging: ID3D11Texture2D,
}

impl Graphics {
    pub(super) fn new(
        attrs: &IMFAttributes,
        manager: &IMFDXGIDeviceManager,
        token: u32,
    ) -> Result<Self> {
        let create = |driver, flags| {
            let (mut device, mut context) = (None, None);
            // SAFETY: Default adapter, driver, and feature levels. The typed
            // output slots live through the call and own successful results.
            unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    Default::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
            }
            Ok::<_, windows::core::Error>((device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?))
        };
        let (device, context) = create(
            D3D_DRIVER_TYPE_HARDWARE,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        )
        .or_else(|_| create(D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT))?;
        // SAFETY: Enable synchronization before sharing this device with MF
        // worker threads. The token is paired with this manager at creation.
        unsafe {
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            manager.ResetDevice(&device, token)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, manager)?;
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, FORMAT)?;
        }
        Ok(Self {
            device,
            context,
            surfaces: None,
        })
    }

    pub(super) fn next_frame(&mut self, engine: &IMFMediaEngine) -> Result<Option<Frame>> {
        let mut pts = 0;
        // SAFETY: The frame-server engine is live. Use the ABI directly because
        // the generated Result<i64> collapses S_FALSE (no new frame) into S_OK.
        let tick = unsafe { (engine.vtable().OnVideoStreamTick)(engine.as_raw(), &mut pts) };
        tick.ok()?;
        if tick != S_OK {
            return Ok(None);
        }
        let (mut width, mut height) = (0, 0);
        // SAFETY: The engine has a frame, and both out pointers are writable.
        unsafe { engine.GetNativeVideoSize(Some(&mut width), Some(&mut height))? };
        if width == 0 || height == 0 {
            return Err(E_FAIL.into());
        }
        let (width, height) = crate::wic::compute_scaled_size(width, height, Some(MAX_EDGE));
        if let Some(pair) = &self.surfaces
            && (pair.width, pair.height) == (width, height)
        {
            return pair.read(engine, &self.context).map(Some);
        }
        let pair = Surfaces::new(&self.device, width, height)?;
        let frame = pair.read(engine, &self.context)?;
        self.surfaces = Some(pair);
        Ok(Some(frame))
    }
}

impl Surfaces {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let (mut render, mut staging) = (None, None);
        // SAFETY: Both descriptors specify one bounded single-sample texture,
        // with no initial data, and the output slots are valid for the calls.
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut render))?;
            device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        }
        Ok(Self {
            width,
            height,
            render: render.ok_or(E_FAIL)?,
            staging: staging.ok_or(E_FAIL)?,
        })
    }

    fn read(&self, engine: &IMFMediaEngine, context: &ID3D11DeviceContext) -> Result<Frame> {
        let dst = RECT {
            right: self.width as i32,
            bottom: self.height as i32,
            ..Default::default()
        };
        let src = MFVideoNormalizedRect {
            left: 0.,
            top: 0.,
            right: 1.,
            bottom: 1.,
        };
        let border = MFARGB {
            rgbAlpha: 255,
            ..Default::default()
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let row = self.width as usize * 4;
        let mut rgba = Vec::with_capacity(row * self.height as usize);
        // SAFETY: Both surfaces are owned by this context's device, identical
        // in format and extent. Map waits for CopyResource. Only valid pixels
        // are copied, skipping any uninitialized row padding, before Unmap.
        unsafe {
            engine.TransferVideoFrame(&self.render, Some(&src), &dst, Some(&border))?;
            context.CopyResource(&self.staging, &self.render);
            context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            if !mapped.pData.is_null() && pitch >= row {
                for y in 0..self.height as usize {
                    let start = mapped.pData.cast::<u8>().add(y * pitch);
                    rgba.extend_from_slice(std::slice::from_raw_parts(start, row));
                }
            }
            context.Unmap(&self.staging, 0);
        }
        if rgba.is_empty() {
            return Err(E_FAIL.into());
        }
        Ok(Frame {
            width: self.width,
            height: self.height,
            rgba,
        })
    }
}
