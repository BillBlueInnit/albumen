//! What can go wrong while one photo takes the place of another.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use albumen_core_api::settings::AutoScanSetting;
use albumen_core_api::{CoreEvent, CoreHandle, EnginePaths, LibraryConfig, LibraryFolders};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Image, LogicalPosition, LogicalSize, Rgb8Pixel, SharedPixelBuffer};

use super::library::setup;
use super::{advance, draw};
use crate::controllers::grid::GridController;
use crate::format::UiLocale;
use crate::shell::{AppShell, with_shell};
use crate::{
    AppView, AppWindow, GridState, Library, Metrics, Pointer, SettingsState, StripItem, ViewerState,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "albumen-{prefix}-{}-{nanos}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut s1, mut s2) = (1u32, 0u32);
    for &byte in data {
        s1 = (s1 + u32::from(byte)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    (s2 << 16) | s1
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    let mut crc_buf = Vec::with_capacity(4 + payload.len());
    crc_buf.extend_from_slice(kind);
    crc_buf.extend_from_slice(payload);
    out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
}

fn write_bytes(path: &std::path::Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = std::fs::File::create(path).expect("create fixture");
    file.write_all(bytes).expect("write fixture");
}

fn write_solid_png(path: &std::path::Path, width: u32, height: u32, color: [u8; 3]) {
    let mut row = Vec::with_capacity(width as usize * 3 + 1);
    row.push(0);
    for _ in 0..width {
        row.extend_from_slice(&color);
    }
    let raw = row.repeat(height as usize);
    let len = raw.len();
    assert!(len <= u16::MAX as usize);
    let mut zlib = Vec::with_capacity(len + 11);
    zlib.extend_from_slice(&[0x78, 0x01, 0x01]);
    zlib.extend_from_slice(&(len as u16).to_le_bytes());
    zlib.extend_from_slice(&(!(len as u16)).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);
    write_bytes(path, &png);
}

fn solid_image(color: [u8; 3], w: u32, h: u32) -> Image {
    let pixels = color.repeat((w * h) as usize);
    Image::from_rgb8(SharedPixelBuffer::clone_from_slice(&pixels, w, h))
}

fn near(p: Rgb8Pixel, c: [u8; 3]) -> bool {
    p.r.abs_diff(c[0]) <= 20 && p.g.abs_diff(c[1]) <= 20 && p.b.abs_diff(c[2]) <= 20
}

fn is_red_dominant(p: Rgb8Pixel) -> bool {
    p.r > p.g.saturating_add(40) && p.r > p.b.saturating_add(40)
}

fn is_green_dominant(p: Rgb8Pixel) -> bool {
    p.g > p.r.saturating_add(40) && p.g > p.b.saturating_add(40)
}

fn pump(events: &Receiver<CoreEvent>, done: impl Fn() -> bool) {
    while !done() {
        let event = events
            .recv_timeout(Duration::from_secs(10))
            .expect("core event");
        with_shell(|shell| shell.apply_core_events(vec![event]));
    }
}

struct Rig {
    window: Rc<MinimalSoftwareWindow>,
    ui: AppWindow,
    grid: Rc<RefCell<GridController>>,
    _dir: TempDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.ui.hide();
        AppShell::close();
    }
}

const RED: [u8; 3] = [220, 30, 30];
const GREEN: [u8; 3] = [30, 200, 30];
const BLUE: [u8; 3] = [30, 60, 220];
const YELLOW: [u8; 3] = [220, 200, 30];
const MAGENTA: [u8; 3] = [210, 30, 210];
const PHOTO_COLORS: [[u8; 3]; 4] = [RED, GREEN, BLUE, YELLOW];

impl Rig {
    fn new(width: f32, height: f32, with_video: bool) -> Self {
        let dir = TempDir::new("paging-audit");
        let root = dir.0.join("photos");
        std::fs::create_dir_all(&root).expect("photos dir");
        let root = root.canonicalize().expect("real root");
        let mut expected = 0usize;
        for (i, color) in PHOTO_COLORS.iter().enumerate() {
            write_solid_png(&root.join(format!("p{:02}.png", i + 1)), 80, 60, *color);
            expected += 1;
        }
        if with_video {
            write_bytes(&root.join("v01.mp4"), b"not a real mp4");
            expected += 1;
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let (ui, grid) = setup(window.clone(), UiLocale::En);
        ui.global::<Metrics>().set_reduced_motion(false);
        window.set_size(LogicalSize::new(width, height));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let (core, events) = CoreHandle::start_library(LibraryConfig {
            paths: EnginePaths::new(dir.0.join("data"), dir.0.join("cache")),
            folders: LibraryFolders {
                roots: vec![root],
                auto_scan: AutoScanSetting::Startup,
                ..Default::default()
            },
        });
        let _ = grid.borrow_mut().replace_library(core);
        pump(&events, || grid.borrow().item_count() == expected);
        let mut tries = 0;
        while tries < 20 {
            let ready = (0..expected).all(|i| {
                let g = grid.borrow();
                g.item_filename(i).is_some_and(|n| n.ends_with(".mp4")) || g.thumbnail(i).is_some()
            });
            if ready {
                break;
            }
            if let Ok(event) = events.recv_timeout(Duration::from_millis(200)) {
                with_shell(|shell| shell.apply_core_events(vec![event]));
            }
            tries += 1;
        }
        ui.global::<Library>().invoke_open_view(AppView::Timeline);
        advance(200);
        draw(&window);
        Self {
            window,
            ui,
            grid,
            _dir: dir,
        }
    }

    fn index_of(&self, name: &str) -> usize {
        let g = self.grid.borrow();
        (0..g.item_count())
            .find(|&i| g.item_filename(i).as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    fn open_item(&self, name: &str) {
        let idx = self.index_of(name) as i32;
        self.ui
            .global::<GridState>()
            .invoke_tile_clicked(idx, false, false);
        self.frames(40);
    }

    fn step_key(&self) -> Key {
        if self.ui.global::<ViewerState>().get_has_next() {
            Key::RightArrow
        } else {
            Key::LeftArrow
        }
    }

    fn frames(&self, count: usize) {
        for _ in 0..count {
            advance(16);
            draw(&self.window);
        }
    }

    fn press_key(&self, key: Key) {
        self.window
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        self.window
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    }

    fn show_full_image(&self, color: [u8; 3]) {
        let state = self.ui.global::<ViewerState>();
        let size = self.window.size();
        let (w, h) = (size.width as f32, size.height as f32);
        state.set_image(solid_image(color, size.width, size.height));
        state.set_has_image(true);
        state.set_image_x(0.);
        state.set_image_y(0.);
        state.set_image_w(w);
        state.set_image_h(h);
    }

    fn mid_row_span(&self, pred: impl Fn(Rgb8Pixel) -> bool) -> (usize, Option<(usize, usize)>) {
        let frame = draw(&self.window);
        let w = frame.width() as usize;
        let h = frame.height() as usize;
        let row = &frame.as_slice()[(h / 2) * w..(h / 2 + 1) * w];
        let mut count = 0;
        let mut first = None;
        let mut last = None;
        for (x, &p) in row.iter().enumerate() {
            if pred(p) {
                count += 1;
                if first.is_none() {
                    first = Some(x);
                }
                last = Some(x);
            }
        }
        (count, first.zip(last))
    }

    fn vspan(&self, pred: impl Fn(Rgb8Pixel) -> bool) -> (usize, Option<(usize, usize)>) {
        let frame = draw(&self.window);
        let w = frame.width() as usize;
        let h = frame.height() as usize;
        let mut count = 0;
        let mut min_y = h;
        let mut max_y = 0;
        for (i, &p) in frame.as_slice().iter().enumerate() {
            if pred(p) {
                let y = i / w;
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                count += 1;
            }
        }
        (count, (count > 0).then_some((min_y, max_y)))
    }

    fn centroid(&self, pred: impl Fn(Rgb8Pixel) -> bool) -> LogicalPosition {
        let frame = draw(&self.window);
        let w = frame.width() as usize;
        let (mut sx, mut sy, mut n) = (0., 0., 0.);
        for (i, &p) in frame.as_slice().iter().enumerate() {
            if pred(p) {
                sx += (i % w) as f32 + 0.5;
                sy += (i / w) as f32 + 0.5;
                n += 1.;
            }
        }
        assert!(n > 100., "expected visible target pixels");
        LogicalPosition::new(sx / n, sy / n)
    }
}

#[test]
fn an_arrow_key_that_was_let_go_does_not_repeat_in_the_sample() {
    let rig = Rig::new(1200., 760., false);
    let settings = rig.ui.global::<SettingsState>();
    let items = (-10..=10).map(|at| StripItem {
        valid: true,
        at,
        has_image: true,
        image: solid_image(GREEN, 4, 4),
        ..Default::default()
    });
    settings.set_strip(slint::ModelRc::new(slint::VecModel::from_iter(items)));
    settings.set_strip_reach(10);
    settings.set_has_sample(true);
    rig.ui
        .global::<Library>()
        .invoke_open_view(AppView::Settings);
    rig.frames(40);
    super::scroll_settings(&rig.window, 60.);

    let pos = rig.centroid(|p| p.g > 150 && p.r < 80 && p.b < 80);
    rig.window
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    rig.frames(10);

    rig.press_key(Key::RightArrow);
    rig.frames(25);
    let after_release = rig.centroid(|p| p.g > 150 && p.r < 80 && p.b < 80).x;

    // A stale repeat arriving after KeyReleased must be ignored, matching PhotoViewer.
    rig.window.dispatch_event(WindowEvent::KeyPressRepeated {
        text: Key::RightArrow.into(),
    });
    rig.frames(25);
    let after_stale = rig.centroid(|p| p.g > 150 && p.r < 80 && p.b < 80).x;
    assert!(
        (after_stale - after_release).abs() < 0.5,
        "Settings StripPreview kept arrow direction after key-released: {after_release:.2} -> {after_stale:.2}"
    );
}

#[test]
fn the_photo_stays_below_fingers_that_turn_back() {
    let rig = Rig::new(800., 540., false);
    let state = rig.ui.global::<ViewerState>();
    let middle = rig.grid.borrow().item_filename(1).unwrap();
    rig.open_item(&middle);
    assert!(state.get_has_prev() && state.get_has_next());
    rig.frames(20);
    let (cx, cy) = (
        rig.window.size().width as f32 * 0.5,
        rig.window.size().height as f32 * 0.5,
    );
    let mut before = 0.;
    for i in 0..4 {
        let step = state.invoke_scroll_photo(-15., 0., false, cx, cy, false);
        assert_eq!(step, 0, "step {i}");
        before = state.get_swipe();
    }
    assert!(
        before < -20.,
        "expected negative swipe offset, got {before}"
    );
    let step = state.invoke_scroll_photo(2., 0., false, cx, cy, false);
    assert_eq!(step, 0);
    let after = state.get_swipe();
    assert!(
        after < 0. && (after - before).abs() < 5.,
        "tiny +2px reversal snapped swipe from {before} across zero to {after}"
    );
}

#[test]
fn a_photo_without_a_next_one_hardly_follows_a_swipe() {
    let rig = Rig::new(800., 540., false);
    let state = rig.ui.global::<ViewerState>();
    let follows = |dx: f32| {
        let _ = state.invoke_scroll_photo(dx, 0., false, 400., 270., false);
        let swipe = state.get_swipe();
        state.invoke_reset_gestures();
        swipe
    };
    // Timestamp ties can put any particular filename last on coarse clocks.
    let middle = rig.grid.borrow().item_filename(1).unwrap();
    rig.open_item(&middle);
    assert!(state.get_has_next());
    let free = follows(-40.);
    while state.get_has_next() {
        rig.press_key(Key::RightArrow);
        rig.frames(40);
    }
    let (stopped, back) = (follows(-40.), follows(40.));
    assert!((back + free).abs() < 0.1, "{back} {free}");
    assert!(stopped < -1. && stopped > free / 2., "{stopped} {free}");
}

#[test]
fn the_strip_is_not_thrown_against_the_last_movement() {
    let rig = Rig::new(1000., 700., false);
    let state = rig.ui.global::<ViewerState>();
    let items = (-40..=40).map(|at| StripItem {
        valid: true,
        at,
        ..Default::default()
    });
    state.set_strip(slint::ModelRc::new(slint::VecModel::from_iter(items)));
    state.set_has_strip(true);
    state.set_strip_size(1);
    state.set_strip_first(-40);
    state.set_strip_last(40);
    state.set_strip_place(0);
    let weak = rig.ui.as_weak();
    state.on_skim_to(move |at| weak.unwrap().global::<ViewerState>().set_strip_place(at));
    state.set_open(true);
    rig.frames(40);

    let size = rig.window.size();
    let pos = LogicalPosition::new(size.width as f32 * 0.5, size.height as f32 - 40.);
    rig.window
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    // Pull strongly forward across several 30ms pace ticks.
    for _ in 0..3 {
        rig.window.dispatch_event(WindowEvent::PointerScrolled {
            position: pos,
            delta_x: -60.,
            delta_y: 0.,
        });
        advance(30);
    }
    let peak = state.get_strip_place();
    assert!(peak > 0, "expected forward pull, got {peak}");
    // Reverse sharply inside the next 30ms pace window (12ms total) and lift.
    for _ in 0..3 {
        rig.window.dispatch_event(WindowEvent::PointerScrolled {
            position: pos,
            delta_x: 50.,
            delta_y: 0.,
        });
        advance(4);
    }
    let at_lift = state.get_strip_place();
    assert!(at_lift < peak, "expected backward pull before lift");
    let pointer = rig.ui.global::<Pointer>();
    pointer.set_lifted(pointer.get_lifted() + 1);
    rig.frames(120);
    let settled = state.get_strip_place();
    assert!(
        settled <= at_lift,
        "after reversing backward ({peak} -> {at_lift}), filmstrip flung forward to {settled}"
    );
}

#[test]
fn coasting_past_the_end_of_the_strip_springs_back() {
    let rig = Rig::new(1000., 700., false);
    let state = rig.ui.global::<ViewerState>();
    let items = (-4..=4).map(|at| StripItem {
        valid: true,
        at,
        ..Default::default()
    });
    state.set_strip(slint::ModelRc::new(slint::VecModel::from_iter(items)));
    state.set_has_strip(true);
    state.set_strip_size(1);
    state.set_strip_first(-4);
    state.set_strip_last(4);
    state.set_strip_place(4);
    let weak = rig.ui.as_weak();
    state.on_skim_to(move |at| weak.unwrap().global::<ViewerState>().set_strip_place(at));
    state.on_touchpad_coasting(|| true);
    state.set_open(true);
    rig.frames(20);

    let size = rig.window.size();
    let pos = LogicalPosition::new(size.width as f32 * 0.5, size.height as f32 - 40.);
    rig.window
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    // Large leftover deltas used to keep the strip pulled past the last photo.
    for _ in 0..8 {
        rig.window.dispatch_event(WindowEvent::PointerScrolled {
            position: pos,
            delta_x: -48.,
            delta_y: 0.,
        });
        rig.frames(2);
    }
    rig.frames(40);
    assert_eq!(
        state.get_strip_place(),
        4,
        "coasting past the last photo stayed at {}",
        state.get_strip_place()
    );
}

#[test]
fn both_photos_get_smaller_when_closing_while_a_page_turns() {
    let rig = Rig::new(800., 540., false);
    let state = rig.ui.global::<ViewerState>();
    rig.open_item("p01.png");
    let fwd = rig.step_key();
    let size = rig.window.size();
    let (w, h) = (size.width as f32, size.height as f32);
    state.set_source_x(w * 0.125);
    state.set_source_y(h * 0.75);
    state.set_source_w(w * 0.1);
    state.set_source_h(h * 0.15);
    rig.show_full_image(RED);
    rig.frames(4);

    rig.press_key(fwd);
    rig.show_full_image(GREEN);
    rig.frames(3);
    rig.press_key(Key::Escape);
    rig.frames(4);
    let (_, rv) = rig.vspan(is_red_dominant);
    let (_, gv) = rig.vspan(is_green_dominant);
    let (Some((ry0, ry1)), Some((gy0, gy1))) = (rv, gv) else {
        panic!("expected both leaving and current photos visible during exit");
    };
    let leaving_frac = (ry1 - ry0 + 1) as f32 / h;
    let current_frac = (gy1 - gy0 + 1) as f32 / h;
    assert!(
        (leaving_frac - current_frac).abs() < 0.2,
        "leaving stayed at {leaving_frac:.3} of window height while closing photo shrank to {current_frac:.3}"
    );
}

#[test]
fn an_enlarged_photo_does_not_cover_the_one_that_leaves() {
    let rig = Rig::new(800., 540., false);
    let state = rig.ui.global::<ViewerState>();
    rig.open_item("p01.png");
    let fwd = rig.step_key();
    let size = rig.window.size();
    let (w, h) = (size.width as f32, size.height as f32);
    rig.show_full_image(RED);
    rig.frames(4);

    rig.press_key(fwd);
    rig.show_full_image(GREEN);
    rig.frames(3);
    let (r_before, _) = rig.mid_row_span(is_red_dominant);
    assert!(r_before > 0, "expected leaving photo visible before zoom");

    // Zoom in 2x on the incoming photo mid-turn.
    state.set_image_x(-w * 0.5);
    state.set_image_y(-h * 0.5);
    state.set_image_w(w * 2.);
    state.set_image_h(h * 2.);
    state.set_animate_zoom(false);
    draw(&rig.window);
    let (r_after, rs_after) = rig.mid_row_span(is_red_dominant);
    let (_, gs_after) = rig.mid_row_span(is_green_dominant);
    assert!(
        r_after + 4 >= r_before,
        "zoomed incoming photo overlapped leaving photo: red count {r_before} -> {r_after} (red={rs_after:?}, green={gs_after:?})"
    );
}

#[test]
fn a_photo_leaves_from_where_it_is_on_the_way_to_another_size() {
    let rig = Rig::new(800., 540., false);
    let state = rig.ui.global::<ViewerState>();
    rig.open_item("p01.png");
    let fwd = rig.step_key();
    let size = rig.window.size();
    let (w, h) = (size.width as f32, size.height as f32);
    state.set_image(solid_image(RED, size.width, size.height));
    state.set_has_image(true);
    state.set_image_x(w * 0.25);
    state.set_image_y(h * 0.25);
    state.set_image_w(w * 0.5);
    state.set_image_h(h * 0.5);
    rig.frames(20);

    // Start an animated zoom to full window size, then page out after one tick.
    state.set_image_x(0.);
    state.set_image_y(0.);
    state.set_image_w(w);
    state.set_image_h(h);
    state.set_animate_zoom(true);
    advance(16);
    let (mid_w, _) = rig.mid_row_span(is_red_dominant);
    rig.press_key(fwd);
    advance(1);
    let (after_w, _) = rig.mid_row_span(is_red_dominant);
    let jump = (after_w as f32 - mid_w as f32).abs() / w;
    assert!(
        jump < 0.15,
        "leaving photo jumped from {mid_w} to {after_w} px on frame 1 (ratio={jump:.3}, leaving_w={})",
        state.get_leaving_w()
    );
}

#[test]
fn a_video_that_cannot_be_played_does_not_show_its_picture_when_it_leaves() {
    let rig = Rig::new(800., 540., true);
    let state = rig.ui.global::<ViewerState>();
    let vid_idx = rig.index_of("v01.mp4");
    rig.ui
        .global::<GridState>()
        .invoke_tile_clicked(vid_idx as i32, false, false);
    rig.frames(20);
    assert!(state.get_is_video(), "expected video mode on v01.mp4");

    // Playback failure keeps `preview` populated while the UI hides it behind `!failed`.
    state.set_failed(true);
    state.set_preview(solid_image(MAGENTA, 160, 90));
    state.set_has_preview(true);
    rig.frames(2);
    let (visible_on_failed, _) = rig.mid_row_span(|p| near(p, MAGENTA));
    assert_eq!(visible_on_failed, 0, "failed video hides its preview");

    let step = rig.step_key();
    rig.press_key(step);
    rig.frames(4);
    let (leaked_px, _) = rig.mid_row_span(|p| near(p, MAGENTA));
    assert!(
        !state.get_has_leaving() && leaked_px == 0,
        "failed video leaked hidden preview as leaving (has_leaving={}, leaked_px={leaked_px})",
        state.get_has_leaving()
    );
}

#[test]
fn a_video_is_a_video_also_when_it_only_passes_by() {
    let rig = Rig::new(800., 540., true);
    let state = rig.ui.global::<ViewerState>();
    let vid_idx = rig.index_of("v01.mp4");
    let photo_idx = if vid_idx > 0 {
        vid_idx - 1
    } else {
        vid_idx + 1
    };
    let to_video = if photo_idx < vid_idx {
        Key::RightArrow
    } else {
        Key::LeftArrow
    };
    let back = if to_video == Key::RightArrow {
        Key::LeftArrow
    } else {
        Key::RightArrow
    };
    rig.ui
        .global::<GridState>()
        .invoke_tile_clicked(photo_idx as i32, false, false);
    rig.frames(20);

    // Step onto video, immediately back to photo, and immediately onto video (skims=true).
    rig.press_key(to_video);
    rig.press_key(back);
    rig.press_key(to_video);
    assert_eq!(state.get_filename(), "v01.mp4");
    assert!(
        state.get_is_video(),
        "skimming onto v01.mp4 cleared ViewerState.is-video=false"
    );
}

#[test]
fn the_hidden_information_does_not_keep_the_keyboard() {
    let rig = Rig::new(1000., 700., true);
    let state = rig.ui.global::<ViewerState>();
    let vid_idx = rig.index_of("v01.mp4");
    let photo_idx = if vid_idx > 0 {
        vid_idx - 1
    } else {
        vid_idx + 1
    };
    let to_video = if photo_idx < vid_idx {
        Key::RightArrow
    } else {
        Key::LeftArrow
    };
    let from_video = if to_video == Key::RightArrow {
        Key::LeftArrow
    } else {
        Key::RightArrow
    };
    rig.ui
        .global::<GridState>()
        .invoke_tile_clicked(photo_idx as i32, false, false);
    rig.frames(20);
    state.invoke_toggle_info();
    rig.frames(20);
    assert!(state.get_info_open());

    rig.press_key(to_video);
    rig.frames(30);
    assert_eq!(state.get_filename(), "v01.mp4");
    assert!(state.get_is_video());

    rig.press_key(from_video);
    rig.frames(20);
    assert_ne!(
        state.get_filename(),
        "v01.mp4",
        "arrow key stopped paging on video while info-open stayed true"
    );
}

#[test]
fn the_photo_that_leaves_follows_the_size_of_the_window() {
    let rig = Rig::new(800., 540., false);
    let state = rig.ui.global::<ViewerState>();
    rig.open_item("p01.png");
    let fwd = rig.step_key();
    rig.show_full_image(RED);
    rig.frames(4);

    rig.press_key(fwd);
    rig.show_full_image(GREEN);
    rig.frames(2);
    assert!(state.get_has_leaving());

    // Resize larger by ~1.5x mid-turn.
    rig.window.set_size(LogicalSize::new(1200., 800.));
    advance(16);
    let h = rig.window.size().height as f32;
    let (_, rv) = rig.vspan(is_red_dominant);
    let span_ratio = rv.map_or(0., |(y0, y1)| (y1 - y0 + 1) as f32 / h);
    assert!(
        span_ratio > 0.9,
        "leaving photo froze at {}x{} after resize (vertical coverage={span_ratio:.3})",
        state.get_leaving_w(),
        state.get_leaving_h()
    );
}

#[test]
fn the_video_that_leaves_follows_the_size_of_the_window() {
    let rig = Rig::new(800., 540., true);
    let state = rig.ui.global::<ViewerState>();
    let vid_idx = rig.index_of("v01.mp4");
    rig.ui
        .global::<GridState>()
        .invoke_tile_clicked(vid_idx as i32, false, false);
    rig.frames(20);
    // As if the file could be played. The player has to have said that it cannot before.
    state.invoke_reset_gestures();
    state.set_failed(false);
    state.set_image(solid_image(MAGENTA, 160, 90));
    state.set_has_image(true);

    let to_photo = rig.step_key();
    rig.press_key(to_photo);
    rig.frames(2);
    let (lw, lh) = (state.get_leaving_w(), state.get_leaving_h());

    rig.window.set_size(LogicalSize::new(1200., 800.));
    advance(16);
    let h = rig.window.size().height as f32;
    let (_, mv) = rig.vspan(|p| near(p, MAGENTA));
    let span_ratio = mv.map_or(0., |(y0, y1)| (y1 - y0 + 1) as f32 / h);
    // A 16:9 video fitted into 1200x800 should cover ~0.844 of the height.
    assert!(
        span_ratio > 0.78,
        "video leaving rect froze at {lw}x{lh} after resize (vertical coverage={span_ratio:.3})"
    );
}
