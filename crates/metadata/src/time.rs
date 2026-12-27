//! Dual-time capture timestamp extraction and priority resolution (ADR 0011).
//!
//! Stores:
//! * `local_wall_ms` — UTC-epoch-ms projection of the capture location's civil
//!   wall clock (keeps Year/Month/Day headers stable when the user travels).
//! * `utc_sort_ms` — best-effort UTC instant used for chronological sorting and
//!   Live Photo pairing.
//! * `tz_offset_min` — optional timezone offset east of UTC (`-840..=+840`).
//! * `source` — provenance ranked by [`TimeSource::trust_rank`].

use albumen_model::{DualTime, TimeSource};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::Offset;

const MS_PER_MIN: i64 = 60_000;
const MIN_OFFSET_MINUTES: i16 = -840; // UTC-14:00
const MAX_OFFSET_MINUTES: i16 = 840; // UTC+14:00

/// Candidate timestamp inputs collected during indexing, resolved by ADR 0011
/// trust ranking (`UserOverride` > `ExifWithOffset` > `ExifWithGpsOffset` >
/// `ExifLocalOnly` > `Container` > `FileName` > `FileMtime`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DualTimeInputs<'a> {
    /// Manual override saved by the user in `library.db`.
    pub user_override: Option<DualTime>,
    /// EXIF `DateTimeOriginal` civil wall clock `(Y, M, D, h, m, s)`.
    pub exif_datetime: Option<(i16, u8, u8, u8, u8, u8)>,
    /// EXIF `OffsetTimeOriginal` in minutes east of UTC.
    pub exif_offset_min: Option<i16>,
    /// GPS UTC instant (`GPSDateStamp` + `GPSTimeStamp`) in Unix ms.
    pub gps_utc_ms: Option<i64>,
    /// Video container UTC creation timestamp (`mvhd`) in Unix ms.
    pub container_utc_ms: Option<i64>,
    /// Filename used for deterministic timestamp extraction when higher sources are absent.
    pub file_name: Option<&'a str>,
    /// Filesystem modification time in Unix ms (lowest confidence fallback).
    pub file_mtime_ms: i64,
    /// Fallback timezone offset (minutes east of UTC) when converting UTC-only
    /// or wall-clock-only sources. Callers needing historical DST accuracy should
    /// compute this offset for the item's capture date rather than passing a
    /// fixed current offset.
    pub default_tz_offset_min: i16,
}

/// Converts a validated civil date-time to its UTC-epoch-ms wall-clock projection.
pub fn civil_to_wall_ms(
    year: i16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<i64> {
    let dt = validated_datetime(year, month, day, hour, minute, second)?;
    let ts = Offset::UTC.to_timestamp(dt).ok()?;
    Some(ts.as_millisecond())
}

/// Converts a civil date-time `(year, month, day, hour, minute, second)` plus an
/// offset (minutes east of UTC) to `(local_wall_ms, utc_sort_ms)`.
pub fn civil_with_offset_to_dual(
    civil: (i16, u8, u8, u8, u8, u8),
    offset_min: i16,
    source: TimeSource,
) -> Option<DualTime> {
    let (year, month, day, hour, minute, second) = civil;
    let clamped_offset = clamp_offset_min(offset_min)?;
    let local_wall_ms = civil_to_wall_ms(year, month, day, hour, minute, second)?;
    let utc_sort_ms = local_wall_ms.checked_sub(i64::from(clamped_offset) * MS_PER_MIN)?;
    Some(DualTime {
        local_wall_ms,
        utc_sort_ms,
        tz_offset_min: Some(clamped_offset),
        source,
    })
}

/// Converts a UTC instant (Unix ms) plus offset (minutes east of UTC) into a [`DualTime`].
pub fn utc_with_offset_to_dual(
    utc_ms: i64,
    offset_min: i16,
    source: TimeSource,
) -> Option<DualTime> {
    let clamped_offset = clamp_offset_min(offset_min)?;
    let local_wall_ms = utc_ms.checked_add(i64::from(clamped_offset) * MS_PER_MIN)?;
    Some(DualTime {
        local_wall_ms,
        utc_sort_ms: utc_ms,
        tz_offset_min: Some(clamped_offset),
        source,
    })
}

/// Derives a timezone offset (minutes east of UTC) from EXIF local wall-clock ms
/// and GPS UTC ms, rounded symmetrically (half away from zero) to the nearest
/// 15-minute timezone increment.
///
/// Returns `None` when the implied offset falls outside `-14:00..=+14:00`.
pub fn derive_gps_offset_min(exif_wall_ms: i64, gps_utc_ms: i64) -> Option<i16> {
    const MS_PER_QUARTER_HOUR: i128 = 15 * MS_PER_MIN as i128;
    let delta_ms = i128::from(exif_wall_ms) - i128::from(gps_utc_ms);
    let half = MS_PER_QUARTER_HOUR / 2;
    let quarters = if delta_ms >= 0 {
        (delta_ms + half) / MS_PER_QUARTER_HOUR
    } else {
        (delta_ms - half) / MS_PER_QUARTER_HOUR
    };
    let offset = i16::try_from(quarters.checked_mul(15)?).ok()?;
    clamp_offset_min(offset)
}

/// Resolves the highest-trust [`DualTime`] from `inputs` per ADR 0011.
pub fn resolve_dual_time(inputs: &DualTimeInputs<'_>) -> DualTime {
    let mut best = fallback_file_mtime(inputs.file_mtime_ms, inputs.default_tz_offset_min);

    if let Some(name) = inputs.file_name
        && let Some(candidate) = parse_filename_dual_time(name, inputs.default_tz_offset_min)
    {
        best = pick_higher_trust(best, candidate);
    }

    if let Some(container_utc_ms) = inputs.container_utc_ms {
        let candidate = if let Some(off) = inputs.exif_offset_min.and_then(clamp_offset_min) {
            utc_with_offset_to_dual(container_utc_ms, off, TimeSource::Container)
        } else {
            Some(utc_with_assumed_offset_to_dual(
                container_utc_ms,
                inputs.default_tz_offset_min,
                TimeSource::Container,
            ))
        };
        if let Some(candidate) = candidate {
            best = pick_higher_trust(best, candidate);
        }
    }

    if let Some((y, mo, d, h, mi, s)) = inputs.exif_datetime
        && let Some(wall_ms) = civil_to_wall_ms(y, mo, d, h, mi, s)
    {
        if let Some(offset_min) = inputs.exif_offset_min.and_then(clamp_offset_min) {
            if let Some(candidate) = civil_with_offset_to_dual(
                (y, mo, d, h, mi, s),
                offset_min,
                TimeSource::ExifWithOffset,
            ) {
                best = pick_higher_trust(best, candidate);
            }
        } else if let Some(gps_utc_ms) = inputs.gps_utc_ms
            && let Some(gps_off) = derive_gps_offset_min(wall_ms, gps_utc_ms)
            && let Some(candidate) = civil_with_offset_to_dual(
                (y, mo, d, h, mi, s),
                gps_off,
                TimeSource::ExifWithGpsOffset,
            )
        {
            best = pick_higher_trust(best, candidate);
        } else {
            let assumed = clamp_offset_min(inputs.default_tz_offset_min).unwrap_or(0);
            let utc_sort_ms = wall_ms.saturating_sub(i64::from(assumed) * MS_PER_MIN);
            let candidate = DualTime {
                local_wall_ms: wall_ms,
                utc_sort_ms,
                tz_offset_min: None,
                source: TimeSource::ExifLocalOnly,
            };
            best = pick_higher_trust(best, candidate);
        }
    }

    if let Some(user_override) = inputs.user_override {
        let mut normalized = user_override;
        normalized.tz_offset_min = normalized.tz_offset_min.and_then(clamp_offset_min);
        normalized.source = TimeSource::UserOverride;
        best = pick_higher_trust(best, normalized);
    }

    best
}

/// Parses a capture timestamp from common camera, screenshot, and messenger filenames.
///
/// Supported patterns:
/// * `IMG_YYYYMMDD_HHMMSS...`
/// * `PXL_YYYYMMDD_HHMMSS...`
/// * `VID_YYYYMMDD_HHMMSS...`
/// * `Screenshot_YYYY-MM-DD-HH-MM-SS...` / `Screenshot_YYYYMMDD_HHMMSS...`
/// * `mmexport<unix_ms>` (13 digits)
pub fn parse_filename_dual_time(file_name: &str, default_tz_offset_min: i16) -> Option<DualTime> {
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(base, _)| base);

    if let Some(rest) = strip_prefix_ci(stem, "mmexport") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 13 {
            let utc_ms = digits.parse::<i64>().ok()?;
            // Sanity range: 2000-01-01..=2100-01-01
            if (946_684_800_000..=4_102_444_800_000).contains(&utc_ms) {
                return Some(utc_with_assumed_offset_to_dual(
                    utc_ms,
                    default_tz_offset_min,
                    TimeSource::FileName,
                ));
            }
        }
        return None;
    }

    for prefix in ["IMG_", "PXL_", "VID_"] {
        if let Some(rest) = strip_prefix_ci(stem, prefix)
            && let Some((y, mo, d, h, mi, s)) = parse_compact_ymdhms(rest)
        {
            return local_only_filename_time(y, mo, d, h, mi, s, default_tz_offset_min);
        }
    }

    if let Some(rest) = strip_prefix_ci(stem, "Screenshot_")
        && let Some((y, mo, d, h, mi, s)) =
            parse_dashed_ymdhms(rest).or_else(|| parse_compact_ymdhms(rest))
    {
        return local_only_filename_time(y, mo, d, h, mi, s, default_tz_offset_min);
    }

    None
}

/// Projects `local_wall_ms` back to its `(year, month, day)` calendar date without
/// involving the machine's local timezone.
pub fn wall_ms_to_ymd(local_wall_ms: i64) -> Option<(i16, u8, u8)> {
    let ts = Timestamp::from_millisecond(local_wall_ms).ok()?;
    let zdt = ts.to_zoned_datetime(Offset::UTC.to_time_zone());
    Some((zdt.year(), zdt.month() as u8, zdt.day() as u8))
}

/// Shifts a [`DualTime`] instant by a signed duration in minutes, keeping the
/// timezone offset consistent (used by future M2 time-shift tools).
pub fn shift_dual_time_minutes(time: DualTime, delta_minutes: i64) -> Option<DualTime> {
    let delta_ms = delta_minutes.checked_mul(MS_PER_MIN)?;
    Some(DualTime {
        local_wall_ms: time.local_wall_ms.checked_add(delta_ms)?,
        utc_sort_ms: time.utc_sort_ms.checked_add(delta_ms)?,
        tz_offset_min: time.tz_offset_min,
        source: time.source,
    })
}

fn local_only_filename_time(
    y: i16,
    mo: u8,
    d: u8,
    h: u8,
    mi: u8,
    s: u8,
    default_tz_offset_min: i16,
) -> Option<DualTime> {
    let wall_ms = civil_to_wall_ms(y, mo, d, h, mi, s)?;
    let assumed = clamp_offset_min(default_tz_offset_min).unwrap_or(0);
    Some(DualTime {
        local_wall_ms: wall_ms,
        utc_sort_ms: wall_ms.checked_sub(i64::from(assumed) * MS_PER_MIN)?,
        tz_offset_min: None,
        source: TimeSource::FileName,
    })
}

fn utc_with_assumed_offset_to_dual(
    utc_ms: i64,
    default_tz_offset_min: i16,
    source: TimeSource,
) -> DualTime {
    let off = clamp_offset_min(default_tz_offset_min).unwrap_or(0);
    let local_wall_ms = utc_ms.saturating_add(i64::from(off) * MS_PER_MIN);
    DualTime {
        local_wall_ms,
        utc_sort_ms: utc_ms,
        // Never record a guessed fallback offset as known metadata.
        tz_offset_min: None,
        source,
    }
}

fn fallback_file_mtime(file_mtime_ms: i64, default_tz_offset_min: i16) -> DualTime {
    utc_with_assumed_offset_to_dual(file_mtime_ms, default_tz_offset_min, TimeSource::FileMtime)
}

fn pick_higher_trust(a: DualTime, b: DualTime) -> DualTime {
    if b.source.trust_rank() > a.source.trust_rank() {
        b
    } else {
        a
    }
}

fn clamp_offset_min(offset_min: i16) -> Option<i16> {
    (MIN_OFFSET_MINUTES..=MAX_OFFSET_MINUTES)
        .contains(&offset_min)
        .then_some(offset_min)
}

fn validated_datetime(
    year: i16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<DateTime> {
    if !(1900..=2100).contains(&year) {
        return None;
    }
    DateTime::new(
        year,
        month as i8,
        day as i8,
        hour as i8,
        minute as i8,
        second as i8,
        0,
    )
    .ok()
}

fn parse_compact_ymdhms(s: &str) -> Option<(i16, u8, u8, u8, u8, u8)> {
    let b = s.as_bytes();
    if b.len() < 15 || b[8] != b'_' {
        return None;
    }
    let y = parse_digits(b, 0, 4)? as i16;
    let mo = parse_digits(b, 4, 2)? as u8;
    let d = parse_digits(b, 6, 2)? as u8;
    let h = parse_digits(b, 9, 2)? as u8;
    let mi = parse_digits(b, 11, 2)? as u8;
    let sec = parse_digits(b, 13, 2)? as u8;
    validated_datetime(y, mo, d, h, mi, sec)?;
    Some((y, mo, d, h, mi, sec))
}

fn parse_dashed_ymdhms(s: &str) -> Option<(i16, u8, u8, u8, u8, u8)> {
    let b = s.as_bytes();
    // YYYY-MM-DD-HH-MM-SS (19 bytes)
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'-'
        || b[13] != b'-'
        || b[16] != b'-'
    {
        return None;
    }
    let y = parse_digits(b, 0, 4)? as i16;
    let mo = parse_digits(b, 5, 2)? as u8;
    let d = parse_digits(b, 8, 2)? as u8;
    let h = parse_digits(b, 11, 2)? as u8;
    let mi = parse_digits(b, 14, 2)? as u8;
    let sec = parse_digits(b, 17, 2)? as u8;
    validated_datetime(y, mo, d, h, mi, sec)?;
    Some((y, mo, d, h, mi, sec))
}

fn parse_digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let slice = bytes.get(start..start + len)?;
    let mut val = 0u32;
    for &ch in slice {
        if !ch.is_ascii_digit() {
            return None;
        }
        val = val * 10 + u32::from(ch - b'0');
    }
    Some(val)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokyo_evening_stays_on_tokyo_calendar_day_regardless_of_pc_offset() {
        // 2024-05-01 20:00:00 +09:00 (Tokyo) == 2024-05-01 11:00:00 UTC.
        // Even if the PC is currently at UTC-08:00 (-480), local_wall_ms stays 2024-05-01 20:00.
        let resolved = resolve_dual_time(&DualTimeInputs {
            exif_datetime: Some((2024, 5, 1, 20, 0, 0)),
            exif_offset_min: Some(540),
            default_tz_offset_min: -480,
            file_mtime_ms: 0,
            ..DualTimeInputs::default()
        });
        assert_eq!(resolved.source, TimeSource::ExifWithOffset);
        assert_eq!(resolved.tz_offset_min, Some(540));
        assert_eq!(wall_ms_to_ymd(resolved.local_wall_ms), Some((2024, 5, 1)));
        assert_eq!(
            resolved.local_wall_ms - resolved.utc_sort_ms,
            540 * MS_PER_MIN
        );

        // Late-night Tokyo 23:30 +09:00 (2024-05-01) == 14:30 UTC; stays May 1st!
        let late = resolve_dual_time(&DualTimeInputs {
            exif_datetime: Some((2024, 5, 1, 23, 30, 0)),
            exif_offset_min: Some(540),
            default_tz_offset_min: -480,
            ..DualTimeInputs::default()
        });
        assert_eq!(wall_ms_to_ymd(late.local_wall_ms), Some((2024, 5, 1)));
    }

    #[test]
    fn priority_chain_respects_trust_rank() {
        let gps_utc = civil_to_wall_ms(2024, 5, 1, 11, 2, 0).unwrap();
        let user = DualTime {
            local_wall_ms: 100,
            utc_sort_ms: 100,
            tz_offset_min: Some(0),
            source: TimeSource::FileMtime, // normalized to UserOverride
        };
        assert_eq!(
            resolve_dual_time(&DualTimeInputs {
                user_override: Some(user),
                exif_datetime: Some((2024, 5, 1, 20, 0, 0)),
                exif_offset_min: Some(540),
                gps_utc_ms: Some(gps_utc),
                container_utc_ms: Some(500),
                file_name: Some("IMG_20240501_120000.jpg"),
                file_mtime_ms: 10,
                default_tz_offset_min: 0,
            })
            .source,
            TimeSource::UserOverride
        );

        let gps_only = resolve_dual_time(&DualTimeInputs {
            exif_datetime: Some((2024, 5, 1, 20, 0, 0)),
            gps_utc_ms: Some(gps_utc),
            container_utc_ms: Some(500),
            file_name: Some("IMG_20240501_120000.jpg"),
            file_mtime_ms: 10,
            default_tz_offset_min: 0,
            ..DualTimeInputs::default()
        });
        assert_eq!(gps_only.source, TimeSource::ExifWithGpsOffset);
        assert_eq!(gps_only.tz_offset_min, Some(540));

        let local_only = resolve_dual_time(&DualTimeInputs {
            exif_datetime: Some((2024, 5, 1, 20, 0, 0)),
            container_utc_ms: Some(500),
            file_name: Some("IMG_20240501_120000.jpg"),
            file_mtime_ms: 10,
            default_tz_offset_min: 480,
            ..DualTimeInputs::default()
        });
        assert_eq!(local_only.source, TimeSource::ExifLocalOnly);
        assert_eq!(local_only.tz_offset_min, None);

        let container = resolve_dual_time(&DualTimeInputs {
            container_utc_ms: Some(1_714_561_200_000),
            file_name: Some("IMG_20240501_120000.jpg"),
            file_mtime_ms: 10,
            default_tz_offset_min: 0,
            ..DualTimeInputs::default()
        });
        assert_eq!(container.source, TimeSource::Container);

        let by_name = resolve_dual_time(&DualTimeInputs {
            file_name: Some("IMG_20240501_120000.jpg"),
            file_mtime_ms: 10,
            default_tz_offset_min: 0,
            ..DualTimeInputs::default()
        });
        assert_eq!(by_name.source, TimeSource::FileName);

        let mtime = resolve_dual_time(&DualTimeInputs {
            file_name: Some("random.jpg"),
            file_mtime_ms: 1_714_561_200_000,
            default_tz_offset_min: 0,
            ..DualTimeInputs::default()
        });
        assert_eq!(mtime.source, TimeSource::FileMtime);
    }

    #[test]
    fn filename_patterns_and_leap_year_validation() {
        assert!(parse_filename_dual_time("IMG_20240229_235959.jpg", 0).is_some());
        assert!(parse_filename_dual_time("IMG_20250229_235959.jpg", 0).is_none());
        assert!(parse_filename_dual_time("PXL_20240501_201530123.jpg", 0).is_some());
        assert!(parse_filename_dual_time("VID_20240501_080910.mp4", 0).is_some());
        assert!(parse_filename_dual_time("Screenshot_2024-05-01-20-15-30-99.png", 0).is_some());
        let mm = parse_filename_dual_time("mmexport1714560000123.jpg", 480).unwrap();
        assert_eq!(mm.utc_sort_ms, 1_714_560_000_123);
        assert_eq!(mm.source, TimeSource::FileName);
        assert!(parse_filename_dual_time("mmexport123.jpg", 0).is_none());
        assert!(
            derive_gps_offset_min(
                civil_to_wall_ms(2024, 5, 1, 20, 0, 0).unwrap(),
                civil_to_wall_ms(2024, 5, 2, 12, 0, 0).unwrap()
            )
            .is_none()
        );
        assert_eq!(
            shift_dual_time_minutes(mm, -60).unwrap().utc_sort_ms,
            1_714_556_400_123
        );
        // Extreme durations must return None instead of panicking on overflow.
        assert!(shift_dual_time_minutes(mm, i64::MAX).is_none());
        assert!(shift_dual_time_minutes(mm, i64::MIN).is_none());
    }

    #[test]
    fn assumed_offsets_stay_none_user_override_clamps_and_gps_rounds_symmetrically() {
        let mtime = resolve_dual_time(&DualTimeInputs {
            file_mtime_ms: 1_714_561_200_000,
            default_tz_offset_min: 480,
            ..DualTimeInputs::default()
        });
        assert_eq!(mtime.source, TimeSource::FileMtime);
        assert_eq!(mtime.tz_offset_min, None);
        assert_eq!(mtime.local_wall_ms - mtime.utc_sort_ms, 480 * MS_PER_MIN);

        let container_assumed = resolve_dual_time(&DualTimeInputs {
            container_utc_ms: Some(1_714_561_200_000),
            default_tz_offset_min: -480,
            ..DualTimeInputs::default()
        });
        assert_eq!(container_assumed.source, TimeSource::Container);
        assert_eq!(container_assumed.tz_offset_min, None);

        let container_explicit = resolve_dual_time(&DualTimeInputs {
            container_utc_ms: Some(1_714_561_200_000),
            exif_offset_min: Some(540),
            default_tz_offset_min: -480,
            ..DualTimeInputs::default()
        });
        assert_eq!(container_explicit.source, TimeSource::Container);
        assert_eq!(container_explicit.tz_offset_min, Some(540));

        let mm = parse_filename_dual_time("mmexport1714560000123.jpg", 480).unwrap();
        assert_eq!(mm.tz_offset_min, None);

        let invalid_override = resolve_dual_time(&DualTimeInputs {
            user_override: Some(DualTime {
                local_wall_ms: 100,
                utc_sort_ms: 100,
                tz_offset_min: Some(999),
                source: TimeSource::FileMtime,
            }),
            ..DualTimeInputs::default()
        });
        assert_eq!(invalid_override.source, TimeSource::UserOverride);
        assert_eq!(invalid_override.tz_offset_min, None);

        // Symmetric half-away-from-zero rounding around 0 at +/-7m30s (450_000 ms).
        let base = 1_714_560_000_000;
        assert_eq!(derive_gps_offset_min(base + 450_000, base), Some(15));
        assert_eq!(derive_gps_offset_min(base - 450_000, base), Some(-15));
        assert_eq!(derive_gps_offset_min(base + 449_999, base), Some(0));
        assert_eq!(derive_gps_offset_min(base - 449_999, base), Some(0));
    }
}
