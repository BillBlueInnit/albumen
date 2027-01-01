//! Live OS appearance, theme mode, viewer backdrop, and DWM chrome bridge
//! (M1 WP1, ADR 0005, ADR 0015).
//!
//! Keeps Win32/DWM/registry types completely out of `crates/app`.
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod desktop;

#[cfg(target_os = "linux")]
pub use desktop::{on_change as on_desktop_change, query_os_appearance};

#[cfg(any(windows, test))]
use crate::HighContrastPalette;
use crate::PlatformAppearance;

#[cfg(windows)]
pub use albumen_platform_win::window::inactive_hover_space;

/// User-selected application theme mode (ADR 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    FollowSystem,
    Light,
    Dark,
}

/// Independent photo viewer backdrop mode (ADR 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewerBackdrop {
    #[default]
    Dark,
    Black,
    Grey,
    FollowTheme,
}

/// Outcome of syncing native window chrome (dark title bar / Mica backdrop).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowChromeStatus {
    pub dark_mode_applied: bool,
    pub mica_active: bool,
    pub build_number: u32,
}

/// Combines user [`ThemeMode`] with a raw OS [`PlatformAppearance`] snapshot.
///
/// High Contrast, accent color, reduced-motion, reduced-transparency, and the
/// HC system palette always pass through unchanged from `os_appearance`.
pub fn resolve_appearance(
    mode: ThemeMode,
    os_appearance: PlatformAppearance,
) -> PlatformAppearance {
    let is_dark = match mode {
        ThemeMode::FollowSystem => os_appearance.is_dark,
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    PlatformAppearance {
        is_dark,
        ..os_appearance
    }
}

/// Picks a legible foreground color (white or near-black) over a solid accent fill
/// using WCAG relative luminance contrast ratio.
pub fn pick_accent_foreground(accent_rgba: [u8; 4]) -> [u8; 4] {
    let l_accent = relative_luminance(accent_rgba);
    let contrast_white = (1.0 + 0.05) / (l_accent + 0.05);
    let contrast_black = (l_accent + 0.05) / (0.0 + 0.05);
    if contrast_white >= contrast_black {
        [255, 255, 255, 255]
    } else {
        [0, 0, 0, 255]
    }
}

fn relative_luminance(rgba: [u8; 4]) -> f64 {
    fn channel(v: u8) -> f64 {
        let s = f64::from(v) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(rgba[0]) + 0.7152 * channel(rgba[1]) + 0.0722 * channel(rgba[2])
}

/// Preferred display language as a locale tag, when available.
pub fn user_ui_language() -> Option<String> {
    #[cfg(windows)]
    {
        albumen_platform_win::window::user_ui_language()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Queries the current OS appearance snapshot (safe defaults on non-Windows).
#[cfg(windows)]
pub fn query_os_appearance() -> PlatformAppearance {
    map_os_appearance(albumen_platform_win::window::query_os_appearance())
}

/// What the user has chosen in the system settings. Only works on the main thread.
#[cfg(target_os = "macos")]
pub fn query_os_appearance() -> PlatformAppearance {
    let system = albumen_platform_mac::window::appearance();
    let system = system.unwrap_or_default();
    PlatformAppearance {
        is_dark: system.is_dark,
        reduced_motion: system.reduced_motion,
        accent_rgba: system.accent.map(|[r, g, b]| [r, g, b, 255]),
        ..PlatformAppearance::default()
    }
}

/// Lets the content reach up to the top edge of the window, below the system's own buttons.
/// Returns `false` as long as there is no window.
#[cfg(target_os = "macos")]
pub fn use_unified_title_bar(window: &impl raw_window_handle::HasWindowHandle) -> bool {
    window
        .window_handle()
        .is_ok_and(|handle| albumen_platform_mac::window::use_unified_title_bar(handle.as_raw()))
}

/// Fallback for platforms without an appearance backend.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn query_os_appearance() -> PlatformAppearance {
    PlatformAppearance::default()
}

#[cfg(windows)]
pub use albumen_platform_win::window::client_size;

/// Returns `true` when the native window identified by `hwnd` is maximized.
#[cfg(windows)]
pub fn is_window_maximized(hwnd: isize) -> bool {
    albumen_platform_win::window::is_window_maximized(hwnd)
}

/// Non-Windows stub returning `false`.
#[cfg(not(windows))]
pub const fn is_window_maximized(_hwnd: isize) -> bool {
    false
}

/// Applies native dark title bar and optional Win11 Mica backdrop to an opaque window handle.
#[cfg(windows)]
pub fn apply_window_chrome(
    hwnd: isize,
    appearance: PlatformAppearance,
    want_mica: bool,
) -> WindowChromeStatus {
    let status = albumen_platform_win::window::apply_window_chrome(
        hwnd,
        appearance.is_dark,
        want_mica,
        appearance.high_contrast,
        !appearance.reduced_transparency,
    );
    WindowChromeStatus {
        dark_mode_applied: status.dark_mode_applied,
        mica_active: status.mica_active,
        build_number: status.build_number,
    }
}

/// Non-Windows no-op stub.
#[cfg(not(windows))]
pub fn apply_window_chrome(
    _hwnd: isize,
    _appearance: PlatformAppearance,
    _want_mica: bool,
) -> WindowChromeStatus {
    WindowChromeStatus::default()
}

/// Handle keeping the live OS theme/HC/reduced-motion listener attached to a window.
///
/// `!Send` and `!Sync` via the inner platform guard (UI-thread affinity).
#[derive(Debug)]
pub struct WindowChrome {
    #[cfg(windows)]
    guard: Option<albumen_platform_win::window::WindowThemeGuard>,
    #[cfg(not(windows))]
    _marker: std::marker::PhantomData<*mut ()>,
}

impl WindowChrome {
    /// Applies initial chrome settings and installs the live OS appearance listener.
    #[cfg(windows)]
    pub fn attach(
        hwnd: isize,
        initial: PlatformAppearance,
        want_mica: bool,
        on_change: impl Fn(PlatformAppearance) + 'static,
    ) -> (Self, WindowChromeStatus) {
        let status = apply_window_chrome(hwnd, initial, want_mica);
        let guard = albumen_platform_win::window::WindowThemeGuard::attach(hwnd, move |os| {
            on_change(map_os_appearance(os));
        });
        (Self { guard }, status)
    }

    /// Non-Windows stub returning an inactive handle.
    #[cfg(not(windows))]
    pub fn attach(
        _hwnd: isize,
        _initial: PlatformAppearance,
        _want_mica: bool,
        _on_change: impl Fn(PlatformAppearance) + 'static,
    ) -> (Self, WindowChromeStatus) {
        (
            Self {
                _marker: std::marker::PhantomData,
            },
            WindowChromeStatus::default(),
        )
    }

    /// Returns `true` when the live OS appearance listener is active.
    #[cfg(windows)]
    pub fn is_listening(&self) -> bool {
        self.guard.as_ref().is_some_and(|g| g.is_active())
    }

    /// Non-Windows stub returning `false`.
    #[cfg(not(windows))]
    pub const fn is_listening(&self) -> bool {
        false
    }

    /// Routes the entire fullscreen surface to the viewer on Windows.
    /// Call after attaching the native frame and on each fullscreen change.
    pub fn set_fullscreen(&self, fullscreen: bool) {
        #[cfg(windows)]
        if let Some(guard) = &self.guard {
            guard.set_fullscreen(fullscreen);
        }
        #[cfg(not(windows))]
        let _ = fullscreen;
    }

    /// Registers a callback fired when the window moves to another monitor or
    /// display/DPI settings change (Windows only; no-op elsewhere).
    pub fn set_on_monitor_change(&self, on_change: impl Fn() + 'static) {
        #[cfg(windows)]
        if let Some(guard) = &self.guard {
            guard.set_on_monitor_change(on_change);
        }
        #[cfg(not(windows))]
        let _ = on_change;
    }

    /// Registers what happens after the window has got the keyboard (Windows only).
    pub fn set_on_focus(&self, on_focus: impl Fn() + 'static) {
        #[cfg(windows)]
        if let Some(guard) = &self.guard {
            guard.set_on_focus(on_focus);
        }
        #[cfg(not(windows))]
        let _ = on_focus;
    }

    /// Top-level activation changes, independent of child control focus.
    #[cfg(windows)]
    pub fn set_on_activation(&self, notify: impl Fn(bool) + 'static) {
        if let Some(guard) = &self.guard {
            guard.set_on_activation(notify);
        }
    }

    /// Detaches the live listener before drop.
    #[cfg(windows)]
    pub fn detach(&self) {
        if let Some(guard) = &self.guard {
            guard.detach();
        }
    }

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub fn detach(&self) {}
}

#[cfg(windows)]
fn map_os_appearance(os: albumen_platform_win::window::OsAppearance) -> PlatformAppearance {
    PlatformAppearance {
        is_dark: os.is_dark,
        high_contrast: os.high_contrast,
        accent_rgba: os.accent_rgba,
        reduced_motion: os.reduced_motion,
        reduced_transparency: !os.transparency_enabled,
        high_contrast_palette: os.high_contrast_colors.map(|c| HighContrastPalette {
            window: c.window,
            window_text: c.window_text,
            highlight: c.highlight,
            highlight_text: c.highlight_text,
            button_face: c.button_face,
            button_text: c.button_text,
            gray_text: c.gray_text,
            hotlight: c.hotlight,
        }),
    }
}

/// Read the active output on a worker thread. A compositor-managed surface
/// or an unusable ICC profile takes standard sRGB.
pub fn update_monitor(_hwnd: isize, _x: i32, _y: i32) -> bool {
    #[cfg(windows)]
    let profile = albumen_platform_win::window::monitor_profile(_hwnd);
    #[cfg(target_os = "linux")]
    let profile = albumen_platform_linux::monitor_profile(_x, _y);
    #[cfg(target_os = "macos")]
    let profile = None;
    albumen_thumb::color::set_display(profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_appearance_respects_mode_and_preserves_os_flags() {
        let os = PlatformAppearance {
            is_dark: true,
            high_contrast: true,
            accent_rgba: Some([0x1A, 0xEB, 0xFF, 0xFF]),
            reduced_motion: true,
            reduced_transparency: true,
            high_contrast_palette: Some(HighContrastPalette {
                window: [0, 0, 0, 255],
                window_text: [255, 255, 255, 255],
                highlight: [26, 235, 255, 255],
                highlight_text: [0, 0, 0, 255],
                button_face: [0, 0, 0, 255],
                button_text: [255, 255, 255, 255],
                gray_text: [63, 242, 63, 255],
                hotlight: [255, 255, 0, 255],
            }),
        };

        assert!(resolve_appearance(ThemeMode::FollowSystem, os).is_dark);
        let forced_light = resolve_appearance(ThemeMode::Light, os);
        assert!(!forced_light.is_dark);
        assert!(forced_light.high_contrast);
        assert!(forced_light.reduced_motion);
        assert_eq!(forced_light.accent_rgba, os.accent_rgba);
        assert_eq!(forced_light.high_contrast_palette, os.high_contrast_palette);

        let forced_dark = resolve_appearance(
            ThemeMode::Dark,
            PlatformAppearance {
                is_dark: false,
                ..PlatformAppearance::default()
            },
        );
        assert!(forced_dark.is_dark);
    }

    #[test]
    fn pick_accent_foreground_chooses_high_contrast_pair() {
        // Dark Win11 Light accent -> white text.
        assert_eq!(
            pick_accent_foreground([0x00, 0x67, 0xC0, 0xFF]),
            [255, 255, 255, 255]
        );
        // Bright Win11 Dark cyan accent -> black text.
        assert_eq!(
            pick_accent_foreground([0x60, 0xCD, 0xFF, 0xFF]),
            [0, 0, 0, 255]
        );
    }

    #[test]
    fn query_and_zero_hwnd_chrome_are_safe() {
        let _os = query_os_appearance();
        assert!(!is_window_maximized(0));
        let (chrome, status) = WindowChrome::attach(0, PlatformAppearance::default(), true, |_| {});
        chrome.set_fullscreen(true);
        chrome.set_fullscreen(false);
        assert!(!chrome.is_listening());
        assert!(!status.dark_mode_applied);
        assert!(!status.mica_active);
    }
}
