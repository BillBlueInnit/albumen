//! The timeline from further away: one picture for every year, or for every month.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use albumen_core_api::model::FileId;
use albumen_core_api::{COVER_GENERATION, CoreCommand, ThumbnailPixels, TimelineSection};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{AppShell, with_shell};
use crate::controllers::grid::image_from_pixels;
use crate::format::{format_item_count, format_month, format_year};
use crate::{AppWindow, PeriodCard, PeriodHeading, PeriodLevel, Periods};

/// The largest stored thumbnail has this shorter side.
const MAX_COVER_PX: f32 = 384.0;
const HEADING: f32 = 44.0;
/// Between the cards of a year and the name of the next one.
const YEAR_GAP: f32 = 16.0;
const BOTTOM: f32 = 24.0;

/// Neighbouring photos of the same year or month. `month` is 0 for a year.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Period {
    year: i16,
    month: u8,
    /// Position of the newest photo.
    first: usize,
    count: usize,
    /// Position of the photo that stands for all of them: the first one of the busiest day.
    cover: usize,
}

fn periods(sections: &[TimelineSection], by_month: bool) -> Vec<Period> {
    let mut found: Vec<Period> = Vec::new();
    let mut busiest = 0;
    for section in sections {
        let (first, count) = (
            section.first_item_index as usize,
            section.item_count as usize,
        );
        let month = if by_month { section.month } else { 0 };
        match found.last_mut() {
            Some(last) if (last.year, last.month) == (section.year, month) => {
                last.count += count;
                if count > busiest {
                    (busiest, last.cover) = (count, first);
                }
            }
            _ => {
                busiest = count;
                found.push(Period {
                    year: section.year,
                    month,
                    first,
                    count,
                    cover: first,
                });
            }
        }
    }
    found
}

/// Where the cards are, in logical pixels.
#[derive(Debug, Default, PartialEq)]
struct Overview {
    card: (f32, f32),
    columns: usize,
    cards: Vec<(f32, f32)>,
    /// Years, if the cards are months.
    headings: Vec<(i16, f32)>,
    height: f32,
}

impl Overview {
    fn new(periods: &[Period], by_month: bool, width: f32) -> Self {
        let narrow = width < 480.0;
        let pad = 20.0;
        let gap = if narrow { 8.0 } else { 12.0 };
        let (least, fewest, ratio) = if by_month {
            (190.0, 2, 0.75)
        } else {
            (300.0, 1, 0.62)
        };
        let room = (width - 2.0 * pad).max(120.0);
        let columns = (((room + gap) / (least + gap)) as usize).max(fewest);
        let card_width = ((room - gap * (columns - 1) as f32) / columns as f32).floor();
        let card = (card_width, (card_width * ratio).floor());

        let mut overview = Self {
            card,
            columns,
            ..Self::default()
        };
        let (mut y, mut column, mut year) = (8.0, 0, None);
        for period in periods {
            if by_month && year != Some(period.year) {
                if year.is_some() {
                    y += card.1 + YEAR_GAP;
                }
                overview.headings.push((period.year, y));
                y += HEADING;
                column = 0;
                year = Some(period.year);
            } else if column == columns {
                y += card.1 + gap;
                column = 0;
            }
            let x = pad + column as f32 * (card.0 + gap);
            overview.cards.push((x, y));
            column += 1;
        }
        overview.height = y + card.1 + BOTTOM;
        overview
    }

    /// Scroll position that shows a card, with the name of the year if it is close.
    fn position_of(&self, index: usize) -> f32 {
        let Some(&(_, y)) = self.cards.get(index) else {
            return 0.0;
        };
        let heading = self.headings.iter().rev().find(|(_, top)| *top < y);
        match heading {
            Some((_, top)) if y - top <= HEADING => *top,
            _ => y - 8.0,
        }
        .max(0.0)
    }

    /// Cards that touch the area between two scroll positions.
    fn between(&self, top: f32, bottom: f32) -> Range<usize> {
        let first = self.cards.partition_point(|(_, y)| y + self.card.1 < top);
        let end = self.cards.partition_point(|(_, y)| *y <= bottom);
        first..end.max(first)
    }

    /// The first card that is not above the view by more than half.
    fn first_at(&self, scroll: f32) -> usize {
        self.cards
            .partition_point(|(_, y)| y + self.card.1 / 2.0 < scroll)
    }
}

pub(super) struct PeriodView {
    size: Cell<(f32, f32)>,
    scroll: Cell<f32>,
    /// The user scrolled away from where the view was opened.
    moved: Cell<bool>,
    level: Cell<PeriodLevel>,
    periods: RefCell<Vec<Period>>,
    overview: RefCell<Overview>,
    /// The photo on each card.
    covers: RefCell<Vec<Option<FileId>>>,
    requested: RefCell<HashSet<FileId>>,
    cards: Rc<VecModel<PeriodCard>>,
}

impl Default for PeriodView {
    fn default() -> Self {
        Self {
            size: Cell::default(),
            scroll: Cell::default(),
            moved: Cell::default(),
            level: Cell::new(PeriodLevel::All),
            periods: RefCell::default(),
            overview: RefCell::default(),
            covers: RefCell::default(),
            requested: RefCell::default(),
            cards: Rc::default(),
        }
    }
}

impl AppShell {
    /// Shows the periods of the timeline, or lets go of their pictures with
    /// [`PeriodLevel::All`]. `sections` are those of the whole library.
    pub(super) fn show_periods(&self, level: PeriodLevel, sections: &[TimelineSection]) {
        let view = &self.periods;
        let before = view.level.replace(level);
        if level == PeriodLevel::All {
            if before != level {
                view.cards.clear();
                view.covers.take();
                view.requested.take();
                self.with_ui(|_, ui| ui.global::<Periods>().set_level(level));
            }
            return;
        }
        let known = view
            .periods
            .replace(periods(sections, level == PeriodLevel::Months));
        if before == level && *view.periods.borrow() == known {
            return;
        }
        let ids = self.grid.try_borrow().map(|grid| {
            let periods = view.periods.borrow();
            let covers = periods.iter().map(|period| grid.item_id(period.cover));
            covers.collect::<Vec<_>>()
        });
        view.covers.replace(ids.unwrap_or_default());
        view.requested.take();
        view.cards.clear();
        self.with_ui(|_, ui| {
            let state = ui.global::<Periods>();
            state.set_closer(before == PeriodLevel::Years);
            state.set_current(-1);
            state.set_level(level);
        });
        self.lay_out_periods();
    }

    /// Scrolls to the period with this month, or to the closest one before it.
    pub(super) fn go_to_period(&self, (year, month): (i16, u8)) {
        let view = &self.periods;
        let index = view.periods.borrow().partition_point(|period| {
            (period.year, period.month) > (year, if period.month == 0 { 0 } else { month })
        });
        let y = view.overview.borrow().position_of(index);
        view.scroll.set(y);
        view.moved.set(false);
        self.with_ui(|_, ui| {
            let state = ui.global::<Periods>();
            state.set_target_y(y);
            state.set_jumps(state.get_jumps().wrapping_add(1));
        });
        self.load_period_covers();
    }

    /// Year and month at the top of what is shown now.
    pub(super) fn visible_period(&self) -> Option<(i16, u8)> {
        let view = &self.periods;
        if view.level.get() == PeriodLevel::All {
            return self.grid.try_borrow().ok()?.visible_month();
        }
        let index = view.overview.borrow().first_at(view.scroll.get());
        let periods = view.periods.borrow();
        let period = periods.get(index).or_else(|| periods.last())?;
        // December, so that a year opens at its newest month.
        let month = if period.month == 0 { 12 } else { period.month };
        Some((period.year, month))
    }

    fn lay_out_periods(&self) {
        let view = &self.periods;
        let (width, _) = view.size.get();
        if view.level.get() == PeriodLevel::All || width <= 0.0 {
            return;
        }
        let by_month = view.level.get() == PeriodLevel::Months;
        let periods = view.periods.borrow();
        let overview = Overview::new(&periods, by_month, width);
        let known: Vec<PeriodCard> = view.cards.iter().collect();
        let cards: Vec<PeriodCard> = periods
            .iter()
            .zip(&overview.cards)
            .enumerate()
            .map(|(index, (period, &(x, y)))| PeriodCard {
                label: if by_month {
                    format_month(self.locale.get(), period.year, period.month)
                } else {
                    format_year(self.locale.get(), period.year)
                }
                .into(),
                count: format_item_count(
                    self.locale.get(),
                    u32::try_from(period.count).unwrap_or(u32::MAX),
                )
                .into(),
                x,
                y,
                ..known.get(index).cloned().unwrap_or_default()
            })
            .collect();
        if known.len() == cards.len() {
            for (row, card) in cards.into_iter().enumerate() {
                view.cards.set_row_data(row, card);
            }
        } else {
            view.cards.set_vec(cards);
        }
        let headings: Vec<PeriodHeading> = overview
            .headings
            .iter()
            .map(|&(year, y)| PeriodHeading {
                label: format_year(self.locale.get(), year).into(),
                y,
            })
            .collect();
        self.with_ui(|_, ui| {
            let state = ui.global::<Periods>();
            state.set_headings(ModelRc::new(VecModel::from(headings)));
            state.set_card_width(overview.card.0);
            state.set_card_height(overview.card.1);
            state.set_columns(i32::try_from(overview.columns).unwrap_or(1));
            state.set_content_height(overview.height);
        });
        drop(periods);
        view.overview.replace(overview);
        self.load_period_covers();
    }

    fn periods_resized(&self, width: f32, height: f32) {
        let view = &self.periods;
        let (before, _) = view.size.replace((width, height));
        if before == width {
            self.load_period_covers();
            return;
        }
        let at = (before > 0.0).then(|| self.visible_period()).flatten();
        self.lay_out_periods();
        if let Some(at) = at {
            self.go_to_period(at);
        }
    }

    /// Loads the pictures around the visible part and lets go of those far away.
    fn load_period_covers(&self) {
        let view = &self.periods;
        let (_, height) = view.size.get();
        let scroll = view.scroll.get();
        let overview = view.overview.borrow();
        let near = overview.between(scroll - height, scroll + 2.0 * height);
        let kept = overview.between(scroll - 2.5 * height, scroll + 3.5 * height);
        let covers = view.covers.borrow();
        let mut requested = view.requested.borrow_mut();
        let mut wanted = Vec::new();
        for (row, id) in covers.iter().enumerate() {
            let Some(id) = *id else { continue };
            if near.contains(&row) {
                if requested.insert(id) {
                    wanted.push(id);
                }
            } else if !kept.contains(&row)
                && requested.remove(&id)
                && let Some(card) = view.cards.row_data(row).filter(|card| card.has_cover)
            {
                let empty = PeriodCard {
                    has_cover: false,
                    cover: slint::Image::default(),
                    ..card
                };
                view.cards.set_row_data(row, empty);
            }
        }
        if wanted.is_empty() {
            return;
        }
        let scale = self
            .ui
            .upgrade()
            .map_or(1.0, |ui| ui.window().scale_factor());
        // Most photos are 4:3 and have to fill the card.
        let side = overview.card.1.max(overview.card.0 * 0.75) * scale;
        if let Ok(grid) = self.grid.try_borrow() {
            grid.send(CoreCommand::LoadPictures {
                items: wanted,
                px: side.min(MAX_COVER_PX).ceil() as u16,
                generation: COVER_GENERATION,
            });
        }
    }

    /// Takes a picture that belongs to a period. Returns whether periods are shown at all.
    pub(super) fn period_cover_loaded(&self, pixels: &ThumbnailPixels) -> bool {
        let view = &self.periods;
        if view.level.get() == PeriodLevel::All {
            return false;
        }
        let row = view
            .covers
            .borrow()
            .iter()
            .position(|cover| *cover == Some(pixels.item_id));
        let wanted = view.requested.borrow().contains(&pixels.item_id);
        if let Some(row) = row.filter(|_| wanted)
            && let Some(card) = view.cards.row_data(row)
            && let Some(cover) = image_from_pixels(pixels)
        {
            let card = PeriodCard {
                has_cover: true,
                cover,
                ..card
            };
            view.cards.set_row_data(row, card);
        }
        true
    }

    /// Changes the level around what is visible now.
    fn choose_level(&self, level: PeriodLevel) {
        let at = self.visible_period();
        let first = self.periods.moved.get().then(|| {
            let index = self
                .periods
                .overview
                .borrow()
                .first_at(self.periods.scroll.get());
            let periods = self.periods.periods.borrow();
            periods.get(index).map(|period| period.first)
        });
        self.open_level(level, at);
        // Without scrolling, the photos are where they were before.
        if let Some(first) = first.flatten().filter(|_| level == PeriodLevel::All) {
            self.show_photos_from(first);
        }
    }

    fn show_photos_from(&self, first: usize) {
        self.periods.moved.set(false);
        if let Ok(mut grid) = self.grid.try_borrow_mut() {
            grid.show_from(first);
        }
    }

    fn open_period(&self, index: i32) {
        let period = usize::try_from(index)
            .ok()
            .and_then(|index| self.periods.periods.borrow().get(index).copied());
        let Some(period) = period else {
            return;
        };
        if self.periods.level.get() == PeriodLevel::Years {
            self.open_level(PeriodLevel::Months, Some((period.year, 12)));
        } else {
            self.open_level(PeriodLevel::All, None);
            self.show_photos_from(period.first);
        }
    }
}

pub(super) fn wire(ui: &AppWindow) {
    let state = ui.global::<Periods>();
    with_shell(|shell| state.set_cards(ModelRc::from(shell.periods.cards.clone())));
    state.on_choose(|level| with_shell(|shell| shell.choose_level(level)));
    state.on_open(|index| with_shell(|shell| shell.open_period(index)));
    state.on_resized(|width, height| with_shell(|shell| shell.periods_resized(width, height)));
    state.on_scrolled(|y| {
        with_shell(|shell| {
            let before = shell.periods.scroll.replace(y);
            if (before - y).abs() > 1.0 {
                shell.periods.moved.set(true);
            }
            shell.load_period_covers();
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Days as `(year, month, day, photos)`, the newest first.
    fn timeline(days: &[(i16, u8, u8, u32)]) -> Vec<TimelineSection> {
        let mut first_item_index = 0;
        let sections = days.iter().zip(0..);
        sections
            .map(|(&(year, month, day, item_count), section_index)| {
                let section = TimelineSection {
                    section_index,
                    year,
                    month,
                    day,
                    first_item_index,
                    item_count,
                };
                first_item_index += item_count;
                section
            })
            .collect()
    }

    #[test]
    fn days_become_months_and_years() {
        let days = timeline(&[
            (2024, 5, 3, 2),
            (2024, 5, 1, 7),
            (2024, 1, 9, 1),
            (2023, 5, 2, 4),
        ]);
        let of = |by_month| {
            let found = periods(&days, by_month).into_iter();
            found
                .map(|p| (p.year, p.month, p.first, p.count, p.cover))
                .collect::<Vec<_>>()
        };
        // The day with most photos gives the picture.
        assert_eq!(of(false), [(2024, 0, 0, 10, 2), (2023, 0, 10, 4, 10)]);
        assert_eq!(
            of(true),
            [(2024, 5, 0, 9, 2), (2024, 1, 9, 1, 9), (2023, 5, 10, 4, 10)]
        );
        assert!(periods(&[], true).is_empty());
    }

    #[test]
    fn cards_stay_inside_and_never_overlap() {
        let days: Vec<_> = (0..40)
            .map(|n| (2024 - n / 9, 12 - (n % 9) as u8, 1, 3))
            .collect();
        for by_month in [false, true] {
            let found = periods(&timeline(&days), by_month);
            for width in [312.0, 480.0, 593.0, 912.0, 1500.0, 3800.0] {
                let overview = Overview::new(&found, by_month, width);
                assert_eq!(overview.cards.len(), found.len());
                let (w, h) = overview.card;
                for (index, &(x, y)) in overview.cards.iter().enumerate() {
                    assert!(x >= 0.0 && x + w <= width, "{x} + {w} in {width}");
                    assert!(y + h <= overview.height);
                    if let Some(&(next_x, next_y)) = overview.cards.get(index + 1) {
                        assert!(next_x >= x + w || next_y >= y + h);
                    }
                }
                let years = if by_month { 5 } else { 0 };
                assert_eq!(overview.headings.len(), years);
            }
        }
    }

    #[test]
    fn a_position_leads_back_to_its_card() {
        let days: Vec<_> = (0..60)
            .map(|n| (2024 - n / 12, 12 - (n % 12) as u8, 1, 3))
            .collect();
        let found = periods(&timeline(&days), true);
        let overview = Overview::new(&found, true, 900.0);
        for index in (0..found.len()).step_by(overview.columns) {
            let scroll = overview.position_of(index);
            let shown = overview.between(scroll, scroll + 400.0);
            assert!(shown.contains(&index), "{index} in {shown:?}");
            assert!(overview.first_at(scroll) <= index);
        }
        // The first month of a year comes with the name of the year.
        assert_eq!(overview.position_of(12), overview.headings[1].1);
        assert_eq!(overview.position_of(10_000), 0.0);
    }
}
