//! Makes the window look like one of the system: the content reaches up to the top edge, and
//! the three round buttons lie on it.

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSColor, NSColorSpace, NSToolbar, NSView, NSWindow, NSWindowStyleMask,
    NSWindowTitleVisibility, NSWindowToolbarStyle, NSWorkspace,
};
use raw_window_handle::RawWindowHandle;

/// Call this on the main thread once the window exists. Returns `false` if it is no window
/// of the system.
pub fn use_unified_title_bar(handle: RawWindowHandle) -> bool {
    let (Some(main), Some(window)) = (MainThreadMarker::new(), window(handle)) else {
        return false;
    };
    window.setStyleMask(window.styleMask() | NSWindowStyleMask::FullSizeContentView);
    window.setTitlebarAppearsTransparent(true);
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    // An empty toolbar gives the title bar the height that the buttons are centered in.
    let toolbar = NSToolbar::init(NSToolbar::alloc(main));
    window.setToolbar(Some(&toolbar));
    window.setToolbarStyle(NSWindowToolbarStyle::Unified);
    true
}

fn window(handle: RawWindowHandle) -> Option<Retained<NSWindow>> {
    let RawWindowHandle::AppKit(handle) = handle else {
        return None;
    };
    // SAFETY: the handle of a live window points to its view, and this is the main thread.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    view.window()
}

/// The system settings that an app should follow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Appearance {
    pub is_dark: bool,
    pub reduced_motion: bool,
    /// As sRGB.
    pub accent: Option<[u8; 3]>,
}

/// Returns `None` on any other than the main thread.
pub fn appearance() -> Option<Appearance> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    let name = app.effectiveAppearance().name().to_string();
    Some(Appearance {
        // There are several, for example one with more contrast.
        is_dark: name.contains("Dark"),
        reduced_motion: NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion(),
        accent: accent_color(),
    })
}

fn accent_color() -> Option<[u8; 3]> {
    let color = NSColor::controlAccentColor();
    let color = color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    let byte = |part: f64| (part.clamp(0., 1.) * 255.).round() as u8;
    Some([
        byte(color.redComponent()),
        byte(color.greenComponent()),
        byte(color.blueComponent()),
    ])
}
