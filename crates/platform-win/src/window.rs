//! DWM dark title bar, Mica backdrop, accent color, and live theme/HC listener
//! (M1 WP1, ADR 0015, ADR 0022).
//!
//! Uses `SetWindowSubclass` with subclass ID `0x414C_4257` (`"ALBW"`), strictly
//! distinct from `slint-borderless`'s `0x534C_4652`, forwarding unhandled messages
//! to `DefSubclassProc`. All public items are safe; `unsafe` stays private and
//! documented with `// SAFETY:` comments.

use std::fmt;
use std::marker::PhantomData;

/// Called only while an inactive preview target is under the pointer. Return no
/// sample if another window owns or covers that point, including click-through
/// overlays that WindowFromPoint alone can miss. Never capture or consume input.
#[cfg(windows)]
pub fn inactive_hover_space(handle: isize, x: i32, y: i32) -> Option<bool> {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SPACE};
    use windows::Win32::UI::WindowsAndMessaging::{
        GW_HWNDPREV, GetCursorPos, GetForegroundWindow, GetWindow, GetWindowRect, IsIconic,
        IsWindowVisible, WindowFromPoint,
    };
    let hwnd = HWND(handle as *mut _);
    let mut point = POINT::default();
    // SAFETY: the OS validates the window handles. All out parameters point
    // to live local values. Query only the down bit of the Space key.
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.0.is_null()
            || foreground == hwnd
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || GetCursorPos(&mut point).is_err()
            || WindowFromPoint(point) != hwnd
        {
            return None;
        }
        let mut above = hwnd;
        // Walking the stacking order is conservative for transparent and shaped
        // windows. Fail closed if the order keeps changing.
        for _ in 0..128 {
            let Ok(next) = GetWindow(above, GW_HWNDPREV) else {
                ScreenToClient(hwnd, &raw mut point)
                    .as_bool()
                    .then_some(())?;
                if point.x.abs_diff(x) > 1 || point.y.abs_diff(y) > 1 {
                    return None;
                }
                return Some(GetAsyncKeyState(i32::from(VK_SPACE.0)) < 0);
            };
            above = next;
            if IsWindowVisible(above).as_bool() && !IsIconic(above).as_bool() {
                let mut rect = RECT::default();
                GetWindowRect(above, &mut rect).ok()?;
                if (rect.left..rect.right).contains(&point.x)
                    && (rect.top..rect.bottom).contains(&point.y)
                {
                    return None;
                }
            }
        }
    }
    None
}

/// Win32 subclass ID owned by Albumen (`"ALBW"`), kept distinct from
/// `slint-borderless`'s `0x534C_4652`.
pub const THEME_SUBCLASS_ID: usize = 0x414C_4257;

/// First Windows 11 22H2 build supporting `DWMWA_SYSTEMBACKDROP_TYPE` / Mica.
pub const WIN11_MICA_MIN_BUILD: u32 = 22_621;

/// Raw Windows High Contrast system colors (`COLOR_*` indices converted to RGBA8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsHighContrastColors {
    pub window: [u8; 4],
    pub window_text: [u8; 4],
    pub highlight: [u8; 4],
    pub highlight_text: [u8; 4],
    pub button_face: [u8; 4],
    pub button_text: [u8; 4],
    pub gray_text: [u8; 4],
    pub hotlight: [u8; 4],
}

/// Snapshot of live OS appearance and accessibility settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OsAppearance {
    pub is_dark: bool,
    pub high_contrast: bool,
    pub accent_rgba: Option<[u8; 4]>,
    pub reduced_motion: bool,
    pub transparency_enabled: bool,
    pub high_contrast_colors: Option<OsHighContrastColors>,
}

/// Outcome of applying DWM dark title bar and optional Mica backdrop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChromeApplyStatus {
    pub dark_mode_applied: bool,
    pub mica_active: bool,
    pub build_number: u32,
}

/// Converts a Win32 `REG_DWORD` DWM `AccentColor` (`0xAABBGGRR`) to RGBA8.
///
/// Windows sometimes writes `0x00` in the alpha byte; treat zero alpha as opaque.
pub const fn abgr_to_rgba(abgr: u32) -> [u8; 4] {
    let r = (abgr & 0xFF) as u8;
    let g = ((abgr >> 8) & 0xFF) as u8;
    let b = ((abgr >> 16) & 0xFF) as u8;
    let a = ((abgr >> 24) & 0xFF) as u8;
    [r, g, b, if a == 0 { 255 } else { a }]
}

/// Converts a Win32 `REG_DWORD` DWM `ColorizationColor` (`0xAARRGGBB`) to opaque RGBA8.
pub const fn argb_to_rgba(argb: u32) -> [u8; 4] {
    let r = ((argb >> 16) & 0xFF) as u8;
    let g = ((argb >> 8) & 0xFF) as u8;
    let b = (argb & 0xFF) as u8;
    [r, g, b, 255]
}

/// Converts a GDI `COLORREF` (`0x00BBGGRR`) to opaque RGBA8.
pub const fn colorref_to_rgba(colorref: u32) -> [u8; 4] {
    let r = (colorref & 0xFF) as u8;
    let g = ((colorref >> 8) & 0xFF) as u8;
    let b = ((colorref >> 16) & 0xFF) as u8;
    [r, g, b, 255]
}

/// Returns `true` when Win11 Mica should be enabled for the given state.
pub const fn should_enable_mica(
    build_number: u32,
    want_mica: bool,
    high_contrast: bool,
    transparency_enabled: bool,
) -> bool {
    build_number >= WIN11_MICA_MIN_BUILD && want_mica && !high_contrast && transparency_enabled
}

/// Returns `true` if a `WM_SETTINGCHANGE` UTF-16 `lParam` string concerns theme/HC state.
pub fn is_theme_setting_param(name: &str) -> bool {
    name.eq_ignore_ascii_case("ImmersiveColorSet")
        || name.eq_ignore_ascii_case("WindowsThemeElement")
}

/// Windows display language, independent of the user's regional date format.
#[cfg(windows)]
pub fn user_ui_language() -> Option<String> {
    windows_core::link!("kernel32.dll" "system" fn GetUserDefaultUILanguage() -> u16);
    // SAFETY: The system function has no arguments or thread prerequisites.
    locale_name(unsafe { GetUserDefaultUILanguage() })
}

#[cfg(windows)]
fn locale_name(language: u16) -> Option<String> {
    use windows::core::PWSTR;

    windows_core::link!("kernel32.dll" "system" fn LCIDToLocaleName(
        locale: u32, name: PWSTR, capacity: i32, flags: u32
    ) -> i32);
    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    let mut name = [0u16; LOCALE_NAME_MAX_LENGTH];
    // SAFETY: Zero-extending a LANGID gives the default-sort LCID. The
    // writable UTF-16 buffer remains valid for the entire synchronous call.
    let count = unsafe {
        LCIDToLocaleName(
            u32::from(language),
            PWSTR(name.as_mut_ptr()),
            name.len() as i32,
            0,
        )
    };
    // The returned character count includes the terminating NUL.
    if count <= 1 {
        return None;
    }
    String::from_utf16(name.get(..count as usize - 1)?).ok()
}

/// Queries the live OS appearance settings.
#[cfg(windows)]
pub fn query_os_appearance() -> OsAppearance {
    let apps_use_light = read_hkcu_dword(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
        "AppsUseLightTheme",
    );
    let is_dark = apps_use_light == Some(0);

    let transparency_enabled = read_hkcu_dword(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
        "EnableTransparency",
    )
    .is_none_or(|v| v != 0);

    let accent_rgba = read_hkcu_dword("Software\\Microsoft\\Windows\\DWM", "AccentColor")
        .map(abgr_to_rgba)
        .or_else(|| {
            read_hkcu_dword("Software\\Microsoft\\Windows\\DWM", "ColorizationColor")
                .map(argb_to_rgba)
        });

    let high_contrast = query_high_contrast();
    let high_contrast_colors = high_contrast.then(query_high_contrast_colors);
    let reduced_motion = !query_client_area_animations_enabled();

    OsAppearance {
        is_dark,
        high_contrast,
        accent_rgba,
        reduced_motion,
        transparency_enabled,
        high_contrast_colors,
    }
}

/// Non-Windows appearance stub returning light-mode defaults.
#[cfg(not(windows))]
pub fn query_os_appearance() -> OsAppearance {
    OsAppearance {
        transparency_enabled: true,
        ..OsAppearance::default()
    }
}

/// Returns the Windows build number (`0` on non-Windows or if unavailable).
#[cfg(windows)]
pub fn windows_build_number() -> u32 {
    query_rtl_build_number()
        .or_else(|| {
            read_hklm_string(
                "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
                "CurrentBuildNumber",
            )
            .and_then(|s| s.trim().parse::<u32>().ok())
        })
        .unwrap_or(0)
}

/// Non-Windows stub returning `0`.
#[cfg(not(windows))]
pub fn windows_build_number() -> u32 {
    0
}

/// Applies DWM dark title bar and optional Win11 Mica backdrop to an `HWND`.
///
/// Gracefully falls back to solid chrome on Windows 10 22H2, in High Contrast,
/// or when system transparency is disabled (ADR 0015).
#[cfg(windows)]
pub fn apply_window_chrome(
    hwnd: isize,
    is_dark: bool,
    want_mica: bool,
    high_contrast: bool,
    transparency_enabled: bool,
) -> ChromeApplyStatus {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DwmSetWindowAttribute,
    };
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let build_number = windows_build_number();
    if hwnd == 0 {
        return ChromeApplyStatus {
            build_number,
            ..ChromeApplyStatus::default()
        };
    }

    let handle = HWND(hwnd as *mut c_void);
    // SAFETY: `IsWindow` safely validates whether an arbitrary `HWND` value
    // currently identifies a live window.
    if !unsafe { IsWindow(Some(handle)) }.as_bool() {
        return ChromeApplyStatus {
            build_number,
            ..ChromeApplyStatus::default()
        };
    }

    let dark_val: i32 = i32::from(is_dark);
    // SAFETY: `handle` is verified live; `dark_val` is a 4-byte `BOOL`-sized
    // integer matching `DWMWA_USE_IMMERSIVE_DARK_MODE` expectations.
    let dark_mode_applied = unsafe {
        DwmSetWindowAttribute(
            handle,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const i32).cast::<c_void>(),
            size_of::<i32>() as u32,
        )
    }
    .is_ok();

    let mut mica_active = false;
    if build_number >= WIN11_MICA_MIN_BUILD {
        let enable_mica =
            should_enable_mica(build_number, want_mica, high_contrast, transparency_enabled);
        let backdrop: i32 = if enable_mica {
            DWMSBT_MAINWINDOW.0
        } else {
            DWMSBT_NONE.0
        };
        // SAFETY: `handle` is verified live and `backdrop` matches the 4-byte
        // `DWM_SYSTEMBACKDROP_TYPE` ABI for `DWMWA_SYSTEMBACKDROP_TYPE` on Win11 >= 22621.
        let ok = unsafe {
            DwmSetWindowAttribute(
                handle,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&backdrop as *const i32).cast::<c_void>(),
                size_of::<i32>() as u32,
            )
        }
        .is_ok();
        mica_active = ok && enable_mica;
    }

    ChromeApplyStatus {
        dark_mode_applied,
        mica_active,
        build_number,
    }
}

/// Actual drawable client extent in physical pixels for the calling UI thread.
/// A minimized window has no drawable area.
#[cfg(windows)]
pub fn client_size(hwnd: isize) -> Option<(u32, u32)> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

    let mut rect = RECT::default();
    // SAFETY: GetClientRect validates the opaque HWND and writes only the
    // caller-owned RECT. The pointer remains valid until the call returns.
    unsafe { GetClientRect(HWND(hwnd as *mut _), &mut rect).ok()? };
    (rect.right > 0 && rect.bottom > 0).then_some((rect.right as u32, rect.bottom as u32))
}

/// Returns `true` when `hwnd` is currently maximized (`IsZoomed`).
#[cfg(windows)]
pub fn is_window_maximized(hwnd: isize) -> bool {
    use std::ffi::c_void;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsZoomed};

    if hwnd == 0 {
        return false;
    }
    let handle = HWND(hwnd as *mut c_void);
    // SAFETY: `IsWindow` safely validates `handle` before querying `IsZoomed`.
    unsafe { IsWindow(Some(handle)).as_bool() && IsZoomed(handle).as_bool() }
}

/// Non-Windows stub returning `false`.
#[cfg(not(windows))]
pub fn is_window_maximized(_hwnd: isize) -> bool {
    false
}

/// Non-Windows no-op stub.
#[cfg(not(windows))]
pub fn apply_window_chrome(
    _hwnd: isize,
    _is_dark: bool,
    _want_mica: bool,
    _high_contrast: bool,
    _transparency_enabled: bool,
) -> ChromeApplyStatus {
    ChromeApplyStatus::default()
}

/// RAII guard owning the Win32 theme/HC/reduced-motion subclass on an `HWND`.
///
/// `!Send` and `!Sync` because Win32 window subclassing must stay on the UI thread.
pub struct WindowThemeGuard {
    #[cfg(windows)]
    state: std::rc::Rc<win_subclass::SubclassState>,
    _not_send: PhantomData<*mut ()>,
}

impl fmt::Debug for WindowThemeGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowThemeGuard")
            .field("active", &self.is_active())
            .finish()
    }
}

impl WindowThemeGuard {
    /// Installs a `SetWindowSubclass` listener (ID [`THEME_SUBCLASS_ID`]) on `hwnd`.
    ///
    /// Fires `on_change(query_os_appearance())` on `WM_SETTINGCHANGE`
    /// (`ImmersiveColorSet`, `WindowsThemeElement`, `SPI_SETCLIENTAREAANIMATION`),
    /// and `WM_SYSCOLORCHANGE`. Callback panics are caught at the Win32 boundary.
    #[cfg(windows)]
    pub fn attach(hwnd: isize, on_change: impl Fn(OsAppearance) + 'static) -> Option<Self> {
        win_subclass::install(hwnd, Box::new(on_change), None).map(|state| Self {
            state,
            _not_send: PhantomData,
        })
    }

    /// Installs a `SetWindowSubclass` listener that reports both live OS
    /// appearance updates and `WM_SIZE` maximize/restore changes (`IsZoomed`).
    #[cfg(windows)]
    pub fn attach_with_maximize(
        hwnd: isize,
        on_change: impl Fn(OsAppearance) + 'static,
        on_maximized: impl Fn(bool) + 'static,
    ) -> Option<Self> {
        win_subclass::install(hwnd, Box::new(on_change), Some(Box::new(on_maximized))).map(
            |state| Self {
                state,
                _not_send: PhantomData,
            },
        )
    }

    /// Registers a callback fired when the window moves to another monitor
    /// (`WM_MOVE` with a changed `HMONITOR`) or when display configuration or
    /// DPI changes (`WM_DISPLAYCHANGE`, `WM_DPICHANGED`).
    ///
    /// Replaces any previously registered monitor-change callback. Invoked on
    /// the UI thread after `DefSubclassProc` so `MonitorFromWindow` sees the
    /// updated window position.
    #[cfg(windows)]
    pub fn set_on_monitor_change(&self, on_monitor_change: impl Fn() + 'static) {
        self.state
            .on_monitor_change
            .replace(Some(std::rc::Rc::new(on_monitor_change)));
    }

    /// Registers what happens after the window has got the keyboard.
    #[cfg(windows)]
    pub fn set_on_focus(&self, on_focus: impl Fn() + 'static) {
        self.state
            .on_focus
            .replace(Some(std::rc::Rc::new(on_focus)));
    }

    /// Observes top-level activation independently of child keyboard focus.
    #[cfg(windows)]
    pub fn set_on_activation(&self, notify: impl Fn(bool) + 'static) {
        self.state
            .on_activation
            .replace(Some(std::rc::Rc::new(notify)));
    }

    /// Clears any previously registered monitor-change callback.
    #[cfg(windows)]
    pub fn clear_on_monitor_change(&self) {
        self.state.on_monitor_change.replace(None);
    }

    /// Non-Windows stub returning `None`.
    #[cfg(not(windows))]
    pub fn attach(_hwnd: isize, _on_change: impl Fn(OsAppearance) + 'static) -> Option<Self> {
        None
    }

    /// Non-Windows stub returning `None`.
    #[cfg(not(windows))]
    pub fn attach_with_maximize(
        _hwnd: isize,
        _on_change: impl Fn(OsAppearance) + 'static,
        _on_maximized: impl Fn(bool) + 'static,
    ) -> Option<Self> {
        None
    }

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub fn set_on_monitor_change(&self, _on_monitor_change: impl Fn() + 'static) {}

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub fn clear_on_monitor_change(&self) {}

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub fn set_on_focus(&self, _on_focus: impl Fn() + 'static) {}

    /// Returns `true` if the subclass listener is currently installed.
    #[cfg(windows)]
    pub fn is_active(&self) -> bool {
        self.state.installed.get()
    }

    /// Non-Windows stub returning `false`.
    #[cfg(not(windows))]
    pub const fn is_active(&self) -> bool {
        false
    }

    /// In fullscreen the entire window belongs to the viewer, including the
    /// resize borders and the area normally reserved for caption buttons.
    /// Install this guard after the frame subclass so it receives hit tests first.
    #[cfg(windows)]
    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.state.fullscreen.set(fullscreen);
    }

    /// Explicitly removes the subclass listener before dropping the guard.
    #[cfg(windows)]
    pub fn detach(&self) {
        win_subclass::uninstall(&self.state);
    }

    /// Returns `true` when `hwnd` is currently maximized (`IsZoomed`).
    #[cfg(windows)]
    pub fn is_window_maximized(hwnd: isize) -> bool {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsZoomed};

        if hwnd == 0 {
            return false;
        }
        let handle = HWND(hwnd as *mut c_void);
        // SAFETY: `IsWindow` safely validates `handle` before querying `IsZoomed`.
        unsafe { IsWindow(Some(handle)).as_bool() && IsZoomed(handle).as_bool() }
    }

    /// Non-Windows stub returning `false`.
    #[cfg(not(windows))]
    pub fn is_window_maximized(_hwnd: isize) -> bool {
        false
    }

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub fn detach(&self) {}
}

#[cfg(windows)]
impl Drop for WindowThemeGuard {
    fn drop(&mut self) {
        win_subclass::uninstall(&self.state);
    }
}

/// A snap can arrive as SIZE_RESTORED, just like each step of a border drag.
/// Keep the size from the start of a title-bar move until we know which it was.
#[derive(Clone, Copy)]
enum SizeDrag {
    Idle,
    Moving((u32, u32)),
    Border((u32, u32)),
}

#[derive(Clone, Copy)]
enum ResizeEvent {
    Begin,
    Border,
    End,
    Size(u32, u32),
    Minimized,
}

#[derive(Clone, Copy)]
struct ResizeState {
    size: (u32, u32),
    drag: SizeDrag,
    enabled: bool,
    busy: bool,
}

impl ResizeState {
    fn new(size: (u32, u32), setting: Option<&std::ffi::OsStr>) -> Self {
        Self {
            size,
            drag: SizeDrag::Idle,
            enabled: setting != Some(std::ffi::OsStr::new("0")),
            busy: false,
        }
    }

    fn should_paint(self, previous: (u32, u32)) -> bool {
        self.enabled
            && !self.busy
            && matches!(self.drag, SizeDrag::Idle)
            && self.size.0 != 0
            && self.size.1 != 0
            && self.size != previous
    }

    fn request(&mut self, event: ResizeEvent) -> bool {
        match event {
            ResizeEvent::Begin => self.drag = SizeDrag::Moving(self.size),
            ResizeEvent::Border => {
                if let SizeDrag::Moving(start) = self.drag {
                    self.drag = SizeDrag::Border(start);
                }
            }
            ResizeEvent::End => {
                if let SizeDrag::Moving(start) | SizeDrag::Border(start) =
                    std::mem::replace(&mut self.drag, SizeDrag::Idle)
                {
                    return self.should_paint(start);
                }
            }
            ResizeEvent::Size(width, height) => {
                let previous = std::mem::replace(&mut self.size, (width, height));
                return self.should_paint(previous);
            }
            ResizeEvent::Minimized => self.size = (0, 0),
        }
        false
    }
}

#[cfg(windows)]
mod win_subclass {
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        InvalidateRect, MONITOR_DEFAULTTONEAREST, MonitorFromWindow, ScreenToClient, UpdateWindow,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMessagePos, GetWindowThreadProcessId, HTCLIENT, IsIconic, IsWindow, IsWindowVisible,
        IsZoomed, SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED, SPI_SETCLIENTAREAANIMATION,
        WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_KEYDOWN,
        WM_LBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MOUSEMOVE, WM_MOVE, WM_NCDESTROY, WM_NCHITTEST,
        WM_PAINT, WM_SETFOCUS, WM_SETTINGCHANGE, WM_SIZE, WM_SIZING, WM_SYSCOLORCHANGE,
        WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WindowFromPoint,
    };

    use super::{
        OsAppearance, ResizeEvent, ResizeState, THEME_SUBCLASS_ID, is_theme_setting_param,
        query_os_appearance,
    };

    type Activation = Rc<dyn Fn(bool)>;
    const MAX_SETTING_NAME_UNITS: usize = 128;
    /// Belongs to the common controls, which nothing else here needs.
    const WM_MOUSELEAVE: u32 = 0x02A3;

    thread_local! {
        static SUBCLASSED_HWNDS: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    }

    pub(super) struct SubclassState {
        hwnd: isize,
        pub(super) installed: Cell<bool>,
        pub(super) fullscreen: Cell<bool>,
        raw_self: Cell<*const SubclassState>,
        on_change: Box<dyn Fn(OsAppearance)>,
        on_maximized: Option<Box<dyn Fn(bool)>>,
        pub(super) on_monitor_change: RefCell<Option<Rc<dyn Fn()>>>,
        pub(super) on_focus: RefCell<Option<Rc<dyn Fn()>>>,
        pub(super) on_activation: RefCell<Option<Activation>>,
        last_monitor: Cell<isize>,
        pointer_has_left: Cell<bool>,
        resize: Cell<ResizeState>,
    }

    fn current_monitor(hwnd: HWND) -> isize {
        // SAFETY: `hwnd` is the live window receiving the subclass message.
        unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize
    }

    pub(super) fn install(
        hwnd: isize,
        on_change: Box<dyn Fn(OsAppearance)>,
        on_maximized: Option<Box<dyn Fn(bool)>>,
    ) -> Option<Rc<SubclassState>> {
        if hwnd == 0 {
            return None;
        }
        let handle = HWND(hwnd as *mut c_void);
        // SAFETY: `IsWindow` safely probes whether `handle` refers to a live window.
        if !unsafe { IsWindow(Some(handle)) }.as_bool() {
            return None;
        }
        // Reject cross-thread subclassing and duplicate installs on the same HWND (SAF-L1).
        // SAFETY: `handle` is verified live; `GetCurrentThreadId` has no preconditions.
        let owner_tid = unsafe { GetWindowThreadProcessId(handle, None) };
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        let cur_tid = unsafe { GetCurrentThreadId() };
        if owner_tid == 0 || owner_tid != cur_tid {
            return None;
        }
        let already = SUBCLASSED_HWNDS.with(|set| !set.borrow_mut().insert(hwnd));
        if already {
            return None;
        }

        let state = Rc::new(SubclassState {
            hwnd,
            installed: Cell::new(false),
            fullscreen: Cell::new(false),
            raw_self: Cell::new(std::ptr::null()),
            on_change,
            on_maximized,
            on_monitor_change: RefCell::new(None),
            on_focus: RefCell::new(None),
            on_activation: RefCell::new(None),
            last_monitor: Cell::new(current_monitor(handle)),
            pointer_has_left: Cell::new(false),
            resize: Cell::new(ResizeState::new(
                super::client_size(hwnd).unwrap_or_default(),
                std::env::var_os("ALBUMEN_SYNC_RESIZE").as_deref(),
            )),
        });
        let raw_ref = Rc::into_raw(Rc::clone(&state));
        state.raw_self.set(raw_ref);

        // SAFETY: `handle` is live on this thread, `theme_subclass_proc` matches
        // `SUBCLASSPROC` ABI, `THEME_SUBCLASS_ID` is unique to Albumen, and `raw_ref`
        // holds a strong `Rc` reference reclaimed exactly once inside `uninstall`.
        let ok = unsafe {
            SetWindowSubclass(
                handle,
                Some(theme_subclass_proc),
                THEME_SUBCLASS_ID,
                raw_ref as usize,
            )
        }
        .as_bool();

        if ok {
            state.installed.set(true);
            crate::touchpad::listen(handle);
            Some(state)
        } else {
            SUBCLASSED_HWNDS.with(|set| {
                set.borrow_mut().remove(&hwnd);
            });
            state.raw_self.set(std::ptr::null());
            // SAFETY: `SetWindowSubclass` failed so the subclass does not own `raw_ref`.
            unsafe {
                drop(Rc::from_raw(raw_ref));
            }
            None
        }
    }

    pub(super) fn uninstall(state: &SubclassState) {
        if !state.installed.replace(false) {
            return;
        }
        crate::touchpad::unlisten();
        SUBCLASSED_HWNDS.with(|set| {
            set.borrow_mut().remove(&state.hwnd);
        });
        let handle = HWND(state.hwnd as *mut c_void);
        // SAFETY: `handle` was previously subclassed with `THEME_SUBCLASS_ID` and
        // `theme_subclass_proc`; calling `RemoveWindowSubclass` safely fails if the
        // window has already been torn down.
        let _ =
            unsafe { RemoveWindowSubclass(handle, Some(theme_subclass_proc), THEME_SUBCLASS_ID) };

        let raw = state.raw_self.replace(std::ptr::null());
        if !raw.is_null() {
            // SAFETY: `state.installed` transitioned `true -> false` exactly once, so
            // this reclaims the single strong `Rc` handed to `SetWindowSubclass`.
            unsafe {
                drop(Rc::from_raw(raw));
            }
        }
    }

    fn repaint_after_resize(hwnd: HWND, state: &SubclassState) {
        // Forwarding WM_SIZE may have closed the window, detached this guard or
        // minimized the window. The subclass belongs to this UI thread.
        if !state.installed.get() || !state.resize.get().enabled {
            return;
        }
        // SAFETY: IsWindow accepts an opaque handle. Only query the same live window.
        let drawable = unsafe {
            IsWindow(Some(hwnd)).as_bool()
                && IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
        };
        if !drawable || super::client_size(state.hwnd).is_none() {
            return;
        }
        // SAFETY: invalidate only this live window, without erasing its background.
        // UpdateWindow may deliver WM_PAINT synchronously. No borrow is held across
        // the call, and the caller keeps the reentrancy guard set until it returns.
        unsafe {
            if InvalidateRect(Some(hwnd), None, false).as_bool() {
                let _ = UpdateWindow(hwnd);
            }
        }
    }

    unsafe extern "system" fn theme_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid_subclass: usize,
        dw_ref_data: usize,
    ) -> LRESULT {
        let state_ptr = dw_ref_data as *const SubclassState;
        if state_ptr.is_null() {
            // SAFETY: Forward cleanly to the next subclass handler.
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }

        // Borrow an owned strong clone without consuming the subclass's stored `Rc`,
        // keeping `state` alive even if `on_change` synchronously drops `WindowThemeGuard`.
        let state: Rc<SubclassState> = {
            // SAFETY: While `theme_subclass_proc` is executing, `SetWindowSubclass` still
            // owns the strong `Rc` stored in `dw_ref_data` (reclaimed at most once).
            let borrowed = ManuallyDrop::new(unsafe { Rc::from_raw(state_ptr) });
            Rc::clone(&borrowed)
        };

        crate::touchpad::on_message(hwnd, msg, lparam);
        if msg == WM_NCHITTEST && state.fullscreen.get() {
            return LRESULT(HTCLIENT as isize);
        }

        match msg {
            WM_MOUSELEAVE => state.pointer_has_left.set(true),
            WM_MOUSEMOVE => come_back(hwnd, &state, lparam),
            // Both messages carry the place in the same way.
            WM_LBUTTONDOWN..=WM_MBUTTONDBLCLK | WM_XBUTTONDOWN..=WM_XBUTTONDBLCLK => {
                point_at(hwnd, &state, lparam);
            }
            // Bit 30 tells that the key was down already.
            WM_KEYDOWN if lparam.0 & (1 << 30) == 0 => {
                if let Some(place) = pointer_place(hwnd, &state) {
                    point_at(hwnd, &state, place);
                }
            }
            _ => {}
        }

        let should_notify = match msg {
            WM_SYSCOLORCHANGE => true,
            WM_SETTINGCHANGE => {
                wparam.0 == SPI_SETCLIENTAREAANIMATION.0 as usize
                    || setting_change_matches_theme(wparam, lparam)
            }
            _ => false,
        };

        if should_notify {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let appearance = query_os_appearance();
                (state.on_change)(appearance);
            }));
        }

        let resized = msg == WM_SIZE
            && (wparam.0 == SIZE_MAXIMIZED as usize || wparam.0 == SIZE_RESTORED as usize);
        let event = match msg {
            WM_ENTERSIZEMOVE => Some(ResizeEvent::Begin),
            WM_SIZING => Some(ResizeEvent::Border),
            WM_EXITSIZEMOVE => Some(ResizeEvent::End),
            WM_SIZE if resized => {
                let size = lparam.0 as u32;
                Some(ResizeEvent::Size(size & 0xffff, size >> 16))
            }
            WM_SIZE if wparam.0 == SIZE_MINIMIZED as usize => Some(ResizeEvent::Minimized),
            WM_DESTROY | WM_NCDESTROY => {
                state.resize.update(|s| ResizeState {
                    enabled: false,
                    ..s
                });
                None
            }
            _ => None,
        };
        let repaint = event.is_some_and(|event| {
            let mut resize = state.resize.get();
            let request = resize.request(event);
            state.resize.set(resize);
            request
        });
        // Guard the entire dispatch, including callbacks and ordinary paints
        // which can themselves resize the window.
        let guard = repaint || (msg == WM_PAINT && !state.resize.get().busy);
        if guard {
            state.resize.update(|s| ResizeState { busy: true, ..s });
        }
        if resized && let Some(ref cb) = state.on_maximized {
            // SAFETY: `hwnd` is the live window receiving `WM_SIZE`.
            let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
            let _ = catch_unwind(AssertUnwindSafe(|| {
                cb(zoomed);
            }));
        }

        // SAFETY: Always delegate message processing down the subclass chain.
        let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };

        // Let winit apply the new size before asking it to paint.
        if repaint {
            repaint_after_resize(hwnd, &state);
        }
        if guard {
            state.resize.update(|s| ResizeState { busy: false, ..s });
        }

        if matches!(msg, WM_MOVE | WM_DISPLAYCHANGE | WM_DPICHANGED) {
            let monitor = current_monitor(hwnd);
            let moved_screen = state.last_monitor.replace(monitor) != monitor;
            let notify = moved_screen || matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED);
            let cb = notify
                .then(|| state.on_monitor_change.borrow().clone())
                .flatten();
            if let Some(cb) = cb {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    cb();
                }));
            }
        }

        if msg == windows::Win32::UI::WindowsAndMessaging::WM_ACTIVATE {
            let active = wparam.0 & 0xffff != 0;
            state.pointer_has_left.set(true);
            let cb = state.on_activation.borrow().clone();
            if let Some(cb) = cb {
                let _ = catch_unwind(AssertUnwindSafe(|| cb(active)));
            }
        }
        if msg == WM_SETFOCUS {
            let cb = state.on_focus.borrow().clone();
            if let Some(cb) = cb {
                let _ = catch_unwind(AssertUnwindSafe(|| cb()));
            }
        }

        if msg == WM_NCDESTROY {
            uninstall(&state);
        }

        result
    }

    /// Windows makes the message of a movement up when it is asked for one, which can be after a
    /// button or a key that was pressed there. The toolkit goes by the last movement and would
    /// press what was below the pointer before. It ignores a place that it knows.
    fn point_at(hwnd: HWND, state: &SubclassState, place: LPARAM) {
        come_back(hwnd, state, place);
        // SAFETY: a message with values only, for the window whose message is handled right now.
        unsafe { DefSubclassProc(hwnd, WM_MOUSEMOVE, WPARAM(0), place) };
    }

    /// The toolkit does not forget the place when the pointer leaves. If it is still there when
    /// the window comes to the front again, nobody would hear of it. So it comes from beside.
    fn come_back(hwnd: HWND, state: &SubclassState, place: LPARAM) {
        if state.pointer_has_left.take() {
            let beside = LPARAM(place.0 ^ 1);
            // SAFETY: as above.
            unsafe { DefSubclassProc(hwnd, WM_MOUSEMOVE, WPARAM(0), beside) };
        }
    }

    /// Where the pointer was in the window when the message that is handled right now was made,
    /// unless it was above another window or above the frame.
    fn pointer_place(hwnd: HWND, state: &SubclassState) -> Option<LPARAM> {
        // SAFETY: the function has no preconditions.
        let screen = unsafe { GetMessagePos() };
        let mut point = POINT {
            x: i32::from(screen as i16),
            y: i32::from((screen >> 16) as i16),
        };
        // SAFETY: only the place is passed on.
        if unsafe { WindowFromPoint(point) } != hwnd {
            return None;
        }
        let hit = || {
            let place = LPARAM(screen as i32 as isize);
            // SAFETY: as above.
            unsafe { DefSubclassProc(hwnd, WM_NCHITTEST, WPARAM(0), place) }
        };
        if !state.fullscreen.get() && hit().0 != HTCLIENT as isize {
            return None;
        }
        // SAFETY: a live window, and a point that this function owns.
        unsafe { ScreenToClient(hwnd, &raw mut point) }
            .as_bool()
            .then(|| {
                let (x, y) = (point.x as u16, point.y as u16);
                LPARAM(((u32::from(y) << 16) | u32::from(x)) as i32 as isize)
            })
    }

    fn setting_change_matches_theme(wparam: WPARAM, lparam: LPARAM) -> bool {
        // Only treat `lParam` as a UTF-16 string pointer when `wParam == 0` (SAF-L1).
        if wparam.0 != 0 || lparam.0 == 0 {
            return false;
        }
        let ptr = lparam.0 as *const u16;
        let mut units = [0u16; MAX_SETTING_NAME_UNITS];
        let mut len = 0usize;
        while len < MAX_SETTING_NAME_UNITS {
            // SAFETY: For `WM_SETTINGCHANGE` with non-null `lParam`, Windows passes a
            // null-terminated UTF-16 string pointer valid for the duration of the message.
            // We stop at the first NUL or `MAX_SETTING_NAME_UNITS`.
            let unit = unsafe { *ptr.add(len) };
            if unit == 0 {
                break;
            }
            units[len] = unit;
            len += 1;
        }
        let Ok(name) = String::from_utf16(&units[..len]) else {
            return false;
        };
        is_theme_setting_param(&name)
    }
}

#[cfg(windows)]
fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    read_reg_dword(HKEY_CURRENT_USER, subkey, value_name)
}

#[cfg(windows)]
fn read_reg_dword(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
) -> Option<u32> {
    use std::ffi::c_void;

    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::PCWSTR;

    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;

    // SAFETY: `subkey_w` and `value_w` are NUL-terminated UTF-16 buffers, `data` is
    // aligned and writable for `size` bytes, and `RRF_RT_REG_DWORD` restricts output type.
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast::<c_void>()),
            Some(&mut size),
        )
    };
    (err == ERROR_SUCCESS && size == size_of::<u32>() as u32).then_some(data)
}

#[cfg(windows)]
fn read_hklm_string(subkey: &str, value_name: &str) -> Option<String> {
    use std::ffi::c_void;

    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::PCWSTR;

    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0u16; 64];
    let mut size = (buf.len() * size_of::<u16>()) as u32;

    // SAFETY: `subkey_w` and `value_w` are NUL-terminated UTF-16 buffers, `buf` is
    // writable for `size` bytes, and `RRF_RT_REG_SZ` guarantees NUL-terminated UTF-16 output.
    let err = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(value_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut size),
        )
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let units = (size as usize / size_of::<u16>()).min(buf.len());
    let len = buf[..units].iter().position(|&u| u == 0).unwrap_or(units);
    String::from_utf16(&buf[..len]).ok()
}

#[cfg(windows)]
fn query_high_contrast() -> bool {
    use std::ffi::c_void;

    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut hc = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..HIGHCONTRASTW::default()
    };
    // SAFETY: `hc` is zero-initialized with `cbSize` set to its exact byte size and
    // lives for the duration of `SystemParametersInfoW`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some((&mut hc as *mut HIGHCONTRASTW).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    ok && (hc.dwFlags & HCF_HIGHCONTRASTON)
        != windows::Win32::UI::Accessibility::HIGHCONTRASTW_FLAGS(0)
}

#[cfg(windows)]
fn query_high_contrast_colors() -> OsHighContrastColors {
    use windows::Win32::Graphics::Gdi::{
        COLOR_BTNFACE, COLOR_BTNTEXT, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT,
        COLOR_HOTLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
    };

    let read = |idx| {
        // SAFETY: `GetSysColor` takes a documented `COLOR_*` index and has no
        // pointer or lifetime preconditions.
        colorref_to_rgba(unsafe { GetSysColor(idx) })
    };

    OsHighContrastColors {
        window: read(COLOR_WINDOW),
        window_text: read(COLOR_WINDOWTEXT),
        highlight: read(COLOR_HIGHLIGHT),
        highlight_text: read(COLOR_HIGHLIGHTTEXT),
        button_face: read(COLOR_BTNFACE),
        button_text: read(COLOR_BTNTEXT),
        gray_text: read(COLOR_GRAYTEXT),
        hotlight: read(COLOR_HOTLIGHT),
    }
}

#[cfg(windows)]
fn query_client_area_animations_enabled() -> bool {
    use std::ffi::c_void;

    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut enabled: i32 = 1;
    // SAFETY: `enabled` is a writable 4-byte `BOOL` matching
    // `SPI_GETCLIENTAREAANIMATION` documentation.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut i32).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    !ok || enabled != 0
}

#[cfg(windows)]
fn query_rtl_build_number() -> Option<u32> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    use windows::core::{PCSTR, PCWSTR};

    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;

    let ntdll: Vec<u16> = "ntdll.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `ntdll.dll` is always mapped in every Win32 process and `ntdll` is NUL-terminated.
    let module = unsafe { GetModuleHandleW(PCWSTR(ntdll.as_ptr())) }.ok()?;
    // SAFETY: `RtlGetVersion` is a documented NTDLL export with NUL-terminated ASCII name.
    let proc = unsafe { GetProcAddress(module, PCSTR(c"RtlGetVersion".as_ptr().cast::<u8>())) }?;
    // SAFETY: `RtlGetVersion` has the exact `extern "system" fn(*mut OSVERSIONINFOW) -> NTSTATUS`
    // signature and is never null here because `GetProcAddress` returned `Some`.
    let rtl_get_version: RtlGetVersionFn = unsafe { std::mem::transmute(proc) };

    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..OSVERSIONINFOW::default()
    };
    // SAFETY: `info` has `dwOSVersionInfoSize` initialized to `size_of::<OSVERSIONINFOW>()`.
    let status = unsafe { rtl_get_version(&mut info) };
    (status == 0 && info.dwBuildNumber > 0).then_some(info.dwBuildNumber)
}

/// Must be called from Slint's rendering callback. ANGLE and software rendering
/// may not have a WGL context, in which case the conservative limit remains.
#[cfg(windows)]
pub fn texture_limit() -> Option<u32> {
    #[link(name = "opengl32")]
    unsafe extern "system" {
        fn wglGetCurrentContext() -> *mut std::ffi::c_void;
        fn glGetIntegerv(name: u32, out: *mut i32);
    }
    let mut edge = 0;
    // SAFETY: the current context belongs to this thread. GL_MAX_TEXTURE_SIZE
    // writes exactly one GLint to a live, aligned stack slot.
    unsafe {
        if wglGetCurrentContext().is_null() {
            return None;
        }
        glGetIntegerv(0x0D33, &mut edge);
    }
    (edge > 0).then_some(edge as u32)
}

/// The legacy SDR display profile visible to this application. Use the
/// per-device API, never look up a calibration file in the registry: Windows
/// deliberately hides profiles from legacy applications under Advanced Color.
#[cfg(windows)]
pub fn monitor_profile(hwnd: isize) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::{
        Foundation::HWND,
        Graphics::Gdi::{
            CreateDCW, DeleteDC, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
            MonitorFromWindow,
        },
        UI::ColorSystem::GetICMProfileW,
    };
    use windows::core::{PCWSTR, PWSTR};
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let mut buffer = vec![0u16; 32768];
    let mut len = buffer.len() as u32;
    // SAFETY: Windows validates the borrowed HWND. The extended monitor struct
    // begins with MONITORINFO. The DC is owned and released here, and the
    // length passed to GetICMProfileW bounds its output in UTF-16 code units.
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return None;
        }
        if !info.szDevice.contains(&0) {
            return None;
        }
        let device = PCWSTR(info.szDevice.as_ptr());
        let dc = CreateDCW(device, device, PCWSTR::null(), None);
        if dc.0.is_null() {
            return None;
        }
        let ok = GetICMProfileW(dc, &mut len, Some(PWSTR(buffer.as_mut_ptr()))).as_bool();
        let _ = DeleteDC(dc);
        if !ok {
            return None;
        }
    }
    let end = buffer.iter().position(|&b| b == 0)?;
    let path = std::ffi::OsString::from_wide(&buffer[..end]);
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_resize_paints_each_new_size_once() {
        use ResizeEvent::{Minimized, Size};
        let mut state = ResizeState::new((800, 600), None);
        assert!(!state.request(Size(800, 600)));
        assert!(state.request(Size(1920, 1040))); // Maximize.
        assert!(!state.request(Size(1920, 1040)));
        assert!(state.request(Size(800, 600))); // Restore.
        assert!(state.request(Size(960, 1040))); // Keyboard snap.
        assert!(!state.request(Minimized));
        assert!(state.request(Size(960, 1040))); // Restore from the taskbar.
        assert!(!state.request(Size(0, 700)));
        assert!(!state.request(Size(900, 0)));
    }

    #[test]
    fn sync_resize_coalesces_border_drags_and_snaps_until_release() {
        use ResizeEvent::{Begin, Border, End, Size};
        let mut state = ResizeState::new((800, 600), None);
        for event in [Begin, Border, Size(810, 600), Border, Size(820, 600)] {
            assert!(!state.request(event));
        }
        assert!(state.request(End));
        assert!(!state.request(End));
        assert!(!state.request(Size(820, 600)));
        assert!(!state.request(Begin));
        assert!(!state.request(End)); // Only moved.
        assert!(!state.request(Begin));
        assert!(!state.request(Size(900, 700)));
        assert!(!state.request(Size(960, 1040)));
        assert!(state.request(End));
        assert!(!state.request(End));
        assert!(!state.request(Size(960, 1040)));
        assert!(state.request(Size(800, 600)));
    }

    #[test]
    fn sync_resize_opt_out_and_reentrant_paint() {
        use ResizeEvent::{Begin, End, Size};
        let mut off = ResizeState::new((800, 600), Some(std::ffi::OsStr::new("0")));
        for event in [Size(1600, 900), Begin, Size(800, 600), End] {
            assert!(!off.request(event));
        }
        let mut state = ResizeState::new((800, 600), Some(std::ffi::OsStr::new("1")));
        assert!(state.request(Size(1600, 900)));
        state.busy = true;
        assert!(!state.request(Size(1400, 900)));
        state.busy = false;
        assert!(!state.request(Size(1400, 900)));
        assert!(state.request(Size(800, 600)));
        state.enabled = false; // Destruction during a nested call.
        assert!(!state.request(Size(1600, 900)));
    }

    #[cfg(windows)]
    #[test]
    fn fullscreen_overrides_an_earlier_frame_subclass_until_restored() {
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HTCLIENT, HTCLOSE, HTLEFT, HWND_MESSAGE, SendMessageW,
            WM_NCHITTEST,
        };
        use windows::core::w;

        unsafe extern "system" fn frame(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            _: usize,
            _: usize,
        ) -> LRESULT {
            if msg == WM_NCHITTEST {
                let hit = if lparam.0 == 0 { HTLEFT } else { HTCLOSE };
                return LRESULT(hit as isize);
            }
            // SAFETY: Forward the unchanged arguments from the active subclass.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }

        // SAFETY: STATIC is a predefined class. Both strings are NUL-terminated
        // and the message-only window is created and destroyed on this thread.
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
        // SAFETY: The test owns hwnd and the callback has no borrowed state.
        assert!(unsafe { SetWindowSubclass(hwnd, Some(frame), 1, 0) }.as_bool());
        let guard = WindowThemeGuard::attach(hwnd.0 as isize, |_| {}).expect("viewer subclass");
        let hit = |point| {
            // SAFETY: WM_NCHITTEST carries coordinates by value to our live window.
            unsafe { SendMessageW(hwnd, WM_NCHITTEST, None, Some(LPARAM(point))) }.0 as u32
        };
        assert_eq!((hit(0), hit(1)), (HTLEFT, HTCLOSE));
        guard.set_fullscreen(true);
        assert_eq!((hit(0), hit(1)), (HTCLIENT, HTCLIENT));
        guard.set_fullscreen(false);
        assert_eq!((hit(0), hit(1)), (HTLEFT, HTCLOSE));
        // SAFETY: The window is still live and belongs to the calling thread.
        unsafe { DestroyWindow(hwnd) }.expect("destroy window");
        assert!(!guard.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn monitor_change_messages_fire_callback_without_polling() {
        use std::cell::Cell;
        use std::rc::Rc;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, SendMessageW, WM_DISPLAYCHANGE,
            WM_DPICHANGED, WM_MOVE, WM_SETFOCUS,
        };
        use windows::core::w;

        // SAFETY: STATIC is a predefined class; message-only window is owned by this test.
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
        let guard = WindowThemeGuard::attach(hwnd.0 as isize, |_| {}).expect("theme subclass");
        let count = Rc::new(Cell::new(0u32));
        let seen = Rc::clone(&count);
        guard.set_on_monitor_change(move || seen.set(seen.get() + 1));
        let focused = Rc::new(Cell::new(false));
        let has_focus = Rc::clone(&focused);
        guard.set_on_focus(move || has_focus.set(true));
        // SAFETY: Messages carry values only to our live test window.
        unsafe {
            SendMessageW(hwnd, WM_DISPLAYCHANGE, Some(WPARAM(32)), Some(LPARAM(0)));
            SendMessageW(hwnd, WM_DPICHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
            // Same-monitor WM_MOVE must stay quiet.
            SendMessageW(hwnd, WM_MOVE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert_eq!(count.get(), 2);
        assert!(!focused.get());
        // SAFETY: as above.
        unsafe { SendMessageW(hwnd, WM_SETFOCUS, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert!(focused.get());
        guard.clear_on_monitor_change();
        // SAFETY: Window is live and owned by this thread.
        unsafe {
            SendMessageW(hwnd, WM_DISPLAYCHANGE, Some(WPARAM(32)), Some(LPARAM(0)));
            DestroyWindow(hwnd).expect("destroy window");
        }
        assert_eq!(count.get(), 2);
        assert!(!guard.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn a_button_is_pressed_where_the_pointer_is() {
        use std::cell::RefCell;
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, RegisterClassW,
            SendMessageW, UnregisterClassW, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WNDCLASSW,
        };
        use windows::core::w;

        thread_local! {
            static HEARD: RefCell<Vec<(u32, isize)>> = const { RefCell::new(Vec::new()) };
        }
        unsafe extern "system" fn hear(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if (WM_MOUSEMOVE..=WM_MOUSEWHEEL).contains(&msg) {
                HEARD.with_borrow_mut(|heard| heard.push((msg, l.0)));
            }
            // SAFETY: the arguments are those of the message that is handled right now.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }

        let name = w!("AlbumenPointerTest");
        let class = WNDCLASSW {
            lpfnWndProc: Some(hear),
            lpszClassName: name,
            ..Default::default()
        };
        // SAFETY: the class only lives in this test, and its window belongs to this thread.
        let hwnd = unsafe {
            assert_ne!(RegisterClassW(&class), 0);
            CreateWindowExW(
                Default::default(),
                name,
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
        let guard = WindowThemeGuard::attach(hwnd.0 as isize, |_| {}).expect("theme subclass");
        let place = (218 << 16) | 100;
        // SAFETY: the messages carry values only, to a live window of this thread.
        unsafe {
            // The pointer leaves in the end and comes back to the same place. A key belongs to
            // another window than the one below the pointer.
            for msg in [
                WM_LBUTTONDOWN,
                WM_LBUTTONUP,
                WM_MOUSEWHEEL,
                WM_KEYDOWN,
                0x02A3,
            ] {
                SendMessageW(hwnd, msg, Some(WPARAM(0)), Some(LPARAM(place)));
            }
            for _ in 0..2 {
                SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(0)), Some(LPARAM(place)));
            }
        }
        assert_eq!(
            HEARD.take(),
            [
                (WM_MOUSEMOVE, place),
                (WM_LBUTTONDOWN, place),
                (WM_MOUSEMOVE, place),
                (WM_LBUTTONUP, place),
                (WM_MOUSEWHEEL, place),
                (WM_MOUSEMOVE, place + 1),
                (WM_MOUSEMOVE, place),
                (WM_MOUSEMOVE, place),
            ]
        );
        drop(guard);
        // SAFETY: made above and not used again.
        unsafe {
            DestroyWindow(hwnd).expect("destroy window");
            let _ = UnregisterClassW(name, None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn converts_display_language_ids_to_locale_tags() {
        assert_eq!(locale_name(0x0804).as_deref(), Some("zh-CN"));
        assert_eq!(locale_name(0x1004).as_deref(), Some("zh-SG"));
        assert_eq!(locale_name(0x0409).as_deref(), Some("en-US"));
    }

    #[test]
    fn converts_win32_color_formats_to_rgba() {
        assert_eq!(abgr_to_rgba(0xFF_C0_67_00), [0x00, 0x67, 0xC0, 0xFF]);
        assert_eq!(abgr_to_rgba(0x00_11_22_33), [0x33, 0x22, 0x11, 0xFF]);
        assert_eq!(argb_to_rgba(0xC4_00_67_C0), [0x00, 0x67, 0xC0, 0xFF]);
        assert_eq!(colorref_to_rgba(0x00_FF_EB_1A), [0x1A, 0xEB, 0xFF, 0xFF]);
    }

    #[test]
    fn mica_gate_respects_build_hc_and_transparency() {
        assert!(should_enable_mica(22_621, true, false, true));
        assert!(should_enable_mica(26_100, true, false, true));
        assert!(!should_enable_mica(19_045, true, false, true));
        assert!(!should_enable_mica(22_621, false, false, true));
        assert!(!should_enable_mica(22_621, true, true, true));
        assert!(!should_enable_mica(22_621, true, false, false));
    }

    #[test]
    fn setting_change_filter_matches_theme_keys_only() {
        assert!(is_theme_setting_param("ImmersiveColorSet"));
        assert!(is_theme_setting_param("immersivecolorset"));
        assert!(is_theme_setting_param("WindowsThemeElement"));
        assert!(!is_theme_setting_param("Environment"));
        assert!(!is_theme_setting_param(""));
    }

    #[test]
    fn query_and_invalid_hwnd_apply_are_safe() {
        let _appearance = query_os_appearance();
        let status = apply_window_chrome(0, true, true, false, true);
        assert!(!status.dark_mode_applied);
        assert!(!status.mica_active);
        assert!(WindowThemeGuard::attach(0, |_| {}).is_none());
    }
}
