//! Native-window smoke check for a disposable, numbered library. No global input injection.
#![forbid(unsafe_code)]

use super::{
    AppWindow, Cell, ComponentHandle, Duration, Grid, Instant, LogicalSize, Rc, Timer, TimerMode,
    ViewerState, quit,
};
use crate::{EditState, Theme};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, Model};
use std::io::Write;
use std::path::{Path, PathBuf};

fn capture(ui: &AppWindow, out: &Path, name: &str) -> bool {
    let Ok(frame) = ui.window().take_snapshot() else {
        return false;
    };
    let file = out.join(format!("{name}-{}x{}.rgba", frame.width(), frame.height()));
    std::fs::File::create_new(file)
        .and_then(|mut f| f.write_all(frame.as_bytes()))
        .is_ok()
}

pub(super) fn exercise(ui: &AppWindow, grid: Grid, out: PathBuf, passed: Rc<Cell<bool>>) -> Timer {
    passed.set(false);
    let weak = ui.as_weak();
    let timer = Timer::default();
    let start = Instant::now();
    let mut stage = 0;
    let mut since = start;
    let mut at = 0usize;
    let mut position = LogicalPosition::new(0., 0.);
    let mut steps = [
        1, 2, 3, 4, 5, 6, 5, 4, 3, 4, 3, 4, 5, 6, 7, 8, 9, 10, 11, 10, 9, 8, 7, 8, 7,
    ]
    .into_iter();
    timer.start(TimerMode::Repeated, Duration::from_millis(32), move || {
        let Some(ui) = weak.upgrade() else {
            return quit();
        };
        let viewer = ui.global::<ViewerState>();
        let edit = ui.global::<EditState>();
        let ready = since.elapsed() >= Duration::from_millis(650);
        if start.elapsed() > Duration::from_secs(45) {
            eprintln!("albumen: navigation timed out at stage {stage}, item {at}");
            return quit();
        }
        let numbered = |i| format!("Albumen-{:02}.jpg", i + 1);
        match stage {
            0 if ready && grid.borrow().item_count() == 24 => {
                if !(0..24).all(|i| grid.borrow().item_filename(i) == Some(numbered(i))) {
                    eprintln!("albumen: expected the 24 numbered test photos in timeline order");
                    return quit();
                }
                if !(0..12).all(|i| grid.borrow().thumbnail(i).is_some()) {
                    return;
                }
                ui.global::<Theme>().set_prefers_dark(false);
            }
            1 if ready => {
                if !capture(&ui, &out, "home-light") {
                    return quit();
                }
                ui.global::<Theme>().set_prefers_dark(true);
            }
            2 if ready => {
                if !capture(&ui, &out, "home-dark") {
                    return quit();
                }
                ui.window().set_size(LogicalSize::new(920., 640.));
            }
            3 if ready => {
                if !capture(&ui, &out, "sidebar") {
                    return quit();
                }
                let Some((x, y, w, h)) = grid.borrow().item_screen_rect(0) else {
                    return quit();
                };
                position = LogicalPosition::new(
                    x + w / 2. + ui.get_sidebar_width(),
                    y + h / 2. + ui.get_content_top(),
                );
                ui.window()
                    .dispatch_event(WindowEvent::PointerMoved { position });
            }
            4 if ready => {
                ui.window().dispatch_event(WindowEvent::KeyPressed {
                    text: Key::Space.into(),
                });
                ui.window().dispatch_event(WindowEvent::KeyReleased {
                    text: Key::Space.into(),
                });
            }
            5 if ready && viewer.get_quick() && viewer.get_has_image() => {
                if viewer.get_filename() != numbered(0).as_str()
                    || !capture(&ui, &out, "quick-view")
                {
                    return quit();
                }
                ui.window().dispatch_event(WindowEvent::KeyPressed {
                    text: Key::Escape.into(),
                });
                ui.window().dispatch_event(WindowEvent::KeyReleased {
                    text: Key::Escape.into(),
                });
            }
            6 if ready && !viewer.get_open() => {
                if grid.borrow().selected_count() != 0 {
                    return quit();
                }
                let button = PointerEventButton::Left;
                ui.window()
                    .dispatch_event(WindowEvent::PointerPressed { position, button });
                ui.window()
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
            }
            7 if ready && viewer.get_has_image() && viewer.get_has_strip() => {
                if viewer.get_filename() != numbered(0).as_str() {
                    return quit();
                }
            }
            8 => {
                if let Some(next) = steps.next() {
                    let key = if next > at {
                        Key::RightArrow
                    } else {
                        Key::LeftArrow
                    };
                    ui.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                    ui.window()
                        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                    at = next;
                    let name = numbered(at);
                    let selected = viewer
                        .get_strip()
                        .iter()
                        .find(|i| i.valid && i.at == viewer.get_strip_place());
                    eprintln!(
                        "albumen: step={} index={at} file={} position={} strip={} decoded={}",
                        since.elapsed().as_millis(),
                        viewer.get_filename(),
                        viewer.get_position(),
                        viewer.get_strip_place(),
                        viewer.get_has_image()
                    );
                    if viewer.get_filename() != name.as_str()
                        || viewer.get_position() != format!("{} / 24", at + 1).as_str()
                        || selected.is_none_or(|row| row.label != name.as_str())
                        || !(viewer.get_has_image() || viewer.get_has_preview())
                    {
                        return quit();
                    }
                    since = Instant::now();
                    return;
                }
            }
            9 if ready && viewer.get_has_image() => {
                if viewer.get_filename() != numbered(at).as_str() || !capture(&ui, &out, "viewer") {
                    return quit();
                }
                edit.invoke_begin();
            }
            10 if ready && edit.get_ready() => {
                passed.set(capture(&ui, &out, "editor"));
                return quit();
            }
            _ => return,
        }
        stage += 1;
        since = Instant::now();
    });
    timer
}
