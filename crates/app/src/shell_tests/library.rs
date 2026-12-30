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
    platform::set_platform(Box::new(TestPlatform(window.clone()))).expect("software backend");
    let ui = AppWindow::new().expect("window");
    window.set_size(LogicalSize::new(1160., 760.));
    let generation = Arc::new(AtomicU64::new(0));
    let grid = GridController::new(&ui, library(0).0, UiLocale::En, generation.clone());
    let animations = albumen_core_api::settings::AnimationSetting::Reduced;
    AppShell::install(
        &ui,
        ShellInit {
            grid: grid.clone(),
            bridge: EventBridge::new(generation),
            viewer: ViewerController::new(None),
            settings: None,
            chrome: AppChrome::attach(&ui, ThemeMode::Dark, animations, None, false, None, |_| {}),
            paths: None,
            exe_path: None,
            renderer: "software",
            locale: UiLocale::En,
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
