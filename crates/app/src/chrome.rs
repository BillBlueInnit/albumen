//! UI-thread window chrome controller combining `slint-borderless` (Windows native
//! frame / Snap Layouts / resize) with `albumen_core_api::appearance` (DWM dark
//! title bar, Win11 Mica, live accent/HC/reduced-motion sync).
//!
//! Uses only `albumen_core_api`, `slint`, `raw_window_handle`, and `slint_borderless`
//! (on Windows) — zero direct Win32/COM calls (ADR 0005, ADR 0015).
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use albumen_core_api::PlatformAppearance;
use albumen_core_api::appearance::{
    ThemeMode, WindowChrome, WindowChromeStatus, apply_window_chrome, is_window_maximized,
    pick_accent_foreground, query_os_appearance, resolve_appearance,
};
use albumen_core_api::settings::AnimationSetting;
#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{Color, ComponentHandle};

#[cfg(windows)]
use slint_borderless::{CaptionButton, ClientArea, FrameController, FrameEvent, FrameOptions};

use crate::{AppWindow, DesktopStyle, Metrics, Theme, format::UiLocale};

/// Keep the same library layout on every desktop. An empty font family
/// delegates shaping and system font selection to the platform backend.
pub(crate) fn apply_desktop_style(ui: &AppWindow, locale: UiLocale) {
    let metrics = ui.global::<Metrics>();
    let style = desktop_style();
    metrics.set_windows_chrome(style == DesktopStyle::Windows);
    if !cfg!(windows) {
        // Its symbol font comes with Windows. `Glyph` draws the symbols without one.
        metrics.set_symbol_font("".into());
    }
    set_font(ui, locale);
    if style == DesktopStyle::Mac {
        metrics.set_font_size_body(13.);
        // As high as a window's title bar with its toolbar, which centers the three buttons.
        metrics.set_toolbar_height(52.);
        metrics.set_buttons_left(76.);
    }
    ui.global::<Theme>().set_style(style);
}

fn set_font(ui: &AppWindow, locale: UiLocale) {
    ui.global::<Metrics>().set_font_family(
        match (cfg!(windows), locale) {
            (true, UiLocale::ZhCn) => "Microsoft YaHei UI",
            (true, UiLocale::En) => "Segoe UI",
            (false, _) => "",
        }
        .into(),
    );
}

/// The words of the interface, and the font for them.
pub(crate) fn apply_language(ui: &AppWindow, locale: UiLocale) {
    set_font(ui, locale);
    if let Err(err) = slint::select_bundled_translation(locale.translation_id()) {
        eprintln!(
            "albumen: warning: could not select translation `{}`: {err:?}",
            locale.translation_id()
        );
    }
}

/// Shows the look of another desktop in a debug build, to review it without that system.
fn simulated_style() -> Option<DesktopStyle> {
    if !cfg!(debug_assertions) {
        return None;
    }
    match std::env::var("ALBUMEN_STYLE").ok()?.as_str() {
        "windows" => Some(DesktopStyle::Windows),
        "mac" => Some(DesktopStyle::Mac),
        "gnome" => Some(DesktopStyle::Gnome),
        "plasma" => Some(DesktopStyle::Plasma),
        _ => None,
    }
}

/// The design language of the desktop that the app runs on.
fn desktop_style() -> DesktopStyle {
    if let Some(style) = simulated_style() {
        return style;
    }
    if cfg!(windows) {
        return DesktopStyle::Windows;
    }
    if cfg!(target_os = "macos") {
        return DesktopStyle::Mac;
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if desktop
        .split(':')
        .any(|name| name.eq_ignore_ascii_case("kde"))
    {
        DesktopStyle::Plasma
    } else {
        DesktopStyle::Gnome
    }
}

/// Accent of a desktop that does not tell which one the user chose.
fn default_accent() -> [u8; 4] {
    match desktop_style() {
        DesktopStyle::Windows => [0x00, 0x67, 0xc0, 0xff],
        DesktopStyle::Gnome => [0x35, 0x84, 0xe4, 0xff],
        DesktopStyle::Plasma => [0x3d, 0xae, 0xe9, 0xff],
        DesktopStyle::Mac => [0x00, 0x7a, 0xff, 0xff],
    }
}

/// Default title bar height in logical pixels (matches `Metrics.toolbar-height`).
pub(crate) const TITLEBAR_HEIGHT_PX: f32 = 48.0;
/// Default Win11 caption button width in logical pixels (matches `WindowButtons` in
/// `title-bar.slint`).
#[cfg(windows)]
const CAPTION_BUTTON_WIDTH_PX: f32 = 46.0;

/// Interactive client-area rectangle inside the custom title bar (logical pixels,
/// measured from the left edge of the window).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TitleBarClientRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Window creation, decoration changes and DPI changes can each deliver a
/// resize. Compare the final client, render and layout sizes independently.
#[cfg(windows)]
pub(crate) fn viewport_matches_client(ui: &AppWindow) -> bool {
    let window = ui.window();
    let client = extract_win32_hwnd(window).and_then(albumen_core_api::appearance::client_size);
    let size = window.size();
    let layout = slint::LogicalSize::new(ui.get_layout_width(), ui.get_layout_height())
        .to_physical(window.scale_factor());
    let matches = client == Some((size.width, size.height))
        && layout.width.abs_diff(size.width) <= 1
        && layout.height.abs_diff(size.height) <= 1;
    eprintln!(
        "albumen viewport: client={client:?}, surface={}x{}, content={}x{}, scale={}",
        size.width,
        size.height,
        layout.width,
        layout.height,
        window.scale_factor()
    );
    matches
}

/// UI-thread controller owning the native borderless frame and live OS theme listener.
pub(crate) struct AppChrome {
    #[cfg(windows)]
    frame: Option<FrameController>,
    theme_mode: Rc<Cell<ThemeMode>>,
    animations: Rc<Cell<AnimationSetting>>,
    hc_override: Rc<Cell<Option<bool>>>,
    want_mica: Cell<bool>,
    hwnd: Cell<Option<isize>>,
    live_chrome: RefCell<Option<WindowChrome>>,
    fullscreen: Cell<bool>,
    last_appearance: Rc<Cell<PlatformAppearance>>,
    mica_active: Cell<bool>,
}

impl AppChrome {
    /// Attaches the borderless frame (on Windows) and wires OS theme/HC/reduced-motion
    /// updates into `Theme` and `Metrics`.
    ///
    /// Gracefully degrades on non-Windows targets or if native attachment fails.
    pub(crate) fn attach(
        component: &AppWindow,
        mode: ThemeMode,
        animations: AnimationSetting,
        initial_hc_override: Option<bool>,
        want_mica: bool,
        min_size: Option<(f32, f32)>,
        on_caption_hover: impl Fn(i32) + 'static,
    ) -> Rc<Self> {
        let os_initial = query_os_appearance();
        let mut resolved = resolve_appearance(mode, os_initial);
        if let Some(hc) = initial_hc_override {
            resolved.high_contrast = hc;
        }
        resolved.reduced_motion = reduces_motion(animations, resolved.reduced_motion);
        apply_appearance_to_slint(component, resolved);
        keep_animations(animations);

        let theme_mode = Rc::new(Cell::new(mode));
        let hc_override = Rc::new(Cell::new(initial_hc_override));
        let last_appearance = Rc::new(Cell::new(resolved));

        #[cfg(windows)]
        let frame = {
            let options = FrameOptions {
                titlebar_height: TITLEBAR_HEIGHT_PX,
                caption_button_width: CAPTION_BUTTON_WIDTH_PX,
                minimum_size: min_size
                    .map(|(width, height)| slint_borderless::LogicalSize { width, height }),
                rounded_corners: true,
                client_areas: Vec::new(),
            };
            match FrameController::attach(component, options) {
                Ok(ctrl) => Some(ctrl),
                Err(err) => {
                    eprintln!("albumen chrome: borderless unavailable: {err}");
                    None
                }
            }
        };

        #[cfg(not(windows))]
        let _ = (min_size, on_caption_hover);

        let this = Rc::new(Self {
            #[cfg(windows)]
            frame,
            theme_mode,
            animations: Rc::new(Cell::new(animations)),
            hc_override,
            want_mica: Cell::new(want_mica),
            hwnd: Cell::new(None),
            live_chrome: RefCell::new(None),
            fullscreen: Cell::new(false),
            last_appearance,
            mica_active: Cell::new(false),
        });

        #[cfg(windows)]
        if let Some(ctrl) = &this.frame {
            let weak_self = Rc::downgrade(&this);
            let weak_ui = component.as_weak();
            ctrl.on_event(move |event| match event {
                FrameEvent::Installed => {
                    if let (Some(chrome), Some(ui)) = (weak_self.upgrade(), weak_ui.upgrade()) {
                        // The listener may have been there first. Windows asks the one that
                        // was installed last, which has to be ours in full screen.
                        let earlier = chrome.live_chrome.borrow_mut().take();
                        if let Some(earlier) = earlier {
                            earlier.detach();
                        }
                        let _ = chrome.try_attach_native_theme(&ui);
                    }
                }
                FrameEvent::CaptionHoverChanged(btn) => {
                    let code = btn.map_or(0, CaptionButton::slint_value);
                    on_caption_hover(code);
                }
                FrameEvent::Failed(err) => {
                    if let Some(ui) = weak_ui.upgrade() {
                        ui.global::<Metrics>().set_windows_chrome(false);
                    }
                    eprintln!("albumen chrome: borderless attach failed: {err}");
                }
                FrameEvent::Detached => {}
            });
        }

        #[cfg(windows)]
        if this.frame.is_none() {
            component.global::<Metrics>().set_windows_chrome(false);
        }
        this.try_attach_native_theme(component);
        this
    }

    /// Attempts to extract the native `HWND` and install the live DWM/theme listener.
    ///
    /// Safe to call repeatedly after `window.show()` if the handle was not ready earlier.
    pub(crate) fn try_attach_native_theme(
        self: &Rc<Self>,
        component: &AppWindow,
    ) -> WindowChromeStatus {
        let Some(hwnd) = extract_win32_hwnd(component.window()) else {
            return WindowChromeStatus::default();
        };
        if self.hwnd.get() == Some(hwnd) && self.live_chrome.borrow().is_some() {
            return WindowChromeStatus {
                mica_active: self.mica_active.get(),
                ..WindowChromeStatus::default()
            };
        }

        let initial = self.last_appearance.get();
        let want_mica = self.want_mica.get();
        let weak_ui = component.as_weak();
        let theme_mode = Rc::clone(&self.theme_mode);
        let animations = Rc::clone(&self.animations);
        let hc_override = Rc::clone(&self.hc_override);
        let last_appearance = Rc::clone(&self.last_appearance);
        let hwnd_copy = hwnd;

        let (chrome, status) = WindowChrome::attach(hwnd, initial, want_mica, move |os| {
            let mut resolved = resolve_appearance(theme_mode.get(), os);
            if let Some(hc) = hc_override.get() {
                resolved.high_contrast = hc;
            }
            resolved.reduced_motion = reduces_motion(animations.get(), os.reduced_motion);
            last_appearance.set(resolved);
            let _ = apply_window_chrome(hwnd_copy, resolved, want_mica);
            if let Some(ui) = weak_ui.upgrade() {
                apply_appearance_to_slint(&ui, resolved);
            }
        });

        if status.build_number < 22_000 {
            component
                .global::<Metrics>()
                .set_symbol_font("Segoe MDL2 Assets".into());
        }
        self.hwnd.set(Some(hwnd));
        self.mica_active.set(status.mica_active);
        chrome.set_fullscreen(self.fullscreen.get());
        // The window is still busy with the message that tells about it.
        chrome.set_on_monitor_change(|| {
            let _ = slint::invoke_from_event_loop(|| {
                crate::shell::with_shell(crate::shell::AppShell::screen_changed);
            });
        });
        let animations = Rc::clone(&self.animations);
        // The toolkit answers to the same message, and has the last word if this comes first. A
        // window that has just been shown has the keyboard before anybody could ask for it.
        let keep = move || {
            let setting = animations.get();
            let _ = slint::invoke_from_event_loop(move || keep_animations(setting));
        };
        keep();
        chrome.set_on_focus(keep);
        #[cfg(windows)]
        chrome.set_on_activation(|active| {
            let _ = slint::invoke_from_event_loop(move || {
                crate::shell::with_shell(|shell| shell.activation_changed(active));
            });
        });
        *self.live_chrome.borrow_mut() = Some(chrome);
        status
    }

    /// In full screen, the corner with the buttons of the window belongs to the viewer.
    pub(crate) fn set_fullscreen(&self, fullscreen: bool) {
        self.fullscreen.set(fullscreen);
        if let Some(chrome) = &*self.live_chrome.borrow() {
            chrome.set_fullscreen(fullscreen);
        }
    }

    /// Updates interactive Slint control rectangles inside the custom title bar.
    #[cfg(windows)]
    pub(crate) fn set_client_areas(&self, rects: &[TitleBarClientRect]) {
        let Some(frame) = &self.frame else {
            return;
        };
        let areas: Vec<ClientArea> = rects
            .iter()
            .filter(|r| r.width > 0.0 && r.height > 0.0)
            .map(|r| ClientArea::left(r.x, r.y, r.width, r.height))
            .collect();
        frame.set_client_areas(areas);
    }

    /// Non-Windows no-op stub.
    #[cfg(not(windows))]
    pub(crate) fn set_client_areas(&self, _rects: &[TitleBarClientRect]) {}

    /// Switches user [`ThemeMode`] live, syncing `Theme`, `Metrics`, and DWM chrome.
    pub(crate) fn set_theme_mode(&self, component: &AppWindow, mode: ThemeMode) {
        self.theme_mode.set(mode);
        self.apply_os_appearance(component, query_os_appearance());
    }

    pub(crate) fn set_animations(&self, component: &AppWindow, setting: AnimationSetting) {
        self.animations.set(setting);
        keep_animations(setting);
        self.apply_os_appearance(component, query_os_appearance());
    }

    /// Combines `os` with the user's theme and contrast choices and shows the result.
    pub(crate) fn apply_os_appearance(&self, component: &AppWindow, os: PlatformAppearance) {
        let mut resolved = resolve_appearance(self.theme_mode.get(), os);
        if let Some(hc) = self.hc_override.get() {
            resolved.high_contrast = hc;
        }
        resolved.reduced_motion = reduces_motion(self.animations.get(), os.reduced_motion);
        self.last_appearance.set(resolved);
        apply_appearance_to_slint(component, resolved);
        if let Some(hwnd) = self.hwnd.get() {
            let status = apply_window_chrome(hwnd, resolved, self.want_mica.get());
            self.mica_active.set(status.mica_active);
        }
    }

    /// Toggles an explicit High Contrast override while keeping DWM/Mica in sync (`arch M-03`).
    pub(crate) fn toggle_high_contrast(&self, component: &AppWindow) -> bool {
        let next = !self.last_appearance.get().high_contrast;
        self.hc_override.set(Some(next));
        self.apply_os_appearance(component, query_os_appearance());
        next
    }

    /// Synchronizes `TitleBar.is-maximized` from native window state (`arch M-01`).
    pub(crate) fn sync_maximized_state(&self, component: &AppWindow) {
        let maximized = self
            .hwnd
            .get()
            .map_or_else(|| component.window().is_maximized(), is_window_maximized);
        component.set_is_maximized(maximized);
    }

    /// Returns whether Win11 Mica backdrop is currently active on the window.
    #[expect(dead_code, reason = "diagnostic/UI hook for backdrop indicator")]
    pub(crate) fn is_mica_active(&self) -> bool {
        self.mica_active.get()
    }

    /// Returns the last resolved [`PlatformAppearance`] pushed to Slint.
    #[expect(dead_code, reason = "diagnostic/UI hook for live appearance state")]
    pub(crate) fn current_appearance(&self) -> PlatformAppearance {
        self.last_appearance.get()
    }

    /// Detaches native subclass listeners cleanly before window shutdown.
    pub(crate) fn detach(&self) {
        if let Some(chrome) = self.live_chrome.borrow_mut().take() {
            chrome.detach();
        }
        #[cfg(windows)]
        if let Some(frame) = &self.frame {
            let _ = frame.detach();
        }
    }
}

/// Applies a resolved [`PlatformAppearance`] to Slint `Theme` and `Metrics` globals.
pub(crate) fn apply_appearance_to_slint(component: &AppWindow, appearance: PlatformAppearance) {
    let theme = component.global::<Theme>();
    theme.set_prefers_dark(appearance.is_dark);
    theme.set_high_contrast(appearance.high_contrast);

    let accent = appearance.accent_rgba.unwrap_or_else(default_accent);
    theme.set_accent_color(rgba_to_slint(accent));
    theme.set_accent_text_on_fill(if cfg!(windows) {
        rgba_to_slint(pick_accent_foreground(accent))
    } else {
        // GNOME, Plasma and macOS write in white on every accent.
        Color::from_rgb_u8(255, 255, 255)
    });
    if !cfg!(windows) {
        // Links and marks on the canvas need more contrast than a filled button.
        let accent = rgba_to_slint(accent);
        theme.set_accent_text_light(accent.darker(0.25));
        theme.set_accent_text_dark(accent.brighter(0.35));
    }

    if let Some(hc) = appearance.high_contrast_palette {
        theme.set_hc_window(rgba_to_slint(hc.window));
        theme.set_hc_window_text(rgba_to_slint(hc.window_text));
        theme.set_hc_highlight(rgba_to_slint(hc.highlight));
        theme.set_hc_highlight_text(rgba_to_slint(hc.highlight_text));
        theme.set_hc_button_face(rgba_to_slint(hc.button_face));
        theme.set_hc_button_text(rgba_to_slint(hc.button_text));
        theme.set_hc_gray_text(rgba_to_slint(hc.gray_text));
        theme.set_hc_hotlight(rgba_to_slint(hc.hotlight));
    }

    let metrics = component.global::<Metrics>();
    metrics.set_reduced_motion(appearance.reduced_motion);
}

const fn reduces_motion(setting: AnimationSetting, system: bool) -> bool {
    match setting {
        AnimationSetting::FollowSystem => system,
        AnimationSetting::On => false,
        AnimationSetting::Reduced => true,
    }
}

/// If Windows shows no animations, the toolkit skips every one of them, whatever this app was
/// told. It asks Windows at the start and each time the window gets the keyboard, and has no
/// public way to say otherwise.
fn keep_animations(setting: AnimationSetting) {
    if cfg!(windows)
        && setting == AnimationSetting::On
        && let Ok(context) = slint::private_unstable_api::ensure_context()
    {
        // No preference. Everything that moves asks `Metrics.reduced-motion` instead.
        context.set_motion_preference(Default::default());
    }
}

const fn rgba_to_slint(rgba: [u8; 4]) -> Color {
    Color::from_argb_u8(rgba[3], rgba[0], rgba[1], rgba[2])
}

#[cfg(windows)]
pub(crate) fn extract_win32_hwnd(window: &slint::Window) -> Option<isize> {
    let handle = window.window_handle();
    let raw = handle.window_handle().ok()?;
    match raw.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
pub(crate) fn extract_win32_hwnd(_window: &slint::Window) -> Option<isize> {
    None
}
