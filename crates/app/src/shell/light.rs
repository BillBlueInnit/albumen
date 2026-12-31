//! The light of HDR photos. The viewer draws every photo as SDR and tells where it is
//! (`viewer.slint`). Its bright version is laid exactly over it by the system, where there is a
//! screen for that.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use albumen_core_api::hdr::{Cutout, HdrReady, HdrScreen, HdrView};
use albumen_core_api::viewer::is_video;
use slint::{ComponentHandle, Model};

use super::{AppShell, with_shell};
use crate::{AppWindow, PhotoLight, ViewerState};

/// A photo that is enlarged further than this gets every pixel, or no light.
const ENOUGH: f32 = 1.5;

#[derive(Default)]
pub(super) struct Light {
    screen: RefCell<Option<HdrScreen>>,
    /// Asked for once. The window has to be there by then.
    was_attached: Cell<bool>,
    wanted: RefCell<Option<Wanted>>,
}

struct Wanted {
    path: PathBuf,
    ticket: u64,
    ready: Option<HdrReady>,
    is_whole: bool,
}

impl Light {
    /// The surface belongs to the window and has to go first.
    pub(super) fn stop(&self) {
        self.wanted.take();
        self.screen.take();
    }
}

fn on_ui(run: fn(&AppShell)) {
    let _ = slint::invoke_from_event_loop(move || with_shell(run));
}

impl AppShell {
    /// The open photo has come to stay.
    pub(super) fn light_up(&self, path: &Path) {
        self.put_out();
        let is_on = self
            .settings
            .try_borrow()
            .is_ok_and(|s| s.as_ref().is_none_or(|s| s.settings().hdr_photos));
        if !is_on || is_video(path) {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        if !self.light.was_attached.replace(true) {
            let redraw = |shell: &Self| shell.with_ui(|_, ui| ui.window().request_redraw());
            let window = ui.window().window_handle();
            let screen = HdrScreen::attach(
                &window,
                || on_ui(Self::light_is_ready),
                move || {
                    on_ui(redraw);
                },
            );
            self.light.screen.replace(screen);
        }
        let edge = self.viewer.try_borrow().ok().and_then(|v| v.screen_edge());
        self.read_light(path.to_path_buf(), edge);
    }

    fn read_light(&self, path: PathBuf, edge: Option<u32>) {
        let screen = self.light.screen.borrow();
        let Some(screen) = screen.as_ref() else {
            return;
        };
        self.light.wanted.replace(Some(Wanted {
            ticket: screen.open(path.clone(), edge),
            path,
            ready: None,
            is_whole: edge.is_none(),
        }));
    }

    /// Another photo is shown, or none.
    pub(super) fn put_out(&self) {
        if self.light.wanted.take().is_none() {
            return;
        }
        self.with_ui(|_, ui| ui.global::<ViewerState>().set_has_light(false));
        if let Some(screen) = self.light.screen.borrow().as_ref() {
            screen.close();
        }
    }

    /// The screen has changed, and with it how bright a photo can be.
    pub(super) fn light_again(&self) {
        let path = self.light.wanted.borrow().as_ref().map(|w| w.path.clone());
        if let Some(path) = path {
            self.light_up(&path);
        }
    }

    fn light_is_ready(&self) {
        let ready = self
            .light
            .screen
            .borrow()
            .as_ref()
            .and_then(HdrScreen::ready);
        let mut wanted = self.light.wanted.borrow_mut();
        let Some((ready, wanted)) = ready.zip(wanted.as_mut()) else {
            return;
        };
        if ready.ticket != wanted.ticket {
            return;
        }
        wanted.ready = Some(ready);
        self.with_ui(|_, ui| {
            let state = ui.global::<ViewerState>();
            // Wayland would have to sample the photo again for every step.
            state.set_light_follows(!cfg!(target_os = "linux"));
            state.set_has_light(true);
        });
    }

    fn place_light(&self, light: &PhotoLight) {
        let Some(ui) = self.ui.upgrade() else { return };
        let window = ui.window();
        let (scale, size) = (window.scale_factor(), window.size());
        let mut strength = light.strength;
        let whole = {
            let wanted = self.light.wanted.borrow();
            let Some((wanted, ready)) = wanted.as_ref().and_then(|w| Some((w, w.ready?))) else {
                return;
            };
            let is_coarse = light.width * scale > ready.size.0 as f32 * ENOUGH;
            let has_more = !wanted.is_whole && ready.size.0 < ready.full_size.0;
            if is_coarse && has_more && !HdrScreen::can_be_whole(ready.full_size) {
                strength = 0.;
            }
            let wants_whole =
                is_coarse && has_more && HdrScreen::can_be_whole(ready.full_size) && strength > 0.;
            wants_whole.then(|| wanted.path.clone())
        };
        if let Some(path) = whole {
            ui.global::<ViewerState>().set_has_light(false);
            return self.read_light(path, None);
        }
        let cutouts = light.holes.iter().map(|hole| Cutout {
            rect: [hole.x, hole.y, hole.width, hole.height].map(|v| v * scale),
            radius: hole.radius * scale,
            opacity: hole.opacity,
        });
        let view = HdrView {
            window: [size.width as f32, size.height as f32],
            scale,
            photo: [light.x, light.y, light.width, light.height].map(|v| v * scale),
            cutouts: cutouts.collect(),
            strength,
        };
        if let Some(screen) = self.light.screen.borrow().as_ref() {
            screen.place(view);
        }
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.on_place_light(|light| with_shell(|shell| shell.place_light(&light)));
}
