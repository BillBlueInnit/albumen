//! Exercise the actual viewer callbacks on a synthetic two-second movie.
#![forbid(unsafe_code)]
use super::{
    AppWindow, Cell, ComponentHandle, Duration, Instant, Rc, Timer, TimerMode, ViewerState, quit,
};

pub(super) fn exercise(ui: &AppWindow, video: bool, passed: Rc<Cell<bool>>) -> Timer {
    let weak = ui.as_weak();
    passed.set(false);
    let start = Instant::now();
    let timer = Timer::default();
    let mut stage = 0;
    let mut selected_rate = 2;
    let mut since = start;
    timer.start(TimerMode::Repeated, Duration::from_millis(80), move || {
        let Some(ui) = weak.upgrade() else {
            return quit();
        };
        let state = ui.global::<ViewerState>();
        if start.elapsed() > Duration::from_secs(25) || state.get_failed() {
            eprintln!("albumen: media controls failed at step {stage}");
            return quit();
        }
        if !video {
            match stage {
                0 if state.get_is_live() && state.get_has_image() => {
                    state.invoke_toggle_live();
                    stage = 1;
                }
                1 if state.get_live_playing() && state.get_has_live_frame() => {
                    if state.get_live_frame().size().width == 0 {
                        return quit();
                    }
                    state.invoke_toggle_live();
                    stage = 2;
                }
                2 if !state.get_live_playing() && state.get_has_image() => {
                    passed.set(true);
                    quit();
                }
                _ => {}
            }
            return;
        }
        let fraction = state.get_progress();
        match stage {
            0 if state.get_has_image()
                && state.get_seekable()
                && fraction > 0.03
                && state.get_playing() =>
            {
                if state.get_image().size().width != 320 {
                    return quit();
                }
                state.invoke_toggle_play();
                state.invoke_set_volume(0.35);
                if !state.get_muted() {
                    state.invoke_toggle_mute();
                }
                if !state.get_looping() {
                    state.invoke_toggle_loop();
                }
                stage = 1;
                since = Instant::now();
            }
            1 if since.elapsed() > Duration::from_millis(350)
                && !state.get_playing()
                && state.get_muted()
                && state.get_looping()
                && (state.get_volume() - 0.35).abs() < 0.01 =>
            {
                state.invoke_set_speed(3); // 1.25× or the backend's explicit fallback
                since = Instant::now();
                stage = 5;
            }
            5 if since.elapsed() >= Duration::from_millis(320) && !state.get_playing() => {
                selected_rate = state.get_speed_index();
                if selected_rate != 3 && !(selected_rate == 2 && state.get_speed_unavailable()) {
                    return quit();
                }
                state.invoke_boost(true);
                since = Instant::now();
                stage = 6;
            }
            6 if since.elapsed() >= Duration::from_millis(240) && state.get_playing() => {
                state.invoke_boost(false);
                since = Instant::now();
                stage = 7;
            }
            7 if since.elapsed() >= Duration::from_millis(320) && !state.get_playing() => {
                if state.get_speed_index() != selected_rate {
                    return quit();
                }
                state.invoke_set_speed(2);
                state.invoke_seek(0.6);
                stage = 2;
            }
            2 if !state.get_playing() && (0.5..0.72).contains(&fraction) => {
                state.invoke_toggle_play();
                stage = 3;
            }
            3 if state.get_playing() && fraction > 0.8 => stage = 4,
            4 if state.get_playing() && (0.01..0.35).contains(&fraction) => {
                passed.set(true);
                quit();
            }
            _ => {}
        }
    });
    timer
}
