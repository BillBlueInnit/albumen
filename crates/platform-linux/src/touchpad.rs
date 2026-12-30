//! Two fingers on a touchpad, as far as the toolkit leaves them out.
//!
//! winit has no pinch on Wayland, and tells neither whether scrolling comes from fingers or a
//! wheel nor when the fingers leave. The compositor sends all of it to every `wl_pointer` of
//! the program, so a second one on the same connection hears it too. It has a queue and a
//! thread of its own, which sleeps until something arrives.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};
use wayland_client::backend::Backend;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_pointer::{self, AxisSource, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, Capability, WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_hold_v1::{self as hold, ZwpPointerGestureHoldV1},
    zwp_pointer_gesture_pinch_v1::{self as pinch, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::{self, ZwpPointerGesturesV1},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// The fingers moved apart or together: how much larger than before, and the place of the
    /// pointer in the window in logical pixels.
    Pinch {
        factor: f32,
        x: f32,
        y: f32,
    },
    PinchEnded,
    /// The fingers left the touchpad after scrolling.
    Lifted,
    /// Fingers came to rest on it.
    Rested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Wheel,
    Fingers,
}

/// What scrolled last, and when in milliseconds.
static SOURCE: AtomicU8 = AtomicU8::new(0);
static SOURCE_AT: AtomicU64 = AtomicU64::new(0);
/// A source is told again with every movement, so an old one says nothing.
const SOURCE_LASTS_MS: u64 = 250;

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    // Never 0, which stands for never.
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// What the scrolling that happens right now comes from, if the compositor tells it.
pub fn scroll_source() -> Option<Source> {
    let at = SOURCE_AT.load(Ordering::Acquire);
    if at == 0 || now_ms().saturating_sub(at) > SOURCE_LASTS_MS {
        return None;
    }
    match SOURCE.load(Ordering::Acquire) {
        1 => Some(Source::Wheel),
        2 => Some(Source::Fingers),
        _ => None,
    }
}

/// Listens until it is dropped, which has to happen before the window is closed.
#[derive(Debug)]
pub struct Listener {
    stop: Arc<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = rustix::io::write(&*self.stop, &1u64.to_ne_bytes());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Starts to listen on the connection of the window. `on_event` runs on another thread.
/// Returns `None` where there is no Wayland.
pub fn listen(
    display: &dyn HasDisplayHandle,
    on_event: impl Fn(Event) + Send + 'static,
) -> Option<Listener> {
    let RawDisplayHandle::Wayland(raw) = display.display_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: the display is live, and stays so until the listener is dropped, which joins the
    // thread that uses it. A connection built on a foreign display never closes it.
    let backend = unsafe { Backend::from_foreign_display(raw.display.as_ptr().cast()) };
    let connection = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<State>(&connection).ok()?;
    let handle = queue.handle();
    // Version 5 is the first that names the source of scrolling.
    let seat: WlSeat = globals.bind(&handle, 5..=8, ()).ok()?;
    let state = State {
        on_event: Box::new(on_event),
        seat,
        gestures: globals.bind(&handle, 1..=3, ()).ok(),
        pointer: None,
        pinch: None,
        hold: None,
        at: (0., 0.),
        scale: 1.,
        fingers: false,
        stopped: false,
    };
    let stop = Arc::new(eventfd(0, EventfdFlags::CLOEXEC).ok()?);
    let woken = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("albumen-touchpad".to_owned())
        .spawn(move || run(&connection, queue, state, &woken))
        .ok()?;
    Some(Listener {
        stop,
        thread: Some(thread),
    })
}

fn run(connection: &Connection, mut queue: EventQueue<State>, mut state: State, stop: &OwnedFd) {
    while queue.dispatch_pending(&mut state).is_ok() && connection.flush().is_ok() {
        // Something arrived in between.
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let (arrived, stopped) = {
            let display = guard.connection_fd();
            let mut waiting = [
                PollFd::new(&display, PollFlags::IN),
                PollFd::from_borrowed_fd(stop.as_fd(), PollFlags::IN),
            ];
            match poll(&mut waiting, None) {
                Ok(_) => (
                    !waiting[0].revents().is_empty(),
                    !waiting[1].revents().is_empty(),
                ),
                Err(rustix::io::Errno::INTR) => (false, false),
                Err(_) => break,
            }
        };
        // Dropping the guard lets the toolkit read by itself.
        if stopped {
            break;
        }
        if arrived
            && let Err(wayland_client::backend::WaylandError::Io(error)) = guard.read()
            && error.kind() != io::ErrorKind::WouldBlock
        {
            break;
        }
    }
    state.release();
    let _ = connection.flush();
}

struct State {
    on_event: Box<dyn Fn(Event) + Send>,
    seat: WlSeat,
    gestures: Option<ZwpPointerGesturesV1>,
    pointer: Option<WlPointer>,
    pinch: Option<ZwpPointerGesturePinchV1>,
    hold: Option<ZwpPointerGestureHoldV1>,
    /// Where the pointer is.
    at: (f64, f64),
    /// How large the pinch was when it was told last.
    scale: f64,
    fingers: bool,
    stopped: bool,
}

impl State {
    fn release(&mut self) {
        if let Some(pinch) = self.pinch.take() {
            pinch.destroy();
        }
        if let Some(hold) = self.hold.take() {
            hold.destroy();
        }
        if let Some(pointer) = self.pointer.take() {
            pointer.release();
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = event
        else {
            return;
        };
        if !has.contains(Capability::Pointer) {
            state.release();
        } else if state.pointer.is_none() && *seat == state.seat {
            let pointer = seat.get_pointer(handle, ());
            if let Some(gestures) = &state.gestures {
                state.pinch = Some(gestures.get_pinch_gesture(&pointer, handle, ()));
                if gestures.version() >= 3 {
                    state.hold = Some(gestures.get_hold_gesture(&pointer, handle, ()));
                }
            }
            state.pointer = Some(pointer);
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => state.at = (surface_x, surface_y),
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(source),
            } => {
                state.fingers = matches!(source, AxisSource::Finger | AxisSource::Continuous);
                SOURCE.store(if state.fingers { 2 } else { 1 }, Ordering::Release);
                SOURCE_AT.store(now_ms(), Ordering::Release);
            }
            wl_pointer::Event::AxisStop { .. } => state.stopped = true,
            // One movement can stop in both directions.
            wl_pointer::Event::Frame if std::mem::take(&mut state.stopped) && state.fingers => {
                (state.on_event)(Event::Lifted);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGesturePinchV1,
        event: pinch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            pinch::Event::Begin { .. } => {
                state.scale = 1.;
                (state.on_event)(Event::Rested);
            }
            pinch::Event::Update { scale, .. } if scale > 0. => {
                let factor = (scale / state.scale) as f32;
                state.scale = scale;
                (state.on_event)(Event::Pinch {
                    factor,
                    x: state.at.0 as f32,
                    y: state.at.1 as f32,
                });
            }
            pinch::Event::End { .. } => (state.on_event)(Event::PinchEnded),
            _ => {}
        }
    }
}

impl Dispatch<ZwpPointerGestureHoldV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGestureHoldV1,
        event: hold::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, hold::Event::Begin { .. }) {
            (state.on_event)(Event::Rested);
        }
    }
}

impl Dispatch<ZwpPointerGesturesV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpPointerGesturesV1,
        _: zwp_pointer_gestures_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::ptr::NonNull;
    use std::sync::mpsc;
    use std::time::Duration;

    use raw_window_handle::{DisplayHandle, HandleError, WaylandDisplayHandle};
    use wayland_protocols::wp::pointer_gestures::zv1::server::{
        zwp_pointer_gesture_hold_v1 as server_hold, zwp_pointer_gesture_pinch_v1 as server_pinch,
        zwp_pointer_gesture_swipe_v1 as server_swipe, zwp_pointer_gestures_v1 as server_gestures,
    };
    use wayland_server::protocol::{
        wl_compositor, wl_pointer as server_pointer, wl_seat as server_seat, wl_surface,
    };
    use wayland_server::{
        Client, DataInit, Display, DisplayHandle as ServerHandle, GlobalDispatch, New, Resource,
    };

    use super::*;

    /// A compositor with one seat, and a hand on its touchpad.
    #[derive(Default)]
    struct Compositor {
        pointer: Option<server_pointer::WlPointer>,
        pinch: Option<server_pinch::ZwpPointerGesturePinchV1>,
        hold: Option<server_hold::ZwpPointerGestureHoldV1>,
        surface: Option<wl_surface::WlSurface>,
        released: bool,
    }

    impl GlobalDispatch<server_seat::WlSeat, ()> for Compositor {
        fn bind(
            _: &mut Self,
            _: &ServerHandle,
            _: &Client,
            seat: New<server_seat::WlSeat>,
            _: &(),
            init: &mut DataInit<'_, Self>,
        ) {
            let seat = init.init(seat, ());
            seat.capabilities(server_seat::Capability::Pointer);
        }
    }
    impl GlobalDispatch<server_gestures::ZwpPointerGesturesV1, ()> for Compositor {
        fn bind(
            _: &mut Self,
            _: &ServerHandle,
            _: &Client,
            gestures: New<server_gestures::ZwpPointerGesturesV1>,
            _: &(),
            init: &mut DataInit<'_, Self>,
        ) {
            init.init(gestures, ());
        }
    }
    impl GlobalDispatch<wl_compositor::WlCompositor, ()> for Compositor {
        fn bind(
            _: &mut Self,
            _: &ServerHandle,
            _: &Client,
            compositor: New<wl_compositor::WlCompositor>,
            _: &(),
            init: &mut DataInit<'_, Self>,
        ) {
            init.init(compositor, ());
        }
    }

    macro_rules! requests {
        ($interface:ty, |$state:ident, $request:ident, $init:ident| $body:expr) => {
            impl wayland_server::Dispatch<$interface, ()> for Compositor {
                fn request(
                    $state: &mut Self,
                    _: &Client,
                    _: &$interface,
                    $request: <$interface as Resource>::Request,
                    _: &(),
                    _: &ServerHandle,
                    $init: &mut DataInit<'_, Self>,
                ) {
                    $body
                }
            }
        };
    }
    requests!(server_seat::WlSeat, |state, request, init| {
        if let server_seat::Request::GetPointer { id } = request {
            state.pointer = Some(init.init(id, ()));
        }
    });
    requests!(
        server_gestures::ZwpPointerGesturesV1,
        |state, request, init| {
            match request {
                server_gestures::Request::GetPinchGesture { id, .. } => {
                    state.pinch = Some(init.init(id, ()));
                }
                server_gestures::Request::GetHoldGesture { id, .. } => {
                    state.hold = Some(init.init(id, ()));
                }
                _ => {}
            }
        }
    );
    requests!(wl_compositor::WlCompositor, |state, request, init| {
        if let wl_compositor::Request::CreateSurface { id } = request {
            state.surface = Some(init.init(id, ()));
        }
    });
    requests!(server_pointer::WlPointer, |state, request, _init| {
        state.released |= matches!(request, server_pointer::Request::Release);
    });
    requests!(
        server_pinch::ZwpPointerGesturePinchV1,
        |_state, _request, _init| {}
    );
    requests!(
        server_hold::ZwpPointerGestureHoldV1,
        |_state, _request, _init| {}
    );
    requests!(
        server_swipe::ZwpPointerGestureSwipeV1,
        |_state, _request, _init| {}
    );
    requests!(wl_surface::WlSurface, |_state, _request, _init| {});

    struct Toolkit;
    impl Dispatch<WlRegistry, GlobalListContents> for Toolkit {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    wayland_client::delegate_noop!(Toolkit: wayland_client::protocol::wl_compositor::WlCompositor);
    wayland_client::delegate_noop!(Toolkit: ignore wayland_client::protocol::wl_surface::WlSurface);

    struct OwnDisplay<'a>(&'a Connection);
    impl HasDisplayHandle for OwnDisplay<'_> {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            let display = NonNull::new(self.0.backend().display_ptr().cast()).expect("display");
            let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
            // SAFETY: the connection is borrowed for the lifetime of the handle.
            Ok(unsafe { DisplayHandle::borrow_raw(raw) })
        }
    }

    type Play = Box<dyn FnOnce(&Compositor) + Send>;

    /// Runs the compositor on a thread and does there what is sent.
    fn serve(stream: UnixStream) -> (mpsc::Sender<Play>, mpsc::Receiver<bool>) {
        let (play, plays) = mpsc::channel::<Play>();
        let (tell, released) = mpsc::channel();
        thread::spawn(move || {
            let mut display = Display::<Compositor>::new().expect("display");
            let mut handle = display.handle();
            handle.create_global::<Compositor, server_seat::WlSeat, ()>(8, ());
            handle.create_global::<Compositor, server_gestures::ZwpPointerGesturesV1, ()>(3, ());
            handle.create_global::<Compositor, wl_compositor::WlCompositor, ()>(4, ());
            handle.insert_client(stream, Arc::new(())).expect("client");
            let mut state = Compositor::default();
            loop {
                display.dispatch_clients(&mut state).expect("dispatch");
                if state.pinch.is_some()
                    && let Ok(play) = plays.try_recv()
                {
                    play(&state);
                }
                if std::mem::take(&mut state.released) {
                    let _ = tell.send(true);
                }
                display.flush_clients().expect("flush");
                thread::sleep(Duration::from_millis(1));
            }
        });
        (play, released)
    }

    #[test]
    #[ignore = "needs libwayland-client"]
    fn gestures_and_the_source_of_scrolling_arrive_next_to_the_toolkit() {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (play, released) = serve(server);
        let connection = Connection::from_socket(client).expect("connect");
        let (globals, mut queue) = registry_queue_init::<Toolkit>(&connection).expect("globals");
        let compositor: wayland_client::protocol::wl_compositor::WlCompositor = globals
            .bind(&queue.handle(), 1..=4, ())
            .expect("compositor");
        let _surface = compositor.create_surface(&queue.handle(), ());
        queue.roundtrip(&mut Toolkit).expect("roundtrip");

        let (tx, events) = mpsc::channel();
        let listener = listen(&OwnDisplay(&connection), move |event| {
            let _ = tx.send(event);
        })
        .expect("listener");
        let next = || events.recv_timeout(Duration::from_secs(5)).expect("event");

        play.send(Box::new(|c| {
            let (pointer, pinch) = (c.pointer.as_ref().unwrap(), c.pinch.as_ref().unwrap());
            let surface = c.surface.as_ref().unwrap();
            pointer.enter(1, surface, 10., 20.);
            pointer.motion(5, 300.5, 200.25);
            pointer.frame();
            pinch.begin(2, 10, surface, 2);
            pinch.update(11, 0., 0., 1.5, 0.);
            pinch.update(12, 0., 0., 3., 0.);
            pinch.end(3, 13, 0);
        }))
        .unwrap();
        assert_eq!(next(), Event::Rested);
        let (x, y) = (300.5, 200.25);
        assert_eq!(next(), Event::Pinch { factor: 1.5, x, y });
        assert_eq!(next(), Event::Pinch { factor: 2., x, y });
        assert_eq!(next(), Event::PinchEnded);

        play.send(Box::new(|c| {
            let pointer = c.pointer.as_ref().unwrap();
            pointer.axis_source(server_pointer::AxisSource::Finger);
            pointer.axis(20, server_pointer::Axis::VerticalScroll, 12.);
            pointer.frame();
            pointer.axis_source(server_pointer::AxisSource::Finger);
            pointer.axis_stop(30, server_pointer::Axis::VerticalScroll);
            pointer.axis_stop(30, server_pointer::Axis::HorizontalScroll);
            pointer.frame();
            c.hold
                .as_ref()
                .unwrap()
                .begin(4, 40, c.surface.as_ref().unwrap(), 2);
        }))
        .unwrap();
        assert_eq!(next(), Event::Lifted, "once for both directions");
        assert_eq!(scroll_source(), Some(Source::Fingers));
        assert_eq!(next(), Event::Rested);

        play.send(Box::new(|c| {
            let (pointer, pinch) = (c.pointer.as_ref().unwrap(), c.pinch.as_ref().unwrap());
            pointer.axis_source(server_pointer::AxisSource::Wheel);
            pointer.axis(50, server_pointer::Axis::VerticalScroll, 15.);
            pointer.frame();
            pinch.end(5, 60, 1);
        }))
        .unwrap();
        assert_eq!(next(), Event::PinchEnded);
        assert_eq!(scroll_source(), Some(Source::Wheel));

        // It ends at once although nothing arrives, and gives back its pointer.
        let started = Instant::now();
        drop(listener);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(released.recv_timeout(Duration::from_secs(5)).unwrap());
        queue
            .roundtrip(&mut Toolkit)
            .expect("the toolkit goes on with its connection");
        thread::sleep(Duration::from_millis(SOURCE_LASTS_MS + 50));
        assert_eq!(scroll_source(), None, "an old source says nothing");
    }
}
