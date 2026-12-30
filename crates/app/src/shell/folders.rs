//! Choosing any folder of the library from a list (`folder-picker.slint`).
//!
//! The row of folders above the photos only has room for a few. This list has all of them,
//! as a tree or as the result of a search.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use albumen_core_api::FolderSummary;
use albumen_core_api::model::VolumeId;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{AppShell, count_i32, with_shell};
use crate::format::format_count_number;
use crate::{AppWindow, FolderPicker, FolderRow};

type Place = (VolumeId, String);

#[derive(Default)]
pub(super) struct Folders {
    list: RefCell<FolderList>,
    rows: Rc<VecModel<FolderRow>>,
}

/// All folders and which of them are listed.
#[derive(Debug, Default)]
struct FolderList {
    /// Each folder comes right before those inside of it.
    all: Vec<FolderSummary>,
    /// Folders whose contents are listed as well.
    unfolded: HashSet<Place>,
    /// Lowercase words, all of which have to occur.
    words: Vec<String>,
    /// Positions in `all`.
    listed: Vec<usize>,
}

impl FolderList {
    /// `all` with a single root leaves the root out, because it would be the only entry at
    /// its level.
    fn new(mut all: Vec<FolderSummary>, open: Option<&Place>) -> Self {
        if all.iter().filter(|folder| folder.dir.is_empty()).count() == 1 {
            all.retain(|folder| !folder.dir.is_empty());
        }
        let mut list = Self {
            all,
            ..Self::default()
        };
        // The open folder is in view, with what is inside of it.
        if let Some((root, dir)) = open {
            list.unfolded.insert((*root, String::new()));
            let ends = dir.match_indices('/').map(|(at, _)| at);
            for end in ends.chain([dir.len()]) {
                list.unfolded.insert((*root, dir[..end].to_owned()));
            }
        }
        list.update();
        list
    }

    fn has_root_level(&self) -> bool {
        self.all.iter().any(|folder| folder.dir.is_empty())
    }

    fn search(&mut self, query: &str) {
        self.words = query.split_whitespace().map(str::to_lowercase).collect();
        self.update();
    }

    fn update(&mut self) {
        let is_listed = |folder: &FolderSummary| {
            if self.words.is_empty() {
                self.is_unfolded_to(folder)
            } else {
                self.matches(folder)
            }
        };
        let all = self.all.iter().enumerate();
        self.listed = all
            .filter(|(_, folder)| is_listed(folder))
            .map(|(at, _)| at)
            .collect();
    }

    /// Whether every folder above is unfolded.
    fn is_unfolded_to(&self, folder: &FolderSummary) -> bool {
        let is_unfolded = |dir: &str| self.unfolded.contains(&(folder.root, dir.to_owned()));
        let below_root = folder.dir.is_empty() || !self.has_root_level() || is_unfolded("");
        let mut above = folder.dir.match_indices('/');
        below_root && above.all(|(at, _)| is_unfolded(&folder.dir[..at]))
    }

    /// Words may describe the way to a folder, but at least one has to be in its own name.
    /// Otherwise, the name of a year would list everything inside of it.
    fn matches(&self, folder: &FolderSummary) -> bool {
        let name = folder.name.to_lowercase();
        let path = format!("{}/{}", self.root_name(folder), folder.dir).to_lowercase();
        let mut words = self.words.iter();
        words.clone().any(|word| name.contains(word))
            && words.all(|word| path.contains(word) || name.contains(word))
    }

    fn root_name(&self, folder: &FolderSummary) -> &str {
        let mut all = self.all.iter();
        let root = all.find(|root| root.root == folder.root && root.dir.is_empty());
        root.map_or("", |root| &root.name)
    }

    /// The folders above, for telling folders of the same name apart.
    fn way_to(&self, folder: &FolderSummary) -> String {
        let root = (!folder.dir.is_empty()).then(|| self.root_name(folder));
        let above = folder.dir.rsplit_once('/').map(|(above, _)| above);
        let parts = root
            .into_iter()
            .chain(above.into_iter().flat_map(|a| a.split('/')));
        let parts: Vec<&str> = parts.filter(|part| !part.is_empty()).collect();
        parts.join(" › ")
    }

    fn rows(&self, open: Option<&Place>) -> Vec<FolderRow> {
        let searching = !self.words.is_empty();
        let has_root_level = self.has_root_level();
        let row = |&at: &usize| {
            let folder = &self.all[at];
            let place = (folder.root, folder.dir.clone());
            let depth = match folder.dir.is_empty() {
                _ if searching => 0,
                true => 0,
                false => folder.dir.matches('/').count() + usize::from(has_root_level),
            };
            FolderRow {
                label: folder.name.as_str().into(),
                way: if searching {
                    self.way_to(folder).into()
                } else {
                    Default::default()
                },
                count: format_count_number(folder.count as u64).into(),
                depth: count_i32(depth),
                has_folders: !searching && self.has_folders(at),
                is_unfolded: self.unfolded.contains(&place),
                is_offline: folder.is_offline,
                is_open: open == Some(&place),
            }
        };
        self.listed.iter().map(row).collect()
    }

    fn has_folders(&self, at: usize) -> bool {
        let folder = &self.all[at];
        self.all.get(at + 1).is_some_and(|next| {
            next.root == folder.root
                && (folder.dir.is_empty()
                    || next
                        .dir
                        .strip_prefix(&*folder.dir)
                        .is_some_and(|rest| rest.starts_with('/')))
        })
    }

    fn folder(&self, row: i32) -> Option<&FolderSummary> {
        let at = *self.listed.get(usize::try_from(row).ok()?)?;
        self.all.get(at)
    }

    /// Lists what is inside of a folder, or stops doing so.
    fn fold(&mut self, row: i32, unfold: bool) {
        if let Some(folder) = self.folder(row) {
            let place = (folder.root, folder.dir.clone());
            if unfold {
                self.unfolded.insert(place);
            } else {
                self.unfolded.remove(&place);
            }
            self.update();
        }
    }

    /// The row of the folder that contains the one in `row`.
    fn row_above(&self, row: i32) -> Option<usize> {
        let folder = self.folder(row)?;
        let above = folder.dir.rsplit_once('/').map_or("", |(above, _)| above);
        self.listed.iter().position(|&at| {
            let other = &self.all[at];
            other.root == folder.root && other.dir == above && other.dir != folder.dir
        })
    }
}

impl AppShell {
    /// How many folders there are to choose from.
    pub(super) fn count_folders(&self) -> usize {
        let grid = self.grid.try_borrow();
        let tree = grid.map_or_else(|_| Vec::new(), |grid| grid.folder_tree());
        FolderList::new(tree, None).all.len()
    }

    fn open_folder_picker(&self) {
        let open = self.open_folder_place();
        let Ok(tree) = self.grid.try_borrow().map(|grid| grid.folder_tree()) else {
            return;
        };
        self.folders
            .list
            .replace(FolderList::new(tree, open.as_ref()));
        self.show_folder_rows();
        let rows = &self.folders.rows;
        let current = rows.iter().position(|row| row.is_open).unwrap_or(0);
        self.with_ui(|_, ui| {
            ui.global::<FolderPicker>().set_current(count_i32(current));
        });
    }

    fn show_folder_rows(&self) {
        let open = self.open_folder_place();
        let rows = self.folders.list.borrow().rows(open.as_ref());
        self.folders.rows.set_vec(rows);
    }

    fn close_folder_picker(&self) {
        self.folders.list.take();
        self.folders.rows.clear();
    }

    fn search_folders(&self, query: &str) {
        self.folders.list.borrow_mut().search(query);
        self.show_folder_rows();
        self.with_ui(|_, ui| ui.global::<FolderPicker>().set_current(0));
    }

    /// Unfolds or folds a row. Where there is nothing to do, the focus goes to the first
    /// folder inside or to the folder above, as in every tree.
    fn fold_folder(&self, row: i32, unfold: bool) {
        let shown = usize::try_from(row).ok();
        let shown = shown.and_then(|row| self.folders.rows.row_data(row));
        let Some(shown) = shown else { return };
        let target = if shown.has_folders && shown.is_unfolded != unfold {
            self.folders.list.borrow_mut().fold(row, unfold);
            self.show_folder_rows();
            None
        } else if unfold {
            shown.has_folders.then_some(row + 1)
        } else {
            let above = self.folders.list.borrow().row_above(row);
            above.map(count_i32)
        };
        if let Some(target) = target {
            self.with_ui(|_, ui| ui.global::<FolderPicker>().set_current(target));
        }
    }

    fn choose_folder(&self, row: i32) {
        let place = self
            .folders
            .list
            .borrow()
            .folder(row)
            .map(|folder| (folder.root, folder.dir.clone()));
        if let Some((root, dir)) = place {
            self.open_folder(root, dir);
        }
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<FolderPicker>();
    with_shell(|shell| state.set_rows(ModelRc::from(shell.folders.rows.clone())));
    state.on_opened(|| with_shell(AppShell::open_folder_picker));
    state.on_closed(|| with_shell(AppShell::close_folder_picker));
    state.on_search(|query| with_shell(|shell| shell.search_folders(&query)));
    state.on_fold(|row, unfold| with_shell(|shell| shell.fold_folder(row, unfold)));
    state.on_choose(|row| with_shell(|shell| shell.choose_folder(row)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(dirs: &[(i64, &str)]) -> Vec<FolderSummary> {
        dirs.iter()
            .map(|&(root, dir)| FolderSummary {
                root: VolumeId(root),
                dir: dir.to_owned(),
                name: match dir.rsplit('/').next() {
                    Some("") | None => ["照片", "Backup"][root as usize].to_owned(),
                    Some(name) => name.to_owned(),
                },
                count: 1,
                cover: None,
                is_offline: false,
            })
            .collect()
    }

    fn labels(list: &FolderList) -> Vec<String> {
        let rows = list.rows(None);
        rows.iter()
            .map(|row| {
                let indent = "  ".repeat(row.depth as usize);
                let way = if row.way.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", row.way)
                };
                format!("{indent}{}{way}", row.label)
            })
            .collect()
    }

    const DIRS: [(i64, &str); 7] = [
        (0, ""),
        (0, "2023"),
        (0, "2023/旅行"),
        (0, "2024"),
        (0, "2024/旅行"),
        (0, "2024/旅行/东京"),
        (0, "2024 raw"),
    ];

    #[test]
    fn the_tree_unfolds_to_the_open_folder() {
        let open = (VolumeId(0), "2024/旅行".to_owned());
        let mut list = FolderList::new(tree(&DIRS), Some(&open));
        assert_eq!(
            labels(&list),
            ["2023", "2024", "  旅行", "    东京", "2024 raw"]
        );
        let rows = list.rows(Some(&open));
        let states: Vec<_> = rows
            .iter()
            .map(|row| (row.has_folders, row.is_unfolded, row.is_open))
            .collect();
        assert_eq!(
            states,
            [
                (true, false, false),
                (true, true, false),
                (true, true, true),
                (false, false, false),
                (false, false, false),
            ]
        );
        assert_eq!(list.row_above(3), Some(2));
        assert_eq!(list.row_above(0), None, "the only root is not listed");
        list.fold(1, false);
        assert_eq!(labels(&list), ["2023", "2024", "2024 raw"]);
        list.fold(0, true);
        assert_eq!(labels(&list), ["2023", "  旅行", "2024", "2024 raw"]);
    }

    #[test]
    fn several_roots_are_a_level_of_their_own() {
        let dirs = [&DIRS[..3], &[(1, ""), (1, "2023")]].concat();
        let mut list = FolderList::new(tree(&dirs), None);
        assert_eq!(labels(&list), ["照片", "Backup"]);
        list.fold(1, true);
        assert_eq!(labels(&list), ["照片", "Backup", "  2023"]);
        assert_eq!(list.row_above(2), Some(1));
    }

    #[test]
    fn a_search_tells_folders_of_the_same_name_apart() {
        let mut list = FolderList::new(tree(&DIRS), None);
        list.search("旅行");
        assert_eq!(labels(&list), ["旅行 (2023)", "旅行 (2024)"]);
        let second = list.folder(1).expect("the second one");
        assert_eq!(second.dir, "2024/旅行", "not the first of that name");
        // The way counts, but not on its own.
        list.search("2024 东京");
        assert_eq!(labels(&list), ["东京 (2024 › 旅行)"]);
        list.search("RAW");
        assert_eq!(labels(&list), ["2024 raw"]);
        list.search("2024");
        assert_eq!(labels(&list), ["2024", "2024 raw"]);
        list.search("nothing");
        assert!(list.rows(None).is_empty() && list.folder(0).is_none());
        list.search(" ");
        assert_eq!(labels(&list), ["2023", "2024", "2024 raw"]);
    }
}
