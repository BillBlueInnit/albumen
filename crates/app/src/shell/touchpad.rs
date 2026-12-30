//! What a touchpad tells beyond scrolling: pinches, and when the fingers rest on it or leave.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::time::Duration;

use albumen_core_api::pointer::{TouchpadEvent, TouchpadListener, listen_to_touchpad};
use slint::{ComponentHandle, Timer, TimerMode};

use super::{AppShell, with_shell};
use crate::{EditState, Library, Pointer, ViewerState};

/// The window exists a moment after it was shown.
const RETRY: Duration = Duration::from_millis(50);
const TRIES: u32 = 40;

#[derive(Default)]
pub(super) struct Touchpad {
    listener: RefCell<Option<TouchpadListener>>,
    waiting: Timer,
    tries: Cell<u32>,
}

impl Touchpad {
    pub(super) fn stop(&self) {
        self.waiting.stop();
        self.listener.take();
    }
}

impl AppShell {
    pub(super) fn listen_to_touchpad(&self) {
        if !cfg!(target_os = "linux") || std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return;
        }
        self.touchpad.waiting.start(TimerMode::Repeated, RETRY, || {
            with_shell(AppShell::try_to_listen);
        });
    }

    fn try_to_listen(&self) {
        let pad = &self.touchpad;
        pad.tries.set(pad.tries.get() + 1);
        self.with_ui(|_, ui| {
            let listener = listen_to_touchpad(&ui.window().window_handle(), |event| {
                let _ = slint::invoke_from_event_loop(move || {
                    with_shell(|shell| shell.touchpad_event(event));
                });
            });
            if listener.is_some() {
                pad.listener.replace(listener);
            }
        });
        if pad.listener.borrow().is_some() || pad.tries.get() >= TRIES {
            pad.waiting.stop();
        }
    }

    fn touchpad_event(&self, event: TouchpadEvent) {
        self.with_ui(|_, ui| {
            let viewer = ui.global::<ViewerState>();
            if matches!(event, TouchpadEvent::Lifted) {
                let pointer = ui.global::<Pointer>();
                pointer.set_lifted(pointer.get_lifted().wrapping_add(1));
            }
            if ui.global::<EditState>().get_open() {
                return;
            }
            if viewer.get_open() {
                match event {
                    TouchpadEvent::Lifted if viewer.get_full_view() => self.release_swipe(),
                    TouchpadEvent::Rested => self.hold_fling(),
                    TouchpadEvent::Pinch { factor, x, y }
                        if viewer.get_full_view() && !viewer.get_is_video() =>
                    {
                        self.pinch_photo(factor, x, y);
                    }
                    _ => {}
                }
                return;
            }
            if !ui.global::<Library>().get_shows_grid() {
                return;
            }
            let Ok(mut grid) = self.grid.try_borrow_mut() else {
                return;
            };
            match event {
                TouchpadEvent::Pinch { factor, .. } => grid.on_pinch(factor),
                TouchpadEvent::PinchEnded => grid.on_pinch_ended(),
                TouchpadEvent::Lifted => grid.on_lifted(),
                TouchpadEvent::Rested => grid.on_rested(),
            }
        });
    }
}
