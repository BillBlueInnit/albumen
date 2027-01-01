//! An inactive window never owns the keyboard. Only a fresh Space hold over
//! a visible target can start a look. It ends on handoff, release or occlusion.
#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
enum Hold {
    #[default]
    WaitForUp,
    Ready,
    Pressed(Instant),
    Showing,
}

impl Hold {
    fn sample(&mut self, down: bool, now: Instant) -> bool {
        *self = match (*self, down) {
            (_, false) => Self::Ready,
            (Self::Ready, true) => Self::Pressed(now),
            (Self::Pressed(start), true)
                if now.duration_since(start) >= Duration::from_millis(200) =>
            {
                Self::Showing
            }
            (state, true) => state,
        };
        matches!(self, Self::Showing)
    }
}

#[cfg(windows)]
pub(super) use desktop::{Hover, wire};

#[cfg(windows)]
mod desktop {
    use super::*;
    use crate::shell::peek::{
        AppShell, AppWindow, Cell, PeekState, SourceRect, Target, Timer, TimerMode, with_shell,
    };
    use slint::ComponentHandle;

    #[derive(Default)]
    pub(crate) struct Hover {
        timer: Timer,
        hold: Cell<Hold>,
        target: Cell<Option<Target>>,
        album: Cell<Option<(Target, SourceRect)>>,
    }

    impl AppShell {
        pub(crate) fn activation_changed(&self, active: bool) {
            let Some(ui) = self.ui.upgrade() else { return };
            let state = ui.global::<PeekState>();
            if state.get_inactive() != active {
                return;
            }
            self.stop_hover();
            self.peek.inactive.album.take();
            if state.get_held() {
                self.end_peek();
            }
            state.set_inactive(!active);
            ui.invoke_activation_changed();
        }

        fn stop_hover(&self) {
            let hover = &self.peek.inactive;
            hover.timer.stop();
            hover.target.take();
            if matches!(hover.hold.take(), Hold::Showing) {
                self.end_peek();
            }
        }

        fn hover_target(&self, ui: &AppWindow) -> Option<(Target, SourceRect)> {
            if !ui.get_can_hover() {
                return None;
            }
            if let Some((
                target @ Target::Album {
                    in_navigation,
                    index,
                },
                tile,
            )) = self.peek.inactive.album.get()
            {
                self.album_to_look_into(in_navigation, usize::try_from(index).ok()?)?;
                return Some((target, tile));
            }
            let index = usize::try_from(ui.invoke_hover_photo()).ok()?;
            self.grid.try_borrow().ok()?.item_id(index)?;
            Some((Target::Photo(index), SourceRect::default()))
        }

        fn sample_hover(&self) {
            let Some(ui) = self.ui.upgrade() else {
                return self.stop_hover();
            };
            let Some((target, tile)) = self.hover_target(&ui) else {
                return self.stop_hover();
            };
            let hover = &self.peek.inactive;
            if hover.target.get() != Some(target) {
                self.stop_hover();
                hover.target.set(Some(target));
            }
            let Some(hwnd) = crate::chrome::extract_win32_hwnd(ui.window()) else {
                return self.stop_hover();
            };
            let pointer = ui.global::<crate::Pointer>();
            let scale = ui.window().scale_factor();
            let x = (pointer.get_x() * scale).round() as i32;
            let y = (pointer.get_y() * scale).round() as i32;
            let Some(down) = albumen_core_api::appearance::inactive_hover_space(hwnd, x, y) else {
                return self.stop_hover();
            };
            let mut hold = hover.hold.get();
            let showing = matches!(hold, Hold::Showing);
            let show = hold.sample(down, Instant::now());
            hover.hold.set(hold);
            if !showing && show {
                self.begin_peek();
                self.peek_at(target, tile);
                if self.peek.shown.get().is_none() {
                    return self.stop_hover();
                }
            } else if showing && !show {
                self.end_peek();
            }
            if !hover.timer.running() {
                hover
                    .timer
                    .start(TimerMode::Repeated, Duration::from_millis(32), || {
                        with_shell(AppShell::sample_hover)
                    });
            }
        }
    }

    pub(crate) fn wire(ui: &AppWindow) {
        let state = ui.global::<PeekState>();
        state.on_hover(|| with_shell(AppShell::sample_hover));
        state.on_hover_album(|inside, in_navigation, index, x, y, width, height| {
            with_shell(|shell| {
                let album = &shell.peek.inactive.album;
                let target = Target::Album {
                    in_navigation,
                    index,
                };
                if inside {
                    album.set(Some((
                        target,
                        SourceRect {
                            x,
                            y,
                            width,
                            height,
                        },
                    )));
                } else if album.get().is_some_and(|(current, _)| current == target) {
                    album.take();
                }
                shell.sample_hover();
            });
        });
    }
}

#[test]
fn requires_a_fresh_deliberate_hold_after_each_entry_or_interruption() {
    let mut hold = Hold::default();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    assert!(!hold.sample(true, at(0)));
    assert!(!hold.sample(true, at(501)));
    assert!(!hold.sample(false, at(510)));
    assert!(!hold.sample(true, at(520)));
    assert!(!hold.sample(false, at(640)));
    assert!(!hold.sample(true, at(650)));
    assert!(!hold.sample(true, at(849)));
    assert!(hold.sample(true, at(850)));
    assert!(!hold.sample(false, at(860)));
    assert!(!hold.sample(true, at(870)));
    assert!(hold.sample(true, at(1090)));
    hold = Hold::default();
    assert!(!hold.sample(true, at(1300)));
}
