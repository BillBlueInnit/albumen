//! Small pictures of files that are open in the viewer without belonging to the library, such
//! as those in a folder of the file manager.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

use albumen_decode::{DecodedImage, EMBEDDED_HEAD_BYTES, decode_embedded_thumbnail};
use albumen_jobs::PoisonJournal;
use albumen_model::{FileId, ImageFormat, Orientation};
use albumen_scan::open_local;

use super::snapshot::Snapshot;
use super::{CoreHandle, LibraryThumbs, MAX_ORIGINAL_PIXELS};
use crate::cloud::{CloudThumbOutcome, fetch_cached_cloud_thumbnail};
use crate::metadata_api::probe_is_cloud_placeholder;
use crate::viewer::{fast_open_image, is_video, load_poisoned_keys, poison_key};

type Pixels = (u32, u32, Vec<u8>);

/// Files with an ID for as long as they are open. The IDs are negative and never used twice,
/// so they cannot be mixed up with those of the library or of another folder.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FolderFiles {
    first: i64,
    files: Vec<(PathBuf, Option<FileId>)>,
    journal: Option<PathBuf>,
}

impl FolderFiles {
    /// `files` with the IDs they have in the library, if they belong to it.
    pub fn new(files: Vec<(PathBuf, Option<FileId>)>, journal: Option<PathBuf>) -> Self {
        static NEXT: AtomicI64 = AtomicI64::new(1);
        let count = i64::try_from(files.len()).unwrap_or(i64::MAX);
        Self {
            first: NEXT.fetch_add(count, Ordering::Relaxed),
            files,
            journal,
        }
    }

    /// Whether an ID stands for a file outside of the library.
    pub fn is_file(id: FileId) -> bool {
        id.0 < 0
    }

    /// Every file with its ID, in the given order.
    pub fn iter(&self) -> impl Iterator<Item = (FileId, &Path)> {
        let ids = (self.first..).map(|number| FileId(-number));
        ids.zip(self.files.iter().map(|(path, _)| path.as_path()))
    }

    fn get(&self, id: FileId) -> Option<&(PathBuf, Option<FileId>)> {
        let index = id.0.checked_neg()?.checked_sub(self.first)?;
        self.files.get(usize::try_from(index).ok()?)
    }

    /// A picture whose shorter side has about `edge` pixels, from the quickest source.
    pub(super) fn load(
        &self,
        library: Option<(&LibraryThumbs, &Snapshot)>,
        id: FileId,
        edge: u32,
    ) -> Option<Pixels> {
        let (path, known) = self.get(id)?;
        let is_enough = |(width, height, _): &Pixels| {
            let short = (*width).min(*height);
            // Hardly visible in a picture of this size.
            short.saturating_mul(4) >= edge.saturating_mul(3)
        };
        let stored = library.zip(*known).and_then(|((thumbs, snapshot), known)| {
            thumbs.stored(
                snapshot,
                known,
                edge,
                &mut super::TileBuffers::default(),
                || false,
            )
        });
        if stored.is_some() {
            return stored;
        }
        // The file manager has just shown the folder, so the system knows many of them.
        // It counts the longer side.
        if let CloudThumbOutcome::Cached {
            width,
            height,
            rgba8,
        } = fetch_cached_cloud_thumbnail(path, edge.saturating_mul(3) / 2)
        {
            let mut rgba8 = rgba8;
            albumen_thumb::color::to_display(&mut rgba8, None, albumen_model::ColorSpaceHint::Srgb);
            let pixels = (width, height, rgba8);
            if is_enough(&pixels) || is_video(path) {
                return Some(pixels);
            }
        }
        if !matches!(probe_is_cloud_placeholder(path), Ok(false)) {
            return None;
        }
        if is_video(path) {
            // Windows has pictures of videos in its own cache, which was asked above.
            return cfg!(target_os = "linux")
                .then(|| self.poster(path, edge))
                .flatten();
        }
        if let Some(embedded) = embedded(path, edge).filter(is_enough) {
            return Some(embedded);
        }
        let journal = self.journal.as_deref();
        fast_open_image(path, MAX_ORIGINAL_PIXELS, Some(edge), journal)
            .ok()
            .map(|mut frame| {
                albumen_thumb::on_white(&mut frame.rgba8);
                (frame.width, frame.height, frame.rgba8)
            })
    }
}

impl FolderFiles {
    /// The first picture of a video.
    fn poster(&self, path: &Path, edge: u32) -> Option<Pixels> {
        let key = poison_key("poster", path)?;
        let journal = self.journal.as_deref();
        if load_poisoned_keys(journal).contains(&key) {
            return None;
        }
        let journal = journal.map(PoisonJournal::open).transpose().ok()?;
        let guard = journal.as_ref().map(|journal| journal.guard(key));
        let guard = guard.transpose().ok()?;
        let video = albumen_media::probe_video(path);
        if let Some(guard) = guard {
            guard.finish().ok()?;
        }
        let video = video?;
        let poster = DecodedImage {
            width: video.width,
            height: video.height,
            source_size: (video.width, video.height),
            rgba: video.poster?,
            orientation: Orientation::IDENTITY,
            icc_profile: None,
            color_hint: albumen_model::ColorSpaceHint::Srgb,
        };
        albumen_thumb::upright_cover(poster, edge).ok()
    }
}

/// The thumbnail that the camera stored in the file.
fn embedded(path: &Path, edge: u32) -> Option<Pixels> {
    let extension = path.extension()?.to_str()?;
    if ImageFormat::from_extension(extension) != ImageFormat::Jpeg {
        return None;
    }
    let mut head = Vec::with_capacity(EMBEDDED_HEAD_BYTES);
    let file = open_local(path).ok()?;
    file.take(EMBEDDED_HEAD_BYTES as u64)
        .read_to_end(&mut head)
        .ok()?;
    let (w, h, mut rgba) =
        albumen_thumb::upright_cover(decode_embedded_thumbnail(&head)?, edge).ok()?;
    albumen_thumb::color::to_display(&mut rgba, None, albumen_model::ColorSpaceHint::Srgb);
    Some((w, h, rgba))
}

impl CoreHandle {
    /// Files directly in `dir` that belong to the library, by their name.
    pub fn files_in(&self, dir: &Path) -> HashMap<String, FileId> {
        self.snapshot()
            .map_or_else(HashMap::new, |library| library.files_in(dir))
    }
}

/// `dir` relative to `root`, with `/` between its parts.
pub(super) fn relative_dir(root: &Path, dir: &Path) -> Option<String> {
    let mut rest = dir.components();
    for part in root.components() {
        let other = rest.next()?;
        let is_same = if cfg!(windows) {
            // Drive letters and folders are often written differently.
            part.as_os_str().eq_ignore_ascii_case(other.as_os_str())
        } else {
            part == other
        };
        if !is_same {
            return None;
        }
    }
    let parts: Vec<_> = rest
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_belong_to_one_folder_only() {
        let files = |names: &[&str]| {
            let files = names.iter().map(|name| (PathBuf::from(name), None));
            FolderFiles::new(files.collect(), None)
        };
        let (a, b) = (files(&["1.jpg", "2.jpg"]), files(&["3.jpg"]));
        let ids: Vec<FileId> = a.iter().map(|(id, _)| id).collect();
        assert!(ids.iter().all(|&id| FolderFiles::is_file(id)));
        assert_eq!(a.get(ids[1]).map(|file| &file.0), Some(&"2.jpg".into()));
        assert!(ids.iter().all(|&id| b.get(id).is_none()));
        assert!(b.get(FileId(5)).is_none() && b.get(FileId(i64::MIN)).is_none());
    }

    #[test]
    fn a_folder_is_found_below_its_root() {
        let relative = |root: &str, dir: &str| relative_dir(Path::new(root), Path::new(dir));
        assert_eq!(relative("/photos", "/photos"), Some(String::new()));
        assert_eq!(relative("/photos", "/photos/a/b"), Some("a/b".into()));
        assert_eq!(relative("/photos", "/photos2/a"), None);
        assert_eq!(relative("/photos/a", "/photos"), None);
    }
}
