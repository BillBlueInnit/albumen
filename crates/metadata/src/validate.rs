//! Strict, panic-free metadata value parsers and lossless-container helpers.
//!
//! All numeric conversions avoid floating-point rounding drift where exact
//! EXIF rationals matter (for example `0.008` -> `Rational { num: 1, den: 125 }`).

use std::path::Path;

use albumen_model::Orientation;

use crate::tags::{Editability, TagDef, ValueKind};
use crate::{MetadataError, MetadataErrorCode};

/// Conservative maximum byte length for safe plain-text `UserComment` edits.
pub const MAX_SAFE_USER_COMMENT_BYTES: usize = 4096;

/// Conservative maximum byte length for ordinary editable text tags.
pub const MAX_SAFE_TEXT_BYTES: usize = 16_384;

/// Unsigned EXIF rational (`numerator / denominator`, `den != 0`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rational {
    pub num: u32,
    pub den: u32,
}

impl Rational {
    /// Creates a rational value, returning an error if `den == 0`.
    pub fn new(num: u32, den: u32) -> Result<Self, MetadataError> {
        if den == 0 {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "rational denominator cannot be zero",
            ));
        }
        Ok(Self { num, den })
    }

    /// Returns the lowest-terms representation of `self`.
    pub const fn reduced(self) -> Self {
        if self.num == 0 {
            return Self { num: 0, den: 1 };
        }
        let g = gcd_u32(self.num, self.den);
        Self {
            num: self.num / g,
            den: self.den / g,
        }
    }

    /// Converts `self` to `f64` for range checks and display.
    pub fn as_f64(self) -> f64 {
        f64::from(self.num) / f64::from(self.den)
    }

    /// Formats an exposure time cleanly (for example `1/125`, `0.5`, or `2`).
    pub fn format_exposure(self) -> String {
        let r = self.reduced();
        if r.den == 1 {
            r.num.to_string()
        } else if r.num < r.den {
            format!("{}/{}", r.num, r.den)
        } else {
            format_f64_trimmed(r.as_f64(), 4)
        }
    }
}

/// Signed EXIF rational (`numerator / denominator`, `den != 0`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SignedRational {
    pub num: i32,
    pub den: u32,
}

impl SignedRational {
    /// Creates a signed rational value, returning an error if `den == 0`.
    pub fn new(num: i32, den: u32) -> Result<Self, MetadataError> {
        if den == 0 {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "signed rational denominator cannot be zero",
            ));
        }
        Ok(Self { num, den })
    }

    /// Returns the lowest-terms representation of `self`.
    pub const fn reduced(self) -> Self {
        if self.num == 0 {
            return Self { num: 0, den: 1 };
        }
        let abs_num = self.num.unsigned_abs();
        let g = gcd_u32(abs_num, self.den);
        let r_den = self.den / g;
        let r_abs = abs_num / g;
        if self.num < 0 {
            if r_abs > (i32::MAX as u32) + 1 {
                return self;
            }
            let r_num = if r_abs == (i32::MAX as u32) + 1 {
                i32::MIN
            } else {
                -(r_abs as i32)
            };
            Self {
                num: r_num,
                den: r_den,
            }
        } else {
            Self {
                num: r_abs as i32,
                den: r_den,
            }
        }
    }

    /// Converts `self` to `f64`.
    pub fn as_f64(self) -> f64 {
        f64::from(self.num) / f64::from(self.den)
    }
}

/// Parsed EXIF wall-clock timestamp (`yyyy:MM:dd HH:mm:ss`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExifDateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl ExifDateTime {
    /// Formats as canonical EXIF `yyyy:MM:dd HH:mm:ss`.
    pub fn format_exif(self) -> String {
        format!(
            "{:04}:{:02}:{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Parsed EXIF timezone offset (`±HH:MM`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TzOffset {
    pub total_minutes: i16,
}

impl TzOffset {
    /// Formats as canonical EXIF `±HH:MM`.
    pub fn format_exif(self) -> String {
        let sign = if self.total_minutes < 0 { '-' } else { '+' };
        let abs = self.total_minutes.unsigned_abs();
        let hours = abs / 60;
        let minutes = abs % 60;
        format!("{sign}{hours:02}:{minutes:02}")
    }
}

/// GPS coordinate axis used for hemisphere and range validation.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpsAxis {
    Latitude = 0,
    Longitude = 1,
}

/// Validated decimal-degree GPS coordinate.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpsCoord {
    pub decimal_degrees: f64,
}

/// EXIF Degrees/Minutes/Seconds representation of a GPS coordinate.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpsDms {
    pub degrees: u32,
    pub minutes: u32,
    pub seconds: Rational,
    pub is_negative: bool,
}

impl GpsCoord {
    /// Converts decimal degrees to EXIF DMS with exact carry propagation so
    /// rounded seconds never equal `60`.
    pub fn to_dms(self) -> GpsDms {
        const SEC_SCALE: u64 = 10_000;
        let is_negative = self.decimal_degrees.is_sign_negative() && self.decimal_degrees != 0.0;
        let abs_deg = self.decimal_degrees.abs();
        let mut degrees = abs_deg.floor() as u64;
        let rem_min = (abs_deg - degrees as f64) * 60.0;
        let mut minutes = rem_min.floor() as u64;
        let rem_sec = (rem_min - minutes as f64) * 60.0;
        let mut sec_scaled = (rem_sec * SEC_SCALE as f64).round() as u64;

        if sec_scaled >= 60 * SEC_SCALE {
            sec_scaled -= 60 * SEC_SCALE;
            minutes += 1;
        }
        if minutes >= 60 {
            minutes -= 60;
            degrees += 1;
        }

        let seconds = Rational {
            num: sec_scaled as u32,
            den: SEC_SCALE as u32,
        }
        .reduced();

        GpsDms {
            degrees: degrees as u32,
            minutes: minutes as u32,
            seconds,
            is_negative,
        }
    }
}

/// Parses strict EXIF timestamp `yyyy:MM:dd HH:mm:ss` with calendar validation.
pub fn parse_exif_datetime(input: &str) -> Result<ExifDateTime, MetadataError> {
    let s = input.trim();
    let b = s.as_bytes();
    if b.len() != 19
        || b[4] != b':'
        || b[7] != b':'
        || b[10] != b' '
        || b[13] != b':'
        || b[16] != b':'
    {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "expected EXIF datetime format yyyy:MM:dd HH:mm:ss",
        ));
    }

    let year = parse_ascii_digits_u16(&b[0..4])?;
    let month = parse_ascii_digits_u8(&b[5..7])?;
    let day = parse_ascii_digits_u8(&b[8..10])?;
    let hour = parse_ascii_digits_u8(&b[11..13])?;
    let minute = parse_ascii_digits_u8(&b[14..16])?;
    let second = parse_ascii_digits_u8(&b[17..19])?;

    if year == 0 || year > 9999 {
        return Err(out_of_range("year must be in 0001..=9999"));
    }
    if !(1..=12).contains(&month) {
        return Err(out_of_range("month must be in 01..=12"));
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return Err(out_of_range("day is out of range for month/year"));
    }
    if hour > 23 {
        return Err(out_of_range("hour must be in 00..=23"));
    }
    if minute > 59 {
        return Err(out_of_range("minute must be in 00..=59"));
    }
    if second > 59 {
        return Err(out_of_range("second must be in 00..=59"));
    }

    Ok(ExifDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    })
}

/// Parses strict EXIF timezone offset `±HH:MM` (within `-14:00..=+14:00`).
pub fn parse_tz_offset(input: &str) -> Result<TzOffset, MetadataError> {
    let s = input.trim();
    let b = s.as_bytes();
    if b.len() != 6 || b[3] != b':' || (b[0] != b'+' && b[0] != b'-') {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "expected timezone offset format ±HH:MM",
        ));
    }

    let hours = parse_ascii_digits_u8(&b[1..3])?;
    let minutes = parse_ascii_digits_u8(&b[4..6])?;
    if hours > 14 || minutes > 59 {
        return Err(out_of_range("timezone offset hour/minute out of range"));
    }
    let mag = i16::from(hours) * 60 + i16::from(minutes);
    if mag > 14 * 60 {
        return Err(out_of_range("timezone offset must be in -14:00..=+14:00"));
    }

    let total_minutes = if b[0] == b'-' && mag != 0 { -mag } else { mag };
    Ok(TzOffset { total_minutes })
}

/// Parses an exposure time from either a fraction (`1/125`) or decimal (`0.008`)
/// into an exact reduced [`Rational`]. Trailing `s`/`S` is permitted.
pub fn parse_exposure_time(input: &str) -> Result<Rational, MetadataError> {
    let trimmed = strip_ascii_suffix_ci(input.trim(), "s").trim();
    let rational = parse_unsigned_rational(trimmed)?;
    if rational.num == 0 {
        return Err(out_of_range("exposure time must be positive"));
    }
    if rational.as_f64() > 86_400.0 {
        return Err(out_of_range("exposure time exceeds 86400 seconds"));
    }
    Ok(rational)
}

/// Parses an aperture f-number (`2.8`, `f/1.8`, `14/5`) into an exact reduced [`Rational`].
pub fn parse_f_number(input: &str) -> Result<Rational, MetadataError> {
    let s = input.trim();
    let s = s
        .strip_prefix("f/")
        .or_else(|| s.strip_prefix("F/"))
        .or_else(|| s.strip_prefix('f'))
        .or_else(|| s.strip_prefix('F'))
        .unwrap_or(s)
        .trim();
    let rational = parse_unsigned_rational(s)?;
    let value = rational.as_f64();
    if !(0.5..=256.0).contains(&value) {
        return Err(out_of_range("f-number must be in 0.5..=256"));
    }
    Ok(rational)
}

/// Parses a focal length in millimeters (`50`, `35mm`, `24.5 mm`, `35/2`).
pub fn parse_focal_length(input: &str) -> Result<Rational, MetadataError> {
    let trimmed = strip_ascii_suffix_ci(input.trim(), "mm").trim();
    let rational = parse_unsigned_rational(trimmed)?;
    let value = rational.as_f64();
    if !(0.1..=10_000.0).contains(&value) {
        return Err(out_of_range("focal length must be in 0.1..=10000 mm"));
    }
    Ok(rational)
}

/// Parses an exposure compensation EV offset (`-1/3`, `+0.7 EV`, `0`).
pub fn parse_exposure_compensation(input: &str) -> Result<SignedRational, MetadataError> {
    let trimmed = strip_ascii_suffix_ci(input.trim(), "ev").trim();
    let rational = parse_signed_rational(trimmed)?;
    let value = rational.as_f64();
    if !(-10.0..=10.0).contains(&value) {
        return Err(out_of_range(
            "exposure compensation must be in -10..=+10 EV",
        ));
    }
    Ok(rational)
}

/// Parses a standard EXIF `ISOSpeedRatings` value (`1..=65535`).
pub fn parse_iso(input: &str) -> Result<u32, MetadataError> {
    let iso = parse_iso_raw(input)?;
    if !(1..=65_535).contains(&iso) {
        return Err(out_of_range("standard EXIF ISO must be in 1..=65535"));
    }
    Ok(iso)
}

/// Parses an extended ISO / REI value (`1..=10_000_000`).
pub fn parse_iso_extended(input: &str) -> Result<u32, MetadataError> {
    let iso = parse_iso_raw(input)?;
    if !(1..=10_000_000).contains(&iso) {
        return Err(out_of_range("extended ISO must be in 1..=10000000"));
    }
    Ok(iso)
}

fn parse_iso_raw(input: &str) -> Result<u32, MetadataError> {
    let s = input.trim();
    let s = if s.len() >= 3 && s[..3].eq_ignore_ascii_case("iso") {
        s[3..].trim()
    } else {
        s
    };
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "ISO must be a positive integer",
        ));
    }
    s.parse::<u32>()
        .map_err(|_| out_of_range("ISO integer overflow"))
}

/// Parses a star rating in `0..=5`.
pub fn parse_rating(input: &str) -> Result<i32, MetadataError> {
    let s = input.trim();
    let value = s.parse::<i32>().map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "rating must be an integer in 0..=5",
        )
    })?;
    if !(0..=5).contains(&value) {
        return Err(out_of_range("rating must be in 0..=5"));
    }
    Ok(value)
}

/// Parses an EXIF orientation tag value in `1..=8`.
pub fn parse_orientation(input: &str) -> Result<u8, MetadataError> {
    let s = input.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "orientation must be an integer in 1..=8",
        ));
    }
    let value = s
        .parse::<u8>()
        .map_err(|_| out_of_range("orientation must be in 1..=8"))?;
    if !(1..=8).contains(&value) {
        return Err(out_of_range("orientation must be in 1..=8"));
    }
    Ok(value)
}

/// Parses an EXIF orientation tag value directly into [`Orientation`].
pub fn parse_orientation_model(input: &str) -> Result<Orientation, MetadataError> {
    Ok(Orientation::from_exif(parse_orientation(input)?))
}

/// Parses a GPS latitude or longitude from decimal degrees or DMS notation.
///
/// Rejects conflicting signs and hemisphere letters (for example `-31.2 N`),
/// invalid cardinal letters for the axis, minutes/seconds >= 60, and values
/// outside `[-90, 90]` (latitude) or `[-180, 180]` (longitude).
pub fn parse_gps_coord(input: &str, axis: GpsAxis) -> Result<GpsCoord, MetadataError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "GPS coordinate cannot be empty",
        ));
    }

    let (body, hemi_sign) = extract_hemisphere(raw, axis)?;
    let body = body.trim();

    let (explicit_sign, unsigned_body) = if let Some(rest) = body.strip_prefix('-') {
        (Some(-1.0), rest.trim())
    } else if let Some(rest) = body.strip_prefix('+') {
        (Some(1.0), rest.trim())
    } else {
        (None, body)
    };

    if let (Some(sign), Some(hemi)) = (explicit_sign, hemi_sign)
        && sign != hemi
    {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "conflicting sign and hemisphere indicator",
        ));
    }

    let parts = split_dms_parts(unsigned_body);
    let magnitude = match parts.as_slice() {
        [deg] => parse_finite_nonneg_f64(deg)?,
        [deg, min] => {
            let d = parse_finite_nonneg_f64(deg)?;
            let m = parse_finite_nonneg_f64(min)?;
            if m >= 60.0 {
                return Err(out_of_range("GPS minutes must be < 60"));
            }
            d + m / 60.0
        }
        [deg, min, sec] => {
            let d = parse_finite_nonneg_f64(deg)?;
            let m = parse_finite_nonneg_f64(min)?;
            let s = parse_finite_nonneg_f64(sec)?;
            if m >= 60.0 {
                return Err(out_of_range("GPS minutes must be < 60"));
            }
            if s >= 60.0 {
                return Err(out_of_range("GPS seconds must be < 60"));
            }
            d + m / 60.0 + s / 3600.0
        }
        _ => {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "invalid GPS coordinate syntax",
            ));
        }
    };

    let sign = hemi_sign.or(explicit_sign).unwrap_or(1.0);
    let value = if magnitude == 0.0 {
        0.0
    } else {
        magnitude * sign
    };

    let limit = match axis {
        GpsAxis::Latitude => 90.0,
        GpsAxis::Longitude => 180.0,
    };
    if !value.is_finite() || value < -limit || value > limit {
        return Err(out_of_range("GPS coordinate exceeds valid axis bounds"));
    }

    Ok(GpsCoord {
        decimal_degrees: value,
    })
}

/// Parses GPS altitude in meters (bounded to `-500..=100_000` meters).
pub fn parse_gps_altitude(input: &str) -> Result<f64, MetadataError> {
    let s = strip_ascii_suffix_ci(input.trim(), "m").trim();
    let meters = s.parse::<f64>().map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "altitude must be a finite number in meters",
        )
    })?;
    if !meters.is_finite() || !(-500.0..=100_000.0).contains(&meters) {
        return Err(out_of_range("altitude must be in -500..=100000 meters"));
    }
    Ok(meters)
}

/// Returns `true` if a `UserComment` string is short, printable plain text and
/// does not look like a structured JSON payload (matching the read-only guard).
pub fn is_safe_editable_user_comment(value: &str) -> bool {
    if value.len() > MAX_SAFE_USER_COMMENT_BYTES {
        return false;
    }
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return false;
    }
    let trimmed = value.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let looks_like_json = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    !looks_like_json
}

/// Validates `raw` against `tag`'s editability, format, and domain rules.
pub fn validate_tag_value(tag: &TagDef, raw: &str) -> Result<(), MetadataError> {
    if tag.editability != Editability::ReadWrite {
        return Err(MetadataError::new(
            MetadataErrorCode::ReadOnlyTag,
            format!("tag `{}` is read-only", tag.id),
        ));
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    match tag.id {
        "exif.exposure_time" => {
            parse_exposure_time(trimmed)?;
            return Ok(());
        }
        "exif.f_number" | "exif.max_aperture_value" => {
            parse_f_number(trimmed)?;
            return Ok(());
        }
        "exif.focal_length" => {
            parse_focal_length(trimmed)?;
            return Ok(());
        }
        "exif.exposure_compensation" => {
            parse_exposure_compensation(trimmed)?;
            return Ok(());
        }
        "exif.iso" => {
            parse_iso(trimmed)?;
            return Ok(());
        }
        "exif.recommended_exposure_index" => {
            parse_iso_extended(trimmed)?;
            return Ok(());
        }
        "xmp.xmp.rating" => {
            parse_rating(trimmed)?;
            return Ok(());
        }
        "ifd0.orientation" => {
            parse_orientation(trimmed)?;
            return Ok(());
        }
        "gps.latitude" => {
            parse_gps_coord(trimmed, GpsAxis::Latitude)?;
            return Ok(());
        }
        "gps.longitude" => {
            parse_gps_coord(trimmed, GpsAxis::Longitude)?;
            return Ok(());
        }
        "gps.altitude" => {
            parse_gps_altitude(trimmed)?;
            return Ok(());
        }
        "exif.user_comment" => {
            if !is_safe_editable_user_comment(raw) {
                return Err(MetadataError::new(
                    MetadataErrorCode::UnsafePayload,
                    "UserComment exceeds safe plain-text limits or contains structured JSON",
                ));
            }
            return Ok(());
        }
        _ => {}
    }

    match tag.value_kind {
        ValueKind::DateTime => {
            parse_exif_datetime(trimmed)?;
        }
        ValueKind::Offset => {
            parse_tz_offset(trimmed)?;
        }
        ValueKind::Rational => {
            parse_unsigned_rational(trimmed)?;
        }
        ValueKind::U16 => {
            trimmed.parse::<u16>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected unsigned 16-bit integer",
                )
            })?;
        }
        ValueKind::U32 => {
            trimmed.parse::<u32>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected unsigned 32-bit integer",
                )
            })?;
        }
        ValueKind::I32 => {
            trimmed.parse::<i32>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected signed 32-bit integer",
                )
            })?;
        }
        ValueKind::F64 => {
            let v = trimmed.parse::<f64>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected finite floating-point number",
                )
            })?;
            if !v.is_finite() {
                return Err(out_of_range("value must be finite"));
            }
        }
        ValueKind::Enum => {
            let value = trimmed.parse::<i32>().map_err(|_| {
                MetadataError::new(
                    MetadataErrorCode::InvalidValue,
                    "expected numeric enum code",
                )
            })?;
            if !tag.enum_options.is_empty() && !tag.enum_options.iter().any(|o| o.value == value) {
                return Err(out_of_range("enum value is not allowed for this tag"));
            }
        }
        ValueKind::Text | ValueKind::StringList => {
            if raw.len() > MAX_SAFE_TEXT_BYTES || raw.contains('\0') {
                return Err(MetadataError::new(
                    MetadataErrorCode::UnsafePayload,
                    "text value is too large or contains NUL bytes",
                ));
            }
        }
        ValueKind::GpsCoord => {
            parse_gps_coord(trimmed, GpsAxis::Latitude)?;
        }
    }

    Ok(())
}

/// Builds the ADR 0009 same-directory staging filename `.<name>.albumen-tmp-<hex>`.
pub fn temp_file_name_for(original_name: &str, nonce: u64) -> Result<String, MetadataError> {
    if original_name.is_empty()
        || original_name == "."
        || original_name == ".."
        || original_name.contains('/')
        || original_name.contains('\\')
        || original_name.contains('\0')
    {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidFileName,
            "original file name must be a single non-empty path component",
        ));
    }
    Ok(format!(".{original_name}.albumen-tmp-{nonce:016x}"))
}

/// Verifies `target` and `staged` reside in the same parent directory and are
/// distinct paths (preventing cross-volume atomic-replace failures).
pub fn validate_same_directory(target: &Path, staged: &Path) -> Result<(), MetadataError> {
    fn normalize_parent(p: &Path) -> &Path {
        match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        }
    }
    let target_name = target.file_name();
    let staged_name = staged.file_name();
    if target_name.is_some()
        && staged_name.is_some()
        && normalize_parent(target) == normalize_parent(staged)
        && target_name != staged_name
    {
        Ok(())
    } else {
        Err(MetadataError::new(
            MetadataErrorCode::InvalidStagingPath,
            "staging file must be a distinct sibling in the target directory",
        ))
    }
}

/// Verifies compressed pixel-stream digests are identical before atomic swap (ADR 0009 Step 3).
pub fn verify_pixel_digest(
    before_digest: [u8; 32],
    after_digest: [u8; 32],
) -> Result<(), MetadataError> {
    if before_digest == after_digest {
        Ok(())
    } else {
        Err(MetadataError::new(
            MetadataErrorCode::PixelVerificationFailed,
            "read-back pixel bitstream digest did not match original file",
        ))
    }
}

/// Returns `true` if `bytes` starts with the JPEG SOI marker (`FF D8`).
pub fn is_jpeg_container(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8
}

/// Returns `true` if `bytes` starts with the 8-byte PNG signature.
pub fn is_png_container(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// Returns `true` if `bytes` starts with a RIFF/WEBP container header.
pub fn is_webp_container(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

/// Returns `true` if `bytes` starts with an ISOBMFF `ftyp` box matching HEIF/AVIF brands.
pub fn is_heif_or_avif_container(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    matches!(
        &bytes[8..12],
        b"heic"
            | b"heix"
            | b"hevc"
            | b"hevx"
            | b"heim"
            | b"heis"
            | b"mif1"
            | b"msf1"
            | b"avif"
            | b"avis"
    )
}

fn out_of_range(message: &'static str) -> MetadataError {
    MetadataError::new(MetadataErrorCode::OutOfRange, message)
}

fn parse_unsigned_rational(input: &str) -> Result<Rational, MetadataError> {
    let s = input.trim();
    if s.is_empty() || s.starts_with('-') {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "expected non-negative fraction or decimal number",
        ));
    }
    let s = s.strip_prefix('+').unwrap_or(s).trim();

    if let Some((num_str, den_str)) = s.split_once('/') {
        if den_str.contains('/') {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "invalid fraction syntax",
            ));
        }
        let num_str = num_str.trim();
        let den_str = den_str.trim();
        if num_str.is_empty()
            || den_str.is_empty()
            || !num_str.bytes().all(|b| b.is_ascii_digit())
            || !den_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "fraction numerator and denominator must be unsigned integers",
            ));
        }
        let num = num_str.parse::<u32>().map_err(|_| {
            MetadataError::new(MetadataErrorCode::NumericOverflow, "numerator overflow")
        })?;
        let den = den_str.parse::<u32>().map_err(|_| {
            MetadataError::new(MetadataErrorCode::NumericOverflow, "denominator overflow")
        })?;
        return Ok(Rational::new(num, den)?.reduced());
    }

    decimal_to_rational_u32(s)
}

fn parse_signed_rational(input: &str) -> Result<SignedRational, MetadataError> {
    let s = input.trim();
    let (negative, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r.trim())
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r.trim())
    } else {
        (false, s)
    };
    let mag = parse_unsigned_rational(rest)?;
    if mag.num == 0 {
        return Ok(SignedRational { num: 0, den: 1 });
    }
    let num = if negative {
        let neg = i64::from(mag.num).checked_neg().ok_or_else(|| {
            MetadataError::new(
                MetadataErrorCode::NumericOverflow,
                "signed numerator overflow",
            )
        })?;
        i32::try_from(neg).map_err(|_| {
            MetadataError::new(
                MetadataErrorCode::NumericOverflow,
                "signed numerator overflow",
            )
        })?
    } else {
        i32::try_from(mag.num).map_err(|_| {
            MetadataError::new(
                MetadataErrorCode::NumericOverflow,
                "signed numerator overflow",
            )
        })?
    };
    Ok(SignedRational { num, den: mag.den }.reduced())
}

fn decimal_to_rational_u32(s: &str) -> Result<Rational, MetadataError> {
    if s.is_empty() {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "expected decimal number",
        ));
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) if !f.contains('.') => (i, f),
        Some(_) => {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "multiple decimal points",
            ));
        }
        None => (s, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "expected digits in decimal number",
        ));
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "decimal number contains non-digit characters",
        ));
    }

    let trimmed_frac = frac_part.trim_end_matches('0');
    let mut num: u128 = 0;
    for b in int_part.bytes().chain(trimmed_frac.bytes()) {
        num = num
            .checked_mul(10)
            .and_then(|v| v.checked_add(u128::from(b - b'0')))
            .ok_or_else(|| {
                MetadataError::new(MetadataErrorCode::NumericOverflow, "decimal value overflow")
            })?;
    }
    let mut den: u128 = 1;
    for _ in 0..trimmed_frac.len() {
        den = den.checked_mul(10).ok_or_else(|| {
            MetadataError::new(
                MetadataErrorCode::NumericOverflow,
                "decimal denominator overflow",
            )
        })?;
    }

    let g = gcd_u128(num, den);
    let r_num = num / g;
    let r_den = den / g;
    let num_u32 = u32::try_from(r_num).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::NumericOverflow,
            "rational numerator exceeds u32",
        )
    })?;
    let den_u32 = u32::try_from(r_den).map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::NumericOverflow,
            "rational denominator exceeds u32",
        )
    })?;
    Ok(Rational {
        num: num_u32,
        den: den_u32,
    })
}

fn extract_hemisphere(raw: &str, axis: GpsAxis) -> Result<(&str, Option<f64>), MetadataError> {
    let Some(last) = raw.chars().last() else {
        return Ok((raw, None));
    };
    if !last.is_ascii_alphabetic() {
        return Ok((raw, None));
    }
    let sign = match (axis, last.to_ascii_uppercase()) {
        (GpsAxis::Latitude, 'N') => 1.0,
        (GpsAxis::Latitude, 'S') => -1.0,
        (GpsAxis::Longitude, 'E') => 1.0,
        (GpsAxis::Longitude, 'W') => -1.0,
        _ => {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "hemisphere letter does not match GPS axis",
            ));
        }
    };
    let end = raw.len() - last.len_utf8();
    Ok((&raw[..end], Some(sign)))
}

fn split_dms_parts(input: &str) -> Vec<&str> {
    input
        .split(|c: char| {
            c.is_whitespace() || matches!(c, '°' | 'º' | '\'' | '′' | '"' | '″' | ',' | ';')
        })
        .map(str::trim)
        .filter(|part| !part.is_empty() && !part.eq_ignore_ascii_case("deg"))
        .collect()
}

fn parse_finite_nonneg_f64(part: &str) -> Result<f64, MetadataError> {
    let cleaned = strip_ascii_suffix_ci(part, "deg").trim();
    if cleaned.is_empty() || cleaned.starts_with('-') || cleaned.starts_with('+') {
        return Err(MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "GPS component must be an unsigned finite number",
        ));
    }
    let v = cleaned.parse::<f64>().map_err(|_| {
        MetadataError::new(
            MetadataErrorCode::InvalidValue,
            "invalid numeric GPS component",
        )
    })?;
    if !v.is_finite() || v < 0.0 {
        return Err(out_of_range(
            "GPS component must be finite and non-negative",
        ));
    }
    Ok(v)
}

fn strip_ascii_suffix_ci<'a>(s: &'a str, suffix: &str) -> &'a str {
    if s.len() >= suffix.len() {
        let split = s.len() - suffix.len();
        if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
            return &s[..split];
        }
    }
    s
}

fn parse_ascii_digits_u16(bytes: &[u8]) -> Result<u16, MetadataError> {
    let mut acc: u16 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "expected ASCII digit",
            ));
        }
        acc = acc * 10 + u16::from(b - b'0');
    }
    Ok(acc)
}

fn parse_ascii_digits_u8(bytes: &[u8]) -> Result<u8, MetadataError> {
    let mut acc: u8 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return Err(MetadataError::new(
                MetadataErrorCode::InvalidValue,
                "expected ASCII digit",
            ));
        }
        acc = acc * 10 + (b - b'0');
    }
    Ok(acc)
}

const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

const fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    if a == 0 { 1 } else { a }
}

const fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    if a == 0 { 1 } else { a }
}

fn format_f64_trimmed(value: f64, max_decimals: usize) -> String {
    let raw = format!("{value:.max_decimals$}");
    if raw.contains('.') {
        raw.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::find_tag_by_id;

    #[test]
    fn exposure_time_fraction_and_decimal_round_trip() {
        let from_frac = parse_exposure_time("1/125").unwrap();
        let from_dec = parse_exposure_time("0.008").unwrap();
        assert_eq!(from_frac, Rational { num: 1, den: 125 });
        assert_eq!(from_dec, from_frac);
        assert_eq!(from_dec.format_exposure(), "1/125");

        assert_eq!(
            parse_exposure_time("0.004000s").unwrap(),
            Rational { num: 1, den: 250 }
        );
        assert_eq!(
            parse_exposure_time("2.5").unwrap(),
            Rational { num: 5, den: 2 }
        );
        assert_eq!(
            parse_exposure_time("30").unwrap(),
            Rational { num: 30, den: 1 }
        );
        assert_eq!(parse_exposure_time("1/2").unwrap().format_exposure(), "1/2");

        for bad in ["", "0", "0/10", "1/0", "-1/60", "abc", "1/2/3", "999999"] {
            assert!(parse_exposure_time(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn datetime_and_offset_validation() {
        let dt = parse_exif_datetime("2024:02:29 23:59:59").unwrap();
        assert_eq!(dt.format_exif(), "2024:02:29 23:59:59");
        for bad in [
            "2023:02:29 12:00:00", // non-leap year
            "2024-02-29 12:00:00", // wrong separator
            "2024:13:01 12:00:00",
            "2024:04:31 12:00:00",
            "2024:01:01 24:00:00",
            "2024:01:01 12:60:00",
            "2024:01:01 12:00:60",
            "0000:00:00 00:00:00",
        ] {
            assert!(parse_exif_datetime(bad).is_err(), "should reject {bad:?}");
        }

        assert_eq!(parse_tz_offset("+08:00").unwrap().format_exif(), "+08:00");
        assert_eq!(parse_tz_offset("-05:30").unwrap().format_exif(), "-05:30");
        assert_eq!(parse_tz_offset("-00:00").unwrap().format_exif(), "+00:00");
        assert_eq!(parse_tz_offset("+14:00").unwrap().total_minutes, 840);
        for bad in ["+0800", "Z", "+15:00", "+14:30", "+08:60", "08:00"] {
            assert!(parse_tz_offset(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn f_number_focal_length_ev_iso_rating_orientation() {
        assert_eq!(
            parse_f_number("f/1.8").unwrap(),
            Rational { num: 9, den: 5 }
        );
        assert_eq!(parse_f_number("2.8").unwrap(), Rational { num: 14, den: 5 });
        assert!(parse_f_number("0").is_err());
        assert!(parse_f_number("512").is_err());

        assert_eq!(
            parse_focal_length("50mm").unwrap(),
            Rational { num: 50, den: 1 }
        );
        assert_eq!(
            parse_focal_length("24.5 mm").unwrap(),
            Rational { num: 49, den: 2 }
        );
        assert!(parse_focal_length("0").is_err());

        assert_eq!(
            parse_exposure_compensation("-1/3 EV").unwrap(),
            SignedRational { num: -1, den: 3 }
        );
        assert_eq!(
            parse_exposure_compensation("+0.5").unwrap(),
            SignedRational { num: 1, den: 2 }
        );
        assert_eq!(
            parse_exposure_compensation("0").unwrap(),
            SignedRational { num: 0, den: 1 }
        );
        assert_eq!(
            SignedRational {
                num: i32::MIN,
                den: 1u32 << 31
            }
            .reduced(),
            SignedRational { num: -1, den: 1 }
        );
        assert_eq!(
            SignedRational {
                num: i32::MIN,
                den: 1
            }
            .reduced(),
            SignedRational {
                num: i32::MIN,
                den: 1
            }
        );
        assert!(parse_exposure_compensation("+12").is_err());

        assert_eq!(parse_iso("100").unwrap(), 100);
        assert_eq!(parse_iso("ISO 6400").unwrap(), 6400);
        assert!(parse_iso("0").is_err());
        assert!(parse_iso("102400").is_err());
        assert_eq!(parse_iso_extended("102400").unwrap(), 102_400);
        assert!(parse_iso_extended("20000000").is_err());

        for r in 0..=5 {
            assert_eq!(parse_rating(&r.to_string()).unwrap(), r);
        }
        assert!(parse_rating("-1").is_err());
        assert!(parse_rating("6").is_err());

        for o in 1..=8 {
            assert_eq!(parse_orientation(&o.to_string()).unwrap(), o);
        }
        assert!(parse_orientation("0").is_err());
        assert!(parse_orientation("9").is_err());
    }

    #[test]
    fn gps_decimal_dms_bounds_and_carry() {
        let lat = parse_gps_coord("31° 13' 49.5\" N", GpsAxis::Latitude).unwrap();
        assert!((lat.decimal_degrees - 31.2304166667).abs() < 1e-6);

        let lon = parse_gps_coord("122°25'09.84\"W", GpsAxis::Longitude).unwrap();
        assert!((lon.decimal_degrees - (-122.4194)).abs() < 1e-6);

        let dec_s = parse_gps_coord("-33.8688", GpsAxis::Latitude).unwrap();
        assert!((dec_s.decimal_degrees - (-33.8688)).abs() < 1e-6);

        // Rounding near 60 seconds carries cleanly into minutes/degrees.
        let carry = GpsCoord {
            decimal_degrees: 31.0 + 59.0 / 60.0 + 59.999_99 / 3600.0,
        }
        .to_dms();
        assert_eq!(carry.degrees, 32);
        assert_eq!(carry.minutes, 0);
        assert_eq!(carry.seconds.num, 0);

        for bad in [
            ("90.0001", GpsAxis::Latitude),
            ("-91", GpsAxis::Latitude),
            ("180.1", GpsAxis::Longitude),
            ("-31.2 N", GpsAxis::Latitude),
            ("31.2 E", GpsAxis::Latitude),
            ("31 60 0 N", GpsAxis::Latitude),
            ("31 10 60 N", GpsAxis::Latitude),
            ("NaN", GpsAxis::Latitude),
        ] {
            assert!(
                parse_gps_coord(bad.0, bad.1).is_err(),
                "should reject {bad:?}"
            );
        }

        assert_eq!(parse_gps_altitude("12.5 m").unwrap(), 12.5);
        assert!(parse_gps_altitude("-1000").is_err());
    }

    #[test]
    fn container_and_staging_safety_helpers() {
        assert!(is_jpeg_container(&[0xFF, 0xD8, 0xFF, 0xE1]));
        assert!(is_png_container(b"\x89PNG\r\n\x1a\nxxxx"));
        assert!(is_webp_container(b"RIFF\x00\x00\x00\x00WEBP"));
        assert!(is_heif_or_avif_container(b"\x00\x00\x00\x18ftypheic"));
        assert!(is_heif_or_avif_container(b"\x00\x00\x00\x18ftypavif"));
        assert!(!is_heif_or_avif_container(b"RIFF\x00\x00\x00\x00WEBP"));

        assert_eq!(
            temp_file_name_for("IMG_0001.jpg", 0x2a).unwrap(),
            ".IMG_0001.jpg.albumen-tmp-000000000000002a"
        );
        assert!(temp_file_name_for("../evil.jpg", 1).is_err());
        assert!(temp_file_name_for("a\\b.jpg", 1).is_err());

        let (photo, sibling, elsewhere) = if cfg!(windows) {
            (
                r"C:\photos\a.jpg",
                r"C:\photos\.a.jpg.albumen-tmp-1",
                r"D:\temp\.a.jpg.albumen-tmp-1",
            )
        } else {
            (
                "/photos/a.jpg",
                "/photos/.a.jpg.albumen-tmp-1",
                "/tmp/.a.jpg.albumen-tmp-1",
            )
        };
        assert!(validate_same_directory(Path::new(photo), Path::new(sibling)).is_ok());
        assert!(validate_same_directory(Path::new(photo), Path::new(elsewhere)).is_err());
        assert!(
            validate_same_directory(Path::new("a.jpg"), Path::new(".a.jpg.albumen-tmp-1")).is_ok()
        );
        assert!(validate_same_directory(Path::new("a.jpg"), Path::new("a.jpg")).is_err());

        assert!(verify_pixel_digest([1; 32], [1; 32]).is_ok());
        assert_eq!(
            verify_pixel_digest([1; 32], [2; 32]).unwrap_err().code(),
            MetadataErrorCode::PixelVerificationFailed
        );

        let ro = find_tag_by_id("composite.image_size").unwrap();
        assert_eq!(
            validate_tag_value(ro, "4000x3000").unwrap_err().code(),
            MetadataErrorCode::ReadOnlyTag
        );
        let comment = find_tag_by_id("exif.user_comment").unwrap();
        assert!(validate_tag_value(comment, "Morning light").is_ok());
        assert_eq!(
            validate_tag_value(comment, r#"{"generator":"test"}"#)
                .unwrap_err()
                .code(),
            MetadataErrorCode::UnsafePayload
        );
        assert_eq!(
            validate_tag_value(comment, "\u{feff}{\"generator\":\"test\"}")
                .unwrap_err()
                .code(),
            MetadataErrorCode::UnsafePayload
        );
        assert_eq!(
            validate_tag_value(comment, " \u{feff}[1,2,3]")
                .unwrap_err()
                .code(),
            MetadataErrorCode::UnsafePayload
        );
    }
}
