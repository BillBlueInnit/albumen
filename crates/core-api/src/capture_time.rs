//! When a photo was taken, from everything known about the file (ADR 0011).
#![forbid(unsafe_code)]

use std::collections::HashMap;

use albumen_db::{DbError, LibraryDb};
use albumen_metadata::time::{
    DualTimeInputs, civil_to_wall_ms, civil_with_offset_to_dual, parse_filename_dual_time,
    resolve_dual_time,
};
use albumen_model::{ContentHash, DualTime, TimeSource};

type Civil = (i16, u8, u8, u8, u8, u8);

/// Field that the batch time dialog writes.
pub(crate) const DUAL_TIME_OVERRIDE: &str = "time.dual_time";
const DATE_TIME_ORIGINAL: &str = "exif.date_time_original";

/// Resolves the capture time from embedded fields, the file name and the file's own time.
pub(crate) fn capture_time<'a>(
    field: impl Fn(&str) -> Option<&'a str>,
    file_name: Option<&str>,
    mtime_ms: i64,
) -> DualTime {
    let civil = |tag: &str| {
        parse_exif_civil_datetime(field(tag)?).filter(
            |&(year, month, day, hour, minute, second)| {
                civil_to_wall_ms(year, month, day, hour, minute, second).is_some()
            },
        )
    };
    let (exif_datetime, exif_offset) = match civil(DATE_TIME_ORIGINAL) {
        Some(original) => (Some(original), field("exif.offset_time_original")),
        // Scanners and some editors record only when the file was digitized.
        None => (
            civil("exif.create_date"),
            field("exif.offset_time_digitized"),
        ),
    };
    let known_wall_ms = exif_datetime
        .and_then(wall_ms)
        .or_else(|| parse_filename_dual_time(file_name?, 0).map(|time| time.local_wall_ms));
    resolve_dual_time(&DualTimeInputs {
        exif_datetime,
        exif_offset_min: exif_offset.and_then(parse_exif_offset_minutes),
        gps_utc_ms: gps_utc_ms(field("gps.date_stamp"), field("gps.time_stamp")),
        file_name,
        file_mtime_ms: mtime_ms,
        default_tz_offset_min: known_wall_ms
            .map_or_else(|| local_offset_minutes(mtime_ms), local_offset_at_wall_time),
        ..DualTimeInputs::default()
    })
}

/// The time of a file about which nothing else is known.
pub(crate) fn file_time(mtime_ms: i64) -> DualTime {
    resolve_dual_time(&DualTimeInputs {
        file_mtime_ms: mtime_ms,
        default_tz_offset_min: local_offset_minutes(mtime_ms),
        ..DualTimeInputs::default()
    })
}

/// The time of a video whose container states when it was recorded.
pub(crate) fn container_time(created_utc_ms: i64, mtime_ms: i64) -> DualTime {
    resolve_dual_time(&DualTimeInputs {
        container_utc_ms: Some(created_utc_ms),
        file_mtime_ms: mtime_ms,
        default_tz_offset_min: local_offset_minutes(created_utc_ms),
        ..DualTimeInputs::default()
    })
}

/// Capture times that the user corrected without changing the file.
pub(crate) fn overridden_times(
    library: &LibraryDb,
) -> Result<HashMap<ContentHash, DualTime>, DbError> {
    let mut times = HashMap::new();
    for (hash, value) in library.list_field_overrides(DATE_TIME_ORIGINAL)? {
        let text = crate::metadata_api::decode_override_value(&value);
        let time = parse_exif_civil_datetime(&text).and_then(wall_time_here);
        times.extend(time.map(|time| (hash, time)));
    }
    for (hash, value) in library.list_field_overrides(DUAL_TIME_OVERRIDE)? {
        times.extend(decode_dual_time(&value).map(|time| (hash, time)));
    }
    Ok(times)
}

pub(crate) fn encode_dual_time(time: DualTime) -> String {
    serde_json::json!({
        "local_wall_ms": time.local_wall_ms,
        "utc_sort_ms": time.utc_sort_ms,
        "tz_offset_min": time.tz_offset_min,
        "source": "UserOverride",
    })
    .to_string()
}

fn decode_dual_time(json: &str) -> Option<DualTime> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(DualTime {
        local_wall_ms: value.get("local_wall_ms")?.as_i64()?,
        utc_sort_ms: value.get("utc_sort_ms")?.as_i64()?,
        tz_offset_min: value
            .get("tz_offset_min")
            .and_then(serde_json::Value::as_i64)
            .and_then(|minutes| i16::try_from(minutes).ok()),
        source: TimeSource::UserOverride,
    })
}

fn wall_time_here(civil: Civil) -> Option<DualTime> {
    let offset = local_offset_at_wall_time(wall_ms(civil)?);
    let mut time = civil_with_offset_to_dual(civil, offset, TimeSource::UserOverride)?;
    time.tz_offset_min = None;
    Some(time)
}

fn wall_ms((year, month, day, hour, minute, second): Civil) -> Option<i64> {
    civil_to_wall_ms(year, month, day, hour, minute, second)
}

/// Hour and minute on the user's clock.
pub fn local_time_of_day() -> (u8, u8) {
    let minutes = local_now_ms().rem_euclid(86_400_000) / 60_000;
    ((minutes / 60) as u8, (minutes % 60) as u8)
}

/// Year, month and day on the user's calendar.
pub fn local_today() -> (i16, u8, u8) {
    albumen_metadata::time::wall_ms_to_ymd(local_now_ms()).unwrap_or((1970, 1, 1))
}

fn local_now_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| i64::try_from(time.as_millis()).unwrap_or(0));
    now + i64::from(local_offset_minutes(now)) * 60_000
}

/// Minutes east of UTC on this computer at `utc_ms`.
fn local_offset_minutes(utc_ms: i64) -> i16 {
    #[cfg(target_os = "linux")]
    let offset = albumen_platform_linux::clock::local_offset_minutes(utc_ms);
    #[cfg(windows)]
    let offset = albumen_platform_win::clock::local_offset_minutes(utc_ms);
    #[cfg(not(any(target_os = "linux", windows)))]
    let offset = {
        let _ = utc_ms;
        None
    };
    offset.unwrap_or(0)
}

fn local_offset_at_wall_time(wall_ms: i64) -> i16 {
    let guess = local_offset_minutes(wall_ms);
    local_offset_minutes(wall_ms - i64::from(guess) * 60_000)
}

/// GPS receivers record UTC, which reveals the time zone of a camera without one.
fn gps_utc_ms(date: Option<&str>, time: Option<&str>) -> Option<i64> {
    let stamp = format!("{} {}", date?.trim(), time?.trim().get(..8)?);
    wall_ms(parse_exif_civil_datetime(&stamp)?)
}

pub(crate) fn parse_exif_civil_datetime(raw: &str) -> Option<Civil> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let sep_date = bytes[4] == b':' || bytes[4] == b'-';
    let sep_date2 = bytes[7] == b':' || bytes[7] == b'-';
    let sep_mid = bytes[10] == b' ' || bytes[10] == b'T';
    if !(sep_date && sep_date2 && sep_mid && bytes[13] == b':' && bytes[16] == b':') {
        return None;
    }
    let y = trimmed.get(0..4)?.parse::<i16>().ok()?;
    let mo = trimmed.get(5..7)?.parse::<u8>().ok()?;
    let d = trimmed.get(8..10)?.parse::<u8>().ok()?;
    let h = trimmed.get(11..13)?.parse::<u8>().ok()?;
    let mi = trimmed.get(14..16)?.parse::<u8>().ok()?;
    let s = trimmed.get(17..19)?.parse::<u8>().ok()?;
    Some((y, mo, d, h, mi, s))
}

pub(crate) fn parse_exif_offset_minutes(raw: &str) -> Option<i16> {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("Z") {
        return Some(0);
    }
    let (sign, rest) = if let Some(r) = t.strip_prefix('+') {
        (1i32, r)
    } else {
        let r = t.strip_prefix('-')?;
        (-1i32, r)
    };
    let (h_s, m_s) = rest.split_once(':')?;
    let h = h_s.parse::<i32>().ok()?;
    let m = m_s.parse::<i32>().ok()?;
    if !(0..=14).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    let total = sign.checked_mul(h.checked_mul(60)?.checked_add(m)?)?;
    if !(-840..=840).contains(&total) {
        return None;
    }
    i16::try_from(total).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(fields: &[(&str, &'static str)], name: &str) -> DualTime {
        capture_time(
            |id| fields.iter().find(|(key, _)| *key == id).map(|(_, v)| *v),
            Some(name),
            0,
        )
    }

    #[test]
    fn embedded_time_wins_and_gps_reveals_the_time_zone() {
        let taken = ("exif.date_time_original", "2024:05:02 07:30:00");
        let wall = civil_to_wall_ms(2024, 5, 2, 7, 30, 0).expect("valid");

        let gps = [
            taken,
            ("gps.date_stamp", "2024:05:01"),
            ("gps.time_stamp", "23:30:04"),
        ];
        let time = resolve(&gps, "IMG_20200101_000000.jpg");
        assert_eq!(time.local_wall_ms, wall);
        assert_eq!(time.tz_offset_min, Some(480));
        assert_eq!(time.source, TimeSource::ExifWithGpsOffset);

        let offset = [taken, ("exif.offset_time_original", "-04:00")];
        let time = resolve(&offset, "a.jpg");
        assert_eq!(time.utc_sort_ms, wall + 4 * 3_600_000);
    }

    #[test]
    fn unset_camera_clock_falls_back_to_the_next_source() {
        let unset = ("exif.date_time_original", "0000:00:00 00:00:00");
        let digitized = [unset, ("exif.create_date", "2019:08:07 06:05:04")];
        assert_eq!(
            resolve(&digitized, "a.jpg").local_wall_ms,
            civil_to_wall_ms(2019, 8, 7, 6, 5, 4).expect("valid")
        );
        let time = resolve(&[unset], "IMG_20210203_040506.jpg");
        assert_eq!(time.source, TimeSource::FileName);
        assert_eq!(resolve(&[], "a.jpg").source, TimeSource::FileMtime);
    }

    #[test]
    fn override_survives_encoding() {
        let time = DualTime {
            local_wall_ms: 5,
            utc_sort_ms: -3,
            tz_offset_min: Some(540),
            source: TimeSource::UserOverride,
        };
        assert_eq!(decode_dual_time(&encode_dual_time(time)), Some(time));
    }
}
