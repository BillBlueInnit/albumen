//! Quick viewer: opening, navigation, zoom and the transition back to the grid.
#![forbid(unsafe_code)]

mod gestures;
pub(super) use gestures::Gestures;
use gestures::{Input, Release};
#[cfg(test)]
mod navigation_tests;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use albumen_core_api::editor::histogram;
use albumen_core_api::model::FileId;
use albumen_core_api::playback::Movie;
use albumen_core_api::pointer::{fingers_on_touchpad, scroll_source};
use albumen_core_api::shell_integration::open_with_another_app;
use albumen_core_api::viewer::{ViewerError, is_video};
use albumen_core_api::{LibraryEdit, ScanScope};
use slint::{
    ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode,
};

use super::{AppShell, on_ui, with_shell};
use crate::controllers::metadata::PendingMetaAction;
use crate::controllers::viewer::{
    NavigateAction, Pace, SourceRect, ViewerController, WorkerDoneCallback, WorkerJobKind,
    WorkerResult, format_viewer_error,
};
use crate::format::UiLocale;
use crate::{AppWindow, Metrics, Theme, ViewerState};

/// Longer than the closing spring takes to settle (`Motion.spatial`).
const EXIT_CLEAR_MS: u64 = 450;
/// Photos that follow each other sooner than this pass by and are not decoded.
const SKIM_GAP: Duration = Duration::from_millis(250);
/// How long a photo has to stay before it is decoded after all.
const SETTLE_AFTER: Duration = Duration::from_millis(120);
/// How long a photo has to be shown as a whole before the pixels for a closer look go.
const REDUCE_AFTER: Duration = Duration::from_secs(4);
/// Photos before and after the open one that the arrow keys can reach.
pub(super) const VIEWER_REACH: usize = 2_000;

/// Callback for the decode worker, which starts before the shell exists.
pub(crate) fn decode_done() -> WorkerDoneCallback {
    on_ui(AppShell::viewer_done)
}

/// Viewer state copied out of the controller before any Slint setter runs.
struct ViewerSnapshot {
    source_rect: SourceRect,
    filename: String,
    position_label: String,
    has_prev: bool,
    has_next: bool,
    info_open: bool,
    image_rect: (f32, f32, f32, f32),
    zoom_label: String,
    detail: Option<(Image, [f32; 4])>,
}

impl ViewerSnapshot {
    fn new(viewer: &ViewerController) -> Self {
        let filename = viewer
            .current_path()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let count = viewer.sibling_count();
        let position_label = if count > 0 {
            format!("{} / {count}", viewer.current_index() + 1)
        } else {
            String::new()
        };
        let viewport = viewer.viewport();
        let (x, y, w, h) = viewport.image_rect();
        Self {
            detail: viewer.detail().map(|(d, image)| {
                let [x, y, w, h] = d.rect;
                let (iw, ih) = (viewport.image_width as f32, viewport.image_height as f32);
                (
                    image,
                    [x as f32 / iw, y as f32 / ih, w as f32 / iw, h as f32 / ih],
                )
            }),
            source_rect: viewer.source_rect(),
            filename,
            position_label,
            has_prev: viewer.current_index() > 0,
            has_next: viewer.current_index() + 1 < count,
            info_open: viewer.info_open(),
            image_rect: (x as f32, y as f32, w as f32, h as f32),
            zoom_label: if viewport.image_width > 0.0 {
                format!("{:.0}%", viewport.scale() * 100.0)
            } else {
                String::new()
            },
        }
    }

    fn push(&self, ui: &AppWindow) {
        push_source_rect(ui, self.source_rect);
        let state = ui.global::<ViewerState>();
        if let Some((image, [x, y, w, h])) = &self.detail {
            state.set_detail(image.clone());
            state.set_detail_x(*x);
            state.set_detail_y(*y);
            state.set_detail_w(*w);
            state.set_detail_h(*h);
        } else {
            state.set_detail_w(0.);
            state.set_detail(Image::default());
        }
        state.set_filename(self.filename.as_str().into());
        state.set_position(self.position_label.as_str().into());
        state.set_has_prev(self.has_prev);
        state.set_has_next(self.has_next);
        state.set_info_open(self.info_open);
        state.set_image_x(self.image_rect.0);
        state.set_image_y(self.image_rect.1);
        state.set_image_w(self.image_rect.2);
        state.set_image_h(self.image_rect.3);
        state.set_zoom_label(self.zoom_label.as_str().into());
    }

    fn push_result(&self, ui: &AppWindow, result: Result<Image, ViewerError>, locale: UiLocale) {
        self.push(ui);
        let state = ui.global::<ViewerState>();
        match result {
            Ok(image) => {
                state.set_image(image);
                state.set_has_image(true);
                state.set_status(SharedString::default());
                if state.get_info_open() && !state.get_quick() {
                    draw_histogram(ui);
                } else {
                    // The one of another photo must not be there when the panel opens.
                    ui.global::<crate::MetaState>()
                        .set_plot(crate::Plot::default());
                }
            }
            Err(err) => {
                clear_image(ui);
                state.set_status(format_viewer_error(locale, &err).into());
            }
        }
        state.set_open(true);
    }
}

/// Works out how bright the open photo is. Looking at its pixels takes longer than a frame, so a
/// thread of its own does that. Until it is done, what is shown stays.
fn draw_histogram(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    if !state.get_has_image() || state.get_is_video() {
        return;
    }
    // The decoder writes this kind of pixels, so they are shared and not copied.
    let Some(pixels) = state.get_image().to_rgba8_premultiplied() else {
        return;
    };
    let look = move || {
        let plot = super::editor::plot(histogram(pixels.as_bytes()).as_ref());
        (pixels, plot)
    };
    drop(super::start_task(
        "albumen-histogram",
        look,
        |shell, (pixels, plot)| shell.histogram_drawn(&pixels, plot),
    ));
}

pub(super) fn push_source_rect(ui: &AppWindow, rect: SourceRect) {
    let state = ui.global::<ViewerState>();
    state.set_source_x(rect.x);
    state.set_source_y(rect.y);
    state.set_source_w(rect.width);
    state.set_source_h(rect.height);
}

pub(super) fn clear_image(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.set_detail_w(0.);
    state.set_detail(Image::default());
    state.set_has_image(false);
    state.set_image(Image::default());
    set_preview(ui, None);
}

/// What was open before the next photo, exactly as it was shown.
pub(crate) struct Leaving(Option<(Image, SourceRect)>, slint::LogicalSize);

impl Leaving {
    pub(crate) fn of(ui: &AppWindow) -> Self {
        let state = ui.global::<ViewerState>();
        let window = ui.window().size().to_logical(ui.window().scale_factor());
        let image = if state.get_live_playing() && state.get_has_live_frame() {
            state.get_live_frame()
        } else if state.get_has_image() {
            state.get_image()
        } else {
            state.get_preview()
        };
        let size = image.size();
        // A video that cannot be played shows words and no picture.
        let shows_words = state.get_is_video() && state.get_failed();
        if size.width == 0 || size.height == 0 || shows_words {
            return Self(None, window);
        }
        let rect = if state.get_is_video() {
            let (w, h) = (size.width as f32, size.height as f32);
            let scale = (window.width / w).min(window.height / h);
            let (width, height) = (w * scale, h * scale);
            SourceRect {
                x: (window.width - width) / 2.,
                y: (window.height - height) / 2.,
                width,
                height,
            }
        } else {
            // Where it is on the way to another size, and not where it would have ended.
            let place = ui.get_photo_place();
            SourceRect {
                x: place.x,
                y: place.y,
                width: place.width,
                height: place.height,
            }
        };
        Self(Some((image, rect)), window)
    }

    /// The photo that is open now pushes it out. It comes from the right if `by` is positive.
    pub(crate) fn push_out(self, ui: &AppWindow, by: isize) {
        if by == 0 || ui.global::<Metrics>().get_reduced_motion() {
            return stand_still(ui);
        }
        let state = ui.global::<ViewerState>();
        let way = if by > 0 { 1. } else { -1. };
        // Bound a burst to one moving pair. Keep the dominant outgoing layer
        // and retarget the incoming edge instead of queuing another screen.
        if state.get_has_leaving() && (self.0.is_none() || ui.get_page_offset() * way > 0.5) {
            return;
        }
        if state.get_has_leaving() && ui.get_page_offset() * way > 0. {
            state.set_trailing_page(state.get_leaving());
            state.set_trailing_place(crate::PhotoPlace {
                x: state.get_leaving_x(),
                y: state.get_leaving_y(),
                width: state.get_leaving_w(),
                height: state.get_leaving_h(),
            });
        }
        state.set_has_leaving(self.0.is_some());
        if let Some((image, rect)) = self.0 {
            state.set_leaving(image);
            state.set_leaving_x(rect.x);
            state.set_leaving_y(rect.y);
            state.set_leaving_w(rect.width);
            state.set_leaving_h(rect.height);
            state.set_leaving_room_w(self.1.width);
            state.set_leaving_room_h(self.1.height);
        }
        state.set_page_way(way);
        state.set_page_moves(true);
        state.set_page(state.get_page() + way);
    }
}

/// The open photo is in its place at once, and nothing is left of the one before.
fn stand_still(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.set_page_moves(false);
    // A spring that is still moving ends only with another target.
    state.set_page(state.get_page() + 1.);
    forget_leaving(ui);
}

fn forget_leaving(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    if state.get_has_leaving() {
        state.set_has_leaving(false);
        state.set_leaving(Image::default());
        state.set_trailing_page(Image::default());
    }
}

/// Paging through many photos quickly.
#[derive(Default)]
pub(super) struct Skim {
    last_step: Cell<Option<Instant>>,
    settle: Timer,
}

impl Skim {
    pub(super) fn stop(&self) {
        self.last_step.set(None);
        self.settle.stop();
    }
}

/// Shows a better thumbnail of the open photo, unless the photo itself is there.
pub(super) fn show_stand_in(ui: &AppWindow, image: &Image) {
    let state = ui.global::<ViewerState>();
    if state.get_open() && !state.get_has_image() && !state.get_is_video() {
        set_preview(ui, Some(image.clone()));
    }
}

/// Thumbnail shown in place of the photo until it is decoded.
pub(super) fn set_preview(ui: &AppWindow, preview: Option<Image>) {
    let state = ui.global::<ViewerState>();
    state.set_has_preview(preview.is_some());
    state.set_preview(preview.unwrap_or_default());
}

/// What the timeline already knows about a photo when the user opens it.
#[derive(Default)]
struct OpenHint {
    quick: bool,
    /// Photos to go through, with their IDs in the library. Without any, the viewer
    /// goes through the folder of the file.
    around: Vec<(FileId, PathBuf)>,
    tile: SourceRect,
    size: Option<(u32, u32)>,
    preview: Option<Image>,
}

impl AppShell {
    /// Shows the photo decoded before the window and databases existed.
    pub(crate) fn show_startup_photo(&self, result: Result<Image, ViewerError>) {
        self.with_ui(|shell, ui| {
            let snapshot = ViewerSnapshot::new(&shell.viewer.borrow());
            snapshot.push_result(ui, result, shell.locale.get());
            if let Some(path) = shell.viewer.borrow().current_path() {
                shell.check_suggestion(ui, path);
            }
        });
    }

    fn loading_text(&self) -> SharedString {
        self.locale.get().pick("Loading…", "正在加载…").into()
    }

    /// Where tile `index` currently is on screen, in window coordinates.
    pub(super) fn tile_rect(&self, ui: &AppWindow, index: usize) -> Option<SourceRect> {
        let (x, y, width, height) = self.grid.try_borrow().ok()?.item_screen_rect(index)?;
        Some(SourceRect {
            x: x + ui.get_sidebar_width(),
            y: y + ui.get_content_top(),
            width,
            height,
        })
    }

    /// Whether the quick look shows a file that can be opened, and not only its picture.
    pub(super) fn can_expand(&self) -> bool {
        self.viewer.borrow().is_open() && !self.is_viewing()
    }

    /// Whether the full viewer is open, which a quick look must not replace.
    fn is_viewing(&self) -> bool {
        let is_quick = |ui: AppWindow| ui.global::<ViewerState>().get_quick();
        self.viewer.borrow().is_open() && !self.ui.upgrade().is_some_and(is_quick)
    }

    /// Returns whether there is something to see.
    pub(super) fn quick_view(&self, index: usize) -> bool {
        if self.is_viewing() {
            return false;
        }
        if let Ok(mut grid) = self.grid.try_borrow_mut() {
            grid.on_scroll_by(0.);
        }
        self.open_tile(index, true)
    }

    pub(super) fn look_at_duplicate(&self, group: i32, member: i32, tile: SourceRect) -> bool {
        let id = usize::try_from(member).ok().and_then(|member| {
            self.dedupe
                .try_borrow()
                .ok()?
                .members(group)
                .get(member)
                .copied()
        });
        let found = id.and_then(|id| {
            let grid = self.grid.try_borrow().ok()?;
            let item = grid.library_item(id)?;
            let size = (item.width > 0 && item.height > 0).then_some((item.width, item.height));
            Some((id, grid.local_path_of(id)?, size, grid.cached_thumbnail(id)))
        });
        let Some((id, path, size, preview)) = found.filter(|_| !self.is_viewing()) else {
            return false;
        };
        let hint = OpenHint {
            quick: true,
            around: vec![(id, path.clone())],
            tile,
            size,
            preview: preview.or_else(|| self.duplicate_picture(id)),
        };
        self.open_with_hint(path, hint);
        true
    }

    /// Goes from a quick look to the full viewer. What is shown stays and grows from where it
    /// is. The others to go through come from the grid around `index`, or from the group of
    /// the duplicate.
    pub(super) fn expand_quick_view(&self, others: Vec<(FileId, PathBuf)>, from: SourceRect) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let state = ui.global::<ViewerState>();
        let (snapshot, path) = {
            let Ok(mut viewer) = self.viewer.try_borrow_mut() else {
                return;
            };
            let Some(path) = viewer.current_path().map(Path::to_path_buf) else {
                return;
            };
            viewer.surround(others.iter().map(|(_, path)| path.clone()).collect(), from);
            (ViewerSnapshot::new(&viewer), path)
        };
        self.viewer_items
            .replace(others.into_iter().map(|(id, path)| (path, id)).collect());
        self.strip.start_over();
        state.set_animate_zoom(false);
        state.set_quick(false);
        snapshot.push(&ui);
        self.sync_client_areas(&ui);
        self.settle_on(&ui, &path);
        if state.get_info_open() {
            draw_histogram(&ui);
        }
    }

    /// The user may have gone on to another photo meanwhile, which has one of its own.
    fn histogram_drawn(&self, pixels: &SharedPixelBuffer<Rgba8Pixel>, plot: crate::Plot) {
        self.with_ui(|_, ui| {
            let shown = ui.global::<ViewerState>().get_image();
            let shown = shown.to_rgba8_premultiplied();
            if shown.is_some_and(|shown| shown.as_bytes().as_ptr() == pixels.as_bytes().as_ptr()) {
                ui.global::<crate::MetaState>().set_plot(plot);
            }
        });
    }

    /// Space was let go. Anything else that is open stays. Edits in the panel next to the library
    /// belong to another photo, so they do not keep it open.
    pub(super) fn end_quick_view(&self) {
        let is_quick = |ui: AppWindow| {
            let state = ui.global::<ViewerState>();
            state.get_open() && state.get_quick()
        };
        if self.ui.upgrade().is_some_and(is_quick) {
            self.close_viewer_unchecked();
        }
    }

    pub(super) fn open_grid_item(&self, index: usize) {
        let _ = self.open_tile(index, false);
    }

    /// Returns whether there is something to see.
    fn open_tile(&self, index: usize, quick: bool) -> bool {
        let Some(ui) = self.ui.upgrade() else {
            return false;
        };
        let rect = self.tile_rect(&ui, index).unwrap_or_default();
        let Ok(grid) = self.grid.try_borrow() else {
            return false;
        };
        let Some(filename) = grid.item_filename(index) else {
            return false;
        };
        let (indexed, path) = (grid.is_library(), grid.local_path(index));
        let preview = grid.thumbnail(index);
        let hint = OpenHint {
            quick,
            around: grid.local_paths_around(index, if quick { 0 } else { VIEWER_REACH }),
            tile: rect,
            // Only the proportions matter here, and the thumbnail has the same ones.
            size: grid.item_size(index).or_else(|| {
                let size = preview.as_ref()?.size();
                Some((size.width, size.height))
            }),
            preview,
        };
        drop(grid);
        let unavailable = self.locale.get().pick(
            "This item isn’t available on this computer",
            "当前无法在本地打开",
        );
        if indexed {
            if let Some(path) = path {
                self.open_with_hint(path, hint);
                return true;
            }
            // A quick look still shows the picture that is known of it.
            if !quick || hint.preview.is_none() {
                self.set_status(unavailable);
                return false;
            }
        }
        self.viewer_clear_timer.stop();
        self.video.close(&ui);
        self.leave_folder();
        self.viewer_items.borrow_mut().clear();
        // There is no file. The one that a quick look has shown before must not stand in for it.
        if let Ok(mut viewer) = self.viewer.try_borrow_mut() {
            viewer.close(Some(rect));
        }
        ui.global::<ViewerState>().set_is_live(false);
        push_source_rect(&ui, rect);
        clear_image(&ui);
        let state = ui.global::<ViewerState>();
        state.set_quick(quick);
        state.set_filename(filename.into());
        state.set_position(SharedString::default());
        state.set_in_library(false);
        set_preview(&ui, hint.preview.filter(|_| indexed));
        let synthetic = self.locale.get().pick(
            "Synthetic preview (no file on disk)",
            "合成预览（无本地文件）",
        );
        state.set_status(if indexed { unavailable } else { synthetic }.into());
        state.set_open(true);
        self.sync_client_areas(&ui);
        self.update_metadata(|m| m.clear_target(""));
        true
    }

    /// Opens a file and decodes it on the viewer worker.
    pub(crate) fn open_path(&self, path: PathBuf) {
        // Finder may deliver an Open event after the first window appeared.
        self.with_ui(|s, ui| {
            let library = ui.global::<crate::Library>();
            if ui.global::<crate::SettingsState>().get_path_open() {
                ui.global::<crate::SettingsState>().invoke_dismiss_path();
            }
            if library.get_setup_open() {
                library.set_setup_open(false);
                s.index_candidate.take();
                s.picking_folder.set(false);
            }
        });
        self.open_with_hint(path, OpenHint::default());
    }

    /// Size and best thumbnail of a photo that has not been decoded.
    fn known_photo(&self, path: &Path) -> Option<((u32, u32), Image)> {
        let grid = self.grid.try_borrow().ok()?;
        let item = self.viewer_items.borrow().get(path).copied();
        let index = item.and_then(|item| grid.index_of(item));
        let thumbnail = index
            .and_then(|index| grid.thumbnail(index))
            .or_else(|| self.strip.stand_in(self.picture_id(path)?))?;
        // A video fills the window whatever its size.
        let size = item.filter(|_| !is_video(path)).and_then(|item| {
            let item = grid.library_item(item)?;
            (item.width > 0 && item.height > 0).then_some((item.width, item.height))
        });
        let size = size.unwrap_or_else(|| {
            // Only the proportions matter until the photo is decoded, but a small photo
            // would not be enlarged.
            let size = thumbnail.size();
            (size.width * 16, size.height * 16)
        });
        Some((size, thumbnail))
    }

    /// Prepares for a photo that the mouse button is held down on.
    pub(super) fn expect_grid_item(&self, index: i32) {
        let path = self.grid.try_borrow().ok().and_then(|grid| {
            let index = usize::try_from(index).ok()?;
            // With photos selected, a click selects instead of opening.
            (grid.selected_count() == 0).then(|| grid.local_path(index))?
        });
        if let (Some(ui), Some(path)) = (self.ui.upgrade(), path)
            && let Ok(mut viewer) = self.viewer.try_borrow_mut()
        {
            let scale_factor = ui.window().scale_factor();
            let size = ui.window().size().to_logical(scale_factor);
            viewer.set_scale_factor(scale_factor);
            viewer.expect(&path, size.width.into(), size.height.into());
        }
    }

    fn open_with_hint(&self, path: PathBuf, hint: OpenHint) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        self.viewer_clear_timer.stop();
        self.skim.stop();
        self.plays_when_shown.set(false);
        self.video.close(&ui);
        ui.global::<ViewerState>().set_quick(hint.quick);
        self.put_out();
        stand_still(&ui);
        let size = ui.window().size().to_logical(ui.window().scale_factor());
        let (snapshot, ready) = {
            let Ok(mut viewer) = self.viewer.try_borrow_mut() else {
                return;
            };
            viewer.set_scale_factor(ui.window().scale_factor());
            let siblings = hint.around.iter().map(|(_, path)| path.clone());
            let ready = viewer.begin_open_async(
                path.clone(),
                siblings.collect(),
                hint.tile,
                hint.size,
                f64::from(size.width).max(1.0),
                f64::from(size.height).max(1.0),
            );
            (ViewerSnapshot::new(&viewer), ready)
        };
        let from_library = !hint.around.is_empty();
        let items = hint.around.into_iter().map(|(id, path)| (path, id));
        self.viewer_items.replace(items.collect());
        self.leave_folder();
        self.strip.start_over();

        ui.global::<ViewerState>().set_animate_zoom(false);
        snapshot.push(&ui);
        clear_image(&ui);
        // The thumbnail already shows the photo, so a loading label would only flash.
        ui.global::<ViewerState>()
            .set_status(if hint.preview.is_some() {
                SharedString::default()
            } else {
                self.loading_text()
            });
        set_preview(&ui, hint.preview);
        if let Some(image) = ready {
            snapshot.push_result(&ui, Ok(image), self.locale.get());
        }
        ui.global::<ViewerState>().set_open(true);
        self.sync_client_areas(&ui);
        self.activate_path(&ui, &path);
        if !from_library {
            self.list_folder(&path);
        }
        ui.window().set_minimized(false);
        let _ = ui.show();
    }

    /// Points playback and the metadata panel at the item on screen.
    fn activate_path(&self, ui: &AppWindow, path: &Path) {
        self.sync_viewer_item(ui);
        if ui.global::<ViewerState>().get_quick() {
            // Reuse the same bounded player. Keep the library inspection target
            // and selection intact and never search the folder for a pairing.
            if is_video(path) {
                self.video.open(
                    ui,
                    Movie {
                        path: path.to_owned(),
                        part: None,
                    },
                );
            } else {
                self.plays_when_shown.set(true);
                self.play_if_expected();
            }
            return;
        }
        if is_video(path) {
            let movie = Movie {
                path: path.to_path_buf(),
                part: None,
            };
            self.video.open(ui, movie);
        } else {
            self.video.close(ui);
        }
        self.settle_on(ui, path);
    }

    /// Everything around the open item. What plays goes on.
    fn settle_on(&self, ui: &AppWindow, path: &Path) {
        self.sync_viewer_item(ui);
        self.check_suggestion(ui, path);
        self.load_previews_around();
        self.light_up(path);
        if is_video(path) {
            self.update_metadata(|m| m.clear_target(""));
        } else {
            self.request_metadata(path);
            self.look_for_clip(path);
        }
    }

    /// The movie of a Live Photo was opened. Shows the photo with its folder instead and
    /// plays the movie on top of it.
    pub(super) fn open_whole(&self, photo: &Path, around: Vec<PathBuf>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let size = ui.window().size().to_logical(ui.window().scale_factor());
        let (snapshot, ready) = {
            let Ok(mut viewer) = self.viewer.try_borrow_mut() else {
                return;
            };
            let tile = viewer.source_rect();
            let ready = viewer.begin_open_async(
                photo.to_path_buf(),
                around,
                tile,
                None,
                f64::from(size.width).max(1.0),
                f64::from(size.height).max(1.0),
            );
            (ViewerSnapshot::new(&viewer), ready)
        };
        clear_image(&ui);
        snapshot.push(&ui);
        self.activate_path(&ui, photo);
        self.plays_when_shown.set(true);
        if let Some(image) = ready {
            snapshot.push_result(&ui, Ok(image), self.locale.get());
            self.play_if_expected();
        }
    }

    pub(super) fn viewer_done(&self, result: WorkerResult) {
        if result.kind == WorkerJobKind::Skim {
            let shown = self.viewer.try_borrow_mut().ok().and_then(|mut viewer| {
                let image = viewer.apply_skim(result)?;
                Some((ViewerSnapshot::new(&viewer), image))
            });
            if let Some((snapshot, image)) = shown {
                self.with_ui(|_, ui| {
                    clear_image(ui);
                    set_preview(ui, Some(image));
                    ui.global::<ViewerState>()
                        .set_status(SharedString::default());
                    snapshot.push(ui);
                });
            }
            return;
        }
        let detail = matches!(result.kind, WorkerJobKind::Detail(_));
        let applied = self.viewer.try_borrow_mut().ok().and_then(|mut viewer| {
            let image = viewer.apply_worker_result(result)?;
            viewer.sharpen();
            Some((ViewerSnapshot::new(&viewer), image))
        });
        if let Some((snapshot, image)) = applied {
            if detail {
                self.with_ui(|_, ui| snapshot.push(ui));
                return;
            }
            self.with_ui(|shell, ui| {
                // The movie of a Live Photo is shown by itself. The photo follows after it.
                if ui.global::<ViewerState>().get_clip_alone() {
                    return snapshot.push(ui);
                }
                ui.global::<ViewerState>().set_animate_zoom(false);
                snapshot.push_result(ui, image, shell.locale.get());
            });
            self.play_if_expected();
        }
    }

    fn has_sibling(&self, by: i32) -> bool {
        let viewer = self.viewer.try_borrow();
        viewer.is_ok_and(|viewer| viewer.sibling(by as isize).is_some())
    }

    /// Several at once while photos fly past faster than the screen shows them.
    fn go(&self, by: i32) {
        let reached = (1..=by.abs()).rev().map(|steps| steps * by.signum());
        if let Some(by) = reached.into_iter().find(|&by| self.has_sibling(by)) {
            self.navigate_viewer(by as isize);
        }
    }

    pub(super) fn navigate_viewer(&self, delta: isize) {
        if !self
            .viewer
            .try_borrow()
            .is_ok_and(|v| v.is_open() && delta != 0 && v.sibling(delta).is_some())
        {
            return;
        }
        if !self.blocked_by_unsaved_edits(PendingMetaAction::NavigateViewer(delta)) {
            self.navigate_viewer_unchecked(delta);
        }
    }

    /// Goes on to a photo that is about to pass by.
    pub(super) fn skim_viewer(&self, delta: isize) {
        self.skim.last_step.set(Some(Instant::now()));
        self.navigate_viewer(delta);
    }

    pub(super) fn navigate_viewer_unchecked(&self, delta: isize) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let now = Instant::now();
        let before = self.skim.last_step.replace(Some(now));
        let skims = before.is_some_and(|before| now.duration_since(before) < SKIM_GAP);
        self.plays_when_shown.set(false);
        let (action, snapshot, path, preview) = {
            let Ok(mut viewer) = self.viewer.try_borrow_mut() else {
                return;
            };
            let known = viewer
                .sibling(delta)
                .and_then(|path| self.known_photo(path));
            let (size, preview) = known.unzip();
            let pace = if skims {
                let has_preview = preview.is_some();
                Pace::Skim { has_preview }
            } else {
                Pace::Step
            };
            let action = viewer.navigate_async(delta, size, pace);
            (
                action,
                ViewerSnapshot::new(&viewer),
                viewer.current_path().map(Path::to_path_buf),
                preview,
            )
        };
        if matches!(action, NavigateAction::NoChange) {
            return;
        }
        let leaving = Leaving::of(&ui);
        self.put_out();
        let state = ui.global::<ViewerState>();
        state.set_animate_zoom(false);
        state.set_candidate(SharedString::default());
        self.video.close(&ui);
        if skims {
            self.update_metadata(|m| m.clear_target(""));
        }
        state.set_fast_page(skims);
        match action {
            NavigateAction::NoChange => return,
            NavigateAction::Ready(image) => {
                leaving.push_out(&ui, delta);
                snapshot.push_result(&ui, Ok(image), self.locale.get());
            }
            NavigateAction::Loading => {
                leaving.push_out(&ui, delta);
                let is_known = preview.is_some();
                // Never pair the new title and selection with pixels from another file.
                clear_image(&ui);
                ui.global::<crate::MetaState>()
                    .set_plot(crate::Plot::default());
                set_preview(&ui, preview);
                snapshot.push(&ui);
                ui.global::<ViewerState>().set_status(if is_known || skims {
                    SharedString::default()
                } else {
                    self.loading_text()
                });
            }
        }
        let is_video = path.as_deref().is_some_and(is_video);
        if skims || is_video {
            self.sync_viewer_item(&ui);
            self.load_previews_around();
            if !skims {
                self.update_metadata(|m| m.clear_target(""));
            }
            if is_video {
                self.video.announce(&ui);
            }
            self.settle_later();
        } else if let Some(path) = path {
            self.skim.settle.stop();
            self.activate_path(&ui, &path);
        }
    }

    fn settle_later(&self) {
        self.skim
            .settle
            .start(TimerMode::SingleShot, SETTLE_AFTER, || {
                with_shell(AppShell::settle_viewer);
            });
    }

    /// The user stopped at a photo, so it gets everything that was left out on the way.
    fn settle_viewer(&self) {
        // Starting a player takes time that the fingers would feel.
        let is_swiping = self
            .ui
            .upgrade()
            .is_some_and(|ui| ui.global::<ViewerState>().get_swiping());
        if is_swiping {
            return self.settle_later();
        }
        let path = self.viewer.try_borrow_mut().ok().and_then(|mut viewer| {
            viewer.settle();
            viewer.current_path().map(Path::to_path_buf)
        });
        if let (Some(ui), Some(path)) = (self.ui.upgrade(), path)
            && ui.global::<ViewerState>().get_open()
        {
            self.activate_path(&ui, &path);
        }
    }

    /// Stand-ins for the open photo and its neighbours, so that going on is never blank.
    pub(super) fn load_previews_around(&self) {
        if let Ok(viewer) = self.viewer.try_borrow() {
            self.load_previews(viewer.current_index(), |at| {
                self.picture_id(viewer.siblings().get(at)?)
            });
        }
    }

    fn close_viewer(&self) {
        if !self.blocked_by_unsaved_edits(PendingMetaAction::CloseViewer) {
            self.close_viewer_unchecked();
        }
    }

    pub(super) fn close_viewer_unchecked(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        self.put_out();
        // Go back to the tile of the photo that is shown now.
        let quick = ui.global::<ViewerState>().get_quick();
        let looked_at = self.peek.take_tile().filter(|_| quick);
        // The pages without a grid have no tile to go back to.
        let in_grid = !quick && ui.global::<crate::Library>().get_shows_grid();
        let tile = self.viewer_item().filter(|_| in_grid).and_then(|item| {
            let mut grid = self.grid.try_borrow_mut().ok()?;
            let index = grid.index_of(item)?;
            grid.ensure_item_visible(index);
            grid.focus_item(index);
            drop(grid);
            self.tile_rect(&ui, index)
        });
        self.viewer_items.borrow_mut().clear();
        self.leave_folder();
        self.plays_when_shown.set(false);
        self.skim.stop();
        self.strip.forget_previews();
        let target = {
            let Ok(mut viewer) = self.viewer.try_borrow_mut() else {
                return;
            };
            viewer.close(tile.or(looked_at))
        };
        push_source_rect(&ui, target);
        if !quick && ui.window().is_fullscreen() {
            ui.window().set_fullscreen(false);
        }
        ui.global::<Theme>().set_above_photo(false);
        ui.global::<ViewerState>().set_open(false);
        self.video.close(&ui);
        ui.global::<ViewerState>()
            .set_status(SharedString::default());
        self.sync_client_areas(&ui);

        // Keep the texture while the reverse Container Transform fades out
        // (`arch M-04`), then release it to stay within the RAM budget.
        let ui = ui.as_weak();
        self.viewer_clear_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(EXIT_CLEAR_MS),
            move || {
                if let Some(ui) = ui.upgrade() {
                    clear_image(&ui);
                    stand_still(&ui);
                }
            },
        );
    }

    /// Changes zoom or pan and pushes the new image rectangle. Zoom steps are animated.
    /// Dragging and resizing are not, because they have to follow the pointer.
    pub(super) fn update_viewport(
        &self,
        animate: bool,
        change: impl FnOnce(&mut ViewerController),
    ) {
        let scale_factor = self.ui.upgrade().map(|ui| ui.window().scale_factor());
        let snapshot = self.viewer.try_borrow_mut().ok().map(|mut viewer| {
            // The window may have moved to another screen, or was not there before.
            if let Some(scale_factor) = scale_factor {
                viewer.set_scale_factor(scale_factor);
            }
            change(&mut viewer);
            viewer.sharpen();
            if viewer.is_oversized() {
                self.reduce_later();
            }
            ViewerSnapshot::new(&viewer)
        });
        if let Some(snapshot) = snapshot {
            self.with_ui(|_, ui| {
                ui.global::<ViewerState>().set_animate_zoom(animate);
                snapshot.push(ui);
            });
        }
    }

    fn reduce_later(&self) {
        self.viewer_reduce_timer
            .start(TimerMode::SingleShot, REDUCE_AFTER, || {
                with_shell(|shell| {
                    if let Ok(mut viewer) = shell.viewer.try_borrow_mut() {
                        viewer.reduce();
                    }
                });
            });
    }

    /// The open photo, if it belongs to the library.
    pub(super) fn viewer_item(&self) -> Option<FileId> {
        let viewer = self.viewer.try_borrow().ok()?;
        let path = viewer.is_open().then(|| viewer.current_path())??;
        self.viewer_items.borrow().get(path).copied()
    }

    /// Shows whether the open photo is a favorite and where it is in what is shown.
    pub(super) fn sync_viewer_item(&self, ui: &AppWindow) {
        let state = ui.global::<ViewerState>();
        let item = self.viewer_item();
        state.set_in_library(item.is_some());
        self.sync_live(ui);
        let Ok(grid) = self.grid.try_borrow() else {
            return;
        };
        let item = item.and_then(|item| grid.library_item(item));
        state.set_is_favorite(item.is_some_and(|item| item.is_favorite));
        if state.get_open() {
            self.fill_strip(ui, &grid);
        }
    }

    /// For what this app cannot show.
    fn open_elsewhere(&self) {
        let path = self
            .viewer
            .try_borrow()
            .ok()
            .and_then(|viewer| viewer.current_path().map(Path::to_path_buf));
        if let Some(path) = path {
            self.look_up(
                "albumen-open-elsewhere",
                move || open_with_another_app(&path).is_ok(),
                |shell, opened| {
                    if !opened {
                        shell.set_status(
                            shell
                                .locale
                                .get()
                                .pick("No other app can open it", "没有可打开它的其他应用"),
                        );
                    }
                },
            );
        }
    }

    fn toggle_viewer_favorite(&self) {
        if let (Some(item), Some(ui)) = (self.viewer_item(), self.ui.upgrade()) {
            let state = ui.global::<ViewerState>();
            let favorite = !state.get_is_favorite();
            state.set_is_favorite(favorite);
            self.edit(LibraryEdit::SetFavorite {
                items: vec![item],
                favorite,
            });
        }
    }

    /// Drops recycled files from every view that could still show them.
    pub(super) fn evict_recycled(&self, recycled: &[PathBuf]) {
        if recycled.is_empty() {
            return;
        }
        if self.grid.borrow().is_library() {
            self.rescan(ScanScope::default());
        }
        // Go on with a neighbour of the open photo, if there is one.
        let next = self.viewer.try_borrow().ok().and_then(|viewer| {
            let gone = viewer.is_open()
                && viewer
                    .current_path()
                    .is_some_and(|path| recycled.iter().any(|r| r == path));
            let last = viewer.current_index() + 1 >= viewer.sibling_count();
            (gone && viewer.sibling_count() > 1).then_some(if last { -1 } else { 1 })
        });
        if let Some(delta) = next {
            self.navigate_viewer_unchecked(delta);
        }
        let removed_current = self
            .viewer
            .try_borrow_mut()
            .is_ok_and(|mut viewer| viewer.evict_paths(recycled));
        if removed_current {
            self.close_viewer_unchecked();
        } else if self.viewer.borrow().is_open() {
            self.strip.start_over();
            let snapshot = ViewerSnapshot::new(&self.viewer.borrow());
            self.with_ui(|shell, ui| {
                snapshot.push(ui);
                shell.sync_viewer_item(ui);
            });
        }
        let inspecting = self.metadata.try_borrow().is_ok_and(|m| {
            m.active_target()
                .is_some_and(|t| recycled.contains(&t.path))
        });
        if inspecting {
            self.update_metadata(|m| {
                m.clear_target(
                    self.locale
                        .get()
                        .pick("Moved to the Recycle Bin", "此照片已移到回收站"),
                );
            });
        }
    }
}

fn zoom(change: impl FnOnce(&mut ViewerController)) {
    with_shell(|shell| shell.update_viewport(true, change));
}

fn follow(change: impl FnOnce(&mut ViewerController)) {
    with_shell(|shell| shell.update_viewport(false, change));
}

/// Photos per second to start with, or 0 to stop.
fn fling(ui: &AppWindow, rate: f32) {
    let state = ui.global::<ViewerState>();
    state.set_fling(rate);
    state.set_fling_count(state.get_fling_count().wrapping_add(1));
}

impl AppShell {
    pub(super) fn reset_gestures(&self) {
        self.gestures.replace(Gestures::default());
        self.follow_swipe();
    }

    /// Zooms while two fingers move apart or together.
    pub(super) fn pinch_photo(&self, factor: f32, x: f32, y: f32) {
        self.gestures.borrow_mut().pinched(Instant::now());
        self.follow_swipe();
        if factor.is_finite() && factor > 0. && factor != 1. {
            self.update_viewport(false, |v| {
                v.zoom_at_cursor(factor.into(), x.into(), y.into());
            });
        }
    }

    /// Returns how many photos to go on.
    fn scroll_photo(
        &self,
        (dx, dy): (f32, f32),
        control: bool,
        at: (f32, f32),
        strip: bool,
    ) -> i32 {
        let source = scroll_source();
        let mut input = self
            .gestures
            .borrow_mut()
            .input(dx, dy, control, source, Instant::now());
        if let Input::Page(by) = input
            && !strip
            && !self.has_sibling(by)
        {
            self.gestures.borrow_mut().refused(by);
            input = Input::Ignore;
        }
        // Windows keeps sending inertia after the fingers leave. At the ends that must
        // not keep the photo pulled; it springs back as soon as the contacts are gone.
        if !strip
            && !fingers_on_touchpad()
            && scroll_source() == albumen_core_api::pointer::ScrollSource::Touchpad
        {
            let offset = self.gestures.borrow().offset();
            let at_end =
                (offset < 0. && !self.has_sibling(1)) || (offset > 0. && !self.has_sibling(-1));
            if at_end {
                self.end_swipe();
                return 0;
            }
        }
        self.follow_swipe();
        match input {
            Input::Page(by) => by,
            Input::Zoom(_, true) if strip => self.gestures.borrow_mut().turned(dy),
            Input::Zoom(factor, animate) if !strip => {
                self.update_viewport(animate, |v| {
                    v.zoom_at_cursor(factor.into(), at.0.into(), at.1.into());
                });
                0
            }
            _ => 0,
        }
    }

    /// Moves the photo along with a swipe. It goes back when nothing follows.
    fn follow_swipe(&self) {
        let offset = self.gestures.borrow().offset();
        self.with_ui(|_, ui| {
            let state = ui.global::<ViewerState>();
            let is_moving = offset != 0. && !ui.global::<Metrics>().get_reduced_motion();
            // There is nothing behind the first and the last photo, and it can be felt.
            let is_last = if offset < 0. {
                !state.get_has_next()
            } else {
                !state.get_has_prev()
            };
            let offset = if is_last { offset * 0.3 } else { offset };
            state.set_swiping(is_moving);
            state.set_swipe(if is_moving { offset } else { 0. });
        });
        if offset == 0. {
            self.video_changed();
        }
        if offset == 0. {
            self.swipe_timer.stop();
        } else {
            // At the ends the pull must not wait for the whole gesture to die out.
            let wait = self
                .ui
                .upgrade()
                .map(|ui| {
                    let state = ui.global::<ViewerState>();
                    let offset = state.get_swipe();
                    if (offset < 0. && !state.get_has_next())
                        || (offset > 0. && !state.get_has_prev())
                    {
                        Duration::from_millis(48)
                    } else {
                        Gestures::PAUSE
                    }
                })
                .unwrap_or(Gestures::PAUSE);
            self.swipe_timer.start(TimerMode::SingleShot, wait, || {
                with_shell(AppShell::end_swipe);
            });
        }
    }

    /// The fingers left the touchpad. A quick swipe lets the photos fly past.
    pub(super) fn release_swipe(&self) {
        let release = self.gestures.borrow().release(Instant::now());
        self.end_swipe();
        self.with_ui(|_, ui| {
            let state = ui.global::<ViewerState>();
            let outward = match release {
                Release::Fling(rate) => rate.signum() as i32,
                Release::Step(by) => by,
                Release::Stay => 0,
            };
            if (outward > 0 && !state.get_has_next()) || (outward < 0 && !state.get_has_prev()) {
                return;
            }
            match release {
                Release::Fling(rate) if !ui.global::<Metrics>().get_reduced_motion() => {
                    fling(ui, rate);
                }
                Release::Fling(rate) => state.invoke_go(rate.signum() as i32),
                Release::Step(by) => state.invoke_go(by),
                Release::Stay => {}
            }
        });
    }

    /// Fingers on the touchpad hold photos that fly past.
    pub(super) fn hold_fling(&self) {
        self.with_ui(|_, ui| fling(ui, 0.));
    }

    pub(super) fn end_swipe(&self) {
        self.gestures.borrow_mut().lifted();
        self.follow_swipe();
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<ViewerState>();
    state.on_close(|| with_shell(AppShell::close_viewer));
    let weak = ui.as_weak();
    state.on_page_turned(move || {
        if let Some(ui) = weak.upgrade() {
            forget_leaving(&ui);
        }
    });
    state.on_go(|by| with_shell(|shell| shell.go(by)));
    state.on_toggle_fullscreen(|| {
        with_shell(|shell| {
            shell.with_ui(|shell, ui| {
                let window = ui.window();
                window.set_fullscreen(!window.is_fullscreen());
                shell.sync_client_areas(ui);
            });
        });
    });
    state.on_toggle_info(|| {
        with_shell(|shell| {
            let open = shell.viewer.try_borrow_mut().map(|mut v| v.toggle_info());
            if let Ok(open) = open {
                shell.with_ui(|_, ui| {
                    ui.global::<ViewerState>().set_info_open(open);
                    if open {
                        draw_histogram(ui);
                    }
                });
            }
        });
    });
    state.on_toggle_favorite(|| with_shell(AppShell::toggle_viewer_favorite));
    state.on_recycle(|| {
        with_shell(|shell| shell.ask_to_recycle(shell.viewer_item().into_iter().collect()));
    });
    state.on_fit(|| zoom(ViewerController::fit_to_window));
    state.on_zoom_step(|closer| zoom(|v| v.zoom_step(closer)));
    state.on_toggle_actual_size(|| zoom(ViewerController::toggle_actual_size));
    state.on_actual_size(|| zoom(ViewerController::actual_pixels_1to1));
    state.on_toggle_zoom(|x, y| zoom(|v| v.toggle_zoom(x.into(), y.into())));
    state.on_open_elsewhere(|| with_shell(AppShell::open_elsewhere));
    state.on_pinch(|factor, x, y| with_shell(|s| s.pinch_photo(factor, x, y)));
    state.on_reset_gestures(|| with_shell(AppShell::reset_gestures));
    state.on_scroll_photo(|dx, dy, control, x, y, strip| {
        let step = Cell::new(0);
        with_shell(|s| step.set(s.scroll_photo((dx, dy), control, (x, y), strip)));
        step.get()
    });
    state.on_pan_by(|dx, dy| follow(|v| v.pan_by(dx.into(), dy.into())));
    state.on_resized(|w, h| {
        follow(|v| v.set_viewport_size(w.into(), h.into()));
    });
}
