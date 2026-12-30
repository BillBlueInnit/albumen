//! Slint adapter for the on-demand video worker. No native objects on the UI thread.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use albumen_core_api::playback::{Playback, VideoCommand};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::{AppWindow, ViewerState, format::format_playback_time};

pub(crate) struct VideoController {
    journal: Option<PathBuf>,
    wake: fn(),
    player: RefCell<Option<Playback>>,
    duration: Cell<u64>,
}

impl VideoController {
    pub(crate) fn new(journal: Option<PathBuf>, wake: fn()) -> Self {
        Self {
            journal,
            wake,
            player: RefCell::default(),
            duration: Cell::default(),
        }
    }

    pub(crate) fn open(&self, ui: &AppWindow, path: &Path) {
        self.duration.set(0);
        ui.global::<ViewerState>().set_is_video(true);
        ui.global::<ViewerState>().set_failed(false);
        ui.global::<ViewerState>().set_playing(true);
        ui.global::<ViewerState>().set_seekable(false);
        ui.global::<ViewerState>().set_progress(0.);
        ui.global::<ViewerState>().set_time("0:00 / --:--".into());
        let mut slot = self.player.borrow_mut();
        if slot.is_none() {
            *slot = Playback::new(self.journal.clone(), self.wake).ok();
        }
        if let Some(player) = &*slot {
            player.open(
                path,
                ui.global::<ViewerState>().get_volume().into(),
                ui.global::<ViewerState>().get_muted(),
                ui.global::<ViewerState>().get_looping(),
            );
        } else {
            ui.global::<ViewerState>().set_failed(true);
            ui.global::<ViewerState>().set_playing(false);
        }
    }

    pub(crate) fn close(&self, ui: &AppWindow) {
        if ui.global::<ViewerState>().get_is_video() {
            if let Some(player) = self.player.borrow().as_ref() {
                player.close();
            }
            ui.global::<ViewerState>().set_is_video(false);
            ui.global::<ViewerState>().set_playing(false);
        }
    }

    pub(crate) fn shutdown(&self) {
        self.player.borrow_mut().take();
    }

    pub(crate) fn update(&self, ui: &AppWindow) {
        let Some(result) = self
            .player
            .borrow()
            .as_ref()
            .and_then(Playback::take_update)
        else {
            return;
        };
        if !ui.global::<ViewerState>().get_is_video() || !ui.global::<ViewerState>().get_open() {
            return;
        }
        let Ok(state) = result else {
            ui.global::<ViewerState>().set_failed(true);
            ui.global::<ViewerState>().set_playing(false);
            ui.global::<ViewerState>().set_status(Default::default());
            return;
        };
        let playing = state.playing && !state.ended;
        ui.global::<ViewerState>().set_playing(playing);
        if playing && ui.window().is_minimized() {
            self.send(VideoCommand::Playing(false));
        }
        let duration = state.duration_ms.unwrap_or_default();
        self.duration.set(duration);
        ui.global::<ViewerState>().set_seekable(duration > 0);
        let position = state.position_ms;
        if duration > 0 {
            ui.global::<ViewerState>()
                .set_progress(position.min(duration) as f32 / duration as f32);
        }
        let total = if duration > 0 {
            format_playback_time(duration)
        } else {
            "--:--".into()
        };
        ui.global::<ViewerState>()
            .set_time(format!("{} / {total}", format_playback_time(position)).into());
        if let Some(frame) = state.frame {
            let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &frame.rgba,
                frame.width,
                frame.height,
            );
            ui.global::<ViewerState>()
                .set_image(Image::from_rgba8(pixels));
            ui.global::<ViewerState>().set_has_image(true);
            ui.global::<ViewerState>().set_status(Default::default());
        }
    }

    /// Seeks to a fraction of the known duration.
    pub(crate) fn seek(&self, fraction: f32) {
        let duration = self.duration.get();
        if duration != 0 && fraction.is_finite() {
            let ms = (f64::from(fraction.clamp(0., 1.)) * duration as f64).round() as u64;
            self.send(VideoCommand::Seek(ms));
        }
    }

    pub(crate) fn send(&self, cmd: VideoCommand) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.send(cmd);
        }
    }
}
