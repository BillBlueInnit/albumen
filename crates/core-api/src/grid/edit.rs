//! Favorites, albums and deleting. Runs on a thread of its own, so that an edit takes
//! effect at once even while a long scan is running.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::time::{SystemTime, UNIX_EPOCH};

use albumen_db::{LibraryDb, open_index_reader};
use albumen_model::{ContentHash, FileId};

use super::{CoreEvent, SharedState};
use crate::EnginePaths;
use crate::albums::{AlbumsError, AlbumsService, FavoriteUpdate};
use crate::closing::Unwritten;
use crate::dedupe::{DedupeService, ResolvedDuplicatePath};

/// A change to the library that the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryEdit {
    SetFavorite {
        items: Vec<FileId>,
        favorite: bool,
    },
    /// Moves files to the recycle bin. Never deletes them for good.
    Recycle {
        items: Vec<FileId>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditOutcome {
    /// Photos that were changed.
    pub changed: usize,
    /// Photos that were left alone, for example because their drive is missing.
    pub skipped: usize,
    /// Files that are in the recycle bin now.
    pub recycled: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    Recovery,
    InvalidName,
    /// Another album has this name.
    NameTaken,
    /// The database could not be changed.
    Storage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditReport {
    pub edit: LibraryEdit,
    pub result: Result<EditOutcome, EditError>,
}

impl From<AlbumsError> for EditError {
    fn from(err: AlbumsError) -> Self {
        match err {
            AlbumsError::InvalidInput(_) => Self::InvalidName,
            _ => Self::Storage,
        }
    }
}

#[derive(Debug)]
pub(super) enum EditJob {
    Apply(LibraryEdit, Unwritten),
    /// The databases were changed by another part of the app.
    Reload,
    Stop,
}

pub(super) fn run(paths: &EnginePaths, shared: &Arc<SharedState>, inbox: &Receiver<EditJob>) {
    while let Ok(job) = inbox.recv() {
        let report = match job {
            EditJob::Apply(edit, unwritten) => {
                let result = apply(paths, &edit);
                drop(unwritten);
                Some(EditReport { result, edit })
            }
            EditJob::Reload => None,
            EditJob::Stop => return,
        };
        if report.is_some() {
            shared.pending_edits.fetch_sub(1, Ordering::Release);
        }
        if shared.shutdown_flag.load(Ordering::Acquire) {
            continue;
        }
        let failed = report.as_ref().is_some_and(|report| report.result.is_err());
        if !failed && matches!(shared.republish(paths), Ok(true)) {
            shared.emit(CoreEvent::LibraryChanged, None);
        }
        if let Some(report) = report {
            shared.emit(CoreEvent::EditFinished(Box::new(report)), None);
        }
    }
}

fn apply(paths: &EnginePaths, edit: &LibraryEdit) -> Result<EditOutcome, EditError> {
    let mut library = LibraryDb::open(&paths.library_db_path(), &paths.backups_dir())
        .map_err(|_| EditError::Storage)?;
    let library = &mut library;
    let now = now_ms();
    match edit {
        LibraryEdit::SetFavorite { items, favorite } => {
            let hashes = hashes_of(paths, items)?;
            for &content_hash in &hashes {
                let update = FavoriteUpdate {
                    content_hash,
                    is_favorite: *favorite,
                };
                AlbumsService::set_favorite(library, update, now)?;
            }
            Ok(outcome(items, hashes.len()))
        }
        LibraryEdit::Recycle { items } => recycle(paths, items),
    }
}

fn outcome(items: &[FileId], changed: usize) -> EditOutcome {
    EditOutcome {
        changed,
        skipped: items.len() - changed,
        ..EditOutcome::default()
    }
}

/// Favorites and albums belong to the content of a photo, so they survive renaming.
fn hashes_of(paths: &EnginePaths, items: &[FileId]) -> Result<Vec<ContentHash>, EditError> {
    let reader = open_index_reader(&paths.index_db_path()).map_err(|_| EditError::Storage)?;
    let mut hashes = Vec::with_capacity(items.len());
    for &id in items {
        let item = reader.get_item_by_id(id).map_err(|_| EditError::Storage)?;
        hashes.extend(item.and_then(|item| item.entry.content_hash));
    }
    Ok(hashes)
}

fn recycle(paths: &EnginePaths, items: &[FileId]) -> Result<EditOutcome, EditError> {
    let index = paths.index_db_path();
    let files =
        DedupeService::resolve_member_paths(&index, items).map_err(|_| EditError::Storage)?;
    let mut movies = DedupeService::live_movies(&index, items).map_err(|_| EditError::Storage)?;
    let mut recycled = Vec::new();
    let mut gone = Vec::new();
    let mut photos = 0;
    let mut recycle = |file: ResolvedDuplicatePath| {
        let movable = file.is_online && !file.is_cloud_placeholder;
        let moved =
            movable && AlbumsService::move_items_to_recycle_bin(&[Path::new(&file.path)]).is_ok();
        if moved {
            gone.push(file.file_id);
            recycled.push(file.path);
        }
        moved
    };
    // One at a time: a file that cannot be moved must not keep the others.
    for file in files {
        let movie = movies.remove(&file.file_id);
        if recycle(file) {
            photos += 1;
            // The movie goes with its photo. If that fails, it stays as a video of its own.
            if let Some(movie) = movie {
                recycle(movie);
            }
        }
    }
    DedupeService::mark_missing(&index, &gone).map_err(|_| EditError::Storage)?;
    Ok(EditOutcome {
        recycled,
        ..outcome(items, photos)
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| i64::try_from(time.as_millis()).unwrap_or(0))
}
