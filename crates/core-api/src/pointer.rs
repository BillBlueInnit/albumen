//! Fingers on a touchpad and the wheel of a mouse, which the toolkit reports in the same way.
#![forbid(unsafe_code)]

/// What scrolling comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollSource {
    Wheel,
    Touchpad,
    /// The system does not tell, so the size of the steps has to do.
    #[default]
    Unknown,
}

/// What the toolkit leaves out about a touchpad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TouchpadEvent {
    /// How much larger than before, around a place in the window in logical pixels.
    Pinch {
        factor: f32,
        x: f32,
        y: f32,
    },
    PinchEnded,
    /// The fingers left it after scrolling, and nothing lets the movement run out.
    Lifted,
    /// Fingers came to rest on it.
    Rested,
}

/// Whether a precision touchpad still reports fingers on it. False where that is unknown.
pub fn fingers_on_touchpad() -> bool {
    #[cfg(windows)]
    {
        albumen_platform_win::touchpad::fingers_down()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Windows keeps sending touchpad scrolling after the fingers leave. Other systems say no.
pub fn touchpad_coasting() -> bool {
    scroll_source() == ScrollSource::Touchpad && !fingers_on_touchpad() && cfg!(windows)
}

/// Fingers are still on the pad. False where the system does not say.
pub fn touchpad_held() -> bool {
    fingers_on_touchpad()
}

/// What the scrolling that is handled right now comes from. For the thread of the window.
pub fn scroll_source() -> ScrollSource {
    #[cfg(windows)]
    {
        use albumen_platform_win::touchpad::{Source, scroll_source};
        match scroll_source() {
            Some(Source::Wheel) => ScrollSource::Wheel,
            Some(Source::Fingers) => ScrollSource::Touchpad,
            None => ScrollSource::Unknown,
        }
    }
    #[cfg(target_os = "linux")]
    {
        use albumen_platform_linux::touchpad::{Source, scroll_source};
        match scroll_source() {
            Some(Source::Wheel) => ScrollSource::Wheel,
            Some(Source::Fingers) => ScrollSource::Touchpad,
            None => ScrollSource::Unknown,
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    ScrollSource::Unknown
}

/// Listens to the touchpad until it is dropped, which has to happen before the window closes.
#[derive(Debug)]
pub struct TouchpadListener {
    #[cfg(target_os = "linux")]
    _listener: albumen_platform_linux::touchpad::Listener,
}

/// Starts to listen where the toolkit leaves something out, which is on Wayland. Windows turns
/// a pinch into scrolling with Ctrl, macOS has one of its own, and both let scrolling run out
/// by themselves. `on_event` runs on another thread.
#[cfg(target_os = "linux")]
pub fn listen_to_touchpad(
    window: &impl raw_window_handle::HasDisplayHandle,
    on_event: impl Fn(TouchpadEvent) + Send + 'static,
) -> Option<TouchpadListener> {
    use albumen_platform_linux::touchpad::{Event, listen};
    let listener = listen(window, move |event| {
        on_event(match event {
            Event::Pinch { factor, x, y } => TouchpadEvent::Pinch { factor, x, y },
            Event::PinchEnded => TouchpadEvent::PinchEnded,
            Event::Lifted => TouchpadEvent::Lifted,
            Event::Rested => TouchpadEvent::Rested,
        });
    })?;
    Some(TouchpadListener {
        _listener: listener,
    })
}

/// Everything arrives through the toolkit here.
#[cfg(not(target_os = "linux"))]
pub fn listen_to_touchpad<W>(
    _window: &W,
    _on_event: impl Fn(TouchpadEvent) + Send + 'static,
) -> Option<TouchpadListener> {
    None
}
