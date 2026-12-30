//! CoreVideo buffers may have padding. Only copy actual BGRA pixels
//! while the read-only lock is held, with a bounded display resolution.
use super::{Frame, invalid};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA,
};

struct Lock<'a>(&'a CVPixelBuffer);
impl Drop for Lock<'_> {
    fn drop(&mut self) {
        // SAFETY: paired with the successful read lock below.
        unsafe {
            CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly);
        }
    }
}

pub(super) fn read(pixel: &CVPixelBuffer) -> std::io::Result<Frame> {
    let w = CVPixelBufferGetWidth(pixel);
    let h = CVPixelBufferGetHeight(pixel);
    if w == 0
        || h == 0
        || w.max(h) > 16384
        || CVPixelBufferGetPixelFormatType(pixel) != kCVPixelFormatType_32BGRA
    {
        return Err(invalid());
    }
    // SAFETY: a live, retained buffer from AVPlayerItemVideoOutput.
    if unsafe { CVPixelBufferLockBaseAddress(pixel, CVPixelBufferLockFlags::ReadOnly) } != 0 {
        return Err(invalid());
    }
    let _lock = Lock(pixel);
    let base = CVPixelBufferGetBaseAddress(pixel).cast::<u8>();
    let stride = CVPixelBufferGetBytesPerRow(pixel);
    if base.is_null() || stride < w * 4 || stride > 256 * 1024 * 1024 / h {
        return Err(invalid());
    }
    let step = w.max(h).div_ceil(2048);
    let width = w.div_ceil(step);
    let height = h.div_ceil(step);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in (0..h).step_by(step) {
        // SAFETY: BGRA is packed, non-planar; the lock keeps each row
        // readable. Skip trailing padding as it may be uninitialized.
        let row = unsafe { std::slice::from_raw_parts(base.add(y * stride), w * 4) };
        for p in row.as_chunks::<4>().0.iter().step_by(step) {
            rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
    }
    Ok(Frame {
        width: width as u32,
        height: height as u32,
        rgba,
    })
}
