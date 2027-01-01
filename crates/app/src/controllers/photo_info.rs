//! The first page of the info panel: what one or several photos are, in a few lines.
#![forbid(unsafe_code)]

use std::path::Path;

use albumen_core_api::TimelineItem;
use albumen_core_api::metadata_api::MetadataSnapshotView;
use albumen_core_api::model::{ImageFormat, MediaKind};

use crate::controllers::dedupe::format_bytes_si;
use crate::format::{UiLocale, format_count_number, format_day_long};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub icon: &'static str,
    pub title: String,
    pub note: String,
}

/// Lines without a title are left out.
fn push(lines: &mut Vec<Line>, icon: &'static str, title: String, note: String) {
    if !title.is_empty() {
        lines.push(Line { icon, title, note });
    }
}

fn joined(parts: &[String], separator: &str) -> String {
    let parts: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|part| !part.is_empty())
        .collect();
    parts.join(separator)
}

/// Describes the photo at `path`. `item` is missing for files outside the library.
pub(crate) fn describe(
    locale: UiLocale,
    path: &Path,
    snapshot: &MetadataSnapshotView,
    item: Option<&TimelineItem>,
) -> Vec<Line> {
    let field = |id: &str| {
        let field = snapshot.fields.iter().find(|field| field.tag_id == id);
        field.map_or_else(String::new, |field| field.value.trim().to_owned())
    };
    let labelled = |value: String, before: &str, after: &str| {
        if value.is_empty() {
            value
        } else {
            format!("{before}{value}{after}")
        }
    };
    let mut lines = Vec::new();

    let taken = field("exif.date_time_original");
    let (date, date_note) = match item {
        Some(item) => (
            format!(
                "{} {:02}:{:02}",
                format_day_long(locale, item.year, item.month, item.day),
                item.hour,
                item.minute
            ),
            if taken.is_empty() {
                let note = locale.pick("From the date of the file", "来自文件的日期");
                note.to_owned()
            } else {
                String::new()
            },
        ),
        None => (taken, String::new()),
    };
    push(&mut lines, "clock", date, date_note);

    let (width, height) = displayed_size(snapshot, item);
    let format = match snapshot.format {
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Png => "PNG",
        ImageFormat::WebP => "WebP",
        ImageFormat::Gif => "GIF",
        ImageFormat::Heif => "HEIF",
        ImageFormat::Avif => "AVIF",
        ImageFormat::Unknown => "",
    };
    let bytes = snapshot.file_size.map_or_else(String::new, format_bytes_si);
    let megapixels = f64::from(width) * f64::from(height) / 1e6;
    let megapixels = match locale {
        _ if megapixels < 0.1 => String::new(),
        UiLocale::ZhCn if megapixels >= 0.01 => format!("{:.0} 万像素", megapixels * 100.0),
        _ => format!("{megapixels:.1} MP"),
    };
    let size = if width == 0 || height == 0 {
        String::new()
    } else {
        format!("{width} × {height}")
    };
    let details = joined(&[megapixels, format.to_owned(), bytes.clone()], " · ");
    push(&mut lines, "timeline", size, details);

    let (make, model) = (field("ifd0.make"), field("ifd0.model"));
    // Many cameras repeat the maker in the name of the model.
    let brand = make.split_whitespace().next().unwrap_or_default();
    let has_brand = model.to_lowercase().starts_with(&brand.to_lowercase());
    let camera = if has_brand && !model.is_empty() {
        model
    } else {
        joined(&[make, model], " ")
    };
    let lens = field("exif.lens_model");
    if camera.is_empty() {
        push(&mut lines, "camera", lens, String::new());
    } else {
        push(&mut lines, "camera", camera, lens);
    }

    let exposure = joined(
        &[
            labelled(number(&field("exif.f_number")), "f/", ""),
            labelled(field("exif.exposure_time"), "", " s"),
            labelled(field("exif.iso"), "ISO ", ""),
        ],
        "   ",
    );
    let focal = labelled(number(&field("exif.focal_length")), "", " mm");
    let equivalent = labelled(
        number(&field("exif.focal_length_35mm")),
        locale.pick("35 mm equivalent: ", "等效 "),
        " mm",
    );
    let focal = joined(&[focal, equivalent], " · ");
    if exposure.is_empty() {
        push(&mut lines, "general", focal, String::new());
    } else {
        push(&mut lines, "general", exposure, focal);
    }

    let place = joined(&[field("iptc.city"), field("iptc.country")], ", ");
    let position = joined(&[field("gps.latitude"), field("gps.longitude")], ", ");
    if place.is_empty() {
        push(&mut lines, "location", position, String::new());
    } else {
        push(&mut lines, "location", place, position);
    }
    push(
        &mut lines,
        "edit",
        field("ifd0.image_description"),
        String::new(),
    );

    if let Some(folder) = path.parent() {
        let name = folder.file_name().unwrap_or(folder.as_os_str());
        push(
            &mut lines,
            "folder",
            name.to_string_lossy().into_owned(),
            crate::format::display_path(folder),
        );
    }
    lines
}

/// Size as shown, after turning the photo upright.
fn displayed_size(snapshot: &MetadataSnapshotView, item: Option<&TimelineItem>) -> (u32, u32) {
    if let Some(item) = item
        && item.width > 0
    {
        return (item.width, item.height);
    }
    let size = (snapshot.width.unwrap_or(0), snapshot.height.unwrap_or(0));
    if snapshot.orientation.as_u8() >= 5 {
        (size.1, size.0)
    } else {
        size
    }
}

/// `2.80` and `35.0 mm` as `2.8` and `35`. Anything else stays as it is.
fn number(value: &str) -> String {
    let digits = value.trim_end_matches("mm").trim();
    digits.parse::<f64>().map_or_else(
        |_| digits.to_owned(),
        |number| {
            let rounded = (number * 10.0).round() / 10.0;
            rounded.to_string()
        },
    )
}

/// Describes several photos. They are sorted from the newest to the oldest.
pub(crate) fn describe_many(locale: UiLocale, items: &[TimelineItem]) -> Vec<Line> {
    let mut lines = Vec::new();
    let videos = items
        .iter()
        .filter(|item| item.kind == MediaKind::Video)
        .count();
    let photos = items.len() - videos;
    let count = |count: usize, en: [&str; 2], zh: &str| {
        let number = format_count_number(count as u64);
        match locale {
            _ if count == 0 => String::new(),
            UiLocale::ZhCn => format!("{number} {zh}"),
            UiLocale::En => format!("{number} {}", en[usize::from(count != 1)]),
        }
    };
    let counts = joined(
        &[
            count(photos, ["photo", "photos"], "张照片"),
            count(videos, ["video", "videos"], "个视频"),
        ],
        locale.pick(", ", "，"),
    );
    push(&mut lines, "timeline", counts, String::new());
    if let (Some(newest), Some(oldest)) = (items.first(), items.last()) {
        let day = |item: &TimelineItem| format_day_long(locale, item.year, item.month, item.day);
        let (from, to) = (day(oldest), day(newest));
        let (title, note) = if from == to {
            (from, String::new())
        } else {
            (from, format!("{}{to}", locale.pick("to ", "至 ")))
        };
        push(&mut lines, "clock", title, note);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_lose_their_unit_and_needless_digits() {
        assert_eq!(number("2.80"), "2.8");
        assert_eq!(number("35.0 mm"), "35");
        assert_eq!(number("f/oo"), "f/oo");
        assert_eq!(number(""), "");
    }
}
