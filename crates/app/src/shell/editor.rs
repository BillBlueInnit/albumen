//! The editor proxies edits on a worker and renders the original only on save.
#![forbid(unsafe_code)]
use super::{AppShell, with_shell};
use crate::{AppWindow, EditState};
use albumen_core_api::{
    ScanScope,
    editor::{Change, Editor, Pixels, Point, histogram},
};
use slint::{ComponentHandle, Image, SharedPixelBuffer};
use std::cell::RefCell;

#[derive(Default)]
pub(super) struct Session {
    editor: RefCell<Option<Editor>>,
    points: RefCell<Vec<Point>>,
}
pub(super) fn graph(bytes: &[u8]) -> Image {
    Image::from_rgba8(SharedPixelBuffer::clone_from_slice(
        &histogram(bytes),
        512,
        200,
    ))
}
fn preview(ui: &AppWindow, editor: &Editor, p: Pixels) {
    let state = ui.global::<EditState>();
    state.set_preview(Image::from_rgba8(SharedPixelBuffer::clone_from_slice(
        &p.bytes, p.size.0, p.size.1,
    )));
    state.set_ready(true);
    let (w, h) = editor.size();
    state.set_pixel_width(w.to_string().into());
    state.set_pixel_height(h.to_string().into());
    state.set_can_undo(editor.can_undo());
    state.set_can_redo(editor.can_redo());
    state.set_can_replace(editor.can_replace());
    state.set_redacted(editor.private());
}
impl AppShell {
    fn editor_error(&self, ui: &AppWindow) {
        let state = ui.global::<EditState>();
        state.set_busy(false);
        state.set_error(
            self.locale
                .pick(
                    "Could not apply edit. Check dimensions, original and folder permissions.",
                    "编辑失败，请检查尺寸、原图是否已更改和文件夹权限。",
                )
                .into(),
        );
    }
    fn begin_edit(&self) {
        let Some(path) = self.viewer.borrow().current_path().map(ToOwned::to_owned) else {
            return;
        };
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_active(true);
            state.set_busy(true);
            state.set_ready(false);
            state.set_can_undo(false);
            state.set_can_redo(false);
            state.set_can_replace(false);
            state.set_redacted(false);
            state.set_error(Default::default());
        });
        self.spawn_task(
            "albumen-editor-open",
            move || {
                let editor = Editor::open(path)?;
                let p = editor.preview()?;
                Ok::<_, std::io::Error>((editor, p))
            },
            |s, result| {
                s.with_ui(|s, ui| match result {
                    Ok((editor, p)) => {
                        preview(ui, &editor, p);
                        s.editor.editor.replace(Some(editor));
                        ui.global::<EditState>().set_busy(false);
                    }
                    Err(_) => s.editor_error(ui),
                })
            },
        );
    }
    fn change_edit(&self, op: impl FnOnce(&mut Editor) -> std::io::Result<()>) {
        let Some(mut editor) = self.editor.editor.take() else {
            return;
        };
        if op(&mut editor).is_err() {
            self.editor.editor.replace(Some(editor));
            self.with_ui(|s, ui| s.editor_error(ui));
            return;
        }
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_error(Default::default());
            state.set_busy(true);
        });
        self.spawn_task(
            "albumen-editor-preview",
            move || {
                let pixels = editor.preview();
                (editor, pixels)
            },
            |s, (editor, pixels)| {
                s.with_ui(|s, ui| {
                    if let Ok(pixels) = pixels {
                        preview(ui, &editor, pixels);
                        ui.global::<EditState>().set_busy(false);
                    } else {
                        s.editor_error(ui)
                    }
                    s.editor.editor.replace(Some(editor));
                })
            },
        );
    }
    fn close_edit(&self) {
        self.editor.editor.take();
        self.editor.points.take();
        self.with_ui(|_, ui| {
            let state = ui.global::<EditState>();
            state.set_active(false);
            state.set_busy(false);
            state.set_preview(Image::default());
        });
    }
    fn save_edit(&self, replace: bool) {
        let Some(editor) = self.editor.editor.take() else {
            return;
        };
        self.with_ui(|_, ui| ui.global::<EditState>().set_busy(true));
        self.spawn_task(
            "albumen-editor-save",
            move || {
                let result = editor.save(replace);
                (editor, result)
            },
            |s, (editor, result)| match result {
                Ok(path) => {
                    s.close_edit();
                    let mut scan = ScanScope::default();
                    scan.changed.insert(path.clone());
                    scan.changed.extend(path.parent().map(ToOwned::to_owned));
                    s.rescan(scan);
                    s.viewer
                        .borrow_mut()
                        .evict_paths(std::slice::from_ref(&path));
                    s.open_path(path);
                }
                Err(_) => {
                    s.editor.editor.replace(Some(editor));
                    s.with_ui(|s, ui| s.editor_error(ui));
                }
            },
        );
    }
}
pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<EditState>();
    state.on_begin(|| with_shell(AppShell::begin_edit));
    state.on_close(|| with_shell(AppShell::close_edit));
    state.on_save(|replace| with_shell(|s| s.save_edit(replace)));
    state.on_straighten(|angle| {
        with_shell(|s| s.change_edit(|e| e.push(Change::Straighten(angle))))
    });
    state.on_turn(|clockwise| {
        with_shell(|s| s.change_edit(|e| e.push(Change::QuarterTurn { clockwise })))
    });
    state.on_change(|id| {
        with_shell(|s| {
            s.with_ui(|s, ui| {
                let state = ui.global::<EditState>();
                s.change_edit(|e| {
                    match id {
                        0 => e.undo(),
                        1 => e.redo(),
                        _ => e.push(Change::Resize(
                            state.get_pixel_width().parse().unwrap_or_default(),
                            state.get_pixel_height().parse().unwrap_or_default(),
                        ))?,
                    }
                    Ok(())
                });
            })
        })
    });
    state.on_stroke(|tool, x, y, end| {
        with_shell(|s| {
            let p = [x.clamp(0., 1.), y.clamp(0., 1.)];
            let mut points = s.editor.points.borrow_mut();
            if tool >= 0 && !end {
                points.clear()
            }
            if end && points.is_empty() {
                return;
            }
            if points.len() < 8192 {
                points.push(p)
            }
            if !end {
                return;
            }
            let start = points[0];
            let line = std::mem::take(&mut *points);
            drop(points);
            let c = match tool {
                0 => Change::Draw(line),
                1 => Change::Redact(start, p),
                _ => Change::Crop(start, p),
            };
            s.change_edit(|e| e.push(c));
        })
    });
}
