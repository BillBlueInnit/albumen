//! Playback controls. Decoding happens on the core playback worker.
#![forbid(unsafe_code)]

use albumen_core_api::playback::{Movie, PLAYBACK_SUPPORTED, VideoCommand};

use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::video::VideoController;
use crate::{AppWindow, ViewerState};

/// Called by the playback worker when a frame or state change is ready.
pub(super) fn wake_ui() {
    let _ = slint::invoke_from_event_loop(|| with_shell(AppShell::video_changed));
}

impl AppShell {
    fn video_changed(&self) {
        self.with_ui(|shell, ui| {
            if !shell.video.update(ui) {
                shell.set_status(shell.locale.pick(
                    "The moving part of this photo could not be played.",
                    "无法播放这张照片的动态部分。",
                ));
            }
        });
    }

    /// The moving part of the open photo.
    pub(super) fn live_movie(&self) -> Option<Movie> {
        let item = self.viewer_item().filter(|_| PLAYBACK_SUPPORTED)?;
        let (path, part) = self.grid.try_borrow().ok()?.live_clip(item)?;
        Some(Movie { path, part })
    }

    fn toggle_live(&self) {
        self.with_ui(|shell, ui| {
            if shell.video.is_live() {
                shell.video.stop_live(ui);
            } else if let Some(movie) = shell.live_movie() {
                shell.video.play_live(ui, movie);
            }
        });
    }
}

fn with_video(f: impl FnOnce(&VideoController, &AppWindow)) {
    with_shell(|shell| {
        shell.with_ui(|shell, ui| {
            if ui.global::<ViewerState>().get_is_video() {
                f(&shell.video, ui);
            }
        });
    });
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.on_toggle_live(|| with_shell(AppShell::toggle_live));
    state.on_live_faded(|| {
        with_shell(|shell| shell.with_ui(|shell, ui| shell.video.live_faded(ui)));
    });
    state.on_toggle_play(|| {
        with_video(|video, ui| {
            let play = !ui.global::<ViewerState>().get_playing();
            ui.global::<ViewerState>().set_playing(play);
            video.send(VideoCommand::Playing(play));
        });
    });
    state.on_seek(|fraction| with_video(|video, _| video.seek(fraction)));
    state.on_toggle_mute(|| {
        with_video(|video, ui| {
            let muted = !ui.global::<ViewerState>().get_muted();
            ui.global::<ViewerState>().set_muted(muted);
            video.send(VideoCommand::Muted(muted));
        });
    });
    state.on_set_volume(|volume| {
        with_video(|video, ui| {
            if volume.is_finite() {
                let volume = volume.clamp(0., 1.);
                ui.global::<ViewerState>().set_volume(volume);
                video.send(VideoCommand::Volume(volume.into()));
            }
        });
    });
    state.on_toggle_loop(|| {
        with_video(|video, ui| {
            let looping = !ui.global::<ViewerState>().get_looping();
            ui.global::<ViewerState>().set_looping(looping);
            video.send(VideoCommand::Looping(looping));
        });
    });
}
