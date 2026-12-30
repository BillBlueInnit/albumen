//! Finding photos by text and properties (ADR 0005, ADR 0010).
#![forbid(unsafe_code)]

use std::path::Path;

pub use albumen_db::search::SearchFilter;
use albumen_db::{open_index_reader, search_items};
use albumen_model::FileId;

use crate::EngineError;

/// Search over `cache/index.db`.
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

    /// Finds the photos that match `filter`, in no particular order.
    pub fn search(index_db_path: &Path, filter: &SearchFilter) -> Result<Vec<FileId>, EngineError> {
        let reader = open_index_reader(index_db_path)?;
        Ok(search_items(&reader, filter)?)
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

#[cfg(test)]
mod tests {
    use super::*;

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
