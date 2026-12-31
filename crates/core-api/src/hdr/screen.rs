//! Shows the light of an HDR photo above the window, where the system can do that.
//!
//! The interface draws every photo as SDR. Once one has come to rest, its bright version is
//! laid exactly over it, with holes for the controls. Without a screen for it, nothing happens.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use super::{HdrKind, HdrPhoto, kind, load};

/// Less than this is not worth another surface.
const LEAST_HEADROOM: f32 = 1.1;
/// Half floats take 8 bytes per pixel. A larger photo is only shown as large as the window.
const MOST_PIXELS: u64 = 16 << 20;

/// A control above the photo.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cutout {
    /// Left, top, width and height in pixels of the window.
    pub rect: [f32; 4],
    pub radius: f32,
    /// How much of the control there is while it fades.
    pub opacity: f32,
}

/// Where the photo is, in pixels of the window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HdrView {
    pub window: [f32; 2],
    /// Pixels for each logical one.
    pub scale: f32,
    /// Left, top, width and height. It can reach beyond the window.
    pub photo: [f32; 4],
    pub cutouts: Vec<Cutout>,
    /// How much of the light there is while it comes and goes.
    pub strength: f32,
}

impl HdrView {
    /// The surfaces count what is covered twice as not covered. Controls that touch become one.
    fn holes(&self) -> Vec<([f32; 4], f32, f32)> {
        let mut waiting: VecDeque<Cutout> = self
            .cutouts
            .iter()
            .filter(|hole| hole.opacity > 0. && hole.rect[2] > 0. && hole.rect[3] > 0.)
            .copied()
            .collect();
        let mut holes: Vec<Cutout> = Vec::with_capacity(waiting.len());
        while let Some(hole) = waiting.pop_front() {
            let meets = |other: &Cutout| {
                let ([ax, ay, aw, ah], [bx, by, bw, bh]) = (hole.rect, other.rect);
                ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
            };
            let Some(at) = holes.iter().position(meets) else {
                holes.push(hole);
                continue;
            };
            let other = holes.swap_remove(at);
            let ([ax, ay, aw, ah], [bx, by, bw, bh]) = (hole.rect, other.rect);
            let (x, y) = (ax.min(bx), ay.min(by));
            waiting.push_back(Cutout {
                rect: [x, y, (ax + aw).max(bx + bw) - x, (ay + ah).max(by + bh) - y],
                radius: hole.radius.min(other.radius),
                opacity: hole.opacity.max(other.opacity),
            });
        }
        let parts = holes.iter().map(|h| (h.rect, h.radius, h.opacity));
        parts.collect()
    }
}

/// A photo whose light can be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HdrReady {
    /// What [`HdrScreen::open`] returned for it.
    pub ticket: u64,
    pub kind: HdrKind,
    /// What was read, and the size of the whole photo.
    pub size: (u32, u32),
    pub full_size: (u32, u32),
}

impl HdrReady {
    fn new(ticket: u64, kind: HdrKind, photo: &HdrPhoto) -> Self {
        Self {
            ticket,
            kind,
            size: (photo.width, photo.height),
            full_size: photo.full_size,
        }
    }
}

#[derive(Default)]
struct State {
    stop: bool,
    open: Option<(u64, PathBuf, Option<u32>)>,
    #[cfg(not(target_os = "macos"))]
    hide: bool,
    #[cfg(not(target_os = "macos"))]
    view: Option<HdrView>,
    ready: Option<HdrReady>,
    /// On its way to the thread of the interface, which alone may show it on macOS.
    #[cfg(target_os = "macos")]
    loaded: Option<HdrPhoto>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// The photo that is wanted. Whatever is loaded for another one stops.
    ticket: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leaves something for the thread of the interface, unless the photo was closed meanwhile.
    /// `HdrScreen` changes the ticket before it clears the state, so nothing arrives later.
    fn publish(&self, ticket: u64, leave: impl FnOnce(&mut State)) -> bool {
        let mut state = self.lock();
        let is_wanted = self.ticket.load(Ordering::Acquire) == ticket;
        if is_wanted {
            leave(&mut state);
        }
        is_wanted
    }

    /// Reads a photo as bright as the screen can show it.
    fn read(
        &self,
        ticket: u64,
        path: &Path,
        short_edge: Option<u32>,
        headroom: impl FnOnce() -> f32,
    ) -> Option<(HdrKind, HdrPhoto)> {
        let kind = kind(path)?;
        let headroom = headroom();
        if headroom < LEAST_HEADROOM {
            return None;
        }
        let is_over = || self.ticket.load(Ordering::Acquire) != ticket;
        let photo = load(path, short_edge, headroom, &is_over).ok()??;
        (!is_over() && photo.peak > 1.).then_some((kind, photo))
    }
}

enum Job {
    Open(u64, PathBuf, Option<u32>),
    // On macOS, the thread of the interface does these.
    #[cfg(not(target_os = "macos"))]
    View(HdrView),
    #[cfg(not(target_os = "macos"))]
    Hide,
}

fn next(shared: &Shared) -> Option<Job> {
    let mut state = shared.lock();
    loop {
        if state.stop {
            return None;
        }
        #[cfg(not(target_os = "macos"))]
        if std::mem::take(&mut state.hide) {
            return Some(Job::Hide);
        }
        if let Some((ticket, path, edge)) = state.open.take() {
            return Some(Job::Open(ticket, path, edge));
        }
        #[cfg(not(target_os = "macos"))]
        if let Some(view) = state.view.take() {
            return Some(Job::View(view));
        }
        state = shared
            .wake
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// The light above one window. Belongs to the thread of the interface and must be dropped before
/// the window is closed.
pub struct HdrScreen {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    #[cfg(target_os = "macos")]
    presenter: std::cell::RefCell<Option<presenter::Presenter>>,
    #[cfg(target_os = "macos")]
    window: raw_window_handle::RawWindowHandle,
}

impl std::fmt::Debug for HdrScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HdrScreen").finish_non_exhaustive()
    }
}

impl HdrScreen {
    /// `notify` runs on another thread as soon as [`Self::ready`] has something new, and `redraw`
    /// has to make the window draw once more. Returns `None` where no screen could show HDR.
    pub fn attach(
        window: &(impl HasWindowHandle + HasDisplayHandle),
        notify: impl Fn() + Send + 'static,
        redraw: impl Fn() + Send + 'static,
    ) -> Option<Self> {
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new().name("albumen-hdr".to_owned());
        #[cfg(not(target_os = "macos"))]
        let thread = {
            let target = presenter::Target::new(window, redraw)?;
            thread
                .spawn(move || run(&worker, target.present(), &notify))
                .ok()?
        };
        #[cfg(target_os = "macos")]
        let (handle, thread) = {
            drop(redraw);
            let handle = window.window_handle().ok()?.as_raw();
            let run = move || read_all(&worker, &notify);
            (handle, thread.spawn(run).ok()?)
        };
        Some(Self {
            shared,
            thread: Some(thread),
            #[cfg(target_os = "macos")]
            presenter: std::cell::RefCell::new(None),
            #[cfg(target_os = "macos")]
            window: handle,
        })
    }

    /// Reads a photo in the background, with its shorter side at least `short_edge` long. What
    /// was there before leaves. Returns a ticket that is new every time.
    pub fn open(&self, path: PathBuf, short_edge: Option<u32>) -> u64 {
        let ticket = self.shared.ticket.fetch_add(1, Ordering::AcqRel) + 1;
        #[cfg(target_os = "macos")]
        self.hide();
        #[cfg(target_os = "macos")]
        if presenter::headroom(self.window) < LEAST_HEADROOM {
            return ticket;
        }
        let mut state = self.shared.lock();
        state.open = Some((ticket, path, short_edge));
        #[cfg(not(target_os = "macos"))]
        {
            (state.hide, state.view) = (true, None);
        }
        state.ready = None;
        drop(state);
        self.shared.wake.notify_one();
        ticket
    }

    /// Whether a photo of this size can also be read with every pixel for a closer look.
    pub fn can_be_whole((width, height): (u32, u32)) -> bool {
        u64::from(width) * u64::from(height) <= MOST_PIXELS
    }

    /// The photo that can be placed now. Call this on the thread of the interface after `notify`.
    pub fn ready(&self) -> Option<HdrReady> {
        let mut state = self.shared.lock();
        #[cfg(target_os = "macos")]
        if let Some(photo) = state.loaded.take() {
            let mut presenter = self.presenter.borrow_mut();
            if presenter.is_none() {
                *presenter = presenter::Presenter::new(self.window);
            }
            let is_taken = presenter
                .as_mut()
                .is_some_and(|presenter| presenter.set_photo(photo));
            if !is_taken {
                state.ready = None;
            }
        }
        state.ready.take()
    }

    /// Shows the photo that is ready in its place.
    pub fn place(&self, view: HdrView) {
        #[cfg(target_os = "macos")]
        if let Some(presenter) = self.presenter.borrow_mut().as_mut() {
            presenter.draw(&view);
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.shared.lock().view = Some(view);
            self.shared.wake.notify_one();
        }
    }

    /// Takes the light away and gives its memory back.
    pub fn close(&self) {
        self.shared.ticket.fetch_add(1, Ordering::AcqRel);
        self.hide();
    }

    fn hide(&self) {
        let mut state = self.shared.lock();
        (state.open, state.ready) = (None, None);
        #[cfg(target_os = "macos")]
        {
            state.loaded = None;
            drop(state);
            if let Some(presenter) = self.presenter.borrow_mut().as_mut() {
                presenter.hide();
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            (state.hide, state.view) = (true, None);
            drop(state);
            self.shared.wake.notify_one();
        }
    }
}

impl Drop for HdrScreen {
    fn drop(&mut self) {
        self.shared.ticket.fetch_add(1, Ordering::AcqRel);
        self.shared.lock().stop = true;
        self.shared.wake.notify_one();
        // A drive that does not answer must not keep the window open.
        albumen_jobs::finish_workers(self.thread.take(), Duration::from_millis(80));
    }
}

/// Everything but reading takes place on this thread, away from the interface.
#[cfg(not(target_os = "macos"))]
fn run(shared: &Shared, mut presenter: presenter::Presenter, notify: &dyn Fn()) {
    while let Some(job) = next(shared) {
        match job {
            Job::Hide => presenter.hide(),
            Job::View(view) => presenter.draw(&view),
            Job::Open(ticket, path, edge) => {
                let read = shared.read(ticket, &path, edge, || presenter.headroom());
                let Some((kind, photo)) = read else { continue };
                let ready = HdrReady::new(ticket, kind, &photo);
                if presenter.set_photo(photo)
                    && shared.publish(ticket, |state| state.ready = Some(ready))
                {
                    notify();
                }
            }
        }
    }
}

/// Only reads. Layers belong to the thread of the interface.
#[cfg(target_os = "macos")]
fn read_all(shared: &Shared, notify: &dyn Fn()) {
    while let Some(Job::Open(ticket, path, edge)) = next(shared) {
        // It was asked for before this began, on the thread that can.
        let headroom = f32::from_bits(HEADROOM.load(Ordering::Acquire));
        if let Some((kind, photo)) = shared.read(ticket, &path, edge, || headroom) {
            let ready = HdrReady::new(ticket, kind, &photo);
            if shared.publish(ticket, |state| {
                (state.loaded, state.ready) = (Some(photo), Some(ready));
            }) {
                notify();
            }
        }
    }
}

/// How bright the screen of the window can get, as the bits of a float.
#[cfg(target_os = "macos")]
static HEADROOM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(windows)]
mod presenter {
    use std::time::{Duration, Instant};

    use albumen_platform_win::hdr::{Surface, View};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::{HdrPhoto, HdrView};

    pub(super) struct Target(isize);

    impl Target {
        pub(super) fn new(
            window: &impl HasWindowHandle,
            _redraw: impl Fn() + Send + 'static,
        ) -> Option<Self> {
            let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
                return None;
            };
            Some(Self(handle.hwnd.get()))
        }

        pub(super) fn present(self) -> Presenter {
            Presenter {
                window: self.0,
                surface: None,
                failed: None,
            }
        }
    }

    /// A graphics device is only made for the first photo that needs it, on the thread that
    /// uses it.
    pub(super) struct Presenter {
        window: isize,
        surface: Option<Surface>,
        failed: Option<Instant>,
    }

    /// A graphics driver that has just been updated or reset is back by then.
    const TRIES_AGAIN: Duration = Duration::from_secs(10);

    impl Presenter {
        pub(super) fn headroom(&mut self) -> f32 {
            if self.failed.is_some_and(|at| at.elapsed() < TRIES_AGAIN) {
                1.
            } else {
                Surface::headroom(self.window)
            }
        }

        pub(super) fn set_photo(&mut self, photo: HdrPhoto) -> bool {
            let photo = &photo;
            // A device that was there before may be lost, and then a new one takes the photo.
            (self.surface.is_some() && self.upload(photo)) || (self.renew() && self.upload(photo))
        }

        fn renew(&mut self) -> bool {
            self.surface = Surface::new(self.window)
                .inspect_err(|error| tracing::warn!(code = error.code().0, "no HDR surface"))
                .ok();
            self.failed = self.surface.is_none().then(Instant::now);
            self.surface.is_some()
        }

        fn upload(&mut self, photo: &HdrPhoto) -> bool {
            self.surface.as_mut().is_some_and(|surface| {
                surface
                    .set_photo(photo.width, photo.height, &photo.pixels)
                    .is_ok()
            })
        }

        pub(super) fn draw(&mut self, view: &HdrView) {
            let view = View {
                photo: view.photo,
                cutouts: view.holes(),
                strength: view.strength,
            };
            let drawn = self.surface.as_mut().map(|surface| surface.draw(&view));
            if let Some(Err(error)) = drawn {
                // The graphics card was reset or removed. The next photo starts over.
                tracing::warn!(code = error.code().0, "lost the HDR surface");
                self.surface = None;
            }
        }

        pub(super) fn hide(&mut self) {
            if let Some(surface) = &mut self.surface
                && surface.hide().is_err()
            {
                self.surface = None;
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod presenter {
    use albumen_platform_linux::hdr::{Surface, View};
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

    use super::{HdrPhoto, HdrView};

    pub(super) struct Target(Surface);

    impl Target {
        pub(super) fn new(
            window: &(impl HasWindowHandle + HasDisplayHandle),
            redraw: impl Fn() + Send + 'static,
        ) -> Option<Self> {
            Surface::new(window, window, redraw).map(Self)
        }

        pub(super) fn present(self) -> Presenter {
            Presenter(self.0)
        }
    }

    pub(super) struct Presenter(Surface);

    impl Presenter {
        pub(super) fn headroom(&mut self) -> f32 {
            self.0.headroom()
        }

        pub(super) fn set_photo(&mut self, photo: HdrPhoto) -> bool {
            self.0
                .set_photo(photo.width, photo.height, photo.pixels, photo.peak)
        }

        pub(super) fn draw(&mut self, view: &HdrView) {
            self.0.draw(&View {
                window: view.window,
                scale: view.scale,
                photo: view.photo,
                cutouts: view.holes(),
                strength: view.strength,
            });
        }

        pub(super) fn hide(&mut self) {
            self.0.hide();
        }
    }
}

#[cfg(target_os = "macos")]
mod presenter {
    use std::sync::atomic::Ordering;

    use albumen_platform_mac::hdr::{Surface, View};
    use raw_window_handle::RawWindowHandle;

    use super::{HEADROOM, HdrPhoto, HdrView};

    /// Also leaves it for the thread that reads.
    pub(super) fn headroom(window: RawWindowHandle) -> f32 {
        let headroom = Surface::headroom(window);
        HEADROOM.store(headroom.to_bits(), Ordering::Release);
        headroom
    }

    pub(super) struct Presenter(Surface);

    impl Presenter {
        pub(super) fn new(window: RawWindowHandle) -> Option<Self> {
            Surface::new(window).map(Self)
        }

        pub(super) fn set_photo(&mut self, photo: HdrPhoto) -> bool {
            self.0.set_photo(photo.width, photo.height, &photo.pixels)
        }

        pub(super) fn draw(&mut self, view: &HdrView) {
            self.0.draw(&View {
                photo: view.photo,
                cutouts: view.holes(),
                strength: view.strength,
            });
        }

        pub(super) fn hide(&mut self) {
            self.0.hide();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_that_touch_become_one_hole() {
        let hole = |rect, radius, opacity| Cutout {
            rect,
            radius,
            opacity,
        };
        let view = HdrView {
            cutouts: vec![
                hole([0., 0., 10., 10.], 4., 1.),
                hole([100., 0., 10., 10.], 4., 0.5),
                // Joins the first with the last one.
                hole([8., 0., 10., 10.], 2., 0.5),
                hole([17., 5., 10., 10.], 6., 0.2),
                // Not there.
                hole([0., 0., 500., 500.], 0., 0.),
                hole([0., 0., 0., 500.], 0., 1.),
            ],
            ..HdrView::default()
        };
        let mut holes = view.holes();
        holes.sort_by(|a, b| a.0[0].total_cmp(&b.0[0]));
        assert_eq!(
            holes,
            [
                ([0., 0., 27., 15.], 2., 1.),
                ([100., 0., 10., 10.], 4., 0.5)
            ]
        );
    }

    #[test]
    fn nothing_is_left_behind_for_a_photo_that_was_closed() {
        let shared = Shared::default();
        shared.ticket.store(1, Ordering::Release);
        assert!(shared.publish(1, |state| state.stop = true));
        shared.ticket.store(2, Ordering::Release);
        assert!(!shared.publish(1, |state| state.stop = false));
        assert!(shared.lock().stop);
    }

    #[test]
    fn a_large_photo_is_not_read_as_a_whole() {
        assert!(HdrScreen::can_be_whole((4032, 3024)));
        assert!(!HdrScreen::can_be_whole((8064, 6048)));
    }
}
