//! Instant Search facade over `cache/index.db` v2 FTS5 + structured filters
//! (M3 Wave 1 WP-M3-5, ADR 0005, ADR 0010, ADR 0020).

use std::collections::HashSet;
use std::path::Path;

pub use albumen_db::search::SearchFilter;
use albumen_db::search::SearchHit;
use albumen_db::{LibraryDb, open_index_reader, search_items};
use albumen_model::{ContentHash, FileId, FileStatus, MediaKind};

use crate::EngineError;
use crate::batch_time::format_dual_time;

const MAX_SEARCH_LIMIT: usize = 500;
const DEFAULT_SEARCH_LIMIT: usize = 100;

/// Plain-data search query accepted from `crates/app`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub filter: SearchFilter,
    pub offset: usize,
    pub limit: usize,
}

/// Plain-data search hit row forwarded to the UI (no `rusqlite` or OS types).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHitView {
    pub file_id: FileId,
    pub content_hash: Option<ContentHash>,
    pub file_name: String,
    pub folder_label: String,
    pub rel_path: String,
    pub date_label: String,
    pub media_kind: MediaKind,
    pub is_offline: bool,
    pub is_cloud_placeholder: bool,
    pub is_favorite: bool,
    pub title: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub rating: Option<i8>,
}

/// Paged instant-search response returned by [`SearchService`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchPage {
    pub hits: Vec<SearchHitView>,
    pub total_count: u64,
}

/// Concrete instant-search facade over `cache/index.db` v2.
#[derive(Debug, Default, Clone, Copy)]
pub struct SearchService;

impl SearchService {
    /// Parses a `YYYY-MM-DD` date string into the inclusive start-of-day UTC
    /// millisecond timestamp (`00:00:00.000`). Empty/whitespace returns `Ok(None)`.
    pub fn parse_date_start_ms(text: &str) -> Result<Option<i64>, String> {
        let Some((y, m, d)) = parse_iso_date(text)? else {
            return Ok(None);
        };
        let ms = albumen_metadata::time::civil_to_wall_ms(y, m, d, 0, 0, 0)
            .ok_or_else(|| "invalid calendar date (expected YYYY-MM-DD)".to_owned())?;
        Ok(Some(ms))
    }

    /// Parses a `YYYY-MM-DD` date string into the inclusive end-of-day UTC
    /// millisecond timestamp (`23:59:59.999`). Empty/whitespace returns `Ok(None)`.
    pub fn parse_date_end_ms(text: &str) -> Result<Option<i64>, String> {
        let Some((y, m, d)) = parse_iso_date(text)? else {
            return Ok(None);
        };
        let sec_ms = albumen_metadata::time::civil_to_wall_ms(y, m, d, 23, 59, 59)
            .ok_or_else(|| "invalid calendar date (expected YYYY-MM-DD)".to_owned())?;
        sec_ms
            .checked_add(999)
            .map(Some)
            .ok_or_else(|| "date timestamp overflow".to_owned())
    }

    /// Runs `query` against `cache/index.db` at `index_db_path`, clamping
    /// pagination to `1..=500`.
    pub fn search(index_db_path: &Path, query: &SearchQuery) -> Result<SearchPage, EngineError> {
        Self::search_with_favorites(index_db_path, query, None)
    }

    /// Runs `query` against `cache/index.db` and optionally marks favorites
    /// loaded from `data/library.db` (keyed by stable [`ContentHash`]).
    pub fn search_with_library(
        index_db_path: &Path,
        library: &LibraryDb,
        query: &SearchQuery,
    ) -> Result<SearchPage, EngineError> {
        let favs: HashSet<ContentHash> = library.list_favorites()?.into_iter().collect();
        Self::search_with_favorites(index_db_path, query, Some(&favs))
    }

    fn search_with_favorites(
        index_db_path: &Path,
        query: &SearchQuery,
        favorites: Option<&HashSet<ContentHash>>,
    ) -> Result<SearchPage, EngineError> {
        let reader = open_index_reader(index_db_path)?;
        let limit = clamp_search_limit(query.limit);
        let result = search_items(&reader, &query.filter, query.offset, limit)?;
        let hits = result
            .hits
            .into_iter()
            .map(|hit| map_search_hit(hit, favorites))
            .collect();
        Ok(SearchPage {
            hits,
            total_count: result.total_count,
        })
    }
}

fn parse_iso_date(text: &str) -> Result<Option<(i16, u8, u8)>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes
            .iter()
            .enumerate()
            .any(|(i, b)| !matches!(i, 4 | 7) && !b.is_ascii_digit())
    {
        return Err("expected date format YYYY-MM-DD".to_owned());
    }
    let y: i16 = trimmed[0..4]
        .parse()
        .map_err(|_| "invalid year in YYYY-MM-DD".to_owned())?;
    let m: u8 = trimmed[5..7]
        .parse()
        .map_err(|_| "invalid month in YYYY-MM-DD".to_owned())?;
    let d: u8 = trimmed[8..10]
        .parse()
        .map_err(|_| "invalid day in YYYY-MM-DD".to_owned())?;
    // Validate strictly with `jiff` via `albumen_metadata::time::civil_to_wall_ms`.
    if albumen_metadata::time::civil_to_wall_ms(y, m, d, 0, 0, 0).is_none() {
        return Err("invalid calendar date (expected YYYY-MM-DD)".to_owned());
    }
    Ok(Some((y, m, d)))
}

fn clamp_search_limit(limit: usize) -> usize {
    if limit == 0 {
        DEFAULT_SEARCH_LIMIT
    } else {
        limit.min(MAX_SEARCH_LIMIT)
    }
}

fn map_search_hit(hit: SearchHit, favorites: Option<&HashSet<ContentHash>>) -> SearchHitView {
    let normalized = hit.item.rel_path.replace('\\', "/");
    let (folder_label, file_name) = match normalized.rsplit_once('/') {
        Some((dir, name)) => (dir.to_owned(), name.to_owned()),
        None => (String::new(), normalized.clone()),
    };
    let is_favorite = match (favorites, hit.item.entry.content_hash) {
        (Some(set), Some(hash)) => set.contains(&hash),
        _ => false,
    };
    SearchHitView {
        file_id: hit.item.entry.id,
        content_hash: hit.item.entry.content_hash,
        file_name,
        folder_label,
        rel_path: normalized,
        date_label: format_dual_time(hit.item.entry.time),
        media_kind: hit.item.entry.kind,
        is_offline: hit.item.entry.status == FileStatus::Offline,
        is_cloud_placeholder: hit.item.entry.is_cloud_placeholder,
        is_favorite,
        title: hit.title,
        camera_make: hit.camera_make,
        camera_model: hit.camera_model,
        lens_model: hit.lens_model,
        rating: hit.rating,
    }
}

#[cfg(test)]
mod tests {
    use albumen_db::{IndexDb, ItemSearchMeta};
    use albumen_model::{
        ContentHash, DualTime, ImageFormat, ItemRecord, MediaEntry, Orientation, TimeSource,
    };
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn clamps_limits_and_maps_search_hit_fields_cleanly() {
        assert_eq!(clamp_search_limit(0), DEFAULT_SEARCH_LIMIT);
        assert_eq!(clamp_search_limit(9999), MAX_SEARCH_LIMIT);
        assert_eq!(clamp_search_limit(25), 25);

        let hit = SearchHit {
            item: ItemRecord {
                entry: MediaEntry {
                    id: FileId(7),
                    content_hash: Some(ContentHash([4u8; 32])),
                    volume_id: albumen_model::VolumeId(1),
                    kind: MediaKind::Image,
                    time: DualTime {
                        local_wall_ms: 1_714_611_600_000,
                        utc_sort_ms: 1_714_579_200_000,
                        tz_offset_min: Some(540),
                        source: TimeSource::ExifWithOffset,
                    },
                    width: Some(4000),
                    height: Some(3000),
                    orientation: Orientation::IDENTITY,
                    status: FileStatus::Offline,
                    is_cloud_placeholder: true,
                },
                rel_path: r"2026\kyoto\temple.jpg".to_owned(),
                file_size: 1234,
                mtime_ns: 1_000_000_000,
                format: ImageFormat::Jpeg,
                grid_thumb: None,
                preview_thumb: None,
            },
            camera_make: Some("Fujifilm".to_owned()),
            camera_model: Some("X-T5".to_owned()),
            lens_model: Some("XF 35mm F1.4".to_owned()),
            keywords: Some("kyoto,temple".to_owned()),
            title: Some("Dawn Temple".to_owned()),
            description: None,
            rating: Some(5),
        };
        let mut favs = HashSet::new();
        favs.insert(ContentHash([4u8; 32]));
        let view = map_search_hit(hit, Some(&favs));
        assert_eq!(view.file_name, "temple.jpg");
        assert_eq!(view.folder_label, "2026/kyoto");
        assert_eq!(view.rel_path, "2026/kyoto/temple.jpg");
        assert!(view.is_offline);
        assert!(view.is_cloud_placeholder);
        assert!(view.is_favorite);
        assert_eq!(view.camera_model.as_deref(), Some("X-T5"));
        assert_eq!(view.rating, Some(5));
    }

    #[test]
    fn search_service_opens_v2_index_cleanly() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("cache/index.db");
        let mut db = IndexDb::open(&db_path).unwrap().db;
        let vol = db
            .upsert_volume("vol-s", "D:\\", Some("NTFS"), 1000, true)
            .unwrap();
        let ids = db
            .upsert_items(&[ItemRecord {
                entry: MediaEntry {
                    id: FileId(0),
                    content_hash: Some(ContentHash([1u8; 32])),
                    volume_id: vol,
                    kind: MediaKind::Image,
                    time: DualTime {
                        local_wall_ms: 1000,
                        utc_sort_ms: 1000,
                        tz_offset_min: Some(0),
                        source: TimeSource::ExifWithOffset,
                    },
                    width: Some(100),
                    height: Some(100),
                    orientation: Orientation::IDENTITY,
                    status: FileStatus::Online,
                    is_cloud_placeholder: false,
                },
                rel_path: "2026/kyoto/shrine.jpg".to_owned(),
                file_size: 2048,
                mtime_ns: 1_000_000_000,
                format: ImageFormat::Jpeg,
                grid_thumb: None,
                preview_thumb: None,
            }])
            .unwrap();
        db.update_item_search_meta(
            ids[0],
            &ItemSearchMeta {
                camera_make: Some("Fujifilm".to_owned()),
                camera_model: Some("X-T5".to_owned()),
                title: Some("Shrine".to_owned()),
                rating: Some(4),
                ..ItemSearchMeta::default()
            },
        )
        .unwrap();
        drop(db);

        let page = SearchService::search(
            &db_path,
            &SearchQuery {
                filter: SearchFilter {
                    text: Some("shrine".to_owned()),
                    ..SearchFilter::default()
                },
                offset: 0,
                limit: 50,
            },
        )
        .unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.hits[0].file_name, "shrine.jpg");
        assert_eq!(page.hits[0].camera_model.as_deref(), Some("X-T5"));
        assert_eq!(page.hits[0].rating, Some(4));
    }

    #[test]
    fn parse_date_bounds_validates_leap_years_and_inclusive_ms() {
        assert!(parse_iso_date("+026-01-01").is_err());
        assert!(parse_iso_date("2026-01-+1").is_err());
        assert_eq!(SearchService::parse_date_start_ms("   ").unwrap(), None);
        assert_eq!(SearchService::parse_date_end_ms("").unwrap(), None);

        let start = SearchService::parse_date_start_ms("2024-02-29")
            .unwrap()
            .unwrap();
        let end = SearchService::parse_date_end_ms("2024-02-29")
            .unwrap()
            .unwrap();
        assert_eq!(end - start, 86_399_999);

        assert!(SearchService::parse_date_start_ms("2025-02-29").is_err());
        assert!(SearchService::parse_date_end_ms("2025-02-29").is_err());
        assert!(SearchService::parse_date_start_ms("2024/02/29").is_err());
        assert!(SearchService::parse_date_start_ms("not-a-date").is_err());
    }
}
