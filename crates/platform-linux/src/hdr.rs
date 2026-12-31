//! Shows a photo brighter than the white of the interface (`color-management-v1`).
//!
//! The toolkit draws with 8 bits, so the photo gets a surface of its own above the window. It is
//! filled with half floats in linear light, and the compositor is told how bright they are.
//! Where the controls are, it is transparent, and it never takes any input. Compositors without
//! the protocol, X11 and screens without HDR keep showing SDR.

use std::collections::BTreeSet;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::thread;
use std::time::Duration;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::alpha_modifier::v1::client::{
    wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1, wp_alpha_modifier_v1::WpAlphaModifierV1,
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{
        self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1,
    },
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

/// Diffuse white in cd/m² (ITU-R BT.2408), which the compositor maps to the white of everything
/// that is not HDR.
const WHITE: f32 = 203.;
/// 1 in linear light means this many times white. Nothing is brighter, so no value exceeds the
/// range that every compositor has to support.
const RANGE: f32 = 50.;
/// 1 in Windows-scRGB is 80 cd/m².
const SCRGB_WHITE: f32 = 80.;
/// A control that has almost faded does not count.
const FADED: f32 = 0.02;

/// Where the photo is in the window, in pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    pub window: [f32; 2],
    /// Pixels for each unit that the compositor counts in.
    pub scale: f32,
    /// Left, top, width and height. It can reach beyond the window.
    pub photo: [f32; 4],
    /// Controls above the photo: left, top, width and height, the radius of the corners, and how
    /// much of the control there is while it fades.
    pub cutouts: Vec<([f32; 4], f32, f32)>,
    /// How much of the light there is while it comes and goes.
    pub strength: f32,
}

/// How the values in the buffers are meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    /// Linear light with the primaries of BT.2020.
    Linear,
    /// Linear light with those of BT.709, which can be negative.
    WindowsScrgb,
}

#[derive(Debug, Default)]
struct State {
    has_half_floats: bool,
    features: BTreeSet<u32>,
    transfers: BTreeSet<u32>,
    primaries: BTreeSet<u32>,
    /// Whether the description that was asked for last can be used.
    is_ready: Option<bool>,
    has_information: bool,
    reference: Option<u32>,
    peak: Option<u32>,
}

impl State {
    fn encoding(&self) -> Option<Encoding> {
        let can = |feature: Feature| self.features.contains(&feature.into());
        let is_described = can(Feature::Parametric)
            && can(Feature::SetLuminances)
            && self.transfers.contains(&TransferFunction::ExtLinear.into())
            && self.primaries.contains(&Primaries::Bt2020.into());
        if is_described {
            Some(Encoding::Linear)
        } else {
            can(Feature::WindowsScrgb).then_some(Encoding::WindowsScrgb)
        }
    }
}

struct Photo {
    width: usize,
    height: usize,
    pixels: Vec<u16>,
}

/// What the surface shows, apart from its strength.
type Shown = ([i32; 4], [f32; 4], Vec<([f32; 4], f32)>);

pub struct Surface {
    queue: EventQueue<State>,
    state: State,
    encoding: Encoding,
    shm: WlShm,
    manager: WpColorManagerV1,
    feedback: WpColorManagementSurfaceFeedbackV1,
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
    color: WpColorManagementSurfaceV1,
    alpha: Option<WpAlphaModifierSurfaceV1>,
    connection: Connection,
    photo: Option<Photo>,
    shown: Option<Shown>,
    position: [i32; 2],
    /// Applies the position, which belongs to the window.
    redraw: Box<dyn Fn() + Send>,
}

impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Surface")
            .field("encoding", &self.encoding)
            .finish_non_exhaustive()
    }
}

impl Surface {
    /// Lays an empty surface over the window. `redraw` has to make the toolkit draw the window
    /// once more. Returns `None` if the compositor cannot show HDR. It must be dropped before the
    /// window is closed.
    pub fn new(
        window: &dyn HasWindowHandle,
        display: &dyn HasDisplayHandle,
        redraw: impl Fn() + Send + 'static,
    ) -> Option<Self> {
        let window = window.window_handle().ok()?;
        let display = display.display_handle().ok()?;
        let (RawWindowHandle::Wayland(parent), RawDisplayHandle::Wayland(raw)) =
            (window.as_raw(), display.as_raw())
        else {
            return None;
        };
        // SAFETY: the display outlives this surface. A connection built on a foreign display
        // never closes it.
        let backend = unsafe { Backend::from_foreign_display(raw.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
        let handle = queue.handle();
        let manager: WpColorManagerV1 = globals.bind(&handle, 1..=1, ()).ok()?;
        let compositor: WlCompositor = globals.bind(&handle, 4..=6, ()).ok()?;
        let subcompositor: WlSubcompositor = globals.bind(&handle, 1..=1, ()).ok()?;
        let viewporter: WpViewporter = globals.bind(&handle, 1..=1, ()).ok()?;
        let shm: WlShm = globals.bind(&handle, 1..=1, ()).ok()?;
        let mut state = State::default();
        // Everything that can be done is told right away.
        queue.roundtrip(&mut state).ok()?;
        let encoding = state.encoding().filter(|_| state.has_half_floats);
        let Some(encoding) = encoding else {
            manager.destroy();
            viewporter.destroy();
            subcompositor.destroy();
            let _ = connection.flush();
            return None;
        };
        // SAFETY: `window` borrows a live `wl_surface` until this function returns, and the
        // interface matches. `from_ptr` verifies the interface as well.
        let parent =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), parent.surface.as_ptr().cast()) }
                .ok()?;
        let parent = WlSurface::from_id(&connection, parent).ok()?;

        let surface = compositor.create_surface(&handle, ());
        let nothing = compositor.create_region(&handle, ());
        surface.set_input_region(Some(&nothing));
        nothing.destroy();
        let subsurface = subcompositor.get_subsurface(&surface, &parent, &handle, ());
        // It changes when the photo does, and not when the window is drawn.
        subsurface.set_desync();
        let viewport = viewporter.get_viewport(&surface, &handle, ());
        let color = manager.get_surface(&surface, &handle, ());
        let feedback = manager.get_surface_feedback(&parent, &handle, ());
        let modifier: Option<WpAlphaModifierV1> = globals.bind(&handle, 1..=1, ()).ok();
        let alpha = modifier.map(|modifier| {
            let alpha = modifier.get_surface(&surface, &handle, ());
            modifier.destroy();
            alpha
        });
        viewporter.destroy();
        subcompositor.destroy();
        connection.flush().ok()?;
        Some(Self {
            queue,
            state,
            encoding,
            shm,
            manager,
            feedback,
            surface,
            subsurface,
            viewport,
            color,
            alpha,
            connection,
            photo: None,
            shown: None,
            position: [0, 0],
            redraw: Box::new(redraw),
        })
    }

    /// How many times brighter than the white of the interface the screen of this window gets.
    /// 1 without HDR.
    pub fn headroom(&mut self) -> f32 {
        self.ask_for_headroom().unwrap_or(1.)
    }

    fn ask_for_headroom(&mut self) -> Option<f32> {
        let handle = self.queue.handle();
        let description = self.feedback.get_preferred(&handle, ());
        let is_ready = self.wait_until_ready();
        if !is_ready {
            description.destroy();
            return None;
        }
        self.state.has_information = false;
        (self.state.reference, self.state.peak) = (None, None);
        description.get_information(&handle, ());
        for _ in 0..4 {
            self.queue.roundtrip(&mut self.state).ok()?;
            if self.state.has_information {
                break;
            }
        }
        description.destroy();
        let (reference, peak) = (self.state.reference?, self.state.peak?);
        (reference > 0).then(|| (peak as f32 / reference as f32).max(1.))
    }

    fn wait_until_ready(&mut self) -> bool {
        self.state.is_ready = None;
        for _ in 0..4 {
            if self.queue.roundtrip(&mut self.state).is_err() {
                return false;
            }
            if let Some(is_ready) = self.state.is_ready {
                return is_ready;
            }
        }
        false
    }

    /// Takes linear RGBA in half floats with the primaries of BT.709, in which 1 is the white of
    /// the interface. `peak` is the brightest of them. Returns `false` if the compositor refuses.
    pub fn set_photo(&mut self, width: u32, height: u32, pixels: Vec<u16>, peak: f32) -> bool {
        self.shown = None;
        self.photo = None;
        let (width, height) = (width as usize, height as usize);
        if width == 0 || height == 0 || pixels.len() != width * height * 4 {
            return false;
        }
        let handle = self.queue.handle();
        let description = match self.encoding {
            Encoding::Linear => {
                let creator = self.manager.create_parametric_creator(&handle, ());
                creator.set_tf_named(TransferFunction::ExtLinear);
                creator.set_primaries_named(Primaries::Bt2020);
                creator.set_luminances(0, (WHITE * RANGE) as u32, WHITE as u32);
                creator.set_max_cll((peak.clamp(1., RANGE) * WHITE) as u32);
                creator.create(&handle, ())
            }
            Encoding::WindowsScrgb => self.manager.create_windows_scrgb(&handle, ()),
        };
        let is_ready = self.wait_until_ready();
        if is_ready {
            // It becomes part of the next picture.
            self.color
                .set_image_description(&description, RenderIntent::Perceptual);
            self.photo = Some(Photo {
                width,
                height,
                pixels,
            });
        }
        description.destroy();
        is_ready
    }

    /// Shows the photo in its place. Everything beside it lets the window through.
    pub fn draw(&mut self, view: &View) {
        let Some(photo) = &self.photo else {
            return;
        };
        let scale = if view.scale > 0. { view.scale } else { 1. };
        let Some(place) = visible(view.photo, view.window, scale) else {
            return self.hide();
        };
        let strength = view.strength.clamp(0., 1.);
        if self.alpha.is_none() && strength < 0.5 {
            // There is only all or nothing.
            return self.take_off();
        }
        let controls = view.cutouts.iter().filter(|(_, _, shown)| *shown > FADED);
        let controls: Vec<_> = controls.map(|&(rect, radius, _)| (rect, radius)).collect();
        let next: Shown = (place, view.photo, controls);
        if self.shown.as_ref() != Some(&next) {
            let [x, y, width, height] = place;
            let size = [width, height].map(|side| (side as f32 * scale).round().max(1.) as usize);
            let picture = compose(photo, size, scale, &next, self.encoding);
            let Some(buffer) = self.buffer(size, &picture) else {
                return;
            };
            if self.position != [x, y] {
                self.position = [x, y];
                self.subsurface.set_position(x, y);
                let _ = self.connection.flush();
                (self.redraw)();
                // The window takes it along with its next picture, about which nobody tells.
                thread::sleep(Duration::from_millis(32));
            }
            self.viewport.set_destination(width, height);
            self.surface.attach(Some(&buffer), 0, 0);
            self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            self.shown = Some(next);
        }
        if let Some(alpha) = &self.alpha {
            alpha.set_multiplier((f64::from(strength) * f64::from(u32::MAX)) as u32);
        }
        self.surface.commit();
        // Also hears which buffers can go.
        let _ = self.queue.dispatch_pending(&mut self.state);
        let _ = self.connection.flush();
    }

    fn buffer(&self, [width, height]: [usize; 2], picture: &[u16]) -> Option<WlBuffer> {
        let bytes: Vec<u8> = picture.iter().flat_map(|half| half.to_le_bytes()).collect();
        let memory = memfd_create("albumen-hdr", MemfdFlags::CLOEXEC).ok()?;
        ftruncate(&memory, bytes.len() as u64).ok()?;
        let memory = File::from(memory);
        memory.write_all_at(&bytes, 0).ok()?;
        let handle = self.queue.handle();
        let size = i32::try_from(bytes.len()).ok()?;
        let pool = self.shm.create_pool(memory.as_fd(), size, &handle, ());
        let buffer = pool.create_buffer(
            0,
            i32::try_from(width).ok()?,
            i32::try_from(height).ok()?,
            i32::try_from(width * 8).ok()?,
            wl_shm::Format::Abgr16161616f,
            &handle,
            (),
        );
        pool.destroy();
        Some(buffer)
    }

    fn take_off(&mut self) {
        if self.shown.take().is_some() {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
        }
        let _ = self.queue.dispatch_pending(&mut self.state);
        let _ = self.connection.flush();
    }

    /// Takes the photo off the window and gives its memory back.
    pub fn hide(&mut self) {
        self.take_off();
        self.photo = None;
        // The buffers that were shown last are free now.
        let _ = self.queue.roundtrip(&mut self.state);
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.feedback.destroy();
        self.color.destroy();
        if let Some(alpha) = &self.alpha {
            alpha.destroy();
        }
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
        self.manager.destroy();
        let _ = self.connection.flush();
    }
}

/// The part of the window that the photo touches, in the units of the compositor: left, top,
/// width and height.
fn visible([x, y, w, h]: [f32; 4], [width, height]: [f32; 2], scale: f32) -> Option<[i32; 4]> {
    let left = (x / scale).floor().max(0.) as i32;
    let top = (y / scale).floor().max(0.) as i32;
    let right = ((x + w) / scale).ceil().min((width / scale).floor()) as i32;
    let bottom = ((y + h) / scale).ceil().min((height / scale).floor()) as i32;
    (left < right && top < bottom).then_some([left, top, right - left, bottom - top])
}

fn half_to_f32(half: u16) -> f32 {
    let sign = if half & 0x8000 == 0 { 1. } else { -1. };
    let (exponent, fraction) = (i32::from(half >> 10 & 31), f32::from(half & 0x3ff));
    sign * match exponent {
        0 => fraction * 2f32.powi(-24),
        // Infinities and NaN have no meaning in the protocol.
        31 => 65_504.,
        _ => (1. + fraction / 1024.) * 2f32.powi(exponent - 15),
    }
}

fn f32_to_half(value: f32) -> u16 {
    let sign = u16::from(value.is_sign_negative()) << 15;
    let value = value.abs();
    if value.is_nan() || value < 2f32.powi(-25) {
        return sign;
    }
    if value >= 65_504. {
        return sign | 0x7bff;
    }
    let exponent = ((value.to_bits() >> 23) as i32 - 127).max(-14);
    // A fraction that is rounded up to the next power of two carries into the exponent.
    let units = (value * 2f32.powi(10 - exponent)).round() as u16;
    sign | (((exponent + 14) as u16) << 10).wrapping_add(units)
}

/// Which pixels of the photo a pixel of the window takes in, and how much of each.
fn weights(photo: usize, from: f32, step: f32, count: usize) -> Vec<(usize, Vec<f32>)> {
    // Between two pixels when the photo is enlarged, and over all of them when it is reduced.
    let reach = step.max(1.);
    let last = photo as f32 - 1.;
    let taken = (0..count).map(|i| {
        let center = from + (i as f32 + 0.5) * step - 0.5;
        let first = (center - reach).ceil().clamp(0., last) as usize;
        let end = (center + reach).floor().clamp(0., last) as usize;
        let mut shares: Vec<f32> = (first..=end)
            .map(|at| (1. - (at as f32 - center).abs() / reach).max(0.))
            .collect();
        let sum: f32 = shares.iter().sum();
        if sum > 0. {
            shares.iter_mut().for_each(|share| *share /= sum);
        } else {
            shares.fill(0.);
            shares[0] = 1.;
        }
        (first, shares)
    });
    taken.collect()
}

/// How much of a pixel a rectangle with round corners covers.
fn coverage([x, y, w, h]: [f32; 4], radius: f32, px: f32, py: f32) -> f32 {
    let (half_w, half_h) = (w / 2., h / 2.);
    let radius = radius.min(half_w).min(half_h).max(0.);
    let dx = (px - x - half_w).abs() - (half_w - radius);
    let dy = (py - y - half_h).abs() - (half_h - radius);
    let outside = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - radius;
    (0.5 - outside).clamp(0., 1.)
}

/// Fills a buffer with the visible part of the photo, premultiplied.
fn compose(
    photo: &Photo,
    [width, height]: [usize; 2],
    scale: f32,
    (place, rect, controls): &Shown,
    encoding: Encoding,
) -> Vec<u16> {
    // Pixels of the window for each one of the buffer. Almost always exactly one.
    let step = [
        place[2] as f32 * scale / width as f32,
        place[3] as f32 * scale / height as f32,
    ];
    let start = [place[0] as f32 * scale, place[1] as f32 * scale];
    let per_pixel = [
        photo.width as f32 / rect[2].max(1.),
        photo.height as f32 / rect[3].max(1.),
    ];
    let from = [
        (start[0] - rect[0]) * per_pixel[0],
        (start[1] - rect[1]) * per_pixel[1],
    ];
    let columns = weights(photo.width, from[0], step[0] * per_pixel[0], width);
    let rows = weights(photo.height, from[1], step[1] * per_pixel[1], height);
    let light: Vec<f32> = (0..=u16::MAX).map(half_to_f32).collect();
    let encode = |[r, g, b]: [f32; 3]| match encoding {
        // BT.709 to BT.2020 (ITU-R BT.2087).
        Encoding::Linear => [
            0.627_403_9 * r + 0.329_283_04 * g + 0.043_313_07 * b,
            0.069_097_29 * r + 0.919_540_4 * g + 0.011_362_32 * b,
            0.016_391_44 * r + 0.088_013_31 * g + 0.895_595_25 * b,
        ]
        .map(|v| (v / RANGE).clamp(0., 1.)),
        Encoding::WindowsScrgb => [r, g, b].map(|v| v * (WHITE / SCRGB_WHITE)),
    };

    // Every row of the photo is brought to the width of the buffer once, while it is needed.
    let mut kept: Vec<(usize, Vec<[f32; 3]>)> = Vec::new();
    let narrow = |y: usize| {
        let row = &photo.pixels[y * photo.width * 4..(y + 1) * photo.width * 4];
        let pixel = |(first, shares): &(usize, Vec<f32>)| {
            let mut sum = [0.; 3];
            for (at, share) in (*first..).zip(shares) {
                for (channel, sum) in sum.iter_mut().enumerate() {
                    *sum += light[usize::from(row[at * 4 + channel])] * share;
                }
            }
            sum
        };
        columns.iter().map(pixel).collect::<Vec<_>>()
    };
    let mut out = Vec::with_capacity(width * height * 4);
    for (y, (first, shares)) in rows.iter().enumerate() {
        kept.retain(|(row, _)| row >= first);
        for row in *first..*first + shares.len() {
            if !kept.iter().any(|(there, _)| *there == row) {
                kept.push((row, narrow(row)));
            }
        }
        let py = start[1] + (y as f32 + 0.5) * step[1];
        for x in 0..width {
            let px = start[0] + (x as f32 + 0.5) * step[0];
            let mut sum = [0.; 3];
            for (row, pixels) in &kept {
                let share = shares.get(row - first).copied().unwrap_or_default();
                for (sum, value) in sum.iter_mut().zip(pixels[x]) {
                    *sum += value * share;
                }
            }
            let hidden = controls
                .iter()
                .map(|&(rect, radius)| coverage(rect, radius, px, py));
            let alpha = coverage(*rect, 0., px, py) * (1. - hidden.fold(0., f32::max));
            let [r, g, b] = encode(sum).map(|v| f32_to_half(v * alpha));
            out.extend([r, g, b, f32_to_half(alpha)]);
        }
    }
    out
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

impl Dispatch<WlShm, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlShm,
        event: wl_shm::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event {
            state.has_half_floats |= format == WEnum::Value(wl_shm::Format::Abgr16161616f);
        }
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Each one is shown once.
        if matches!(event, wl_buffer::Event::Release) {
            buffer.destroy();
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_color_manager_v1::Event::SupportedFeature { feature } => {
                state.features.insert(feature.into());
            }
            wp_color_manager_v1::Event::SupportedTfNamed { tf } => {
                state.transfers.insert(tf.into());
            }
            wp_color_manager_v1::Event::SupportedPrimariesNamed { primaries } => {
                state.primaries.insert(primaries.into());
            }
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { .. } => state.is_ready = Some(true),
            wp_image_description_v1::Event::Failed { .. } => state.is_ready = Some(false),
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_info_v1::Event::Luminances { reference_lum, .. } => {
                state.reference = Some(reference_lum);
            }
            wp_image_description_info_v1::Event::TargetLuminance { max_lum, .. } => {
                state.peak = Some(max_lum);
            }
            wp_image_description_info_v1::Event::Done => state.has_information = true,
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpColorManagementSurfaceFeedbackV1,
        _: wp_color_management_surface_feedback_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // It is asked for again with every photo.
    }
}

delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WpAlphaModifierV1);
delegate_noop!(State: WpAlphaModifierSurfaceV1);
delegate_noop!(State: WpColorManagementSurfaceV1);
delegate_noop!(State: WpImageDescriptionCreatorParamsV1);

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::ptr::NonNull;
    use std::sync::{Arc, mpsc};

    use raw_window_handle::{
        DisplayHandle, HandleError, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
    };
    use wayland_protocols::wp::color_management::v1::server as color;
    use wayland_protocols::wp::viewporter::server::{wp_viewport, wp_viewporter};
    use wayland_server::protocol::{
        wl_buffer, wl_compositor, wl_region, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface,
        wl_surface,
    };
    use wayland_server::{
        Client, DataInit, Display, DisplayHandle as ServerHandle, GlobalDispatch, New, Resource,
    };

    use super::*;

    fn photo(width: usize, height: usize, pixel: impl Fn(usize, usize) -> [f32; 3]) -> Photo {
        let at = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        let pixels = at.flat_map(|(x, y)| {
            let [r, g, b] = pixel(x, y);
            [r, g, b, 1.].map(f32_to_half)
        });
        Photo {
            width,
            height,
            pixels: pixels.collect(),
        }
    }

    #[test]
    fn half_floats_survive_the_way_there_and_back() {
        for half in 0..=u16::MAX {
            if half >> 10 & 31 != 31 {
                assert_eq!(f32_to_half(half_to_f32(half)), half, "{half:#06x}");
            }
        }
        assert_eq!(half_to_f32(f32_to_half(1.999_9)), 2.);
        assert_eq!(f32_to_half(f32::INFINITY), 0x7bff);
    }

    #[test]
    fn a_photo_keeps_its_light_at_every_size() {
        // The same everywhere, so no size may change it.
        let bright = photo(40, 30, |_, _| [4., 1., 0.25]);
        for (size, rect) in [
            ([20, 15], [0., 0., 20., 15.]),
            ([80, 60], [0., 0., 80., 60.]),
            ([33, 21], [-7.5, -3.25, 90., 67.5]),
        ] {
            let place = [0, 0, size[0] as i32, size[1] as i32];
            let shown: Shown = (place, rect, Vec::new());
            let pixels = compose(&bright, size, 1., &shown, Encoding::WindowsScrgb);
            assert_eq!(pixels.len(), size[0] * size[1] * 4);
            let middle = (size[1] / 2 * size[0] + size[0] / 2) * 4;
            let seen: Vec<f32> = pixels[middle..middle + 4]
                .iter()
                .map(|&half| half_to_f32(half))
                .collect();
            for (seen, wanted) in seen.iter().zip([4. * 2.5375, 2.5375, 0.25 * 2.5375, 1.]) {
                assert!((seen - wanted).abs() < 0.02, "{seen} is not {wanted}");
            }
        }
    }

    #[test]
    fn a_detail_stays_in_its_place() {
        // One bright column in the middle of the photo.
        let line = photo(40, 10, |x, _| if x == 20 { [8.; 3] } else { [0.; 3] });
        for (size, rect, at) in [
            ([40, 10], [0., 0., 40., 10.], 20),
            ([20, 5], [0., 0., 20., 5.], 10),
            ([40, 10], [-40., 0., 120., 30.], 21),
        ] {
            let place = [0, 0, size[0] as i32, size[1] as i32];
            let shown: Shown = (place, rect, Vec::new());
            let pixels = compose(&line, size, 1., &shown, Encoding::WindowsScrgb);
            let row = pixels[..size[0] * 4].chunks(4).map(|p| half_to_f32(p[0]));
            let row: Vec<f32> = row.collect();
            let brightest = (0..size[0]).max_by(|&a, &b| row[a].total_cmp(&row[b]));
            assert_eq!(brightest, Some(at), "{row:?}");
        }
    }

    #[test]
    fn colors_are_the_same_with_other_primaries() {
        // White stays white, and the red of BT.709 is where BT.2087 has it.
        let shown: Shown = ([0, 0, 1, 1], [0., 0., 1., 1.], Vec::new());
        let encode = |color| {
            let photo = photo(1, 1, |_, _| color);
            let pixels = compose(&photo, [1, 1], 1., &shown, Encoding::Linear);
            [0, 1, 2].map(|i| half_to_f32(pixels[i]) * RANGE)
        };
        for value in encode([2., 2., 2.]) {
            assert!((value - 2.).abs() < 0.005, "{value}");
        }
        let red = encode([1., 0., 0.]);
        for (value, wanted) in red.into_iter().zip([0.6274, 0.0691, 0.0164]) {
            assert!((value - wanted).abs() < 0.001, "{red:?}");
        }
    }

    #[test]
    fn only_what_is_in_the_window_is_shown() {
        let window = [80., 40.];
        assert_eq!(
            visible([10.5, 0., 100., 50.], window, 1.),
            Some([10, 0, 70, 40])
        );
        assert_eq!(visible([-300., 0., 100., 100.], window, 1.), None);
        // Whole units of the compositor, although the pixels are finer.
        assert_eq!(
            visible([15., 15., 30., 15.], [150., 75.], 1.5),
            Some([10, 10, 20, 10])
        );
    }

    /// What a compositor with HDR has been told.
    #[derive(Default)]
    struct Compositor {
        surfaces: Vec<wl_surface::WlSurface>,
        pools: Vec<File>,
        /// Bytes of the picture that was attached last, and its size.
        attached: Option<(Vec<u8>, [i32; 2])>,
        waiting: Option<(Vec<u8>, [i32; 2])>,
        position: Option<(i32, i32)>,
        destination: Option<(i32, i32)>,
        luminances: Option<(u32, u32, u32)>,
        named: Vec<u32>,
        has_description: bool,
        has_input: bool,
        removed: usize,
        /// Its last event ends it, which cannot happen while it is being made.
        informed: Option<info::WpImageDescriptionInfoV1>,
    }

    macro_rules! global {
        ($interface:ty, |$object:ident| $told:expr) => {
            impl GlobalDispatch<$interface, ()> for Compositor {
                fn bind(
                    _: &mut Self,
                    _: &ServerHandle,
                    _: &Client,
                    object: New<$interface>,
                    _: &(),
                    init: &mut DataInit<'_, Self>,
                ) {
                    let $object = init.init(object, ());
                    $told
                }
            }
        };
    }
    macro_rules! requests {
        ($interface:ty, $data:ty, |$state:ident, $request:ident, $about:ident, $init:ident| $body:expr) => {
            impl wayland_server::Dispatch<$interface, $data> for Compositor {
                fn request(
                    $state: &mut Self,
                    _: &Client,
                    _: &$interface,
                    $request: <$interface as Resource>::Request,
                    $about: &$data,
                    _: &ServerHandle,
                    $init: &mut DataInit<'_, Self>,
                ) {
                    $body
                }
            }
        };
    }
    use color::{
        wp_color_management_surface_feedback_v1 as feedback,
        wp_color_management_surface_v1 as tagged, wp_color_manager_v1 as manager,
        wp_image_description_creator_params_v1 as creator, wp_image_description_info_v1 as info,
        wp_image_description_v1 as description,
    };
    global!(wl_compositor::WlCompositor, |_compositor| {});
    global!(wl_subcompositor::WlSubcompositor, |_subcompositor| {});
    global!(wp_viewporter::WpViewporter, |_viewporter| {});
    global!(wl_shm::WlShm, |shm| shm
        .format(wl_shm::Format::Abgr16161616f));
    global!(manager::WpColorManagerV1, |manager| {
        manager.supported_intent(manager::RenderIntent::Perceptual);
        for feature in [
            manager::Feature::Parametric,
            manager::Feature::SetLuminances,
        ] {
            manager.supported_feature(feature);
        }
        manager.supported_tf_named(manager::TransferFunction::ExtLinear);
        manager.supported_primaries_named(manager::Primaries::Bt2020);
        manager.done();
    });
    requests!(
        wl_compositor::WlCompositor,
        (),
        |state, request, _about, init| {
            match request {
                wl_compositor::Request::CreateSurface { id } => {
                    state.surfaces.push(init.init(id, ()));
                }
                wl_compositor::Request::CreateRegion { id } => {
                    init.init(id, ());
                }
                _ => {}
            }
        }
    );
    requests!(wl_region::WlRegion, (), |state, request, _about, _init| {
        state.has_input |= matches!(request, wl_region::Request::Add { .. });
    });
    requests!(
        wl_subcompositor::WlSubcompositor,
        (),
        |_state, request, _about, init| {
            if let wl_subcompositor::Request::GetSubsurface { id, .. } = request {
                init.init(id, ());
            }
        }
    );
    requests!(
        wl_subsurface::WlSubsurface,
        (),
        |state, request, _about, _init| {
            if let wl_subsurface::Request::SetPosition { x, y } = request {
                state.position = Some((x, y));
            }
        }
    );
    requests!(
        wp_viewporter::WpViewporter,
        (),
        |_state, request, _about, init| {
            if let wp_viewporter::Request::GetViewport { id, .. } = request {
                init.init(id, ());
            }
        }
    );
    requests!(
        wp_viewport::WpViewport,
        (),
        |state, request, _about, _init| {
            if let wp_viewport::Request::SetDestination { width, height } = request {
                state.destination = Some((width, height));
            }
        }
    );
    requests!(wl_shm::WlShm, (), |state, request, _about, init| {
        if let wl_shm::Request::CreatePool { id, fd, .. } = request {
            init.init(id, state.pools.len());
            state.pools.push(File::from(fd));
        }
    });
    requests!(
        wl_shm_pool::WlShmPool,
        usize,
        |_state, request, pool, init| {
            if let wl_shm_pool::Request::CreateBuffer {
                id, width, height, ..
            } = request
            {
                init.init(id, (*pool, [width, height]));
            }
        }
    );
    requests!(
        wl_buffer::WlBuffer,
        (usize, [i32; 2]),
        |_state, _request, _about, _init| {}
    );
    requests!(
        wl_surface::WlSurface,
        (),
        |state, request, _about, _init| {
            match request {
                wl_surface::Request::Attach { buffer, .. } => {
                    state.removed += usize::from(buffer.is_none());
                    state.waiting = buffer.map(|buffer| {
                        let (pool, size) = buffer.data::<(usize, [i32; 2])>().expect("buffer");
                        let mut bytes = vec![0; (size[0] * size[1] * 8) as usize];
                        state.pools[*pool]
                            .read_exact_at(&mut bytes, 0)
                            .expect("memory");
                        buffer.release();
                        (bytes, *size)
                    });
                }
                wl_surface::Request::Commit => {
                    state.attached = state.waiting.take().or(state.attached.take());
                }
                _ => {}
            }
        }
    );
    requests!(
        manager::WpColorManagerV1,
        (),
        |_state, request, _about, init| {
            match request {
                manager::Request::GetSurface { id, .. } => {
                    init.init(id, ());
                }
                manager::Request::GetSurfaceFeedback { id, .. } => {
                    init.init(id, ());
                }
                manager::Request::CreateParametricCreator { obj } => {
                    init.init(obj, ());
                }
                _ => {}
            }
        }
    );
    requests!(
        tagged::WpColorManagementSurfaceV1,
        (),
        |state, request, _about, _init| {
            state.has_description |= matches!(request, tagged::Request::SetImageDescription { .. });
        }
    );
    requests!(
        feedback::WpColorManagementSurfaceFeedbackV1,
        (),
        |_state, request, _about, init| {
            if let feedback::Request::GetPreferred { image_description } = request {
                init.init(image_description, ()).ready(7);
            }
        }
    );
    requests!(
        creator::WpImageDescriptionCreatorParamsV1,
        (),
        |state, request, _about, init| {
            match request {
                creator::Request::SetTfNamed { tf } => state.named.push(tf.into()),
                creator::Request::SetPrimariesNamed { primaries } => {
                    state.named.push(primaries.into());
                }
                creator::Request::SetLuminances {
                    min_lum,
                    max_lum,
                    reference_lum,
                } => state.luminances = Some((min_lum, max_lum, reference_lum)),
                creator::Request::Create { image_description } => {
                    init.init(image_description, ()).ready(8);
                }
                _ => {}
            }
        }
    );
    requests!(
        description::WpImageDescriptionV1,
        (),
        |state, request, _about, init| {
            if let description::Request::GetInformation { information } = request {
                let information = init.init(information, ());
                information.luminances(0, 1000, 250);
                information.target_luminance(0, 1000);
                state.informed = Some(information);
            }
        }
    );
    requests!(
        info::WpImageDescriptionInfoV1,
        (),
        |_state, _request, _about, _init| {}
    );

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
    delegate_noop!(Toolkit: WlCompositor);
    delegate_noop!(Toolkit: ignore WlSurface);

    struct Window<'a>(&'a Connection, &'a WlSurface);
    impl HasDisplayHandle for Window<'_> {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            let display = NonNull::new(self.0.backend().display_ptr().cast()).expect("display");
            let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
            // SAFETY: the connection is borrowed for the lifetime of the handle.
            Ok(unsafe { DisplayHandle::borrow_raw(raw) })
        }
    }
    impl HasWindowHandle for Window<'_> {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let surface = NonNull::new(self.1.id().as_ptr().cast()).expect("surface");
            let raw = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface));
            // SAFETY: the surface is borrowed for the lifetime of the handle.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    type Look = Box<dyn FnOnce(&Compositor) + Send>;

    /// Runs a compositor on a thread. What is sent looks at what it knows.
    fn serve(stream: UnixStream, has_hdr: bool) -> mpsc::Sender<Look> {
        let (look, looks) = mpsc::channel::<Look>();
        thread::spawn(move || {
            let mut display = Display::<Compositor>::new().expect("display");
            let mut handle = display.handle();
            handle.create_global::<Compositor, wl_compositor::WlCompositor, ()>(4, ());
            handle.create_global::<Compositor, wl_subcompositor::WlSubcompositor, ()>(1, ());
            handle.create_global::<Compositor, wp_viewporter::WpViewporter, ()>(1, ());
            handle.create_global::<Compositor, wl_shm::WlShm, ()>(1, ());
            if has_hdr {
                handle.create_global::<Compositor, manager::WpColorManagerV1, ()>(1, ());
            }
            handle.insert_client(stream, Arc::new(())).expect("client");
            let mut state = Compositor::default();
            loop {
                display.dispatch_clients(&mut state).expect("dispatch");
                if let Some(information) = state.informed.take() {
                    information.done();
                }
                display.flush_clients().expect("flush");
                match looks.try_recv() {
                    Ok(look) => look(&state),
                    Err(mpsc::TryRecvError::Empty) => thread::sleep(Duration::from_millis(1)),
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }
        });
        look
    }

    fn ask<T: Send + 'static>(
        compositor: &mpsc::Sender<Look>,
        look: impl FnOnce(&Compositor) -> T + Send + 'static,
    ) -> T {
        // What was sent before has arrived by then.
        thread::sleep(Duration::from_millis(50));
        let (tell, told) = mpsc::channel();
        let send = move |state: &Compositor| tell.send(look(state)).expect("asked");
        compositor.send(Box::new(send)).expect("compositor");
        told.recv_timeout(Duration::from_secs(5)).expect("answer")
    }

    fn window(stream: UnixStream) -> (Connection, EventQueue<Toolkit>, WlSurface) {
        let connection = Connection::from_socket(stream).expect("connection");
        let (globals, queue) = registry_queue_init::<Toolkit>(&connection).expect("globals");
        let handle = queue.handle();
        let compositor: WlCompositor = globals.bind(&handle, 1..=4, ()).expect("compositor");
        let surface = compositor.create_surface(&handle, ());
        connection.flush().expect("flush");
        (connection, queue, surface)
    }

    #[test]
    fn a_compositor_with_hdr_gets_a_bright_surface_above_the_window() {
        let (ours, theirs) = UnixStream::pair().expect("sockets");
        let compositor = serve(theirs, true);
        let (connection, _queue, parent) = window(ours);
        let window = Window(&connection, &parent);
        let (tell, redrawn) = mpsc::channel();
        let mut surface = Surface::new(&window, &window, move || {
            let _ = tell.send(());
        })
        .expect("HDR");
        assert_eq!(surface.headroom(), 4.);

        let four = photo(8, 6, |_, _| [4.; 3]);
        assert!(surface.set_photo(8, 6, four.pixels, 4.));
        let view = View {
            window: [60., 40.],
            scale: 1.,
            photo: [10., 4., 40., 30.],
            cutouts: vec![
                ([20., 10., 10., 10.], 2., 1.),
                ([40., 10., 5., 5.], 0., 0.01),
            ],
            strength: 1.,
        };
        surface.draw(&view);
        redrawn.try_recv().expect("the window takes the position");
        let (picture, size) = ask(&compositor, |state| {
            assert_eq!(state.luminances, Some((0, 10_150, 203)));
            assert_eq!(state.named, [5, 6], "linear light and BT.2020");
            assert!(state.has_description && !state.has_input);
            assert_eq!(state.position, Some((10, 4)));
            assert_eq!(state.destination, Some((40, 30)));
            state.attached.clone().expect("picture")
        });
        assert_eq!(size, [40, 30]);
        let at = |x: usize, y: usize| {
            let start = (y * 40 + x) * 8;
            [0, 1, 2, 3].map(|i| {
                let bytes = [picture[start + 2 * i], picture[start + 2 * i + 1]];
                half_to_f32(u16::from_le_bytes(bytes))
            })
        };
        // Beside the control, below it, and below one that has faded.
        for (x, y) in [(2, 2), (32, 8)] {
            let [r, g, b, a] = at(x, y);
            for value in [r, g, b] {
                assert!((value * RANGE - 4.).abs() < 0.01, "{value}");
            }
            assert_eq!(a, 1.);
        }
        assert_eq!(at(15, 11), [0.; 4]);

        // The same again changes nothing, and hiding takes it away.
        surface.draw(&view);
        assert!(redrawn.try_recv().is_err());
        surface.hide();
        assert_eq!(ask(&compositor, |state| state.removed), 1);
        drop(surface);
        // The window still works.
        parent.commit();
        connection.roundtrip().expect("no protocol error");
    }

    #[test]
    fn a_compositor_without_hdr_keeps_the_window_as_it_is() {
        let (ours, theirs) = UnixStream::pair().expect("sockets");
        let _compositor = serve(theirs, false);
        let (connection, _queue, parent) = window(ours);
        let window = Window(&connection, &parent);
        assert!(Surface::new(&window, &window, || {}).is_none());
        connection.roundtrip().expect("no protocol error");
    }
}
