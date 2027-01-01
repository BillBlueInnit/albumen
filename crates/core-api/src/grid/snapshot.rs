//! The timeline as it was at one moment, read from the index. Never opens a photo.
#![forbid(unsafe_code)]

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use albumen_db::{DbError, IndexReader, LibraryDb, LiveClip};
use albumen_model::{
    ByteRange, ContentHash, DualTime, FileId, FileStatus, ImageFormat, MediaEntry, MediaKind,
    ThumbLocation, VolumeId,
};

use super::{TimelineItem, TimelineSection, civil_from_days};
use crate::engine::valid_rel_path;

const MS_PER_DAY: i64 = 86_400_000;

/// One photo. A library has many of them, so everything the interface can derive is left
/// out until it asks for an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) id: FileId,
    wall_ms: i64,
    utc_ms: i64,
    /// Start of this path in the page, ending where the next path starts.
    path_start: usize,
    thumb: Option<ThumbLocation>,
    width: u32,
    height: u32,
    duration_ms: Option<u32>,
    pub(super) root: u16,
    kind: MediaKind,
    pub(super) is_favorite: bool,
    is_offline: bool,
    is_cloud: bool,
    /// The file is here and can be opened.
    is_local: bool,
    /// The system may have a picture of this file although Albumen has none.
    ask_system: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) sections: Vec<TimelineSection>,
    pub(super) rows: Rows,
    pub(super) roots: Vec<Root>,
    pub(super) albums: Vec<Album>,
    by_id: RowIndex,
    pub(super) favorite_rows: Vec<u32>,
    /// The most stars of any photo, 0 without ratings.
    pub(super) highest_rating: i8,
    clips: HashMap<FileId, LiveClip>,
}

// Keep immutable pages in database order. A scan usually changes only a few
// pages per refresh. Only the 4-byte positions need sorting in timeline order.
const PAGE_ROWS: usize = 1024;

#[derive(Debug, Default, PartialEq, Eq)]
struct Page {
    rows: Vec<Row>,
    paths: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Rows {
    pages: Vec<Arc<Page>>,
    order: Vec<u32>,
}

impl Rows {
    fn push_page(&mut self, mut page: Page, previous: &Self) {
        let start = self.order.len();
        self.order
            .extend((start..start + page.rows.len()).map(|i| i as u32));
        let old = previous.pages.get(self.pages.len());
        if let Some(old) = old
            && old.as_ref() == &page
        {
            self.pages.push(Arc::clone(old));
        } else {
            page.paths.shrink_to_fit();
            self.pages.push(Arc::new(page));
        }
    }

    fn sort(&mut self) {
        let pages = &self.pages;
        self.order.sort_unstable_by_key(|&pos| {
            let pos = pos as usize;
            let row = &pages[pos / PAGE_ROWS].rows[pos % PAGE_ROWS];
            Reverse((row.day(), row.utc_ms, row.id))
        });
    }

    fn locate(&self, i: usize) -> (&Page, usize) {
        let pos = self.order[i] as usize;
        (&self.pages[pos / PAGE_ROWS], pos % PAGE_ROWS)
    }

    pub(super) fn path(&self, i: usize) -> &str {
        let (page, slot) = self.locate(i);
        let end = page
            .rows
            .get(slot + 1)
            .map_or(page.paths.len(), |row| row.path_start);
        &page.paths[page.rows[slot].path_start..end]
    }

    fn get(&self, i: usize) -> Option<&Row> {
        (i < self.len()).then(|| &self[i])
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = &Row> + Clone {
        (0..self.len()).map(|i| &self[i])
    }

    fn len(&self) -> usize {
        self.order.len()
    }
}

impl std::ops::Index<usize> for Rows {
    type Output = Row;
    fn index(&self, i: usize) -> &Row {
        let (page, slot) = self.locate(i);
        &page.rows[slot]
    }
}

/// Most libraries have nearly contiguous SQLite IDs. Cap the direct lookup
/// table at two slots per photo, even after roots are removed or reindexed.
#[derive(Debug, Default, PartialEq, Eq)]
enum RowIndex {
    #[default]
    Empty,
    Dense {
        first: i64,
        slots: Vec<u32>,
    },
    Sparse(Vec<(FileId, u32)>),
}

impl RowIndex {
    fn build(ids: impl ExactSizeIterator<Item = FileId> + Clone) -> Self {
        let Some(FileId(first)) = ids.clone().min() else {
            return Self::Empty;
        };
        let last = ids.clone().max().unwrap_or(FileId(first));
        let span = last.0.abs_diff(first);
        if let Ok(span) = usize::try_from(span)
            && span < ids.len().saturating_mul(2)
        {
            // Timeline counts fit in u32, so MAX is never a valid row index.
            let mut slots = vec![u32::MAX; span + 1];
            for (id, row) in ids.zip(0..) {
                slots[id.0.abs_diff(first) as usize] = row;
            }
            Self::Dense { first, slots }
        } else {
            let mut pairs: Vec<_> = ids.zip(0..).collect();
            pairs.sort_unstable();
            Self::Sparse(pairs)
        }
    }

    fn get(&self, id: FileId) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::Dense { first, slots } => {
                let offset = usize::try_from(id.0.checked_sub(*first)?).ok()?;
                slots.get(offset).copied().filter(|&row| row != u32::MAX)
            }
            Self::Sparse(pairs) => {
                let i = pairs.binary_search_by_key(&id, |(key, _)| *key).ok()?;
                Some(pairs[i].1)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Root {
    pub(super) volume: VolumeId,
    pub(super) path: PathBuf,
    pub(super) is_online: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Album {
    pub(super) path: PathBuf,
    pub(super) root: PathBuf,
    pub(super) offline: bool,
    pub(super) id: i64,
    pub(super) name: String,
    /// In timeline order.
    pub(super) rows: Vec<u32>,
}

/// Where the picture of an item is found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ThumbSource {
    Pack(ThumbLocation),
    System(PathBuf),
}

impl Snapshot {
    /// Reads all items of the volumes in `online` and the last known ones of the other
    /// configured folders.
    pub(super) fn load(
        index: &IndexReader,
        library: &LibraryDb,
        online: &HashSet<VolumeId>,
        configured: &HashSet<PathBuf>,
        previous: &Self,
    ) -> Result<Self, DbError> {
        let favorites: HashSet<ContentHash> = library.list_favorites()?.into_iter().collect();
        let times = crate::capture_time::overridden_times(library)?;
        let mut snapshot = Self::default();
        let mut page = Page::default();
        // A scan can commit between pages. Keep the roots, durations and all
        // item pages on the same snapshot, then release it before sorting.
        index.with_snapshot(|index| {
            snapshot.highest_rating = albumen_db::highest_rating(index)?;
            for volume in index.list_volumes()? {
                let path = PathBuf::from(volume.mount_point);
                let is_online = online.contains(&volume.id);
                if !is_online && !configured.contains(&path) {
                    continue;
                }
                let Ok(root) = u16::try_from(snapshot.roots.len()) else {
                    break;
                };
                snapshot.roots.push(Root {
                    volume: volume.id,
                    path,
                    is_online,
                });
                snapshot.clips.extend(index.live_clips(volume.id)?);
                let mut after = FileId(0);
                while let Some(last) = index.visit_timeline_page(
                    volume.id,
                    after,
                    |entry, path, thumb, duration| {
                        if !valid_rel_path(path) {
                            return;
                        }
                        let hash = entry.content_hash;
                        let mut row =
                            Row::new(entry, root, is_online, page.paths.len(), thumb, duration);
                        if let Some(hash) = hash {
                            row.is_favorite = favorites.contains(&hash);
                            if let Some(time) = times.get(&hash) {
                                row.set_time(*time);
                            }
                        }
                        page.paths.push_str(path);
                        page.rows.push(row);
                        if page.rows.len() == PAGE_ROWS {
                            snapshot
                                .rows
                                .push_page(std::mem::take(&mut page), &previous.rows);
                        }
                    },
                )? {
                    after = last;
                }
            }
            Ok(())
        })?;
        if !page.rows.is_empty() {
            snapshot.rows.push_page(page, &previous.rows);
        }
        snapshot.arrange();
        // Group once, after sorting. Each row contributes exactly once to
        // its immediate parent. An empty ancestor has no album or cover.
        let mut folders = std::collections::BTreeMap::<(u16, &str), Vec<u32>>::new();
        for (i, row) in snapshot.rows.iter().enumerate() {
            let parent = snapshot
                .rows
                .path(i)
                .rsplit_once('/')
                .map_or("", |(dir, _)| dir);
            folders
                .entry((row.root, parent))
                .or_default()
                .push(i as u32);
        }
        for ((index, dir), rows) in folders {
            let root = &snapshot.roots[usize::from(index)];
            let path = if dir.is_empty() {
                root.path.clone()
            } else {
                root.path.join(dir)
            };
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            // A file ID can belong to only one album. Do not reuse an
            // ordinal for a different folder after a rescan.
            let id = rows
                .iter()
                .map(|&i| snapshot.rows[i as usize].id.0)
                .min()
                .unwrap_or_default();
            snapshot.albums.push(Album {
                id,
                name,
                path,
                root: root.path.clone(),
                offline: !root.is_online,
                rows,
            });
        }
        snapshot
            .albums
            .sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
        Ok(snapshot)
    }

    /// Sorts the rows and groups them by day.
    fn arrange(&mut self) {
        self.rows.sort();
        self.sections = self.group(0..self.rows.len() as u32);
        self.by_id = RowIndex::build(self.rows.iter().map(|row| row.id));
        self.favorite_rows = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.is_favorite)
            .map(|(i, _)| i as u32)
            .collect();
    }

    /// Splits rows, given in ascending order, into days.
    fn group(&self, rows: impl Iterator<Item = u32>) -> Vec<TimelineSection> {
        let mut sections: Vec<TimelineSection> = Vec::new();
        let mut current = None;
        for (index, row) in rows.enumerate() {
            let day = self.rows[row as usize].day();
            if current != Some(day) {
                current = Some(day);
                let (year, month, day) = civil_from_days(day);
                sections.push(TimelineSection {
                    section_index: sections.len() as u32,
                    year,
                    month,
                    day,
                    first_item_index: index as u32,
                    item_count: 0,
                });
            }
            if let Some(section) = sections.last_mut() {
                section.item_count += 1;
            }
        }
        sections
    }

    pub(super) fn sections_of(&self, rows: &[u32]) -> Vec<TimelineSection> {
        self.group(rows.iter().copied())
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn album_rows(&self, id: i64) -> Vec<u32> {
        let album = self.albums.iter().find(|album| album.id == id);
        album.map_or_else(Vec::new, |album| album.rows.clone())
    }

    pub(super) fn id(&self, row: usize) -> Option<FileId> {
        Some(self.rows.get(row)?.id)
    }

    pub(super) fn row_of(&self, id: FileId) -> Option<u32> {
        self.by_id.get(id)
    }

    /// The item in `row`, which belongs to day `section` of what is shown.
    pub(super) fn item(&self, i: usize, section: u32) -> Option<TimelineItem> {
        let row = self.rows.get(i)?;
        let (year, month, day) = civil_from_days(row.day());
        let minutes = row.wall_ms.rem_euclid(MS_PER_DAY) / 60_000;
        Some(TimelineItem {
            id: row.id,
            section_index: section,
            filename: self.rows.path(i).rsplit('/').next()?.to_owned(),
            kind: row.kind,
            width: row.width,
            height: row.height,
            year,
            month,
            day,
            hour: (minutes / 60) as u8,
            minute: (minutes % 60) as u8,
            is_favorite: row.is_favorite,
            is_offline: row.is_offline,
            is_cloud_placeholder: row.is_cloud,
            duration_ms: row.duration_ms,
        })
    }

    pub(super) fn local_path(&self, row: usize) -> Option<PathBuf> {
        self.rows.get(row).filter(|row| row.is_local)?;
        self.path(row)
    }

    /// Files directly in `dir`, by their name.
    pub(super) fn files_in(&self, dir: &Path) -> HashMap<String, FileId> {
        let mut files = HashMap::new();
        for (root, path) in (0u16..).zip(self.roots.iter().map(|root| &root.path)) {
            let Some(dir) = super::files::relative_dir(path, dir) else {
                continue;
            };
            for (i, row) in self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.root == root)
            {
                let path = self.rows.path(i);
                let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
                if parent == dir {
                    files.insert(name.to_owned(), row.id);
                }
            }
        }
        files
    }

    pub(super) fn newest(&self, count: usize) -> Vec<TimelineItem> {
        let with_picture = (0..self.rows.len()).filter(|&row| self.rows[row].has_picture());
        with_picture
            .take(count)
            .filter_map(|row| self.item(row, 0))
            .collect()
    }

    /// The moving part of a Live Photo that can be played now: a file, or a part of one.
    pub(super) fn live_clip(&self, id: FileId) -> Option<(PathBuf, Option<ByteRange>)> {
        let photo = self.local_path(self.row_of(id)? as usize)?;
        Some(match self.clips.get(&id)? {
            LiveClip::File(name) => (photo.with_file_name(&**name), None),
            LiveClip::Inside(range) => (photo, Some(*range)),
        })
    }

    pub(super) fn thumb_source(&self, id: FileId) -> Option<ThumbSource> {
        let i = self.row_of(id)? as usize;
        let row = &self.rows[i];
        match row.thumb {
            Some(location) => Some(ThumbSource::Pack(location)),
            None if row.ask_system => self.path(i).map(ThumbSource::System),
            None => None,
        }
    }

    /// The file of an item that can be decoded quickly and safely at any time: it is on
    /// this computer, and its format needs no system codec.
    pub(super) fn quick_source(&self, id: FileId) -> Option<(PathBuf, ImageFormat)> {
        let i = self.row_of(id)? as usize;
        let row = &self.rows[i];
        let path = self.path(i)?;
        let format = ImageFormat::from_extension(path.extension()?.to_str()?);
        let is_quick = matches!(format, ImageFormat::Jpeg | ImageFormat::WebP);
        (is_quick && row.is_local && row.thumb.is_some()).then_some((path, format))
    }

    fn path(&self, i: usize) -> Option<PathBuf> {
        let root = self.roots.get(usize::from(self.rows[i].root))?;
        Some(root.path.join(self.rows.path(i)))
    }
}

impl Row {
    fn new(
        entry: MediaEntry,
        root: u16,
        is_online: bool,
        path_start: usize,
        thumb: Option<ThumbLocation>,
        duration_ms: Option<u32>,
    ) -> Self {
        let is_offline = !is_online || entry.status == FileStatus::Offline;
        let readable = !matches!(entry.status, FileStatus::Poisoned | FileStatus::Unsupported);
        let size = (entry.width.unwrap_or(0), entry.height.unwrap_or(0));
        // Sideways orientations are 5 to 8.
        let (width, height) = if entry.orientation.as_u8() >= 5 {
            (size.1, size.0)
        } else {
            size
        };
        Self {
            id: entry.id,
            wall_ms: entry.time.local_wall_ms,
            utc_ms: entry.time.utc_sort_ms,
            path_start,
            thumb,
            width,
            height,
            duration_ms,
            root,
            kind: entry.kind,
            is_favorite: false,
            is_offline,
            is_cloud: entry.is_cloud_placeholder,
            is_local: !is_offline
                && entry.status == FileStatus::Online
                && !entry.is_cloud_placeholder,
            ask_system: !is_offline
                && readable
                && (entry.is_cloud_placeholder || entry.kind == MediaKind::Video),
        }
    }

    pub(super) fn has_picture(&self) -> bool {
        self.thumb.is_some()
    }

    fn set_time(&mut self, time: DualTime) {
        self.wall_ms = time.local_wall_ms;
        self.utc_ms = time.utc_sort_ms;
    }

    fn day(&self) -> i64 {
        self.wall_ms.div_euclid(MS_PER_DAY)
    }
}

/// Volumes whose folder can be read right now.
pub(super) fn reachable_volumes(
    index: &IndexReader,
    configured: &HashSet<PathBuf>,
) -> Result<HashSet<VolumeId>, DbError> {
    let volumes = index.list_volumes()?;
    Ok(volumes
        .into_iter()
        .filter(|volume| {
            let path = PathBuf::from(&volume.mount_point);
            configured.contains(&path) && path.is_dir()
        })
        .map(|volume| volume.id)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_shares_unchanged_pages_and_keeps_the_old_paths() {
        use albumen_model::{ItemRecord, Orientation, TimeSource};
        let tmp = tempfile::TempDir::new().unwrap();
        let mut db = albumen_db::IndexDb::open(&tmp.path().join("index.db"))
            .unwrap()
            .db;
        let root = db.upsert_volume("test", "root", None, 0, true).unwrap();
        let library =
            LibraryDb::open(&tmp.path().join("library.db"), &tmp.path().join("backup")).unwrap();
        let reader = db.open_reader().unwrap();
        let load = |old: &Snapshot| {
            Snapshot::load(
                &reader,
                &library,
                &HashSet::from([root]),
                &HashSet::new(),
                old,
            )
            .unwrap()
        };
        let mut items: Vec<_> = (0..PAGE_ROWS + 2)
            .map(|n| ItemRecord {
                entry: MediaEntry {
                    id: FileId(0),
                    volume_id: root,
                    content_hash: None,
                    kind: MediaKind::Image,
                    time: DualTime {
                        local_wall_ms: n as i64,
                        utc_sort_ms: n as i64,
                        tz_offset_min: None,
                        source: TimeSource::FileMtime,
                    },
                    width: None,
                    height: None,
                    orientation: Orientation::IDENTITY,
                    status: FileStatus::Online,
                    is_cloud_placeholder: false,
                },
                rel_path: format!("旅行/照片{n}.jpg"),
                file_size: 42,
                mtime_ns: 0,
                format: ImageFormat::Jpeg,
                grid_thumb: None,
                preview_thumb: None,
            })
            .collect();
        // The first database page ends before the first in-memory page.
        items[0].rel_path = "../escape.jpg".into();
        let ids = db.upsert_items(&items).unwrap();
        let old = load(&Snapshot::default());
        assert_eq!(old.len(), PAGE_ROWS + 1);
        assert_eq!(old.item(0, 0).unwrap().filename, "照片1025.jpg");
        assert_eq!(old.item(1, 0).unwrap().filename, "照片1024.jpg");
        assert_eq!(old.item(PAGE_ROWS, 0).unwrap().filename, "照片1.jpg");
        assert_eq!(old.row_of(ids[0]), None);
        db.update_item_status(ids[1], FileStatus::Offline).unwrap();
        let new = load(&old);
        assert!(!Arc::ptr_eq(&old.rows.pages[0], &new.rows.pages[0]));
        assert!(Arc::ptr_eq(&old.rows.pages[1], &new.rows.pages[1]));
        assert!(new.local_path(PAGE_ROWS).is_none());
        assert!(old.local_path(PAGE_ROWS).unwrap().ends_with("照片1.jpg"));
        assert_eq!(new, load(&new));
    }

    #[test]
    fn row_lookup_handles_gaps_missing_ids_and_sparse_libraries() {
        assert_eq!(RowIndex::build(std::iter::empty()).get(FileId(1)), None);
        for last in [13, i64::MAX] {
            let index = RowIndex::build([FileId(last), FileId(10), FileId(12)].into_iter());
            assert_eq!(index.get(FileId(last)), Some(0));
            assert_eq!(index.get(FileId(10)), Some(1));
            assert_eq!(index.get(FileId(12)), Some(2));
            for absent in [i64::MIN, 9, 11, 14] {
                assert_eq!(index.get(FileId(absent)), None);
            }
        }
    }
}
