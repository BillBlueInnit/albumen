//! Writes the same author, copyright, description or keywords into many photos.
//!
//! Every file goes through the same verified replacement as a single edit. One that cannot
//! be changed is reported and does not stop the others.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use albumen_db::{DbError, LibraryDb};
use albumen_metadata::{MetadataErrorCode, MetadataHooks, TagLocale};
use albumen_model::{ContentHash, FileId, ImageFormat, MediaKind};

use crate::engine::validate_rel_path;
use crate::metadata_api::{
    ApplyEditsRequest, MetadataApiError, MetadataEdit, MetadataService, compute_local_content_hash,
};

const DESCRIPTION: &str = "ifd0.image_description";
const AUTHOR: &str = "ifd0.artist";
const COPYRIGHT: &str = "ifd0.copyright";
const KEYWORDS: &str = "xmp.dc.subject";

/// What to write. An empty text leaves the field of every photo as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfoEdit {
    pub description: String,
    pub author: String,
    pub copyright: String,
    /// Added to the keywords that a photo already has.
    pub keywords: String,
}

impl InfoEdit {
    pub fn is_empty(&self) -> bool {
        let texts = [
            &self.description,
            &self.author,
            &self.copyright,
            &self.keywords,
        ];
        texts.iter().all(|text| text.trim().is_empty())
    }

    /// The first field with a text that photos cannot store.
    pub fn invalid_field(&self) -> Option<&'static str> {
        let mut fields = self
            .replaced()
            .into_iter()
            .chain([(KEYWORDS, &self.keywords)]);
        fields.find_map(|(tag, text)| {
            let text = text.trim();
            (!text.is_empty() && MetadataService::validate_field(tag, text).is_err()).then_some(tag)
        })
    }

    fn replaced(&self) -> [(&'static str, &String); 3] {
        [
            (DESCRIPTION, &self.description),
            (AUTHOR, &self.author),
            (COPYRIGHT, &self.copyright),
        ]
    }

    /// The changes that a photo with the given values needs.
    fn for_photo(&self, current: impl Fn(&str) -> String) -> Vec<MetadataEdit> {
        let mut edits = Vec::new();
        let mut set = |tag: &str, before: String, after: String| {
            if after != before {
                edits.push(MetadataEdit {
                    tag_id: tag.to_owned(),
                    value: Some(after),
                    prev_value: (!before.is_empty()).then_some(before),
                });
            }
        };
        for (tag, text) in self.replaced() {
            if !text.trim().is_empty() {
                set(tag, current(tag), text.trim().to_owned());
            }
        }
        let before = current(KEYWORDS);
        let mut keywords: Vec<&str> = split_keywords(&before).collect();
        for keyword in split_keywords(&self.keywords) {
            if !keywords.contains(&keyword) {
                keywords.push(keyword);
            }
        }
        if keywords.len() > split_keywords(&before).count() {
            let after = keywords.join(", ");
            set(KEYWORDS, before, after);
        }
        edits
    }
}

fn split_keywords(text: &str) -> impl Iterator<Item = &str> {
    let words = text.split([',', '，', ';', '；', '\n']).map(str::trim);
    words.filter(|word| !word.is_empty())
}

/// A file of the library that can be changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoItem {
    pub path: PathBuf,
    pub format: ImageFormat,
    pub is_video: bool,
    pub is_cloud_placeholder: bool,
    pub content_hash: Option<ContentHash>,
}

/// Looks up the files of photos in the library.
pub fn info_items(index_db_path: &Path, ids: &[FileId]) -> Result<Vec<InfoItem>, DbError> {
    let reader = albumen_db::open_index_reader(index_db_path)?;
    let volumes = reader.list_volumes()?;
    let roots: HashMap<_, _> = volumes
        .into_iter()
        .map(|volume| (volume.id, PathBuf::from(volume.mount_point)))
        .collect();
    let mut items = Vec::with_capacity(ids.len());
    for &id in ids {
        let Some(item) = reader.get_item_by_id(id)? else {
            continue;
        };
        let root = roots.get(&item.entry.volume_id);
        let Some((root, path)) = root.zip(validate_rel_path(&item.rel_path)) else {
            continue;
        };
        items.push(InfoItem {
            path: root.join(path),
            format: item.format,
            is_video: item.entry.kind == MediaKind::Video,
            is_cloud_placeholder: item.entry.is_cloud_placeholder,
            content_hash: item.entry.content_hash,
        });
    }
    Ok(items)
}

/// Why a file was not changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InfoProblem {
    /// It would have to be downloaded first.
    InCloud,
    /// It is a video.
    Video,
    /// It is gone, or its drive is not connected.
    Missing,
    /// It is write-protected or in use by another app.
    Locked,
    /// It is damaged or stores its information in a way that cannot be changed safely.
    Unsupported,
    /// The library could not be written.
    Library,
}

/// What is needed to take a change back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoUndo {
    item: InfoItem,
    edits: Vec<MetadataEdit>,
}

#[derive(Debug, Default)]
pub struct InfoOutcome {
    /// Files that were changed. Others already had the same information.
    pub changed: Vec<InfoUndo>,
    pub failed: Vec<(PathBuf, InfoProblem)>,
    /// The user has stopped it. The files up to then stay changed.
    pub stopped: bool,
}

impl InfoOutcome {
    pub fn changed_paths(&self) -> impl Iterator<Item = &Path> {
        self.changed.iter().map(|undo| undo.item.path.as_path())
    }
}

/// Where and when changes are written.
pub struct InfoWriter<'a> {
    pub library: &'a mut LibraryDb,
    pub hooks: &'a dyn MetadataHooks,
    pub now_ms: i64,
    pub stop: &'a AtomicBool,
}

impl std::fmt::Debug for InfoWriter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InfoWriter").finish_non_exhaustive()
    }
}

impl InfoWriter<'_> {
    /// Changes all `items`. `on_progress` gets the number of files that are done.
    pub fn apply(
        &mut self,
        items: Vec<InfoItem>,
        edit: &InfoEdit,
        on_progress: &mut dyn FnMut(usize),
    ) -> InfoOutcome {
        self.each(items, on_progress, |writer, mut item| {
            if item.is_video {
                return Err((item.path, InfoProblem::Video));
            }
            let edits = writer.edits_for(&mut item, edit);
            let edits = edits.map_err(|problem| (item.path.clone(), problem))?;
            writer.write(item, edits)
        })
    }

    /// Takes changes back, in a file that was edited since then only for the same fields.
    /// This is not stopped half-way, because the rest could not be taken back later.
    pub fn undo(
        &mut self,
        changes: Vec<InfoUndo>,
        on_progress: &mut dyn FnMut(usize),
    ) -> InfoOutcome {
        let writer = &mut InfoWriter {
            library: &mut *self.library,
            stop: &AtomicBool::new(false),
            ..*self
        };
        writer.each(changes, on_progress, |writer, change| {
            writer.write(change.item, change.edits)
        })
    }

    fn each<T>(
        &mut self,
        work: Vec<T>,
        on_progress: &mut dyn FnMut(usize),
        change: impl Fn(&mut Self, T) -> Result<Option<InfoUndo>, (PathBuf, InfoProblem)>,
    ) -> InfoOutcome {
        let mut outcome = InfoOutcome::default();
        for (done, work) in work.into_iter().enumerate() {
            if self.stop.load(Ordering::Acquire) {
                outcome.stopped = true;
                break;
            }
            match change(self, work) {
                Ok(undo) => outcome.changed.extend(undo),
                Err(failure) => outcome.failed.push(failure),
            }
            on_progress(done + 1);
        }
        outcome
    }

    fn edits_for(
        &self,
        item: &mut InfoItem,
        edit: &InfoEdit,
    ) -> Result<Vec<MetadataEdit>, InfoProblem> {
        let problem = |error| problem_of(&error, &item.path);
        let hash = match item.content_hash {
            Some(hash) => hash,
            None => compute_local_content_hash(&item.path, item.is_cloud_placeholder)
                .map_err(problem)?,
        };
        let snapshot = MetadataService::load_snapshot(
            &item.path,
            item.format,
            Some(hash),
            item.is_cloud_placeholder,
            TagLocale::En,
            Some(&*self.library),
        )
        .map_err(problem)?;
        item.content_hash = Some(hash);
        item.format = snapshot.format;
        Ok(edit.for_photo(|tag| {
            let mut fields = snapshot.fields.iter();
            let field = fields.find(|field| field.tag_id == tag);
            field.map(|field| field.value.clone()).unwrap_or_default()
        }))
    }

    fn write(
        &mut self,
        mut item: InfoItem,
        edits: Vec<MetadataEdit>,
    ) -> Result<Option<InfoUndo>, (PathBuf, InfoProblem)> {
        if edits.is_empty() {
            return Ok(None);
        }
        let request = ApplyEditsRequest {
            target: &item.path,
            format: item.format,
            is_cloud_placeholder: item.is_cloud_placeholder,
            content_hash: item.content_hash,
            edits: &edits,
            write_xmp_sidecar: false,
            now_ms: self.now_ms,
        };
        match MetadataService::apply_edits_with_rekey(&request, self.library, self.hooks) {
            Ok((_, hash)) => {
                item.content_hash = hash;
                let reversed = edits.into_iter().map(|edit| MetadataEdit {
                    value: edit.prev_value,
                    prev_value: edit.value,
                    ..edit
                });
                Ok(Some(InfoUndo {
                    edits: reversed.collect(),
                    item,
                }))
            }
            Err(error) => {
                let problem = problem_of(&error, &item.path);
                Err((item.path, problem))
            }
        }
    }
}

fn problem_of(error: &MetadataApiError, path: &Path) -> InfoProblem {
    let code = match error {
        MetadataApiError::CloudPlaceholderBlocked => return InfoProblem::InCloud,
        MetadataApiError::Db(_) => return InfoProblem::Library,
        MetadataApiError::MissingContentHash | MetadataApiError::Validation { .. } => {
            return InfoProblem::Unsupported;
        }
        MetadataApiError::Metadata { code, .. } => code,
    };
    if !path.exists() {
        return InfoProblem::Missing;
    }
    match code {
        MetadataErrorCode::Io | MetadataErrorCode::HookFailed => InfoProblem::Locked,
        _ => InfoProblem::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use albumen_scan::SelfWriteSuppressor;
    use tempfile::TempDir;

    use super::*;
    use crate::metadata_api::PlatformMetadataHooks;

    fn jpeg() -> Vec<u8> {
        let mut bytes = Vec::new();
        let pixels = image_pixels();
        bytes.extend(albumen_thumb::encode_srgb_jpeg(16, 16, &pixels, 90).unwrap());
        bytes
    }

    fn image_pixels() -> Vec<u8> {
        (0..16 * 16u32)
            .flat_map(|n| [n as u8, 90, 200, 255])
            .collect()
    }

    fn item(path: &Path, format: ImageFormat) -> InfoItem {
        InfoItem {
            path: path.to_path_buf(),
            format,
            is_video: false,
            is_cloud_placeholder: false,
            content_hash: None,
        }
    }

    fn values(item: &InfoItem, library: &LibraryDb) -> [String; 3] {
        let hash = compute_local_content_hash(&item.path, false).unwrap();
        let snapshot = MetadataService::load_snapshot(
            &item.path,
            item.format,
            Some(hash),
            false,
            TagLocale::En,
            Some(library),
        )
        .unwrap();
        [AUTHOR, DESCRIPTION, KEYWORDS].map(|tag| {
            let field = snapshot.fields.iter().find(|field| field.tag_id == tag);
            field.unwrap().value.clone()
        })
    }

    #[test]
    fn many_photos_are_changed_and_put_back() {
        let tmp = TempDir::new().unwrap();
        let mut library =
            LibraryDb::open(&tmp.path().join("data/library.db"), &tmp.path().join("b")).unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(90 * 86_400);
        let mut items = Vec::new();
        for name in ["a.jpg", "b.jpg", "broken.jpg"] {
            let path = tmp.path().join(name);
            let bytes = if name == "broken.jpg" {
                vec![1; 40]
            } else {
                jpeg()
            };
            let mut file = File::create(&path).unwrap();
            file.write_all(&bytes).unwrap();
            file.set_modified(long_ago).unwrap();
            items.push(item(&path, ImageFormat::Jpeg));
        }
        items.push(item(&tmp.path().join("gone.jpg"), ImageFormat::Jpeg));
        items.push(InfoItem {
            is_video: true,
            ..item(&tmp.path().join("clip.mov"), ImageFormat::Unknown)
        });
        let stop = AtomicBool::new(false);
        let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
        let mut writer = InfoWriter {
            library: &mut library,
            hooks: &hooks,
            now_ms: 1,
            stop: &stop,
        };

        let first = InfoEdit {
            keywords: "sea".into(),
            ..InfoEdit::default()
        };
        assert_eq!(
            writer
                .apply(items[..1].to_vec(), &first, &mut |_| {})
                .changed
                .len(),
            1
        );

        let edit = InfoEdit {
            author: " 小明 ".into(),
            keywords: "summer，sea, 2026".into(),
            ..InfoEdit::default()
        };
        assert!(!edit.is_empty() && edit.invalid_field().is_none());
        let mut seen = 0;
        let outcome = writer.apply(items.clone(), &edit, &mut |done| seen = done);
        assert_eq!((outcome.changed.len(), seen), (2, 5));
        let problems: Vec<_> = outcome.failed.iter().map(|failure| failure.1).collect();
        assert_eq!(
            problems,
            [
                InfoProblem::Unsupported,
                InfoProblem::Missing,
                InfoProblem::Video
            ]
        );
        // Nothing else says when the photo was taken, so it stays where it is.
        let changed = fs::metadata(&items[1].path).unwrap().modified().unwrap();
        let later = changed.duration_since(long_ago).unwrap();
        assert!(!later.is_zero() && later < Duration::from_secs(3));
        let after = [&items[0], &items[1]].map(|item| values(item, writer.library));
        assert_eq!(after[0], ["小明", "", "sea, summer, 2026"]);
        assert_eq!(after[1], ["小明", "", "summer, sea, 2026"]);

        // Nothing is left to do, so no file is written.
        let before = fs::metadata(&items[0].path).unwrap().modified().unwrap();
        let again = writer.apply(items[..2].to_vec(), &edit, &mut |_| {});
        assert!(again.changed.is_empty() && again.failed.is_empty());
        assert_eq!(
            fs::metadata(&items[0].path).unwrap().modified().unwrap(),
            before
        );

        let undone = writer.undo(outcome.changed, &mut |_| {});
        assert_eq!((undone.changed.len(), undone.failed.len()), (2, 0));
        assert_eq!(values(&items[0], writer.library), ["", "", "sea"]);
        assert_eq!(values(&items[1], writer.library), ["", "", ""]);

        stop.store(true, Ordering::Release);
        let stopped = writer.apply(items, &edit, &mut |_| {});
        assert!(stopped.stopped && stopped.changed.is_empty());
    }
}
