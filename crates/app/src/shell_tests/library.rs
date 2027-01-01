//! The whole shell with a made-up library, without folders or databases.
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::Receiver;

use albumen_core_api::appearance::ThemeMode;
use albumen_core_api::settings::AutoScanSetting;
use albumen_core_api::{
    CoreCommand, CoreEvent, CoreHandle, EnginePaths, LibraryConfig, LibraryFolders,
    STRIP_GENERATION, ScanScope, SyntheticConfig, ThumbnailErrorKind,
};
use slint::Model;
use slint::platform::Key;

use super::*;
use crate::ViewerState;
use crate::chrome::AppChrome;
use crate::controllers::grid::GridController;
use crate::controllers::viewer::ViewerController;
use crate::event_bridge::EventBridge;
use crate::shell::{AppShell, ShellInit, with_shell};

fn library(item_count: usize) -> (CoreHandle, Receiver<CoreEvent>) {
    CoreHandle::start_synthetic(SyntheticConfig {
        item_count,
        ..SyntheticConfig::default()
    })
}

/// Starts the shell with a library that is still empty.
fn start() -> (AppWindow, Rc<RefCell<GridController>>) {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    setup(window, UiLocale::En)
}

pub(crate) fn setup(
    window: Rc<MinimalSoftwareWindow>,
    locale: UiLocale,
) -> (AppWindow, Rc<RefCell<GridController>>) {
    setup_with_settings(window, locale, None)
}

fn setup_with_settings(
    window: Rc<MinimalSoftwareWindow>,
    locale: UiLocale,
    settings: Option<crate::controllers::settings::SettingsController>,
) -> (AppWindow, Rc<RefCell<GridController>>) {
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().expect("window");
    window.set_size(LogicalSize::new(1160., 760.));
    let generation = Arc::new(AtomicU64::new(0));
    let grid = GridController::new(&ui, library(0).0, locale, generation.clone());
    let animations = albumen_core_api::settings::AnimationSetting::Reduced;
    let mut viewer = ViewerController::new(None);
    // Without an event loop, no decoded photo arrives.
    viewer.attach_worker(Arc::new(|_| {}));
    AppShell::install(
        &ui,
        ShellInit {
            grid: grid.clone(),
            bridge: EventBridge::new(generation),
            viewer,
            settings,
            chrome: AppChrome::attach(&ui, ThemeMode::Dark, animations, None, false, None, |_| {}),
            paths: None,
            exe_path: None,
            renderer: "software",
            locale,
        },
    );
    ui.show().expect("offscreen show");
    (ui, grid)
}

/// How many pictures the strip shows, and for how many of them there is room.
fn strip(ui: &AppWindow) -> (usize, usize) {
    let strip = ui.global::<ViewerState>().get_strip();
    let used: Vec<_> = strip.iter().filter(|item| item.valid).collect();
    (
        used.iter().filter(|item| item.has_image).count(),
        used.len(),
    )
}

/// Handles events until `done`, like the event loop does.
fn pump(events: &Receiver<CoreEvent>, done: impl Fn() -> bool) {
    while !done() {
        let event = events
            .recv_timeout(Duration::from_secs(10))
            .expect("another event");
        with_shell(|shell| shell.apply_core_events(vec![event]));
    }
}

#[test]
fn single_click_opens_and_modifier_starts_multi_selection() {
    let (ui, grid) = start();
    let (core, _events) = library(12);
    let _ = grid.borrow_mut().replace_library(core);
    with_shell(|s| s.apply_core_events(vec![CoreEvent::LibraryChanged]));
    {
        let mut g = grid.borrow_mut();
        assert_eq!(g.on_tile_clicked(0, false, false), Some(0));
        assert_eq!(g.on_tile_clicked(0, true, false), None);
        assert_eq!(g.on_tile_clicked(1, false, false), None);
        assert_eq!(g.selected_count(), 2);
        assert_eq!(g.on_tile_clicked(1, true, false), None);
        assert_eq!(g.selected_count(), 1);
        g.on_clear_selection();
        assert_eq!(g.on_tile_clicked(2, false, false), Some(2));
    }
    ui.hide().unwrap();
    AppShell::close();
}

/// Holds and lets go of Space, moves the pointer and tells what is shown.
struct Looking {
    window: Rc<MinimalSoftwareWindow>,
    ui: AppWindow,
    grid: Rc<RefCell<GridController>>,
}

impl Looking {
    fn new(photos: usize) -> Self {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let (ui, grid) = setup(window.clone(), UiLocale::En);
        // High enough for every photo that the tests go to.
        window.set_size(LogicalSize::new(1160., 1900.));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let (core, _events) = library(photos);
        let _ = grid.borrow_mut().replace_library(core);
        with_shell(|shell| shell.apply_core_events(vec![CoreEvent::LibraryChanged]));
        ui.global::<Library>().invoke_open_view(AppView::Timeline);
        render(&window, "before-quick-view");
        Self { window, ui, grid }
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

    fn repeat(&self) {
        self.event(WindowEvent::KeyPressRepeated {
            text: Key::Space.into(),
        });
    }

    fn let_go(&self) {
        self.event(WindowEvent::KeyReleased {
            text: Key::Space.into(),
        });
    }

    /// The middle of a tile, in the window.
    fn tile(&self, index: usize) -> LogicalPosition {
        let (x, y, w, h) = self.grid.borrow().item_screen_rect(index).unwrap();
        LogicalPosition::new(
            x + self.ui.get_sidebar_width() + w / 2.,
            y + self.ui.get_content_top() + h / 2.,
        )
    }

    fn point(&self, position: LogicalPosition) {
        self.event(WindowEvent::PointerMoved { position });
        advance(20);
    }

    /// The photo in the quick look.
    fn shown(&self) -> Option<String> {
        let state = self.ui.global::<ViewerState>();
        (state.get_open() && state.get_quick()).then(|| state.get_filename().into())
    }

    fn name(&self, index: usize) -> Option<String> {
        self.grid.borrow().item_filename(index)
    }

    fn below(&self, pointer: LogicalPosition) -> Option<usize> {
        let y = pointer.y - self.ui.get_content_top();
        let x = pointer.x - self.ui.get_sidebar_width();
        self.grid.borrow().item_at(x.into(), y.into())
    }
}

#[test]
fn space_shows_the_photo_below_the_pointer_while_it_is_held() {
    let look = Looking::new(24);
    let state = look.ui.global::<ViewerState>();
    look.grid.borrow_mut().on_tile_clicked(0, true, false);
    let position = look.tile(2);
    look.point(position);
    let leave = || {
        look.event(WindowEvent::WindowActiveChanged(false));
        advance(20);
        assert_eq!(look.shown(), None);
        look.event(WindowEvent::WindowActiveChanged(true));
        look.let_go();
    };
    let escape = || {
        press(&look.window, Key::Escape);
        // Space is still down and repeats, which does not bring it back. Nor does the pointer.
        look.repeat();
        look.point(look.tile(5));
        advance(200);
        assert_eq!(look.shown(), None);
        look.let_go();
        look.point(position);
    };
    let let_go = || look.let_go();
    let ways: [(&str, &dyn Fn()); 3] = [("release", &let_go), ("focus", &leave), ("esc", &escape)];
    for (way, end) in ways {
        look.hold();
        assert_eq!(look.shown(), look.name(2), "{way}: at once");
        look.repeat();
        advance(1_000);
        assert_eq!(look.shown(), look.name(2), "{way}: it stays while held");
        end();
        advance(500);
        assert!(!state.get_open(), "{way}");
        assert_eq!(look.grid.borrow().only_selected(), Some(0));
        assert_eq!(look.tile(2), position);
        // Again without a movement of the pointer. The preview had covered the tile.
        look.hold();
        assert_eq!(look.shown(), look.name(2), "{way}: a second time");
        look.let_go();
        assert_eq!(look.shown(), None);
    }
    // The photos scroll below a pointer that rests, and Space shows what is there now.
    look.grid.borrow_mut().on_scroll_by(400.);
    advance(500);
    let now = look.below(position).expect("another photo");
    assert_ne!(now, 2);
    look.hold();
    assert_eq!(look.shown(), look.name(now));
    look.let_go();
    look.grid.borrow_mut().on_scroll_by(-400.);
    advance(500);
    // The arrow keys go on from the photo that was used last, and Space shows that one. The
    // pointer still rests on another, and a mouse that is only touched does not count.
    press(&look.window, Key::RightArrow);
    let at = look.grid.borrow().focused_index();
    assert_ne!(at, 2);
    look.point(LogicalPosition::new(position.x + 3., position.y));
    look.hold();
    assert_eq!(look.shown(), look.name(at));
    look.let_go();
    look.point(LogicalPosition::new(position.x + 12., position.y));
    look.hold();
    assert_eq!(look.shown(), look.name(2), "the pointer moved last");
    look.let_go();
    assert_eq!(look.grid.borrow().only_selected(), Some(0));
    AppShell::close();
}

#[test]
fn a_held_space_follows_the_pointer_and_the_arrow_keys() {
    let look = Looking::new(24);
    // Next to the photos there is nothing to see, until the pointer comes to one.
    let beside = LogicalPosition::new(look.tile(0).x, look.ui.get_content_top() + 8.);
    look.point(beside);
    look.hold();
    advance(300);
    assert_eq!(look.shown(), None);
    look.repeat();
    look.point(look.tile(3));
    assert_eq!(look.shown(), look.name(3));
    // Others follow once the pointer stays on them, and what it only crosses is left out.
    look.point(look.tile(4));
    look.point(look.tile(5));
    assert_eq!(look.shown(), look.name(3));
    advance(60);
    assert_eq!(look.shown(), look.name(5));
    // Back before anything has changed.
    look.point(look.tile(6));
    look.point(look.tile(5));
    advance(100);
    assert_eq!(look.shown(), look.name(5));
    // The gap between two photos changes nothing.
    look.point(beside);
    advance(100);
    assert_eq!(look.shown(), look.name(5));
    press(&look.window, Key::RightArrow);
    assert_eq!(look.shown(), look.name(6));
    press(&look.window, Key::LeftArrow);
    press(&look.window, Key::LeftArrow);
    assert_eq!(look.shown(), look.name(4));
    // Moving onto the panel must not choose the photo underneath.
    advance(300);
    draw(&look.window);
    let center = LogicalPosition::new(580., 950.);
    assert_ne!(look.below(center), Some(4));
    look.point(center);
    advance(90);
    assert!(look.ui.global::<crate::Peek>().get_over_panel());
    assert_eq!(look.shown(), look.name(4));
    // These photos have no file, so there is nothing that a click could open.
    let place = look.tile(5);
    super::click(&look.window, place.x, place.y);
    assert_eq!(look.shown(), look.name(4));
    look.let_go();
    assert_eq!(look.shown(), None);
    look.point(look.tile(8));
    advance(500);
    assert_eq!(look.shown(), None, "nothing comes after letting go");
    assert_eq!(look.grid.borrow().selected_count(), 0);
    AppShell::close();
}

#[test]
fn a_click_or_enter_while_looking_opens_the_photo() {
    let dir = std::env::temp_dir().join(format!("albumen-look-{}", std::process::id()));
    let photos = dir.join("photos");
    std::fs::create_dir_all(&photos).expect("folder");
    let photos = photos.canonicalize().expect("a real folder");
    let picture = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/albumen-256.png");
    for index in 0..5 {
        std::fs::copy(picture, photos.join(format!("{index}.png"))).expect("photo");
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let (core, events) = CoreHandle::start_library(LibraryConfig {
        paths: EnginePaths::new(dir.join("data"), dir.join("cache")),
        folders: LibraryFolders {
            roots: vec![photos],
            auto_scan: AutoScanSetting::Startup,
            ..Default::default()
        },
    });
    let _ = grid.borrow_mut().replace_library(core);
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    pump(&events, || grid.borrow().item_count() == 5);
    render(&window, "folder");
    let look = Looking { window, ui, grid };
    let state = look.ui.global::<ViewerState>();
    for enter in [false, true] {
        look.point(look.tile(1));
        look.hold();
        assert_eq!(look.shown(), look.name(1));
        let from = look.tile(1);
        if enter {
            press(&look.window, Key::Return);
        } else {
            let button = PointerEventButton::Left;
            look.event(WindowEvent::PointerPressed {
                position: from,
                button,
            });
            // Space may be let go before the button is.
            look.let_go();
            look.event(WindowEvent::PointerReleased {
                position: from,
                button,
            });
        }
        assert!(state.get_open() && !state.get_quick(), "enter: {enter}");
        assert_eq!(Some(state.get_filename().to_string()), look.name(1));
        assert_eq!(state.get_position(), "2 / 5");
        assert!(state.get_has_prev() && state.get_has_next());
        assert!(
            state.get_source_w() > 200.,
            "it grows out of the quick look, not of {}",
            state.get_source_w()
        );
        // The key still repeats, and letting it go must not play, stop or close anything.
        look.repeat();
        look.let_go();
        advance(1_000);
        assert!(state.get_open() && !state.get_quick());
        press(&look.window, Key::RightArrow);
        assert_eq!(state.get_position(), "3 / 5");
        press(&look.window, Key::Escape);
        advance(1_000);
        assert!(!state.get_open());
        // It went back to the tile of the photo that was shown last.
        let tile = look.tile(2);
        assert!((state.get_source_x() + state.get_source_w() / 2. - tile.x).abs() < 1.);
    }
    AppShell::close();
    let _ = std::fs::remove_dir_all(dir);
}

/// Memory is given back soon after a page was left, but not that of the pictures one comes back to.
#[test]
fn the_timeline_is_complete_at_once_when_somebody_comes_back() {
    let dir = std::env::temp_dir().join(format!("albumen-return-{}", std::process::id()));
    let photos = dir.join("photos");
    let picture = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/albumen-256.png");
    for index in 0..6 {
        let album = photos.join(format!("album{}", index % 2));
        std::fs::create_dir_all(&album).expect("folder");
        std::fs::copy(picture, album.join(format!("{index}.png"))).expect("photo");
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    let (core, events) = CoreHandle::start_library(LibraryConfig {
        paths: EnginePaths::new(dir.join("data"), dir.join("cache")),
        folders: LibraryFolders {
            roots: vec![photos],
            auto_scan: AutoScanSetting::Startup,
            ..Default::default()
        },
    });
    let _ = grid.borrow_mut().replace_library(core);
    let library = ui.global::<Library>();
    library.invoke_open_view(AppView::Timeline);
    draw(&window);
    let pictures = || {
        let tiles = ui.global::<crate::GridState>().get_tiles();
        let shown = tiles.iter().filter(|tile| tile.valid && tile.has_image);
        shown.count()
    };
    let wait = || {
        for _ in 0..40 {
            advance(100);
            draw(&window);
        }
    };
    pump(&events, || pictures() == 6);
    library.invoke_open_view(AppView::Settings);
    wait();
    library.invoke_open_view(AppView::Timeline);
    assert_eq!(pictures(), 6, "from the settings");

    library.invoke_open_view(AppView::Albums);
    draw(&window);
    library.invoke_open_card(0);
    pump(&events, || {
        grid.borrow().item_count() == 3 && pictures() == 3
    });
    wait();
    library.invoke_open_view(AppView::Timeline);
    assert_eq!(
        (grid.borrow().item_count(), pictures()),
        (6, 6),
        "from an album"
    );

    // After a long time, they go after all.
    library.invoke_open_view(AppView::Settings);
    advance(3_000);
    advance(301_000);
    library.invoke_open_view(AppView::Timeline);
    assert_eq!(pictures(), 0);
    // The tiles stay out of sight until their pictures are there, and then come in as one.
    let state = ui.global::<crate::GridState>();
    assert!(state.get_loading());
    let blue = || {
        let frame = draw(&window);
        let is_blue = |p: &&Rgb8Pixel| p.b > 150 && p.r < 120;
        frame.as_slice().iter().filter(is_blue).count()
    };
    for _ in 0..12 {
        advance(16);
        assert!(blue() < 2_000, "an empty tile is seen");
    }
    pump(&events, || pictures() == 6);
    assert!(!state.get_loading());
    for _ in 0..30 {
        advance(16);
        draw(&window);
    }
    assert!(blue() > 10_000, "{}", blue());
    AppShell::close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cache_cancel_keeps_pixels_and_reopen_populates_the_same_grid() {
    use crate::{StoragePhase, StorageState};
    let dir = std::env::temp_dir().join(format!(
        "albumen-rebuild-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let photos = dir.join("photos");
    std::fs::create_dir(&photos).unwrap();
    let paths =
        albumen_core_api::paths::AppPaths::resolve(&dir.join("albumen"), Some(&dir), None).unwrap();
    paths.ensure_dirs().unwrap();
    for n in 0..5 {
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/assets/albumen-256.png"),
            photos.join(format!("{n}.png")),
        )
        .unwrap();
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    let pictures = || {
        ui.global::<crate::GridState>()
            .get_tiles()
            .iter()
            .filter(|tile| tile.valid && tile.has_image)
            .count()
    };
    for attempt in 0..3 {
        let mut folders = LibraryFolders {
            roots: vec![photos.clone()],
            auto_scan: AutoScanSetting::Off,
            ..Default::default()
        };
        if attempt < 2 {
            folders.rebuild_once();
        }
        let (core, events) = CoreHandle::start_library(LibraryConfig {
            paths: EnginePaths::new(paths.data_dir.clone(), paths.cache_dir.clone()),
            folders,
        });
        let _ = grid.borrow_mut().replace_library(core);
        draw(&window);
        pump(&events, || pictures() == 5);
        render(&window, &format!("rebuilt-grid-{attempt}"));
        if attempt == 0 {
            let storage = ui.global::<StorageState>();
            storage.set_phase(StoragePhase::AskClear);
            render(&window, "cancel-clear");
            press(&window, Key::Escape);
            advance(500);
            assert_eq!(storage.get_phase(), StoragePhase::None);
            assert_eq!(pictures(), 5);
            assert!(albumen_core_api::storage::cache_bytes(&paths) > 0);
            let (empty, _) = library(0);
            let old = grid.borrow_mut().replace_library(empty).unwrap();
            old.release();
            assert_eq!(pictures(), 0);
            assert!(albumen_core_api::storage::clear_cache(&paths).unwrap() > 0);
        } else if attempt == 1 {
            let (empty, _) = library(0);
            grid.borrow_mut().replace_library(empty).unwrap().release();
        }
    }
    AppShell::close();
    let _ = std::fs::remove_dir_all(dir);
}

/// After an update, all thumbnails are made again while somebody looks at them, and at times their
/// packs are written again.
#[test]
fn a_tile_keeps_its_picture_until_there_is_a_new_one() {
    let dir = std::env::temp_dir().join(format!("albumen-renew-{}", std::process::id()));
    let photos = dir.join("photos");
    std::fs::create_dir_all(&photos).expect("folder");
    let picture = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/albumen-256.png");
    for index in 0..5 {
        std::fs::copy(picture, photos.join(format!("{index}.png"))).expect("photo");
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    let paths = EnginePaths::new(dir.join("data"), dir.join("cache"));
    let (core, events) = CoreHandle::start_library(LibraryConfig {
        paths: paths.clone(),
        folders: LibraryFolders {
            roots: vec![photos],
            auto_scan: AutoScanSetting::Startup,
            ..Default::default()
        },
    });
    let _ = grid.borrow_mut().replace_library(core);
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    draw(&window);
    let pictures = || {
        let tiles = ui.global::<crate::GridState>().get_tiles();
        tiles
            .iter()
            .filter(|tile| tile.valid && tile.has_image)
            .count()
    };
    let index = std::cell::OnceCell::new();
    let places = || -> Vec<(i64, i64)> {
        let index =
            index.get_or_init(|| rusqlite::Connection::open(paths.index_db_path()).unwrap());
        let mut query = index
            .prepare("SELECT grid_offset, grid_stale FROM files ORDER BY id;")
            .unwrap();
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
        rows.unwrap().map(Result::unwrap).collect()
    };
    pump(&events, || pictures() == 5);
    let before = places();
    index
        .get()
        .unwrap()
        .execute_batch("UPDATE files SET grid_stale = 1;")
        .unwrap();
    grid.borrow()
        .send(CoreCommand::Rescan(ScanScope::default()));
    let mut renewed = 0;
    while renewed < 5 {
        let event = events.recv_timeout(Duration::from_secs(10)).expect("event");
        renewed += usize::from(matches!(event, CoreEvent::ThumbnailReady(_)));
        with_shell(|shell| shell.apply_core_events(vec![event]));
        assert_eq!(pictures(), 5, "no tile is ever empty");
    }
    let after = places();
    assert!(
        before
            .iter()
            .zip(&after)
            .all(|(old, new)| old.0 != new.0 && new.1 == 0)
    );
    drop(index);
    AppShell::close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn typing_keeps_space_until_the_pointer_goes_to_a_result() {
    let look = Looking::new(24);
    look.point(look.tile(2));
    look.ui.global::<Library>().set_view(AppView::Search);
    advance(50);
    for text in ["a", " ", "b"] {
        press(&look.window, text);
    }
    let search = look.ui.global::<SearchState>();
    assert_eq!(search.get_query(), "a b");
    assert_eq!(look.shown(), None);
    look.point(look.tile(3));
    look.hold();
    advance(100);
    assert_eq!(look.shown(), look.name(3));
    look.let_go();
    advance(100);
    assert_eq!(search.get_query(), "a b");
    press(&look.window, "c");
    assert_eq!(
        search.get_query(),
        "a bc",
        "the field has the keyboard again"
    );
    AppShell::close();
}

#[test]
fn a_look_ends_when_a_dialog_opens() {
    let look = Looking::new(24);
    look.point(look.tile(2));
    look.hold();
    assert!(look.shown().is_some());
    look.ui
        .global::<Library>()
        .set_dialog(LibraryDialog::Recycle);
    advance(100);
    assert_eq!(look.shown(), None);
    look.let_go();
    look.ui.global::<Library>().set_dialog(LibraryDialog::None);
    advance(300);
    assert_eq!(look.shown(), None);
    AppShell::close();
}

#[test]
fn the_settings_have_pictures_to_try_without_any_photo() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    window.set_size(LogicalSize::new(1400., 1400.));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let state = ui.global::<crate::SettingsState>();
    assert!(!state.get_has_sample());
    ui.global::<Library>().invoke_open_view(AppView::Settings);
    let strip = state.get_strip();
    assert!(state.get_has_sample() && strip.row_count() > 30);
    assert!(strip.iter().all(|item| item.valid && item.has_image));
    render(&window, "settings-sample");
    // Find the picture by going over the page.
    let look = Looking { window, ui, grid };
    let peek = look.ui.global::<crate::Peek>();
    let places = (300..1300)
        .step_by(12)
        .flat_map(|y| (260..1390).step_by(40).map(move |x| (x as f32, y as f32)));
    let mut places = places.map(|(x, y)| LogicalPosition::new(x, y));
    let on_picture = places.find(|&place| {
        look.event(WindowEvent::PointerMoved { position: place });
        peek.get_on_sample()
    });
    let on_picture = on_picture.expect("the picture to try");
    let viewer = look.ui.global::<ViewerState>();
    for _ in 0..2 {
        look.hold();
        assert!(viewer.get_open() && viewer.get_quick());
        assert!(viewer.get_has_preview() || viewer.get_has_image());
        // There is no file that a click could open.
        super::click(&look.window, on_picture.x, on_picture.y);
        assert!(viewer.get_open() && viewer.get_quick());
        look.let_go();
        assert!(!viewer.get_open());
        assert!((viewer.get_source_x()..).contains(&on_picture.x.min(viewer.get_source_x())));
    }
    // Once the pointer has left it, Space shows nothing, however soon.
    look.event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(on_picture.x, on_picture.y - 260.),
    });
    look.hold();
    advance(100);
    assert!(!viewer.get_open());
    look.let_go();
    look.ui.global::<Library>().invoke_go_back();
    assert!(!look.ui.global::<crate::SettingsState>().get_has_sample());
    AppShell::close();
}

/// Space shows what is in the album below the pointer, on the page and in the navigation.
#[test]
fn space_looks_into_the_album_below_the_pointer() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    window.set_size(LogicalSize::new(1200., 800.));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let pages = ui.global::<Library>();
    pages.invoke_open_view(AppView::Albums);
    let card = |name: &str| crate::CardItem {
        label: name.into(),
        ..Default::default()
    };
    let cards = ["One", "Two", "Three"].map(card);
    pages.set_cards(slint::ModelRc::new(slint::VecModel::from(cards.to_vec())));
    advance(500);
    super::draw(&window);
    let looks = Rc::new(RefCell::new(Vec::new()));
    let seen = looks.clone();
    let peek = ui.global::<crate::Peek>();
    peek.on_target(move |kind, _, index, x, y, w, h| {
        seen.borrow_mut().push((kind, index, x, y, w, h));
    });
    let look = Looking {
        window,
        ui: ui.clone_strong(),
        grid,
    };
    let position = LogicalPosition::new(560., 200.);
    look.point(position);
    look.hold();
    advance(20);
    let (kind, index, x, y, w, h) = looks.borrow_mut().pop().expect("a look");
    assert!(kind == crate::PeekKind::Card && index == 1, "{index}");
    assert!((x..x + w).contains(&position.x) && (y..y + h).contains(&position.y));
    // On to the next one, with Space still down.
    look.point(LogicalPosition::new(x + w + 60., position.y));
    advance(20);
    assert_eq!(looks.borrow_mut().pop().expect("the next").1, 2);
    look.let_go();
    // Off the albums, there is nothing to look into. The card that was left does not count.
    look.point(LogicalPosition::new(600., 700.));
    look.hold();
    advance(20);
    assert!(looks.borrow().is_empty());
    look.let_go();
    // An album was opened by a click, and its card is gone while the pointer was on it. What is
    // below the pointer now is a photo.
    look.point(position);
    let (core, _events) = library(24);
    let _ = look.grid.borrow_mut().replace_library(core);
    with_shell(|shell| shell.apply_core_events(vec![CoreEvent::LibraryChanged]));
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    render(&look.window, "album-opened");
    look.point(look.tile(1));
    look.hold();
    advance(50);
    assert_eq!(look.shown(), look.name(1));
    look.let_go();
    AppShell::close();
}

#[test]
fn a_picture_that_failed_is_asked_for_again() {
    let (ui, grid) = start();
    let (core, events) = library(500);
    let first = core.newest_items(1).remove(0).id;
    let _ = grid.borrow_mut().replace_library(core);
    with_shell(AppShell::show_newest_strip);
    let (_, wanted) = strip(&ui);

    // All pictures arrive but one, as if its thumbnail had not been made yet.
    let mut left = wanted;
    while left > 0 {
        let event = events.recv_timeout(Duration::from_secs(10)).expect("event");
        let event = match event {
            CoreEvent::ThumbnailReady(pixels) if pixels.generation == STRIP_GENERATION => {
                left -= 1;
                if pixels.item_id == first {
                    CoreEvent::ThumbnailFailed {
                        item_id: first,
                        generation: STRIP_GENERATION,
                        reason: ThumbnailErrorKind::IoError,
                    }
                } else {
                    CoreEvent::ThumbnailReady(pixels)
                }
            }
            other => other,
        };
        with_shell(|shell| shell.apply_core_events(vec![event]));
    }
    assert_eq!(strip(&ui), (wanted - 1, wanted));

    with_shell(AppShell::show_newest_strip);
    pump(&events, || strip(&ui).0 == wanted);
    AppShell::close();
}

/// Captures the real scanner, thumbnail workers and shell with synthetic media.
#[test]
#[ignore = "needs ALBUMEN_TEST_LIBRARY with a synthetic photos folder"]
fn populated_home() {
    use albumen_core_api::{
        CoreCommand, EnginePaths, LibraryConfig, LibraryEdit, LibraryFolders,
        settings::AutoScanSetting,
    };
    let base = PathBuf::from(std::env::var_os("ALBUMEN_TEST_LIBRARY").unwrap());
    let job = base.join(format!(
        "run-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&job).unwrap();
    let paths = EnginePaths::new(job.join("data"), job.join("cache"));
    let config = LibraryConfig {
        paths,
        folders: LibraryFolders {
            all_local_disks: false,
            roots: vec![base.join("photos")],
            auto_scan: AutoScanSetting::Startup,
            ..Default::default()
        },
    };
    let (mut core, events) = CoreHandle::start_library(config);
    let wait = |done: fn(&CoreEvent) -> bool| {
        loop {
            let e = events
                .recv_timeout(Duration::from_secs(30))
                .expect("library events");
            assert!(!matches!(e, CoreEvent::LibraryFailed));
            if done(&e) {
                break;
            }
        }
    };
    wait(|e| matches!(e, CoreEvent::ScanFinished { incomplete: false }));
    core.refresh();
    let ids = core.query_item_ids(0, 100);
    assert!(ids.len() >= 12);
    core.send(CoreCommand::Edit(LibraryEdit::SetFavorite {
        items: ids.iter().skip(1).step_by(4).copied().collect(),
        favorite: true,
    }));
    wait(|e| matches!(e, CoreEvent::EditFinished(_)));
    core.refresh();
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::ZhCn);
    slint::select_bundled_translation("zh_CN").unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::ZhCn);
    ui.global::<Metrics>().set_reduced_motion(true);
    window.set_size(LogicalSize::new(1320., 840.));
    let _ = grid.borrow_mut().replace_library(core);
    with_shell(|s| s.apply_core_events(vec![CoreEvent::LibraryChanged]));
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    draw(&window);
    advance(500);
    let loaded = || {
        ui.global::<crate::GridState>()
            .get_tiles()
            .iter()
            .filter(|t| t.valid && t.has_image)
            .count()
    };
    while let Ok(event) = events.recv_timeout(Duration::from_millis(1200)) {
        with_shell(|s| s.apply_core_events(vec![event]));
    }
    assert!(loaded() >= 12, "only {} thumbnails ready", loaded());
    for (dark, tag) in [
        (false, "Albumen-beta3-home-light"),
        (true, "Albumen-beta3-home-dark"),
    ] {
        ui.global::<Theme>().set_prefers_dark(dark);
        render(&window, tag);
    }
    AppShell::close();
}

#[test]
fn first_run_requires_confirmation_even_after_reopening_the_guide() {
    use crate::controllers::settings::SettingsController;
    use albumen_core_api::paths::AppPaths;
    let base = std::env::temp_dir().join(format!(
        "albumen-opt-in-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let photos = base.join("Pictures");
    std::fs::create_dir_all(&photos).unwrap();
    let paths = AppPaths {
        data_dir: base.join("data"),
        cache_dir: base.join("cache"),
        is_portable: true,
        custom_cache_active: false,
        unused_data: None,
    };
    let load = || SettingsController::load(base.join("albumen"), paths.clone());
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _grid) = setup_with_settings(window.clone(), UiLocale::ZhCn, Some(load()));
    let state = ui.global::<Library>();
    with_shell(|s| s.start_library(true));
    assert!(state.get_setup_open());
    assert!(!state.get_setup_drives() && !state.get_setup_hidden());
    with_shell(|s| s.pictures_found(None));
    state.invoke_finish_setup(true);
    assert!(state.get_setup_open());
    assert!(!paths.config_path().exists());
    state.invoke_finish_setup(false);
    assert!(!state.get_setup_open());
    assert!(!state.get_scan_active());
    assert!(!load().settings().all_local_disks_authorized);
    slint::select_bundled_translation("zh_CN").unwrap();
    chrome::apply_desktop_style(&ui, UiLocale::ZhCn);
    ui.global::<Metrics>().set_reduced_motion(true);
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    for (view, tag) in [
        (AppView::Timeline, "Albumen-disk-home"),
        (AppView::Albums, "Albumen-disk-albums"),
    ] {
        state.invoke_open_view(view);
        render(&window, tag);
        for y in (145..700).step_by(8) {
            if state.get_setup_open() {
                break;
            }
            click(&window, 704., y as f32);
        }
        assert!(state.get_setup_open(), "no consent on {tag}");
        assert!(!state.get_scan_active());
        assert!(!load().settings().all_local_disks_authorized);
        if view == AppView::Timeline {
            render(&window, "Albumen-disk-confirm");
        }
        state.invoke_finish_setup(false);
        assert!(!state.get_setup_open());
        assert!(!load().settings().all_local_disks_authorized);
        assert!(!paths.config_path().exists());
    }
    // Interrupt expansion, then open it fully. Check both desktop themes
    // with a resolved destination and an uncommitted privacy switch.
    ui.global::<Metrics>().set_reduced_motion(false);
    for dark in [false, true] {
        ui.global::<crate::Theme>().set_prefers_dark(dark);
        state.invoke_index_photos();
        with_shell(|s| s.pictures_found(Some(photos.clone())));
        render(&window, &format!("scope-pictures-{dark}"));
        state.set_setup_drives(true);
        draw(&window);
        advance(55);
        draw(&window);
        state.set_setup_drives(false);
        advance(30);
        draw(&window);
        state.set_setup_drives(true);
        render(&window, &format!("scope-drives-{dark}"));
        assert!(!state.get_setup_hidden());
        state.set_setup_hidden(true);
        state.invoke_finish_setup(false);
        assert!(!paths.config_path().exists());
    }
    let settings = ui.global::<crate::SettingsState>();
    settings.invoke_exclude_folder();
    assert!(settings.get_path_open() && settings.get_path_excludes());
    settings.set_path_input("relative".into());
    settings.invoke_dismiss_path();
    assert!(!settings.get_path_open() && !paths.config_path().exists());
    // No real disk access in this test. The synthetic shell has no engine paths.
    state.invoke_index_photos();
    with_shell(|s| s.pictures_found(Some(photos.clone())));
    state.invoke_finish_setup(true);
    assert_eq!(load().settings().library_roots, [photos]);
    assert!(load().settings().skip_hidden);
    assert!(!load().settings().scans_all_drives());
    ui.global::<crate::SettingsState>().invoke_remove_folder(0);
    assert!(load().settings().library_roots.is_empty());
    assert!(!state.get_setup_open());
    with_shell(|s| s.start_library(true));
    assert!(!state.get_setup_open());
    state.invoke_index_photos();
    state.set_setup_drives(true);
    state.set_setup_hidden(true);
    state.invoke_finish_setup(true);
    assert!(load().settings().scans_all_drives());
    assert!(!load().settings().skip_hidden);
    assert!(load().settings().all_local_disks_authorized);
    assert!(load().settings().library_roots.is_empty());
    assert!(!state.get_setup_open());
    AppShell::close();
    std::fs::remove_dir_all(base).unwrap();
}
