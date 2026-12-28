//! Structured FTS5 instant search over `cache/index.db` v2 (M3).

use albumen_model::{FileStatus, ItemRecord, MediaKind, TimeSource};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Row, params_from_iter};

use crate::index::{ITEM_SELECT_COLS, IndexReader, row_to_item};
use crate::schema::{file_status_to_i64, media_kind_to_i64, time_source_to_i64};
use crate::{DbError, map_sqlite};

const MAX_FTS_QUERY_BYTES: usize = 512;
const MAX_FTS_TERMS: usize = 16;
const MAX_SEARCH_LIMIT: usize = 1000;

const ALL_TIME_SOURCES: [TimeSource; 7] = [
    TimeSource::FileMtime,
    TimeSource::FileName,
    TimeSource::Container,
    TimeSource::ExifLocalOnly,
    TimeSource::ExifWithGpsOffset,
    TimeSource::ExifWithOffset,
    TimeSource::UserOverride,
];

/// Structured filter parameters combined with optional FTS5 free-text matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchFilter {
    /// Free-text query matched against filename, relative path, camera, lens,
    /// keywords, title, and description via escaped FTS5 syntax.
    pub text: Option<String>,
    /// Inclusive lower bound on `utc_sort_ms`.
    pub date_from_ms: Option<i64>,
    /// Inclusive upper bound on `utc_sort_ms`.
    pub date_to_ms: Option<i64>,
    /// Case-insensitive substring filter on `camera_make`.
    pub camera_make: Option<String>,
    /// Case-insensitive substring filter on `camera_model`.
    pub camera_model: Option<String>,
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

/// Single ranked search hit returned by [`search_items`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub item: ItemRecord,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub keywords: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub rating: Option<i8>,
}

/// Paged search output returned by [`search_items`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub total_count: u64,
}

/// Runs a filtered instant search against `cache/index.db` v2.
///
/// All user-supplied values are bound as SQL parameters, free-text queries are
/// safely quoted against FTS5 operator injection, `Missing` rows are always
/// excluded, and `limit` is clamped to `1000`.
pub fn search_items(
    reader: &IndexReader,
    filter: &SearchFilter,
    offset: usize,
    limit: usize,
) -> Result<SearchResult, DbError> {
    if offset > 10_000_000
        || [
            &filter.camera_make,
            &filter.camera_model,
            &filter.lens_model,
            &filter.folder_prefix,
        ]
        .into_iter()
        .flatten()
        .any(|s| s.len() > 4096 || s.contains('\0'))
    {
        return Ok(SearchResult::default());
    }
    let fts_query = filter.text.as_deref().and_then(build_fts5_search_query);
    let use_fts = fts_query.is_some();

    let mut from_clause = String::from("FROM files f ");
    if use_fts {
        from_clause = String::from("FROM files_fts JOIN files f ON f.id = files_fts.rowid ");
    }
    if !filter.include_offline {
        from_clause.push_str("JOIN volumes v ON v.id = f.volume_id ");
    }

    let mut clauses: Vec<String> = Vec::new();
    let mut bind_values: Vec<SqlValue> = Vec::new();

    let push_param = |params: &mut Vec<SqlValue>, val: SqlValue| -> usize {
        params.push(val);
        params.len()
    };

    if let Some(fts) = fts_query {
        let p = push_param(&mut bind_values, SqlValue::Text(fts));
        clauses.push(format!("files_fts MATCH ?{p}"));
    }

    let missing_p = push_param(
        &mut bind_values,
        SqlValue::Integer(file_status_to_i64(FileStatus::Missing)),
    );
    clauses.push(format!("f.status != ?{missing_p}"));

    if !filter.include_offline {
        let offline_p = push_param(
            &mut bind_values,
            SqlValue::Integer(file_status_to_i64(FileStatus::Offline)),
        );
        clauses.push(format!("f.status != ?{offline_p}"));
        clauses.push("v.is_online = 1".to_owned());
    }

    if let Some(from_ms) = filter.date_from_ms {
        let p = push_param(&mut bind_values, SqlValue::Integer(from_ms));
        clauses.push(format!("f.utc_sort_ms >= ?{p}"));
    }

    if let Some(to_ms) = filter.date_to_ms {
        let p = push_param(&mut bind_values, SqlValue::Integer(to_ms));
        clauses.push(format!("f.utc_sort_ms <= ?{p}"));
    }

    push_substr_filter(
        &mut clauses,
        &mut bind_values,
        "f.camera_make",
        filter.camera_make.as_deref(),
    );
    push_substr_filter(
        &mut clauses,
        &mut bind_values,
        "f.camera_model",
        filter.camera_model.as_deref(),
    );
    push_substr_filter(
        &mut clauses,
        &mut bind_values,
        "f.lens_model",
        filter.lens_model.as_deref(),
    );

    if let Some(raw_prefix) = filter.folder_prefix.as_deref() {
        let prefix = normalize_folder_prefix(raw_prefix);
        if !prefix.is_empty() {
            let escaped = format!("{}/%", escape_like(&prefix));
            let eq_p = push_param(&mut bind_values, SqlValue::Text(prefix));
            let like_p = push_param(&mut bind_values, SqlValue::Text(escaped));
            clauses.push(format!(
                "(f.dir_path = ?{eq_p} OR f.dir_path LIKE ?{like_p} ESCAPE '\\')"
            ));
        }
    }

    if let Some(min_rating) = filter.min_rating {
        let p = push_param(&mut bind_values, SqlValue::Integer(i64::from(min_rating)));
        clauses.push(format!("f.rating >= ?{p}"));
    }

    if let Some(kind) = filter.media_kind {
        let p = push_param(&mut bind_values, SqlValue::Integer(media_kind_to_i64(kind)));
        clauses.push(format!("f.media_kind = ?{p}"));
    }

    if let Some(min_source) = filter.min_time_source {
        let min_rank = min_source.trust_rank();
        let mut placeholders = Vec::new();
        for src in ALL_TIME_SOURCES {
            if src.trust_rank() >= min_rank {
                let p = push_param(&mut bind_values, SqlValue::Integer(time_source_to_i64(src)));
                placeholders.push(format!("?{p}"));
            }
        }
        if !placeholders.is_empty() {
            clauses.push(format!("f.time_source IN ({})", placeholders.join(", ")));
        }
    }

    let where_sql = clauses.join(" AND ");
    let count_sql = format!("SELECT COUNT(*) {from_clause}WHERE {where_sql};");
    let total_raw: i64 = reader
        .conn()
        .query_row(&count_sql, params_from_iter(bind_values.iter()), |row| {
            row.get(0)
        })
        .map_err(map_sqlite)?;
    let total_count = u64::try_from(total_raw).unwrap_or(0);

    let clamped_limit = limit.min(MAX_SEARCH_LIMIT);
    if clamped_limit == 0 || total_count == 0 {
        return Ok(SearchResult {
            hits: Vec::new(),
            total_count,
        });
    }

    let order_by = if use_fts {
        "ORDER BY bm25(files_fts) ASC, f.utc_sort_ms DESC, f.id DESC"
    } else {
        "ORDER BY f.utc_sort_ms DESC, f.id DESC"
    };

    let limit_val = i64::try_from(clamped_limit).unwrap_or(MAX_SEARCH_LIMIT as i64);
    let offset_val = i64::try_from(offset).unwrap_or(i64::MAX);
    let limit_p = push_param(&mut bind_values, SqlValue::Integer(limit_val));
    let offset_p = push_param(&mut bind_values, SqlValue::Integer(offset_val));

    let select_sql = format!(
        "SELECT {ITEM_SELECT_COLS},
                f.camera_make, f.camera_model, f.lens_model,
                f.keywords, f.title, f.description, f.rating
         {from_clause}
         WHERE {where_sql}
         {order_by}
         LIMIT ?{limit_p} OFFSET ?{offset_p};"
    );

    let mut stmt = reader.conn().prepare(&select_sql).map_err(map_sqlite)?;
    let rows = stmt
        .query_map(params_from_iter(bind_values.iter()), row_to_search_hit)
        .map_err(map_sqlite)?;
    let hits = rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)?;

    Ok(SearchResult { hits, total_count })
}

/// Converts raw user text into a safe FTS5 match expression.
///
/// Each whitespace-separated token is stripped of control characters (including
/// NUL), double-quoted (doubling internal `"`), and given a trailing `*` prefix
/// operator only when it consists solely of alphanumeric characters (including
/// CJK ideographs).
fn build_fts5_search_query(raw: &str) -> Option<String> {
    let capped = &raw[..raw.floor_char_boundary(MAX_FTS_QUERY_BYTES)];
    let mut terms = Vec::new();
    for token in capped.split_whitespace() {
        if terms.len() >= MAX_FTS_TERMS {
            break;
        }
        let clean: String = token.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            continue;
        }
        let allow_prefix = clean.chars().all(char::is_alphanumeric);
        let mut quoted = String::with_capacity(clean.len() + 3);
        quoted.push('"');
        for ch in clean.chars() {
            if ch == '"' {
                quoted.push('"');
            }
            quoted.push(ch);
        }
        quoted.push('"');
        if allow_prefix {
            quoted.push('*');
        }
        terms.push(quoted);
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

fn push_substr_filter(
    clauses: &mut Vec<String>,
    bind_values: &mut Vec<SqlValue>,
    column: &str,
    raw: Option<&str>,
) {
    let Some(value) = raw else {
        return;
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    let pattern = format!("%{}%", escape_like(&trimmed.to_lowercase()));
    bind_values.push(SqlValue::Text(pattern));
    let p = bind_values.len();
    clauses.push(format!("LOWER({column}) LIKE ?{p} ESCAPE '\\'"));
}

fn normalize_folder_prefix(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    replaced.trim().trim_matches('/').to_owned()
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

fn row_to_search_hit(row: &Row<'_>) -> rusqlite::Result<SearchHit> {
    let item = row_to_item(row)?;
    let rating = row
        .get::<_, Option<i64>>(29)?
        .and_then(|v| i8::try_from(v).ok());
    Ok(SearchHit {
        item,
        camera_make: row.get(23)?,
        camera_model: row.get(24)?,
        lens_model: row.get(25)?,
        keywords: row.get(26)?,
        title: row.get(27)?,
        description: row.get(28)?,
        rating,
    })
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

    #[test]
    fn fts5_builder_sanitizes_adversarial_and_cjk_inputs() {
        assert_eq!(build_fts5_search_query("   \0\t\n "), None);
        assert_eq!(
            build_fts5_search_query("ramen"),
            Some("\"ramen\"*".to_owned())
        );
        assert_eq!(
            build_fts5_search_query("京都"),
            Some("\"京都\"*".to_owned())
        );
        assert_eq!(
            build_fts5_search_query("ramen-shop.jpg"),
            Some("\"ramen-shop.jpg\"".to_owned())
        );
        assert_eq!(
            build_fts5_search_query("unclosed \"quote OR (bad):*\0"),
            Some("\"unclosed\"* \"\"\"quote\" \"OR\"* \"(bad):*\"".to_owned())
        );
    }

    #[test]
    fn replacing_and_recycling_files_invalidates_cached_results() {
        let (tmp, mut db, _, _) = setup_db();
        let reader = db.open_reader().unwrap();
        let filter = SearchFilter {
            text: Some("ramen".into()),
            ..Default::default()
        };
        let mut item = search_items(&reader, &filter, 0, 10)
            .unwrap()
            .hits
            .remove(0)
            .item;
        let id = item.entry.id;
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
        assert_eq!(
            search_items(&reader, &filter, 0, 10).unwrap().total_count,
            1
        );
        IndexDb::mark_items_missing_by_ids(&tmp.path().join("index.db"), &[id]).unwrap();
        assert_eq!(
            search_items(&reader, &filter, 0, 10).unwrap().total_count,
            0
        );
    }

    #[test]
    fn fts5_matches_all_indexed_columns_cjk_and_handles_special_chars() {
        let (_tmp, db, _, _) = setup_db();
        let reader = db.open_reader().expect("reader");

        for q in [
            "ramen-shop.jpg",
            "ILCE-7M4",
            "35mm",
            "travel",
            "京都拉面",
            "night bowl",
            "SONY",
        ] {
            let res = search_items(
                &reader,
                &SearchFilter {
                    text: Some(q.to_owned()),
                    ..SearchFilter::default()
                },
                0,
                50,
            )
            .expect("search");
            assert_eq!(res.total_count, 1, "query {q}");
            assert_eq!(res.hits[0].item.rel_path, "2026/kyoto/ramen-shop.jpg");
        }

        // Adversarial syntax must execute safely without SQLite FTS5 syntax errors.
        let adv = search_items(
            &reader,
            &SearchFilter {
                text: Some("unclosed \"quote OR (bad):*\0".to_owned()),
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("adversarial query must not fail");
        assert_eq!(adv.total_count, 0);

        // Missing items are always excluded even when matching FTS text.
        let missing = search_items(
            &reader,
            &SearchFilter {
                text: Some("ghost".to_owned()),
                include_offline: true,
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("ghost");
        assert_eq!(missing.total_count, 0);
    }

    #[test]
    fn structured_filters_folder_boundary_trust_rank_offline_and_pagination() {
        let (_tmp, db, _, _) = setup_db();
        let reader = db.open_reader().expect("reader");

        // Folder prefix `2026` must NOT match sibling `2026-backup`.
        let folder = search_items(
            &reader,
            &SearchFilter {
                folder_prefix: Some(r"\2026\".to_owned()),
                include_offline: false,
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("folder");
        assert_eq!(folder.total_count, 2);
        let paths: Vec<_> = folder
            .hits
            .iter()
            .map(|h| h.item.rel_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec!["2026/tokyo/shibuya.mp4", "2026/kyoto/ramen-shop.jpg"]
        );

        // Date range inclusive bounds + media_kind + rating + camera/lens substring.
        let filtered = search_items(
            &reader,
            &SearchFilter {
                date_from_ms: Some(1000),
                date_to_ms: Some(2500),
                camera_make: Some("sony".to_owned()),
                camera_model: Some("ilce".to_owned()),
                lens_model: Some("f1.4".to_owned()),
                min_rating: Some(5),
                media_kind: Some(MediaKind::Image),
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("filtered");
        assert_eq!(filtered.total_count, 1);
        assert_eq!(filtered.hits[0].rating, Some(5));

        // LIKE wildcards in substring filters are escaped literally.
        let wildcard = search_items(
            &reader,
            &SearchFilter {
                camera_make: Some("%".to_owned()),
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("wildcard");
        assert_eq!(wildcard.total_count, 0);

        // min_time_source uses TimeSource::trust_rank(), NOT derived Ord!
        let trusted = search_items(
            &reader,
            &SearchFilter {
                min_time_source: Some(TimeSource::ExifWithGpsOffset),
                include_offline: true,
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("trusted");
        let trusted_paths: Vec<_> = trusted
            .hits
            .iter()
            .map(|h| h.item.rel_path.as_str())
            .collect();
        assert_eq!(
            trusted_paths,
            vec!["2025/drive_off.jpg", "2026/kyoto/ramen-shop.jpg"]
        );

        // include_offline toggles both FileStatus::Offline rows and offline volumes.
        let all_online = search_items(&reader, &SearchFilter::default(), 0, 50).expect("online");
        assert_eq!(all_online.total_count, 3);
        let with_offline = search_items(
            &reader,
            &SearchFilter {
                include_offline: true,
                ..SearchFilter::default()
            },
            0,
            50,
        )
        .expect("with offline");
        assert_eq!(with_offline.total_count, 5);

        // Pagination preserves accurate total_count and stable ordering.
        let page1 = search_items(
            &reader,
            &SearchFilter {
                include_offline: true,
                ..SearchFilter::default()
            },
            0,
            2,
        )
        .expect("page1");
        assert_eq!(page1.total_count, 5);
        assert_eq!(page1.hits.len(), 2);
        assert_eq!(page1.hits[0].item.rel_path, "2025/drive_off.jpg");
        assert_eq!(page1.hits[1].item.rel_path, "2026/local_offline_item.jpg");

        let page2 = search_items(
            &reader,
            &SearchFilter {
                include_offline: true,
                ..SearchFilter::default()
            },
            2,
            2,
        )
        .expect("page2");
        assert_eq!(page2.total_count, 5);
        assert_eq!(page2.hits.len(), 2);
        assert_eq!(page2.hits[0].item.rel_path, "2026-backup/copy.jpg");
        assert_eq!(page2.hits[1].item.rel_path, "2026/tokyo/shibuya.mp4");

        let zero_lim = search_items(
            &reader,
            &SearchFilter {
                include_offline: true,
                ..SearchFilter::default()
            },
            0,
            0,
        )
        .expect("zero limit");
        assert_eq!(zero_lim.total_count, 5);
        assert!(zero_lim.hits.is_empty());
    }
}
