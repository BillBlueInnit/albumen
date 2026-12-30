//! Photos that were opened from the file manager. The viewer goes through their folder, with
//! the same strip and the same speed as in the library.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::AppShell;
use albumen_core_api::model::FileId;
use albumen_core_api::paths::AppPaths;
use albumen_core_api::viewer::enumerate_siblings;
use albumen_core_api::{CoreCommand, FolderFiles};
/// The folder that the open photo is in.
#[derive(Debug, Default)]
pub(super) struct OpenFolder {
    files: Arc<FolderFiles>,
    ids: HashMap<PathBuf, FileId>,
}

impl OpenFolder {
    fn new(files: FolderFiles) -> Self {
        let ids = files.iter().map(|(id, path)| (path.to_path_buf(), id));
        Self {
            ids: ids.collect(),
            files: Arc::new(files),
        }
    }
}

impl AppShell {
    /// Whether the viewer goes through a folder instead of a part of the library.
    pub(super) fn in_folder(&self) -> bool {
        self.viewer_folder.borrow().is_some()
    }

    /// Lists the folder of a photo that was just opened. Folders can be large, and on a
    /// network drive this may take seconds.
    pub(crate) fn list_folder(&self, opened: &Path) {
        let known = opened.parent().and_then(|dir| {
            let grid = self.grid.try_borrow().ok()?;
            Some(grid.files_in(dir))
        });
        let known = known.unwrap_or_default();
        let journal = self.paths.as_ref().map(AppPaths::poison_journal_path);
        let opened = opened.to_path_buf();
        self.spawn_task(
            "albumen-list-folder",
            move || {
                let paths = enumerate_siblings(&opened);
                let files = paths.iter().map(|path| {
                    let name = path.file_name().and_then(|name| name.to_str());
                    let known = name.and_then(|name| known.get(name).copied());
                    (path.clone(), known)
                });
                let folder = OpenFolder::new(FolderFiles::new(files.collect(), journal));
                (opened, paths, folder)
            },
            |shell, (opened, paths, folder)| shell.folder_listed(&opened, paths, folder),
        );
    }

    fn folder_listed(&self, opened: &Path, paths: Vec<PathBuf>, folder: OpenFolder) {
        let is_current = self
            .viewer
            .try_borrow_mut()
            .is_ok_and(|mut viewer| viewer.set_folder(opened, paths));
        if !is_current {
            return;
        }
        self.use_folder_files(&folder.files);
        self.viewer_folder.replace(Some(folder));
        self.match_folder();
        self.show_neighbours();
    }

    /// Shows what depends on the photos around the open one.
    fn show_neighbours(&self) {
        self.update_viewport(false, |_| {});
        self.with_ui(Self::sync_viewer_item);
        self.load_previews_around();
    }

    fn use_folder_files(&self, files: &Arc<FolderFiles>) {
        if let Ok(grid) = self.grid.try_borrow() {
            grid.send(CoreCommand::UseFiles(files.clone()));
        }
    }

    pub(super) fn leave_folder(&self) {
        if self.viewer_folder.take().is_some() {
            self.use_folder_files(&Arc::default());
        }
    }

    /// Files of the folder that belong to the library can be favorites and be deleted.
    fn match_folder(&self) {
        let folder = self.viewer_folder.borrow();
        let Some(folder) = &*folder else { return };
        let mut dirs: HashMap<&Path, HashMap<String, FileId>> = HashMap::new();
        let Ok(grid) = self.grid.try_borrow() else {
            return;
        };
        let known = folder.ids.keys().filter_map(|path| {
            let dir = path.parent()?;
            let files = dirs.entry(dir).or_insert_with(|| grid.files_in(dir));
            let id = files.get(path.file_name()?.to_str()?)?;
            Some((path.clone(), *id))
        });
        self.viewer_items.replace(known.collect());
    }

    /// The library was opened or changed while a folder is shown.
    pub(super) fn library_changed_below_folder(&self) {
        if self.in_folder() {
            self.match_folder();
            self.with_ui(Self::sync_viewer_item);
        }
    }

    /// Another core takes requests from now on. It has to know the files, too.
    pub(super) fn tell_core_about_folder(&self) {
        let files = self.viewer_folder.borrow();
        let files = files.as_ref().map(|folder| folder.files.clone());
        if let Some(files) = files {
            self.use_folder_files(&files);
            self.show_neighbours();
        }
    }

    /// What pictures of a file are asked for with, whether the library knows it or not.
    pub(super) fn picture_id(&self, path: &Path) -> Option<FileId> {
        match &*self.viewer_folder.borrow() {
            Some(folder) => folder.ids.get(path).copied(),
            None => self.viewer_items.borrow().get(path).copied(),
        }
    }

    /// A file that the viewer can go to, by its position.
    pub(super) fn picture_near(&self, position: usize) -> Option<(FileId, PathBuf)> {
        let viewer = self.viewer.try_borrow().ok()?;
        let path = viewer.siblings().get(position)?;
        Some((self.picture_id(path)?, path.clone()))
    }
}
