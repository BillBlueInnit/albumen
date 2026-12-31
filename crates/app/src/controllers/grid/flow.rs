//! How the photos get to their places when the grid becomes wider or narrower.
//!
//! What counts are the rows on the screen. Each one glides to the photos that it shows next, so
//! a photo that does not fit any more leaves at one side while it comes into the next row from
//! the other. Nothing jumps, and a movement can turn back at any time.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use super::layout::GridLayout;

/// A section, and a row in it. In the section that is looked at, rows are counted from the
/// photo that stays in place, because the ones above it can become more or fewer.
pub(super) type Row = (u32, i64);

/// Rows above and below the visible ones that take part.
const MARGIN: usize = 2;

/// Where a photo is, as x, y and size.
pub(super) type Place = [f64; 3];

/// Movements that can take over from each other before the first one is forgotten.
const DEPTH: usize = 6;

fn mix(from: Place, to: Place, share: f64) -> Place {
    [0, 1, 2].map(|i| from[i] + (to[i] - from[i]) * share)
}

/// One arrangement of the photos, as it is on the screen.
#[derive(Debug, Clone)]
pub(super) struct Shape {
    layout: GridLayout,
    origin_y: f64,
    scroll_y: f64,
    height: f64,
    /// The section with the photo that stays in place, and the row of that photo.
    anchor: Option<(u32, i64)>,
}

impl Shape {
    pub(super) fn new(
        layout: &GridLayout,
        (origin_y, scroll_y): (f64, f64),
        height: f64,
        anchor: usize,
    ) -> Self {
        let anchor = layout.item_rect(anchor);
        Self {
            layout: layout.clone(),
            origin_y,
            scroll_y,
            height,
            anchor: anchor.map(|rect| (rect.section_index, i64::from(rect.row_in_section))),
        }
    }

    /// The first row that counts in a section.
    fn base(&self, section: u32) -> i64 {
        self.anchor.map_or(
            0,
            |(anchored, row)| {
                if anchored == section { row } else { 0 }
            },
        )
    }

    pub(super) fn row_of(&self, item: usize) -> Option<Row> {
        let rect = self.layout.item_rect(item)?;
        let row = i64::from(rect.row_in_section) - self.base(rect.section_index);
        Some((rect.section_index, row))
    }

    /// Where a photo would be in a row, which goes on beyond both edges. Also for a row that
    /// this arrangement does not have, which would come right after.
    fn place(&self, (section, row): Row, item: usize) -> Option<Place> {
        let (items, y) = self.layout.section_grid(section)?;
        let row = (row + self.base(section)) as f64;
        let (stride, columns) = (self.layout.row_stride(), self.layout.columns() as f64);
        let column = item as f64 - items.start as f64 - row * columns;
        let padding = self.layout.padding_x();
        // Nothing may show in the space at the edges.
        let beyond = if column < 0. {
            -padding
        } else if column >= columns {
            padding
        } else {
            0.
        };
        let x = padding + column * stride + beyond;
        let y = y + row * stride - self.origin_y;
        Some([x, y, self.layout.tile_size()])
    }

    pub(super) fn header_y(&self, section: u32) -> Option<f64> {
        Some(self.layout.section_top(section)? - self.origin_y)
    }

    /// Sections whose date is on the screen and moves with the photos.
    fn headings(&self) -> impl Iterator<Item = u32> {
        let slice = self
            .layout
            .visible_slice(self.scroll_y, self.height, 0, true);
        slice.headers.into_iter().map(|h| h.section_index)
    }

    fn rows(&self) -> BTreeSet<Row> {
        let slice = self
            .layout
            .visible_slice(self.scroll_y, self.height, MARGIN, true);
        let rows = slice.tiles.iter().filter_map(|t| self.row_of(t.item_index));
        rows.collect()
    }

    fn width(&self) -> f64 {
        2. * self.layout.padding_x() + self.layout.columns() as f64 * self.layout.row_stride()
    }
}

/// A photo that does not stay in a row: where it is, and where it goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Leaving {
    pub item: usize,
    pub from: Place,
    pub to: Place,
}

#[derive(Debug)]
pub(super) struct Flow {
    /// The photo that stays in place.
    anchor: usize,
    before: Shape,
    after: Shape,
    /// Another movement that this one took over from, and how far that had come.
    last: Option<(Box<Self>, f64)>,
}

impl Flow {
    pub(super) fn new(
        anchor: usize,
        before: Shape,
        after: Shape,
        last: Option<(Self, f64)>,
    ) -> Self {
        let last = last.filter(|(last, _)| last.anchor == anchor && last.depth() < DEPTH);
        Self {
            anchor,
            before,
            after,
            last: last.map(|(last, share)| (Box::new(last), share)),
        }
    }

    fn depth(&self) -> usize {
        1 + self.last.as_ref().map_or(0, |(last, _)| last.depth())
    }

    fn rows(&self) -> BTreeSet<Row> {
        let mut rows = self.before.rows();
        rows.extend(self.after.rows());
        if let Some((last, _)) = &self.last {
            rows.extend(last.rows());
        }
        rows
    }

    fn width(&self) -> f64 {
        let last = self.last.as_ref().map_or(0., |(last, _)| last.width());
        self.before.width().max(self.after.width()).max(last)
    }

    /// The place of a photo in a row at the beginning.
    fn place(&self, row: Row, item: usize) -> Option<Place> {
        let to = self.before.place(row, item)?;
        Some(match &self.last {
            Some((last, share)) => mix(last.place(row, item)?, to, *share),
            None => to,
        })
    }

    pub(super) fn header_y(&self, section: u32) -> Option<f64> {
        let to = self.before.header_y(section)?;
        Some(match &self.last {
            Some((last, share)) => {
                let from = last.header_y(section)?;
                from + (to - from) * share
            }
            None => to,
        })
    }

    /// Dates that leave the screen with their photos, as the section and the way it goes. The
    /// new arrangement shows those in `staying` itself.
    pub(super) fn leaving_headings(&self, staying: impl Fn(u32) -> bool) -> Vec<(u32, [f64; 2])> {
        let mut sections: BTreeSet<u32> = self.before.headings().collect();
        let mut last = &self.last;
        while let Some((flow, _)) = last {
            sections.extend(flow.before.headings());
            last = &flow.last;
        }
        let way = |section| Some([self.header_y(section)?, self.after.header_y(section)?]);
        let leaving = sections.into_iter().filter(|&section| !staying(section));
        leaving
            .filter_map(|section| Some((section, way(section)?)))
            .collect()
    }

    /// Where a photo comes from that will be at its place in the new arrangement.
    pub(super) fn start(&self, item: usize) -> Option<Place> {
        self.place(self.after.row_of(item)?, item)
    }

    /// The photos that leave a row, or only pass through it.
    pub(super) fn leaving(&self, stays: impl Fn(usize) -> bool) -> Vec<Leaving> {
        let width = self.width();
        let mut leaving = Vec::new();
        for row in self.rows() {
            let Some((items, _)) = self.after.layout.section_grid(row.0) else {
                continue;
            };
            let way = |item: usize| Some((self.place(row, item)?, self.after.place(row, item)?));
            // From left to right, so everything before the first one that is seen on the way
            // can be left out.
            let is_beyond = |item: usize| {
                way(item).is_some_and(|(from, to)| from[0] + from[2] <= 0. && to[0] + to[2] <= 0.)
            };
            let (mut first, mut end) = (items.start, items.end);
            while first < end {
                let middle = first + (end - first) / 2;
                if is_beyond(middle) {
                    first = middle + 1;
                } else {
                    end = middle;
                }
            }
            for item in first..items.end {
                let Some((from, to)) = way(item) else {
                    break;
                };
                if from[0] >= width && to[0] >= width {
                    break;
                }
                if !(self.after.row_of(item) == Some(row) && stays(item)) {
                    leaving.push(Leaving { item, from, to });
                }
            }
        }
        leaving
    }
}

#[cfg(test)]
mod tests {
    use super::super::layout::{LayoutMetrics, SectionSpan};
    use super::*;

    const HEIGHT: f64 = 900.;

    fn shape(width: f64, anchor: usize) -> Shape {
        let spans =
            [(0, 0, 10), (1, 10, 33), (2, 43, 400)].map(|(index, first, count)| SectionSpan {
                section_index: index,
                first_item_index: first,
                item_count: count,
            });
        let mut layout = GridLayout::new();
        layout.rebuild(width, &spans, LayoutMetrics::default());
        let scroll = layout.item_rect(anchor).unwrap().doc_y - 40.;
        Shape::new(&layout, (scroll, scroll), HEIGHT, anchor)
    }

    /// Every photo that can be seen in a grid of this width, with its place, `share` of the way
    /// through.
    fn seen(flow: &Flow, share: f64, width: f64) -> Vec<(usize, Place)> {
        let slice = |s: &Shape| s.layout.visible_slice(s.scroll_y, HEIGHT, MARGIN, true);
        let staying: Vec<_> = slice(&flow.after).tiles;
        let mut seen: Vec<(usize, Place)> = staying
            .iter()
            .map(|t| {
                let to = [t.x, t.doc_y - flow.after.origin_y, t.size];
                (
                    t.item_index,
                    mix(flow.start(t.item_index).unwrap(), to, share),
                )
            })
            .collect();
        let stays = |item| staying.iter().any(|t| t.item_index == item);
        let leaving = flow.leaving(stays).into_iter();
        seen.extend(leaving.map(|l| (l.item, mix(l.from, l.to, share))));
        seen.retain(|(_, [x, y, size])| {
            *x + size > 1. && *x < width - 1. && *y + size > 1. && *y < HEIGHT - 1.
        });
        seen.sort_by(|a, b| a.partial_cmp(b).unwrap());
        seen
    }

    fn assert_same(a: &[(usize, Place)], b: &[(usize, Place)]) {
        for (item, place) in a {
            let is_there = b.iter().any(|(other, there)| {
                other == item && (0..3).all(|i| (place[i] - there[i]).abs() < 1.)
            });
            let there: Vec<_> = b.iter().filter(|(other, _)| other == item).collect();
            assert!(
                is_there,
                "{item} at {place:?} has jumped, it is at {there:?}"
            );
        }
    }

    #[test]
    fn it_begins_with_what_was_there_and_ends_with_what_comes() {
        for (from, to) in [(1400., 1200.), (1200., 1400.), (900., 1000.)] {
            for anchor in [0, 10, 150] {
                let (before, after) = (shape(from, anchor), shape(to, anchor));
                let still = |s: &Shape, width: f64| {
                    let flow = Flow::new(anchor, s.clone(), s.clone(), None);
                    seen(&flow, 1., width)
                };
                let (old, new) = (still(&before, from), still(&after, to));
                let flow = Flow::new(anchor, before, after, None);
                for (still, moving) in [(&old, seen(&flow, 0., from)), (&new, seen(&flow, 1., to))]
                {
                    assert_same(still, &moving);
                    assert_same(&moving, still);
                }
            }
        }
    }

    #[test]
    fn photos_in_a_row_keep_their_distance_on_the_way() {
        let flow = Flow::new(43, shape(1400., 43), shape(1200., 43), None);
        for share in [0.2, 0.5, 0.9] {
            let all = seen(&flow, share, 1400. - 200. * share);
            for (i, (item, a)) in all.iter().enumerate() {
                for (other, b) in &all[i + 1..] {
                    let apart = (a[0] - b[0]).abs().max((a[1] - b[1]).abs());
                    assert!(apart > a[2] - 1., "{item} and {other} overlap at {share}");
                }
            }
        }
    }

    #[test]
    fn turning_back_goes_on_from_where_everything_is() {
        let (wide, narrow) = (shape(1400., 60), shape(1150., 60));
        let there = Flow::new(60, wide.clone(), narrow.clone(), None);
        let halfway = seen(&there, 0.4, 1300.);
        let back = Flow::new(60, narrow, wide, Some((there, 0.4)));
        let turned = seen(&back, 0., 1300.);
        assert_same(&halfway, &turned);
        assert_same(&turned, &halfway);
    }

    /// A date that was on the screen stays above its photos until both have left.
    #[test]
    fn dates_leave_with_their_photos() {
        let mut left = 0;
        for (from, to) in [(1400., 700.), (700., 1400.), (1200., 1100.)] {
            for anchor in [0, 10, 40] {
                let (before, after) = (shape(from, anchor), shape(to, anchor));
                let staying: Vec<u32> = after.headings().collect();
                let was: Vec<_> = before.headings().map(|s| (s, before.header_y(s))).collect();
                let flow = Flow::new(anchor, before, after, None);
                let leaving = flow.leaving_headings(|section| staying.contains(&section));
                for (section, y) in was {
                    let way = leaving.iter().find(|(left, _)| *left == section);
                    assert_eq!(way.is_none(), staying.contains(&section), "{section}");
                    if let Some((_, [from, _])) = way {
                        assert_eq!(Some(*from), y);
                        left += 1;
                    }
                }
            }
        }
        assert!(left > 0, "none has left");
    }
}
