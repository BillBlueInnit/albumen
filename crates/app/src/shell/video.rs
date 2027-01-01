//! Playback controls. Decoding happens on the core playback worker.
#![forbid(unsafe_code)]

use std::path::Path;

use albumen_core_api::playback::{Movie, VideoCommand, playback_supported};

use slint::ComponentHandle;

use super::{AppShell, with_shell};
use crate::controllers::video::VideoController;
use crate::{AppWindow, ViewerState};

/// Called by the playback worker when a frame or state change is ready.
pub(super) fn wake_ui() {
    let _ = slint::invoke_from_event_loop(|| with_shell(AppShell::video_changed));
}

impl AppShell {
    pub(super) fn video_changed(&self) {
        self.with_ui(|shell, ui| {
            // A frame is as large as the window. While fingers move the picture, it waits, and
            // `follow_swipe` asks again.
            if ui.global::<ViewerState>().get_swiping() {
                return;
            }
            if !shell.video.update(ui) {
                shell.set_status(
                    shell
                        .locale
                        .get()
                        .pick("This Live Photo can’t be played", "无法播放此实况照片"),
                );
            }
        });
    }

    /// The moving part of the open photo, if it can be played.
    fn live_movie(&self) -> Option<Movie> {
        self.moving_part().filter(|_| playback_supported())
    }

    fn moving_part(&self) -> Option<Movie> {
        let open = {
            let viewer = self.viewer.try_borrow().ok()?;
            viewer.current_path().map(Path::to_path_buf)
        };
        if let Some(movie) = open.and_then(|path| self.folder_clip(&path)?) {
            return Some(movie);
        }
        let item = self.viewer_item()?;
        let (path, part) = self.grid.try_borrow().ok()?.live_clip(item)?;
        Some(Movie { path, part })
    }

    pub(super) fn sync_live(&self, ui: &AppWindow) {
        let is_live = self.live_movie().is_some();
        let state = ui.global::<ViewerState>();
        state.set_is_live(is_live);
        state.set_can_split(self.live_movie().is_some_and(|m| m.part.is_none()));
        if is_live {
            state.set_candidate("".into());
        }
    }

    pub(super) fn check_suggestion(&self, ui: &AppWindow, path: &Path) {
        ui.global::<ViewerState>().set_candidate("".into());
        if self.live_movie().is_some() || !playback_supported() {
            return;
        }
        let path = path.to_path_buf();
        self.look_up(
            "albumen-live-suggestion",
            move || {
                let movie = albumen_core_api::live::suggestion(&path);
                (path, movie)
            },
            |shell, (path, movie)| {
                if let Some(movie) = movie
                    && shell.viewer.borrow().current_path() == Some(path.as_path())
                    && shell.live_movie().is_none()
                {
                    shell.with_ui(|_, ui| {
                        ui.global::<ViewerState>().set_candidate(
                            movie
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .as_ref()
                                .into(),
                        )
                    });
                }
            },
        );
    }

    fn change_pair(&self, join: bool) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        let Some(photo) = self.viewer.borrow().current_path().map(Path::to_path_buf) else {
            return;
        };
        let movie = if join {
            let Some(ui) = self.ui.upgrade() else {
                return;
            };
            let name = ui.global::<ViewerState>().get_candidate();
            if name.is_empty() {
                return;
            }
            photo.with_file_name(name.as_str())
        } else {
            let Some(movie) = self.live_movie().filter(|m| m.part.is_none()) else {
                return;
            };
            movie.path
        };
        self.spawn_task(
            "albumen-pair",
            move || {
                let saved = albumen_core_api::LibraryDb::open(
                    &paths.library_db_path(),
                    &paths.backups_dir(),
                )
                .is_ok_and(|db| albumen_core_api::live::decide(&db, &photo, &movie, join));
                (photo, saved)
            },
            |shell, (photo, saved)| {
                if !saved {
                    shell.set_status(
                        shell
                            .locale
                            .get()
                            .pick("Couldn’t change the pairing", "无法修改配对"),
                    );
                    return;
                }
                shell.rescan(albumen_core_api::ScanScope {
                    full: true,
                    ..Default::default()
                });
                if shell.viewer.borrow().is_open()
                    && shell.viewer.borrow().current_path() == Some(photo.as_path())
                {
                    shell.open_path(photo);
                }
            },
        );
    }

    /// Someone who opens the movie of a Live Photo wants to see it move.
    pub(super) fn play_if_expected(&self) {
        if self.plays_when_shown.take()
            && let Some(movie) = self.live_movie()
        {
            self.with_ui(|shell, ui| shell.video.play_live(ui, movie));
        }
    }

    /// Shows the movie of a Live Photo by itself, with the controls of a video, or the photo.
    fn show_clip(&self, alone: bool) {
        self.with_ui(|shell, ui| {
            let state = ui.global::<ViewerState>();
            if alone == state.get_clip_alone() {
                return;
            }
            if !alone {
                return shell.leave_clip(ui);
            }
            if let Some(movie) = shell.live_movie() {
                shell.video.open(ui, movie);
                state.set_clip_alone(true);
            }
        });
    }

    fn leave_clip(&self, ui: &AppWindow) {
        self.video.close(ui);
        let photo = self.viewer.try_borrow().ok();
        let photo = photo.and_then(|viewer| viewer.current_image());
        // While it is still being decoded, the thumbnail stands in again.
        let state = ui.global::<ViewerState>();
        state.set_has_image(photo.is_some());
        state.set_image(photo.unwrap_or_default());
    }

    fn toggle_live(&self) {
        self.with_ui(|shell, ui| {
            if ui.global::<ViewerState>().get_clip_alone() {
                shell.leave_clip(ui);
            }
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
    state.on_pair(|join| with_shell(|s| s.change_pair(join)));
    state.on_toggle_live(|| with_shell(AppShell::toggle_live));
    state.on_show_clip(|alone| with_shell(|shell| shell.show_clip(alone)));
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
    state.on_set_speed(|index| with_video(|video, ui| video.set_speed(ui, index)));
    state.on_boost(|held| with_video(|video, ui| video.boost(ui, held)));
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
