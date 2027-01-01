//! Exercise the real key handler, controller, strip model and preview pixels together.
#![forbid(unsafe_code)]

use super::*;
use crate::shell_tests::{advance, draw, library::setup, save};
use albumen_core_api::{CoreEvent, STRIP_GENERATION, ThumbnailPixels};
use slint::Model;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, WindowEvent};

#[test]
fn numbered_photos_stay_in_order_through_bursts_reversals_and_refresh() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window.clone(), UiLocale::En);
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let state = ui.global::<ViewerState>();
    let path = |n| std::env::temp_dir().join(format!("albumen-navigation/{n:02}.jpg"));
    // 02 and 06 are offline. The live grid has already changed underneath this snapshot.
    let numbers = [1u8, 3, 4, 5, 7, 8, 9];
    let pixels = |n| ThumbnailPixels {
        item_id: FileId(i64::from(n)),
        generation: STRIP_GENERATION,
        width: 2,
        height: 2,
        rgba8: [n, 12, 23, 255].repeat(4),
    };
    with_shell(|shell| {
        shell
            .viewer
            .borrow_mut()
            .attach_worker(std::sync::Arc::new(|_| {}));
        for n in numbers {
            shell.strip_picture_loaded(&pixels(n));
        }
        let around = numbers.map(|n| (pixels(n).item_id, path(n))).to_vec();
        shell.open_with_hint(
            path(1),
            OpenHint {
                around,
                size: Some((2, 2)),
                preview: shell.strip.stand_in(FileId(1)),
                ..Default::default()
            },
        );
    });
    advance(500);
    let mut trace = Vec::new();
    let mut check = |at: usize| {
        let n = numbers[at];
        let name = format!("{n:02}.jpg");
        let current = state.get_strip_place();
        let row = state
            .get_strip()
            .iter()
            .find(|r| r.valid && r.at == current);
        with_shell(|shell| {
            let v = shell.viewer.borrow();
            let id = shell.viewer_item().unwrap();
            let filename = v.current_path().unwrap().file_name().unwrap();
            eprintln!(
                "id={id:?} path={filename:?} index={} title={} position={} strip={current} selected={:?}",
                v.current_index(),
                state.get_filename(),
                state.get_position(),
                row.as_ref().map(|r| &r.label)
            );
            trace.push(id.0);
            assert_eq!(v.current_index(), at);
            assert_eq!(v.current_path(), Some(path(n).as_path()));
            assert_eq!(id, pixels(n).item_id);
        });
        assert_eq!(state.get_filename(), name.as_str());
        assert_eq!(state.get_position(), format!("{} / 7", at + 1).as_str());
        assert_eq!(current as usize, at);
        let row = row.expect("selected thumbnail");
        assert_eq!(row.label, name.as_str());
        assert_eq!(row.image.to_rgba8().unwrap().as_bytes()[0], n);
        assert!(state.get_has_preview() && !state.get_has_image());
        assert_eq!(state.get_preview().to_rgba8().unwrap().as_bytes()[0], n);
    };
    check(0);
    for (step, at) in [1, 2, 3, 2, 3, 4, 5, 6, 6, 5, 4, 3, 4]
        .into_iter()
        .enumerate()
    {
        let key = if matches!(step, 3 | 9..=11) {
            Key::LeftArrow
        } else {
            Key::RightArrow
        };
        window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        advance(8);
        if step == 4 {
            with_shell(|s| s.apply_core_events(vec![CoreEvent::LibraryChanged]));
        }
        check(at);
    }
    state.invoke_skim_to(1);
    check(1);
    state.invoke_open_from_strip(5);
    check(5);
    advance(600);
    check(5);
    // Photos that fly past faster than the screen shows them, and not past the last one.
    for (by, at) in [(-3, 2), (9, 6), (2, 6)] {
        state.invoke_go(by);
        check(at);
    }
    assert_eq!(
        trace,
        [1, 3, 4, 5, 4, 5, 7, 8, 9, 9, 8, 7, 5, 7, 3, 8, 8, 4, 9, 9]
    );
    AppShell::close();
}

#[test]
fn reversing_a_held_arrow_cancels_the_old_direction_before_key_up() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window.clone(), UiLocale::En);
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let state = ui.global::<ViewerState>();
    state.set_open(true);
    state.set_has_prev(true);
    state.set_has_next(true);
    state.set_has_strip(true);
    state.set_strip_first(-20);
    state.set_strip_last(20);
    let weak = ui.as_weak();
    state.on_go(move |by| {
        let ui = weak.unwrap();
        let state = ui.global::<ViewerState>();
        state.set_strip_place(state.get_strip_place() + by);
    });
    let weak = ui.as_weak();
    state.on_skim_to(move |at| weak.unwrap().global::<ViewerState>().set_strip_place(at));
    advance(500);
    let down = |key: Key| window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    let repeat =
        |key: Key| window.dispatch_event(WindowEvent::KeyPressRepeated { text: key.into() });
    down(Key::RightArrow);
    repeat(Key::RightArrow);
    for _ in 0..18 {
        advance(16);
    }
    let before = state.get_strip_place();
    assert!(before > 0);
    down(Key::LeftArrow);
    assert_eq!(state.get_strip_place(), before - 1);
    for _ in 0..16 {
        advance(16);
    }
    assert_eq!(
        state.get_strip_place(),
        before - 1,
        "old drive went forward again"
    );
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::RightArrow.into(),
    });
    repeat(Key::LeftArrow);
    assert_eq!(state.get_strip_place(), before - 2);
    window.dispatch_event(WindowEvent::WindowActiveChanged(false));
    advance(500);
    assert_eq!(state.get_strip_place(), before - 2);
    AppShell::close();
}

#[test]
fn a_flick_lets_photos_fly_past_until_they_slow_down_or_are_held() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window.clone(), UiLocale::En);
    let state = ui.global::<ViewerState>();
    state.set_open(true);
    state.set_has_prev(true);
    state.set_has_next(true);
    state.set_strip_first(-60);
    state.set_strip_last(60);
    let weak = ui.as_weak();
    state.on_go(move |by| {
        let ui = weak.unwrap();
        let state = ui.global::<ViewerState>();
        state.set_strip_place(state.get_strip_place() + by);
    });
    let weak = ui.as_weak();
    state.on_skim_to(move |at| weak.unwrap().global::<ViewerState>().set_strip_place(at));
    let fling = |rate: f32| {
        state.set_fling(rate);
        state.set_fling_count(state.get_fling_count() + 1);
        advance(1);
    };
    // With the strip and without it, the photos go as far and come to rest.
    for has_strip in [true, false] {
        state.set_has_strip(has_strip);
        state.set_strip_place(0);
        advance(500);
        fling(20.);
        let mut places = vec![0];
        for _ in 0..300 {
            advance(16);
            places.push(state.get_strip_place());
        }
        assert!(places.windows(2).all(|p| (0..=1).contains(&(p[1] - p[0]))));
        let reached = *places.last().unwrap();
        assert!((7..=10).contains(&reached), "{has_strip}: {reached}");
        // Half of the way takes much less than half of the time.
        let time_to = |place: i32| places.iter().position(|p| *p >= place).unwrap();
        assert!(time_to(reached) > 3 * time_to(reached / 2), "it slows down");

        fling(-40.);
        for _ in 0..8 {
            advance(16);
        }
        let held = state.get_strip_place();
        assert!(held < reached);
        fling(0.);
        for _ in 0..60 {
            advance(16);
        }
        assert!(
            (state.get_strip_place() - held).abs() <= 1,
            "fingers hold it"
        );
    }
    AppShell::close();
}

/// Edits that were not saved can keep the photo open.
#[test]
fn a_strip_that_may_not_go_on_does_not_roll() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window, UiLocale::En);
    let state = ui.global::<ViewerState>();
    state.set_open(true);
    state.set_has_strip(true);
    state.set_strip_first(-60);
    state.set_strip_last(60);
    let asked = std::rc::Rc::new(Cell::new(0));
    let calls = asked.clone();
    state.on_skim_to(move |_| calls.set(calls.get() + 1));
    advance(500);
    state.set_fling(40.);
    state.set_fling_count(state.get_fling_count() + 1);
    (0..100).for_each(|_| advance(16));
    assert_eq!(asked.get(), 1);
    AppShell::close();
}

/// The window does not wait for the histogram, and one that comes too late belongs to nothing.
#[test]
fn a_histogram_is_drawn_elsewhere_and_only_for_the_photo_that_is_shown() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window, UiLocale::En);
    let state = ui.global::<ViewerState>();
    let meta = ui.global::<crate::MetaState>();
    let pixels = |value: u8| {
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &[value, value, value, 255].repeat(16),
            4,
            4,
        )
    };
    let show = |pixels: &SharedPixelBuffer<Rgba8Pixel>| {
        let image = Image::from_rgba8_premultiplied(pixels.clone());
        with_shell(|shell| {
            let snapshot = ViewerSnapshot::new(&shell.viewer.borrow());
            snapshot.push_result(&ui, Ok(image), UiLocale::En);
        });
    };
    let drawn = |pixels: &SharedPixelBuffer<Rgba8Pixel>| {
        let plot = super::super::editor::plot(histogram(pixels.as_bytes()).as_ref());
        assert!(plot.has_data);
        with_shell(|shell| shell.histogram_drawn(pixels, plot.clone()));
        plot
    };
    let (dark, light) = (pixels(20), pixels(230));
    show(&dark);
    state.invoke_toggle_info();
    assert!(state.get_info_open());
    assert!(
        !meta.get_plot().has_data,
        "opening the panel has to wait for it"
    );
    let plot = drawn(&dark);
    assert_eq!(meta.get_plot(), plot);
    // Going on quickly, the one of the photo before arrives last.
    show(&light);
    let plot = drawn(&light);
    let _ = drawn(&dark);
    assert_eq!(meta.get_plot(), plot);
    // With the panel closed, nothing is left for the next time it opens.
    state.invoke_toggle_info();
    show(&dark);
    assert!(!meta.get_plot().has_data);
    AppShell::close();
}

/// A screen with 320 pictures per second and one that only gets 30 show the same movement.
#[test]
fn a_fling_goes_as_far_and_as_fast_on_every_screen() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window.clone(), UiLocale::En);
    let state = ui.global::<ViewerState>();
    state.set_open(true);
    state.set_has_prev(true);
    state.set_has_next(true);
    state.set_strip_first(-60);
    state.set_strip_last(60);
    let weak = ui.as_weak();
    state.on_go(move |by| {
        let ui = weak.unwrap();
        let state = ui.global::<ViewerState>();
        state.set_strip_place(state.get_strip_place() + by);
    });
    let weak = ui.as_weak();
    state.on_skim_to(move |at| weak.unwrap().global::<ViewerState>().set_strip_place(at));
    for has_strip in [true, false] {
        state.set_has_strip(has_strip);
        let places = [3, 8, 16, 33].map(|step| {
            state.set_strip_place(0);
            advance(500);
            state.set_fling(40.);
            state.set_fling_count(state.get_fling_count() + 1);
            advance(0);
            let after = |ms: u64| {
                (0..ms / step).for_each(|_| advance(step));
                state.get_strip_place()
            };
            [after(198), after(297), after(3_000)]
        });
        let [_, _, end] = places[0];
        assert!((16..=19).contains(&end), "{places:?}");
        for other in places {
            assert_eq!(other[2], end, "{has_strip}: {places:?}");
            for (was, is) in places[0].iter().zip(other) {
                assert!((was - is).abs() <= 1, "{has_strip}: {places:?}");
            }
        }
    }
    AppShell::close();
}

/// The next photo pushes the open one out. Both move together, and nothing gets darker.
#[test]
fn going_on_pushes_the_open_photo_out() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window.clone(), UiLocale::En);
    ui.global::<Metrics>().set_reduced_motion(false);
    window.set_size(slint::LogicalSize::new(800., 540.));
    let state = ui.global::<ViewerState>();
    let paint = |pixel: [u8; 3]| {
        let pixels = pixel.repeat(16);
        slint::Image::from_rgb8(slint::SharedPixelBuffer::clone_from_slice(&pixels, 4, 4))
    };
    let show = |pixel| {
        state.set_image(paint(pixel));
        state.set_has_image(true);
        state.set_image_x(0.);
        state.set_image_y(0.);
        state.set_image_w(800.);
        state.set_image_h(540.);
    };
    let (red, green) = ([200, 0, 0], [0, 200, 0]);
    show(red);
    state.set_open(true);
    for _ in 0..40 {
        advance(16);
        draw(&window);
    }
    // Opening told the controller about the window, and it has no photo of its own.
    show(red);
    // Where red ends and green begins in one row between the controls.
    let widths = |step: usize| {
        let frame = draw(&window);
        save(&frame, window.size(), &format!("page-{step:02}"));
        let row = &frame.as_slice()[150 * 800..151 * 800];
        let of = |pixel: [u8; 3]| {
            let seen = |p: &&slint::Rgb8Pixel| (p.r, p.g, p.b) == (pixel[0], pixel[1], pixel[2]);
            row.iter().filter(seen).count()
        };
        (of(red), of(green), row[0], row[799])
    };
    assert_eq!(widths(0).0, 800);
    for by in [1, -1] {
        let (old, new) = if by > 0 { (red, green) } else { (green, red) };
        show(old);
        let leaving = Leaving::of(&ui);
        show(new);
        leaving.push_out(&ui, by);
        let mut arrived = Vec::new();
        for step in 1..30 {
            advance(16);
            let (red, green, first, last) = widths(step);
            // The gap between two photos is 24 px wide.
            assert!(red + green >= 800 - 25, "{step}: {red} + {green}");
            let (was, is) = if by > 0 { (red, green) } else { (green, red) };
            if is > 0 && was > 0 {
                let (entering, left) = if by > 0 { (last, first) } else { (first, last) };
                assert_eq!([entering.r, entering.g, entering.b], new, "{by}: {step}");
                assert_eq!([left.r, left.g, left.b], old, "{by}: {step}");
            }
            arrived.push(is);
        }
        assert!(arrived.is_sorted(), "{arrived:?}");
        assert!(arrived[0] < 120, "it starts gently: {arrived:?}");
        assert!(arrived[12] > 700, "{arrived:?}");
        assert_eq!(arrived[28], 800, "{arrived:?}");
        assert!(!state.get_has_leaving(), "nothing is kept");
    }
    // No decoded successor yet. Keep the outgoing layer until a frame arrives.
    state.set_fast_page(true);
    let leaving = Leaving::of(&ui);
    super::clear_image(&ui);
    leaving.push_out(&ui, 1);
    draw(&window);
    advance(180);
    assert_eq!(widths(31).0, 800);
    show(green);
    draw(&window);
    advance(22);
    let (a, b, _, _) = widths(32);
    assert!(a > 0 && b > 0 && a + b >= 775, "{a}, {b}");
    for _ in 0..8 {
        Leaving::of(&ui).push_out(&ui, 1);
        assert!(ui.get_page_offset().abs() <= 1.5);
    }
    let leaving = Leaving::of(&ui);
    show(red);
    leaving.push_out(&ui, -1);
    for step in 33..47 {
        advance(16);
        let (a, b, _, _) = widths(step);
        assert!(a + b >= 775, "{step}: {a} {b}");
    }
    assert_eq!(widths(47).0, 800);
    // The trailing edge cannot go blank when another page is requested
    // partway through a transition, in either direction.
    for (i, by) in [1, 1, 1, -1, -1, 1].into_iter().enumerate() {
        let leaving = Leaving::of(&ui);
        show(if i % 2 == 0 { green } else { red });
        leaving.push_out(&ui, by);
        for frame in 0..4 {
            advance(14);
            let (a, b, _, _) = widths(50 + i * 4 + frame);
            assert!(a + b >= 774, "turn {i}, frame {frame}: {a} {b}");
        }
    }
    // An explicit zero step still switches immediately.
    let leaving = Leaving::of(&ui);
    show(green);
    leaving.push_out(&ui, 0);
    advance(1);
    assert_eq!(widths(40).1, 800);
    AppShell::close();
}
