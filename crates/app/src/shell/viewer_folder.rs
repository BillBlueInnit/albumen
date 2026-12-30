//! Photos that were opened from the file manager. The viewer goes through their folder, with
//! the same strip and the same speed as in the library.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::AppShell;
use albumen_core_api::live::{FolderListing, clip_inside, list_with_decisions};
use albumen_core_api::model::FileId;
use albumen_core_api::paths::AppPaths;
use albumen_core_api::playback::{Movie, playback_supported};
use albumen_core_api::viewer::is_video;
use albumen_core_api::{CoreCommand, FolderFiles};

/// The folder that the open photo is in.
#[derive(Debug, Default)]
pub(super) struct OpenFolder {
    files: Arc<FolderFiles>,
    ids: HashMap<PathBuf, FileId>,
    /// The moving part of the photos that were looked at, if they have one.
    clips: RefCell<HashMap<PathBuf, Option<Movie>>>,
}

impl OpenFolder {
    fn new(files: FolderFiles, clips: &HashMap<PathBuf, PathBuf>) -> Self {
        let ids = files.iter().map(|(id, path)| (path.to_path_buf(), id));
        let clips = clips.iter().map(|(photo, movie)| {
            let path = movie.clone();
            (photo.clone(), Some(Movie { path, part: None }))
        });
        Self {
            clips: RefCell::new(clips.collect()),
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
        let paths = self.paths.clone();
        let opened = opened.to_path_buf();
        self.spawn_task(
            "albumen-list-folder",
            move || {
                let decisions = paths
                    .as_ref()
                    .and_then(|paths| {
                        albumen_core_api::LibraryDb::open(
                            &paths.library_db_path(),
                            &paths.backups_dir(),
                        )
                        .ok()
                    })
                    .and_then(|db| db.live_decisions().ok());
                let supported = playback_supported() && decisions.is_some();
                let listing =
                    list_with_decisions(&opened, &decisions.unwrap_or_default(), supported);
                let files = listing.files.iter().map(|path| {
                    let name = path.file_name().and_then(|name| name.to_str());
                    let known = name.and_then(|name| known.get(name).copied());
                    (path.clone(), known)
                });
                let files = FolderFiles::new(files.collect(), journal);
                let folder = OpenFolder::new(files, &listing.clips);
                (opened, listing, folder)
            },
            |shell, (opened, listing, folder)| shell.folder_listed(&opened, listing, folder),
        );
    }

    fn folder_listed(&self, opened: &Path, listing: FolderListing, folder: OpenFolder) {
        let photo = listing.photo_of(opened).cloned();
        let is_current = self.viewer.try_borrow_mut().is_ok_and(|mut viewer| {
            if photo.is_some() {
                // It is replaced below.
                viewer.is_only(opened)
            } else {
                viewer.set_folder(opened, listing.files.clone())
            }
        });
        if !is_current {
            return;
        }
        self.use_folder_files(&folder.files);
        self.viewer_folder.replace(Some(folder));
        self.match_folder();
        if let Some(photo) = photo {
            self.open_whole(&photo, listing.files);
        } else {
            self.look_for_clip(opened);
        }
        self.show_neighbours();
    }

    /// The moving part of a photo in the folder. `None` if nobody has looked for it yet.
    pub(super) fn folder_clip(&self, photo: &Path) -> Option<Option<Movie>> {
        let folder = self.viewer_folder.borrow();
        folder.as_ref()?.clips.borrow().get(photo).cloned()
    }

    /// Looks for a movie inside of the open photo. This reads the whole file, so only photos
    /// that the user stays at are looked at.
    pub(super) fn look_for_clip(&self, photo: &Path) {
        if !self.in_folder()
            || is_video(photo)
            || self.folder_clip(photo).is_some()
            || !playback_supported()
        {
            return;
        }
        let photo = photo.to_path_buf();
        self.spawn_task(
            "albumen-find-clip",
            move || {
                let part = clip_inside(&photo);
                (photo, part)
            },
            |shell, (path, part)| {
                if let Some(folder) = &*shell.viewer_folder.borrow() {
                    let part = part.map(Some);
                    let movie = part.map(|part| Movie {
                        path: path.clone(),
                        part,
                    });
                    folder.clips.borrow_mut().insert(path, movie);
                }
                shell.with_ui(Self::sync_live);
            },
        );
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
