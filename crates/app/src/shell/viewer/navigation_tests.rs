//! Exercise the real key handler, controller, strip model and preview pixels together.
#![forbid(unsafe_code)]

use super::*;
use crate::shell_tests::{advance, library::setup};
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
    assert_eq!(trace, [1, 3, 4, 5, 4, 5, 7, 8, 9, 9, 8, 7, 5, 7, 3, 8, 8]);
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
