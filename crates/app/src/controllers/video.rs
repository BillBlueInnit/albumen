//! Slint adapter for the on-demand video worker. No native objects on the UI thread.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use albumen_core_api::playback::{Movie, Playback, VideoCommand, VideoSnapshot};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::{AppWindow, ViewerState, format::format_playback_time};

pub(crate) struct VideoController {
    journal: Option<PathBuf>,
    wake: fn(),
    player: RefCell<Option<Playback>>,
    duration: Cell<u64>,
    /// The moving part of a photo is playing, not a video.
    live: Cell<bool>,
}

impl VideoController {
    pub(crate) fn new(journal: Option<PathBuf>, wake: fn()) -> Self {
        Self {
            journal,
            wake,
            player: RefCell::default(),
            duration: Cell::default(),
            live: Cell::default(),
        }
    }

    /// Starts `movie` in place of what is playing. Returns `false` without a player.
    fn start(&self, ui: &AppWindow, movie: Movie, looping: bool) -> bool {
        let mut slot = self.player.borrow_mut();
        if slot.is_none() {
            *slot = Playback::new(self.journal.clone(), self.wake).ok();
        }
        let state = ui.global::<ViewerState>();
        if let Some(player) = &*slot {
            player.open(movie, state.get_volume().into(), state.get_muted(), looping);
        }
        slot.is_some()
    }

    /// Plays the moving part of the open photo once, on top of it.
    pub(crate) fn play_live(&self, ui: &AppWindow, movie: Movie) {
        self.live.set(self.start(ui, movie, false));
        ui.global::<ViewerState>().set_live_playing(self.live.get());
    }

    /// The photo comes back. The last frame stays below it until it has faded out.
    pub(crate) fn stop_live(&self, ui: &AppWindow) {
        if self.live.replace(false) {
            if let Some(player) = self.player.borrow().as_ref() {
                player.close();
            }
            ui.global::<ViewerState>().set_live_playing(false);
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live.get()
    }

    /// Shows the controls of a video that will be opened when the fingers rest.
    pub(crate) fn announce(&self, ui: &AppWindow) {
        self.duration.set(0);
        ui.global::<ViewerState>().set_is_video(true);
        ui.global::<ViewerState>()
            .set_no_video_backend(!albumen_core_api::playback::playback_supported());
        ui.global::<ViewerState>().set_failed(false);
        ui.global::<ViewerState>().set_playing(true);
        ui.global::<ViewerState>().set_seekable(false);
        ui.global::<ViewerState>().set_progress(0.);
        ui.global::<ViewerState>().set_time("0:00 / --:--".into());
        self.drop_live(ui);
    }

    /// Shows `movie` in place of a photo, with controls.
    pub(crate) fn open(&self, ui: &AppWindow, movie: Movie) {
        self.announce(ui);
        let looping = ui.global::<ViewerState>().get_looping();
        if !self.start(ui, movie, looping) {
            ui.global::<ViewerState>().set_failed(true);
            ui.global::<ViewerState>().set_playing(false);
        }
    }

    /// Another photo is shown, so nothing of the last one may stay.
    fn drop_live(&self, ui: &AppWindow) {
        self.stop_live(ui);
        self.live_faded(ui);
    }

    /// The last frame is not visible any more.
    pub(crate) fn live_faded(&self, ui: &AppWindow) {
        let state = ui.global::<ViewerState>();
        if state.get_has_live_frame() {
            state.set_has_live_frame(false);
            state.set_live_frame(Image::default());
        }
    }

    pub(crate) fn close(&self, ui: &AppWindow) {
        self.drop_live(ui);
        if ui.global::<ViewerState>().get_is_video() {
            if let Some(player) = self.player.borrow().as_ref() {
                player.close();
            }
            ui.global::<ViewerState>().set_is_video(false);
            ui.global::<ViewerState>().set_clip_alone(false);
            ui.global::<ViewerState>().set_playing(false);
        }
    }

    pub(crate) fn shutdown(&self) {
        self.player.borrow_mut().take();
    }

    /// Shows what the player has done. Returns `false` if a Live Photo cannot be played.
    pub(crate) fn update(&self, ui: &AppWindow) -> bool {
        let update = self
            .player
            .borrow()
            .as_ref()
            .and_then(Playback::take_update);
        let Some(result) = update else {
            return true;
        };
        if !self.live.get() {
            self.update_video(ui, result.ok());
            return true;
        }
        let Ok(snapshot) = result else {
            self.stop_live(ui);
            return false;
        };
        if let Some(frame) = snapshot.frame {
            let state = ui.global::<ViewerState>();
            state.set_live_frame(image_of(&frame.rgba, frame.width, frame.height));
            state.set_has_live_frame(true);
        }
        if snapshot.ended || ui.window().is_minimized() {
            self.stop_live(ui);
        }
        true
    }

    fn update_video(&self, ui: &AppWindow, snapshot: Option<VideoSnapshot>) {
        if !ui.global::<ViewerState>().get_is_video() || !ui.global::<ViewerState>().get_open() {
            return;
        }
        let Some(state) = snapshot else {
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
            ui.global::<ViewerState>()
                .set_image(image_of(&frame.rgba, frame.width, frame.height));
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

fn image_of(rgba: &[u8], width: u32, height: u32) -> Image {
    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    Image::from_rgba8(pixels)
}
