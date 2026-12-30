//! Writes the same author, copyright, description or keywords into many photos.
//!
//! Every file goes through the same verified replacement as a single edit. One that cannot
//! be changed is reported and does not stop the others.
#![forbid(unsafe_code)]

use albumen_metadata::{MetadataError, sidecar_path_for};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::Cell;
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
    Conflict,
    Stopped,
    Partial,
}

/// The index hash may be sampled. The undo guard always hashes every byte,
/// including the XMP sidecar, and snapshots overrides separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileState {
    hash: [u8; 32],
    image: [u8; 32],
    sidecar: Option<[u8; 32]>,
    overrides: Vec<(String, String, i64)>,
}

pub(crate) fn digest(path: &Path) -> Result<[u8; 32], InfoProblem> {
    let mut file = albumen_scan::open_local(path).map_err(|_| InfoProblem::Locked)?;
    let mut hasher = Sha256::new();
    use std::io::Read;
    let mut block = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut block).map_err(|_| InfoProblem::Locked)?;
        if n == 0 {
            break;
        }
        hasher.update(&block[..n]);
    }
    Ok(hasher.finalize().into())
}

fn sidecar_digest(path: &Path) -> Result<Option<[u8; 32]>, InfoProblem> {
    let side = sidecar_path_for(path);
    match std::fs::symlink_metadata(&side) {
        Ok(meta) if meta.is_file() => digest(&side).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(InfoProblem::Locked),
    }
}

impl FileState {
    fn read(path: &Path, library: &LibraryDb) -> Result<Self, InfoProblem> {
        let hash = compute_local_content_hash(path, false).map_err(|e| problem_of(&e, path))?;
        let overrides = library
            .list_overrides(hash)
            .map_err(|_| InfoProblem::Library)?
            .into_iter()
            .map(|r| (r.field_key, r.value_json, r.updated_at_ms))
            .collect();
        Ok(Self {
            hash: hash.0,
            image: digest(path)?,
            sidecar: sidecar_digest(path)?,
            overrides,
        })
    }
}

struct GuardedWrite<'a> {
    inner: &'a dyn MetadataHooks,
    path: &'a Path,
    expected: &'a FileState,
    committed: Cell<bool>,
}

impl MetadataHooks for GuardedWrite<'_> {
    fn before_replace(&self, path: &Path) -> Result<(), MetadataError> {
        self.inner.before_replace(path)
    }
    fn replace_atomic(&self, path: &Path, staged: &Path) -> Result<(), MetadataError> {
        let primary = path == self.path;
        let intact = if primary {
            digest(path) == Ok(self.expected.image)
                && sidecar_digest(path) == Ok(self.expected.sidecar)
        } else {
            path == sidecar_path_for(self.path)
                && sidecar_digest(self.path) == Ok(self.expected.sidecar)
        };
        if !intact {
            return Err(MetadataError::new(
                MetadataErrorCode::HookFailed,
                "file changed before replace",
            ));
        }
        self.inner.replace_atomic(path, staged)?;
        if primary {
            self.committed.set(true);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfoUndo {
    path: PathBuf,
    edits: Vec<MetadataEdit>,
    expected: FileState,
}

pub fn previous_batch(library: &LibraryDb) -> Result<Vec<InfoUndo>, InfoProblem> {
    library
        .info_receipts()
        .map_err(|_| InfoProblem::Library)?
        .into_iter()
        .map(|row| serde_json::from_str(&row).map_err(|_| InfoProblem::Library))
        .collect()
}

#[derive(Debug, Default)]
pub struct InfoOutcome {
    /// Files that were changed. Others already had the same information.
    pub changed: Vec<InfoUndo>,
    pub failed: Vec<(PathBuf, InfoProblem)>,
    /// The user has stopped it. The files up to then stay changed.
    pub stopped: bool,
    pub retry: Vec<InfoUndo>,
}

impl InfoOutcome {
    pub fn changed_paths(&self) -> impl Iterator<Item = &Path> {
        self.changed.iter().map(|undo| undo.path.as_path())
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
        let mut outcome = InfoOutcome::default();
        let mut first = true;
        for (i, mut item) in items.into_iter().enumerate() {
            let path = item.path.clone();
            if self.stop.load(Ordering::Acquire) {
                outcome.stopped = true;
                outcome.failed.push((path, InfoProblem::Stopped));
                continue;
            }
            let change = (|| {
                if item.is_video {
                    return Err(InfoProblem::Video);
                }
                if item.is_cloud_placeholder {
                    return Err(InfoProblem::InCloud);
                }
                if path.to_str().is_none() {
                    return Err(InfoProblem::Unsupported);
                }
                let before = FileState::read(&path, self.library)?;
                if item.content_hash.is_some_and(|hash| hash.0 != before.hash) {
                    return Err(InfoProblem::Conflict);
                }
                item.content_hash = Some(ContentHash(before.hash));
                let edits = self.edits_for(&mut item, edit)?;
                if edits.is_empty() {
                    return Ok(());
                }
                let (undo, partial) = self.write(&path, item.format, edits, &before)?;
                let stored = serde_json::to_string(&undo).ok().is_some_and(|row| {
                    self.library
                        .record_info_change(&path.to_string_lossy(), &row, first)
                        .is_ok()
                });
                outcome.changed.push(undo);
                if stored {
                    first = false;
                } else {
                    self.stop.store(true, Ordering::Release);
                }
                if partial || !stored {
                    return Err(InfoProblem::Partial);
                }
                Ok(())
            })();
            if let Err(problem) = change {
                outcome.failed.push((path, problem));
            }
            on_progress(i + 1);
        }
        outcome
    }

    /// Remove only receipts for successful reversals. Independent failures
    /// remain retryable, including after the next launch.
    pub fn undo(
        &mut self,
        changes: Vec<InfoUndo>,
        on_progress: &mut dyn FnMut(usize),
    ) -> InfoOutcome {
        let mut outcome = InfoOutcome::default();
        for (i, mut change) in changes.into_iter().enumerate() {
            let path = change.path.clone();
            if self.stop.load(Ordering::Acquire) {
                outcome.stopped = true;
                outcome.failed.push((path, InfoProblem::Stopped));
                outcome.retry.push(change);
                continue;
            }
            let result = (|| {
                let now = FileState::read(&path, self.library)?;
                if now != change.expected {
                    return Err(InfoProblem::Conflict);
                }
                let snap = MetadataService::load_snapshot(
                    &path,
                    ImageFormat::Unknown,
                    Some(ContentHash(now.hash)),
                    false,
                    TagLocale::En,
                    Some(self.library),
                )
                .map_err(|e| problem_of(&e, &path))?;
                let (done, partial) = self.write(&path, snap.format, change.edits.clone(), &now)?;
                if partial {
                    change.expected = done.expected.clone();
                    if let Ok(row) = serde_json::to_string(&change) {
                        let _ =
                            self.library
                                .record_info_change(&path.to_string_lossy(), &row, false);
                    }
                    outcome.changed.push(done);
                    return Err(InfoProblem::Partial);
                }
                outcome.changed.push(done);
                self.library
                    .forget_info_change(&path.to_string_lossy())
                    .map_err(|_| InfoProblem::Library)
            })();
            if let Err(problem) = result {
                outcome.failed.push((path, problem));
                outcome.retry.push(change);
            }
            on_progress(i + 1);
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
        path: &Path,
        format: ImageFormat,
        edits: Vec<MetadataEdit>,
        before: &FileState,
    ) -> Result<(InfoUndo, bool), InfoProblem> {
        let request = ApplyEditsRequest {
            target: path,
            format,
            is_cloud_placeholder: false,
            content_hash: Some(ContentHash(before.hash)),
            edits: &edits,
            write_xmp_sidecar: false,
            now_ms: self.now_ms,
        };
        let hooks = GuardedWrite {
            inner: self.hooks,
            path,
            expected: before,
            committed: Cell::new(false),
        };
        let result = MetadataService::apply_edits_with_rekey(&request, self.library, &hooks);
        if let Err(ref error) = result
            && !hooks.committed.get()
        {
            return Err(problem_of(error, path));
        }
        let expected = FileState::read(path, self.library).map_err(|_| InfoProblem::Partial)?;
        let reversed = edits.into_iter().map(|edit| MetadataEdit {
            value: edit.prev_value,
            prev_value: edit.value,
            ..edit
        });
        Ok((
            InfoUndo {
                path: path.to_path_buf(),
                edits: reversed.collect(),
                expected,
            },
            result.is_err(),
        ))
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
    fn undo_survives_reopen_and_refuses_replacement() {
        let tmp = TempDir::new().unwrap();
        let open =
            || LibraryDb::open(&tmp.path().join("data/library.db"), &tmp.path().join("b")).unwrap();
        let path = tmp.path().join("photo.jpg");
        File::create(&path).unwrap().write_all(&jpeg()).unwrap();
        let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));
        let stop = AtomicBool::new(false);
        let mut db = open();
        let mut writer = InfoWriter {
            library: &mut db,
            hooks: &hooks,
            now_ms: 1,
            stop: &stop,
        };
        let request = InfoEdit {
            author: "test".into(),
            ..InfoEdit::default()
        };
        let files = vec![
            item(&path, ImageFormat::Jpeg),
            item(&tmp.path().join("later.jpg"), ImageFormat::Jpeg),
        ];
        let outcome = writer.apply(files, &request, &mut |_| {
            stop.store(true, Ordering::Release)
        });
        assert_eq!(outcome.changed.len(), 1);
        assert_eq!(outcome.failed[0].1, InfoProblem::Stopped);
        drop(db);
        let mut db = open();
        let changes = previous_batch(&db).unwrap();
        assert_eq!(changes.len(), 1);
        let before = fs::read(&path).unwrap();
        File::create(&path)
            .unwrap()
            .write_all(b"replacement")
            .unwrap();
        stop.store(false, Ordering::Release);
        let mut writer = InfoWriter {
            library: &mut db,
            hooks: &hooks,
            now_ms: 2,
            stop: &stop,
        };
        let out = writer.undo(changes, &mut |_| {});
        assert_eq!(out.retry.len(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        File::create(&path).unwrap().write_all(&before).unwrap();
        assert_eq!(writer.undo(out.retry, &mut |_| {}).changed.len(), 1);
        assert!(previous_batch(&db).unwrap().is_empty());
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

        let receipts = previous_batch(writer.library).unwrap();
        assert_eq!(receipts.len(), 2);
        let sidecar = sidecar_path_for(&items[0].path);
        File::create(&sidecar)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        let blocked = writer.undo(vec![outcome.changed[0].clone()], &mut |_| {});
        assert_eq!(blocked.failed[0].1, InfoProblem::Conflict);
        assert_eq!(blocked.retry.len(), 1);
        assert_eq!(previous_batch(writer.library).unwrap().len(), 2);
        fs::remove_file(sidecar).unwrap();
        let undone = writer.undo(receipts, &mut |_| {});
        assert!(previous_batch(writer.library).unwrap().is_empty());
        assert_eq!((undone.changed.len(), undone.failed.len()), (2, 0));
        assert_eq!(values(&items[0], writer.library), ["", "", "sea"]);
        assert_eq!(values(&items[1], writer.library), ["", "", ""]);

        stop.store(true, Ordering::Release);
        let stopped = writer.apply(items, &edit, &mut |_| {});
        assert!(stopped.stopped && stopped.changed.is_empty());
    }
}
