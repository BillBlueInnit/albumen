//! Facade for batch capture-time shift and timezone reassignment (M2 Wave 3a, ADR 0011).
//!
//! Time shifts and timezone reassignments operate strictly with fixed UTC
//! offsets (`-14:00..=+14:00`) — automatic historical DST transitions are not
//! applied.

use std::path::Path;

use albumen_db::albums::OverrideMutation;
use albumen_db::{DbError, LibraryDb};
use albumen_metadata::time::{shift_dual_time_minutes, wall_ms_to_ymd};
use albumen_model::{ContentHash, DualTime, FileId, ImageFormat, TimeSource};
use thiserror::Error;

use crate::capture_time::{DUAL_TIME_OVERRIDE, encode_dual_time, overridden_times};

const MS_PER_DAY: i64 = 86_400_000;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_MIN: i64 = 60_000;
const MIN_TZ_OFFSET: i16 = -840;
const MAX_TZ_OFFSET: i16 = 840;

/// Single media item selected for batch time shift or timezone reassignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeShiftItem {
    pub file_id: FileId,
    pub content_hash: ContentHash,
    pub current_time: DualTime,
    pub format: ImageFormat,
}

/// Describes a uniform fixed-offset time shift and/or timezone reassignment
/// across selected items (no automatic DST adjustment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTimeShiftRequest {
    pub items: Vec<TimeShiftItem>,
    pub delta_minutes: i64,
    pub new_tz_offset_min: Option<i16>,
}

/// Destination indicator shown in the Before -> After preview table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeShiftTargetMode {
    LibraryOverride,
}

/// Preview row comparing capture time before and after a batch shift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeShiftDiffRow {
    pub file_id: FileId,
    pub content_hash: ContentHash,
    pub before_display: String,
    pub after_display: String,
    pub new_dual_time: DualTime,
    pub target_mode: TimeShiftTargetMode,
}

/// Errors produced while previewing or applying batch time shifts.
#[derive(Debug, Error)]
pub enum BatchTimeError {
    #[error("timezone offset {0} is out of range (-840..=+840)")]
    InvalidTimezoneOffset(i16),
    #[error("time shift overflowed representable timestamp range")]
    TimestampOverflow,
    #[error(transparent)]
    Db(#[from] DbError),
}

/// Pure checked preview of [`BatchTimeShiftRequest`] (fixed UTC offsets, no
/// automatic DST adjustment; does not mutate storage).
pub fn preview_time_shift(
    req: &BatchTimeShiftRequest,
) -> Result<Vec<TimeShiftDiffRow>, BatchTimeError> {
    if let Some(off) = req.new_tz_offset_min
        && !(MIN_TZ_OFFSET..=MAX_TZ_OFFSET).contains(&off)
    {
        return Err(BatchTimeError::InvalidTimezoneOffset(off));
    }

    let mut rows = Vec::with_capacity(req.items.len());
    for item in &req.items {
        let mut shifted = shift_dual_time_minutes(item.current_time, req.delta_minutes)
            .ok_or(BatchTimeError::TimestampOverflow)?;
        if let Some(new_off) = req.new_tz_offset_min {
            // Re-interpret the wall-clock timestamp at the new fixed UTC offset:
            // keep local_wall_ms stable and recompute utc_sort_ms = local_wall_ms - new_off.
            let new_utc = shifted
                .local_wall_ms
                .checked_sub(i64::from(new_off) * MS_PER_MIN)
                .ok_or(BatchTimeError::TimestampOverflow)?;
            shifted.utc_sort_ms = new_utc;
            shifted.tz_offset_min = Some(new_off);
        }
        shifted.source = TimeSource::UserOverride;
        rows.push(TimeShiftDiffRow {
            file_id: item.file_id,
            content_hash: item.content_hash,
            before_display: format_dual_time(item.current_time),
            after_display: format_dual_time(shifted),
            new_dual_time: shifted,
            target_mode: TimeShiftTargetMode::LibraryOverride,
        });
    }
    Ok(rows)
}

/// Applies the batch shift atomically (all-or-nothing) as undoable
/// `library.db` `user_overrides` entries using fixed UTC offsets (no automatic
/// DST adjustment).
pub fn apply_time_shift(
    req: &BatchTimeShiftRequest,
    now_ms: i64,
    library: &mut LibraryDb,
) -> Result<Vec<TimeShiftDiffRow>, BatchTimeError> {
    let rows = preview_time_shift(req)?;
    let mutations: Vec<OverrideMutation> = req
        .items
        .iter()
        .zip(rows.iter())
        .map(|(item, row)| OverrideMutation {
            content_hash: item.content_hash,
            field_key: DUAL_TIME_OVERRIDE.to_owned(),
            value_json: Some(encode_dual_time(row.new_dual_time)),
        })
        .collect();
    library.upsert_overrides_batch(&mutations, now_ms)?;
    Ok(rows)
}

/// Looks up what a time shift needs to know about photos of the library, with their names.
/// Photos that have not been read yet are left out.
pub fn shift_items(
    index_db_path: &Path,
    library: &LibraryDb,
    ids: &[FileId],
) -> Result<Vec<(String, TimeShiftItem)>, DbError> {
    let reader = albumen_db::open_index_reader(index_db_path)?;
    let corrected = overridden_times(library)?;
    let mut items = Vec::with_capacity(ids.len());
    for &id in ids {
        let Some(item) = reader.get_item_by_id(id)? else {
            continue;
        };
        let Some(content_hash) = item.entry.content_hash else {
            continue;
        };
        let name = item.rel_path.rsplit('/').next().unwrap_or_default();
        items.push((
            name.to_owned(),
            TimeShiftItem {
                file_id: id,
                content_hash,
                current_time: corrected
                    .get(&content_hash)
                    .copied()
                    .unwrap_or(item.entry.time),
                format: item.format,
            },
        ));
    }
    Ok(items)
}

/// Formats a [`DualTime`] using its capture-location wall clock (`YYYY-MM-DD HH:MM[±HH:MM]`).
pub fn format_dual_time(time: DualTime) -> String {
    let (year, month, day) = wall_ms_to_ymd(time.local_wall_ms).unwrap_or((1970, 1, 1));
    let tod = time.local_wall_ms.rem_euclid(MS_PER_DAY);
    let hour = tod / MS_PER_HOUR;
    let minute = (tod % MS_PER_HOUR) / MS_PER_MIN;
    match time.tz_offset_min {
        Some(0) => format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC"),
        Some(off) => {
            let sign = if off >= 0 { '+' } else { '-' };
            let abs = off.unsigned_abs();
            format!(
                "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC{sign}{:02}:{:02}",
                abs / 60,
                abs % 60
            )
        }
        None => format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}"),
    }
}

#[cfg(test)]
mod tests {
    use albumen_metadata::time::civil_with_offset_to_dual;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn handles_year_rollover_and_timezone_reassign_with_atomic_batch_and_undo() {
        let tmp = TempDir::new().unwrap();
        let mut lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();

        // 2025-12-31 23:30:00 +09:00 (Tokyo)
        let tokyo =
            civil_with_offset_to_dual((2025, 12, 31, 23, 30, 0), 540, TimeSource::ExifWithOffset)
                .unwrap();
        let h1 = ContentHash([5u8; 32]);
        let h2 = ContentHash([6u8; 32]);
        let req = BatchTimeShiftRequest {
            items: vec![
                TimeShiftItem {
                    file_id: FileId(1),
                    content_hash: h1,
                    current_time: tokyo,
                    format: ImageFormat::Heif,
                },
                TimeShiftItem {
                    file_id: FileId(2),
                    content_hash: h2,
                    current_time: tokyo,
                    format: ImageFormat::Jpeg,
                },
            ],
            delta_minutes: 60,
            new_tz_offset_min: Some(0),
        };

        let applied = apply_time_shift(&req, 999, &mut lib).unwrap();
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].before_display, "2025-12-31 23:30 UTC+09:00");
        assert_eq!(applied[0].after_display, "2026-01-01 00:30 UTC");
        assert_eq!(applied[0].new_dual_time.tz_offset_min, Some(0));
        assert_eq!(
            applied[0].new_dual_time.local_wall_ms,
            applied[0].new_dual_time.utc_sort_ms
        );
        assert_eq!(applied[0].new_dual_time.source, TimeSource::UserOverride);

        // Undo reverts history cleanly for both items.
        assert!(lib.undo_last_override(h1).unwrap().is_some());
        assert!(lib.list_overrides(h1).unwrap().is_empty());
        assert!(lib.undo_last_override(h2).unwrap().is_some());
        assert!(lib.list_overrides(h2).unwrap().is_empty());

        let bad_tz = BatchTimeShiftRequest {
            new_tz_offset_min: Some(999),
            ..req.clone()
        };
        assert!(matches!(
            preview_time_shift(&bad_tz),
            Err(BatchTimeError::InvalidTimezoneOffset(999))
        ));

        let overflow = BatchTimeShiftRequest {
            delta_minutes: i64::MAX,
            ..req
        };
        assert!(matches!(
            preview_time_shift(&overflow),
            Err(BatchTimeError::TimestampOverflow)
        ));
    }
}
