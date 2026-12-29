//! Slint adapter for the on-demand video worker. No native objects on the UI thread.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use albumen_core_api::playback::{Playback, VideoCommand};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::{AppWindow, format::format_playback_time, with_shell};

pub(crate) struct VideoController {
    journal: Option<PathBuf>,
    player: RefCell<Option<Playback>>,
    duration: Cell<u64>,
}

impl VideoController {
    pub(crate) fn new(journal: Option<PathBuf>) -> Self {
        Self {
            journal,
            player: RefCell::default(),
            duration: Cell::default(),
        }
    }

    pub(crate) fn open(&self, ui: &AppWindow, path: &Path) {
        self.duration.set(0);
        ui.set_viewer_video(true);
        ui.set_video_failed(false);
        ui.set_video_playing(true);
        ui.set_video_seekable(false);
        ui.set_video_progress(0.);
        ui.set_video_time("0:00 / --:--".into());
        let mut slot = self.player.borrow_mut();
        if slot.is_none() {
            *slot = Playback::new(self.journal.clone(), wake_ui).ok();
        }
        if let Some(player) = &*slot {
            player.open(
                path,
                ui.get_video_volume().into(),
                ui.get_video_muted(),
                ui.get_video_looping(),
            );
        } else {
            ui.set_video_failed(true);
            ui.set_video_playing(false);
        }
    }

    pub(crate) fn close(&self, ui: &AppWindow) {
        if ui.get_viewer_video() {
            if let Some(player) = self.player.borrow().as_ref() {
                player.close();
            }
            ui.set_viewer_video(false);
            ui.set_video_playing(false);
        }
    }

    pub(crate) fn shutdown(&self) {
        self.player.borrow_mut().take();
    }

    fn update(&self, ui: &AppWindow) {
        let Some(result) = self
            .player
            .borrow()
            .as_ref()
            .and_then(Playback::take_update)
        else {
            return;
        };
        if !ui.get_viewer_video() || !ui.get_viewer_open() {
            return;
        }
        let Ok(state) = result else {
            ui.set_video_failed(true);
            ui.set_video_playing(false);
            ui.set_viewer_status_message(Default::default());
            return;
        };
        let playing = state.playing && !state.ended;
        ui.set_video_playing(playing);
        if playing && ui.window().is_minimized() {
            self.send(VideoCommand::Playing(false));
        }
        let duration = state.duration_ms.unwrap_or_default();
        self.duration.set(duration);
        ui.set_video_seekable(duration > 0);
        let position = state.position_ms;
        if duration > 0 {
            ui.set_video_progress(position.min(duration) as f32 / duration as f32);
        }
        let total = if duration > 0 {
            format_playback_time(duration)
        } else {
            "--:--".into()
        };
        ui.set_video_time(format!("{} / {total}", format_playback_time(position)).into());
        if let Some(frame) = state.frame {
            let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &frame.rgba,
                frame.width,
                frame.height,
            );
            ui.set_viewer_image(Image::from_rgba8(pixels));
            ui.set_viewer_has_image(true);
            ui.set_viewer_status_message(Default::default());
        }
    }

    fn send(&self, cmd: VideoCommand) {
        if let Some(player) = self.player.borrow().as_ref() {
            player.send(cmd);
        }
    }
}

fn wake_ui() {
    let _ = slint::invoke_from_event_loop(|| with_video(VideoController::update));
}

fn with_video(f: impl FnOnce(&VideoController, &AppWindow)) {
    with_shell(|shell| {
        if let Some(ui) = shell.ui.upgrade()
            && ui.get_viewer_video()
        {
            f(&shell.video, &ui);
        }
    });
}

pub(crate) fn wire_callbacks(ui: &AppWindow) {
    ui.on_video_toggle_play(|| {
        with_video(|video, w| {
            let play = !w.get_video_playing();
            w.set_video_playing(play);
            video.send(VideoCommand::Playing(play));
        })
    });
    ui.on_video_seek(|fraction| {
        with_video(|video, _| {
            let duration = video.duration.get();
            if duration != 0 && fraction.is_finite() {
                let ms = (f64::from(fraction.clamp(0., 1.)) * duration as f64).round() as u64;
                video.send(VideoCommand::Seek(ms));
            }
        })
    });
    ui.on_video_toggle_mute(|| {
        with_video(|video, w| {
            let muted = !w.get_video_muted();
            w.set_video_muted(muted);
            video.send(VideoCommand::Muted(muted));
        })
    });
    ui.on_video_set_volume(|v| {
        with_video(|video, w| {
            if v.is_finite() {
                let volume = v.clamp(0., 1.);
                w.set_video_volume(volume);
                video.send(VideoCommand::Volume(volume.into()));
            }
        })
    });
    ui.on_video_toggle_loop(|| {
        with_video(|video, w| {
            let looping = !w.get_video_looping();
            w.set_video_looping(looping);
            video.send(VideoCommand::Looping(looping));
        })
    });
}
