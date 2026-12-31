//! The part of the library that is shown: everything, a folder, an album or a search.
//!
//! Every collection uses the same timeline, so the interface needs a single grid.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use albumen_model::{FileId, VolumeId};

use super::TimelineSection;
use super::snapshot::Snapshot;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Collection {
    #[default]
    All,
    Favorites,
    Album(i64),
    /// Photos in a folder and all folders below. `dir` is relative to the root and uses `/`.
    Folder {
        root: VolumeId,
        dir: String,
    },
    /// The result of a search.
    Items(Arc<[FileId]>),
}

/// A group of photos to choose from, with one of them as its picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumSummary {
    pub path: std::path::PathBuf,
    pub root: std::path::PathBuf,
    pub offline: bool,
    pub id: i64,
    pub name: String,
    pub count: usize,
    pub cover: Option<FileId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSummary {
    pub root: VolumeId,
    /// Relative to the root, empty for the root itself.
    pub dir: String,
    pub name: String,
    /// Photos in this folder and all folders below.
    pub count: usize,
    pub cover: Option<FileId>,
    pub is_offline: bool,
}

/// A collection of one snapshot. Positions count from the newest photo.
#[derive(Debug, Default)]
pub(super) struct View {
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) collection: Collection,
    /// Rows of the snapshot, or `None` if all of them are shown.
    rows: Option<Vec<u32>>,
    sections: Vec<TimelineSection>,
}

impl View {
    pub(super) fn new(snapshot: Arc<Snapshot>, collection: Collection) -> Self {
        let rows = match &collection {
            Collection::All => None,
            Collection::Favorites => Some(snapshot.favorite_rows.clone()),
            Collection::Album(id) => Some(snapshot.album_rows(*id)),
            // A lone configured root already has the full timeline and headings.
            Collection::Folder { root, dir }
                if dir.is_empty()
                    && matches!(snapshot.roots.as_slice(), [only] if only.volume == *root) =>
            {
                None
            }
            Collection::Folder { root, dir } => Some(snapshot.folder_rows(*root, dir)),
            Collection::Items(ids) => {
                let mut rows: Vec<u32> = ids.iter().filter_map(|&id| snapshot.row_of(id)).collect();
                rows.sort_unstable();
                rows.dedup();
                Some(rows)
            }
        };
        let sections = rows
            .as_ref()
            .map_or_else(Vec::new, |rows| snapshot.sections_of(rows));
        Self {
            snapshot,
            collection,
            rows,
            sections,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.rows.as_ref().map_or(self.snapshot.len(), Vec::len)
    }

    pub(super) fn sections(&self) -> &[TimelineSection] {
        match self.rows {
            Some(_) => &self.sections,
            None => &self.snapshot.sections,
        }
    }

    /// Row of the snapshot at `index`.
    pub(super) fn row(&self, index: usize) -> Option<usize> {
        match &self.rows {
            Some(rows) => usize::try_from(*rows.get(index)?).ok(),
            None => (index < self.snapshot.len()).then_some(index),
        }
    }

    pub(super) fn index_of(&self, id: FileId) -> Option<usize> {
        let row = self.snapshot.row_of(id)?;
        match &self.rows {
            Some(rows) => rows.binary_search(&row).ok(),
            None => usize::try_from(row).ok(),
        }
    }

    /// Day headings count within the collection, not within the library.
    pub(super) fn section_of(&self, index: usize) -> u32 {
        let after = self
            .sections()
            .partition_point(|section| section.first_item_index as usize <= index);
        after.saturating_sub(1) as u32
    }
}

impl Snapshot {
    pub(super) fn albums(&self) -> Vec<AlbumSummary> {
        self.albums
            .iter()
            .map(|album| AlbumSummary {
                path: album.path.clone(),
                root: album.root.clone(),
                offline: album.offline,
                id: album.id,
                name: album.name.clone(),
                count: album.rows.len(),
                cover: self.cover(album.rows.iter().copied()),
            })
            .collect()
    }

    pub(super) fn favorites(&self) -> (usize, Option<FileId>) {
        let rows = &self.favorite_rows;
        (rows.len(), self.cover(rows.iter().copied()))
    }

    /// The configured folders.
    pub(super) fn root_folders(&self) -> Vec<FolderSummary> {
        let mut folders: Vec<FolderSummary> = self
            .roots
            .iter()
            .map(|root| FolderSummary {
                root: root.volume,
                dir: String::new(),
                name: root.path.file_name().map_or_else(
                    || root.path.to_string_lossy().into_owned(),
                    |name| name.to_string_lossy().into_owned(),
                ),
                count: 0,
                cover: None,
                is_offline: !root.is_online,
            })
            .collect();
        for row in self.rows.iter() {
            if let Some(folder) = folders.get_mut(usize::from(row.root)) {
                folder.add(row.id, row.has_picture());
            }
        }
        folders
    }

    /// Folders directly below `dir` that contain photos at any depth.
    pub(super) fn subfolders(&self, volume: VolumeId, dir: &str) -> Vec<FolderSummary> {
        let Some(root) = self.roots.iter().position(|root| root.volume == volume) else {
            return Vec::new();
        };
        let mut folders: BTreeMap<&str, FolderSummary> = BTreeMap::new();
        for (i, row) in self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| usize::from(row.root) == root)
        {
            let Some(rest) = below(self.rows.path(i), dir) else {
                continue;
            };
            let Some((name, _)) = rest.split_once('/') else {
                continue;
            };
            folders
                .entry(name)
                .or_insert_with(|| FolderSummary {
                    root: volume,
                    dir: if dir.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{dir}/{name}")
                    },
                    name: name.to_owned(),
                    count: 0,
                    cover: None,
                    is_offline: !self.roots[root].is_online,
                })
                .add(row.id, row.has_picture());
        }
        folders.into_values().collect()
    }

    /// All folders with photos at any depth, each right before the folders inside of it.
    pub(super) fn folder_tree(&self) -> Vec<FolderSummary> {
        let mut tree = self.root_folders();
        let mut counts: HashMap<(u16, &str), usize> = HashMap::new();
        for (root, path, rows) in self.album_paths() {
            let Some((dir, _)) = path.rsplit_once('/') else {
                continue;
            };
            let count = rows.len();
            let mut above = Some(dir);
            while let Some(dir) = above {
                *counts.entry((root, dir)).or_default() += count;
                above = dir.rsplit_once('/').map(|(parent, _)| parent);
            }
        }
        for ((at, dir), count) in counts {
            let root = &self.roots[usize::from(at)];
            tree.push(FolderSummary {
                root: root.volume,
                dir: dir.to_owned(),
                name: dir.rsplit('/').next().unwrap_or(dir).to_owned(),
                count,
                cover: None,
                is_offline: !root.is_online,
            });
        }
        let place = |volume| self.roots.iter().position(|root| root.volume == volume);
        // Compared by parts, or "a b" would come between "a" and "a/b".
        tree.sort_by(|a, b| {
            place(a.root)
                .cmp(&place(b.root))
                .then_with(|| a.dir.split('/').cmp(b.dir.split('/')))
        });
        tree
    }

    /// One representative file per immediate parent, with all its timeline
    /// positions. Prefix matching is identical for every photo in that album.
    fn album_paths(&self) -> impl Iterator<Item = (u16, &str, &[u32])> {
        self.albums.iter().filter_map(|album| {
            let first = *album.rows.first()? as usize;
            Some((
                self.rows[first].root,
                self.rows.path(first),
                album.rows.as_slice(),
            ))
        })
    }

    fn folder_rows(&self, volume: VolumeId, dir: &str) -> Vec<u32> {
        let mut result = Vec::new();
        for (root, path, rows) in self.album_paths() {
            if self.roots[usize::from(root)].volume == volume && below(path, dir).is_some() {
                result.extend_from_slice(rows);
            }
        }
        result.sort_unstable();
        result
    }

    fn cover(&self, rows: impl Iterator<Item = u32> + Clone) -> Option<FileId> {
        let mut rows = rows.map(|row| &self.rows[row as usize]);
        rows.clone()
            .find(|row| row.has_picture())
            .or_else(|| rows.next())
            .map(|row| row.id)
    }
}

impl FolderSummary {
    fn add(&mut self, id: FileId, has_picture: bool) {
        self.count += 1;
        // Rows are sorted, so this is the newest photo that can be shown.
        if self.cover.is_none() && has_picture {
            self.cover = Some(id);
        }
    }
}

/// The part of `path` below the folder `dir`.
fn below<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        return Some(path);
    }
    path.strip_prefix(dir)?.strip_prefix('/')
}
