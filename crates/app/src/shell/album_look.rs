//! A quick look into an album: what is in it, without opening it.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use albumen_core_api::model::{FileId, MediaKind};
use albumen_core_api::{COVER_GENERATION, CoreCommand, ThumbnailPixels};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use super::{AppShell, count_i32, with_shell};
use crate::controllers::viewer::SourceRect;
use crate::{AlbumLook, LookPicture};

/// More would be too small to recognize.
const MOST: usize = 24;
/// Shorter side of a stored thumbnail.
const LARGEST_PX: f32 = 384.;
/// The pictures stay until the look has gone back to its album.
const LEAVES: Duration = Duration::from_millis(360);

#[derive(Default)]
pub(super) struct Look {
    pictures: Rc<VecModel<LookPicture>>,
    ids: RefCell<Vec<FileId>>,
    clear: Timer,
}

/// Enough columns to fill a wide panel with whole rows.
const fn columns(pictures: usize) -> usize {
    match pictures {
        0 | 1 => 1,
        2 | 4 => 2,
        3 | 5 | 6 => 3,
        7..=12 => 4,
        13..=20 => 5,
        _ => 6,
    }
}

impl AppShell {
    /// Returns whether there is something to see.
    pub(super) fn look_into(&self, in_navigation: bool, index: i32, from: SourceRect) -> bool {
        let Ok(index) = usize::try_from(index) else {
            return false;
        };
        let Some((title, collection)) = self.album_to_look_into(in_navigation, index) else {
            return false;
        };
        let Ok(grid) = self.grid.try_borrow() else {
            return false;
        };
        let (items, total) = grid.peek(collection, MOST);
        if items.is_empty() {
            return false;
        }
        self.with_ui(|shell, ui| {
            let look = &shell.look;
            look.clear.stop();
            let columns = columns(items.len());
            let pictures = items.iter().map(|item| {
                let image = shell.cover(item.id);
                LookPicture {
                    has_image: image.is_some(),
                    image: image.unwrap_or_default(),
                    is_video: item.kind == MediaKind::Video,
                }
            });
            look.pictures.set_vec(pictures.collect::<Vec<_>>());
            look.ids.replace(items.iter().map(|item| item.id).collect());
            let cover_id = (!in_navigation)
                .then(|| shell.card_cover_id(index))
                .flatten();
            let cover = cover_id.and_then(|id| shell.cover(id));
            let cover_at = cover_id
                .and_then(|id| items.iter().position(|item| item.id == id))
                .unwrap_or(0);
            let window = ui.window();
            let scale = window.scale_factor();
            let cell = window.size().width as f32 * 0.75 / columns as f32;
            grid.send(CoreCommand::LoadPictures {
                items: look.ids.borrow().clone(),
                px: cell.clamp(96. * scale.min(2.), LARGEST_PX) as u16,
                generation: COVER_GENERATION,
            });
            let state = ui.global::<AlbumLook>();
            state.set_pictures(ModelRc::from(look.pictures.clone()));
            state.set_columns(count_i32(columns));
            state.set_title(title.into());
            state.set_count(shell.photo_count(total).into());
            state.set_more(if total > MOST {
                format!("+{}", total - MOST + 1).into()
            } else {
                SharedString::default()
            });
            // Keep the origin with this model until the panel finishes closing.
            state.set_in_navigation(in_navigation);
            state.set_has_cover(cover.is_some());
            state.set_cover(cover.unwrap_or_default());
            state.set_cover_at(count_i32(cover_at));
            state.set_source_x(from.x);
            state.set_source_y(from.y);
            state.set_source_w(from.width);
            state.set_source_h(from.height);
            state.set_open(true);
        });
        true
    }

    pub(super) fn end_look_into(&self) {
        self.with_ui(|shell, ui| {
            let state = ui.global::<AlbumLook>();
            if !state.get_open() {
                return;
            }
            state.set_open(false);
            shell.look.ids.borrow_mut().clear();
            shell.look.clear.start(TimerMode::SingleShot, LEAVES, || {
                with_shell(|shell| shell.look.pictures.set_vec(Vec::new()));
            });
        });
    }

    pub(super) fn look_loaded(&self, pixels: &ThumbnailPixels, image: &Image) {
        let ids = self.look.ids.borrow();
        if let Some(at) = ids.iter().position(|id| *id == pixels.item_id)
            && let Some(mut picture) = self.look.pictures.row_data(at)
        {
            picture.image = image.clone();
            picture.has_image = true;
            self.look.pictures.set_row_data(at, picture);
        }
    }
}
