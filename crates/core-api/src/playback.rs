//! One on-demand playback thread owns the native player. Commands and UI
//! notifications are coalesced so neither scrubbing nor slow rendering can
//! queue an unbounded number of frames.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use albumen_jobs::PoisonJournal;
pub use albumen_media::{PlaybackError, VideoSnapshot, playback_supported};
use albumen_media::{VideoBackend, open_video};
use albumen_model::ByteRange;

use crate::metadata_api::probe_is_cloud_placeholder;
use crate::viewer::{VIEWER_POISON_SCOPE, is_video, load_poisoned_keys, poison_key};

#[derive(Clone, Copy, Debug)]
pub enum VideoCommand {
    Playing(bool),
    Seek(u64),
    Rate(f64),
    Volume(f64),
    Muted(bool),
    Looping(bool),
}

#[derive(Default, Debug)]
struct Commands {
    playing: Option<bool>,
    seek: Option<u64>,
    rate: Option<f64>,
    volume: Option<f64>,
    muted: Option<bool>,
    looping: Option<bool>,
}

impl Commands {
    fn push(&mut self, command: VideoCommand) {
        match command {
            VideoCommand::Playing(value) => self.playing = Some(value),
            VideoCommand::Rate(v) if (0.5..=3.).contains(&v) => self.rate = Some(v),
            VideoCommand::Rate(_) => {}
            VideoCommand::Seek(ms) => self.seek = Some(ms),
            VideoCommand::Volume(v) if v.is_finite() => self.volume = Some(v.clamp(0., 1.)),
            VideoCommand::Volume(_) => {}
            VideoCommand::Muted(value) => self.muted = Some(value),
            VideoCommand::Looping(value) => self.looping = Some(value),
        }
    }

    fn apply(self, player: &mut dyn VideoBackend) -> Result<(), PlaybackError> {
        if let Some(volume) = self.volume {
            player.set_volume(volume)?;
        }
        if let Some(muted) = self.muted {
            player.set_muted(muted)?;
        }
        if let Some(looping) = self.looping {
            player.set_looping(looping)?;
        }
        if let Some(ms) = self.seek {
            player.seek(ms)?;
        }
        match self.playing {
            Some(true) => player.play(),
            Some(false) => player.pause(),
            None => Ok(()),
        }
    }
}

type Update = Result<VideoSnapshot, PlaybackError>;

/// A movie to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Movie {
    pub path: PathBuf,
    /// Where it is in the file, for the moving part of a photo.
    pub part: Option<ByteRange>,
}

#[derive(Default, Debug)]
struct Mailbox {
    shutdown: bool,
    replace: bool,
    next: Option<Movie>,
    commands: Commands,
    update: Option<Update>,
}

impl Mailbox {
    fn replace(&mut self, next: Option<Movie>) {
        self.replace = true;
        self.commands = Commands {
            playing: next.as_ref().map(|_| true),
            ..Commands::default()
        };
        self.next = next;
        self.update = None;
    }

    /// Discard results from an engine being replaced. Position-only updates
    /// must not overwrite a decoded frame waiting for the UI.
    fn publish(&mut self, mut next: Update) -> bool {
        if self.replace || self.shutdown {
            return false;
        }
        if let (Ok(state), Some(Ok(old))) = (&mut next, &mut self.update)
            && state.frame.is_none()
        {
            state.frame = old.frame.take();
        }
        self.update.replace(next).is_none()
    }
}

#[derive(Debug)]
pub struct Playback {
    mailbox: Arc<Mutex<Mailbox>>,
    worker: Option<JoinHandle<()>>,
}

impl Playback {
    /// The wake callback should schedule one call to `take_update` on the UI thread.
    pub fn new(journal: Option<PathBuf>, wake: fn()) -> std::io::Result<Self> {
        Self::with_session(
            move |movie, shared| run_session(movie, journal.as_deref(), shared, wake),
            wake,
        )
    }

    fn with_session(
        session: impl Fn(&Movie, &Mutex<Mailbox>) -> Result<(), PlaybackError> + Send + 'static,
        wake: fn(),
    ) -> std::io::Result<Self> {
        let mailbox = Arc::new(Mutex::new(Mailbox::default()));
        let shared = Arc::clone(&mailbox);
        let worker = thread::Builder::new()
            .name("albumen-video".into())
            .spawn(move || {
                loop {
                    let movie = {
                        let mut state = shared.lock().expect("video mailbox");
                        if state.shutdown {
                            return;
                        }
                        state.replace = false;
                        state.next.take()
                    };
                    let Some(movie) = movie else {
                        thread::park();
                        continue;
                    };
                    if session(&movie, &shared).is_err()
                        && shared
                            .lock()
                            .expect("video mailbox")
                            .publish(Err(PlaybackError))
                    {
                        wake();
                    }
                }
            })?;
        Ok(Self {
            mailbox,
            worker: Some(worker),
        })
    }

    pub fn open(&self, movie: Movie, volume: f64, muted: bool, looping: bool) {
        self.change(|m| {
            m.replace(Some(movie));
            m.commands.push(VideoCommand::Volume(volume));
            m.commands.push(VideoCommand::Muted(muted));
            m.commands.push(VideoCommand::Looping(looping));
        });
    }

    pub fn close(&self) {
        self.change(|m| m.replace(None));
    }

    pub fn send(&self, cmd: VideoCommand) {
        self.change(|m| m.commands.push(cmd));
    }

    fn change(&self, f: impl FnOnce(&mut Mailbox)) {
        f(&mut self.mailbox.lock().expect("video mailbox"));
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub fn take_update(&self) -> Option<Update> {
        self.mailbox.lock().expect("video mailbox").update.take()
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.change(|m| m.shutdown = true);
        albumen_jobs::finish_workers(self.worker.take(), Duration::from_millis(40));
    }
}

fn run_session(
    movie: &Movie,
    journal_path: Option<&Path>,
    shared: &Mutex<Mailbox>,
    wake: fn(),
) -> Result<(), PlaybackError> {
    let Movie { path, part } = movie;
    let is_movie = part.is_some() || is_video(path);
    if !is_movie || !matches!(probe_is_cloud_placeholder(path), Ok(false)) {
        return Err(PlaybackError);
    }
    // A clip that crashes the system's codec must not make its photo unreadable as well.
    let purpose = if part.is_some() {
        "motion-clip"
    } else {
        VIEWER_POISON_SCOPE
    };
    let key = poison_key(purpose, path).ok_or(PlaybackError)?;
    if load_poisoned_keys(journal_path).contains(&key) {
        return Err(PlaybackError);
    }
    let journal = journal_path
        .map(PoisonJournal::open)
        .transpose()
        .map_err(|_| PlaybackError)?;
    // Codecs crash when they open a file. Once there is a picture, the movie counts as safe:
    // whoever turns the computer off while it plays should be able to watch it again.
    {
        let state = shared.lock().expect("video mailbox");
        if state.replace || state.shutdown {
            return Ok(());
        }
    }
    let mut guard = journal
        .as_ref()
        .map(|j| j.guard(key))
        .transpose()
        .map_err(|_| PlaybackError)?;
    let mut player = open_video(path, *part)?;
    let mut settle_until = Instant::now();
    let mut last = None;
    let mut rate_rejected = None;
    let mut wanted_rate = 1.;
    loop {
        let commands = {
            let mut state = shared.lock().expect("video mailbox");
            if state.replace || state.shutdown {
                return Ok(());
            }
            std::mem::take(&mut state.commands)
        };
        // The OS completes paused seeks asynchronously. Let the new frame
        // arrive, then sleep indefinitely until the next command.
        if commands.seek.is_some() || commands.playing.is_some() {
            settle_until = Instant::now() + Duration::from_millis(750);
        }
        if let Some(rate) = commands.rate {
            wanted_rate = rate;
            rate_rejected = (!player.set_rate(rate)).then_some(rate);
            if rate_rejected.is_some() {
                wanted_rate = 1.;
                player.set_rate(1.);
            }
            settle_until = Instant::now() + Duration::from_millis(750);
        }
        let started = commands.playing == Some(true);
        commands.apply(player.as_mut())?;
        // Play can put the engine back to 1×. Keep the speed that was asked for.
        if started && rate_rejected.is_none() {
            let _ = player.set_rate(wanted_rate);
        }
        let mut state = player.poll()?;
        state.rate_rejected = state.rate_rejected.or(rate_rejected);
        if state.frame.is_some()
            && let Some(guard) = guard.take()
        {
            guard.finish().map_err(|_| PlaybackError)?;
        }
        let ended = state.ended;
        let active = state.playing && !ended;
        let stamp = (
            state.position_ms / 100,
            state.duration_ms,
            active,
            ended,
            state.rate_rejected,
        );
        if state.frame.is_some() || last != Some(stamp) {
            last = Some(stamp);
            if shared.lock().expect("video mailbox").publish(Ok(state)) {
                wake();
            }
        }
        if active || Instant::now() < settle_until {
            thread::park_timeout(Duration::from_millis(12));
        } else {
            thread::park();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_media::VideoFrame;

    #[test]
    fn shutdown_during_video_open_discards_late_results() {
        let (entered, opening) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let player = Playback::with_session(
            move |_, _| {
                entered.send(()).unwrap();
                let _ = blocked.recv_timeout(Duration::from_secs(2));
                Err(PlaybackError)
            },
            || panic!("late wake after shutdown"),
        )
        .unwrap();
        player.open(
            Movie {
                path: "synthetic.mov".into(),
                part: None,
            },
            0.,
            true,
            false,
        );
        opening.recv_timeout(Duration::from_secs(5)).unwrap();
        let state = player.mailbox.clone();
        let start = Instant::now();
        drop(player);
        let elapsed = start.elapsed();
        eprintln!("video shutdown {elapsed:?}");
        release.send(()).unwrap();
        assert!(elapsed < Duration::from_millis(200), "{elapsed:?}");
        assert!(state.lock().unwrap().shutdown);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&state) > 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(Arc::strong_count(&state), 1);
        assert!(state.lock().unwrap().update.is_none());
    }

    #[test]
    fn coalesces_updates_and_drops_late_frames_on_navigation() {
        let mut mailbox = Mailbox::default();
        let frame = VideoFrame {
            width: 1,
            height: 1,
            rgba: vec![42; 4],
        };
        assert!(mailbox.publish(Ok(VideoSnapshot {
            frame: Some(frame),
            ..Default::default()
        })));
        assert!(!mailbox.publish(Ok(VideoSnapshot {
            position_ms: 100,
            ..Default::default()
        })));
        let Some(Ok(update)) = mailbox.update.take() else {
            panic!("missing update")
        };
        assert_eq!(update.position_ms, 100);
        assert_eq!(update.frame.expect("retained frame").rgba, vec![42; 4]);
        mailbox.replace(Some(Movie {
            path: "next.mov".into(),
            part: None,
        }));
        assert!(!mailbox.publish(Err(PlaybackError)));
        assert!(mailbox.update.is_none());
    }

    #[test]
    fn poisoned_video_is_rejected_before_a_new_decode_attempt() {
        let dir = tempfile::tempdir().expect("test directory");
        let movie = dir.path().join("crash.mov");
        std::fs::File::create(&movie).expect("test file");
        let journal = dir.path().join("poison.journal");
        let key = poison_key(VIEWER_POISON_SCOPE, &movie).expect("movie key");
        PoisonJournal::open(&journal)
            .expect("journal")
            .begin(key)
            .expect("record crash");
        let before = std::fs::read(&journal).expect("before");
        let movie = Movie {
            path: movie,
            part: None,
        };
        assert!(run_session(&movie, Some(&journal), &Mutex::default(), || {}).is_err());
        assert_eq!(std::fs::read(&journal).expect("after"), before);
    }

    #[test]
    fn scrubbing_is_bounded_and_old_commands_do_not_leak() {
        let mut m = Mailbox::default();
        for ms in 0..1000 {
            m.commands.push(VideoCommand::Seek(ms));
        }
        for rate in [0.5, 0.75, 1., 1.25, 1.5, 2., 3., -1., f64::NAN] {
            m.commands.push(VideoCommand::Rate(rate));
        }
        assert_eq!(m.commands.rate, Some(3.));
        m.commands.push(VideoCommand::Volume(1.5));
        m.commands.push(VideoCommand::Volume(f64::NAN));
        assert_eq!(m.commands.seek, Some(999));
        assert_eq!(m.commands.volume, Some(1.));
        m.replace(None);
        assert!(m.commands.rate.is_none());
        assert!(m.commands.seek.is_none() && m.commands.volume.is_none());
    }
}
