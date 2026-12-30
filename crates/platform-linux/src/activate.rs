//! Brings a window to the front on Wayland (`xdg-activation-v1`).
//!
//! Compositors ignore programs that raise themselves. They accept a token from the
//! program the user just clicked in, which a second launch forwards to this process.

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use thiserror::Error;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::{self, XdgActivationV1};

#[derive(Debug, Error)]
pub enum ActivateError {
    /// X11 windows and closed windows have no Wayland surface.
    #[error("the window has no Wayland surface")]
    NotWayland,
    #[error("the compositor cannot activate windows: {0}")]
    Unsupported(String),
}

fn unsupported(error: impl std::fmt::Display) -> ActivateError {
    ActivateError::Unsupported(error.to_string())
}

/// Asks the compositor to focus `window`, which must belong to `display`.
pub fn activate(
    window: &dyn HasWindowHandle,
    display: &dyn HasDisplayHandle,
    token: &str,
) -> Result<(), ActivateError> {
    let window = window
        .window_handle()
        .map_err(|_| ActivateError::NotWayland)?;
    let display = display
        .display_handle()
        .map_err(|_| ActivateError::NotWayland)?;
    let (RawWindowHandle::Wayland(surface), RawDisplayHandle::Wayland(raw_display)) =
        (window.as_raw(), display.as_raw())
    else {
        return Err(ActivateError::NotWayland);
    };
    // SAFETY: `display` borrows a live `wl_display` until this function returns, and
    // the connection built on it is dropped before that. It never closes the display.
    let backend = unsafe { Backend::from_foreign_display(raw_display.display.as_ptr().cast()) };
    let connection = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<State>(&connection).map_err(unsupported)?;
    let activation: XdgActivationV1 = globals
        .bind(&queue.handle(), 1..=1, ())
        .map_err(unsupported)?;
    // SAFETY: `window` borrows a live `wl_surface` until this function returns, and the
    // interface matches. `from_ptr` verifies the interface as well.
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }
        .map_err(unsupported)?;
    let surface = WlSurface::from_id(&connection, id).map_err(unsupported)?;
    activation.activate(token.to_owned(), &surface);
    activation.destroy();
    connection.flush().map_err(unsupported)
}

/// Neither interface sends an event that matters here.
struct State;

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

impl Dispatch<XdgActivationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: xdg_activation_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::ptr::NonNull;
    use std::sync::{Arc, mpsc};

    use raw_window_handle::{
        DisplayHandle, HandleError, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
    };
    use wayland_client::protocol::wl_compositor::{self, WlCompositor};
    use wayland_client::protocol::wl_surface;
    use wayland_protocols::xdg::activation::v1::server::xdg_activation_v1 as server_activation;
    use wayland_server::protocol::{
        wl_compositor as server_compositor, wl_surface as server_surface,
    };
    use wayland_server::{Client, DataInit, Display, GlobalDispatch, New, Resource};

    use super::*;

    /// A compositor that knows just enough to receive an activation request.
    struct Compositor {
        activated: mpsc::Sender<(String, u32)>,
    }

    macro_rules! global {
        ($interface:ty) => {
            impl GlobalDispatch<$interface, ()> for Compositor {
                fn bind(
                    _: &mut Self,
                    _: &wayland_server::DisplayHandle,
                    _: &Client,
                    resource: New<$interface>,
                    _: &(),
                    init: &mut DataInit<'_, Self>,
                ) {
                    init.init(resource, ());
                }
            }
        };
    }
    global!(server_compositor::WlCompositor);
    global!(server_activation::XdgActivationV1);

    impl wayland_server::Dispatch<server_compositor::WlCompositor, ()> for Compositor {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &server_compositor::WlCompositor,
            request: server_compositor::Request,
            _: &(),
            _: &wayland_server::DisplayHandle,
            init: &mut DataInit<'_, Self>,
        ) {
            if let server_compositor::Request::CreateSurface { id } = request {
                init.init(id, ());
            }
        }
    }

    impl wayland_server::Dispatch<server_surface::WlSurface, ()> for Compositor {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &server_surface::WlSurface,
            _: server_surface::Request,
            _: &(),
            _: &wayland_server::DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl wayland_server::Dispatch<server_activation::XdgActivationV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _: &Client,
            _: &server_activation::XdgActivationV1,
            request: server_activation::Request,
            _: &(),
            _: &wayland_server::DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
            if let server_activation::Request::Activate { token, surface } = request {
                let _ = state.activated.send((token, surface.id().protocol_id()));
            }
        }
    }

    /// Stands in for the toolkit that owns the connection and the window.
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

    impl Dispatch<WlCompositor, ()> for Toolkit {
        fn event(
            _: &mut Self,
            _: &WlCompositor,
            _: wl_compositor::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<WlSurface, ()> for Toolkit {
        fn event(
            _: &mut Self,
            _: &WlSurface,
            _: wl_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    struct Window<'a>(&'a Connection, &'a WlSurface);

    impl HasWindowHandle for Window<'_> {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let surface = NonNull::new(self.1.id().as_ptr().cast()).expect("surface");
            let raw = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface));
            // SAFETY: the surface is borrowed for the lifetime of the handle.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    impl HasDisplayHandle for Window<'_> {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            let display = NonNull::new(self.0.backend().display_ptr().cast()).expect("display");
            let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
            // SAFETY: the connection is borrowed for the lifetime of the handle.
            Ok(unsafe { DisplayHandle::borrow_raw(raw) })
        }
    }

    fn serve(stream: UnixStream, activated: mpsc::Sender<(String, u32)>, with_activation: bool) {
        std::thread::spawn(move || {
            let mut display = Display::<Compositor>::new().expect("display");
            let mut handle = display.handle();
            handle.create_global::<Compositor, server_compositor::WlCompositor, ()>(4, ());
            if with_activation {
                handle.create_global::<Compositor, server_activation::XdgActivationV1, ()>(1, ());
            }
            handle.insert_client(stream, Arc::new(())).expect("client");
            let mut state = Compositor { activated };
            loop {
                display.dispatch_clients(&mut state).expect("dispatch");
                display.flush_clients().expect("flush");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
    }

    #[test]
    #[ignore = "needs libwayland-client"]
    fn token_and_surface_reach_the_compositor() {
        for with_activation in [true, false] {
            let (client, server) = UnixStream::pair().expect("socket pair");
            let (tx, activated) = mpsc::channel();
            serve(server, tx, with_activation);
            let connection = Connection::from_socket(client).expect("connect");
            let (globals, queue) = registry_queue_init::<Toolkit>(&connection).expect("globals");
            let compositor: WlCompositor = globals
                .bind(&queue.handle(), 1..=4, ())
                .expect("compositor");
            let surface = compositor.create_surface(&queue.handle(), ());
            let window = Window(&connection, &surface);
            let result = activate(&window, &window, "token-1");
            if with_activation {
                result.expect("activate");
                let (token, id) = activated
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("request");
                assert_eq!(
                    (token.as_str(), id),
                    ("token-1", surface.id().protocol_id())
                );
            } else {
                assert!(matches!(result, Err(ActivateError::Unsupported(_))));
            }
            // The toolkit's own connection keeps working afterwards.
            connection.roundtrip().expect("connection survives");
        }
    }
}
