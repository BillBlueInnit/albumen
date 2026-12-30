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
fn the_settings_show_a_strip_as_soon_as_there_are_photos() {
    let (ui, grid) = start();
    let state = ui.global::<ViewerState>();
    ui.global::<Library>().invoke_open_view(AppView::Settings);
    assert!(!state.get_has_strip(), "nothing to show yet");

    // The first photos are found while the settings are open.
    let (core, events) = library(500);
    let _ = grid.borrow_mut().replace_library(core);
    with_shell(|shell| shell.apply_core_events(vec![CoreEvent::LibraryChanged]));
    assert!(state.get_has_strip());
    let (_, wanted) = strip(&ui);
    assert!(wanted > 30, "{wanted}");
    pump(&events, || strip(&ui).0 == wanted);

    // The page before does not matter, and neither does an empty one.
    ui.global::<Library>().invoke_open_view(AppView::Favorites);
    assert_eq!(
        grid.borrow().item_count(),
        500,
        "synthetic, so not filtered"
    );
    ui.global::<Library>().invoke_go_back();
    assert_eq!(ui.global::<Library>().get_view(), AppView::Settings);
    assert_eq!(strip(&ui), (wanted, wanted));
    AppShell::close();
}

#[test]
fn a_picture_that_failed_is_asked_for_again() {
    let (ui, grid) = start();
    let (core, events) = library(500);
    let first = core.newest_items(1).remove(0).id;
    let _ = grid.borrow_mut().replace_library(core);
    ui.global::<Library>().invoke_open_view(AppView::Settings);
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

    with_shell(|shell| shell.apply_core_events(vec![CoreEvent::LibraryChanged]));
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
