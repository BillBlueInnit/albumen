//! The user's time zone, for photos whose time has none.
#![forbid(unsafe_code)]

/// Minutes east of UTC on this computer at `utc_ms`, including daylight saving time.
pub fn local_offset_minutes(utc_ms: i64) -> Option<i16> {
    let instant = jiff::Timestamp::from_millisecond(utc_ms).ok()?;
    let seconds = jiff::tz::TimeZone::system().to_offset(instant).seconds();
    i16::try_from(seconds.div_euclid(60)).ok()
}
