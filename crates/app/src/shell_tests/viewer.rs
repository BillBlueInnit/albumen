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
