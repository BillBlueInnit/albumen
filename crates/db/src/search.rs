//! Search over `cache/index.db`.
//!
//! A search reads every row once, which takes about 25 ms for 100,000 photos. That is
//! fast enough while typing, needs no second index to maintain, and unlike a word index
//! it finds parts of Chinese or Japanese names.

use albumen_model::{FileId, FileStatus, MediaKind, TimeSource};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use crate::index::IndexReader;
use crate::schema::{file_status_to_i64, media_kind_to_i64, time_source_to_i64};
use crate::{DbError, map_sqlite};

const MAX_WORDS: usize = 16;
const MAX_TEXT_LEN: usize = 4096;

const TEXT_COLS: [&str; 7] = [
    "rel_path",
    "camera_make",
    "camera_model",
    "lens_model",
    "keywords",
    "title",
    "description",
];

const ALL_TIME_SOURCES: [TimeSource; 7] = [
    TimeSource::FileMtime,
    TimeSource::FileName,
    TimeSource::Container,
    TimeSource::ExifLocalOnly,
    TimeSource::ExifWithGpsOffset,
    TimeSource::ExifWithOffset,
    TimeSource::UserOverride,
];

/// What to look for. Every condition that is set has to be met.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilter {
    /// Words that all have to occur in the path, camera, lens, keywords, title or
    /// description. A word may also be a part of a longer one, which matters for
    /// languages that do not separate words.
    pub text: Option<String>,
    /// Inclusive lower bound on the time at the place of the photo.
    pub date_from_ms: Option<i64>,
    /// Inclusive upper bound on the time at the place of the photo.
    pub date_to_ms: Option<i64>,
    /// Words that all have to occur in the make or model of the camera.
    pub camera: Option<String>,
    /// Case-insensitive substring filter on `lens_model`.
    pub lens_model: Option<String>,
    /// Folder prefix filter (`/`-normalized `dir_path`).
    pub folder_prefix: Option<String>,
    /// Minimum star rating (`1..=5`).
    pub min_rating: Option<i8>,
    /// Restrict results to one media kind.
    pub media_kind: Option<MediaKind>,
    /// Restrict results to items whose timestamp confidence is at least this rank.
    pub min_time_source: Option<TimeSource>,
    /// Whether offline volumes are included (`true` includes offline rows).
    pub include_offline: bool,
}

/// Conditions with their values bound as parameters.
#[derive(Default)]
struct Conditions {
    sql: Vec<String>,
    values: Vec<SqlValue>,
}

impl Conditions {
    fn bind(&mut self, value: SqlValue) -> usize {
        self.values.push(value);
        self.values.len()
    }

    fn compare(&mut self, column: &str, operator: &str, value: i64) {
        let p = self.bind(SqlValue::Integer(value));
        self.sql.push(format!("f.{column} {operator} ?{p}"));
    }

    /// Requires `text` somewhere in one of the columns.
    fn contains(&mut self, columns: &[&str], text: &str) {
        let p = self.bind(SqlValue::Text(format!("%{}%", escape_like(text))));
        let any: Vec<String> = columns
            .iter()
            .map(|column| format!("f.{column} LIKE ?{p} ESCAPE '\\'"))
            .collect();
        self.sql.push(format!("({})", any.join(" OR ")));
    }
}

/// Finds all photos that match `filter`. Files that are gone are never found.
pub fn search_items(reader: &IndexReader, filter: &SearchFilter) -> Result<Vec<FileId>, DbError> {
    let texts = [
        &filter.text,
        &filter.camera,
        &filter.lens_model,
        &filter.folder_prefix,
    ];
    if texts
        .into_iter()
        .flatten()
        .any(|text| text.len() > MAX_TEXT_LEN || text.contains('\0'))
    {
        return Ok(Vec::new());
    }

    let mut conditions = Conditions::default();
    conditions.compare("status", "!=", file_status_to_i64(FileStatus::Missing));
    // The movie of a Live Photo is found through its photo.
    conditions.sql.push("f.photo_id IS NULL".to_owned());
    if !filter.include_offline {
        conditions.compare("status", "!=", file_status_to_i64(FileStatus::Offline));
        conditions
            .sql
            .push("f.volume_id IN (SELECT id FROM volumes WHERE is_online = 1)".to_owned());
    }
    if let Some(from_ms) = filter.date_from_ms {
        conditions.compare("local_wall_ms", ">=", from_ms);
    }
    if let Some(to_ms) = filter.date_to_ms {
        conditions.compare("local_wall_ms", "<=", to_ms);
    }
    if let Some(rating) = filter.min_rating {
        conditions.compare("rating", ">=", i64::from(rating));
    }
    if let Some(kind) = filter.media_kind {
        // Whether a photo is a Live Photo depends on its movie.
        let (stored, clip) = match kind {
            MediaKind::Video => (MediaKind::Video, None),
            MediaKind::Image => (MediaKind::Image, Some("NOT ")),
            MediaKind::LivePhoto => (MediaKind::Image, Some("")),
        };
        conditions.compare("media_kind", "=", media_kind_to_i64(stored));
        if let Some(not) = clip {
            conditions.sql.push(format!(
                "{not}(f.clip_id IS NOT NULL OR f.clip_len IS NOT NULL)"
            ));
        }
    }
    if let Some(least) = filter.min_time_source {
        let trusted: Vec<String> = ALL_TIME_SOURCES
            .into_iter()
            .filter(|source| source.trust_rank() >= least.trust_rank())
            .map(|source| time_source_to_i64(source).to_string())
            .collect();
        conditions
            .sql
            .push(format!("f.time_source IN ({})", trusted.join(", ")));
    }
    if let Some(folder) = &filter.folder_prefix {
        let folder = folder
            .replace('\\', "/")
            .trim()
            .trim_matches('/')
            .to_owned();
        if !folder.is_empty() {
            let below = conditions.bind(SqlValue::Text(format!("{}/%", escape_like(&folder))));
            let exact = conditions.bind(SqlValue::Text(folder));
            conditions.sql.push(format!(
                "(f.dir_path = ?{exact} OR f.dir_path LIKE ?{below} ESCAPE '\\')"
            ));
        }
    }
    let lens = filter.lens_model.as_deref().unwrap_or_default().trim();
    if !lens.is_empty() {
        conditions.contains(&["lens_model"], lens);
    }
    let camera = filter.camera.as_deref().unwrap_or_default();
    for word in camera.split_whitespace().take(MAX_WORDS) {
        conditions.contains(&["camera_make", "camera_model"], word);
    }
    let words = filter
        .text
        .as_deref()
        .unwrap_or_default()
        .split_whitespace();
    for word in words.take(MAX_WORDS) {
        conditions.contains(&TEXT_COLS, word);
    }

    let sql = format!(
        "SELECT f.id FROM files f WHERE {};",
        conditions.sql.join(" AND ")
    );
    let mut stmt = reader.conn().prepare(&sql).map_err(map_sqlite)?;
    let rows = stmt
        .query_map(params_from_iter(conditions.values.iter()), |row| {
            row.get(0).map(FileId)
        })
        .map_err(map_sqlite)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
}

/// The most stars that a photo has, or 0 if nobody has rated any.
pub fn highest_rating(reader: &IndexReader) -> Result<i8, DbError> {
    reader
        .conn()
        .query_row(
            "SELECT COALESCE(MAX(rating), 0) FROM files WHERE rating IS NOT NULL AND status <> ?1;",
            [file_status_to_i64(FileStatus::Missing)],
            |row| row.get(0),
        )
        .map_err(map_sqlite)
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use albumen_model::{
        ContentHash, DualTime, FileId, FileStatus, ImageFormat, ItemRecord, MediaEntry, MediaKind,
        Orientation, TimeSource, VolumeId,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::{IndexDb, ItemSearchMeta};

    struct Seed {
        rel_path: &'static str,
        utc_ms: i64,
        kind: MediaKind,
        time_source: TimeSource,
        status: FileStatus,
        hash_byte: u8,
        meta: ItemSearchMeta,
    }

    fn seed_item(vol: VolumeId, s: &Seed) -> ItemRecord {
        ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash: Some(ContentHash([s.hash_byte; 32])),
                volume_id: vol,
                kind: s.kind,
                time: DualTime {
                    local_wall_ms: s.utc_ms,
                    utc_sort_ms: s.utc_ms,
                    tz_offset_min: Some(0),
                    source: s.time_source,
                },
                width: Some(4000),
                height: Some(3000),
                orientation: Orientation::IDENTITY,
                status: s.status,
                is_cloud_placeholder: false,
            },
            rel_path: s.rel_path.to_owned(),
            file_size: 1024,
            mtime_ns: 1_700_000_000_000_000_000,
            format: ImageFormat::Jpeg,
            grid_thumb: None,
            preview_thumb: None,
        }
    }

    fn setup_db() -> (TempDir, IndexDb, VolumeId, VolumeId) {
        let tmp = TempDir::new().expect("tempdir");
        let path = tmp.path().join("index.db");
        let mut db = IndexDb::open(&path).expect("open index").db;
        let v_on = db
            .upsert_volume("vol-online", r"C:\Photos\", Some("NTFS"), 1000, true)
            .expect("vol online");
        let v_off = db
            .upsert_volume("vol-offline", r"E:\Archive\", Some("exFAT"), 900, false)
            .expect("vol offline");

        let online_seeds = [
            Seed {
                rel_path: "2026/kyoto/ramen-shop.jpg",
                utc_ms: 1000,
                kind: MediaKind::Image,
                time_source: TimeSource::ExifWithOffset,
                status: FileStatus::Online,
                hash_byte: 1,
                meta: ItemSearchMeta {
                    camera_make: Some("SONY".to_owned()),
                    camera_model: Some("ILCE-7M4".to_owned()),
                    lens_model: Some("FE 35mm F1.4 GM".to_owned()),
                    keywords: Some("travel, food".to_owned()),
                    title: Some("京都拉面".to_owned()),
                    description: Some("Late night bowl".to_owned()),
                    rating: Some(5),
                },
            },
            Seed {
                rel_path: "2026/tokyo/shibuya.mp4",
                utc_ms: 2000,
                kind: MediaKind::Video,
                time_source: TimeSource::Container,
                status: FileStatus::Online,
                hash_byte: 2,
                meta: ItemSearchMeta {
                    camera_make: Some("Apple".to_owned()),
                    camera_model: Some("iPhone 16 Pro".to_owned()),
                    lens_model: Some("24mm f/1.78".to_owned()),
                    keywords: Some("night, city".to_owned()),
                    title: Some("Crossing".to_owned()),
                    description: Some("Rainy street".to_owned()),
                    rating: Some(3),
                },
            },
            Seed {
                rel_path: "2026-backup/copy.jpg",
                utc_ms: 3000,
                kind: MediaKind::Image,
                time_source: TimeSource::FileName,
                status: FileStatus::Online,
                hash_byte: 3,
                meta: ItemSearchMeta {
                    camera_make: Some("Canon".to_owned()),
                    camera_model: Some("EOS R5".to_owned()),
                    lens_model: Some("RF 50mm".to_owned()),
                    keywords: Some("backup".to_owned()),
                    title: Some("Archive shot".to_owned()),
                    description: None,
                    rating: Some(4),
                },
            },
            Seed {
                rel_path: "2026/kyoto/deleted.jpg",
                utc_ms: 4000,
                kind: MediaKind::Image,
                time_source: TimeSource::UserOverride,
                status: FileStatus::Missing,
                hash_byte: 4,
                meta: ItemSearchMeta {
                    camera_make: Some("SONY".to_owned()),
                    camera_model: Some("ILCE-7M4".to_owned()),
                    keywords: Some("ghost".to_owned()),
                    rating: Some(5),
                    ..ItemSearchMeta::default()
                },
            },
            Seed {
                rel_path: "2026/local_offline_item.jpg",
                utc_ms: 5000,
                kind: MediaKind::Image,
                time_source: TimeSource::ExifLocalOnly,
                status: FileStatus::Offline,
                hash_byte: 5,
                meta: ItemSearchMeta {
                    camera_make: Some("Fujifilm".to_owned()),
                    camera_model: Some("X100VI".to_owned()),
                    rating: Some(2),
                    ..ItemSearchMeta::default()
                },
            },
        ];

        for seed in &online_seeds {
            let ids = db.upsert_items(&[seed_item(v_on, seed)]).expect("upsert");
            db.update_item_search_meta(ids[0], &seed.meta)
                .expect("meta");
        }

        let off_seed = Seed {
            rel_path: "2025/drive_off.jpg",
            utc_ms: 6000,
            kind: MediaKind::Image,
            time_source: TimeSource::ExifWithGpsOffset,
            status: FileStatus::Online,
            hash_byte: 6,
            meta: ItemSearchMeta {
                camera_make: Some("Leica".to_owned()),
                camera_model: Some("Q3".to_owned()),
                keywords: Some("offline_vol".to_owned()),
                rating: Some(5),
                ..ItemSearchMeta::default()
            },
        };
        let ids = db
            .upsert_items(&[seed_item(v_off, &off_seed)])
            .expect("off");
        db.update_item_search_meta(ids[0], &off_seed.meta)
            .expect("off meta");

        (tmp, db, v_on, v_off)
    }

    fn find(reader: &IndexReader, filter: &SearchFilter) -> Vec<String> {
        let mut paths: Vec<String> = search_items(reader, filter)
            .expect("search")
            .into_iter()
            .map(|id| reader.get_item_by_id(id).unwrap().unwrap().rel_path)
            .collect();
        paths.sort_unstable();
        paths
    }

    fn text(words: &str) -> SearchFilter {
        SearchFilter {
            text: Some(words.to_owned()),
            include_offline: true,
            ..SearchFilter::default()
        }
    }

    #[test]
    fn every_word_may_occur_in_any_field_and_inside_longer_words() {
        let (_tmp, db, _, _) = setup_db();
        let reader = db.open_reader().expect("reader");
        for words in [
            "ramen-shop.jpg",
            "ILCE-7M4",
            "35mm",
            "TRAVEL",
            "京都拉面",
            "都拉",
            "bowl late",
            "sony kyoto 拉面",
        ] {
            assert_eq!(
                find(&reader, &text(words)),
                ["2026/kyoto/ramen-shop.jpg"],
                "{words}"
            );
        }
        // Special characters have no meaning of their own.
        for words in [
            "unclosed \"quote OR (bad):*",
            "%",
            "20_6",
            "sony crossing",
            "a\0b",
        ] {
            assert!(find(&reader, &text(words)).is_empty(), "{words}");
        }
        assert!(find(&reader, &text("ghost")).is_empty(), "deleted file");
        assert_eq!(find(&reader, &text("  ")).len(), 5);
    }

    #[test]
    fn stars_are_offered_as_far_as_photos_have_them() {
        let (_tmp, db, _, _) = setup_db();
        let highest = || highest_rating(&db.open_reader().unwrap()).unwrap();
        assert_eq!(highest(), 5);
        let rate = |sql: &str| db.conn().execute_batch(sql).unwrap();
        rate("UPDATE files SET rating = 2;");
        assert_eq!(highest(), 2);
        rate("UPDATE files SET rating = 0;");
        assert_eq!(highest(), 0);
        rate("UPDATE files SET rating = NULL;");
        assert_eq!(highest(), 0);
    }

    #[test]
    fn replacing_and_recycling_files_invalidates_what_was_known() {
        let (tmp, mut db, _, _) = setup_db();
        let reader = db.open_reader().unwrap();
        let id = search_items(&reader, &text("ramen")).unwrap()[0];
        let mut item = reader.get_item_by_id(id).unwrap().unwrap();
        db.update_item_dhash(id, Some(42)).unwrap();
        db.upsert_items(std::slice::from_ref(&item)).unwrap();
        assert_eq!(reader.get_item_dhash(id).unwrap(), Some(42));
        assert_eq!(
            reader.get_item_search_meta(id).unwrap().unwrap().rating,
            Some(5)
        );
        item.mtime_ns += 1;
        db.upsert_items(&[item]).unwrap();
        assert_eq!(reader.get_item_dhash(id).unwrap(), None);
        assert_eq!(
            reader.get_item_search_meta(id).unwrap().unwrap(),
            ItemSearchMeta::default()
        );
        assert_eq!(search_items(&reader, &text("ramen")).unwrap(), [id]);
        IndexDb::mark_items_missing_by_ids(&tmp.path().join("index.db"), &[id]).unwrap();
        assert!(search_items(&reader, &text("ramen")).unwrap().is_empty());
    }

    #[test]
    fn filters_respect_folder_boundaries_trust_and_offline_drives() {
        let (_tmp, db, _, _) = setup_db();
        let reader = db.open_reader().expect("reader");

        // Folder `2026` does not include its sibling `2026-backup`.
        let folder = SearchFilter {
            folder_prefix: Some(r"\2026\".to_owned()),
            ..SearchFilter::default()
        };
        assert_eq!(
            find(&reader, &folder),
            ["2026/kyoto/ramen-shop.jpg", "2026/tokyo/shibuya.mp4"]
        );

        let combined = SearchFilter {
            date_from_ms: Some(1000),
            date_to_ms: Some(2500),
            camera: Some("sony ilce".to_owned()),
            lens_model: Some("f1.4".to_owned()),
            min_rating: Some(5),
            media_kind: Some(MediaKind::Image),
            ..SearchFilter::default()
        };
        assert_eq!(find(&reader, &combined), ["2026/kyoto/ramen-shop.jpg"]);

        // `TimeSource::trust_rank` decides, not the order of the variants.
        let trusted = SearchFilter {
            min_time_source: Some(TimeSource::ExifWithGpsOffset),
            include_offline: true,
            ..SearchFilter::default()
        };
        assert_eq!(
            find(&reader, &trusted),
            ["2025/drive_off.jpg", "2026/kyoto/ramen-shop.jpg"]
        );

        // Both offline files and files of offline drives can be left out.
        assert_eq!(find(&reader, &SearchFilter::default()).len(), 3);
    }
}
