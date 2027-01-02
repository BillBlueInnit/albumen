//! Moving through the library: the timeline, favorites, albums, folders and searches, and
//! what can be done with the photos there.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use albumen_core_api::model::{FileId, VolumeId};
use albumen_core_api::return_unused_memory;
use albumen_core_api::shell_integration::show_in_folder;
use albumen_core_api::{
    AlbumSummary, COVER_GENERATION, Collection, CoreCommand, EditError, EditReport, FolderSummary,
    LibraryEdit, ThumbnailPixels,
};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use super::{AppShell, count_i32, with_shell};
use crate::controllers::dedupe::DedupeController;
use crate::controllers::grid::image_from_pixels;
use crate::format::{UiLocale, format_count_number, format_item_count};
use crate::{
    AppView, AppWindow, CardItem, GridState, Library, LibraryDialog, NavItem, PeriodLevel,
    SearchState,
};

/// Covers that stay loaded. More than any page shows at once.
/// About 30 MB of pictures.
const MAX_COVERS: usize = 150;
/// Width of an album card in a window of the usual size.
const COVER_SIZE: f32 = 204.0;
const MAX_HISTORY: usize = 50;
/// How long after the last picture arrived, or another page was opened, memory is given
/// back. Going back and forth within this time is as quick as ever.
const REST_AFTER: Duration = Duration::from_secs(2);
/// After this long on another page, the pictures of the last one go too.
const FORGET_AFTER: Duration = Duration::from_secs(300);
/// Folders in the row above the photos. No window is wide enough for more.
const MAX_FOLDER_CHIPS: usize = 30;
/// Subfolders in the navigation. The page of the folder offers all of them.
const MAX_NAV_FOLDERS: usize = 40;

/// What a card on an overview page opens.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Album(i64),
    Folder(VolumeId, String),
}

/// A page, and what is open on it.
#[derive(Debug, Clone, PartialEq)]
struct Spot {
    view: AppView,
    album: Option<i64>,
    folder: Option<(VolumeId, String)>,
    /// How closely the timeline is looked at.
    level: PeriodLevel,
}

impl Spot {
    const fn page(view: AppView) -> Self {
        Self {
            view,
            album: None,
            folder: None,
            level: PeriodLevel::All,
        }
    }
}

/// Where the user is and was.
pub(super) struct Browse {
    spot: RefCell<Spot>,
    /// Earlier spots, the last one first to go back to.
    history: RefCell<Vec<Spot>>,
    found: RefCell<Vec<FileId>>,
    albums: RefCell<Vec<AlbumSummary>>,
    roots: RefCell<Vec<FolderSummary>>,
    /// Subfolders of the only root, until the library changes.
    subfolders: RefCell<Option<Vec<FolderSummary>>>,
    /// Folders in the whole library, until it changes.
    folder_count: Cell<Option<usize>>,
    /// What the cards on screen open, and the photo each of them shows.
    targets: RefCell<Vec<(Target, Option<FileId>)>>,
    cards: Rc<VecModel<CardItem>>,
    covers: RefCell<HashMap<FileId, Image>>,
    /// Photos that the menu was opened for.
    menu_items: RefCell<Vec<FileId>>,
    /// Photos that the open dialog is about.
    dialog_items: RefCell<Vec<FileId>>,
    rest: Timer,
}

impl Browse {
    pub(super) fn stop(&self) {
        self.rest.stop();
    }

    fn view(&self) -> AppView {
        self.spot.borrow().view
    }

    fn album(&self) -> Option<i64> {
        self.spot.borrow().album
    }

    fn folder(&self) -> Option<(VolumeId, String)> {
        self.spot.borrow().folder.clone()
    }
}

impl Default for Browse {
    fn default() -> Self {
        Self {
            spot: RefCell::new(Spot::page(AppView::Timeline)),
            history: RefCell::default(),
            found: RefCell::default(),
            albums: RefCell::default(),
            roots: RefCell::default(),
            subfolders: RefCell::default(),
            folder_count: Cell::default(),
            targets: RefCell::default(),
            cards: Rc::default(),
            covers: RefCell::default(),
            menu_items: RefCell::default(),
            dialog_items: RefCell::default(),
            rest: Timer::default(),
        }
    }
}

impl AppShell {
    pub(super) fn open_view(&self, view: AppView) {
        // Choosing a page again leads back to its beginning. With one folder there is
        // nothing to choose from, so its photos come first.
        let only_root = self.only_root().filter(|_| view == AppView::Folders);
        self.go_to(Spot {
            folder: only_root.map(|root| (root, String::new())),
            ..Spot::page(view)
        });
        match view {
            AppView::Settings => self.with_ui(|shell, ui| {
                shell.sync_settings(ui);
                shell.sync_diag(ui);
                shell.sync_storage(ui);
            }),
            AppView::Duplicates => self.update_dedupe(DedupeController::scan_if_needed),
            _ => {}
        }
    }

    fn only_root(&self) -> Option<VolumeId> {
        match self.browse.roots.borrow().as_slice() {
            [root] => Some(root.root),
            _ => None,
        }
    }

    fn open_album(&self, album: i64) {
        self.go_to(Spot {
            album: Some(album),
            ..Spot::page(AppView::Albums)
        });
    }

    pub(super) fn open_folder_place(&self) -> Option<(VolumeId, String)> {
        self.browse.folder()
    }

    pub(super) fn open_folder(&self, root: VolumeId, dir: String) {
        self.go_to(Spot {
            folder: Some((root, dir)),
            ..Spot::page(AppView::Folders)
        });
    }

    /// Looks at the timeline by year, by month or at every photo, around the given month.
    pub(super) fn open_level(&self, level: PeriodLevel, at: Option<(i16, u8)>) {
        self.go_to(Spot {
            level,
            ..Spot::page(AppView::Timeline)
        });
        if let Some(at) = at.filter(|_| level != PeriodLevel::All) {
            self.go_to_period(at);
        }
    }

    fn go_to(&self, spot: Spot) {
        let before = self.browse.spot.replace(spot.clone());
        if before == spot {
            return;
        }
        let mut history = self.browse.history.borrow_mut();
        if history.len() == MAX_HISTORY {
            history.remove(0);
        }
        // A search is over once it is left.
        if before.view != AppView::Search {
            history.push(before.clone());
        }
        drop(history);
        self.arrive(&before);
    }

    /// Returns to where the user came from, or to the timeline.
    pub(super) fn go_back(&self) {
        let previous = self.browse.history.borrow_mut().pop();
        let spot = previous.unwrap_or(Spot::page(AppView::Timeline));
        let before = self.browse.spot.replace(spot);
        self.arrive(&before);
    }

    fn arrive(&self, before: &Spot) {
        if before.view == AppView::Search && self.browse.view() != AppView::Search {
            // The field in the title bar must not promise a filter that is not there.
            self.with_ui(|_, ui| super::search::reset(ui));
            self.end_search();
        }
        self.show_place();
    }

    /// Opens what a look into it has shown.
    pub(super) fn open_looked_into(&self, in_navigation: bool, index: i32) {
        if in_navigation {
            self.open_nav_album(index);
        } else {
            self.open_card(index);
        }
    }

    fn open_nav_album(&self, index: i32) {
        let album = usize::try_from(index)
            .ok()
            .and_then(|index| Some(self.browse.albums.borrow().get(index)?.id));
        if let Some(album) = album {
            self.open_album(album);
        }
    }

    fn open_card(&self, index: i32) {
        let target = usize::try_from(index).ok().and_then(|index| {
            let targets = self.browse.targets.borrow();
            targets.get(index).map(|(target, _)| target.clone())
        });
        match target {
            Some(Target::Album(album)) => self.open_album(album),
            Some(Target::Folder(root, dir)) => self.open_folder(root, dir),
            None => {}
        }
    }

    /// Opens the folder `level` steps below the overview of all folders.
    fn open_crumb(&self, level: i32) {
        let Some((root, dir)) = self.browse.folder() else {
            return;
        };
        // The overview is missing from the path if there is only one folder.
        let hidden = usize::from(self.only_root().is_some());
        match usize::try_from(level).map(|level| level + hidden) {
            Ok(0) | Err(_) => self.open_view(AppView::Folders),
            Ok(level) => {
                let parts: Vec<&str> = dir.split('/').take(level - 1).collect();
                self.open_folder(root, parts.join("/"));
            }
        }
    }

    pub(super) fn show_found(&self, found: Vec<FileId>) {
        self.browse.found.replace(found);
        if self.browse.view() == AppView::Search {
            self.show_place();
        }
    }

    /// The photos to show, or `None` for a page without a photo grid.
    fn collection(&self) -> Option<Collection> {
        let browse = &self.browse;
        match browse.view() {
            AppView::Timeline => Some(Collection::All),
            AppView::Favorites => Some(Collection::Favorites),
            AppView::Albums => browse.album().map(Collection::Album),
            // A folder narrows down what is shown. It never stands between the user and
            // the photos.
            AppView::Folders => {
                Some(
                    browse
                        .folder()
                        .map_or(Collection::All, |(root, dir)| Collection::Folder {
                            root,
                            dir,
                        }),
                )
            }
            AppView::Search => Some(Collection::Items(browse.found.borrow().as_slice().into())),
            AppView::Duplicates | AppView::Settings => None,
        }
    }

    /// The folders in the navigation: those that were added or, if it is only one, what is
    /// in it. A level with a single entry would be in the way.
    fn nav_folders(&self, roots: &[FolderSummary]) -> Vec<FolderSummary> {
        let [root] = roots else {
            return roots.to_vec();
        };
        let mut known = self.browse.subfolders.borrow_mut();
        let subfolders = known.get_or_insert_with(|| {
            let grid = self.grid.try_borrow();
            grid.map_or_else(|_| Vec::new(), |grid| grid.subfolders(root.root, ""))
        });
        subfolders.iter().take(MAX_NAV_FOLDERS).cloned().collect()
    }

    /// Shows the library after it changed.
    pub(super) fn monitor_changed(&self) {
        self.strip.forget_library();
        self.browse.covers.borrow_mut().clear();
        self.grid.borrow_mut().monitor_changed();
        self.viewer.borrow_mut().monitor_changed();
        self.show_place();
        self.with_ui(|shell, ui| shell.sync_viewer_item(ui));
    }

    pub(super) fn show_changed_library(&self) {
        self.browse.subfolders.take();
        self.browse.folder_count.take();
        self.show_place();
    }

    /// Shows the current place, after moving there or after the library changed.
    pub(super) fn show_place(&self) {
        let Ok(mut grid) = self.grid.try_borrow_mut() else {
            return;
        };
        let collection = self.collection();
        if let Some(collection) = &collection {
            grid.open(collection.clone());
        }
        let folder = self.browse.folder();
        let (albums, roots) = (grid.albums(), grid.root_folders());
        let subfolders = folder
            .as_ref()
            .map_or_else(Vec::new, |(root, dir)| grid.subfolders(*root, dir));
        let photos = grid.item_count();
        let favorites = grid.favorites_count();
        let highest_rating = grid.highest_rating();
        let view = self.browse.view();
        // Without photos there is nothing to sum up.
        let level = match self.browse.spot.borrow().level {
            level if view == AppView::Timeline && photos > 0 => level,
            _ => PeriodLevel::All,
        };
        let sections = if level == PeriodLevel::All {
            Vec::new()
        } else {
            grid.sections()
        };
        drop(grid);
        self.show_periods(level, &sections);

        // An album that was deleted elsewhere is left.
        if let Some(open) = self.browse.album()
            && !albums.iter().any(|album| album.id == open)
        {
            self.browse.spot.replace(Spot::page(AppView::Albums));
            return self.show_place();
        }
        let cards: Vec<(Target, CardItem, Option<FileId>)> = match (view, &folder) {
            (AppView::Albums, _) if collection.is_none() => {
                albums.iter().map(|album| self.album_card(album)).collect()
            }
            (AppView::Folders, open) => {
                let inside = open.as_ref().map_or(&roots, |_| &subfolders);
                let inside = inside.iter().take(MAX_FOLDER_CHIPS);
                inside.map(|folder| self.folder_card(folder)).collect()
            }
            _ => Vec::new(),
        };
        let shows_grid = collection.is_some() && level == PeriodLevel::All;
        let place = Place {
            view,
            shows_grid,
            photos: collection.is_some().then_some(photos),
            favorites,
            title: self.title(&albums, &roots, folder.as_ref()),
            crumbs: self.crumbs(&roots, folder.as_ref()),
            highest_rating,
        };
        if view == AppView::Folders && self.browse.folder_count.get().is_none() {
            let count = self.count_folders();
            self.browse.folder_count.set(Some(count));
            self.with_ui(|_, ui| ui.global::<Library>().set_folder_count(count_i32(count)));
        }
        self.show_cards(cards);
        self.browse.albums.replace(albums);
        self.browse.roots.replace(roots);
        if shows_grid && let Ok(mut grid) = self.grid.try_borrow_mut() {
            grid.wake();
        }
        self.rest_later();
        self.with_ui(|shell, ui| {
            shell.push_place(ui, place);
            if view != AppView::Settings {
                shell.drop_samples(ui);
            }
            match view {
                AppView::Settings => shell.show_samples(ui),
                AppView::Duplicates if shell.duplicates_released() => shell.sync_dedupe(ui),
                _ => {}
            }
        });
    }

    /// Gives memory back once nothing has happened for a while.
    pub(super) fn rest_later(&self) {
        self.browse
            .rest
            .start(TimerMode::SingleShot, REST_AFTER, || {
                with_shell(AppShell::rest);
            });
    }

    fn rest(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if let Ok(mut grid) = self.grid.try_borrow_mut() {
            grid.rest(false);
        }
        self.browse
            .rest
            .start(TimerMode::SingleShot, FORGET_AFTER, || {
                with_shell(AppShell::forget_hidden);
            });
        // The review of duplicates refers to its pictures through the same map.
        if self.browse.view() != AppView::Duplicates {
            self.release_duplicates(&ui);
            let targets = self.browse.targets.borrow();
            let mut covers = self.browse.covers.borrow_mut();
            covers.retain(|id, _| targets.iter().any(|(_, cover)| *cover == Some(*id)));
        }
        self.strip.rest();
        return_unused_memory();
    }

    fn forget_hidden(&self) {
        let is_shown = |ui: &AppWindow| ui.global::<Library>().get_shows_grid();
        if self.ui.upgrade().is_none_or(|ui| is_shown(&ui)) {
            return;
        }
        if let Ok(mut grid) = self.grid.try_borrow_mut() {
            // Keep the pictures the grid and the viewer already paid to decode.
            // Dropping them makes the next page turn and the return to the grid wait.
            grid.rest(false);
        }
        return_unused_memory();
    }

    fn title(
        &self,
        albums: &[AlbumSummary],
        roots: &[FolderSummary],
        folder: Option<&(VolumeId, String)>,
    ) -> String {
        let pick = |en, zh| self.locale.get().pick(en, zh).to_owned();
        match self.browse.view() {
            AppView::Timeline => pick("Timeline", "时间轴"),
            AppView::Favorites => pick("Favorites", "收藏"),
            AppView::Duplicates => pick("Duplicates", "查重"),
            AppView::Search => pick("Search", "搜索"),
            AppView::Settings => pick("Settings", "设置"),
            AppView::Albums => {
                let open = self.browse.album();
                albums
                    .iter()
                    .find(|album| Some(album.id) == open)
                    .map_or_else(|| pick("Albums", "相册"), |album| album.name.clone())
            }
            AppView::Folders => match folder {
                None => pick("Folders", "文件夹"),
                Some((root, dir)) if dir.is_empty() => root_name(roots, *root),
                Some((_, dir)) => dir.rsplit('/').next().unwrap_or_default().to_owned(),
            },
        }
    }

    /// Names of the folders above the open one, starting with the overview. Albums have nothing
    /// above them but the button that goes back.
    fn crumbs(&self, roots: &[FolderSummary], folder: Option<&(VolumeId, String)>) -> Vec<String> {
        let Some((root, dir)) = folder else {
            return Vec::new();
        };
        let mut crumbs = Vec::new();
        if roots.len() != 1 {
            crumbs.push(self.locale.get().pick("Folders", "文件夹").to_owned());
        }
        if !dir.is_empty() {
            crumbs.push(root_name(roots, *root));
            let mut parts: Vec<&str> = dir.split('/').collect();
            parts.pop();
            crumbs.extend(parts.into_iter().map(str::to_owned));
        }
        crumbs
    }

    fn push_place(&self, ui: &AppWindow, place: Place) {
        let library = ui.global::<Library>();
        let strings = |values: Vec<String>| {
            let values: Vec<SharedString> = values.into_iter().map(Into::into).collect();
            ModelRc::new(VecModel::from(values))
        };
        let open_folder = self.browse.folder();
        let nav_albums: Vec<NavItem> = self
            .browse
            .albums
            .borrow()
            .iter()
            .map(|album| NavItem {
                label: album.name.as_str().into(),
                count: format_count_number(album.count as u64).into(),
                is_offline: album.offline,
                selected: self.browse.album() == Some(album.id),
            })
            .collect();
        let roots = self.browse.roots.borrow();
        let nav_folders: Vec<NavItem> = self
            .nav_folders(&roots)
            .iter()
            .map(|folder| NavItem {
                label: folder.name.as_str().into(),
                count: format_count_number(folder.count as u64).into(),
                is_offline: folder.is_offline,
                selected: open_folder
                    .as_ref()
                    .is_some_and(|(root, dir)| *root == folder.root && contains(&folder.dir, dir)),
            })
            .collect();
        library.set_in_nav_folder(nav_folders.iter().any(|folder| folder.selected));
        library.set_folders_offline(matches!(roots.as_slice(), [only] if only.is_offline));
        drop(roots);
        library.set_nav_albums(ModelRc::new(VecModel::from(nav_albums)));
        library.set_nav_folders(ModelRc::new(VecModel::from(nav_folders)));
        library.set_favorites_count(count_label(place.favorites).into());
        ui.global::<SearchState>()
            .set_highest_rating(place.highest_rating.into());
        library.set_title(place.title.into());
        library.set_crumbs(strings(place.crumbs));
        library.set_count_label(
            place
                .photos
                .filter(|&photos| photos > 0)
                .map(|photos| {
                    let photos = u32::try_from(photos).unwrap_or(u32::MAX);
                    format_item_count(self.locale.get(), photos)
                })
                .unwrap_or_default()
                .into(),
        );
        let selected = self.browse.album();
        let selected_path = self
            .browse
            .albums
            .borrow()
            .iter()
            .find(|a| Some(a.id) == selected)
            .map(|a| crate::format::display_path(&a.path))
            .unwrap_or_default();
        library.set_album_path(selected_path.into());
        library.set_is_custom_album(self.browse.album().is_some());
        let is_page =
            |(root, dir): &(VolumeId, String)| dir.is_empty() && self.only_root() == Some(*root);
        let in_folder = open_folder.as_ref().is_some_and(|open| !is_page(open));
        library.set_is_open(self.browse.album().is_some() || in_folder);
        library.set_shows_grid(place.shows_grid);
        library.set_view(place.view);
        self.sync_selection(ui);
        self.sync_client_areas(ui);
    }

    // Cards and their pictures.

    fn album_card(&self, album: &AlbumSummary) -> (Target, CardItem, Option<FileId>) {
        let card = CardItem {
            label: album.name.as_str().into(),
            count: self.photo_count(album.count).into(),
            icon: "albums".into(),
            is_offline: album.offline,
            ..CardItem::default()
        };
        (Target::Album(album.id), card, album.cover)
    }

    fn folder_card(&self, folder: &FolderSummary) -> (Target, CardItem, Option<FileId>) {
        let card = CardItem {
            label: folder.name.as_str().into(),
            count: self.photo_count(folder.count).into(),
            icon: "folder".into(),
            is_offline: folder.is_offline,
            ..CardItem::default()
        };
        // Folders are shown as text, so a picture would only take up memory.
        let target = Target::Folder(folder.root, folder.dir.clone());
        (target, card, None)
    }

    /// The photo on the card at `index`, if that card has one.
    pub(super) fn card_cover_id(&self, index: usize) -> Option<FileId> {
        self.browse
            .targets
            .borrow()
            .get(index)
            .and_then(|(_, cover)| *cover)
    }

    /// The name and the photos of an album that stands on the page or in the navigation.
    pub(super) fn album_to_look_into(
        &self,
        in_navigation: bool,
        index: usize,
    ) -> Option<(String, Collection)> {
        if in_navigation {
            let albums = self.browse.albums.borrow();
            let album = albums.get(index)?;
            return Some((album.name.clone(), Collection::Album(album.id)));
        }
        let title = self.browse.cards.row_data(index)?.label.to_string();
        let targets = self.browse.targets.borrow();
        let collection = match targets.get(index)?.0.clone() {
            Target::Album(id) => Collection::Album(id),
            Target::Folder(root, dir) => Collection::Folder { root, dir },
        };
        Some((title, collection))
    }

    pub(super) fn photo_count(&self, count: usize) -> String {
        format_item_count(self.locale.get(), u32::try_from(count).unwrap_or(u32::MAX))
    }

    fn show_cards(&self, cards: Vec<(Target, CardItem, Option<FileId>)>) {
        let mut targets = Vec::with_capacity(cards.len());
        let mut items = Vec::with_capacity(cards.len());
        for (target, mut card, cover) in cards {
            if let Some(image) = cover.and_then(|id| self.cover(id)) {
                card.cover = image;
                card.has_cover = true;
            }
            targets.push((target, cover));
            items.push(card);
        }
        let wanted: Vec<FileId> = targets.iter().filter_map(|(_, cover)| *cover).collect();
        self.browse.targets.replace(targets);
        self.browse.cards.set_vec(items);
        self.load_covers(wanted);
    }

    pub(super) fn cover(&self, id: FileId) -> Option<Image> {
        self.browse.covers.borrow().get(&id).cloned()
    }

    /// Loads the pictures that are not there yet. They arrive in [`Self::cover_loaded`].
    pub(super) fn load_covers(&self, mut wanted: Vec<FileId>) {
        let mut covers = self.browse.covers.borrow_mut();
        if covers.len() > MAX_COVERS {
            covers.retain(|id, _| wanted.contains(id));
        }
        wanted.retain(|id| !covers.contains_key(id));
        drop(covers);
        wanted.sort_unstable();
        wanted.dedup();
        if !wanted.is_empty()
            && let Ok(grid) = self.grid.try_borrow()
        {
            let scale_factor = self
                .ui
                .upgrade()
                .map_or(1.0, |ui| ui.window().scale_factor());
            grid.send(CoreCommand::LoadPictures {
                items: wanted,
                px: (COVER_SIZE * scale_factor).ceil() as u16,
                generation: COVER_GENERATION,
            });
        }
    }

    pub(super) fn cover_loaded(&self, pixels: &ThumbnailPixels) {
        if self.period_cover_loaded(pixels) {
            return;
        }
        let Some(image) = image_from_pixels(pixels) else {
            return;
        };
        self.look_loaded(pixels, &image);
        let id = pixels.item_id;
        self.browse.covers.borrow_mut().insert(id, image.clone());
        for (row, (_, cover)) in self.browse.targets.borrow().iter().enumerate() {
            if *cover == Some(id)
                && let Some(mut card) = self.browse.cards.row_data(row)
            {
                card.cover = image.clone();
                card.has_cover = true;
                self.browse.cards.set_row_data(row, card);
            }
        }
        self.duplicate_picture_loaded(id, &image);
    }

    // The selection.

    /// Describes the selection, after it changed.
    pub(super) fn selection_changed(&self) {
        self.with_ui(Self::sync_selection);
        self.inspect_selection();
    }

    fn sync_selection(&self, ui: &AppWindow) {
        let Ok(grid) = self.grid.try_borrow() else {
            return;
        };
        let count = grid.selected_count();
        let all_favorites = count > 0 && grid.selection_is_favorite();
        drop(grid);
        ui.global::<GridState>()
            .set_selected_count(count_i32(count));
        let library = ui.global::<Library>();
        let number = format_count_number(count as u64);
        library.set_selection_label(
            match self.locale.get() {
                UiLocale::ZhCn => format!("已选择 {number} 项"),
                UiLocale::En => format!("{number} selected"),
            }
            .into(),
        );
        library.set_selection_is_favorite(all_favorites);
    }

    pub(super) fn selected_ids(&self) -> Vec<FileId> {
        self.grid
            .try_borrow()
            .map(|grid| grid.selected_ids())
            .unwrap_or_default()
    }

    fn targets(&self, from_menu: bool) -> Vec<FileId> {
        if from_menu {
            self.browse.menu_items.borrow().clone()
        } else {
            self.selected_ids()
        }
    }

    pub(super) fn prepare_menu(&self, index: i32) {
        let Ok(mut grid) = self.grid.try_borrow_mut() else {
            return;
        };
        let items = grid.menu_items(index);
        let favorites = grid.are_favorites(&items);
        let is_local = usize::try_from(index).is_ok_and(|index| grid.local_path(index).is_some());
        drop(grid);
        self.with_ui(|_, ui| {
            let library = ui.global::<Library>();
            library.set_menu_is_single(items.len() == 1);
            library.set_menu_is_favorite(favorites);
            library.set_menu_is_local(is_local);
        });
        self.browse.menu_items.replace(items);
    }

    /// Name of a single photo, or how many there are.
    fn describe(&self, items: &[FileId]) -> String {
        let name = match items {
            [only] => self.grid.try_borrow().ok().and_then(|grid| {
                let index = grid.index_of(*only)?;
                grid.item_filename(index)
            }),
            _ => None,
        };
        name.unwrap_or_else(|| self.photo_count(items.len()))
    }

    /// Position of the photo that the open menu is about.
    fn menu_index(&self) -> Option<usize> {
        let item = *self.browse.menu_items.borrow().first()?;
        self.grid.try_borrow().ok()?.index_of(item)
    }

    /// Changes the library in the background. [`Self::edit_finished`] reports the result.
    pub(super) fn edit(&self, edit: LibraryEdit) {
        if let Ok(grid) = self.grid.try_borrow() {
            grid.send(CoreCommand::Edit(edit));
        }
    }

    fn toggle_favorite(&self, items: Vec<FileId>) {
        let favorite = !self
            .grid
            .try_borrow()
            .is_ok_and(|grid| grid.are_favorites(&items));
        if !items.is_empty() {
            self.edit(LibraryEdit::SetFavorite { items, favorite });
        }
    }

    pub(super) fn ask_to_recycle(&self, items: Vec<FileId>) {
        if !items.is_empty() {
            let text = self.describe(&items);
            self.show_dialog(LibraryDialog::Recycle, items, &text);
        }
    }

    fn show_dialog(&self, dialog: LibraryDialog, items: Vec<FileId>, text: &str) {
        let label = if items.is_empty() {
            String::new()
        } else {
            self.describe(&items)
        };
        self.browse.dialog_items.replace(items);
        self.with_ui(|_, ui| {
            let library = ui.global::<Library>();
            library.set_dialog_text(text.into());
            library.set_menu_label(label.into());
            library.set_dialog(dialog);
        });
    }

    fn confirm_dialog(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let library = ui.global::<Library>();
        let (dialog, text) = (library.get_dialog(), library.get_dialog_text());
        let items = self.browse.dialog_items.take();
        library.set_dialog(LibraryDialog::None);
        let edit = match (dialog, self.browse.album()) {
            (LibraryDialog::RenameAlbum, Some(id)) => {
                let album = self
                    .browse
                    .albums
                    .borrow()
                    .iter()
                    .find(|a| a.id == id)
                    .cloned();
                if let Some(album) = album
                    && crate::format::display_path(&album.path)
                        == library.get_rename_path().as_str()
                {
                    self.rename_folder_album(album, text.into());
                }
                return;
            }
            (LibraryDialog::Recycle, _) => LibraryEdit::Recycle { items },
            _ => return,
        };
        self.edit(edit);
    }

    fn rename_folder_album(&self, album: AlbumSummary, name: String) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        if paths.data_dir.starts_with(&album.path) || paths.cache_dir.starts_with(&album.path) {
            self.set_status(self.locale.get().pick(
                "This folder contains your library data and can’t be renamed",
                "此文件夹包含图库数据，无法重命名",
            ));
            return;
        }
        self.spawn_task(
            "albumen-rename-folder",
            move || albumen_core_api::albums::rename_folder(&album, &name, &paths.config_path()),
            |shell, result| {
                if let Err(error) = result {
                    shell.show_edit_error(error);
                    return;
                }
                if let Some(settings) = shell.settings.borrow_mut().as_mut() {
                    settings.reload_roots();
                }
                shell.with_ui(|shell, ui| shell.sync_settings(ui));
                shell.open_view(AppView::Albums);
                shell.configure_library();
                shell.rescan(albumen_core_api::ScanScope {
                    full: true,
                    ..Default::default()
                });
            },
        );
    }

    fn show_edit_error(&self, error: EditError) {
        let locale = self.locale.get();
        self.set_status(match error {
            EditError::InvalidName => {
                locale.pick("Enter a valid folder name", "请输入有效的文件夹名称")
            }
            EditError::NameTaken => locale.pick(
                "A file or folder already has this name",
                "已有同名文件或文件夹",
            ),
            EditError::Storage => locale.pick(
                "Couldn’t save. Check the drive and permissions.",
                "无法保存，请检查磁盘和权限",
            ),
            EditError::Recovery => locale.pick(
                "Folder renamed, but settings could not be saved. Add the new folder in Settings.",
                "文件夹已重命名，但设置保存失败。请在设置中添加新路径。",
            ),
        });
    }

    fn show_in_folder(&self) {
        let path = self.menu_index().and_then(|index| {
            let grid = self.grid.try_borrow().ok()?;
            grid.local_path(index)
        });
        if let Some(path) = path {
            self.look_up(
                "albumen-show-in-folder",
                move || show_in_folder(&path).is_ok(),
                |shell, shown| {
                    if !shown {
                        shell.set_status(
                            shell
                                .locale
                                .get()
                                .pick("Couldn’t open the file manager", "无法打开文件管理器"),
                        );
                    }
                },
            );
        }
    }

    pub(super) fn edit_finished(&self, report: EditReport) {
        let locale = self.locale.get();
        let outcome = match report.result {
            Ok(outcome) => outcome,
            Err(e) => return self.show_edit_error(e),
        };
        let count = self.photo_count(outcome.changed);
        let zh = locale == UiLocale::ZhCn;
        let message = match report.edit {
            LibraryEdit::SetFavorite { favorite, .. } => match (zh, favorite) {
                (true, true) => format!("已收藏 {count}"),
                (true, false) => format!("已取消收藏 {count}"),
                (false, true) => format!("{count} added to favorites"),
                (false, false) => format!("{count} removed from favorites"),
            },
            LibraryEdit::Recycle { .. } => {
                self.evict_recycled(&outcome.recycled);
                match (zh, outcome.skipped) {
                    (true, 0) => format!("已将 {count}移到回收站"),
                    (false, 0) => format!("{count} moved to the Recycle Bin"),
                    (true, skipped) => {
                        format!("已将 {count}移到回收站，另有 {skipped} 项无法移动")
                    }
                    (false, skipped) => {
                        format!("{count} moved to the Recycle Bin, {skipped} could not be moved")
                    }
                }
            }
        };
        self.set_status(message);
    }
}

/// Everything about a place that the window shows.
struct Place {
    view: AppView,
    shows_grid: bool,
    /// Number of photos, if the place has a photo grid.
    photos: Option<usize>,
    favorites: usize,
    title: String,
    crumbs: Vec<String>,
    highest_rating: i8,
}

/// Whether `dir` is `folder` or somewhere below it. The root contains everything.
fn contains(folder: &str, dir: &str) -> bool {
    folder.is_empty()
        || dir
            .strip_prefix(folder)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn root_name(roots: &[FolderSummary], root: VolumeId) -> String {
    let found = roots.iter().find(|folder| folder.root == root);
    found.map_or_else(String::new, |folder| folder.name.clone())
}

fn count_label(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format_count_number(count as u64)
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let library = ui.global::<Library>();
    with_shell(|shell| library.set_cards(ModelRc::from(shell.browse.cards.clone())));
    library.on_open_view(|view| with_shell(|shell| shell.open_view(view)));
    library.on_open_album(|index| {
        with_shell(|shell| shell.open_nav_album(index));
    });
    library.on_open_folder(|index| {
        with_shell(|shell| {
            let folders = shell.nav_folders(&shell.browse.roots.borrow());
            let folder = usize::try_from(index).ok().and_then(|i| folders.get(i));
            if let Some(folder) = folder {
                shell.open_folder(folder.root, folder.dir.clone());
            }
        });
    });
    library.on_open_card(|index| with_shell(|shell| shell.open_card(index)));
    library.on_open_crumb(|level| with_shell(|shell| shell.open_crumb(level)));
    library.on_go_back(|| with_shell(AppShell::go_back));
    library.on_toggle_favorite(|menu| {
        with_shell(|shell| shell.toggle_favorite(shell.targets(menu)));
    });
    library.on_edit_info(|menu| with_shell(|shell| shell.edit_info_of(shell.targets(menu))));
    library.on_recycle(|menu| with_shell(|shell| shell.ask_to_recycle(shell.targets(menu))));
    library.on_show_in_folder(|| with_shell(AppShell::show_in_folder));
    library.on_open_from_menu(|| {
        with_shell(|shell| {
            if let Some(index) = shell.menu_index() {
                shell.open_grid_item(index);
            }
        });
    });
    library.on_select_from_menu(|| {
        with_shell(|shell| {
            if let Some(index) = shell.menu_index() {
                if let Ok(mut grid) = shell.grid.try_borrow_mut() {
                    grid.select_item(index);
                }
                shell.selection_changed();
            }
        });
    });
    library.on_confirm_dialog(|| with_shell(AppShell::confirm_dialog));
}

#[cfg(test)]
mod tests {
    use super::contains;

    #[test]
    fn a_folder_contains_itself_and_what_is_below() {
        assert!(contains("2024", "2024"));
        assert!(contains("2024", "2024/Rome"));
        assert!(contains("", "2024"));
        assert!(!contains("2024", "2024-05"));
        assert!(!contains("2024/Rome", "2024"));
    }
}
