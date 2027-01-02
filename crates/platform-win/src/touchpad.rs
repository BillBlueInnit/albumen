//! Tells whether scrolling comes from fingers on a touchpad or from a wheel.
//!
//! Windows sends the same message for both. The size of a step is no evidence, because mice
//! with a fine wheel send small ones and some touchpads whole ones. A precision touchpad
//! reports its contacts as raw input, though, and only while it is touched. So scrolling
//! that starts with fingers on the touchpad is theirs, and stays so while it runs out.
//!
//! Raw input goes to the window in front and stops with it, so nothing is watched while
//! another program is used. Without a precision touchpad the answer stays open.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Wheel,
    Fingers,
}

#[derive(Debug, Default)]
struct Tracker {
    touched: Option<Instant>,
    /// What scrolled last. Its messages follow each other closely.
    run: Option<(Source, Instant)>,
}

impl Tracker {
    /// A touchpad reports more than a hundred times per second.
    const TOUCH_LASTS: Duration = Duration::from_millis(120);
    const RUN_LASTS: Duration = Duration::from_millis(150);

    const fn new() -> Self {
        Self {
            touched: None,
            run: None,
        }
    }

    fn touch(&mut self, now: Instant) {
        self.touched = Some(now);
    }

    /// `hears` is whether a touchpad would have been noticed.
    fn fingers_down(&self, now: Instant) -> bool {
        self.touched
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(50))
    }

    fn scroll(&mut self, hears: bool, now: Instant) -> Option<Source> {
        let since = |at: Instant| now.saturating_duration_since(at);
        let running = self
            .run
            .filter(|(_, at)| since(*at) < Self::RUN_LASTS)
            .map(|(source, _)| source);
        let is_touched = self.touched.is_some_and(|at| since(at) < Self::TOUCH_LASTS);
        let source = match running {
            // It rolls out after the fingers have left, and a palm does not stop a wheel.
            Some(source) => Some(source),
            None if is_touched => Some(Source::Fingers),
            None => hears.then_some(Source::Wheel),
        };
        self.run = source.map(|source| (source, now));
        source
    }
}

#[cfg(windows)]
pub use native::{fingers_down, scroll_source};
#[cfg(windows)]
pub(crate) use native::{listen, on_message, unlisten};

/// There is nothing to ask here.
#[cfg(not(windows))]
pub fn scroll_source() -> Option<Source> {
    None
}

/// Whether a precision touchpad still reports contacts. Other systems say no.
#[cfg(not(windows))]
pub fn fingers_down() -> bool {
    false
}

#[cfg(windows)]
mod native {
    use std::cell::{Cell, RefCell};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::Input::{
        GetRawInputData, GetRawInputDeviceInfoW, GetRawInputDeviceList, HRAWINPUT, RAWINPUTDEVICE,
        RAWINPUTDEVICELIST, RAWINPUTHEADER, RID_DEVICE_INFO, RID_HEADER, RIDEV_DEVNOTIFY,
        RIDEV_REMOVE, RIDI_DEVICEINFO, RIM_TYPEHID, RegisterRawInputDevices,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_MOUSEHWHEEL, WM_MOUSEWHEEL,
    };

    use super::{Source, Tracker};

    /// Digitizers, and the touchpads among them, in the usage tables of USB HID.
    const DIGITIZERS: u16 = 0x0d;
    const TOUCHPAD: u16 = 0x05;
    /// The window gets the scrolling right after the message.
    const ANSWER_LASTS: Duration = Duration::from_millis(50);

    thread_local! {
        static TRACKER: RefCell<Tracker> = const { RefCell::new(Tracker::new()) };
        static HAS_TOUCHPAD: Cell<bool> = const { Cell::new(false) };
        static ANSWER: Cell<Option<(Source, Instant)>> = const { Cell::new(None) };
    }

    /// Contacts were reported a moment ago, so the fingers are still on the pad.
    pub fn fingers_down() -> bool {
        TRACKER.with_borrow(|tracker| tracker.fingers_down(Instant::now()))
    }

    /// What the scrolling that is handled right now comes from. For the thread of the window.
    pub fn scroll_source() -> Option<Source> {
        ANSWER
            .get()
            .filter(|(_, at)| at.elapsed() < ANSWER_LASTS)
            .map(|(source, _)| source)
    }

    /// Asks for the contacts on touchpads while `hwnd` is in front.
    pub(crate) fn listen(hwnd: HWND) {
        let device = RAWINPUTDEVICE {
            usUsagePage: DIGITIZERS,
            usUsage: TOUCHPAD,
            dwFlags: RIDEV_DEVNOTIFY,
            hwndTarget: hwnd,
        };
        // SAFETY: one complete entry with its own size, for a live window of this thread.
        let listens =
            unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) };
        HAS_TOUCHPAD.set(listens.is_ok() && has_touchpad());
    }

    pub(crate) fn unlisten() {
        let device = RAWINPUTDEVICE {
            usUsagePage: DIGITIZERS,
            usUsage: TOUCHPAD,
            dwFlags: RIDEV_REMOVE,
            // Removing needs no window.
            hwndTarget: HWND::default(),
        };
        // SAFETY: one complete entry with its own size.
        let _ = unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) };
        HAS_TOUCHPAD.set(false);
    }

    /// Looks at a message before the window gets it. It never takes one away.
    pub(crate) fn on_message(hwnd: HWND, message: u32, lparam: LPARAM) {
        match message {
            WM_INPUT if is_contact(lparam) => {
                TRACKER.with_borrow_mut(|tracker| tracker.touch(Instant::now()));
            }
            WM_INPUT_DEVICE_CHANGE => HAS_TOUCHPAD.set(has_touchpad()),
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                // A window behind another one can be scrolled as well, but hears no contacts.
                // SAFETY: the function has no preconditions.
                let is_front = unsafe { GetForegroundWindow() } == hwnd;
                let hears = is_front && HAS_TOUCHPAD.get();
                let now = Instant::now();
                let source = TRACKER.with_borrow_mut(|tracker| tracker.scroll(hears, now));
                ANSWER.set(source.map(|source| (source, now)));
            }
            _ => {}
        }
    }

    /// Mice and keyboards that the toolkit asked for arrive in the same way.
    fn is_contact(lparam: LPARAM) -> bool {
        let mut header = RAWINPUTHEADER::default();
        let mut size = size_of::<RAWINPUTHEADER>() as u32;
        // SAFETY: `lparam` is the handle of the message that is handled right now. The buffer
        // is as large as `size` says and only lives through the call.
        let read = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as *mut _),
                RID_HEADER,
                Some((&raw mut header).cast()),
                &raw mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        read == size_of::<RAWINPUTHEADER>() as u32 && header.dwType == RIM_TYPEHID.0
    }

    fn has_touchpad() -> bool {
        let entry = size_of::<RAWINPUTDEVICELIST>() as u32;
        let mut count = 0;
        // SAFETY: without a buffer, only the number of devices is written.
        if unsafe { GetRawInputDeviceList(None, &raw mut count, entry) } == u32::MAX || count == 0 {
            return false;
        }
        let mut devices = vec![RAWINPUTDEVICELIST::default(); count as usize];
        // SAFETY: the buffer has room for `count` entries of the given size.
        let written =
            unsafe { GetRawInputDeviceList(Some(devices.as_mut_ptr()), &raw mut count, entry) };
        if written == u32::MAX {
            return false;
        }
        devices.truncate(written as usize);
        devices
            .iter()
            .filter(|device| device.dwType == RIM_TYPEHID)
            .any(is_touchpad)
    }

    fn is_touchpad(device: &RAWINPUTDEVICELIST) -> bool {
        let mut info = RID_DEVICE_INFO {
            cbSize: size_of::<RID_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        let mut size = info.cbSize;
        // SAFETY: the buffer is a structure of the size that it and `size` name.
        let read = unsafe {
            GetRawInputDeviceInfoW(
                Some(device.hDevice),
                RIDI_DEVICEINFO,
                Some((&raw mut info).cast()),
                &raw mut size,
            )
        };
        if read == u32::MAX || read == 0 || info.dwType != RIM_TYPEHID {
            return false;
        }
        // SAFETY: `dwType` says that this member of the union was written.
        let hid = unsafe { info.Anonymous.hid };
        hid.usUsagePage == DIGITIZERS && hid.usUsage == TOUCHPAD
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE,
        };
        use windows::core::w;

        #[test]
        fn listening_and_foreign_messages_do_no_harm() {
            // SAFETY: STATIC is predefined. The window is made and destroyed on this thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!(""),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .expect("test window");
            listen(hwnd);
            on_message(hwnd, WM_INPUT_DEVICE_CHANGE, LPARAM(0));
            // No handle of raw input is no contact.
            on_message(hwnd, WM_INPUT, LPARAM(0));
            on_message(hwnd, WM_MOUSEWHEEL, LPARAM(0));
            // This window is never in front, so nobody can tell.
            assert_eq!(scroll_source(), None);
            unlisten();
            // SAFETY: made above and not used again.
            unsafe { DestroyWindow(hwnd) }.expect("destroy window");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn scrolling_belongs_to_the_fingers_until_it_has_run_out() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        for i in 0..10 {
            tracker.touch(start + ms(i * 8));
            assert_eq!(
                tracker.scroll(true, start + ms(i * 8 + 2)),
                Some(Source::Fingers)
            );
        }
        // The fingers have left, and Windows lets the scrolling run out for two seconds.
        for i in 0..130 {
            let now = start + ms(80 + i * 16);
            assert_eq!(tracker.scroll(true, now), Some(Source::Fingers), "{i}");
        }
        assert_eq!(tracker.scroll(true, start + ms(3000)), Some(Source::Wheel));
    }

    #[test]
    fn a_palm_on_the_touchpad_does_not_take_over_a_wheel() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        assert_eq!(tracker.scroll(true, start), Some(Source::Wheel));
        tracker.touch(start + ms(50));
        assert_eq!(tracker.scroll(true, start + ms(60)), Some(Source::Wheel));
        tracker.touch(start + ms(400));
        assert_eq!(tracker.scroll(true, start + ms(410)), Some(Source::Fingers));
    }

    #[test]
    fn without_a_touchpad_the_answer_stays_open() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        assert_eq!(tracker.scroll(false, start), None);
        assert_eq!(tracker.scroll(false, start + ms(10)), None);
    }
}
