//! Viewer animation, hit testing and auto-hide on the software window.
#![forbid(unsafe_code)]

use super::*;
use crate::ViewerState;

pub(super) fn exercise(window: &MinimalSoftwareWindow, ui: &AppWindow) {
    viewer_transition(window, ui);
    interrupt_viewer_with_another_tile(window, ui);
    viewer_navigation_renews_controls(window, ui);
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

    // Each click is less than 2.5 s after the last. The sequence crosses
    // the original deadline twice, with time for the fade to finish.
    for expected in 1..=4 {
        advance(1500);
        draw(window);
        advance(250);
        draw(window);
        click(window, 762., 300.);
        assert_eq!(clicks.get(), expected, "next button vanished while paging");
    }
    advance(2600);
    draw(window);
    advance(500);
    draw(window);
    click(window, 762., 300.);
    assert_eq!(clicks.get(), 4, "controls should hide when idle");
    viewer.set_open(false);
    draw(window);
    advance(500);
}
