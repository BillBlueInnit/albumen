//! The user's time zone, for photos whose time has none.

/// Minutes east of UTC on this computer at `utc_ms`, including daylight saving time.
#[cfg(windows)]
pub fn local_offset_minutes(utc_ms: i64) -> Option<i16> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
    };

    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    const TICKS_PER_MS: i64 = 10_000;
    const TICKS_PER_MINUTE: i64 = 60_000 * TICKS_PER_MS;

    let ticks = utc_ms
        .checked_mul(TICKS_PER_MS)?
        .checked_add(UNIX_EPOCH_TICKS)?;
    let raw = u64::try_from(ticks).ok()?;
    let utc_file = FILETIME {
        dwLowDateTime: raw as u32,
        dwHighDateTime: (raw >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let mut local_file = FILETIME::default();
    // SAFETY: every pointer refers to a live local of the documented type, and passing no
    // time zone selects the current one.
    unsafe {
        FileTimeToSystemTime(&utc_file, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).ok()?;
        SystemTimeToFileTime(&local, &mut local_file).ok()?;
    }
    let local_ticks =
        (i64::from(local_file.dwHighDateTime) << 32) | i64::from(local_file.dwLowDateTime);
    // `SYSTEMTIME` stops at milliseconds, so round to the nearest minute.
    let minutes = (local_ticks - ticks + TICKS_PER_MINUTE / 2).div_euclid(TICKS_PER_MINUTE);
    i16::try_from(minutes).ok()
}

/// Always `None`: only Windows answers here.
#[cfg(not(windows))]
pub fn local_offset_minutes(_utc_ms: i64) -> Option<i16> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn offset_is_a_real_time_zone() {
        for utc_ms in [0, 1_700_000_000_123, 1_720_000_000_999] {
            let offset = super::local_offset_minutes(utc_ms).expect("offset");
            assert!((-14 * 60..=14 * 60).contains(&offset));
            assert_eq!(offset % 15, 0);
        }
    }
}
