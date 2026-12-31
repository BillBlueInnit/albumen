//! Shows a photo brighter than the white of the interface (Extended Dynamic Range).
//!
//! The toolkit draws with 8 bits, so the photo gets a layer of its own above the content of the
//! window. Where the controls are, its mask lets them through. The values are linear light in
//! which 1 is the white of the interface, just like the system counts them. All of this belongs
//! to the main thread. See
//! <https://developer.apple.com/documentation/metal/displaying-hdr-content-in-a-metal-layer>.

use std::marker::PhantomData;

use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{NSApplication, NSView};
use objc2_core_foundation::{CFData, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapInfo, CGColor, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGImageComponentInfo, CGMutablePath,
    kCGColorSpaceExtendedLinearSRGB,
};
use objc2_quartz_core::{CALayer, CAShapeLayer, CATransaction, kCAFillRuleEvenOdd};
use raw_window_handle::RawWindowHandle;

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

fn view_of(handle: RawWindowHandle) -> Option<Retained<NSView>> {
    let RawWindowHandle::AppKit(handle) = handle else {
        return None;
    };
    // A raw handle can outlive the borrow that supplied it. Only compare its address.
    // Take the strong reference from a live AppKit window, including embedded views.
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    for window in app.windows().iter() {
        let Some(root) = window.contentView() else {
            continue;
        };
        let mut views = vec![root];
        while let Some(view) = views.pop() {
            if Retained::as_ptr(&view).cast() == handle.ns_view.as_ptr().cast_const() {
                return Some(view);
            }
            views.extend(view.subviews().iter());
        }
    }
    None
}

/// Layers with ordinary contents can do this since macOS 14.
fn can_be_bright(layer: &CALayer) -> bool {
    layer.respondsToSelector(sel!(setWantsExtendedDynamicRangeContent:))
}

fn fits_rgba(width: usize, height: usize, samples: usize) -> bool {
    samples != 0 && width.checked_mul(height).and_then(|n| n.checked_mul(4)) == Some(samples)
}

pub struct Surface {
    view: Retained<NSView>,
    /// Fills the window and has the mask.
    window: Retained<CALayer>,
    photo: Retained<CALayer>,
    _main_thread: PhantomData<*mut ()>,
}

impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Surface").finish_non_exhaustive()
    }
}

impl Surface {
    /// How many times brighter than the white of the interface the screen of this window gets.
    /// 1 without HDR, and on any other than the main thread.
    pub fn headroom(handle: RawWindowHandle) -> f32 {
        let Some(screen) = view_of(handle).and_then(|view| view.window()?.screen()) else {
            return 1.;
        };
        // The value at this moment only rises once something bright is shown.
        if can_be_bright(&CALayer::new()) {
            (screen.maximumPotentialExtendedDynamicRangeColorComponentValue() as f32).max(1.)
        } else {
            1.
        }
    }

    pub fn new(handle: RawWindowHandle) -> Option<Self> {
        let view = view_of(handle)?;
        let (window, photo) = (CALayer::new(), CALayer::new());
        if !can_be_bright(&photo) {
            return None;
        }
        #[expect(deprecated, reason = "the one that replaces it needs macOS 26")]
        photo.setWantsExtendedDynamicRangeContent(true);
        window.setMasksToBounds(true);
        window.setZPosition(1.);
        window.addSublayer(&photo);
        Some(Self {
            view,
            window,
            photo,
            _main_thread: PhantomData,
        })
    }

    /// Takes linear RGBA in half floats with the primaries of sRGB, in which 1 is the white of
    /// the interface. Returns `false` if the system cannot use it.
    pub fn set_photo(&mut self, width: u32, height: u32, pixels: &[u16]) -> bool {
        let (width, height) = (width as usize, height as usize);
        if !fits_rgba(width, height, pixels.len()) {
            return false;
        }
        let bytes: Vec<u8> = pixels.iter().flat_map(|half| half.to_le_bytes()).collect();
        let info = CGBitmapInfo(
            CGImageAlphaInfo::NoneSkipLast.0
                | CGImageComponentInfo::Float.0
                | CGImageByteOrderInfo::Order16Little.0,
        );
        let Some(provider) = CGDataProvider::with_cf_data(Some(&CFData::from_bytes(&bytes))) else {
            return false;
        };
        // SAFETY: a constant of the framework.
        let Some(space) = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceExtendedLinearSRGB }))
        else {
            return false;
        };
        // SAFETY: the provider holds `height` rows of `width * 8` bytes and keeps its own
        // reference to them. There is no decode array.
        let image = unsafe {
            CGImage::new(
                width,
                height,
                16,
                64,
                width * 8,
                Some(&space),
                info,
                Some(&provider),
                std::ptr::null(),
                true,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        };
        let Some(image) = image else {
            return false;
        };
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        // SAFETY: images are what a layer expects here, and it keeps its own reference.
        unsafe { self.photo.setContents(Some(image.as_ref())) };
        CATransaction::commit();
        true
    }

    /// Shows the photo in its place. Everything beside it lets the window through.
    pub fn draw(&mut self, view: &View) {
        CATransaction::begin();
        // Every step comes from the app. The system would add its own movement in between.
        CATransaction::setDisableActions(true);
        let Some(parent) = self.view.layer() else {
            self.window.removeFromSuperlayer();
            CATransaction::commit();
            return;
        };
        let scale = self.view.window().map_or(1., |w| w.backingScaleFactor());
        let bounds = self.view.bounds();
        let height = bounds.size.height;
        // The layer of a view that counts from the top does so as well.
        let from_top = parent.isGeometryFlipped();
        let place = |[x, y, w, h]: [f32; 4]| {
            let [x, y, w, h] = [x, y, w, h].map(|v| f64::from(v) / scale);
            let y = if from_top { y } else { height - y - h };
            CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
        };
        self.window.setFrame(bounds);
        self.window.setOpacity(view.strength.clamp(0., 1.));
        self.photo.setFrame(place(view.photo));

        let black = CGColor::new_generic_gray(0., 1.);
        let path = CGMutablePath::new();
        // SAFETY: the path is live, and there is no transform.
        unsafe { CGMutablePath::add_rect(Some(&path), std::ptr::null(), bounds) };
        let mask = CALayer::new();
        mask.setFrame(bounds);
        for &(rect, radius, opacity) in &view.cutouts {
            let rect = place(rect);
            let limit = rect.size.width.min(rect.size.height) / 2.;
            let radius = (f64::from(radius) / scale).clamp(0., limit.max(0.));
            // SAFETY: as above, and the radius fits into the rectangle.
            unsafe {
                CGMutablePath::add_rounded_rect(
                    Some(&path),
                    std::ptr::null(),
                    rect,
                    radius,
                    radius,
                );
            }
            // As much of the photo as the control lets through while it fades.
            let rest = CALayer::new();
            rest.setFrame(rect);
            rest.setCornerRadius(radius);
            rest.setBackgroundColor(Some(&black));
            rest.setOpacity(1. - opacity.clamp(0., 1.));
            mask.addSublayer(&rest);
        }
        // Counted twice is outside, so the controls are holes. They never overlap.
        let around = CAShapeLayer::new();
        around.setFrame(bounds);
        around.setPath(Some(&path));
        // SAFETY: a constant of the framework.
        around.setFillRule(unsafe { kCAFillRuleEvenOdd });
        mask.addSublayer(&around);
        // SAFETY: the mask is new, so it is part of no other tree.
        unsafe { self.window.setMask(Some(&mask)) };
        // AppKit may have replaced the view's backing layer since the previous draw.
        if self
            .window
            .superlayer()
            .is_none_or(|old| !std::ptr::eq(&*old, &*parent))
        {
            self.window.removeFromSuperlayer();
            parent.addSublayer(&self.window);
        }
        CATransaction::commit();
    }

    /// Takes the photo off the window and gives its memory back.
    pub fn hide(&mut self) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.window.removeFromSuperlayer();
        // SAFETY: a layer without contents shows nothing.
        unsafe { self.photo.setContents(None) };
        CATransaction::commit();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.hide();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_the_whole_rgba_buffer_before_calling_core_graphics() {
        assert!(fits_rgba(3, 2, 24));
        assert!(!fits_rgba(3, 2, 23));
        assert!(!fits_rgba(0, 2, 0));
        assert!(!fits_rgba(1 << 31, 1 << 31, 0));
        assert!(!fits_rgba((1 << 31) + 1, (1 << 31) + 1, (1 << 34) + 4));
    }

    /// Tests run on other threads, where nothing here may touch the interface.
    #[test]
    fn without_a_window_there_is_no_surface() {
        let handle = RawWindowHandle::Web(raw_window_handle::WebWindowHandle::new(1));
        assert_eq!(Surface::headroom(handle), 1.);
        assert!(Surface::new(handle).is_none());
    }
}
