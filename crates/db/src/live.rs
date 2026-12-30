//! Live Photos: a photo and the movie that was recorded with it (ADR 0013).
//!
//! A phone stores them as two files. The index remembers which belong together, so that the
//! timeline, search and the search for duplicates all treat them as one photo.

use std::collections::{HashMap, HashSet};

use albumen_model::{
    ByteRange, FileId, FileStatus, ImageFormat, LiveDecisions, LiveId, MediaKind, Pairing,
    VolumeId, pairing,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::index::IndexReader;
use crate::schema::{file_status_to_i64, image_format_to_i64, media_kind_to_i64};
use crate::{DbError, map_sqlite};

/// How the photo next to a movie may be called.
const PHOTO_EXTENSIONS: [&str; 6] = ["HEIC", "heic", "JPG", "jpg", "JPEG", "jpeg"];

/// The moving part of a photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveClip {
    /// A movie in the same folder.
    File(Box<str>),
    /// A part of the photo's own file.
    Inside(ByteRange),
}

struct Half {
    id: i64,
    rel_path: String,
    is_movie: bool,
    live_id: Option<[u8; 16]>,
    hash: Option<albumen_model::ContentHash>,
    /// The other half, as it is in the index now.
    known: Option<i64>,
    /// Without an identifier, a short movie may still belong to the photo of its name.
    is_short_clip: bool,
}

impl Half {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        let is_movie = row.get::<_, i64>(2)? == media_kind_to_i64(MediaKind::Video);
        let rel_path: String = row.get(1)?;
        let duration: Option<i64> = row.get(6)?;
        let is_short =
            duration.is_some_and(|ms| (1..=albumen_model::LONGEST_CLIP_MS).contains(&ms));
        Ok(Self {
            id: row.get(0)?,
            is_movie,
            live_id: row
                .get::<_, Option<Vec<u8>>>(3)?
                .and_then(|id| id.try_into().ok()),
            hash: row
                .get::<_, Option<[u8; 32]>>(7)?
                .map(albumen_model::ContentHash),
            known: row.get(if is_movie { 5 } else { 4 })?,
            is_short_clip: is_movie
                && is_short
                && rel_path
                    .rsplit_once('.')
                    .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("mov")),
            rel_path,
        })
    }

    fn dir(&self) -> &str {
        self.rel_path.rsplit_once('/').map_or("", |(dir, _)| dir)
    }

    /// Path without the extension.
    fn stem(&self) -> &str {
        let name_at = self.rel_path.rfind('/').map_or(0, |at| at + 1);
        match self.rel_path[name_at..].rfind('.') {
            Some(dot) => &self.rel_path[..name_at + dot],
            None => &self.rel_path,
        }
    }
}

/// Brings `clip_id` and `photo_id` of a volume up to date. Only changed rows are written.
///
/// No playback backend means no hidden movies, including previously paired ones.
pub(crate) fn pair_live_photos(
    conn: &Connection,
    volume: VolumeId,
    decisions: Option<&LiveDecisions>,
) -> Result<(), DbError> {
    let halves = read_halves(conn, volume)?;
    let Some(decisions) = decisions else {
        return store(conn, &halves, &HashMap::new());
    };
    let decision = |photo: &Half, movie: &Half| decisions.get(&(photo.hash?, movie.hash?)).copied();
    let mut pairs: HashMap<i64, i64> = HashMap::new();
    let mut taken: HashSet<i64> = HashSet::new();

    let mut groups: HashMap<(&str, [u8; 16]), Vec<&Half>> = HashMap::new();
    for half in &halves {
        if let Some(live_id) = half.live_id {
            groups.entry((half.dir(), live_id)).or_default().push(half);
        }
    }
    for group in groups.values() {
        let (movies, photos): (Vec<&Half>, Vec<&Half>) =
            group.iter().partition(|half| half.is_movie);
        for same_name in [true, false] {
            for photo in &photos {
                if pairs.contains_key(&photo.id) {
                    continue;
                }
                let mut candidates = movies.iter().filter(|movie| {
                    !taken.contains(&movie.id)
                        && pairing(
                            photo.live_id.map(LiveId),
                            movie.live_id.map(LiveId),
                            false,
                            false,
                            decision(photo, movie),
                        ) == Pairing::Automatic
                        && (!same_name || movie.stem().eq_ignore_ascii_case(photo.stem()))
                });
                if let Some(movie) = candidates.next()
                    && candidates.next().is_none()
                {
                    pairs.insert(photo.id, movie.id);
                    taken.insert(movie.id);
                }
            }
        }
    }
    for movie in &halves {
        if movie.is_short_clip
            && !taken.contains(&movie.id)
            && !decisions.is_empty()
            && let Some(photo) = photo_of_same_name(conn, volume, movie, decisions)?
            && !pairs.contains_key(&photo)
        {
            pairs.insert(photo, movie.id);
            taken.insert(movie.id);
        }
    }
    store(conn, &halves, &pairs)
}

fn read_halves(conn: &Connection, volume: VolumeId) -> Result<Vec<Half>, DbError> {
    // The last condition releases what is left of a pair when one of the files is gone.
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, rel_path, media_kind, live_id, clip_id, photo_id, duration_ms, content_hash
             FROM files
             WHERE volume_id = ?1 AND status IN (?2, ?3)
               AND (live_id IS NOT NULL OR duration_ms <= ?4
                    OR clip_id IS NOT NULL OR photo_id IS NOT NULL)
             ORDER BY rel_path;",
        )
        .map_err(map_sqlite)?;
    stmt.query_map(
        params![
            volume.0,
            file_status_to_i64(FileStatus::Online),
            file_status_to_i64(FileStatus::Offline),
            albumen_model::LONGEST_CLIP_MS,
        ],
        Half::read,
    )
    .map_err(map_sqlite)?
    .collect::<Result<_, _>>()
    .map_err(map_sqlite)
}

/// A photo next to the movie, unless both have an identifier. Then they are different.
fn photo_of_same_name(
    conn: &Connection,
    volume: VolumeId,
    movie: &Half,
    decisions: &LiveDecisions,
) -> Result<Option<i64>, DbError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id,content_hash FROM files
             WHERE volume_id = ?1 AND rel_path = ?2 COLLATE NOCASE AND status IN (?3, ?4)
               AND format IN (?5, ?6) AND clip_len IS NULL
               AND (live_id IS NULL OR ?7);",
        )
        .map_err(map_sqlite)?;
    for extension in PHOTO_EXTENSIONS {
        let found = stmt
            .query_row(
                params![
                    volume.0,
                    format!("{}.{extension}", movie.stem()),
                    file_status_to_i64(FileStatus::Online),
                    file_status_to_i64(FileStatus::Offline),
                    image_format_to_i64(ImageFormat::Heif),
                    image_format_to_i64(ImageFormat::Jpeg),
                    movie.live_id.is_none(),
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<[u8; 32]>>(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;
        if let Some((id, Some(hash))) = found
            && let Some(clip) = movie.hash
            && decisions.get(&(albumen_model::ContentHash(hash), clip)) == Some(&true)
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn store(conn: &Connection, halves: &[Half], pairs: &HashMap<i64, i64>) -> Result<(), DbError> {
    let photos: HashMap<i64, i64> = pairs
        .iter()
        .map(|(&photo, &movie)| (movie, photo))
        .collect();
    let mut set_clip = conn
        .prepare_cached("UPDATE files SET clip_id = ?2 WHERE id = ?1 AND clip_id IS NOT ?2;")
        .map_err(map_sqlite)?;
    let mut set_photo = conn
        .prepare_cached("UPDATE files SET photo_id = ?2 WHERE id = ?1 AND photo_id IS NOT ?2;")
        .map_err(map_sqlite)?;
    for half in halves {
        let (wanted, stmt) = if half.is_movie {
            (photos.get(&half.id).copied(), &mut set_photo)
        } else {
            (pairs.get(&half.id).copied(), &mut set_clip)
        };
        if wanted != half.known {
            stmt.execute(params![half.id, wanted]).map_err(map_sqlite)?;
        }
    }
    // A photo that was found by its name may not be among the halves yet.
    for (photo, movie) in pairs {
        set_clip
            .execute(params![photo, movie])
            .map_err(map_sqlite)?;
    }
    Ok(())
}

impl IndexReader {
    /// The moving parts of all photos of a volume.
    pub fn live_clips(&self, volume: VolumeId) -> Result<HashMap<FileId, LiveClip>, DbError> {
        let mut stmt = self
            .conn()
            .prepare_cached(
                "SELECT p.id, p.clip_offset, p.clip_len, m.file_name
                 FROM files p LEFT JOIN files m ON m.id = p.clip_id
                 WHERE p.volume_id = ?1 AND (p.clip_id IS NOT NULL OR p.clip_len IS NOT NULL);",
            )
            .map_err(map_sqlite)?;
        let clips = stmt
            .query_map([volume.0], |row| {
                let number = |column| -> rusqlite::Result<Option<u64>> {
                    let value: Option<i64> = row.get(column)?;
                    Ok(value.and_then(|value| u64::try_from(value).ok()))
                };
                let clip = match (row.get::<_, Option<Box<str>>>(3)?, number(1)?, number(2)?) {
                    (Some(name), ..) => Some(LiveClip::File(name)),
                    (None, Some(offset), Some(len)) => {
                        Some(LiveClip::Inside(ByteRange { offset, len }))
                    }
                    _ => None,
                };
                Ok((FileId(row.get(0)?), clip))
            })
            .map_err(map_sqlite)?;
        clips
            .filter_map(|row| match row {
                Ok((id, clip)) => Some(Ok((id, clip?))),
                Err(err) => Some(Err(map_sqlite(err))),
            })
            .collect()
    }

    /// The movies of those `photos` that have one as a separate file.
    pub fn live_movies(&self, photos: &[FileId]) -> Result<Vec<(FileId, FileId)>, DbError> {
        let mut stmt = self
            .conn()
            .prepare_cached("SELECT clip_id FROM files WHERE id = ?1 AND clip_id IS NOT NULL;")
            .map_err(map_sqlite)?;
        let mut movies = Vec::new();
        for &photo in photos {
            let movie = stmt
                .query_row([photo.0], |row| row.get(0))
                .optional()
                .map_err(map_sqlite)?;
            movies.extend(movie.map(|movie| (photo, FileId(movie))));
        }
        Ok(movies)
    }
}

#[cfg(test)]
mod tests {
    use albumen_model::{ContentHash, DualTime, ItemRecord, MediaEntry, Orientation, TimeSource};

    use super::*;
    use crate::index::{FileContents, IndexDb, ItemSearchMeta, VideoContents};
    use crate::search::{SearchFilter, search_items};
    use crate::{DbWriteCmd, DbWriterHandle, find_exact_duplicates, list_dhash_candidates};

    /// What to put into the index: path, identifier and duration.
    type File = (&'static str, Option<u8>, Option<i64>);

    struct Fixture {
        _dir: tempfile::TempDir,
        volume: VolumeId,
        reader: IndexReader,
        writer: DbWriterHandle,
        ids: HashMap<&'static str, FileId>,
    }

    impl Fixture {
        fn new(files: &[File]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut db = IndexDb::open(&dir.path().join("index.db")).unwrap().db;
            let volume = db.upsert_volume("test", "test", None, 0, true).unwrap();
            let items: Vec<ItemRecord> = files.iter().map(|file| item(volume, file.0)).collect();
            let ids = db.upsert_items(&items).unwrap();
            let reader = db.open_reader().unwrap();
            let writer = DbWriterHandle::spawn(db).unwrap();
            for (&(path, live_id, duration_ms), &id) in files.iter().zip(&ids) {
                let contents = FileContents {
                    content_hash: ContentHash(
                        [if path.contains("copy") { 1 } else { id.0 as u8 }; 32],
                    ),
                    size: Some((40, 30)),
                    orientation: Orientation::IDENTITY,
                    time: None,
                    dhash: Some(1),
                    search: ItemSearchMeta::default(),
                    grid_thumb: None,
                    video: duration_ms.map(|ms| VideoContents {
                        duration_ms: Some(ms),
                        codec: "HEVC".into(),
                        created_ms: None,
                    }),
                    live_id: live_id.map(|byte| LiveId([byte; 16])),
                    clip: path
                        .contains("motion")
                        .then_some(ByteRange { offset: 7, len: 9 }),
                    status: FileStatus::Online,
                };
                let contents = Box::new(contents);
                writer
                    .send(DbWriteCmd::StoreContents { id, contents })
                    .unwrap();
            }
            Self {
                _dir: dir,
                volume,
                reader,
                writer,
                ids: files.iter().map(|file| file.0).zip(ids).collect(),
            }
        }

        fn pair(&self) {
            self.writer
                .send(DbWriteCmd::PairLivePhotos(
                    self.volume,
                    Some(LiveDecisions::new()),
                ))
                .unwrap();
            self.writer.flush().unwrap();
        }

        /// Everything in the timeline, with the movie of each Live Photo.
        fn timeline(&self) -> Vec<(&'static str, MediaKind, Option<LiveClip>)> {
            let mut clips = self.reader.live_clips(self.volume).unwrap();
            let shown = self.reader.timeline_batch(self.volume, FileId(0)).unwrap();
            shown
                .iter()
                .map(|item| {
                    let mut names = self.ids.iter();
                    let name = names.find(|(_, id)| **id == item.entry.id).unwrap().0;
                    (*name, item.entry.kind, clips.remove(&item.entry.id))
                })
                .collect()
        }
    }

    fn item(volume: VolumeId, path: &str) -> ItemRecord {
        let is_movie = path.to_ascii_lowercase().ends_with(".mov") || path.ends_with(".mp4");
        ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: None,
                volume_id: volume,
                kind: if is_movie {
                    MediaKind::Video
                } else {
                    MediaKind::Image
                },
                time: DualTime {
                    local_wall_ms: 1,
                    utc_sort_ms: 1,
                    tz_offset_min: None,
                    source: TimeSource::FileMtime,
                },
                width: None,
                height: None,
                orientation: Orientation::IDENTITY,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
            },
            rel_path: path.to_owned(),
            file_size: 100,
            mtime_ns: 1,
            format: if is_movie {
                ImageFormat::Unknown
            } else {
                ImageFormat::Heif
            },
            grid_thumb: None,
            preview_thumb: None,
        }
    }

    fn file(name: &str) -> Option<LiveClip> {
        Some(LiveClip::File(name.into()))
    }

    #[test]
    fn two_halves_become_one_photo_and_everything_else_stays() {
        use MediaKind::{Image, LivePhoto, Video};
        let index = Fixture::new(&[
            ("a/IMG_1.HEIC", Some(1), None),
            ("a/IMG_1.MOV", Some(1), Some(2_800)),
            // Edited on the phone: the same identifier four times. Names decide.
            ("a/IMG_2.HEIC", Some(2), None),
            ("a/IMG_2.MOV", Some(2), Some(2_800)),
            ("a/IMG_E2.HEIC", Some(2), None),
            ("a/IMG_E2.MOV", Some(2), Some(2_800)),
            // Renamed, but the identifier is still there.
            ("a/beach.HEIC", Some(3), None),
            ("a/waves.MOV", Some(3), Some(2_800)),
            // The same name, but recorded separately.
            ("a/IMG_4.HEIC", Some(4), None),
            ("a/IMG_4.MOV", Some(5), Some(2_800)),
            // Another folder.
            ("b/IMG_1.MOV", Some(1), Some(2_800)),
            // Converted photos lost the identifier. A long video is a video.
            ("c/IMG_6.jpg", None, None),
            ("c/IMG_6.MOV", Some(6), Some(2_800)),
            ("c/IMG_7.jpg", None, None),
            ("c/IMG_7.MOV", None, Some(60_000)),
            ("c/motion.jpg", None, None),
        ]);
        let before = index.timeline();
        assert_eq!(before.iter().filter(|row| row.1 == Video).count(), 8);
        index.pair();
        let inside = LiveClip::Inside(ByteRange { offset: 7, len: 9 });
        let expected = [
            ("a/IMG_1.HEIC", LivePhoto, file("IMG_1.MOV")),
            ("a/IMG_2.HEIC", LivePhoto, file("IMG_2.MOV")),
            ("a/IMG_E2.HEIC", LivePhoto, file("IMG_E2.MOV")),
            ("a/beach.HEIC", LivePhoto, file("waves.MOV")),
            ("a/IMG_4.HEIC", Image, None),
            ("a/IMG_4.MOV", Video, None),
            ("b/IMG_1.MOV", Video, None),
            ("c/IMG_6.jpg", Image, None),
            ("c/IMG_6.MOV", Video, None),
            ("c/IMG_7.jpg", Image, None),
            ("c/IMG_7.MOV", Video, None),
            ("c/motion.jpg", LivePhoto, Some(inside)),
        ];
        assert_eq!(index.timeline(), expected);
        index.pair();
        assert_eq!(
            index.timeline(),
            expected,
            "nothing changes the second time"
        );

        let found = |media_kind| {
            let filter = SearchFilter {
                media_kind,
                ..SearchFilter::default()
            };
            search_items(&index.reader, &filter).unwrap().len()
        };
        assert_eq!(found(None), 12);
        assert_eq!(found(Some(LivePhoto)), 5);
        assert_eq!(found(Some(Image)), 3);
        assert_eq!(found(Some(Video)), 4);
    }

    #[test]
    fn half_of_a_pair_is_shown_on_its_own_again() {
        let files = [
            ("IMG_1.HEIC", Some(1), None),
            ("IMG_1.MOV", Some(1), Some(2_800)),
            ("IMG_2.HEIC", Some(2), None),
            ("IMG_2.MOV", Some(2), Some(2_800)),
        ];
        let index = Fixture::new(&files);
        index.pair();
        assert_eq!(index.timeline().len(), 2);
        let mark = |name, status| {
            let file_id = index.ids[name];
            let update = DbWriteCmd::UpdateItemStatus { file_id, status };
            index.writer.send(update).unwrap();
            index.pair();
        };
        mark("IMG_1.HEIC", FileStatus::Missing);
        mark("IMG_2.MOV", FileStatus::Missing);
        let expected = [
            ("IMG_1.MOV", MediaKind::Video, None),
            ("IMG_2.HEIC", MediaKind::Image, None),
        ];
        assert_eq!(index.timeline(), expected);
        mark("IMG_1.HEIC", FileStatus::Offline);
        mark("IMG_2.MOV", FileStatus::Online);
        assert_eq!(index.timeline().len(), 2, "both came back");
        assert!(
            index
                .timeline()
                .iter()
                .all(|row| row.1 == MediaKind::LivePhoto)
        );
    }

    #[test]
    fn manual_confirmation_and_unpairing_survive_reindex() {
        let index = Fixture::new(&[
            ("one.jpg", None, None),
            ("one.MOV", Some(3), Some(2000)),
            ("two.HEIC", Some(4), None),
            ("two.MOV", Some(4), Some(2100)),
        ]);
        index.pair();
        assert_eq!(index.timeline().len(), 3);
        let hash = |name: &str| ContentHash([index.ids[name].0 as u8; 32]);
        let choices = LiveDecisions::from([
            ((hash("one.jpg"), hash("one.MOV")), true),
            ((hash("two.HEIC"), hash("two.MOV")), false),
        ]);
        for _ in 0..2 {
            index
                .writer
                .send(DbWriteCmd::PairLivePhotos(
                    index.volume,
                    Some(choices.clone()),
                ))
                .unwrap();
            index.writer.flush().unwrap();
            let rows = index.timeline();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0].1, MediaKind::LivePhoto);
            assert_eq!(rows[1].1, MediaKind::Image);
            assert_eq!(rows[2].1, MediaKind::Video);
        }
        index
            .writer
            .send(DbWriteCmd::PairLivePhotos(index.volume, None))
            .unwrap();
        index.writer.flush().unwrap();
        assert_eq!(
            index.timeline().len(),
            4,
            "a missing backend must never hide a separate video"
        );
    }

    #[test]
    fn duplicates_are_photos_and_never_their_movies() {
        let index = Fixture::new(&[
            ("a/copy.HEIC", Some(1), None),
            ("a/copy.MOV", Some(1), Some(2_800)),
            ("b/copy.HEIC", None, None),
        ]);
        index.pair();
        let ids = |names: &[&str]| names.iter().map(|name| index.ids[name]).collect::<Vec<_>>();
        let groups = find_exact_duplicates(&index.reader, false, 2).unwrap();
        let members: Vec<_> = groups[0]
            .members
            .iter()
            .map(|m| (m.file_id, m.is_live))
            .collect();
        let photos = ids(&["a/copy.HEIC", "b/copy.HEIC"]);
        assert_eq!(members, [(photos[0], true), (photos[1], false)]);
        let similar = list_dhash_candidates(&index.reader, false).unwrap();
        assert_eq!(
            similar.iter().map(|c| c.file_id).collect::<Vec<_>>(),
            photos
        );
        let movies = index.reader.live_movies(&photos).unwrap();
        assert_eq!(movies, [(photos[0], index.ids["a/copy.MOV"])]);
    }
}
