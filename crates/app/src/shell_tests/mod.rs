//! Exercise the real Slint tree without a native window, user data, or a file picker.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, PlatformError, Rgb8Pixel};

use crate::chrome;
use crate::format::UiLocale;
use crate::{AppView, AppWindow, Library, LibraryDialog, Metrics, SearchState, Theme};

pub(crate) mod library;
mod moments;
mod paging;
mod peek;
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

pub(crate) fn advance(ms: u64) {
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

pub(crate) fn draw(window: &MinimalSoftwareWindow) -> slint::SharedPixelBuffer<Rgb8Pixel> {
    window.request_redraw();
    let size = window.size();
    let mut buffer = slint::SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
    assert!(window.draw_if_needed(|r| {
        r.render(buffer.make_mut_slice(), size.width as usize);
    }));
    buffer
}

pub(crate) fn save(
    buffer: &slint::SharedPixelBuffer<Rgb8Pixel>,
    size: slint::PhysicalSize,
    tag: &str,
) {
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
fn large_photo_switches_between_overview_and_detail() {
    use crate::{EditState, ViewerState};
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.global::<Metrics>().set_reduced_motion(true);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(800., 540.));
    let state = ui.global::<ViewerState>();
    let make = |pixel: [u8; 3]| {
        slint::Image::from_rgb8(slint::SharedPixelBuffer::clone_from_slice(
            &pixel.repeat(80 * 60),
            80,
            60,
        ))
    };
    state.set_image(make([221, 66, 44]));
    state.set_has_image(true);
    state.set_open(true);
    state.set_image_x(-3072.);
    state.set_image_y(-4370.);
    state.set_image_w(6944.);
    state.set_image_h(9280.);
    state.set_detail(make([32, 202, 70]));
    state.set_detail_x(3000. / 6944.);
    state.set_detail_y(4300. / 9280.);
    state.set_detail_w(960. / 6944.);
    state.set_detail_h(680. / 9280.);
    render(&window, "detail");
    let center = |frame: &slint::SharedPixelBuffer<Rgb8Pixel>| frame.as_slice()[270 * 800 + 400];
    assert!(center(&draw(&window)).g > 175);
    state.set_image_x(-3540.);
    render(&window, "overview");
    assert!(center(&draw(&window)).r > 190);
    let edit = ui.global::<EditState>();
    edit.set_ready(true);
    let mut sample = slint::SharedPixelBuffer::<Rgb8Pixel>::new(640, 400);
    for (i, pixel) in sample.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i % 640, i / 640);
        *pixel = if y < 245 {
            Rgb8Pixel {
                r: (80 + y / 2) as u8,
                g: (165 + y / 4) as u8,
                b: 232,
            }
        } else {
            Rgb8Pixel {
                r: 38,
                g: (145 - (y - 245) / 2) as u8,
                b: 138,
            }
        };
        if (x as i32 - 435).pow(2) + (y as i32 - 139).pow(2) < 68 * 68 {
            *pixel = Rgb8Pixel {
                r: 255,
                g: 217,
                b: 127,
            };
        }
        if y < 270 && y > 106 + x.abs_diff(202) * 2 / 3 {
            *pixel = Rgb8Pixel {
                r: 49,
                g: 100,
                b: 108,
            };
        }
        if y < 285 && y > 125 + x.abs_diff(555) * 3 / 4 {
            *pixel = Rgb8Pixel {
                r: 21,
                g: 81,
                b: 90,
            };
        }
    }
    let image = slint::Image::from_rgb8(sample);
    edit.set_photo(image.clone());
    edit.set_photo_w(640.);
    edit.set_photo_h(400.);
    let keep = |x: f32, w: f32| {
        edit.set_crop_x(x);
        edit.set_view_x(x);
        edit.set_crop_w(w);
        edit.set_view_w(w);
        edit.set_crop_h(400.);
        edit.set_view_h(400.);
    };
    keep(0., 640.);
    edit.set_width("640".into());
    edit.set_height("400".into());
    edit.set_open(true);
    render(&window, "editor");
    // The controls lie where those of the viewer were, and take clicks there.
    let end = ui.get_client_right_x() + ui.get_client_right_w();
    let left = ui.global::<Metrics>().get_buttons_right().max(12.);
    assert_eq!(end, 800. - left);

    // An edge reports how far it was pulled in pixels of the photo, the middle moves it.
    let pulled = Rc::new(RefCell::new(Vec::new()));
    let calls = pulled.clone();
    edit.on_grab(move |x, y| calls.borrow_mut().push((x as f32, y as f32)));
    let calls = pulled.clone();
    edit.on_pull(move |x, y| calls.borrow_mut().push((x, y)));
    let settled = Rc::new(Cell::new(0));
    let calls = settled.clone();
    edit.on_settle(move || calls.set(calls.get() + 1));
    // 540 - 52 for the tools - 60 for the scale - 64 for the bars.
    let scale = (364.0_f32 / 400.).min((800. - 64.) / 640.);
    let (mid, high) = (400., 64. + 364. / 2.);
    let button = PointerEventButton::Left;
    let drag = |from: (f32, f32), to: (f32, f32)| {
        let at = |(x, y)| LogicalPosition::new(x, y);
        window.dispatch_event(WindowEvent::PointerMoved { position: at(from) });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: at(from),
            button,
        });
        window.dispatch_event(WindowEvent::PointerMoved { position: at(to) });
        window.dispatch_event(WindowEvent::PointerReleased {
            position: at(to),
            button,
        });
        platform::update_timers_and_animations();
    };
    drag((mid + 320. * scale, high), (mid + 280. * scale, high));
    drag((mid, high), (mid + 10. * scale, high));
    let seen = pulled.take();
    assert_eq!((seen[0], seen[2]), ((1., 0.), (0., 0.)));
    assert!((seen[1].0 + 40.).abs() < 0.5 && (seen[3].0 - 10.).abs() < 0.5);
    assert_eq!(settled.get(), 2);

    // Saving is offered once there is something to save, and starts nothing by itself.
    let wrote = Rc::new(Cell::new(0));
    let copy = wrote.clone();
    edit.on_save(move |replace| copy.set(if replace { 2 } else { 1 }));
    click(&window, end - 30., 28.);
    render(&window, "save-unchanged");
    edit.set_changed(true);
    edit.set_can_undo(true);
    edit.set_can_replace(true);
    click(&window, end - 30., 28.);
    render(&window, "save-choice");
    assert_eq!(wrote.get(), 0);
    // The first choice is the one that can do no harm.
    click(&window, end - 60., 74.);
    assert_eq!(wrote.get(), 1);
    advance(300);
    click(&window, end - 30., 28.);
    render(&window, "save-choice-again");
    click(&window, end - 60., 110.);
    render(&window, "replace");
    assert_eq!(wrote.get(), 1, "replacing asks again");
    press(&window, slint::platform::Key::Escape);
    advance(300);
    render(&window, "replace-dismissed");
    assert!(edit.get_open());

    // Leaving with changes asks, without them it does not.
    let closed = Rc::new(Cell::new(0));
    let calls = closed.clone();
    edit.on_close(move || calls.set(calls.get() + 1));
    press(&window, slint::platform::Key::Escape);
    render(&window, "leave");
    assert_eq!(closed.get(), 0);
    press(&window, slint::platform::Key::Escape);
    advance(300);
    edit.set_changed(false);
    render(&window, "stay");
    press(&window, slint::platform::Key::Escape);
    assert_eq!(closed.get(), 1);

    // What is covered is given as places on what is kept.
    let received = Rc::new(Cell::new(None));
    let seen = received.clone();
    edit.on_cover(move |x0, y0, x1, y1| seen.set(Some([x0, y0, x1, y1])));
    edit.set_tool(crate::EditTool::Cover);
    advance(300);
    draw(&window);
    drag(
        (mid - 160. * scale, high - 100. * scale),
        (mid + 160. * scale, high + 100. * scale),
    );
    render(&window, "covered");
    let places = received.take().unwrap();
    for (place, expected) in places.into_iter().zip([0.25, 0.25, 0.75, 0.75]) {
        assert!((place - expected).abs() < 0.01, "{places:?}");
    }
    for (tool, tag) in [
        (crate::EditTool::Crop, "crop"),
        (crate::EditTool::Draw, "draw"),
        (crate::EditTool::Resize, "resize"),
    ] {
        edit.set_tool(tool);
        for (width, height) in [(800., 400.), (500., 600.), (360., 240.)] {
            window.set_size(LogicalSize::new(width, height));
            render(&window, &format!("editor-{tag}"));
        }
    }
    window.set_size(LogicalSize::new(800., 540.));
    let plot = crate::shell::plot(
        albumen_core_api::editor::histogram(image.to_rgba8().unwrap().as_bytes()).as_ref(),
    );
    assert!(plot.has_data && plot.red.starts_with("M0 340L0") && plot.luminance.starts_with('M'));
    edit.set_open(false);
    advance(500);
    draw(&window);
    advance(500);
    window.set_size(LogicalSize::new(1160., 760.));
    state.set_image_x(50.);
    state.set_image_y(70.);
    state.set_image_w(800.);
    state.set_image_h(500.);
    state.set_detail_w(0.);
    state.set_image(image);
    state.set_info_open(true);
    ui.global::<crate::MetaState>().set_plot(plot);
    ui.global::<crate::MetaState>().set_has_target(true);
    render(&window, "info-graph");
    state.set_open(false);
    let batch = ui.global::<crate::BatchInfoState>();
    batch.set_title("Edit Info of 3 Photos".into());
    batch.set_can_undo(true);
    batch.set_phase(crate::BatchInfoPhase::Edit);
    window.set_size(LogicalSize::new(360., 240.));
    render(&window, "batch-small");
    batch.set_phase(crate::BatchInfoPhase::None);
    let library = ui.global::<Library>();
    library.set_can_add_folder(true);
    chrome::apply_desktop_style(&ui, UiLocale::ZhCn);
    slint::select_bundled_translation("zh_CN").unwrap();
    ui.global::<Theme>().set_prefers_dark(false);
    window.set_size(LogicalSize::new(1160., 760.));
    library.set_setup_open(true);
    let response = Rc::new(Cell::new(None));
    let called = response.clone();
    library.on_finish_setup(move |confirm| called.set(Some(confirm)));
    render(&window, "Albumen-confirm-drives");
    assert!(response.get().is_none());
    press(&window, slint::platform::Key::Escape);
    assert_eq!(response.get(), Some(false));
    library.set_setup_open(false);
    render(&window, "Albumen-start-home");
    ui.hide().unwrap();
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
    library.on_index_photos(move || calls.set(calls.get() + 1));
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
        ui.global::<Theme>().set_prefers_dark(scale > 1.);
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
        click(
            &window,
            ui.get_client_left_x() + ui.get_client_left_w() / 2.,
            24.,
        );
        render(&window, "pane");
        if width >= 1008. {
            assert_eq!(ui.get_sidebar_width(), 48.);
            click(
                &window,
                ui.get_client_left_x() + ui.get_client_left_w() / 2.,
                24.,
            );
        } else {
            assert_eq!(ui.get_sidebar_width(), sidebar);
        }
        click(&window, 24., height - 24.);
        assert_eq!(library.get_view(), AppView::Settings, "{size}");
        render(&window, "settings");
        if width == 1160. {
            settings_choices(&window, &ui);
            scroll_settings(&window, -57.);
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
    sidebar_unfolds(&window, &ui);
    timeline_levels(&window, &ui);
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
    show(LibraryDialog::Recycle);
    press(window, slint::platform::Key::Escape);
    assert_eq!(library.get_dialog(), LibraryDialog::None);

    // A renamed album needs a name, which can be typed at once.
    library.set_dialog_text(Default::default());
    show(LibraryDialog::RenameAlbum);
    press(window, slint::platform::Key::Return);
    assert_eq!(confirmed.get(), 1);
    press(window, "x");
    assert_eq!(library.get_dialog_text(), "x");
    press(window, slint::platform::Key::Return);
    assert_eq!(confirmed.get(), 2);
    show(LibraryDialog::None);
}

/// Folders unfold below their page, and the labels stay in place while the pane opens.
fn sidebar_unfolds(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let library = ui.global::<Library>();
    ui.global::<Metrics>().set_reduced_motion(false);
    ui.global::<Theme>().set_prefers_dark(false);
    window.set_size(LogicalSize::new(1160., 760.));
    library.invoke_open_view(AppView::Timeline);
    let opened = Rc::new(Cell::new(-1));
    let calls = opened.clone();
    library.on_open_album(move |index| calls.set(index));
    let folders = ["2023", "2024", "Camera"].map(|name| crate::NavItem {
        label: name.into(),
        count: "1,204".into(),
        ..Default::default()
    });
    library.set_nav_albums(slint::ModelRc::from(folders));
    library.set_favorites_count("12".into());
    render(window, "sidebar");

    // The first folder is at this height, or Duplicates once the folders are folded away.
    let first = 185.;
    let film = |tag: &str| {
        for step in 0..10 {
            save(
                &draw(window),
                window.size(),
                &format!("sidebar-{tag}-{step:02}"),
            );
            advance(33);
        }
        render(window, &format!("sidebar-{tag}"));
    };
    click(window, 100., first);
    assert_eq!(opened.take(), 0);
    click(window, 224., 148.);
    film("fold");
    click(window, 100., first);
    assert_eq!(opened.get(), 0, "albums folded");
    click(window, 100., 698.);
    assert_eq!(library.get_view(), AppView::Duplicates);
    click(window, 224., 148.);
    film("unfold");

    // The narrow pane has no room for them. Clicks go to the page below instead.
    click(
        window,
        ui.get_client_left_x() + ui.get_client_left_w() / 2.,
        24.,
    );
    film("close");
    assert_eq!(ui.get_sidebar_width(), 48.);
    library.invoke_open_view(AppView::Timeline);
    click(window, 24., 698.);
    assert_eq!(library.get_view(), AppView::Duplicates);
    click(
        window,
        ui.get_client_left_x() + ui.get_client_left_w() / 2.,
        24.,
    );
    film("open");
    opened.set(-1);
    click(window, 100., first);
    assert_eq!(opened.get(), 0);

    library.set_nav_albums(Default::default());
    library.set_favorites_count(Default::default());
    library.invoke_open_view(AppView::Timeline);
    ui.global::<Metrics>().set_reduced_motion(true);
    render(window, "sidebar-end");
}

/// Years, months and all photos: the switch stays in place, and cards answer clicks and keys.
fn timeline_levels(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    use crate::{GridState, PeriodCard, PeriodLevel, Periods};
    let library = ui.global::<Library>();
    let state = ui.global::<Periods>();
    library.invoke_open_view(AppView::Timeline);
    ui.global::<GridState>().set_item_count(9);
    let cards = [20., 330., 640.].map(|x| PeriodCard {
        label: "2024".into(),
        count: "3".into(),
        x,
        y: 8.,
        ..Default::default()
    });
    state.set_cards(slint::ModelRc::from(cards));
    state.set_card_width(300.);
    state.set_card_height(180.);
    state.set_columns(3);
    state.set_content_height(212.);
    let weak = ui.as_weak();
    state.on_choose(move |level| {
        let ui = weak.unwrap();
        ui.global::<Periods>().set_level(level);
        let all = level == PeriodLevel::All;
        ui.global::<Library>().set_shows_grid(all);
    });
    let opened = Rc::new(Cell::new(-1));
    let calls = opened.clone();
    state.on_open(move |index| calls.set(index));

    for (width, height) in [(1160., 760.), (360., 400.)] {
        window.set_size(LogicalSize::new(width, height));
        render(window, "level-all");
        // From the right: All, Months, Years, each at the same place on every level.
        for (from_right, level) in [
            (157., PeriodLevel::Years),
            (99., PeriodLevel::Months),
            (41., PeriodLevel::All),
            (157., PeriodLevel::Years),
        ] {
            click(window, width - from_right, 76.);
            assert_eq!(state.get_level(), level, "{from_right} at {width}");
            render(window, "level");
        }
        opened.set(-1);
        let first = ui.get_sidebar_width() + 40.;
        click(window, first, ui.get_content_top() + 60.);
        assert_eq!(opened.get(), 0, "a click opens the period at {width}");
        press(window, slint::platform::Key::Tab);
        state.set_current(0);
        draw(window);
        press(window, slint::platform::Key::RightArrow);
        draw(window);
        press(window, slint::platform::Key::Return);
        assert_eq!(opened.get(), 1, "the arrow keys lead to the next one");
        state.set_current(-1);
        state.invoke_choose(PeriodLevel::All);
        render(window, "level-end");
    }
    ui.global::<GridState>().set_item_count(0);
}

/// Moves the settings page up by `by` pixels.
pub(crate) fn scroll_settings(window: &MinimalSoftwareWindow, by: f32) {
    window.dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(700., 330.),
        delta_x: 0.,
        delta_y: -by,
    });
    for _ in 0..30 {
        advance(16);
        draw(window);
    }
}

/// What scans leave out can be changed row by row.
fn skipped_places(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let settings = ui.global::<crate::SettingsState>();
    let done = Rc::new(std::cell::RefCell::new(Vec::new()));
    let calls = done.clone();
    settings.on_toggle_skip_documents(move || calls.borrow_mut().push("documents".into()));
    let calls = done.clone();
    settings.on_toggle_skip_app_folders(move || calls.borrow_mut().push("apps".into()));
    let calls = done.clone();
    settings.on_toggle_skip_hidden(move || calls.borrow_mut().push("hidden".into()));
    let calls = done.clone();
    settings.on_include_folder(move |n| calls.borrow_mut().push(format!("include {n}")));
    let calls = done.clone();
    settings.on_exclude_folder(move || calls.borrow_mut().push("exclude".into()));
    let folder = |name: &str| crate::RootItem {
        name: name.into(),
        path: format!("D:\\{name}").into(),
    };
    let folders = [folder("Scans"), folder("Wallpapers")];
    settings.set_has_documents(true);
    settings.set_skipped("文档、聊天软件、隐藏的文件夹、Scans、Wallpapers".into());
    settings.set_excluded(slint::ModelRc::new(slint::VecModel::from_iter(folders)));
    // One row says it all, and below it the others are where they were.
    render(window, "settings-skipped-closed");
    let rows = |window| {
        for row in 0..6 {
            click(window, 1108., 283. + row as f32 * 60.);
        }
    };
    click(window, 600., 223.);
    draw(window);
    advance(80);
    render(window, "settings-skipped");
    rows(window);
    let expected = [
        "documents",
        "apps",
        "hidden",
        "include 0",
        "include 1",
        "exclude",
    ];
    assert_eq!(*done.borrow(), expected);
    done.borrow_mut().clear();
    click(window, 600., 223.);
    draw(window);
    advance(600);
    draw(window);
    settings.set_has_documents(false);
    settings.set_excluded(slint::ModelRc::default());
    draw(window);
}

/// Exercise the real popup delegates, including selecting above the current row.
fn settings_choices(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    skipped_places(window, ui);
    let settings = ui.global::<crate::SettingsState>();
    let selected = Rc::new(Cell::new(None));
    let calls = selected.clone();
    settings.on_set_auto_scan(move |n| calls.set(Some(("scan", n))));
    let calls = selected.clone();
    settings.on_set_theme_mode(move |n| calls.set(Some(("theme", n))));
    let calls = selected.clone();
    settings.on_set_language(move |n| calls.set(Some(("language", n))));
    let calls = selected.clone();
    settings.on_set_animations(move |n| calls.set(Some(("animations", n))));
    let calls = selected.clone();
    settings.on_set_viewer_backdrop(move |n| calls.set(Some(("backdrop", n))));
    let calls = selected.clone();
    settings.on_set_filmstrip(move |n| calls.set(Some(("strip", n))));
    // Row centers in the wide, one-line layout. The popup aligns the current
    // entry with the control, and the entries are 36 logical pixels apart.
    for (label, y, current, target) in [
        ("scan", 286., 0, 1),
        ("language", 398., 0, 2),
        ("theme", 458., 0, 2),
        ("animations", 518., 0, 1),
        ("backdrop", 578., 0, 2),
        ("strip", 638., 1, 0),
    ] {
        if label == "language" {
            // There is room for all of the next rows and their menus.
            scroll_settings(window, 57.);
        }
        click(window, 1020., y);
        draw(window);
        advance(250);
        draw(window);
        click(window, 1020., y + (target - current) as f32 * 36.);
        draw(window);
        assert_eq!(selected.take(), Some((label, target)), "choice {label}");
    }
}
