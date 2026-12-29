//! Exercise the real Slint tree without a native window, user data, or a file picker.
#![forbid(unsafe_code)]

use super::*;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{LogicalPosition, LogicalSize, PlatformError, Rgb8Pixel};

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn click(window: &MinimalSoftwareWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    platform::update_timers_and_animations();
}

fn render(window: &MinimalSoftwareWindow, tag: &str) {
    platform::update_timers_and_animations();
    window.request_redraw();
    let size = window.size();
    let mut buffer = slint::SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
    assert!(window.draw_if_needed(|r| {
        r.render(buffer.make_mut_slice(), size.width as usize);
    }));
    if let Some(dir) = std::env::var_os("ALBUMEN_TEST_FRAMES") {
        use std::io::Write;
        let name = format!("{tag}-{}x{}.rgb", size.width, size.height);
        let mut file = std::fs::File::create(PathBuf::from(dir).join(name)).expect("output");
        file.write_all(buffer.as_bytes()).expect("pixels");
    }
}

#[test]
fn library_shell_across_sizes() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().expect("library window");
    ui.global::<Metrics>().set_reduced_motion(true);
    ui.set_library_enabled(true);
    let adds = Rc::new(Cell::new(0));
    let calls = adds.clone();
    ui.on_settings_add_folder(move || calls.set(calls.get() + 1));
    ui.show().expect("offscreen show");
    for (width, height, scale, language) in [
        (1080., 700., 1., "zh_CN"),
        (360., 240., 1., "en"),
        (800., 500., 1.5, "zh_CN"),
        (660., 380., 2., "en"),
    ] {
        slint::select_bundled_translation(language).expect("locale");
        chrome::apply_desktop_style(&ui, UiLocale::from_tag(language));
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        window.set_size(LogicalSize::new(width, height));
        ui.set_active_view(AppView::Timeline);
        ui.global::<Theme>().set_dark(scale > 1.);
        render(&window, "timeline");
        let top = ui.get_content_top();
        let sidebar = ui.get_sidebar_width();
        let expected = if width >= 1008. {
            232.
        } else if width >= 641. {
            48.
        } else {
            0.
        };
        assert_eq!(sidebar, expected);
        assert_eq!(ui.get_titlebar_client_left_w(), 40.);
        let captions = if cfg!(windows) { 138. } else { 0. };
        assert!(
            ui.get_titlebar_client_right_x() + ui.get_titlebar_client_right_w() <= width - captions
        );
        let before = adds.get();
        let button_y = (height + top) / 2. + if height - top >= 250. { 62. } else { 26. };
        click(&window, (width + sidebar) / 2., button_y);
        assert_eq!(adds.get(), before + 1, "add folder at {width}x{height}");

        click(&window, 24., 24.);
        render(&window, "pane");
        if width >= 1008. {
            assert_eq!(ui.get_sidebar_width(), 48.);
            click(&window, 24., 24.);
        } else {
            assert_eq!(
                ui.get_sidebar_width(),
                sidebar,
                "a flyout must not resize the grid"
            );
        }
        click(&window, 24., height - 24.);
        assert_eq!(ui.get_active_view(), AppView::Settings);
        render(&window, "settings");
        if width < 641. {
            click(&window, 24., 24.);
        }
        click(&window, 24., 70.);
        assert_eq!(ui.get_active_view(), AppView::Timeline);
        if width >= 641. {
            click(&window, 24., 150.);
            assert_eq!(ui.get_active_view(), AppView::Folders);
            render(&window, "folders");
            click(&window, 24., 203.);
            assert!(ui.get_dedupe_open());
            render(&window, "duplicates");
            click(&window, 24., 110.);
            assert!(ui.get_albums_open());
            render(&window, "albums");
            click(&window, width / 2., 24.);
            window.dispatch_event(WindowEvent::KeyPressed { text: "a".into() });
            window.dispatch_event(WindowEvent::KeyReleased { text: "a".into() });
        } else {
            click(&window, ui.get_titlebar_client_right_x() + 16., 24.);
        }
        assert!(ui.get_search_open());
        render(&window, "search");
        ui.set_search_query(Default::default());
        window.dispatch_event(WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
        assert!(!ui.get_search_open());
        assert_eq!(ui.get_active_view(), AppView::Timeline);
    }
    // Exercise the exact transition widths and the portable vector symbols.
    // The same search query survives switching between inline and title search.
    ui.global::<Metrics>().set_windows_chrome(false);
    ui.global::<Theme>().set_high_contrast(true);
    ui.set_search_query("mountain".into());
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
    for (width, expected) in [(640., 0.), (641., 48.), (1007., 48.), (1008., 232.)] {
        window.set_size(LogicalSize::new(width, 540.));
        render(&window, "contrast");
        assert_eq!(ui.get_sidebar_width(), expected);
        assert_eq!(ui.get_search_query().as_str(), "mountain");
    }
    let selected_root = Rc::new(Cell::new(-1));
    let selected = selected_root.clone();
    ui.on_folder_select_root(move |id| selected.set(id));
    ui.set_folder_roots(ModelRc::new(VecModel::from(vec![FolderRootItem {
        volume_id: 7,
        label: "Pictures".into(),
        ..Default::default()
    }])));
    render(&window, "folder-link");
    click(&window, 64., 190.);
    assert_eq!(selected_root.get(), 7);
    assert_eq!(ui.get_active_view(), AppView::Folders);
    ui.hide().expect("hide");
}
