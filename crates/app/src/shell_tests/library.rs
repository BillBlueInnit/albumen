//! The whole shell with a made-up library, without folders or databases.
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::Receiver;

use albumen_core_api::appearance::ThemeMode;
use albumen_core_api::{
    CoreEvent, CoreHandle, STRIP_GENERATION, SyntheticConfig, ThumbnailErrorKind,
};
use slint::Model;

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
fn start() -> (AppWindow, Rc<std::cell::RefCell<GridController>>) {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    setup(window, UiLocale::En)
}

pub(crate) fn setup(
    window: Rc<MinimalSoftwareWindow>,
    locale: UiLocale,
) -> (AppWindow, Rc<std::cell::RefCell<GridController>>) {
    setup_with_settings(window, locale, None)
}

fn setup_with_settings(
    window: Rc<MinimalSoftwareWindow>,
    locale: UiLocale,
    settings: Option<crate::controllers::settings::SettingsController>,
) -> (AppWindow, Rc<std::cell::RefCell<GridController>>) {
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().expect("window");
    window.set_size(LogicalSize::new(1160., 760.));
    let generation = Arc::new(AtomicU64::new(0));
    let grid = GridController::new(&ui, library(0).0, locale, generation.clone());
    let animations = albumen_core_api::settings::AnimationSetting::Reduced;
    AppShell::install(
        &ui,
        ShellInit {
            grid: grid.clone(),
            bridge: EventBridge::new(generation),
            viewer: ViewerController::new(None),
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

#[test]
fn space_shows_the_hovered_tile_while_it_is_held() {
    use slint::platform::Key;
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, grid) = setup(window.clone(), UiLocale::En);
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let (core, _events) = library(24);
    let _ = grid.borrow_mut().replace_library(core);
    with_shell(|shell| shell.apply_core_events(vec![CoreEvent::LibraryChanged]));
    ui.global::<Library>().invoke_open_view(AppView::Timeline);
    render(&window, "before-quick-view");
    grid.borrow_mut().on_tile_clicked(0, true, false);
    let (x, y, w, h) = grid.borrow().item_screen_rect(2).unwrap();
    let position = LogicalPosition::new(
        x + ui.get_sidebar_width() + w / 2.,
        y + ui.get_content_top() + h / 2.,
    );
    window.dispatch_event(WindowEvent::PointerMoved { position });
    advance(20);
    let state = ui.global::<ViewerState>();
    let hold = || {
        window.dispatch_event(WindowEvent::KeyPressed {
            text: Key::Space.into(),
        });
        platform::update_timers_and_animations();
    };
    let let_go = || {
        window.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Space.into(),
        });
        platform::update_timers_and_animations();
    };
    let leave = || {
        window.dispatch_event(WindowEvent::WindowActiveChanged(false));
        advance(20);
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let_go();
    };
    let escape = || {
        press(&window, Key::Escape);
        // Space is still down and repeats, which does not bring it back.
        window.dispatch_event(WindowEvent::KeyPressRepeated {
            text: Key::Space.into(),
        });
        advance(20);
        assert!(!state.get_open());
        let_go();
    };
    let ways: [(&str, &dyn Fn()); 3] = [("release", &let_go), ("focus", &leave), ("esc", &escape)];
    for (way, end) in ways {
        hold();
        advance(100);
        assert!(state.get_open() && state.get_quick(), "{way}");
        assert_eq!(
            state.get_filename(),
            grid.borrow().item_filename(2).unwrap().as_str()
        );
        window.dispatch_event(WindowEvent::KeyPressRepeated {
            text: Key::Space.into(),
        });
        advance(1_000);
        assert!(state.get_open(), "{way}: it stays while Space is held");
        end();
        advance(500);
        assert!(!state.get_open(), "{way}");
        assert_eq!(grid.borrow().only_selected(), Some(0));
        assert_eq!(grid.borrow().item_screen_rect(2), Some((x, y, w, h)));
        window.dispatch_event(WindowEvent::PointerMoved { position });
        advance(20);
    }
    // Let go at once, before the preview could take the keyboard.
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Space.into(),
    });
    advance(500);
    assert!(!state.get_open(), "a short press leaves nothing behind");
    // The photos scroll below a pointer that rests, and Space shows what is there now.
    let below = |pointer: LogicalPosition| {
        let grid = grid.borrow();
        let y = pointer.y - ui.get_content_top();
        grid.item_at((pointer.x - ui.get_sidebar_width()).into(), y.into())
    };
    assert_eq!(below(position), Some(2));
    let before = grid.borrow().scrolled_to();
    grid.borrow_mut().on_scroll_by(400.);
    advance(500);
    let now = below(position).expect("another photo");
    assert_ne!(now, 2);
    hold();
    advance(100);
    let name = grid.borrow().item_filename(now).unwrap();
    assert_eq!(state.get_filename(), name.as_str());
    let_go();
    advance(500);
    grid.borrow_mut().on_scroll_by(before - 400.);
    advance(500);
    // The arrow keys go on from the photo that was used last, and Space shows that one. The
    // pointer still rests on another. Nothing is selected by it.
    press(&window, Key::RightArrow);
    let at = grid.borrow().focused_index();
    assert_ne!(at, 2);
    hold();
    advance(100);
    let name = grid.borrow().item_filename(at).unwrap();
    assert_eq!(state.get_filename(), name.as_str());
    let_go();
    advance(500);
    assert!(!state.get_open());
    assert_eq!(grid.borrow().only_selected(), Some(0));
    let nudged = LogicalPosition::new(position.x + 3., position.y);
    window.dispatch_event(WindowEvent::PointerMoved { position: nudged });
    hold();
    advance(100);
    let name = grid.borrow().item_filename(2).unwrap();
    assert_eq!(
        state.get_filename(),
        name.as_str(),
        "the pointer moved last"
    );
    let_go();
    advance(500);
    AppShell::close();
}

#[test]
fn the_settings_have_pictures_to_try_without_any_photo() {
    let (ui, _) = start();
    let state = ui.global::<crate::SettingsState>();
    assert!(!state.get_has_sample());
    ui.global::<Library>().invoke_open_view(AppView::Settings);
    let strip = state.get_strip();
    assert!(state.get_has_sample() && strip.row_count() > 30);
    assert!(strip.iter().all(|item| item.valid && item.has_image));
    state.invoke_look_at_sample(300., 200., 128., 128.);
    let viewer = ui.global::<ViewerState>();
    assert!(viewer.get_open() && viewer.get_quick());
    assert!(viewer.get_has_preview() || viewer.get_has_image());
    state.invoke_end_look();
    assert!(!viewer.get_open());
    assert_eq!(
        viewer.get_source_x(),
        300.,
        "it goes back to where it came from"
    );
    ui.global::<Library>().invoke_go_back();
    assert!(!state.get_has_sample(), "nothing is kept");
    AppShell::close();
}

/// Space shows what is in the album below the pointer, on the page and in the navigation.
#[test]
fn space_looks_into_the_album_below_the_pointer() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ui, _) = setup(window.clone(), UiLocale::En);
    window.set_size(LogicalSize::new(1200., 800.));
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let library = ui.global::<Library>();
    library.invoke_open_view(AppView::Albums);
    let card = |name: &str| crate::CardItem {
        label: name.into(),
        ..Default::default()
    };
    let cards = ["One", "Two", "Three"].map(card);
    library.set_cards(slint::ModelRc::new(slint::VecModel::from(cards.to_vec())));
    advance(500);
    super::draw(&window);
    let looks = Rc::new(RefCell::new(Vec::new()));
    let seen = looks.clone();
    let look = ui.global::<crate::AlbumLook>();
    look.on_look(move |navigation, index, x, y, w, h| {
        seen.borrow_mut().push((navigation, index, x, y, w, h));
    });
    let space = |down: bool| {
        let text = slint::platform::Key::Space.into();
        window.dispatch_event(if down {
            WindowEvent::KeyPressed { text }
        } else {
            WindowEvent::KeyReleased { text }
        });
        advance(20);
    };
    let position = LogicalPosition::new(560., 200.);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    advance(20);
    space(true);
    space(false);
    let (navigation, index, x, y, w, h) = looks.borrow_mut().pop().expect("a look");
    assert!(!navigation && index == 1, "{index}");
    assert!((x..x + w).contains(&position.x) && (y..y + h).contains(&position.y));
    // Off the albums, there is nothing to look into.
    let position = LogicalPosition::new(600., 700.);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    advance(20);
    space(true);
    space(false);
    assert!(looks.borrow().is_empty());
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
    // No real disk access in this test. The synthetic shell has no engine paths.
    state.invoke_index_photos();
    state.invoke_finish_setup(true);
    assert!(load().settings().all_local_disks_authorized);
    assert!(load().settings().library_roots.is_empty());
    assert!(!state.get_setup_open());
    AppShell::close();
    std::fs::remove_dir_all(base).unwrap();
}
