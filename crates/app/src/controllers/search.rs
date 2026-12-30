//! Searches the library on a worker while the user types.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use albumen_core_api::model::{FileId, MediaKind, TimeSource};
use albumen_core_api::search::{SearchFilter, SearchService};

use crate::format::UiLocale;
use crate::worker::{Generation, JobQueue, Worker};

/// What the fields of the search page say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchInputs {
    pub query: String,
    pub date_from: String,
    pub date_to: String,
    pub camera: String,
    pub lens: String,
    pub folder: String,
    pub min_rating: i32,
    /// Any, photos, videos, live photos.
    pub media_kind: i32,
    /// Any source, from the camera, with a time zone.
    pub time_trust: i32,
    pub include_offline: bool,
}

impl Default for SearchInputs {
    fn default() -> Self {
        Self {
            query: String::new(),
            date_from: String::new(),
            date_to: String::new(),
            camera: String::new(),
            lens: String::new(),
            folder: String::new(),
            min_rating: 0,
            media_kind: 0,
            time_trust: 0,
            include_offline: true,
        }
    }
}

impl SearchInputs {
    /// Number of conditions besides the text.
    pub(crate) fn filter_count(&self) -> i32 {
        let texts = [
            &self.date_from,
            &self.date_to,
            &self.camera,
            &self.lens,
            &self.folder,
        ];
        let set = texts.iter().filter(|text| !text.trim().is_empty()).count()
            + usize::from(self.min_rating > 0)
            + usize::from(self.media_kind > 0)
            + usize::from(self.time_trust > 0)
            + usize::from(!self.include_offline);
        i32::try_from(set).unwrap_or(i32::MAX)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.query.trim().is_empty() && self.filter_count() == 0
    }

    /// Reads the inputs, or returns a message about the first one that makes no sense.
    fn to_filter(&self, locale: UiLocale) -> Result<SearchFilter, &'static str> {
        let date_from_ms = SearchService::parse_date_start_ms(&self.date_from).map_err(|_| {
            locale.pick(
                "The first date is not valid. Write it like 2026-01-31.",
                "起始日期无效，请按 2026-01-31 的格式填写。",
            )
        })?;
        let date_to_ms = SearchService::parse_date_end_ms(&self.date_to).map_err(|_| {
            locale.pick(
                "The last date is not valid. Write it like 2026-01-31.",
                "结束日期无效，请按 2026-01-31 的格式填写。",
            )
        })?;
        if date_from_ms
            .zip(date_to_ms)
            .is_some_and(|(from, to)| from > to)
        {
            return Err(locale.pick(
                "The first date is after the last one.",
                "起始日期不能晚于结束日期。",
            ));
        }
        let text = |value: &str| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        };
        Ok(SearchFilter {
            text: text(&self.query),
            date_from_ms,
            date_to_ms,
            camera: text(&self.camera),
            lens_model: text(&self.lens),
            folder_prefix: text(&self.folder),
            min_rating: (self.min_rating > 0).then(|| self.min_rating.clamp(1, 5) as i8),
            media_kind: match self.media_kind {
                1 => Some(MediaKind::Image),
                2 => Some(MediaKind::Video),
                3 => Some(MediaKind::LivePhoto),
                _ => None,
            },
            min_time_source: match self.time_trust {
                1 => Some(TimeSource::ExifLocalOnly),
                2 => Some(TimeSource::ExifWithOffset),
                _ => None,
            },
            include_offline: self.include_offline,
        })
    }
}

struct SearchJob {
    generation: u64,
    filter: SearchFilter,
}

/// Only the newest search is worth running.
#[derive(Default)]
struct SearchQueue(Option<SearchJob>);

impl JobQueue for SearchQueue {
    type Job = SearchJob;

    fn pop(&mut self) -> Option<SearchJob> {
        self.0.take()
    }

    fn discard_on_shutdown(&mut self) {
        self.0 = None;
    }
}

/// Sent back from the search worker. `None` means that the search failed.
#[derive(Debug)]
pub(crate) struct SearchOutcome {
    generation: u64,
    found: Option<Vec<FileId>>,
}

pub(crate) type SearchDoneCallback = Arc<dyn Fn(SearchOutcome) + Send + Sync + 'static>;

pub(crate) struct SearchController {
    locale: UiLocale,
    inputs: SearchInputs,
    index: Option<PathBuf>,
    on_done: Option<SearchDoneCallback>,
    latest: Generation,
    worker: Option<Worker<SearchQueue>>,
    searching: bool,
    error: Option<&'static str>,
}

impl SearchController {
    pub(crate) fn set_locale(&mut self, locale: UiLocale) {
        self.locale = locale;
    }

    pub(crate) fn new(locale: UiLocale, index: Option<PathBuf>) -> Self {
        Self {
            locale,
            inputs: SearchInputs::default(),
            index,
            on_done: None,
            latest: Generation::default(),
            worker: None,
            searching: false,
            error: None,
        }
    }

    /// The worker thread starts with the first search.
    pub(crate) fn configure_worker(&mut self, on_done: SearchDoneCallback) {
        self.on_done = Some(on_done);
    }

    pub(crate) fn shutdown(&mut self) {
        self.latest.bump();
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
    }

    pub(crate) fn inputs(&self) -> &SearchInputs {
        &self.inputs
    }

    pub(crate) const fn is_searching(&self) -> bool {
        self.searching
    }

    pub(crate) const fn error(&self) -> Option<&'static str> {
        self.error
    }

    /// Searches for `inputs`. Returns `true` if there is nothing to search for.
    pub(crate) fn search(&mut self, inputs: SearchInputs) -> bool {
        self.inputs = inputs;
        self.repeat()
    }

    /// Searches again, for example because the library changed.
    pub(crate) fn repeat(&mut self) -> bool {
        let generation = self.latest.bump();
        self.searching = false;
        self.error = None;
        if self.inputs.is_empty() {
            return true;
        }
        match self.inputs.to_filter(self.locale) {
            Ok(filter) => {
                if let Some(worker) = self.worker() {
                    worker.submit(|queue| queue.0 = Some(SearchJob { generation, filter }));
                    self.searching = true;
                }
                false
            }
            Err(message) => {
                self.error = Some(message);
                true
            }
        }
    }

    fn worker(&mut self) -> Option<&Worker<SearchQueue>> {
        if self.worker.is_none() {
            let on_done = self.on_done.clone()?;
            let index = self.index.clone()?;
            let latest = self.latest.clone();
            self.worker = Some(Worker::spawn("albumen-search-worker", move || {
                move |job: SearchJob| {
                    if latest.is_stale(job.generation) {
                        return;
                    }
                    on_done(SearchOutcome {
                        generation: job.generation,
                        found: run(&index, &job.filter),
                    });
                }
            }));
        }
        self.worker.as_ref()
    }

    /// Returns what was found, unless a newer search is running.
    pub(crate) fn finish(&mut self, outcome: SearchOutcome) -> Option<Vec<FileId>> {
        if self.latest.is_stale(outcome.generation) {
            return None;
        }
        self.searching = false;
        if outcome.found.is_none() {
            self.error = Some(self.locale.pick(
                "The library could not be searched.",
                "搜索失败，请稍后重试。",
            ));
        }
        Some(outcome.found.unwrap_or_default())
    }
}

fn run(index: &Path, filter: &SearchFilter) -> Option<Vec<FileId>> {
    // Without an index, nothing has been scanned yet.
    if !index.is_file() {
        return Some(Vec::new());
    }
    SearchService::search(index, filter).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_checked_before_searching() {
        let mut search = SearchController::new(UiLocale::En, None);
        let with_dates = |from: &str, to: &str| SearchInputs {
            date_from: from.into(),
            date_to: to.into(),
            ..SearchInputs::default()
        };
        assert!(search.search(with_dates("2026/01/01", "")));
        assert!(
            search
                .error()
                .is_some_and(|e| e.starts_with("The first date is not"))
        );
        assert!(search.search(with_dates("2026-02-01", "2026-01-31")));
        assert!(search.error().is_some_and(|e| e.contains("after the last")));
        assert!(!search.search(with_dates("2026-01-31", "2026-01-31")));
        assert_eq!(search.error(), None);
        assert!(
            search.search(SearchInputs::default()),
            "nothing to look for"
        );
    }

    #[test]
    fn inputs_become_a_filter() {
        let inputs = SearchInputs {
            query: " kyoto ".into(),
            camera: "sony".into(),
            min_rating: 4,
            media_kind: 2,
            time_trust: 1,
            include_offline: false,
            ..SearchInputs::default()
        };
        assert_eq!(inputs.filter_count(), 5);
        let filter = inputs.to_filter(UiLocale::En).expect("valid");
        assert_eq!(filter.text.as_deref(), Some("kyoto"));
        assert_eq!(filter.camera.as_deref(), Some("sony"));
        assert_eq!(filter.min_rating, Some(4));
        assert_eq!(filter.media_kind, Some(MediaKind::Video));
        assert_eq!(filter.min_time_source, Some(TimeSource::ExifLocalOnly));
        assert!(!filter.include_offline);
    }

    #[test]
    fn an_outdated_result_is_ignored() {
        let mut search = SearchController::new(UiLocale::En, None);
        let old = SearchOutcome {
            generation: search.latest.bump(),
            found: Some(vec![FileId(1)]),
        };
        let current = SearchOutcome {
            generation: search.latest.bump(),
            found: Some(vec![FileId(i64::MAX)]),
        };
        assert_eq!(search.finish(old), None);
        assert_eq!(search.finish(current), Some(vec![FileId(i64::MAX)]));
    }
}
