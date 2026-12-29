//! Exercise the real Slint tree without a native window, user data, or a file picker.
#![forbid(unsafe_code)]

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, PlatformError, Rgb8Pixel};

use crate::chrome;
use crate::format::UiLocale;
use crate::{AppView, AppWindow, Library, LibraryDialog, Metrics, SearchState, Theme};

mod viewer;

thread_local! {
    /// Animation clock. Tests move it by hand, so every frame is reproducible.
    static CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> Duration {
        CLOCK.get()
    }
}

fn advance(ms: u64) {
    CLOCK.set(CLOCK.get() + Duration::from_millis(ms));
    platform::update_timers_and_animations();
}

fn click(window: &MinimalSoftwareWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    platform::update_timers_and_animations();
}

/// Renders after every running animation has settled.
fn render(window: &MinimalSoftwareWindow, tag: &str) {
    draw(window);
    advance(2_000);
    save(&draw(window), window.size(), tag);
}

fn draw(window: &MinimalSoftwareWindow) -> slint::SharedPixelBuffer<Rgb8Pixel> {
    window.request_redraw();
    let size = window.size();
    let mut buffer = slint::SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
    assert!(window.draw_if_needed(|r| {
        r.render(buffer.make_mut_slice(), size.width as usize);
    }));
    buffer
}

fn save(buffer: &slint::SharedPixelBuffer<Rgb8Pixel>, size: slint::PhysicalSize, tag: &str) {
    if let Some(dir) = std::env::var_os("ALBUMEN_TEST_FRAMES") {
        use std::io::Write;
        let name = format!("{tag}-{}x{}.rgb", size.width, size.height);
        let mut file = std::fs::File::create(PathBuf::from(dir).join(name)).expect("output");
        file.write_all(buffer.as_bytes()).expect("pixels");
    }
}

/// Answers navigation like the app does, without a library.
fn follow_navigation(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.global::<Library>().on_open_view(move |view| {
        if let Some(ui) = weak.upgrade() {
            let library = ui.global::<Library>();
            let has_grid = matches!(
                view,
                AppView::Timeline | AppView::Favorites | AppView::Search
            );
            library.set_shows_grid(has_grid);
            library.set_view(view);
        }
    });
    let weak = ui.as_weak();
    ui.global::<Library>().on_go_back(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Library>().invoke_open_view(AppView::Timeline);
        }
    });
}

fn press(window: &MinimalSoftwareWindow, text: impl Into<slint::SharedString>) {
    let text = text.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    platform::update_timers_and_animations();
}

#[test]
fn library_shell_across_sizes() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().expect("library window");
    ui.global::<Metrics>().set_reduced_motion(true);
    let library = ui.global::<Library>();
    library.set_can_add_folder(true);
    follow_navigation(&ui);
    let adds = Rc::new(Cell::new(0));
    let calls = adds.clone();
    library.on_add_folder(move || calls.set(calls.get() + 1));
    ui.show().expect("offscreen show");
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    for (width, height, scale, language) in [
        (1160., 760., 1., "zh_CN"),
        (360., 240., 1., "en"),
        (800., 500., 1.5, "zh_CN"),
        (660., 380., 2., "en"),
    ] {
        let size = format!("{width}x{height}");
        slint::select_bundled_translation(language).expect("locale");
        chrome::apply_desktop_style(&ui, UiLocale::from_tag(language));
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        window.set_size(LogicalSize::new(width, height));
        library.invoke_open_view(AppView::Timeline);
        ui.global::<Theme>().set_dark(scale > 1.);
        render(&window, "timeline");
        let sidebar = if width >= 1008. {
            248.
        } else if width >= 641. {
            48.
        } else {
            0.
        };
        assert_eq!(ui.get_sidebar_width(), sidebar, "{size}");
        assert_eq!(ui.get_client_left_w(), 40.);
        let captions = if cfg!(windows) { 138. } else { 0. };
        assert!(ui.get_client_right_x() + ui.get_client_right_w() <= width - captions);

        // The first run asks for a folder in the middle of the page.
        let before = adds.get();
        let middle = (width + sidebar) / 2.;
        let mut y = ui.get_content_top() + 20.;
        while adds.get() == before && y < height {
            click(&window, middle, y);
            y += 8.;
        }
        assert_eq!(adds.get(), before + 1, "add folder at {size}");

        // Opening the navigation above the content never resizes the photo grid.
        click(&window, 24., 24.);
        render(&window, "pane");
        if width >= 1008. {
            assert_eq!(ui.get_sidebar_width(), 48.);
            click(&window, 24., 24.);
        } else {
            assert_eq!(ui.get_sidebar_width(), sidebar);
        }
        click(&window, 24., height - 24.);
        assert_eq!(library.get_view(), AppView::Settings, "{size}");
        render(&window, "settings");
        if width == 1160. {
            settings_choices(&window, &ui);
        }
        press(&window, slint::platform::Key::Escape);
        assert_eq!(library.get_view(), AppView::Timeline, "{size}");

        for (view, tag) in [
            (AppView::Favorites, "favorites"),
            (AppView::Albums, "albums"),
            (AppView::Folders, "folders"),
            (AppView::Duplicates, "duplicates"),
        ] {
            library.invoke_open_view(view);
            render(&window, tag);
        }

        // A click on the search field opens the search page, ready to type.
        if width >= 641. {
            click(&window, width / 2., 24.);
            assert_eq!(library.get_view(), AppView::Search, "{size}");
            platform::update_timers_and_animations();
            press(&window, "a");
            assert_eq!(ui.global::<SearchState>().get_query(), "a");
        } else {
            click(&window, ui.get_client_right_x() + 16., 24.);
        }
        assert_eq!(library.get_view(), AppView::Search, "{size}");
        render(&window, "search");
        // The very first click reaches the filters.
        let search = ui.global::<SearchState>();
        let chip = ui.get_content_top() - 12. - 16.;
        click(&window, sidebar + 50., chip);
        assert!(search.get_filters_open(), "filters open at {size}");
        search.set_filters_open(false);
        ui.global::<SearchState>().set_query(Default::default());
        press(&window, slint::platform::Key::Escape);
        assert_eq!(library.get_view(), AppView::Timeline, "{size}");
    }

    // The exact widths at which the layout changes, in high contrast.
    ui.global::<Theme>().set_high_contrast(true);
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
    for (width, expected) in [(640., 0.), (641., 48.), (1007., 48.), (1008., 248.)] {
        window.set_size(LogicalSize::new(width, 540.));
        render(&window, "contrast");
        assert_eq!(ui.get_sidebar_width(), expected);
    }
    ui.global::<Theme>().set_high_contrast(false);
    dialogs_answer_the_keyboard(&window, &ui);
    viewer::exercise(&window, &ui);
    ui.hide().expect("hide");
}

/// Return confirms only what can be taken back, and Escape always leaves.
fn dialogs_answer_the_keyboard(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let library = ui.global::<Library>();
    let confirmed = Rc::new(Cell::new(0));
    let calls = confirmed.clone();
    library.on_confirm_dialog(move || calls.set(calls.get() + 1));
    let show = |dialog| {
        ui.global::<Library>().set_dialog(dialog);
        render(window, "dialog");
    };
    show(LibraryDialog::Recycle);
    press(window, slint::platform::Key::Return);
    assert_eq!(confirmed.get(), 1, "the recycle bin gives files back");
    show(LibraryDialog::DeleteAlbum);
    press(window, slint::platform::Key::Return);
    assert_eq!(confirmed.get(), 1, "a deleted album does not come back");
    show(LibraryDialog::Recycle);
    press(window, slint::platform::Key::Escape);
    assert_eq!(library.get_dialog(), LibraryDialog::None);

    // A new album needs a name, which can be typed at once.
    library.set_dialog_text(Default::default());
    show(LibraryDialog::NewAlbum);
    press(window, slint::platform::Key::Return);
    assert_eq!(confirmed.get(), 1);
    press(window, "x");
    assert_eq!(library.get_dialog_text(), "x");
    press(window, slint::platform::Key::Return);
    assert_eq!(confirmed.get(), 2);
    show(LibraryDialog::None);
}

/// Exercise the real popup delegates, including selecting above the current row.
fn settings_choices(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let settings = ui.global::<crate::SettingsState>();
    let selected = Rc::new(Cell::new(None));
    let calls = selected.clone();
    settings.on_set_auto_scan(move |n| calls.set(Some(("scan", n))));
    let calls = selected.clone();
    settings.on_set_theme_mode(move |n| calls.set(Some(("theme", n))));
    let calls = selected.clone();
    settings.on_set_animations(move |n| calls.set(Some(("animations", n))));
    let calls = selected.clone();
    settings.on_set_viewer_backdrop(move |n| calls.set(Some(("backdrop", n))));
    let calls = selected.clone();
    settings.on_set_filmstrip(move |n| calls.set(Some(("strip", n))));
    // Row centers in the wide, one-line layout. The popup aligns the current
    // entry with the control, and the entries are 36 logical pixels apart.
    for (label, y, current, target) in [
        ("scan", 226., 0, 1),
        ("theme", 398., 0, 2),
        ("animations", 458., 0, 1),
        ("backdrop", 518., 0, 2),
        ("strip", 578., 1, 0),
    ] {
        click(window, 1020., y);
        draw(window);
        advance(250);
        draw(window);
        click(window, 1020., y + (target - current) as f32 * 36.);
        draw(window);
        assert_eq!(selected.take(), Some((label, target)), "choice {label}");
    }
}
