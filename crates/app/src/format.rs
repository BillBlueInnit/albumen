//! Lightweight locale formatting without `icu4x` (ADR 0023).
//!
//! Formats section dates, scrub-bubble labels, item counts, video durations,
//! and AccessKit labels for English (`en`) and Simplified Chinese (`zh_CN`).
#![forbid(unsafe_code)]

use albumen_core_api::model::MediaKind;

/// Show paths with the desktop's native separators, without changing their stored identity.
pub(crate) fn display_path(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text.into_owned()
    }
}

/// Supported UI locales for M0 formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UiLocale {
    En,
    ZhCn,
}

impl UiLocale {
    /// Parses a BCP-47 or POSIX locale tag (e.g. `"zh-CN"`, `"zh_CN.UTF-8"`).
    /// Explicitly recognizes Simplified Chinese subtags (`zh-hans`, `zh-cn`, `zh-sg`)
    /// before defaulting other tags to English.
    pub(crate) fn from_tag(tag: &str) -> Self {
        let lower = tag.trim().to_ascii_lowercase().replace('_', "-");
        let base = lower.split(['.', '@']).next().unwrap_or("");
        if matches!(base, "zh" | "zh-hans" | "zh-cn" | "zh-sg")
            || base.starts_with("zh-hans-")
            || base.starts_with("zh-cn-")
            || base.starts_with("zh-sg-")
        {
            Self::ZhCn
        } else {
            Self::En
        }
    }

    /// Prefer the desktop display language. On Windows a shell can set
    /// `LC_ALL=C.UTF-8` even when the entire desktop uses Simplified Chinese.
    pub(crate) fn detect() -> Self {
        if let Some(tag) = albumen_core_api::appearance::user_ui_language() {
            return Self::from_tag(&tag);
        }
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(key)
                && !val.is_empty()
            {
                return Self::from_tag(&val);
            }
        }
        Self::En
    }

    /// Selects the string for this locale.
    pub(crate) const fn pick(self, en: &'static str, zh_cn: &'static str) -> &'static str {
        match self {
            Self::En => en,
            Self::ZhCn => zh_cn,
        }
    }

    /// Slint bundled-translation directory name (`translations/<id>/`).
    pub(crate) const fn translation_id(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh_CN",
        }
    }
}

const EN_MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn month_short(month: u8) -> Option<&'static str> {
    if (1..=12).contains(&month) {
        Some(EN_MONTHS_SHORT[usize::from(month - 1)])
    } else {
        None
    }
}

/// Formats a section date header (e.g. `"Dec 27, 2026"` or `"2026年12月27日"`).
/// Falls back to bare year if `month` is outside `1..=12`.
pub(crate) fn format_section_date(locale: UiLocale, year: i16, month: u8, day: u8) -> String {
    let Some(en_month) = month_short(month) else {
        return year.to_string();
    };
    match locale {
        UiLocale::ZhCn if (1..=31).contains(&day) => format!("{year}年{month}月{day}日"),
        UiLocale::ZhCn => format!("{year}年{month}月"),
        UiLocale::En if (1..=31).contains(&day) => format!("{en_month} {day}, {year}"),
        UiLocale::En => format!("{en_month} {year}"),
    }
}

pub(crate) fn format_year(locale: UiLocale, year: i16) -> String {
    match locale {
        UiLocale::ZhCn => format!("{year}年"),
        UiLocale::En => year.to_string(),
    }
}

/// A month below the name of its year. Photos without one are listed with the year alone.
pub(crate) fn format_month(locale: UiLocale, year: i16, month: u8) -> String {
    let Some(name) = usize::from(month)
        .checked_sub(1)
        .and_then(|month| EN_MONTHS.get(month))
    else {
        return format_year(locale, year);
    };
    match locale {
        UiLocale::ZhCn => format!("{month}月"),
        UiLocale::En => (*name).to_owned(),
    }
}

const EN_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const EN_WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const ZH_WEEKDAYS: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];

/// Days since 1970-01-01, which was a Thursday.
fn day_number((year, month, day): (i16, u8, u8)) -> i64 {
    let shifted = i64::from(year) - i64::from(month <= 2);
    let era = shifted.div_euclid(400);
    let year_of_era = shifted.rem_euclid(400);
    let month = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month + 2) / 5 + i64::from(day) - 1;
    era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

/// A day with its year and day of the week.
pub(crate) fn format_day_long(locale: UiLocale, year: i16, month: u8, day: u8) -> String {
    format_day_heading(locale, (year, month, day), (0, 1, 1))
}

/// Heading of a day in the timeline. Recent days have a name, and the year is left out as
/// long as it is the current one.
pub(crate) fn format_day_heading(
    locale: UiLocale,
    date: (i16, u8, u8),
    today: (i16, u8, u8),
) -> String {
    let (year, month, day) = date;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return format_section_date(locale, year, month, day);
    }
    let number = day_number(date);
    match day_number(today) - number {
        0 => return locale.pick("Today", "今天").to_owned(),
        1 => return locale.pick("Yesterday", "昨天").to_owned(),
        _ => {}
    }
    let weekday = usize::try_from((number + 4).rem_euclid(7)).unwrap_or(0);
    let same_year = year == today.0;
    match locale {
        UiLocale::ZhCn => {
            let weekday = ZH_WEEKDAYS[weekday];
            if same_year {
                format!("{month}月{day}日 星期{weekday}")
            } else {
                format!("{year}年{month}月{day}日 星期{weekday}")
            }
        }
        UiLocale::En => {
            let weekday = EN_WEEKDAYS[weekday];
            let month = EN_MONTHS[usize::from(month - 1)];
            if same_year {
                format!("{weekday}, {month} {day}")
            } else {
                format!("{weekday}, {month} {day}, {year}")
            }
        }
    }
}

/// Formats a scrub-bubble month/year label (e.g. `"Dec 2026"` or `"2026年12月"`).
/// Falls back to bare year if `month` is outside `1..=12`.
pub(crate) fn format_scrub_date(locale: UiLocale, year: i16, month: u8) -> String {
    let Some(en_month) = month_short(month) else {
        return year.to_string();
    };
    match locale {
        UiLocale::ZhCn => format!("{year}年{month}月"),
        UiLocale::En => format!("{en_month} {year}"),
    }
}

/// Formats an integer with ASCII comma thousands separators.
pub(crate) fn format_count_number(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Formats an item count caption (e.g. `"42 items"`, `"1 item"`, `"42 项"`).
pub(crate) fn format_item_count(locale: UiLocale, count: u32) -> String {
    let num = format_count_number(u64::from(count));
    match locale {
        UiLocale::ZhCn => format!("{num} 项"),
        UiLocale::En if count == 1 => "1 item".to_string(),
        UiLocale::En => format!("{num} items"),
    }
}

/// Formats a video duration badge (`"0:15"`, `"3:04"`, `"1:02:05"`).
pub(crate) fn format_duration(duration_ms: u32) -> String {
    format_playback_time(duration_ms.into())
}

pub(crate) fn format_playback_time(duration_ms: u64) -> String {
    let total_sec = duration_ms / 1000;
    let sec = total_sec % 60;
    let min = (total_sec / 60) % 60;
    let hrs = total_sec / 3600;
    if hrs > 0 {
        format!("{hrs}:{min:02}:{sec:02}")
    } else {
        format!("{min}:{sec:02}")
    }
}

/// Formats an AccessKit label for a timeline section header.
pub(crate) fn format_header_accessible_label(
    locale: UiLocale,
    year: i16,
    month: u8,
    day: u8,
    count: u32,
) -> String {
    let date = format_section_date(locale, year, month, day);
    let items = format_item_count(locale, count);
    match locale {
        UiLocale::ZhCn => format!("{date}，{items}"),
        UiLocale::En => format!("{date}, {items}"),
    }
}

/// Input bundle for AccessKit tile labels.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TileLabelInput<'a> {
    pub filename: &'a str,
    pub year: i16,
    pub month: u8,
    pub day: u8,
    pub position_1based: usize,
    pub total_items: usize,
    pub kind: MediaKind,
    pub duration_ms: Option<u32>,
    pub is_favorite: bool,
    pub is_offline: bool,
    pub is_cloud_placeholder: bool,
    pub is_selected: bool,
}

/// Formats an AccessKit label for a thumbnail tile (name, date, `X of Y`, state).
pub(crate) fn format_tile_accessible_label(locale: UiLocale, input: TileLabelInput<'_>) -> String {
    let date = format_section_date(locale, input.year, input.month, input.day);
    let pos = format_count_number(input.position_1based as u64);
    let total = format_count_number(input.total_items as u64);
    let mut parts = Vec::with_capacity(6);
    parts.push(input.filename.to_string());
    parts.push(date);
    match locale {
        UiLocale::ZhCn => {
            parts.push(format!("第 {pos} 项，共 {total} 项"));
            match input.kind {
                MediaKind::Image => {}
                MediaKind::Video => {
                    if let Some(ms) = input.duration_ms {
                        parts.push(format!("视频 {}", format_duration(ms)));
                    } else {
                        parts.push("视频".to_string());
                    }
                }
                MediaKind::LivePhoto => parts.push("实况照片".to_string()),
            }
            if input.is_favorite {
                parts.push("收藏".to_string());
            }
            if input.is_offline {
                parts.push("离线".to_string());
            }
            if input.is_cloud_placeholder {
                parts.push("仅云端".to_string());
            }
            if input.is_selected {
                parts.push("已选择".to_string());
            }
            parts.join("，")
        }
        UiLocale::En => {
            parts.push(format!("{pos} of {total}"));
            match input.kind {
                MediaKind::Image => {}
                MediaKind::Video => {
                    if let Some(ms) = input.duration_ms {
                        parts.push(format!("Video {}", format_duration(ms)));
                    } else {
                        parts.push("Video".to_string());
                    }
                }
                MediaKind::LivePhoto => parts.push("Live Photo".to_string()),
            }
            if input.is_favorite {
                parts.push("Favorite".to_string());
            }
            if input.is_offline {
                parts.push("Offline".to_string());
            }
            if input.is_cloud_placeholder {
                parts.push("Cloud only".to_string());
            }
            if input.is_selected {
                parts.push("Selected".to_string());
            }
            parts.join(", ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_display_uses_native_separators() {
        let path = std::path::Path::new(r"D:\workspace/picture");
        let expected = if cfg!(windows) {
            r"D:\workspace\picture"
        } else {
            r"D:\workspace/picture"
        };
        assert_eq!(display_path(path), expected);
    }

    #[test]
    fn locale_tag_parsing() {
        assert_eq!(UiLocale::from_tag("zh-CN"), UiLocale::ZhCn);
        assert_eq!(UiLocale::from_tag("zh_CN.UTF-8"), UiLocale::ZhCn);
        assert_eq!(UiLocale::from_tag("zh-Hans"), UiLocale::ZhCn);
        assert_eq!(UiLocale::from_tag("zh-Hans-CN"), UiLocale::ZhCn);
        assert_eq!(UiLocale::from_tag("zh-SG"), UiLocale::ZhCn);
        assert_eq!(UiLocale::from_tag("zh"), UiLocale::ZhCn);
        assert_eq!(UiLocale::from_tag("zh-TW"), UiLocale::En);
        assert_eq!(UiLocale::from_tag("zh-Hant"), UiLocale::En);
        assert_eq!(UiLocale::from_tag("en-US"), UiLocale::En);
        assert_eq!(UiLocale::from_tag(""), UiLocale::En);
    }

    #[test]
    fn invalid_months_and_days_fall_back_safely() {
        assert_eq!(format_month(UiLocale::ZhCn, 2026, 5), "5月");
        assert_eq!(format_month(UiLocale::En, 2026, 12), "December");
        assert_eq!(format_month(UiLocale::En, 2026, 0), "2026");
        assert_eq!(format_month(UiLocale::ZhCn, 2026, 13), "2026年");
        assert_eq!(format_section_date(UiLocale::En, 2026, 0, 15), "2026");
        assert_eq!(format_section_date(UiLocale::En, 2026, 13, 15), "2026");
        assert_eq!(format_section_date(UiLocale::ZhCn, 2026, 0, 15), "2026");
        assert_eq!(format_scrub_date(UiLocale::En, 2026, 0), "2026");
        assert_eq!(format_scrub_date(UiLocale::ZhCn, 2026, 13), "2026");
        assert_eq!(format_section_date(UiLocale::En, 2026, 5, 0), "May 2026");
        assert_eq!(
            format_section_date(UiLocale::ZhCn, 2026, 5, 42),
            "2026年5月"
        );
    }

    #[test]
    fn day_headings_name_recent_days_and_drop_the_current_year() {
        let today = (2026, 3, 1);
        let zh = |date| format_day_heading(UiLocale::ZhCn, date, today);
        let en = |date| format_day_heading(UiLocale::En, date, today);
        assert_eq!(zh((2026, 3, 1)), "今天");
        assert_eq!(en((2026, 2, 28)), "Yesterday");
        assert_eq!(zh((2026, 2, 27)), "2月27日 星期五");
        assert_eq!(en((2026, 1, 1)), "Thursday, January 1");
        assert_eq!(zh((2024, 2, 29)), "2024年2月29日 星期四");
        assert_eq!(en((1969, 7, 20)), "Sunday, July 20, 1969");
        assert_eq!(en((2026, 0, 3)), "2026");
    }

    #[test]
    fn formats_dates_counts_and_durations() {
        assert_eq!(
            format_section_date(UiLocale::En, 2026, 12, 27),
            "Dec 27, 2026"
        );
        assert_eq!(
            format_section_date(UiLocale::ZhCn, 2026, 12, 27),
            "2026年12月27日"
        );
        assert_eq!(format_scrub_date(UiLocale::En, 2024, 5), "May 2024");
        assert_eq!(format_scrub_date(UiLocale::ZhCn, 2024, 5), "2024年5月");
        assert_eq!(format_count_number(100_000), "100,000");
        assert_eq!(format_item_count(UiLocale::En, 1), "1 item");
        assert_eq!(format_item_count(UiLocale::En, 1234), "1,234 items");
        assert_eq!(format_item_count(UiLocale::ZhCn, 1234), "1,234 项");
        assert_eq!(format_duration(15_000), "0:15");
        assert_eq!(format_duration(3_725_000), "1:02:05");
    }

    #[test]
    fn formats_accessible_labels() {
        let en = format_tile_accessible_label(
            UiLocale::En,
            TileLabelInput {
                filename: "IMG_0001.jpg",
                year: 2026,
                month: 12,
                day: 27,
                position_1based: 3,
                total_items: 100_000,
                kind: MediaKind::Video,
                duration_ms: Some(95_000),
                is_favorite: true,
                is_offline: false,
                is_cloud_placeholder: true,
                is_selected: true,
            },
        );
        assert!(en.contains("IMG_0001.jpg"));
        assert!(en.contains("Dec 27, 2026"));
        assert!(en.contains("3 of 100,000"));
        assert!(en.contains("Video 1:35"));
        assert!(en.contains("Favorite"));
        assert!(en.contains("Cloud only"));
        assert!(en.contains("Selected"));

        let zh = format_tile_accessible_label(
            UiLocale::ZhCn,
            TileLabelInput {
                filename: "VID_0002.mp4",
                year: 2026,
                month: 12,
                day: 27,
                position_1based: 1,
                total_items: 10,
                kind: MediaKind::Video,
                duration_ms: Some(3_725_000),
                is_favorite: false,
                is_offline: false,
                is_cloud_placeholder: false,
                is_selected: false,
            },
        );
        assert!(zh.contains("视频 1:02:05"));

        let zh_hdr = format_header_accessible_label(UiLocale::ZhCn, 2026, 12, 27, 42);
        assert_eq!(zh_hdr, "2026年12月27日，42 项");
    }
}
