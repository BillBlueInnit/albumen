//! Looks at something for as long as Space is held. The window reports what the pointer or the
//! keyboard is at (`ui/peek.slint`), and this decides what is shown and when it changes.
#![forbid(unsafe_code)]

use std::cell::Cell;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(any(windows, test))]
mod inactive;

use albumen_core_api::model::FileId;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Timer, TimerMode};

use super::viewer::VIEWER_REACH;
use super::{AppShell, count_i32, with_shell};
use crate::controllers::viewer::SourceRect;
use crate::{AppWindow, Peek as PeekState, PeekKind};

/// Something else is shown once the pointer has stayed there for this long, so that what it only
/// crosses is neither decoded nor played.
const RESTS: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Photo(usize),
    Album { in_navigation: bool, index: i32 },
    Duplicate { group: i32, member: i32 },
    Sample,
}

#[derive(Default)]
pub(super) struct Peek {
    shown: Cell<Option<Target>>,
    next: Cell<Option<(Target, SourceRect)>>,
    /// Where a quick look goes back to.
    tile: Cell<Option<SourceRect>>,
    rest: Timer,
    #[cfg(windows)]
    inactive: inactive::Hover,
}

impl Peek {
    pub(super) fn take_tile(&self) -> Option<SourceRect> {
        self.tile.take()
    }

    pub(super) fn stop(&self) {
        self.rest.stop();
        self.next.set(None);
    }
}

impl AppShell {
    fn is_peeking(&self) -> bool {
        self.ui
            .upgrade()
            .is_some_and(|ui| ui.global::<PeekState>().get_held())
    }

    fn begin_peek(&self) {
        self.with_ui(|shell, ui| {
            shell.peek.stop();
            shell.peek.shown.set(None);
            shell.calm_grid();
            ui.global::<PeekState>().set_held(true);
        });
    }

    /// Whatever ends it, nothing may be left behind that could show something later.
    pub(super) fn end_peek(&self) {
        self.with_ui(|shell, ui| {
            shell.peek.stop();
            shell.peek.shown.set(None);
            ui.global::<PeekState>().set_held(false);
        });
        self.end_quick_view();
        self.end_look_into();
    }

    fn peek_at(&self, target: Target, tile: SourceRect) {
        if !self.is_peeking() {
            return;
        }
        if self.peek.shown.get() == Some(target) {
            return self.peek.stop();
        }
        self.peek.next.set(Some((target, tile)));
        if self.peek.shown.get().is_none() {
            return self.peek_now();
        }
        self.peek.rest.start(TimerMode::SingleShot, RESTS, || {
            with_shell(AppShell::peek_now);
        });
    }

    fn peek_now(&self) {
        self.peek.rest.stop();
        let Some((target, tile)) = self.peek.next.take().filter(|_| self.is_peeking()) else {
            return;
        };
        let is_there = match target {
            Target::Photo(index) => self.quick_view(index),
            Target::Duplicate { group, member } => self.look_at_duplicate(group, member, tile),
            Target::Sample => self.look_at_sample(tile),
            Target::Album {
                in_navigation,
                index,
            } => self.look_into(in_navigation, index, tile),
        };
        if is_there {
            // An album is looked into in another place than a photo. What was shown there leaves.
            match target {
                Target::Album { .. } => self.end_quick_view(),
                _ => self.end_look_into(),
            }
            self.peek.shown.set(Some(target));
            let tile = match target {
                Target::Photo(index) => self.ui.upgrade().and_then(|ui| self.tile_rect(&ui, index)),
                _ => Some(tile),
            };
            self.peek.tile.set(tile);
        }
    }

    fn step_peek(&self, dx: i32, dy: i32) {
        self.peek.stop();
        let Some(Target::Photo(index)) = self.peek.shown.get() else {
            return;
        };
        let next = self.grid.try_borrow_mut().ok().map(|mut grid| {
            grid.focus_item(index);
            grid.on_move_focus(dx, dy, false);
            grid.focused_index()
        });
        if let Some(next) = next.filter(|&next| next != index) {
            let target = Target::Photo(next);
            self.peek.next.set(Some((target, SourceRect::default())));
            self.peek_now();
        }
    }

    /// The photos that the viewer can go through from the one that is shown.
    fn photos_around(&self, index: usize) -> Vec<(FileId, PathBuf)> {
        let item = self.viewer_item();
        let Ok(grid) = self.grid.try_borrow() else {
            return Vec::new();
        };
        // The library may have changed since then, so the file counts and not its number.
        let index = item.and_then(|item| grid.index_of(item)).unwrap_or(index);
        grid.local_paths_around(index, VIEWER_REACH)
    }

    fn photos_of_group(&self, group: i32) -> Vec<(FileId, PathBuf)> {
        let members = self.dedupe.try_borrow().map(|d| d.members(group));
        let Ok(grid) = self.grid.try_borrow() else {
            return Vec::new();
        };
        let members = members.unwrap_or_default().into_iter();
        members
            .filter_map(|id| Some((id, grid.local_path_of(id)?)))
            .collect()
    }

    /// Goes from the look to the thing itself.
    fn expand_peek(&self, from: SourceRect) {
        let Some(shown) = self.peek.shown.get().filter(|_| self.is_peeking()) else {
            return;
        };
        let can_open = match shown {
            Target::Photo(_) | Target::Duplicate { .. } => self.can_expand(),
            Target::Album { .. } => true,
            Target::Sample => false,
        };
        if !can_open {
            return;
        }
        self.peek.stop();
        self.peek.shown.set(None);
        self.peek.tile.set(None);
        self.with_ui(|_, ui| ui.global::<PeekState>().set_held(false));
        match shown {
            Target::Photo(index) => {
                let others = self.photos_around(index);
                self.expand_quick_view(others, from);
            }
            Target::Duplicate { group, .. } => {
                self.expand_quick_view(self.photos_of_group(group), from);
            }
            Target::Album {
                in_navigation,
                index,
            } => {
                self.end_look_into();
                self.open_looked_into(in_navigation, index);
            }
            Target::Sample => {}
        }
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<PeekState>();
    let weak = ui.as_weak();
    state.on_who(move || {
        weak.upgrade().is_some_and(|ui| {
            let text = ui.global::<PeekState>().get_probe();
            let key = WindowEvent::KeyPressed { text };
            ui.window().dispatch_event_with_result(key).is_ok()
        })
    });
    state.on_cancel_switch(|| with_shell(|s| s.peek.stop()));
    #[cfg(windows)]
    inactive::wire(ui);
    state.on_begin(|| with_shell(AppShell::begin_peek));
    state.on_end(|| with_shell(AppShell::end_peek));
    state.on_photo(|index| {
        with_shell(|shell| {
            let focused = || {
                let grid = shell.grid.try_borrow().ok()?;
                (grid.item_count() > 0).then(|| grid.focused_index())
            };
            if let Some(index) = usize::try_from(index).ok().or_else(focused) {
                shell.peek_at(Target::Photo(index), SourceRect::default());
            }
        });
    });
    state.on_target(|kind, group, index, x, y, width, height| {
        let target = match kind {
            PeekKind::Card | PeekKind::Navigation => Target::Album {
                in_navigation: kind == PeekKind::Navigation,
                index,
            },
            PeekKind::Duplicate => Target::Duplicate {
                group,
                member: index,
            },
            PeekKind::Sample => Target::Sample,
        };
        let tile = SourceRect {
            x,
            y,
            width,
            height,
        };
        with_shell(|shell| shell.peek_at(target, tile));
    });
    state.on_step(|dx, dy| with_shell(|shell| shell.step_peek(dx, dy)));
    state.on_expand(|x, y, width, height| {
        let from = SourceRect {
            x,
            y,
            width,
            height,
        };
        with_shell(|shell| shell.expand_peek(from));
    });
    state.on_photo_at(|x, y| {
        let found = Cell::new(-1);
        with_shell(|shell| {
            if let Ok(grid) = shell.grid.try_borrow()
                && let Some(index) = grid.item_at(x.into(), y.into())
            {
                found.set(count_i32(index));
            }
        });
        found.get()
    });
}
