//! Controller backing `ui/frame/dialogs.slint` (M2 Wave 3b).
//!
//! Computes checked Before -> After previews synchronously (pure math) and runs
//! `apply_time_shift` / `undo_last` off the UI thread against `library.db`.
//! Maintains a multi-step undo stack and localized status messages (`arch H-01`,
//! `arch M-07`, `ux M-08`).
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use albumen_core_api::LibraryDb;
use albumen_core_api::batch_time::{
    BatchTimeShiftRequest, TimeShiftDiffRow, TimeShiftItem, TimeShiftTargetMode, apply_time_shift,
    preview_time_shift,
};
use albumen_core_api::model::{ContentHash, ImageFormat};

use crate::format::UiLocale;

const MIN_TZ_OFFSET_MIN: i32 = -840;
const MAX_TZ_OFFSET_MIN: i32 = 840;

/// One row displayed in `BatchTimeDialog.preview-rows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimeShiftPreviewDto {
    pub file_id: i32,
    pub item_name: String,
    pub before_time: String,
    pub after_time: String,
    pub destination_badge: String,
    pub is_read_only: bool,
}

/// Plain-data snapshot pushed onto `BatchTimeDialog` after dropping `RefCell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BatchTimeUiSnapshot {
    pub is_open: bool,
    pub shift_positive: bool,
    pub hours_text: String,
    pub minutes_text: String,
    pub reassign_tz: bool,
    pub tz_offset_text: String,
    pub preview_rows: Vec<TimeShiftPreviewDto>,
    pub validation_error: String,
    pub can_undo: bool,
    pub applying: bool,
}

/// Entry passed into [`BatchTimeController::open_with_items`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimeShiftEntry {
    pub item_name: String,
    pub item: TimeShiftItem,
}

/// UI-thread state controller backing `BatchTimeDialog`.
#[derive(Debug)]
pub(crate) struct BatchTimeController {
    locale: UiLocale,
    is_open: bool,
    shift_positive: bool,
    hours_text: String,
    minutes_text: String,
    reassign_tz: bool,
    tz_offset_text: String,
    entries: Vec<TimeShiftEntry>,
    preview_rows: Vec<TimeShiftPreviewDto>,
    validation_error: String,
    undo_stack: Vec<Vec<ContentHash>>,
    applying: bool,
}

impl BatchTimeController {
    pub(crate) fn set_locale(&mut self, locale: UiLocale) {
        self.locale = locale;
    }

    pub(crate) fn new(locale: UiLocale) -> Self {
        Self {
            locale,
            is_open: false,
            shift_positive: true,
            hours_text: "0".to_owned(),
            minutes_text: "0".to_owned(),
            reassign_tz: false,
            tz_offset_text: "+00:00".to_owned(),
            entries: Vec::new(),
            preview_rows: Vec::new(),
            validation_error: String::new(),
            undo_stack: Vec::new(),
            applying: false,
        }
    }

    pub(crate) fn open_with_items(&mut self, entries: Vec<TimeShiftEntry>) {
        self.entries = entries;
        self.is_open = true;
        self.applying = false;
        self.recompute_preview();
    }

    /// Opens the dialog displaying a localized blocking message (for example when
    /// no real capture hash/timestamp is available).
    pub(crate) fn open_with_error(&mut self, msg: String) {
        self.entries.clear();
        self.preview_rows.clear();
        self.is_open = true;
        self.applying = false;
        self.validation_error = msg;
    }

    pub(crate) fn close(&mut self) {
        self.is_open = false;
        self.applying = false;
    }

    pub(crate) fn update_params(
        &mut self,
        shift_positive: bool,
        hours_text: String,
        minutes_text: String,
        reassign_tz: bool,
        tz_offset_text: String,
    ) {
        self.shift_positive = shift_positive;
        self.hours_text = hours_text;
        self.minutes_text = minutes_text;
        self.reassign_tz = reassign_tz;
        self.tz_offset_text = tz_offset_text;
        self.recompute_preview();
    }

    /// Parses current parameters and builds a [`BatchTimeShiftRequest`] for worker execution.
    pub(crate) fn build_apply_request(&mut self) -> Option<BatchTimeShiftRequest> {
        if self.applying || self.entries.is_empty() {
            return None;
        }
        let req = self.parse_request().ok()?;
        self.applying = true;
        Some(req)
    }

    /// Pops the top undo batch without discarding it until `finish_undo` succeeds.
    pub(crate) fn begin_undo(&mut self) -> Option<Vec<ContentHash>> {
        if self.applying {
            return None;
        }
        let hashes = self.undo_stack.last()?.clone();
        self.applying = true;
        Some(hashes)
    }

    /// Updates state after an apply finishes and returns a localized toast message.
    pub(crate) fn finish_apply(&mut self, result: Result<Vec<TimeShiftDiffRow>, String>) -> String {
        self.applying = false;
        match result {
            Ok(rows) => {
                let count = rows.len();
                self.undo_stack
                    .push(rows.iter().map(|r| r.content_hash).collect());
                self.validation_error.clear();
                self.is_open = false;
                match self.locale {
                    UiLocale::ZhCn => format!("已更新 {count} 项的拍摄时间（可撤销）。"),
                    UiLocale::En => format!("Shifted time for {count} item(s). Undo available."),
                }
            }
            Err(msg) => {
                self.validation_error = msg.clone();
                msg
            }
        }
    }

    /// Updates state after an undo finishes and returns a localized toast message.
    pub(crate) fn finish_undo(&mut self, result: Result<usize, String>) -> String {
        self.applying = false;
        match result {
            Ok(count) => {
                let _ = self.undo_stack.pop();
                self.validation_error.clear();
                self.recompute_preview();
                match self.locale {
                    UiLocale::ZhCn => format!("已撤销 {count} 项的时间调整。"),
                    UiLocale::En => format!("Undid time shift for {count} item(s)."),
                }
            }
            Err(msg) => {
                self.validation_error = msg.clone();
                msg
            }
        }
    }

    pub(crate) fn build_ui_snapshot(&self) -> BatchTimeUiSnapshot {
        BatchTimeUiSnapshot {
            is_open: self.is_open,
            shift_positive: self.shift_positive,
            hours_text: self.hours_text.clone(),
            minutes_text: self.minutes_text.clone(),
            reassign_tz: self.reassign_tz,
            tz_offset_text: self.tz_offset_text.clone(),
            preview_rows: self.preview_rows.clone(),
            validation_error: self.validation_error.clone(),
            can_undo: !self.undo_stack.is_empty(),
            applying: self.applying,
        }
    }

    fn parse_request(&self) -> Result<BatchTimeShiftRequest, String> {
        let hours: i64 = parse_non_neg_int(self.locale, &self.hours_text, true)?;
        let mins: i64 = parse_non_neg_int(self.locale, &self.minutes_text, false)?;
        let abs_total = hours
            .checked_mul(60)
            .and_then(|h| h.checked_add(mins))
            .ok_or_else(|| match self.locale {
                UiLocale::ZhCn => "时间偏移超出安全范围。".to_owned(),
                UiLocale::En => "Shift duration overflows safe range.".to_owned(),
            })?;
        let delta_minutes = if self.shift_positive {
            abs_total
        } else {
            abs_total.checked_neg().ok_or_else(|| match self.locale {
                UiLocale::ZhCn => "时间偏移超出安全范围。".to_owned(),
                UiLocale::En => "Shift duration overflows safe range.".to_owned(),
            })?
        };
        let new_tz_offset_min = if self.reassign_tz {
            Some(parse_tz_offset_minutes(self.locale, &self.tz_offset_text)?)
        } else {
            None
        };
        Ok(BatchTimeShiftRequest {
            items: self.entries.iter().map(|e| e.item.clone()).collect(),
            delta_minutes,
            new_tz_offset_min,
        })
    }

    fn recompute_preview(&mut self) {
        if self.entries.is_empty() {
            self.preview_rows.clear();
            self.validation_error.clear();
            return;
        }
        match self.parse_request().and_then(|req| {
            preview_time_shift(&req).map_err(|_| match self.locale {
                UiLocale::ZhCn => "无法预览时间调整，请检查输入参数。".to_owned(),
                UiLocale::En => "Cannot preview shift; check offset and duration.".to_owned(),
            })
        }) {
            Ok(rows) => {
                self.validation_error.clear();
                self.preview_rows = self
                    .entries
                    .iter()
                    .zip(rows.iter())
                    .enumerate()
                    .map(|(idx, (entry, row))| TimeShiftPreviewDto {
                        file_id: idx.min(i32::MAX as usize) as i32,
                        item_name: entry.item_name.clone(),
                        before_time: row.before_display.clone(),
                        after_time: row.after_display.clone(),
                        destination_badge: match (self.locale, row.target_mode) {
                            (UiLocale::ZhCn, TimeShiftTargetMode::LibraryOverride) => {
                                "图库覆盖".to_owned()
                            }
                            (UiLocale::En, TimeShiftTargetMode::LibraryOverride) => {
                                "DB override".to_owned()
                            }
                        },
                        is_read_only: !matches!(
                            entry.item.format,
                            ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
                        ),
                    })
                    .collect();
            }
            Err(err) => {
                self.preview_rows.clear();
                self.validation_error = err;
            }
        }
    }
}

/// Executes `apply_time_shift` cleanly on a background worker thread.
pub(crate) fn run_apply_time_shift_job(
    locale: UiLocale,
    library_db_path: PathBuf,
    backups_dir: PathBuf,
    req: BatchTimeShiftRequest,
) -> Result<Vec<TimeShiftDiffRow>, String> {
    let mut lib = LibraryDb::open(&library_db_path, &backups_dir).map_err(|_| match locale {
        UiLocale::ZhCn => "无法打开图库数据库。".to_owned(),
        UiLocale::En => "Could not open library database.".to_owned(),
    })?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    apply_time_shift(&req, now_ms, &mut lib).map_err(|_| match locale {
        UiLocale::ZhCn => "保存时间调整失败。".to_owned(),
        UiLocale::En => "Failed to save time shift.".to_owned(),
    })
}

/// Executes `undo_last_override` for the last applied batch on a background thread.
pub(crate) fn run_undo_time_shift_job(
    locale: UiLocale,
    library_db_path: PathBuf,
    backups_dir: PathBuf,
    hashes: Vec<ContentHash>,
) -> Result<usize, String> {
    let mut lib = LibraryDb::open(&library_db_path, &backups_dir).map_err(|_| match locale {
        UiLocale::ZhCn => "无法打开图库数据库。".to_owned(),
        UiLocale::En => "Could not open library database.".to_owned(),
    })?;
    let mut undone = 0usize;
    for hash in hashes {
        if lib
            .undo_last_override(hash)
            .map_err(|_| match locale {
                UiLocale::ZhCn => "撤销时间调整失败。".to_owned(),
                UiLocale::En => "Failed to undo time shift.".to_owned(),
            })?
            .is_some()
        {
            undone += 1;
        }
    }
    Ok(undone)
}

fn parse_non_neg_int(locale: UiLocale, raw: &str, is_hours: bool) -> Result<i64, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(0);
    }
    let val = t.parse::<i64>().map_err(|_| match (locale, is_hours) {
        (UiLocale::ZhCn, true) => "小时必须是整数。".to_owned(),
        (UiLocale::ZhCn, false) => "分钟必须是整数。".to_owned(),
        (UiLocale::En, true) => "Invalid hours: enter a whole number.".to_owned(),
        (UiLocale::En, false) => "Invalid minutes: enter a whole number.".to_owned(),
    })?;
    if val < 0 {
        return Err(match (locale, is_hours) {
            (UiLocale::ZhCn, true) => "请使用 +/− 按钮，不要输入负小时。".to_owned(),
            (UiLocale::ZhCn, false) => "请使用 +/− 按钮，不要输入负分钟。".to_owned(),
            (UiLocale::En, true) => "Use the +/- toggle instead of negative hours.".to_owned(),
            (UiLocale::En, false) => "Use the +/- toggle instead of negative minutes.".to_owned(),
        });
    }
    Ok(val)
}

/// Parses `±HH:MM`, `±HHMM`, `±H`, or `Z` into minutes within `-840..=+840` using
/// checked `i32` arithmetic so inputs like `"+600:00"` or `"+1092:16"` never overflow (`arch H-01`).
pub(crate) fn parse_tz_offset_minutes(locale: UiLocale, raw: &str) -> Result<i16, String> {
    let range_err = || match locale {
        UiLocale::ZhCn => "时区偏移必须在 -14:00 到 +14:00 之间。".to_owned(),
        UiLocale::En => "Timezone offset must be between -14:00 and +14:00.".to_owned(),
    };
    let fmt_err = || match locale {
        UiLocale::ZhCn => "无效的时区偏移（例如 +08:00 或 -05:00）。".to_owned(),
        UiLocale::En => "Invalid timezone offset (use +08:00 or -05:00).".to_owned(),
    };
    let mins_err = || match locale {
        UiLocale::ZhCn => "时区分钟数须在 00..59 之间。".to_owned(),
        UiLocale::En => "Invalid timezone offset minutes (00..59).".to_owned(),
    };

    let t = raw.trim();
    if t.eq_ignore_ascii_case("Z") || t.eq_ignore_ascii_case("UTC") {
        return Ok(0);
    }
    let (sign, rest) = if let Some(r) = t.strip_prefix('+') {
        (1i32, r)
    } else if let Some(r) = t.strip_prefix('-') {
        (-1i32, r)
    } else {
        (1i32, t)
    };
    let (h, m): (i32, i32) = if let Some((hs, ms)) = rest.split_once(':') {
        let h = hs.parse::<i32>().map_err(|_| fmt_err())?;
        let m = ms.parse::<i32>().map_err(|_| mins_err())?;
        (h, m)
    } else if rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit()) {
        let h = rest[..2].parse::<i32>().map_err(|_| fmt_err())?;
        let m = rest[2..].parse::<i32>().map_err(|_| fmt_err())?;
        (h, m)
    } else {
        let h = rest.parse::<i32>().map_err(|_| fmt_err())?;
        (h, 0)
    };
    if h < 0 || !(0..60).contains(&m) {
        return Err(mins_err());
    }
    let total = h
        .checked_mul(60)
        .and_then(|hm| hm.checked_add(m))
        .and_then(|abs| sign.checked_mul(abs))
        .ok_or_else(range_err)?;
    if !(MIN_TZ_OFFSET_MIN..=MAX_TZ_OFFSET_MIN).contains(&total) {
        return Err(range_err());
    }
    i16::try_from(total).map_err(|_| range_err())
}

#[cfg(test)]
mod tests {
    use albumen_core_api::model::{DualTime, FileId, TimeSource};

    use super::*;

    fn sample_entry() -> TimeShiftEntry {
        // 2025-12-31 23:30 UTC
        let wall_ms = 1_767_223_800_000_i64;
        TimeShiftEntry {
            item_name: "DSC0001.HIF".to_owned(),
            item: TimeShiftItem {
                file_id: FileId(1),
                content_hash: ContentHash([9u8; 32]),
                current_time: DualTime {
                    local_wall_ms: wall_ms,
                    utc_sort_ms: wall_ms,
                    tz_offset_min: Some(0),
                    source: TimeSource::ExifWithOffset,
                },
                format: ImageFormat::Heif,
            },
        }
    }

    #[test]
    fn tz_offset_parser_handles_valid_and_huge_overflow_inputs() {
        assert_eq!(parse_tz_offset_minutes(UiLocale::En, "Z").unwrap(), 0);
        assert_eq!(
            parse_tz_offset_minutes(UiLocale::En, "+09:00").unwrap(),
            540
        );
        assert_eq!(
            parse_tz_offset_minutes(UiLocale::En, "-07:30").unwrap(),
            -450
        );
        assert_eq!(parse_tz_offset_minutes(UiLocale::En, "+0530").unwrap(), 330);
        assert!(parse_tz_offset_minutes(UiLocale::En, "+15:00").is_err());
        assert!(parse_tz_offset_minutes(UiLocale::En, "+08:99").is_err());
        assert!(parse_tz_offset_minutes(UiLocale::En, "+600:00").is_err());
        assert!(parse_tz_offset_minutes(UiLocale::En, "+1092:16").is_err());
        assert!(parse_tz_offset_minutes(UiLocale::En, "bad").is_err());
    }

    #[test]
    fn live_preview_validation_and_multi_step_undo_stack() {
        let mut ctrl = BatchTimeController::new(UiLocale::En);
        ctrl.open_with_items(vec![sample_entry()]);
        ctrl.update_params(
            true,
            "1".to_owned(),
            "0".to_owned(),
            true,
            "+09:00".to_owned(),
        );
        let snap = ctrl.build_ui_snapshot();
        assert!(snap.validation_error.is_empty());
        assert_eq!(snap.preview_rows.len(), 1);
        assert!(snap.preview_rows[0].after_time.contains("2026-01-01 00:30"));
        assert!(snap.preview_rows[0].is_read_only);

        ctrl.update_params(
            true,
            "abc".to_owned(),
            "0".to_owned(),
            false,
            "+00:00".to_owned(),
        );
        assert!(!ctrl.build_ui_snapshot().validation_error.is_empty());
        assert!(ctrl.build_apply_request().is_none());

        ctrl.update_params(
            false,
            "0".to_owned(),
            "30".to_owned(),
            false,
            "+00:00".to_owned(),
        );
        assert!(ctrl.build_apply_request().is_some());
        let row = TimeShiftDiffRow {
            file_id: FileId(1),
            content_hash: ContentHash([9u8; 32]),
            before_display: "a".to_owned(),
            after_display: "b".to_owned(),
            new_dual_time: sample_entry().item.current_time,
            target_mode: TimeShiftTargetMode::LibraryOverride,
        };
        let msg1 = ctrl.finish_apply(Ok(vec![row.clone()]));
        assert!(msg1.contains("Undo"));
        assert!(!ctrl.build_ui_snapshot().is_open);
        assert!(ctrl.build_ui_snapshot().can_undo);

        // Second shift pushes onto undo stack cleanly.
        ctrl.open_with_items(vec![sample_entry()]);
        assert!(ctrl.build_apply_request().is_some());
        let _ = ctrl.finish_apply(Ok(vec![row]));
        assert!(ctrl.begin_undo().is_some());
        let _ = ctrl.finish_undo(Ok(1));
        assert!(ctrl.build_ui_snapshot().can_undo);
        assert!(ctrl.begin_undo().is_some());
        let _ = ctrl.finish_undo(Ok(1));
        assert!(!ctrl.build_ui_snapshot().can_undo);
    }
}
