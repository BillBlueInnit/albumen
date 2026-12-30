//! Connects the editor to the window. While the pointer is down only numbers change, so the
//! photo follows without delay. What is drawn is rendered on a worker, and the original is read
//! again when the photo is saved.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::fmt::Write;

use albumen_core_api::editor::{Editor, Grip, Histogram, Mark, Pixels, Point, Rect, smooth};
use albumen_core_api::{LibraryDb, ScanScope};
use slint::{Color, ComponentHandle, Image, SharedPixelBuffer, SharedString};

use super::{AppShell, with_shell};
use crate::{AppWindow, EditState, EditTool, Plot, ViewerState};

/// Longer side of a picture that is turned in memory while the scale is dragged.
const TURNING: u32 = 1024;
const TURNED: u32 = 2048;

#[derive(Default)]
pub(super) struct Session {
    editor: RefCell<Option<Editor>>,
    /// The held edges and the rectangle at the beginning of the drag.
    grip: Cell<Option<(Grip, Rect)>>,
    line: RefCell<Option<Line>>,
    /// Counts opened photos and changes to what is drawn, so that late results are dropped.
    revision: Cell<u64>,
    /// Quarter turns since the photo was opened, in degrees. They go on beyond a full turn.
    turned: Cell<i32>,
    /// The software renderer cannot turn a picture, so it is done here.
    turns_pictures: Cell<bool>,
    saving: Cell<bool>,
    picture: RefCell<Option<Pixels>>,
}

struct Line {
    points: Vec<Point>,
    /// Places on what is kept, for the line that is shown until the photo has it.
    seen: Vec<Point>,
    width: f32,
    color: Color,
}

fn image(pixels: &Pixels) -> Image {
    let (width, height) = pixels.size;
    Image::from_rgba8(SharedPixelBuffer::clone_from_slice(
        &pixels.bytes,
        width,
        height,
    ))
}

/// The outlines of the histogram, on a field of 1000 by 340.
pub(crate) fn plot(histogram: Option<&Histogram>) -> Plot {
    let Some(h) = histogram else {
        return Plot::default();
    };
    let last = h.red.len().saturating_sub(1).max(1) as f32;
    let outline = |height: &dyn Fn(usize) -> f32, closed: bool| {
        let mut path = String::with_capacity(h.red.len() * 12);
        for i in 0..h.red.len() {
            let command = if i == 0 && !closed { 'M' } else { 'L' };
            if i == 0 && closed {
                path.push_str("M0 340");
            }
            let (x, y) = (i as f32 / last * 1000., 340. - height(i) * 332.);
            let _ = write!(path, "{command}{x:.0} {y:.1}");
        }
        if closed {
            path.push_str("L1000 340Z");
        }
        SharedString::from(path)
    };
    let both = |a: &[f32], b: &[f32]| outline(&|i| a[i].min(b[i]), true);
    Plot {
        has_data: true,
        red: outline(&|i| h.red[i], true),
        green: outline(&|i| h.green[i], true),
        blue: outline(&|i| h.blue[i], true),
        yellow: both(&h.red, &h.green),
        cyan: both(&h.green, &h.blue),
        magenta: both(&h.red, &h.blue),
        all: outline(&|i| h.red[i].min(h.green[i]).min(h.blue[i]), true),
        luminance: outline(&|i| h.luminance[i], false),
    }
}

/// The corners of an area on what is kept, clockwise from the upper left as it is seen.
fn corners(editor: &Editor, from: Point, to: Point) -> [Point; 4] {
    let [x0, y0] = [0, 1].map(|i| from[i].min(to[i]).clamp(0., 1.));
    let [x1, y1] = [0, 1].map(|i| from[i].max(to[i]).clamp(0., 1.));
    [[x0, y0], [x1, y0], [x1, y1], [x0, y1]].map(|at| editor.frame().place(at))
}

/// The path of a line on what is kept, in pixels of the original.
pub(crate) fn outline(seen: &[Point], [w, h]: [f32; 2]) -> String {
    let mut path = String::with_capacity(seen.len() * 64);
    for (i, [x, y]) in smooth(seen).into_iter().enumerate() {
        let command = if i == 0 { 'M' } else { 'L' };
        let _ = write!(path, "{command}{:.2} {:.2}", x * w, y * h);
    }
    if seen.len() == 1 {
        path.push_str("h0.01");
    }
    path
}

/// How a change gets onto the screen.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    /// It follows the pointer. What is kept stays where it is, so that the pointer keeps the
    /// edge it holds.
    Held,
    /// It follows the pointer, and the window stays filled.
    Follow,
    Glide,
}

impl AppShell {
    pub(super) fn set_software_rendering(&self, on: bool) {
        self.editor.turns_pictures.set(on);
    }

    fn begin_edit(&self) {
        let Some(path) = self.viewer.borrow().current_path().map(ToOwned::to_owned) else {
            return;
        };
        let revision = self.next_revision();
        self.editor.turned.set(0);
        self.editor.grip.set(None);
        self.editor.line.take();
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            let viewer = ui.global::<ViewerState>();
            // The picture of the viewer stands in, so the photo moves at once.
            let shown = if viewer.get_has_image() {
                viewer.get_image().size()
            } else {
                viewer.get_preview().size()
            };
            let (w, h) = (shown.width.max(1) as f32, shown.height.max(1) as f32);
            set_photo_size(&state, [w, h]);
            state.set_glides(false);
            state.set_turn(0.);
            state.set_angle(0.);
            set_crop(&state, [0., 0.], [w, h]);
            set_view(&state, [0., 0.], [w, h]);
            state.set_pre_turned(self.editor.turns_pictures.get());
            state.set_line(SharedString::default());
            state.set_drawing(false);
            state.set_tool(EditTool::Crop);
            state.set_ready(false);
            state.set_busy(false);
            state.set_changed(false);
            state.set_covered(false);
            state.set_can_undo(false);
            state.set_can_redo(false);
            state.set_can_replace(false);
            state.set_error(SharedString::default());
            state.set_open(true);
        });
        self.spawn_task(
            "albumen-editor-open",
            move || {
                let editor = Editor::open(path)?;
                let picture = editor.canvas().render();
                Ok::<_, std::io::Error>((editor, picture))
            },
            move |shell, result| {
                if shell.editor.revision.get() != revision {
                    return;
                }
                match result {
                    Ok((editor, picture)) => {
                        shell.with_ui(|_, ui| {
                            let state = ui.global::<EditState>();
                            let (w, h) = editor.original();
                            set_photo_size(&state, [w as f32, h as f32]);
                            state.set_photo(image(&picture));
                            state.set_ready(true);
                        });
                        if shell.editor.turns_pictures.get() {
                            shell.editor.picture.replace(Some(picture));
                        }
                        shell.editor.editor.replace(Some(editor));
                        shell.show_edit(Way::Follow);
                    }
                    Err(_) => shell.edit_failed(
                        "This photo cannot be edited. It may be damaged or too large.",
                        "无法编辑这张照片，文件可能已损坏或尺寸过大。",
                    ),
                }
            },
        );
    }

    fn next_revision(&self) -> u64 {
        let next = self.editor.revision.get() + 1;
        self.editor.revision.set(next);
        next
    }

    fn edit_failed(&self, en: &'static str, zh: &'static str) {
        let text = self.locale.get().pick(en, zh);
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_busy(false);
            state.set_error(text.into());
        });
    }

    /// Changes the edits, then shows them.
    fn change_edit<R>(&self, way: Way, change: impl FnOnce(&mut Editor) -> R) -> Option<R> {
        let result = {
            let mut slot = self.editor.editor.try_borrow_mut().ok()?;
            change(slot.as_mut()?)
        };
        self.show_edit(way);
        Some(result)
    }

    fn show_edit(&self, way: Way) {
        let slot = self.editor.editor.borrow();
        let Some(editor) = slot.as_ref() else {
            return;
        };
        let frame = editor.frame();
        let rect = frame.rect();
        // The nearest way to the turn that is wanted, which after an undo can be backwards.
        let now = self.editor.turned.get();
        let off = (i32::from(frame.turns()) * 90 - now).rem_euclid(360);
        let turned = now + if off > 180 { off - 360 } else { off };
        self.editor.turned.set(turned);
        let turned_picture = self.editor.picture.borrow().as_ref().map(|picture| {
            let most = if way == Way::Glide { TURNED } else { TURNING };
            editor.turned(picture, most)
        });
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_glides(way == Way::Glide);
            if let Some((picture, size)) = turned_picture {
                state.set_photo(image(&picture));
                set_photo_size(&state, size);
            }
            state.set_turn(turned as f32);
            state.set_angle(frame.angle() as f32);
            let (center, size) = (rect.center.map(|v| v as f32), rect.size.map(|v| v as f32));
            set_crop(&state, center, size);
            if way != Way::Held {
                set_view(&state, center, size);
            }
            let (w, h) = editor.size();
            state.set_width(w.to_string().into());
            state.set_height(h.to_string().into());
            state.set_can_undo(editor.can_undo());
            state.set_can_redo(editor.can_redo());
            state.set_changed(editor.changed());
            state.set_covered(editor.private());
            state.set_can_replace(editor.can_replace());
            state.set_only_turned(editor.lossless_turns().is_some());
            state.set_error(SharedString::default());
        });
    }

    /// Renders what is drawn. Until that is there, the window shows the last line itself.
    fn draw_marks(&self) {
        let Some(canvas) = self.editor.editor.borrow().as_ref().map(Editor::canvas) else {
            return;
        };
        let revision = self.next_revision();
        self.with_ui(|_, ui| ui.global::<EditState>().set_drawing(true));
        self.spawn_task(
            "albumen-editor-draw",
            move || canvas.render(),
            move |shell, picture| {
                if shell.editor.revision.get() != revision {
                    return;
                }
                shell.with_ui(|shell, ui| {
                    let state = ui.global::<EditState>();
                    if shell.editor.turns_pictures.get() {
                        shell.editor.picture.replace(Some(picture));
                    } else {
                        state.set_photo(image(&picture));
                    }
                    if shell.editor.line.borrow().is_none() {
                        state.set_line(SharedString::default());
                    }
                    state.set_drawing(false);
                });
                if shell.editor.turns_pictures.get() {
                    shell.show_edit(Way::Glide);
                }
            },
        );
    }

    fn go_on(&self, x: f32, y: f32) {
        let slot = self.editor.editor.borrow();
        let Some(editor) = slot.as_ref() else {
            return;
        };
        let mut line = self.editor.line.borrow_mut();
        let Some(line) = line.as_mut() else {
            return;
        };
        let at = [x.clamp(0., 1.), y.clamp(0., 1.)];
        if line.seen.last() == Some(&at) || line.seen.len() >= 8192 {
            return;
        }
        line.seen.push(at);
        line.points.push(editor.frame().place(at));
        let path = outline(&line.seen, editor.frame().rect().size.map(|v| v as f32));
        let (width, color) = (line.width, line.color);
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_line_color(color);
            state.set_line_width(width);
            state.set_line(path.into());
        });
    }

    fn end_line(&self) {
        let Some(line) = self.editor.line.take() else {
            return;
        };
        let mark = Mark::Line {
            points: line.points.into(),
            width: line.width,
            color: [line.color.red(), line.color.green(), line.color.blue()],
        };
        if matches!(
            self.change_edit(Way::Follow, |e| e.mark(mark)),
            Some(Ok(()))
        ) {
            self.draw_marks();
        } else {
            self.with_ui(|_, ui| ui.global::<EditState>().set_line(SharedString::default()));
        }
    }

    /// Shows the squares over the area that is being pulled open.
    fn show_mosaic(&self, from: Point, to: Point) {
        let slot = self.editor.editor.borrow();
        let Some(editor) = slot.as_ref() else {
            return;
        };
        let corners = corners(editor, from, to);
        let turned = self.editor.picture.borrow();
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            let (squares, reach) = if let Some(picture) = turned.as_ref() {
                editor.mosaic(picture.size, &picture.bytes, corners)
            } else if let Some(photo) = state.get_photo().to_rgba8() {
                editor.mosaic((photo.width(), photo.height()), photo.as_bytes(), corners)
            } else {
                return;
            };
            state.set_mosaic(image(&squares));
            state.set_mosaic_reach(reach);
        });
    }

    fn cover_area(&self, from: Point, to: Point) {
        let done = self.change_edit(Way::Follow, |e| e.mark(Mark::Cover(corners(e, from, to))));
        if matches!(done, Some(Ok(()))) {
            self.draw_marks();
        }
    }

    fn step(&self, back: bool) {
        let redraw = self.change_edit(Way::Glide, |e| if back { e.undo() } else { e.redo() });
        if redraw == Some(true) {
            self.draw_marks();
        }
    }

    fn resize_edit(&self, width: Option<&str>, height: Option<&str>) {
        let parse = |text: Option<&str>| text.map(|t| t.trim().parse::<u32>().unwrap_or(0));
        let (width, height) = (parse(width), parse(height));
        let same = self.editor.editor.borrow().as_ref().is_none_or(|e| {
            let (w, h) = e.size();
            width.is_none_or(|v| v == w) && height.is_none_or(|v| v == h)
        });
        if !same
            && !matches!(
                self.change_edit(Way::Follow, |e| e.resize(width, height)),
                Some(Ok(()))
            )
        {
            self.edit_failed(
                "Choose a size of up to 80 megapixels.",
                "请输入有效的尺寸，最大 8000 万像素。",
            );
        }
    }

    fn close_edit(&self) {
        self.next_revision();
        self.editor.editor.take();
        self.editor.picture.take();
        self.editor.line.take();
        self.editor.grip.set(None);
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            // On the way back to the viewer, the photo is whole again.
            let viewer = ui.global::<ViewerState>();
            let shown = viewer.get_image().size();
            if shown.width > 0 && viewer.get_has_image() {
                let (w, h) = (shown.width as f32, shown.height as f32);
                state.set_glides(false);
                state.set_ready(false);
                state.set_turn(0.);
                state.set_angle(0.);
                set_photo_size(&state, [w, h]);
                set_crop(&state, [0., 0.], [w, h]);
                set_view(&state, [0., 0.], [w, h]);
            }
            state.set_line(SharedString::default());
            state.set_open(false);
            state.set_busy(false);
            state.set_photo(Image::default());
        });
    }

    fn save_failed(&self) {
        // A line that was being drawn meanwhile is still missing on the photo.
        self.draw_marks();
        self.edit_failed(
            "The photo could not be saved. It may have changed, or its folder is read-only.",
            "无法保存。原图可能已被修改，或文件夹不可写。",
        );
    }

    /// Closes the editor if it still shows what was saved.
    fn close_edit_of(&self, revision: u64) {
        if self.editor.revision.get() == revision {
            self.close_edit();
        }
    }

    fn save_edit(&self, replace: bool) {
        if self.editor.saving.replace(true) {
            return;
        }
        let Some(editor) = self.editor.editor.borrow().clone() else {
            self.editor.saving.set(false);
            return;
        };
        // Another program can open a photo here meanwhile. The file is written then, but the
        // result does not touch what is shown by that time.
        let revision = self.next_revision();
        let from = self.viewer.borrow().current_path().map(ToOwned::to_owned);
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_error(SharedString::default());
            state.set_drawing(false);
            state.set_busy(true);
        });
        let places = self
            .paths
            .as_ref()
            .map(|paths| (paths.library_db_path(), paths.backups_dir()));
        self.spawn_task(
            "albumen-editor-save",
            move || {
                let mut library =
                    places.and_then(|(library, backups)| LibraryDb::open(&library, &backups).ok());
                editor.save(replace, library.as_mut())
            },
            move |shell, result| {
                shell.editor.saving.set(false);
                let is_shown = shell.editor.revision.get() == revision
                    && shell.viewer.borrow().current_path() == from.as_deref();
                match result {
                    Ok(path) => {
                        let mut scan = ScanScope::default();
                        scan.changed.insert(path.clone());
                        scan.changed.extend(path.parent().map(ToOwned::to_owned));
                        shell.rescan(scan);
                        shell
                            .viewer
                            .borrow_mut()
                            .evict_paths(std::slice::from_ref(&path));
                        if !is_shown {
                            shell.close_edit_of(revision);
                            return;
                        }
                        if replace {
                            // The same photo at the same place of the same sequence.
                            let _ = shell
                                .viewer
                                .borrow_mut()
                                .reload_current_image_preserving_view();
                        } else {
                            shell.open_path(path);
                        }
                        shell.close_edit();
                    }
                    Err(_) if shell.editor.revision.get() == revision => shell.save_failed(),
                    Err(_) => {}
                }
            },
        );
    }
}

fn set_photo_size(state: &EditState<'_>, [w, h]: [f32; 2]) {
    state.set_photo_w(w);
    state.set_photo_h(h);
}

fn set_crop(state: &EditState<'_>, [x, y]: [f32; 2], [w, h]: [f32; 2]) {
    state.set_crop_x(x);
    state.set_crop_y(y);
    state.set_crop_w(w);
    state.set_crop_h(h);
}

fn set_view(state: &EditState<'_>, [x, y]: [f32; 2], [w, h]: [f32; 2]) {
    state.set_view_x(x);
    state.set_view_y(y);
    state.set_view_w(w);
    state.set_view_h(h);
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<EditState>();
    state.on_begin(|| with_shell(AppShell::begin_edit));
    state.on_close(|| with_shell(AppShell::close_edit));
    state.on_save(|replace| with_shell(|s| s.save_edit(replace)));
    state.on_undo(|| with_shell(|s| s.step(true)));
    state.on_redo(|| with_shell(|s| s.step(false)));
    state.on_turn_by(|clockwise| {
        with_shell(|s| {
            s.change_edit(Way::Glide, |e| e.turn(clockwise));
        });
    });
    state.on_straighten(|degrees| {
        with_shell(|s| {
            s.change_edit(Way::Follow, |e| {
                e.adjust(|frame| frame.straighten(f64::from(degrees)));
            });
        });
    });
    state.on_grab(|x, y| {
        with_shell(|s| {
            let grip = Grip {
                x: x.signum() as i8,
                y: y.signum() as i8,
            };
            let rect = s.editor.editor.borrow().as_ref().map(|e| e.frame().rect());
            s.editor.grip.set(rect.map(|rect| (grip, rect)));
        });
    });
    state.on_pull(|x, y| {
        with_shell(|s| {
            let Some((grip, start)) = s.editor.grip.get() else {
                return;
            };
            let way = if grip == (Grip { x: 0, y: 0 }) {
                Way::Follow
            } else {
                Way::Held
            };
            s.change_edit(way, |e| {
                e.adjust(|frame| frame.pull(start, grip, [f64::from(x), f64::from(y)]));
            });
        });
    });
    state.on_settle(|| {
        with_shell(|s| {
            s.editor.grip.set(None);
            s.change_edit(Way::Glide, Editor::settle);
        });
    });
    state.on_start_line(|x, y, share, color| {
        with_shell(|s| {
            let short = s.editor.editor.borrow().as_ref().map(|e| {
                let [w, h] = e.frame().rect().size;
                w.min(h) as f32
            });
            s.editor.line.replace(short.map(|short| Line {
                points: Vec::new(),
                seen: Vec::new(),
                width: (short * share).max(1.),
                color,
            }));
            s.go_on(x, y);
        });
    });
    state.on_go_on(|x, y| with_shell(|s| s.go_on(x, y)));
    state.on_end_line(|| with_shell(AppShell::end_line));
    state.on_cover(|x0, y0, x1, y1| with_shell(|s| s.cover_area([x0, y0], [x1, y1])));
    state.on_covering(|x0, y0, x1, y1| with_shell(|s| s.show_mosaic([x0, y0], [x1, y1])));
    state.on_set_width(|text| with_shell(|s| s.resize_edit(Some(&text), None)));
    state.on_set_height(|text| with_shell(|s| s.resize_edit(None, Some(&text))));
}
