//! Viewer animation, hit testing and auto-hide on the software window.
#![forbid(unsafe_code)]

use super::*;
use crate::ViewerState;

pub(super) fn exercise(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    viewer_transition(window, ui);
    interrupt_viewer_with_another_tile(window, ui);
    viewer_navigation_renews_controls(window, ui);
    window_buttons_join_the_viewer(window, ui);
    the_top_moves_the_window(window, ui);
    a_held_button_goes_on(window, ui);
    live_photo_input(window, ui);
    the_strip_can_be_pulled(window, ui);
}

const PHOTO: Rgb8Pixel = Rgb8Pixel {
    r: 250,
    g: 0,
    b: 250,
};

/// Bounding box of the photo's color as `(left, top, width, height)`.
fn photo_bounds(window: &MinimalSoftwareWindow, tag: &str) -> Option<(usize, usize, usize, usize)> {
    let frame = draw(window);
    save(&frame, window.size(), tag);
    let width = frame.width() as usize;
    let close = |a: u8, b: u8| a.abs_diff(b) < 12;
    let hits = frame
        .as_slice()
        .iter()
        .enumerate()
        .filter(|(_, p)| close(p.r, PHOTO.r) && close(p.g, PHOTO.g) && close(p.b, PHOTO.b))
        .map(|(i, _)| (i % width, i / width));
    let (mut left, mut top, mut right, mut bottom) = (usize::MAX, usize::MAX, 0, 0);
    for (x, y) in hits {
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }
    (left <= right).then(|| (left, top, right - left + 1, bottom - top + 1))
}

/// The photo grows out of its tile, can be interrupted, and returns to the tile.
fn viewer_transition(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    ui.global::<Metrics>().set_reduced_motion(false);
    ui.global::<Theme>().set_high_contrast(false);
    let viewer = ui.global::<ViewerState>();
    window.set_size(LogicalSize::new(800., 600.));
    advance(2_000);
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(60, 40);
    pixels.make_mut_slice().fill(PHOTO);
    viewer.set_preview(slint::Image::from_rgb8(pixels));
    viewer.set_has_preview(true);
    viewer.set_source_x(100.);
    viewer.set_source_y(400.);
    viewer.set_source_w(120.);
    viewer.set_source_h(120.);
    viewer.set_image_x(100.);
    viewer.set_image_y(100.);
    viewer.set_image_w(600.);
    viewer.set_image_h(400.);

    // The app sets everything at once, without a frame in between.
    viewer.set_open(true);
    let mut widths = Vec::new();
    for step in 0..12 {
        let bounds = photo_bounds(window, &format!("open-{step:02}")).expect("photo stays visible");
        widths.push(bounds.2);
        advance(33);
    }
    assert!(widths[0] <= 124, "starts at the tile: {widths:?}");
    assert!(
        widths[3] > 200 && widths[3] < 560,
        "is under way after 100 ms: {widths:?}"
    );
    advance(2_000);
    let open = photo_bounds(window, "open-end").expect("open");
    assert_eq!((open.0, open.2), (100, 600), "{open:?}");

    // After a question about the open photo, keys work in the viewer again.
    let moves = Rc::new(Cell::new(0));
    let calls = moves.clone();
    viewer.on_go(move |step| calls.set(calls.get() + step));
    ui.global::<Library>().set_dialog(LibraryDialog::Recycle);
    draw(window);
    press(window, slint::platform::Key::RightArrow);
    assert_eq!(moves.get(), 0, "the dialog keeps the keys");
    press(window, slint::platform::Key::Escape);
    draw(window);
    press(window, slint::platform::Key::RightArrow);
    assert_eq!(moves.get(), 1, "the viewer has the keys");
    advance(2_000);

    // Closing halfway and opening again continues from where the photo is.
    viewer.set_open(false);
    draw(window);
    advance(66);
    let closing = photo_bounds(window, "close-00")
        .expect("still flying back")
        .2;
    assert!(closing < 600 && closing > 120, "{closing}");
    viewer.set_open(true);
    let resumed = photo_bounds(window, "reopen").expect("resumed").2;
    assert!(resumed.abs_diff(closing) < 30, "{closing} -> {resumed}");
    advance(2_000);

    viewer.set_open(false);
    draw(window);
    advance(180);
    let landing = photo_bounds(window, "close-01").expect("near the tile");
    assert!(landing.2 < 200 && landing.1 > 300, "{landing:?}");
    advance(2_000);
    assert!(photo_bounds(window, "closed").is_none());

    // Reduced motion fades in place.
    ui.global::<Metrics>().set_reduced_motion(true);
    draw(window);
    viewer.set_open(true);
    draw(window);
    advance(140);
    let faded = photo_bounds(window, "reduced").map(|b| (b.0, b.2));
    advance(2_000);
    let settled = photo_bounds(window, "reduced-end").map(|b| (b.0, b.2));
    assert_eq!(settled, Some((100, 600)));
    assert!(faded.is_none() || faded == settled, "{faded:?}");
    viewer.set_open(false);
    advance(2_000);
}

/// The exiting viewer can still be painted, but the next press belongs to the grid.
fn interrupt_viewer_with_another_tile(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    use crate::{GridState, TileData};
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    let viewer = ui.global::<ViewerState>();
    let grid = ui.global::<GridState>();
    grid.set_tile_size(120.);
    grid.set_item_count(2);
    grid.set_tiles(slint::ModelRc::from(Rc::new(slint::VecModel::from(vec![
        TileData {
            valid: true,
            item_index: 0,
            x: 52.,
            y: 120.,
            ..Default::default()
        },
        TileData {
            valid: true,
            item_index: 1,
            x: 212.,
            y: 120.,
            ..Default::default()
        },
    ]))));
    let weak = ui.as_weak();
    viewer.on_close(move || weak.unwrap().global::<ViewerState>().set_open(false));
    let weak = ui.as_weak();
    let opened = Rc::new(Cell::new(-1));
    let which = opened.clone();
    grid.on_tile_clicked(move |item, _, _| {
        which.set(item);
        let ui = weak.unwrap();
        let viewer = ui.global::<ViewerState>();
        viewer.set_source_x(ui.get_sidebar_width() + 52. + 160. * item as f32);
        viewer.set_source_y(ui.get_content_top() + 120.);
        viewer.set_open(true);
    });
    for reduced in [false, true] {
        ui.global::<Metrics>().set_reduced_motion(reduced);
        render(window, "before-interrupt");
        let x = ui.get_sidebar_width() + 112.;
        let y = ui.get_content_top() + 180.;
        click(window, x, y);
        assert_eq!(opened.get(), 0);
        draw(window);
        advance(80);
        draw(window);
        press(window, slint::platform::Key::Escape);
        assert!(!viewer.get_open());
        draw(window);
        advance(16);
        draw(window);
        click(window, x + 160., y);
        assert_eq!(opened.get(), 1, "click during exit, reduced={reduced}");
        assert!(viewer.get_open());
        draw(window);
        advance(500);
        assert!(viewer.get_open());
        viewer.set_open(false);
        draw(window);
        advance(500);
    }
}

/// Repeated clicks at the same position produce no mouse movement.
fn viewer_navigation_renews_controls(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let viewer = ui.global::<ViewerState>();
    ui.global::<Metrics>().set_reduced_motion(false);
    viewer.set_has_next(true);
    let clicks = Rc::new(Cell::new(0));
    let calls = clicks.clone();
    viewer.on_go(move |delta| calls.set(calls.get() + delta));
    viewer.set_open(true);
    draw(window);
    advance(500);
    draw(window);

    // A first look is brief. Moving the pointer reveals the buttons for longer.
    advance(800);
    draw(window);
    advance(250);
    draw(window);
    click(window, 762., 300.);
    assert_eq!(clicks.get(), 0, "the first look should have ended");
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(410., 300.),
    });
    draw(window);
    advance(250);
    draw(window);
    for expected in 1..=4 {
        advance(1500);
        draw(window);
        advance(250);
        draw(window);
        click(window, 762., 300.);
        assert_eq!(clicks.get(), expected, "next button vanished while paging");
    }
    advance(3100);
    draw(window);
    advance(500);
    draw(window);
    click(window, 762., 300.);
    assert_eq!(clicks.get(), 4, "controls should hide when idle");
    viewer.set_open(false);
    draw(window);
    advance(500);
}

/// Pixels of the close button's red in the area where the native frame takes its clicks.
fn close_button_red(window: &MinimalSoftwareWindow, tag: &str) -> usize {
    let frame = draw(window);
    save(&frame, window.size(), tag);
    let width = frame.width() as usize;
    let pixels = frame.as_slice().iter().enumerate();
    let area = pixels.filter(|(i, _)| i % width >= width - 46 && i / width < 48);
    let red = area.filter(|(_, p)| p.r > 170 && p.g < 80 && p.b < 70);
    red.count()
}

/// Windows lets the app draw the buttons of the window. They leave the title bar for the bar
/// above the photo and stay where the native frame takes the clicks.
fn window_buttons_join_the_viewer(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let metrics = ui.global::<Metrics>();
    let viewer = ui.global::<ViewerState>();
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    metrics.set_reduced_motion(false);
    ui.global::<Theme>().set_prefers_dark(false);
    // The host can be macOS. Windows has no traffic lights on the left.
    let host_buttons = (metrics.get_buttons_left(), metrics.get_buttons_right());
    metrics.set_buttons_left(0.);
    metrics.set_windows_chrome(true);
    metrics.set_buttons_right(138.);
    viewer.set_in_library(true);
    viewer.set_filename("IMG_2041.jpg".into());
    viewer.set_position("3 / 128".into());
    viewer.set_zoom_label("100 %".into());
    for (width, height) in [(1160., 760.), (800., 600.), (500., 400.), (360., 240.)] {
        window.set_size(LogicalSize::new(width, height));
        viewer.set_image_x(0.);
        viewer.set_image_y(0.);
        viewer.set_image_w(width);
        viewer.set_image_h(height);
        render(window, "buttons-rest");
        ui.set_caption_hover(3);
        draw(window);
        advance(500);
        assert!(close_button_red(window, "buttons-library") > 46 * 48 - 120);

        // On the way there and back, the button is never gone.
        for (open, tag) in [(true, "buttons-open"), (false, "buttons-close")] {
            viewer.set_open(open);
            for step in 0..12 {
                let red = close_button_red(window, &format!("{tag}-{step:02}"));
                assert!(red > 700, "{tag} {step}: {red} red pixels at {width}");
                advance(33);
            }
        }

        viewer.set_open(true);
        draw(window);
        advance(500);
        draw(window);
        let end = ui.get_client_right_x() + ui.get_client_right_w();
        assert_eq!(
            end,
            width - 138.,
            "the controls end where the buttons begin"
        );
        assert!(ui.get_client_left_x() + ui.get_client_left_w() < ui.get_client_right_x());

        // They stay under the pointer, leave with the other controls, and come back as soon as
        // the native frame reports the pointer again.
        advance(5_200);
        draw(window);
        advance(500);
        assert!(close_button_red(window, "buttons-kept") > 700);
        ui.set_caption_hover(0);
        draw(window);
        advance(3_000);
        draw(window);
        advance(500);
        draw(window);
        ui.set_caption_hover(3);
        assert_eq!(close_button_red(window, "buttons-resting"), 0);
        advance(500);
        assert!(close_button_red(window, "buttons-back") > 700);
        ui.set_caption_hover(0);
        viewer.set_open(false);
        draw(window);
        advance(500);
    }

    // Full screen has no window buttons, and the native frame leaves the corner alone.
    window.set_size(LogicalSize::new(1160., 760.));
    viewer.set_fullscreen(true);
    viewer.set_open(true);
    ui.set_caption_hover(3);
    draw(window);
    advance(500);
    assert_eq!(close_button_red(window, "buttons-fullscreen"), 0);
    let end = ui.get_client_right_x() + ui.get_client_right_w();
    assert_eq!(end, 1160. - 12.);
    ui.set_caption_hover(0);
    viewer.set_fullscreen(false);
    viewer.set_open(false);
    draw(window);
    advance(500);

    // The system draws them on the left (macOS), one on each side (elementary OS), or not
    // inside the window at all.
    metrics.set_windows_chrome(false);
    for (left, right) in [(78., 0.), (46., 46.), (0., 0.)] {
        metrics.set_buttons_left(left);
        metrics.set_buttons_right(right);
        for (width, height) in [(1160., 760.), (641., 400.), (360., 240.)] {
            window.set_size(LogicalSize::new(width, height));
            let inside = |margin: f32| {
                let (x, w) = (ui.get_client_left_x(), ui.get_client_left_w());
                let (from, to) = (ui.get_client_right_x(), ui.get_client_right_w());
                assert!(
                    x >= left.max(margin) && x + w < from,
                    "{x} {w} {from} at {width}"
                );
                assert!(
                    from + to <= width - right.max(margin),
                    "{from} {to} at {width}"
                );
            };
            draw(window);
            inside(0.);
            viewer.set_open(true);
            draw(window);
            advance(100);
            save(
                &draw(window),
                window.size(),
                &format!("sides-{left}-{right}-half"),
            );
            advance(500);
            save(
                &draw(window),
                window.size(),
                &format!("sides-{left}-{right}"),
            );
            inside(12.);
            viewer.set_open(false);
            draw(window);
            advance(500);
        }
    }
    metrics.set_buttons_left(host_buttons.0);
    metrics.set_buttons_right(host_buttons.1);
    chrome::apply_desktop_style(ui, UiLocale::En);
}

/// Dragging between the bars belongs to the window, everywhere else to the photo.
fn the_top_moves_the_window(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let viewer = ui.global::<ViewerState>();
    let moved = Rc::new(Cell::new(0));
    let calls = moved.clone();
    viewer.on_pan_by(move |_, _| calls.set(calls.get() + 1));
    let drag = |y: f32| {
        let button = PointerEventButton::Left;
        let at = |x| LogicalPosition::new(x, y);
        window.dispatch_event(WindowEvent::PointerPressed {
            position: at(560.),
            button,
        });
        for x in [570., 590., 620.] {
            window.dispatch_event(WindowEvent::PointerMoved { position: at(x) });
        }
        window.dispatch_event(WindowEvent::PointerReleased {
            position: at(620.),
            button,
        });
        moved.take() > 0
    };
    ui.global::<Metrics>().set_windows_chrome(false);
    window.set_size(LogicalSize::new(1160., 760.));
    viewer.set_open(true);
    draw(window);
    advance(500);
    draw(window);
    assert!(!drag(24.), "the window moves, not the photo");
    assert!(drag(60.), "the photo moves below the bars");
    viewer.set_fullscreen(true);
    draw(window);
    assert!(drag(24.), "a full screen stays where it is");
    viewer.set_fullscreen(false);
    viewer.set_open(false);
    draw(window);
    advance(500);
    chrome::apply_desktop_style(ui, UiLocale::En);
}

fn live_photo_input(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    let weak = ui.as_weak();
    state.on_toggle_live(move || {
        let ui = weak.unwrap();
        let state = ui.global::<ViewerState>();
        state.set_live_playing(!state.get_live_playing());
    });
    state.set_is_live(true);
    open_at_800(window, ui);
    let space = || slint::platform::Key::Space.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: space() });
    assert!(state.get_live_playing());
    window.dispatch_event(WindowEvent::KeyPressRepeated { text: space() });
    assert!(state.get_live_playing());
    window.dispatch_event(WindowEvent::KeyReleased { text: space() });
    assert!(!state.get_live_playing());
    // The compact layout starts with the Live button, followed by the disclosure.
    window.set_size(LogicalSize::new(500., 400.));
    draw(window);
    click(window, ui.get_client_right_x() + 20., 28.);
    assert!(
        state.get_live_playing(),
        "a click plays past pointer release"
    );
    state.set_live_playing(false);
    window.dispatch_event(WindowEvent::KeyPressed { text: space() });
    assert!(state.get_live_playing());
    state.set_live_playing(false);
    window.dispatch_event(WindowEvent::KeyPressRepeated { text: space() });
    window.dispatch_event(WindowEvent::KeyReleased { text: space() });
    assert!(
        !state.get_live_playing(),
        "ending while held must not restart playback"
    );
    state.set_is_live(false);
    close(window, ui);
}

fn frames(window: &MinimalSoftwareWindow, count: usize) {
    for frame in 0..count {
        advance(16);
        // Drawing all of them takes long in a debug build and shows nothing more.
        if frame % 4 == 0 || frame + 1 == count {
            draw(window);
        }
    }
}

fn open_at_800(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    window.set_size(LogicalSize::new(800., 600.));
    ui.global::<Metrics>().set_reduced_motion(false);
    ui.global::<ViewerState>().set_open(true);
    frames(window, 40);
}

fn close(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    ui.global::<ViewerState>().set_open(false);
    frames(window, 40);
}

/// How far the frame around the open photo is from the middle of the strip.
fn off_center(window: &MinimalSoftwareWindow) -> f32 {
    let frame = draw(window);
    let width = frame.width() as usize;
    // Above the pictures of the others, which are smaller.
    let rows = &frame.as_slice()[555 * width..560 * width];
    let white = |p: &Rgb8Pixel| p.r > 235 && p.g > 235 && p.b > 235;
    let hits = rows.iter().enumerate().filter(|(_, p)| white(p));
    let columns: Vec<usize> = hits.map(|(i, _)| i % width).collect();
    let (Some(left), Some(right)) = (columns.iter().min(), columns.iter().max()) else {
        return f32::INFINITY;
    };
    ((left + right) as f32 / 2. - 400.).abs()
}

/// Holding the button pages on and on, and letting go is not one more click.
fn a_held_button_goes_on(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let viewer = ui.global::<ViewerState>();
    viewer.set_has_prev(true);
    viewer.set_has_next(true);
    let steps = Rc::new(Cell::new(0));
    let calls = steps.clone();
    viewer.on_go(move |delta| calls.set(calls.get() + delta));
    open_at_800(window, ui);
    let button = PointerEventButton::Left;
    for (x, direction) in [(762., 1), (38., -1)] {
        let position = LogicalPosition::new(x, 300.);
        steps.set(0);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        frames(window, 15);
        assert_eq!(steps.get(), 0, "a click is not cut short");
        frames(window, 125);
        let held = steps.get() * direction;
        assert!((12..40).contains(&held), "{held} photos in two seconds");
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        frames(window, 40);
        assert_eq!(steps.get() * direction, held, "it stops at once");
        click(window, x, 300.);
        frames(window, 40);
        assert_eq!(steps.get() * direction, held + 1, "one click, one photo");
    }
    close(window, ui);
}

/// The strip follows the pointer, and what passes the middle is the open photo.
fn the_strip_can_be_pulled(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let viewer = ui.global::<ViewerState>();
    let items: Vec<_> = (-20..=20)
        .map(|at| crate::StripItem {
            valid: true,
            at,
            ..Default::default()
        })
        .collect();
    viewer.set_strip(slint::ModelRc::from(Rc::new(slint::VecModel::from(items))));
    viewer.set_has_strip(true);
    viewer.set_strip_size(1);
    viewer.set_strip_first(-20);
    viewer.set_strip_last(20);
    viewer.set_strip_place(0);
    viewer.set_strip_glides(true);
    let weak = ui.as_weak();
    let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
    let passed = seen.clone();
    viewer.on_skim_to(move |at| {
        passed.borrow_mut().push(at);
        weak.unwrap().global::<ViewerState>().set_strip_place(at);
    });
    let chosen = Rc::new(Cell::new(0));
    let calls = chosen.clone();
    viewer.on_open_from_strip(move |at| calls.set(at));
    open_at_800(window, ui);

    let button = PointerEventButton::Left;
    let at = |x| LogicalPosition::new(x, 560.);
    let pull = |to: f32, hold: usize| {
        window.dispatch_event(WindowEvent::PointerMoved { position: at(400.) });
        // They come back first, if they have left.
        frames(window, 20);
        window.dispatch_event(WindowEvent::PointerPressed {
            position: at(400.),
            button,
        });
        for step in 1..=10 {
            let x = 400. + (to - 400.) * step as f32 / 10.;
            window.dispatch_event(WindowEvent::PointerMoved { position: at(x) });
            frames(window, 1);
            let off = off_center(window);
            assert!(
                off < 24.,
                "the open photo stays in the middle: {off}, to {to}, step {step}, at {}",
                viewer.get_strip_place()
            );
        }
        frames(window, hold);
        window.dispatch_event(WindowEvent::PointerReleased {
            position: at(to),
            button,
        });
    };
    // 34 px for each photo. The first few pixels only tell a pull from a click.
    pull(400. - 34. * 5. - 17., 30);
    frames(window, 60);
    let place = viewer.get_strip_place();
    assert_eq!(place, 5, "{:?}", seen.borrow());
    assert_eq!(*seen.borrow(), [1, 2, 3, 4, 5], "none is left out");
    assert_eq!(chosen.get(), 0, "letting go chooses nothing");

    // Let go while it moves, and it rolls on for a while.
    pull(400. + 34. * 5. + 17., 0);
    frames(window, 200);
    let rolled = viewer.get_strip_place();
    assert!((-20..-3).contains(&rolled), "{rolled}");
    frames(window, 60);
    assert_eq!(viewer.get_strip_place(), rolled, "it comes to rest");

    // A held button rolls it the same way.
    let weak = ui.as_weak();
    let steps = seen.clone();
    viewer.on_go(move |by| {
        let ui = weak.unwrap();
        let state = ui.global::<ViewerState>();
        let at = state.get_strip_place() + by;
        steps.borrow_mut().push(at);
        state.set_strip_place(at);
    });
    viewer.set_strip_place(0);
    viewer.set_has_next(true);
    frames(window, 40);
    seen.borrow_mut().clear();
    let position = LogicalPosition::new(762., 300.);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    frames(window, 26);
    for _ in 0..20 {
        frames(window, 4);
        let off = off_center(window);
        assert!(off < 24., "the open photo stays in the middle: {off}");
    }
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    frames(window, 40);
    let place = viewer.get_strip_place();
    assert!((6..=20).contains(&place), "{place}");
    assert_eq!(*seen.borrow(), (1..=place).collect::<Vec<_>>());
    assert!(off_center(window) < 2.);

    // It ends where the photos end.
    for _ in 0..4 {
        pull(790., 0);
        frames(window, 200);
    }
    assert_eq!(viewer.get_strip_place(), -20);

    // A click still opens the photo below the pointer.
    viewer.set_strip_place(0);
    // The controls have left in the meantime.
    window.dispatch_event(WindowEvent::PointerMoved { position: at(440.) });
    frames(window, 40);
    click(window, 440., 560.);
    assert_eq!(chosen.get(), 1);
    close(window, ui);
    viewer.set_has_strip(false);
    viewer.set_strip(Default::default());
}

/// The line under the pen lies exactly where the photo has it once the pen is lifted, however
/// thick it is and wherever it was drawn.
#[test]
fn a_drawn_line_lies_where_the_photo_will_have_it() {
    use crate::{EditState, EditTool};
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.global::<Metrics>().set_reduced_motion(true);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(1000., 700.));
    ui.global::<ViewerState>().set_open(true);
    let edit = ui.global::<EditState>();
    edit.set_photo_w(600.);
    edit.set_photo_h(400.);
    edit.set_crop_w(600.);
    edit.set_crop_h(400.);
    edit.set_view_w(600.);
    edit.set_view_h(400.);
    edit.set_ready(true);
    edit.set_open(true);
    edit.set_tool(EditTool::Draw);
    edit.set_line_color(slint::Color::from_rgb_u8(255, 0, 0));

    // A photo with a red square around each place.
    let photo = |places: &[(u32, u32)]| {
        let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(600, 400);
        for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
            let (x, y) = (i as u32 % 600, i as u32 / 600);
            let near = |&(px, py): &(u32, u32)| {
                (px - 5..px + 5).contains(&x) && (py - 5..py + 5).contains(&y)
            };
            let is_red = places.iter().any(near);
            *pixel = if is_red { [255, 0, 0] } else { [90; 3] }.into();
        }
        slint::Image::from_rgb8(pixels)
    };
    let middle = || {
        draw(&window);
        let frame = draw(&window);
        let red = |(i, p): (usize, &Rgb8Pixel)| (p.r > 200 && p.g < 40).then_some(i);
        let red: Vec<usize> = frame
            .as_slice()
            .iter()
            .enumerate()
            .filter_map(red)
            .collect();
        assert!(red.len() > 4, "{}", red.len());
        let mean = |of: &dyn Fn(usize) -> usize| {
            red.iter().map(|i| of(*i) as f32).sum::<f32>() / red.len() as f32
        };
        (mean(&|i| i % 1000), mean(&|i| i / 1000))
    };
    advance(2_000);
    for place in [(40, 40), (560, 40), (300, 200), (560, 360)] {
        edit.set_photo(photo(&[place]));
        edit.set_line("".into());
        let there = middle();
        edit.set_photo(photo(&[]));
        let seen = [[place.0 as f32 / 600., place.1 as f32 / 400.]];
        edit.set_line(crate::shell::editor::outline(&seen, [600., 400.]).into());
        let mut thin = None;
        for width in [3., 12., 40.] {
            edit.set_line_width(width);
            let line = middle();
            let away = |from: (f32, f32)| (line.0 - from.0).hypot(line.1 - from.1);
            // This renderer scales a picture in coarse steps, which adds up to 3 px.
            assert!(
                away(there) < 3.5,
                "{place:?} with {width}: {there:?}, but {line:?}"
            );
            assert!(
                away(*thin.get_or_insert(line)) < 1.,
                "{place:?} with {width}: {thin:?}, but {line:?}"
            );
        }
    }
}

/// Swipes go through the bar of a video, which is there even after it has faded out.
#[test]
fn a_swipe_over_the_controls_of_a_video_reaches_the_photo() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(1000., 700.));
    let state = ui.global::<ViewerState>();
    state.set_open(true);
    state.set_is_video(true);
    state.set_playing(true);
    let picture = slint::SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
        &[0, 200, 0].repeat(160 * 90),
        160,
        90,
    );
    state.set_preview(slint::Image::from_rgb8(picture));
    state.set_has_preview(true);
    let moved = Rc::new(Cell::new(0.));
    let sum = moved.clone();
    state.on_scroll_photo(move |dx, _, _, _, _, _| {
        sum.set(sum.get() + dx);
        0
    });
    advance(5_000);
    draw(&window);
    for y in [660., 350., 24.] {
        let position = LogicalPosition::new(500., y);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: -8.,
            delta_y: 1.,
        });
        assert_eq!(moved.replace(0.), -8., "at {y}");
    }
    // There is something to move before the first frame was decoded.
    let left_edge = |window: &MinimalSoftwareWindow| {
        let frame = draw(window);
        let row = &frame.as_slice()[350 * 1000..351 * 1000];
        row.iter().position(|p| p.g > 150 && p.r < 60)
    };
    assert_eq!(left_edge(&window), Some(0));
    state.set_swiping(true);
    state.set_swipe(60.);
    advance(16);
    let edge = left_edge(&window).expect("the picture");
    assert!((36..60).contains(&edge), "most of the way at once: {edge}");
    advance(48);
    assert_eq!(left_edge(&window), Some(60), "and all of it soon");
}

/// Whoever opens a photo wants to see it. The bars leave soon unless the pointer really moves,
/// and after that they stay for longer.
#[test]
fn the_bars_leave_sooner_after_opening_and_trembling_does_not_count() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(1000., 700.));
    let state = ui.global::<ViewerState>();
    let point = |x: f32, y: f32| {
        let position = LogicalPosition::new(x, y);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        advance(1);
    };
    let wait = |ms: u64| {
        for _ in 0..ms / 50 {
            advance(50);
        }
    };
    // The empty viewer is dark, and the bars are lighter.
    let bars = || {
        let frame = draw(&window);
        let row = &frame.as_slice()[24 * 1000..25 * 1000];
        row.iter().any(|p| p.r > 60)
    };
    // In the middle, and where the bar will be.
    for (x, y) in [(500., 350.), (900., 28.)] {
        point(x, y);
        state.set_open(true);
        wait(400);
        for i in 0..4 {
            point(x + (i % 2) as f32 * 3., y + (i % 3) as f32 * 2.);
        }
        assert!(bars(), "they are there at first");
        wait(1_200);
        assert!(!bars(), "trembling does not hold them");
        for i in 0..4 {
            point(x - (i % 2) as f32 * 3., y);
        }
        wait(200);
        assert!(!bars(), "nor does it bring them back");
        point(500., 380.);
        point(500., 420.);
        wait(300);
        assert!(bars(), "a movement does");
        wait(2_000);
        assert!(bars(), "and they stay for longer now");
        wait(1_500);
        assert!(!bars());
        state.set_open(false);
        wait(1_000);
    }
}

/// Two fingers pull the strip like a hand does, in the viewer and in the settings.
#[test]
fn two_fingers_pull_the_strip_and_let_it_roll() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(1000., 700.));
    let state = ui.global::<ViewerState>();
    state.set_has_strip(true);
    state.set_strip_first(-40);
    state.set_strip_last(40);
    let weak = ui.as_weak();
    state.on_skim_to(move |at| weak.unwrap().global::<ViewerState>().set_strip_place(at));
    state.set_open(true);
    advance(500);
    draw(&window);
    let position = LogicalPosition::new(500., 660.);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    let swipe = |by: f32| {
        window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: by,
            delta_y: 1.,
        });
        advance(16);
    };
    // Slowly, one photo per width of a picture.
    for _ in 0..40 {
        swipe(-3.4);
    }
    let pulled = state.get_strip_place();
    assert!((3..=4).contains(&pulled), "{pulled}");
    for _ in 0..40 {
        advance(16);
    }
    assert_eq!(
        state.get_strip_place(),
        pulled,
        "slow fingers set nothing off"
    );
    for _ in 0..12 {
        swipe(20.);
    }
    let left = state.get_strip_place();
    assert!(left < pulled - 5, "{left}");
    let pointer = ui.global::<crate::Pointer>();
    pointer.set_lifted(pointer.get_lifted() + 1);
    for _ in 0..120 {
        advance(16);
    }
    assert!(state.get_strip_place() < left - 5, "it rolls on");
}

/// Pictures for a strip. All are gray except for the one at `marked`, which is green.
fn marked_strip(marked: i32) -> slint::ModelRc<crate::StripItem> {
    let paint = |pixel: [u8; 3]| {
        let pixels = pixel.repeat(16);
        slint::Image::from_rgb8(slint::SharedPixelBuffer::clone_from_slice(&pixels, 4, 4))
    };
    let (gray, green) = (paint([90, 90, 90]), paint([0, 255, 0]));
    let items = (-20..=20).map(|at| crate::StripItem {
        valid: true,
        at,
        has_image: true,
        image: if at == marked { &green } else { &gray }.clone(),
        ..Default::default()
    });
    slint::ModelRc::new(slint::VecModel::from_iter(items))
}

/// The middle of everything that is green.
fn mark(window: &MinimalSoftwareWindow) -> Option<LogicalPosition> {
    let frame = draw(window);
    let width = frame.width() as usize;
    let (mut x, mut y, mut count) = (0., 0., 0.);
    for (i, pixel) in frame.as_slice().iter().enumerate() {
        if pixel.g > 120 && pixel.r < 100 && pixel.b < 100 && pixel.g - pixel.r > 80 {
            x += (i % width) as f32 + 0.5;
            y += (i / width) as f32 + 0.5;
            count += 1.;
        }
    }
    (count > 100.).then(|| LogicalPosition::new(x / count, y / count))
}

/// One press moves the strip by one photo without a jump, and a held key keeps it in even motion.
/// The strip in the settings is there to show that, so it does the same.
#[test]
fn the_strip_glides_with_the_arrow_keys_in_the_viewer_and_in_the_settings() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.global::<Metrics>().set_reduced_motion(false);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(1700., 800.));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    follow_navigation(&ui);

    /// From one small picture to the next.
    const STEP: f32 = 34.4;
    let trace = |keys: &[usize], count: usize| -> Vec<f32> {
        let mut last = mark(&window).expect("the marked picture").x;
        let moved = (0..count).map(|frame| {
            if keys.contains(&frame) {
                press(&window, platform::Key::RightArrow);
            }
            advance(16);
            let x = mark(&window).expect("the marked picture").x;
            std::mem::replace(&mut last, x) - x
        });
        moved.collect()
    };
    let glides = |place: &str| {
        let once = trace(&[0], 20);
        let far: f32 = once.iter().sum();
        assert!((far - STEP).abs() < 1.5, "{place}: {far} px, {once:?}");
        let largest = once.iter().copied().fold(0., f32::max);
        assert!(largest < 12., "{place}: it jumps by {largest} px, {once:?}");
        assert!(once.iter().all(|&by| by > -0.6), "{place}: {once:?}");
        assert!(once[14..].iter().sum::<f32>() < 1.5, "{place}: {once:?}");

        // As fast as a keyboard repeats.
        let held = trace(&[0, 2, 4, 6, 8], 30);
        let far: f32 = held.iter().sum();
        assert!((far - STEP * 5.).abs() < 1.5, "{place}: {far} px, {held:?}");
        let even = held[5..10].iter().all(|by| (11. ..20.).contains(by));
        assert!(even, "{place}: {held:?}");
        (once, held)
    };

    let viewer = ui.global::<ViewerState>();
    viewer.set_strip(marked_strip(7));
    viewer.set_has_strip(true);
    viewer.set_has_next(true);
    viewer.set_strip_size(1);
    viewer.set_strip_first(-20);
    viewer.set_strip_last(20);
    viewer.set_strip_glides(true);
    let weak = ui.as_weak();
    viewer.on_go(move |by| {
        let ui = weak.unwrap();
        let state = ui.global::<ViewerState>();
        state.set_strip_place(state.get_strip_place() + by);
    });
    viewer.set_open(true);
    frames(&window, 40);
    let in_viewer = glides("viewer");
    viewer.set_open(false);
    frames(&window, 40);

    let settings = ui.global::<crate::SettingsState>();
    settings.set_strip(marked_strip(7));
    settings.set_strip_reach(20);
    settings.set_has_sample(true);
    ui.global::<Library>().invoke_open_view(AppView::Settings);
    frames(&window, 60);
    super::scroll_settings(&window, 200.);
    let place = mark(&window).expect("the strip in the settings");
    window.dispatch_event(WindowEvent::PointerMoved { position: place });
    frames(&window, 20);
    assert_eq!(glides("settings"), in_viewer);
}

/// The bright version of a photo lies above the window, so it may only be there while nothing
/// else is, and has to leave room for the controls.
#[test]
fn the_light_of_a_photo_waits_for_it_and_makes_way() {
    use slint::Model;
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    ui.global::<Metrics>().set_reduced_motion(false);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(1000., 700.));
    let state = ui.global::<ViewerState>();
    let told: Rc<RefCell<Option<crate::PhotoLight>>> = Rc::default();
    let seen = told.clone();
    state.on_place_light(move |light| {
        seen.replace(Some(light));
    });
    let strength = || told.borrow().as_ref().map_or(0., |light| light.strength);
    let picture = slint::SharedPixelBuffer::<Rgb8Pixel>::new(100, 70);
    state.set_image(slint::Image::from_rgb8(picture));
    state.set_has_image(true);
    state.set_image_w(1000.);
    state.set_image_h(700.);
    state.set_source_w(120.);
    state.set_source_h(120.);
    state.set_has_next(true);
    frames(&window, 2);
    state.set_open(true);
    state.set_has_light(true);
    frames(&window, 6);
    assert_eq!(strength(), 0., "the photo is still on its way");
    frames(&window, 40);
    let half = strength();
    assert!(half > 0. && half < 1., "it comes up slowly: {half}");
    frames(&window, 60);
    assert_eq!(strength(), 1.);
    let holes = |light: &crate::PhotoLight| -> Vec<_> {
        let holes = light.holes.iter();
        holes.filter(|h| h.opacity > 0. && h.width > 0.).collect()
    };
    // The bars leave by themselves after a second, and the light takes their place.
    let light = told.borrow().clone().expect("light");
    assert_eq!((light.x, light.y), (0., 0.));
    assert_eq!((light.width, light.height), (1000., 700.));
    assert!(holes(&light).is_empty(), "{:?}", holes(&light));
    for x in [500., 540., 580.] {
        window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, 350.),
        });
        frames(&window, 20);
    }
    let light = told.borrow().clone().expect("light");
    assert_eq!(light.strength, 1.);
    let there = holes(&light);
    let covers = |x: f32, y: f32| {
        let is_in = |h: &crate::PhotoHole| {
            (h.x..h.x + h.width).contains(&x) && (h.y..h.y + h.height).contains(&y)
        };
        there.iter().any(is_in)
    };
    assert!(
        covers(20., 28.) && covers(980., 28.),
        "both bars: {there:?}"
    );
    assert!(covers(962., 350.), "the button for the next photo");
    assert!(
        covers(38., 350.),
        "the other one stays, although there is no photo before this one"
    );
    assert!(!covers(500., 350.));

    // Whatever else happens, it is gone within a frame, and comes back afterwards.
    let is_gone = |why: &str| {
        frames(&window, 1);
        assert_eq!(strength(), 0., "{why}");
    };
    let comes_back = |why: &str| {
        frames(&window, 90);
        assert_eq!(strength(), 1., "{why}");
    };
    ui.global::<Library>().set_dialog(LibraryDialog::Recycle);
    is_gone("below a dialog");
    ui.global::<Library>().set_dialog(LibraryDialog::None);
    comes_back("the dialog has closed");
    state.set_page_moves(true);
    state.set_page(state.get_page() + 1.);
    is_gone("while the photo moves");
    comes_back("the photo has arrived");
    state.set_status("Loading…".into());
    is_gone("below a message");
    state.set_status(Default::default());
    comes_back("the message has gone");
    ui.set_status_text("Saved".into());
    frames(&window, 20);
    let light = told.borrow().clone().expect("light");
    assert_eq!(light.strength, 1.);
    let toast = holes(&light).into_iter().any(|h| h.y > 600. && h.x < 500.);
    assert!(toast, "a message below leaves a hole: {:?}", holes(&light));
    state.set_open(false);
    is_gone("the viewer closes");
}

/// A window with motion in it, and nothing but the photo that a test puts there.
fn moving_window(width: f32, height: f32) -> (Rc<MinimalSoftwareWindow>, AppWindow) {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::En);
    let metrics = ui.global::<Metrics>();
    metrics.set_reduced_motion(false);
    metrics.set_software(true);
    ui.show().unwrap();
    window.set_size(LogicalSize::new(width, height));
    frames(&window, 4);
    (window, ui)
}

const LEFT_END: Rgb8Pixel = Rgb8Pixel { r: 250, g: 0, b: 0 };
const RIGHT_END: Rgb8Pixel = Rgb8Pixel { r: 0, g: 0, b: 250 };

/// Three to two, with a tenth of another color at both ends.
fn photo_with_ends() -> slint::Image {
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(300, 200);
    for (at, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        *pixel = match at % 300 {
            0..30 => LEFT_END,
            270.. => RIGHT_END,
            _ => PHOTO,
        };
    }
    slint::Image::from_rgb8(pixels)
}

/// Where the left end, the middle and the right end are in a row of the window.
fn spans(window: &MinimalSoftwareWindow, y: usize, tag: &str) -> [Option<(usize, usize)>; 3] {
    let frame = draw(window);
    save(&frame, window.size(), tag);
    let width = frame.width() as usize;
    let row = &frame.as_slice()[y * width..(y + 1) * width];
    [LEFT_END, PHOTO, RIGHT_END].map(|color| {
        let is_it = |p: &Rgb8Pixel| {
            p.r.abs_diff(color.r) < 12 && p.g.abs_diff(color.g) < 12 && p.b.abs_diff(color.b) < 12
        };
        let first = row.iter().position(is_it)?;
        Some((first, row.iter().rposition(is_it)? + 1))
    })
}

const TILE: (f32, f32, f32) = (300., 500., 120.);

fn look_at_photo(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.set_image(photo_with_ends());
    state.set_has_image(true);
    state.set_source_x(TILE.0);
    state.set_source_y(TILE.1);
    state.set_source_w(TILE.2);
    state.set_source_h(TILE.2);
    state.set_quick(true);
    state.set_open(true);
    frames(window, 40);
}

#[test]
fn a_look_shows_the_whole_photo_and_goes_back_into_its_tile() {
    let (window, ui) = moving_window(1200., 800.);
    look_at_photo(&window, &ui);
    let state = ui.global::<ViewerState>();
    let room = state
        .invoke_quick_room_w(1200.)
        .min(state.invoke_quick_room_h(800.) * 1.5);
    let [Some(left), Some(middle), Some(right)] = spans(&window, 400, "look-open") else {
        panic!("both ends of the photo are there");
    };
    let near = |a: usize, b: f32| (a as f32 - b).abs() <= 3.;
    assert!(near(right.1 - left.0, room), "{left:?} {right:?} {room}");
    assert!(
        near(left.1 - left.0, room / 10.),
        "nothing is cut off: {left:?}"
    );
    assert!(near(right.1 - right.0, room / 10.), "{right:?}");
    assert!(near(middle.1 - middle.0, room * 0.8), "{middle:?}");

    // Whatever is there in the last frame lies on the tile. A photo is wider than that, so its
    // ends used to stick out on both sides and vanish all at once.
    state.set_open(false);
    let mut widths = Vec::new();
    let y = (TILE.1 + TILE.2 / 2.) as usize;
    for step in 0..40 {
        let seen = spans(&window, y, &format!("look-leaves-{step:02}"));
        let seen: Vec<_> = seen.into_iter().flatten().collect();
        let from = seen.iter().map(|span| span.0).min();
        let to = seen.iter().map(|span| span.1).max();
        if let Some((from, to)) = from.zip(to) {
            widths.push((from, to));
        }
        advance(8);
    }
    let last = widths.last().expect("it was seen on its way");
    let (from, to) = (TILE.0 as usize, (TILE.0 + TILE.2) as usize);
    assert!(
        last.0 + 4 >= from && last.1 <= to + 4,
        "the last frame is {last:?} and the tile {from}..{to}: {widths:?}"
    );
}

#[test]
fn a_look_grows_into_the_viewer() {
    let (window, ui) = moving_window(1200., 800.);
    look_at_photo(&window, &ui);
    let state = ui.global::<ViewerState>();
    let width = |tag: &str| {
        let [left, _, right] = spans(&window, 400, tag);
        right.expect("right end").1 - left.expect("left end").0
    };
    let before = width("expand-before");
    // What `AppShell::expand_quick_view` does. The photo starts from where the look is.
    let (w, h) = (before as f32, before as f32 / 1.5);
    state.set_quick(false);
    state.set_source_x((1200. - w) / 2.);
    state.set_source_y((800. - h) / 2.);
    state.set_source_w(w);
    state.set_source_h(h);
    state.set_image_w(1200.);
    state.set_image_h(800.);
    let mut widths = Vec::new();
    for step in 0..60 {
        widths.push(width(&format!("expand-{step:02}")));
        advance(16);
    }
    assert!(
        widths[0].abs_diff(before) <= 6,
        "it starts where the look was: {before}, {widths:?}"
    );
    assert!(widths[59] >= 1196, "{widths:?}");
    let on_the_way = widths.iter().filter(|&&w| w > before + 20 && w < 1180);
    assert!(on_the_way.count() >= 5, "it does not jump: {widths:?}");
}

#[test]
fn clicking_on_after_the_last_photo_does_nothing() {
    let (window, ui) = moving_window(1000., 700.);
    let state = ui.global::<ViewerState>();
    state.set_image(photo_with_ends());
    state.set_has_image(true);
    state.set_image_w(1000.);
    state.set_image_h(667.);
    state.set_has_prev(true);
    state.set_has_next(true);
    state.set_open(true);
    frames(&window, 50);
    let log = Rc::new(RefCell::new(Vec::new()));
    let (calls, weak) = (log.clone(), ui.as_weak());
    state.on_go(move |by| {
        calls.borrow_mut().push(format!("go {by}"));
        // This was the last one.
        weak.unwrap().global::<ViewerState>().set_has_next(false);
    });
    let calls = log.clone();
    state.on_toggle_zoom(move |_, _| calls.borrow_mut().push("zoom".to_owned()));
    let calls = log.clone();
    state.on_pan_by(move |_, _| calls.borrow_mut().push("pan".to_owned()));
    for _ in 0..5 {
        click(&window, 1000. - 38., 350.);
        frames(&window, 6);
    }
    assert_eq!(*log.borrow(), ["go 1"]);
    // The photo next to the button still listens.
    click(&window, 500., 350.);
    frames(&window, 6);
    click(&window, 500., 350.);
    assert_eq!(*log.borrow(), ["go 1", "zoom"]);
}

/// The bars, the strip and the information are pieces of the same dark glass, also in front of a
/// backdrop that is as light as the theme. The editor writes on that backdrop.
#[test]
fn glass_above_a_photo_is_dark_on_every_backdrop() {
    let (window, ui) = moving_window(1200., 800.);
    let theme = ui.global::<Theme>();
    theme.set_prefers_dark(false);
    theme.set_viewer_background(crate::ViewerBackground::FollowTheme);
    let state = ui.global::<ViewerState>();
    state.set_image(photo_with_ends());
    state.set_has_image(true);
    state.set_image_x(300.);
    state.set_image_y(300.);
    state.set_image_w(300.);
    state.set_image_h(200.);
    state.set_info_open(true);
    ui.global::<crate::MetaState>().set_has_target(true);
    state.set_open(true);
    let light = |x: usize, y: usize, tag: &str| {
        let frame = draw(&window);
        save(&frame, window.size(), tag);
        let p = frame.as_slice()[y * 1200 + x];
        (u32::from(p.r) + u32::from(p.g) + u32::from(p.b)) / 3
    };
    // Never in light colors first. They would lie on the place of the panel for a while.
    let mut panel = Vec::new();
    for step in 0..60 {
        panel.push(light(1000, 700, &format!("glass-{step:02}")));
        advance(16);
    }
    let arrived = panel.iter().position(|&light| light < 110).expect("panel");
    let before = &panel[..arrived];
    let in_between = before.iter().filter(|light| (110..230).contains(*light));
    assert!(in_between.count() <= 3, "only its shadow: {panel:?}");
    assert!(
        panel[arrived..].iter().all(|&light| light < 110),
        "{panel:?}"
    );
    assert!(light(1000, 700, "glass-end") < 110, "the panel");
    assert!(light(100, 700, "glass-end") > 225, "the backdrop");
    assert!(theme.get_dark());
    ui.global::<crate::EditState>().set_open(true);
    frames(&window, 40);
    assert!(!theme.get_dark(), "dark words on the light backdrop");
    assert!(light(20, 400, "glass-editor") > 225);
    ui.global::<crate::EditState>().set_open(false);
    frames(&window, 60);
    assert!(theme.get_dark());
}
