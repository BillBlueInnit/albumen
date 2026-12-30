//! Pixel checks for zoom, pan and resize with a known JPEG.
#![forbid(unsafe_code)]

use super::{
    AppWindow, Cell, ComponentHandle, Duration, Instant, LogicalSize, Rc, Timer, TimerMode,
    ViewerState, quit,
};

/// The packaged executable gets the same file argument as a double click.
/// The optional fixture is uniformly orange, so black tiles and stale pixels
/// are measurable on the renderer's actual frame, including after returning to fit.
pub(super) fn check_zoom(
    ui: &AppWindow,
    folder: std::path::PathBuf,
    passed: Rc<Cell<bool>>,
) -> Timer {
    use std::io::Write;
    passed.set(false);
    let weak = ui.as_weak();
    let timer = Timer::default();
    let started = Instant::now();
    let tick = Cell::new(0u32);
    timer.start(TimerMode::Repeated, Duration::from_millis(125), move || {
        let Some(ui) = weak.upgrade() else {
            return quit();
        };
        let state = ui.global::<ViewerState>();
        if started.elapsed() > Duration::from_secs(50) {
            eprintln!("albumen: timed out at zoom step {}", tick.get());
            return quit();
        }
        if !state.get_has_image() {
            return;
        }
        let n = tick.get();
        if matches!(n, 18 | 31) && state.get_detail_w() <= 0. {
            return;
        }
        if matches!(n, 6 | 18 | 31 | 39) {
            let Ok(frame) = ui.window().take_snapshot() else {
                eprintln!("albumen: cannot read back frame");
                return quit();
            };
            let w = frame.width() as usize;
            let h = frame.height() as usize;
            if w < 100 || h < 100 {
                return quit();
            }
            let mut good = 0;
            let mut total = 0;
            for y in h * 4 / 10..h * 6 / 10 {
                for x in w * 43 / 100..w * 57 / 100 {
                    let p = frame.as_slice()[y * w + x];
                    good += usize::from(p.r > 200 && p.g > 105 && p.g < 220 && p.b < 65);
                    total += 1;
                }
            }
            let filename = folder.join(format!("zoom-{n}-{w}x{h}.rgba"));
            if std::fs::File::create_new(filename)
                .and_then(|mut file| file.write_all(frame.as_bytes()))
                .is_err()
            {
                eprintln!("albumen: could not write test frame");
                return quit();
            }
            if good * 100 < total * 99 {
                eprintln!("albumen: incorrect pixels in frame {n} ({good}/{total})");
                return quit();
            }
            if n == 39 {
                passed.set(true);
                return quit();
            }
        }
        match n {
            6 => state.invoke_actual_size(),
            8..=12 => state.invoke_zoom_step(n.is_multiple_of(2)),
            13 => state.invoke_pan_by(-247., 90.),
            18 => ui.window().set_size(LogicalSize::new(960., 680.)),
            20..=25 => state.invoke_pan_by(if n.is_multiple_of(2) { 145. } else { -120. }, -68.),
            31 => state.invoke_fit(),
            _ => {}
        }
        tick.set(n + 1);
    });
    timer
}
