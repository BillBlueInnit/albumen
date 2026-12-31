//! Minimal failing repro tests from the H14 Quick Look review (`shell/peek.rs`, `ui/peek.slint`).
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use albumen_core_api::settings::AutoScanSetting;
use albumen_core_api::{
    CoreEvent, CoreHandle, EnginePaths, LibraryConfig, LibraryFolders, SyntheticConfig,
};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Key, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize};

use super::library::setup;
use super::{advance, draw, press};
use crate::controllers::grid::GridController;
use crate::format::UiLocale;
use crate::shell::{AppShell, with_shell};
use crate::{
    AlbumLook, AppView, AppWindow, BatchInfoPhase, BatchInfoState, Library, LibraryDialog,
    MetaState, Peek, PeriodLevel, Periods, ViewerState,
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

struct Audit {
    window: Rc<MinimalSoftwareWindow>,
    ui: AppWindow,
    grid: Rc<RefCell<GridController>>,
    _dir: Option<TempDir>,
}

impl Drop for Audit {
    fn drop(&mut self) {
        let _ = self.ui.hide();
        AppShell::close();
    }
}

fn synthetic_library(item_count: usize) -> (CoreHandle, Receiver<CoreEvent>) {
    CoreHandle::start_synthetic(SyntheticConfig {
        item_count,
        ..SyntheticConfig::default()
    })
}

fn pump(events: &Receiver<CoreEvent>, done: impl Fn() -> bool) {
    while !done() {
        let event = events
            .recv_timeout(Duration::from_secs(10))
            .expect("library event");
        with_shell(|shell| shell.apply_core_events(vec![event]));
    }
}

impl Audit {
    fn synthetic(photos: usize, width: f32, height: f32) -> Self {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let (ui, grid) = setup(window.clone(), UiLocale::En);
        window.set_size(LogicalSize::new(width, height));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let (core, _events) = synthetic_library(photos);
        let _ = grid.borrow_mut().replace_library(core);
        with_shell(|shell| shell.apply_core_events(vec![CoreEvent::LibraryChanged]));
        ui.global::<Library>().invoke_open_view(AppView::Timeline);
        draw(&window);
        advance(200);
        draw(&window);
        Self {
            window,
            ui,
            grid,
            _dir: None,
        }
    }

    fn real_with_albums(albums: &[(&str, usize)], width: f32, height: f32) -> Self {
        let dir = TempDir::new("h14-peek");
        let root = dir.0.join("photos");
        let sample_png = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/albumen-256.png");
        let mut total = 0usize;
        for (album, count) in albums {
            let folder = root.join(album);
            std::fs::create_dir_all(&folder).expect("album folder");
            let folder = folder.canonicalize().expect("real album folder");
            for i in 0..*count {
                let dest = folder.join(format!("{album}-{i:02}.png"));
                std::fs::copy(sample_png, &dest).expect("copy sample");
                total += 1;
            }
        }
        let root = root.canonicalize().expect("real root");
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let (ui, grid) = setup(window.clone(), UiLocale::En);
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
        ui.global::<Library>().invoke_open_view(AppView::Timeline);
        pump(&events, || grid.borrow().item_count() == total);
        draw(&window);
        advance(500);
        draw(&window);
        Self {
            window,
            ui,
            grid,
            _dir: Some(dir),
        }
    }

    fn event(&self, event: WindowEvent) {
        self.window.dispatch_event(event);
        platform::update_timers_and_animations();
    }

    fn hold(&self) {
        self.event(WindowEvent::KeyPressed {
            text: Key::Space.into(),
        });
    }

    fn release(&self) {
        self.event(WindowEvent::KeyReleased {
            text: Key::Space.into(),
        });
    }

    fn point(&self, position: LogicalPosition) {
        self.event(WindowEvent::PointerMoved { position });
        advance(20);
    }

    fn tile(&self, index: usize) -> LogicalPosition {
        let (x, y, w, h) = self
            .grid
            .borrow()
            .item_screen_rect(index)
            .expect("tile rect");
        LogicalPosition::new(
            x + self.ui.get_sidebar_width() + w / 2.,
            y + self.ui.get_content_top() + h / 2.,
        )
    }

    fn find_sidebar_album_pos(&self) -> LogicalPosition {
        for y in (120..self.window.size().height as i32).step_by(4) {
            let pos = LogicalPosition::new(100., y as f32);
            self.point(pos);
            advance(80);
            if self.album_open() {
                return pos;
            }
        }
        panic!("sidebar album position not found");
    }

    fn viewer_open(&self) -> bool {
        self.ui.global::<ViewerState>().get_open()
    }

    fn album_open(&self) -> bool {
        self.ui.global::<AlbumLook>().get_open()
    }

    fn held(&self) -> bool {
        self.ui.global::<Peek>().get_held()
    }
}

fn find_sample_tile(audit: &Audit) -> LogicalPosition {
    let peek = audit.ui.global::<Peek>();
    for y in (120..audit.window.size().height as i32).step_by(12) {
        for x in (260..audit.window.size().width as i32 - 20).step_by(36) {
            let pos = LogicalPosition::new(x as f32, y as f32);
            audit.event(WindowEvent::PointerMoved { position: pos });
            if peek.get_on_sample() {
                return pos;
            }
        }
    }
    panic!("settings sample tile not found");
}

#[test]
fn photo_to_sidebar_album_then_enter_leaves_quick_view_stuck_open() {
    let audit = Audit::real_with_albums(&[("trip", 3)], 1160., 900.);
    audit.point(audit.tile(0));
    audit.hold();
    assert!(audit.viewer_open() && audit.ui.global::<ViewerState>().get_quick());

    let album_pos = audit.find_sidebar_album_pos();
    audit.point(album_pos);
    advance(120);
    let both_open = audit.album_open() && audit.viewer_open();

    press(&audit.window, Key::Return);
    advance(100);
    assert!(!audit.held());
    assert!(!audit.album_open());
    assert_eq!(audit.ui.global::<Library>().get_view(), AppView::Albums);
    assert!(
        !audit.viewer_open(),
        "quick view stayed stuck open after opening album (both_open_before_enter={both_open})"
    );
}

#[test]
fn sidebar_album_to_photo_then_expand_and_close_leaves_album_peek_stuck_open() {
    let audit = Audit::real_with_albums(&[("trip", 3)], 1160., 900.);
    audit.hold();
    let _album_pos = audit.find_sidebar_album_pos();
    assert!(audit.album_open());

    audit.point(audit.tile(0));
    advance(120);
    let both_open = audit.album_open() && audit.viewer_open();

    press(&audit.window, Key::Return);
    advance(100);
    assert!(audit.viewer_open() && !audit.ui.global::<ViewerState>().get_quick());
    press(&audit.window, Key::Escape);
    advance(600);
    assert!(!audit.viewer_open());
    assert!(
        !audit.album_open(),
        "album peek stayed stuck open after closing expanded viewer (both_open_before_enter={both_open})"
    );
}

#[test]
fn sample_to_sidebar_album_then_enter_leaves_quick_view_stuck_open() {
    let audit = Audit::real_with_albums(&[("trip", 2)], 1400., 1400.);
    audit
        .ui
        .global::<Library>()
        .invoke_open_view(AppView::Settings);
    draw(&audit.window);
    advance(100);
    let sample_pos = find_sample_tile(&audit);
    audit.point(sample_pos);
    audit.hold();
    assert!(audit.viewer_open() && audit.ui.global::<ViewerState>().get_quick());

    let album_pos = audit.find_sidebar_album_pos();
    audit.point(album_pos);
    advance(120);
    let both_open = audit.album_open() && audit.viewer_open();

    press(&audit.window, Key::Return);
    advance(100);
    assert!(!audit.held());
    assert!(!audit.album_open());
    assert!(
        !audit.viewer_open(),
        "sample quick view stayed stuck open after opening album (both_open_before_enter={both_open})"
    );
}

#[test]
fn releasing_space_with_unsaved_metadata_edits_leaves_quick_view_stuck_open() {
    let audit = Audit::real_with_albums(&[("trip", 2)], 1160., 900.);
    audit.ui.set_info_open(true);
    audit.grid.borrow_mut().on_tile_clicked(0, true, false);
    audit
        .ui
        .global::<MetaState>()
        .invoke_field_edited("ifd0.artist".into(), "draft".into());
    assert!(audit.ui.global::<MetaState>().get_dirty_count() > 0);

    audit.point(audit.tile(1));
    audit.hold();
    assert!(audit.viewer_open() && audit.ui.global::<ViewerState>().get_quick());

    audit.release();
    advance(600);
    let prompt_open = audit.ui.global::<MetaState>().get_unsaved_prompt_open();
    press(&audit.window, Key::Escape);
    advance(600);
    assert!(!audit.held());
    assert!(
        !audit.viewer_open(),
        "quick view stayed stuck open on Space release and Escape (unsaved_prompt_open={prompt_open})"
    );
}

#[test]
fn closing_rename_album_dialog_leaks_peek_fields() {
    let audit = Audit::synthetic(12, 1160., 900.);
    let peek = audit.ui.global::<Peek>();
    let lib = audit.ui.global::<Library>();

    lib.set_dialog(LibraryDialog::RenameAlbum);
    draw(&audit.window);
    advance(50);
    let during = peek.get_fields();
    lib.set_dialog(LibraryDialog::None);
    draw(&audit.window);
    advance(50);
    let after = peek.get_fields();
    assert_eq!(
        after, 0,
        "Peek.fields leaked after closing RenameAlbum (during={during}, after={after})"
    );
}

#[test]
fn closing_batch_info_dialog_leaks_peek_fields() {
    let audit = Audit::synthetic(12, 1160., 900.);
    let peek = audit.ui.global::<Peek>();
    let batch = audit.ui.global::<BatchInfoState>();

    batch.set_phase(BatchInfoPhase::Edit);
    draw(&audit.window);
    advance(50);
    let during = peek.get_fields();
    batch.set_phase(BatchInfoPhase::None);
    draw(&audit.window);
    advance(50);
    let after = peek.get_fields();
    assert_eq!(
        after, 0,
        "Peek.fields leaked after closing BatchInfo edit dialog (during={during}, after={after})"
    );
}

#[test]
fn leaving_settings_leaves_on_sample_true_and_swallows_space_on_periods() {
    let audit = Audit::synthetic(12, 1400., 1400.);
    audit
        .ui
        .global::<Library>()
        .invoke_open_view(AppView::Settings);
    draw(&audit.window);
    advance(100);
    let sample_pos = find_sample_tile(&audit);
    let peek = audit.ui.global::<Peek>();
    assert!(peek.get_on_sample());

    audit
        .ui
        .global::<Library>()
        .invoke_open_view(AppView::Timeline);
    draw(&audit.window);
    advance(100);
    let stale = peek.get_on_sample();

    audit
        .ui
        .global::<Periods>()
        .invoke_choose(PeriodLevel::Years);
    draw(&audit.window);
    advance(100);
    audit.hold();
    let swallowed = audit.held();
    audit.release();
    assert!(
        !stale && !swallowed,
        "leaving Settings left Peek.on-sample={stale} (at {sample_pos:?}) and swallowed Space on Years overview (held={swallowed})"
    );
}

#[test]
fn switching_page_while_peeking_sample_leaves_quick_view_open() {
    let audit = Audit::synthetic(12, 1400., 1400.);
    audit
        .ui
        .global::<Library>()
        .invoke_open_view(AppView::Settings);
    draw(&audit.window);
    advance(100);
    let sample_pos = find_sample_tile(&audit);
    audit.point(sample_pos);
    audit.hold();
    assert!(audit.viewer_open() && audit.ui.global::<ViewerState>().get_quick());

    audit
        .ui
        .global::<Library>()
        .invoke_open_view(AppView::Timeline);
    draw(&audit.window);
    advance(100);
    let viewer_still_open = audit.viewer_open();
    let still_held = audit.held();
    audit.release();
    assert!(
        !viewer_still_open && !still_held,
        "after switching away from Settings mid-peek: viewer_open={viewer_still_open}, held={still_held}"
    );
}

#[test]
fn scrolled_sidebar_album_behind_title_bar_peeks() {
    let names: Vec<String> = (0..20).map(|i| format!("alb{i:02}")).collect();
    let specs: Vec<(&str, usize)> = names.iter().map(|n| (n.as_str(), 1)).collect();
    let audit = Audit::real_with_albums(&specs, 1160., 460.);

    for _ in 0..8 {
        audit.event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(100., 260.),
            delta_x: 0.,
            delta_y: -40.,
        });
    }
    draw(&audit.window);
    audit.point(LogicalPosition::new(100., 260.));
    audit.hold();
    advance(80);
    audit.point(LogicalPosition::new(100., 24.));
    advance(120);
    let title_bar_peek = audit
        .album_open()
        .then(|| audit.ui.global::<AlbumLook>().get_title().to_string());
    audit.release();
    assert!(
        title_bar_peek.is_none(),
        "scrolled-out sidebar album {title_bar_peek:?} peeked while pointer was over the title bar"
    );
}

#[test]
fn scrolled_settings_sample_behind_title_bar_sets_on_sample() {
    let audit = Audit::synthetic(12, 1160., 500.);
    audit
        .ui
        .global::<Library>()
        .invoke_open_view(AppView::Settings);
    draw(&audit.window);
    advance(100);
    let peek = audit.ui.global::<Peek>();
    let mut sample_x = None;
    for _ in 0..25 {
        audit.event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(600., 300.),
            delta_x: 0.,
            delta_y: -40.,
        });
        draw(&audit.window);
        if sample_x.is_none() {
            for y in (120..480).step_by(12) {
                for x in (260..1120).step_by(24) {
                    audit.event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x as f32, y as f32),
                    });
                    if peek.get_on_sample() {
                        sample_x = Some(x as f32);
                        break;
                    }
                }
                if sample_x.is_some() {
                    break;
                }
            }
        }
        if let Some(x) = sample_x {
            for y in [16., 24., 70.] {
                audit.event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                });
                assert!(
                    !peek.get_on_sample(),
                    "scrolled-out settings sample reported Peek.on-sample=true at ({x}, {y})"
                );
            }
        }
    }
    assert!(sample_x.is_some(), "settings sample tile was never found");
}
