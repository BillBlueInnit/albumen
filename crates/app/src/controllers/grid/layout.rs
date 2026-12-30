//! Pure-Rust `f64` layout engine for the virtualized 2D thumbnail grid.
//!
//! All document-space coordinates (`y_start`, `grid_y_start`, `grid_y_end`,
//! `y_end`, `total_height`, `scroll_y`) stay in `f64` because 100,000 items at
//! 2–3 columns exceed 8–10M logical pixels, where `f32` loses sub-pixel
//! precision. The UI receives viewport-relative `f32` positions only.
#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::ops::Range;

/// Layout metrics fed from `Theme` / `Metrics` (defaulting to Win11 Fluent 2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LayoutMetrics {
    pub min_tile_px: f64,
    pub tile_gap: f64,
    pub padding_x: f64,
    pub section_header_height: f64,
    pub section_spacing_bottom: f64,
    /// Physical pixels per logical one. Tiles are a whole number of physical pixels, so
    /// photos are drawn without scaling.
    pub scale_factor: f64,
}

impl Default for LayoutMetrics {
    fn default() -> Self {
        Self {
            min_tile_px: 160.0,
            tile_gap: 4.0,
            padding_x: 16.0,
            section_header_height: 40.0,
            section_spacing_bottom: 12.0,
            scale_factor: 1.0,
        }
    }
}

/// Minimal section input decoupled from `albumen-core-api` structs so layout
/// math can be unit-tested standalone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SectionSpan {
    pub section_index: u32,
    pub first_item_index: u32,
    pub item_count: u32,
}

/// Precomputed vertical bounds for one Year/Month/Day section.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SectionLayout {
    pub section_index: u32,
    pub first_item_index: u32,
    pub item_count: u32,
    pub rows: u32,
    pub y_start: f64,
    pub grid_y_start: f64,
    /// Bottom edge of the last tile row (excludes `section_spacing_bottom`).
    pub grid_y_end: f64,
    /// Bottom edge including `section_spacing_bottom`.
    pub y_end: f64,
}

/// Document-space square bounds for a single item.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ItemRect {
    pub section_index: u32,
    pub x: f64,
    pub doc_y: f64,
    pub size: f64,
    pub row_in_section: u32,
    pub col: usize,
}

/// Visible section header placement in document space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VisibleHeader {
    pub section_index: u32,
    pub doc_y: f64,
    pub height: f64,
}

/// Active sticky section header placement relative to the viewport top (`<= 0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StickyHeader {
    pub section_index: u32,
    pub viewport_y: f64,
}

/// Visible tile placement in document space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TilePlacement {
    pub item_index: usize,
    pub section_index: u32,
    pub x: f64,
    pub doc_y: f64,
    pub size: f64,
}

/// Computed visible window for one scroll position.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VisibleSlice {
    pub headers: Vec<VisibleHeader>,
    pub sticky_header: Option<StickyHeader>,
    pub tiles: Vec<TilePlacement>,
    /// Contiguous `[start, count)` covering all tiles in `tiles` (for paged core queries).
    pub item_range: Option<(usize, usize)>,
    /// Contiguous `[start, count)` covering ~1 viewport ahead in scroll direction.
    pub prefetch_range: Option<(usize, usize)>,
}

/// Keep the same photo just under the sticky header during a sequence of
/// reflows. A fractional offset covers changes in both row count and tile size.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScrollAnchor {
    pub(crate) item: usize,
    row_fraction: f64,
}

impl ScrollAnchor {
    /// The same place in the view for an item that has another position now.
    pub(crate) fn moved_to(self, item: usize) -> Self {
        Self { item, ..self }
    }
}

/// Virtualized 2D section-grouped square grid layout.
#[derive(Debug, Clone, Default)]
pub(crate) struct GridLayout {
    metrics: LayoutMetrics,
    columns: usize,
    tile_size: f64,
    row_stride: f64,
    total_height: f64,
    item_count: usize,
    sections: Vec<SectionLayout>,
}

impl GridLayout {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn metrics(&self) -> LayoutMetrics {
        self.metrics
    }

    pub(crate) fn columns(&self) -> usize {
        self.columns
    }

    pub(crate) fn tile_size(&self) -> f64 {
        self.tile_size
    }

    /// From one row or column to the next.
    pub(crate) fn row_stride(&self) -> f64 {
        self.row_stride
    }

    pub(crate) fn padding_x(&self) -> f64 {
        self.metrics.padding_x.max(0.0)
    }

    fn section(&self, section_index: u32) -> Option<&SectionLayout> {
        let sections = &self.sections;
        let at = sections.binary_search_by_key(&section_index, |s| s.section_index);
        sections.get(at.ok()?)
    }

    /// The items of a section, and where its first row begins.
    pub(crate) fn section_grid(&self, section_index: u32) -> Option<(Range<usize>, f64)> {
        let section = self.section(section_index)?;
        let first = section.first_item_index as usize;
        let items = first..first + section.item_count as usize;
        Some((items, section.grid_y_start))
    }

    /// Where the date of a section is.
    pub(crate) fn section_top(&self, section_index: u32) -> Option<f64> {
        Some(self.section(section_index)?.y_start)
    }

    pub(crate) fn total_height(&self) -> f64 {
        self.total_height
    }

    pub(crate) fn item_count(&self) -> usize {
        self.item_count
    }

    pub(crate) fn anchor_at(&self, scroll_y: f64) -> Option<ScrollAnchor> {
        let y = scroll_y + self.metrics.section_header_height;
        let section = self.section_for_y(y)?;
        let row = ((y - section.grid_y_start) / self.row_stride)
            .floor()
            .clamp(0., f64::from(section.rows - 1)) as usize;
        let item = section.first_item_index as usize + row * self.columns;
        Some(ScrollAnchor {
            item,
            row_fraction: (y - self.item_rect(item)?.doc_y) / self.row_stride,
        })
    }

    pub(crate) fn restore_anchor(&self, anchor: ScrollAnchor, height: f64) -> f64 {
        let Some(rect) = self.item_rect(anchor.item) else {
            return 0.;
        };
        let target =
            rect.doc_y + anchor.row_fraction * self.row_stride - self.metrics.section_header_height;
        self.clamp_scroll(target, height)
    }

    #[cfg(test)]
    pub(crate) fn sections(&self) -> &[SectionLayout] {
        &self.sections
    }

    /// Computes column count and square tile size for a viewport width.
    pub(crate) fn compute_columns_and_tile_size(
        viewport_width: f64,
        metrics: LayoutMetrics,
    ) -> (usize, f64) {
        let min_tile = metrics.min_tile_px.max(32.0);
        let gap = metrics.tile_gap.max(0.0);
        let usable_w = if viewport_width.is_finite() {
            (viewport_width - 2.0 * metrics.padding_x.max(0.0)).max(min_tile)
        } else {
            min_tile
        };
        let columns = ((usable_w + gap) / (min_tile + gap)).floor().max(1.0) as usize;
        let tile_size =
            ((usable_w - gap * (columns.saturating_sub(1)) as f64) / columns as f64).max(32.0);
        let tile_size = (tile_size * metrics.scale_factor).floor() / metrics.scale_factor;
        (columns, tile_size)
    }

    /// Rebuilds the compact section layout index.
    pub(crate) fn rebuild(
        &mut self,
        viewport_width: f64,
        spans: &[SectionSpan],
        metrics: LayoutMetrics,
    ) {
        let (columns, tile_size) = Self::compute_columns_and_tile_size(viewport_width, metrics);
        let gap = metrics.tile_gap.max(0.0);
        let row_stride = tile_size + gap;
        let header_h = metrics.section_header_height.max(0.0);
        let bottom_gap = metrics.section_spacing_bottom.max(0.0);

        self.metrics = metrics;
        self.columns = columns;
        self.tile_size = tile_size;
        self.row_stride = row_stride;
        self.sections.clear();
        self.sections.reserve(spans.len());

        let mut cursor_y = 0.0_f64;
        let mut total_items = 0_usize;

        for span in spans {
            if span.item_count == 0 {
                continue;
            }
            let rows = (span.item_count as usize).div_ceil(columns) as u32;
            let grid_y_start = cursor_y + header_h;
            let grid_height = (rows as f64) * row_stride - gap;
            let grid_y_end = grid_y_start + grid_height.max(0.0);
            let y_end = grid_y_end + bottom_gap;

            self.sections.push(SectionLayout {
                section_index: span.section_index,
                first_item_index: span.first_item_index,
                item_count: span.item_count,
                rows,
                y_start: cursor_y,
                grid_y_start,
                grid_y_end,
                y_end,
            });
            cursor_y = y_end;
            let end_idx = (span.first_item_index as usize).saturating_add(span.item_count as usize);
            total_items = total_items.max(end_idx);
        }

        self.total_height = cursor_y;
        self.item_count = total_items;
    }

    pub(crate) fn max_scroll(&self, viewport_height: f64) -> f64 {
        let vh = if viewport_height.is_finite() {
            viewport_height.max(0.0)
        } else {
            0.0
        };
        (self.total_height - vh).max(0.0)
    }

    pub(crate) fn clamp_scroll(&self, scroll_y: f64, viewport_height: f64) -> f64 {
        if !scroll_y.is_finite() {
            return 0.0;
        }
        scroll_y.clamp(0.0, self.max_scroll(viewport_height))
    }

    /// Finds the section covering document coordinate `y` (`y_end > y`).
    pub(crate) fn section_for_y(&self, y: f64) -> Option<&SectionLayout> {
        if self.sections.is_empty() {
            return None;
        }
        let target = if y.is_finite() { y.max(0.0) } else { 0.0 };
        let idx = self.sections.partition_point(|s| s.y_end <= target);
        self.sections.get(idx).or_else(|| self.sections.last())
    }

    /// Finds the section owning `item_index`.
    pub(crate) fn section_for_item(&self, item_index: usize) -> Option<&SectionLayout> {
        let idx = self.sections.binary_search_by(|s| {
            let start = s.first_item_index as usize;
            let end = start.saturating_add(s.item_count as usize);
            if item_index < start {
                Ordering::Greater
            } else if item_index >= end {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        });
        idx.ok().and_then(|i| self.sections.get(i))
    }

    /// The item at a place in the document, which can also be a gap or a date.
    pub(crate) fn item_at(&self, x: f64, doc_y: f64) -> Option<usize> {
        let section = self.section_for_y(doc_y)?;
        let cell = |along: f64| {
            let at = (along / self.row_stride).floor();
            (at >= 0.0 && along - at * self.row_stride < self.tile_size).then_some(at as usize)
        };
        let column = cell(x - self.padding_x()).filter(|&column| column < self.columns)?;
        let item = cell(doc_y - section.grid_y_start)? * self.columns + column;
        (item < section.item_count as usize).then(|| section.first_item_index as usize + item)
    }

    /// Computes document-space square bounds for `item_index`.
    pub(crate) fn item_rect(&self, item_index: usize) -> Option<ItemRect> {
        let section = self.section_for_item(item_index)?;
        let cols = self.columns.max(1);
        let local = item_index - section.first_item_index as usize;
        let row = local / cols;
        let col = local % cols;
        let x = self.metrics.padding_x + (col as f64) * self.row_stride;
        let doc_y = section.grid_y_start + (row as f64) * self.row_stride;
        Some(ItemRect {
            section_index: section.section_index,
            x,
            doc_y,
            size: self.tile_size,
            row_in_section: row as u32,
            col,
        })
    }

    /// Computes the visible tiles, headers, sticky header offset, and prefetch
    /// item range for `scroll_y` (`scroll_forward = true` prefetches downward).
    pub(crate) fn visible_slice(
        &self,
        scroll_y: f64,
        viewport_height: f64,
        overscan_rows: usize,
        scroll_forward: bool,
    ) -> VisibleSlice {
        if self.sections.is_empty() || viewport_height <= 0.0 || !viewport_height.is_finite() {
            return VisibleSlice {
                headers: Vec::new(),
                sticky_header: None,
                tiles: Vec::new(),
                item_range: None,
                prefetch_range: None,
            };
        }

        let scroll_y = self.clamp_scroll(scroll_y, viewport_height);
        let view_bottom = scroll_y + viewport_height;
        let overscan_px = (overscan_rows as f64) * self.row_stride;
        let tile_top = (scroll_y - overscan_px).max(0.0);
        let tile_bottom = (view_bottom + overscan_px).min(self.total_height);

        let cols = self.columns.max(1);
        let header_h = self.metrics.section_header_height.max(0.0);
        let pad_x = self.metrics.padding_x.max(0.0);

        // Sticky header matches the section straddling `scroll_y`.
        let top_idx = self.sections.partition_point(|s| s.y_end <= scroll_y);
        let sticky_header = self.sections.get(top_idx).map(|s| {
            let remaining = s.grid_y_end - scroll_y;
            let viewport_y = if remaining < header_h {
                remaining - header_h
            } else {
                0.0
            };
            StickyHeader {
                section_index: s.section_index,
                viewport_y: viewport_y.min(0.0),
            }
        });
        let sticky_sec_idx = sticky_header.map(|h| h.section_index);

        let mut headers = Vec::new();
        let mut tiles = Vec::new();
        let mut min_item = usize::MAX;
        let mut max_item_excl = 0_usize;

        let first_sec = self.sections.partition_point(|s| s.y_end <= tile_top);
        for sec in &self.sections[first_sec..] {
            if sec.y_start >= tile_bottom {
                break;
            }
            // In-flow headers inside viewport, excluding the section currently
            // rendered by the sticky header to avoid double-drawing text.
            if sticky_sec_idx != Some(sec.section_index)
                && sec.grid_y_start > scroll_y
                && sec.y_start < view_bottom
            {
                headers.push(VisibleHeader {
                    section_index: sec.section_index,
                    doc_y: sec.y_start,
                    height: header_h,
                });
            }

            if sec.grid_y_end <= tile_top || sec.grid_y_start >= tile_bottom {
                continue;
            }
            let rel_top = (tile_top - sec.grid_y_start).max(0.0);
            let rel_bot = (tile_bottom - sec.grid_y_start).max(0.0);
            let first_row = (rel_top / self.row_stride).floor() as u32;
            let last_row_excl = ((rel_bot / self.row_stride).ceil() as u32).min(sec.rows);

            for row in first_row..last_row_excl {
                let row_y = sec.grid_y_start + (row as f64) * self.row_stride;
                let row_start = (row as usize) * cols;
                let row_end = (row_start + cols).min(sec.item_count as usize);
                for local in row_start..row_end {
                    let col = local - row_start;
                    let item_index = sec.first_item_index as usize + local;
                    min_item = min_item.min(item_index);
                    max_item_excl = max_item_excl.max(item_index + 1);
                    tiles.push(TilePlacement {
                        item_index,
                        section_index: sec.section_index,
                        x: pad_x + (col as f64) * self.row_stride,
                        doc_y: row_y,
                        size: self.tile_size,
                    });
                }
            }
        }

        let item_range = if min_item < max_item_excl {
            Some((min_item, max_item_excl - min_item))
        } else {
            None
        };

        let prefetch_range = if scroll_forward {
            self.item_range_in_band(
                tile_bottom,
                (tile_bottom + viewport_height).min(self.total_height),
            )
        } else {
            self.item_range_in_band((tile_top - viewport_height).max(0.0), tile_top)
        };

        VisibleSlice {
            headers,
            sticky_header,
            tiles,
            item_range,
            prefetch_range,
        }
    }

    fn item_range_in_band(&self, band_top: f64, band_bottom: f64) -> Option<(usize, usize)> {
        if band_bottom <= band_top || self.sections.is_empty() {
            return None;
        }
        let cols = self.columns.max(1);
        let first_sec = self.sections.partition_point(|s| s.y_end <= band_top);
        let mut min_item = usize::MAX;
        let mut max_item_excl = 0_usize;

        for sec in &self.sections[first_sec..] {
            if sec.y_start >= band_bottom {
                break;
            }
            if sec.grid_y_end <= band_top || sec.grid_y_start >= band_bottom {
                continue;
            }
            let rel_top = (band_top - sec.grid_y_start).max(0.0);
            let rel_bot = (band_bottom - sec.grid_y_start).max(0.0);
            let first_row = (rel_top / self.row_stride).floor() as u32;
            let last_row_excl = ((rel_bot / self.row_stride).ceil() as u32).min(sec.rows);
            if first_row >= last_row_excl {
                continue;
            }
            let start_local = (first_row as usize) * cols;
            let end_local = ((last_row_excl as usize) * cols).min(sec.item_count as usize);
            min_item = min_item.min(sec.first_item_index as usize + start_local);
            max_item_excl = max_item_excl.max(sec.first_item_index as usize + end_local);
        }

        if min_item < max_item_excl {
            Some((min_item, max_item_excl - min_item))
        } else {
            None
        }
    }

    /// Computes a new `scroll_y` that reveals `item_index`, reserving top space
    /// for the sticky section header.
    pub(crate) fn scroll_into_view(
        &self,
        item_index: usize,
        current_scroll_y: f64,
        viewport_height: f64,
    ) -> f64 {
        let Some(rect) = self.item_rect(item_index) else {
            return self.clamp_scroll(current_scroll_y, viewport_height);
        };
        let safe_top = current_scroll_y + self.metrics.section_header_height;
        let view_bottom = current_scroll_y + viewport_height;
        let item_bottom = rect.doc_y + rect.size;

        let target = if rect.doc_y < safe_top {
            rect.doc_y - self.metrics.section_header_height
        } else if item_bottom > view_bottom {
            item_bottom - viewport_height + self.metrics.tile_gap.max(0.0)
        } else {
            current_scroll_y
        };
        self.clamp_scroll(target, viewport_height)
    }

    /// Section-aware keyboard focus movement. Horizontal deltas walk linearly
    /// across sections; vertical deltas preserve column while clamping to the
    /// last item of a shorter destination section.
    pub(crate) fn move_focus(&self, current_index: usize, delta_col: i32, delta_row: i32) -> usize {
        if self.item_count == 0 {
            return 0;
        }
        let max_idx = self.item_count - 1;
        let mut idx = current_index.min(max_idx);

        if delta_col != 0 {
            let next = (idx as i64) + (delta_col as i64);
            idx = next.clamp(0, max_idx as i64) as usize;
        }

        if delta_row != 0 {
            let steps = delta_row.unsigned_abs();
            let downward = delta_row > 0;
            for _ in 0..steps {
                let Some(next) = self.step_row(idx, downward) else {
                    break;
                };
                idx = next;
            }
        }
        idx
    }

    /// Moves focus by roughly one viewport height in `direction` (`-1` or `1`).
    pub(crate) fn page_focus(
        &self,
        current_index: usize,
        direction: i32,
        viewport_height: f64,
    ) -> usize {
        if direction == 0 || self.row_stride <= 0.0 {
            return current_index.min(self.item_count.saturating_sub(1));
        }
        let usable_h = (viewport_height - self.metrics.section_header_height).max(self.row_stride);
        let rows_per_page = (usable_h / self.row_stride).floor().max(1.0) as i32;
        self.move_focus(current_index, 0, direction.signum() * rows_per_page)
    }

    fn step_row(&self, idx: usize, downward: bool) -> Option<usize> {
        let sec_pos = self
            .sections
            .binary_search_by(|s| {
                let start = s.first_item_index as usize;
                let end = start.saturating_add(s.item_count as usize);
                if idx < start {
                    Ordering::Greater
                } else if idx >= end {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            })
            .ok()?;
        let sec = &self.sections[sec_pos];
        let cols = self.columns.max(1);
        let local = idx - sec.first_item_index as usize;
        let row = local / cols;
        let col = local % cols;

        if downward {
            if row + 1 < sec.rows as usize {
                let target_local = ((row + 1) * cols + col).min(sec.item_count as usize - 1);
                Some(sec.first_item_index as usize + target_local)
            } else {
                let next_sec = self.sections.get(sec_pos + 1)?;
                let target_local = col.min(next_sec.item_count as usize - 1);
                Some(next_sec.first_item_index as usize + target_local)
            }
        } else if row > 0 {
            Some(sec.first_item_index as usize + (row - 1) * cols + col)
        } else {
            let prev_sec = self.sections.get(sec_pos.checked_sub(1)?)?;
            let last_row = prev_sec.rows as usize - 1;
            let target_local = (last_row * cols + col).min(prev_sec.item_count as usize - 1);
            Some(prev_sec.first_item_index as usize + target_local)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spans() -> Vec<SectionSpan> {
        vec![
            SectionSpan {
                section_index: 0,
                first_item_index: 0,
                item_count: 5,
            },
            SectionSpan {
                section_index: 1,
                first_item_index: 5,
                item_count: 2,
            },
            SectionSpan {
                section_index: 2,
                first_item_index: 7,
                item_count: 10,
            },
        ]
    }

    #[test]
    fn reflow_preserves_photo_across_column_and_density_changes() {
        let mut layout = GridLayout::new();
        let spans = [SectionSpan {
            section_index: 0,
            first_item_index: 0,
            item_count: 100_000,
        }];
        assert!(layout.anchor_at(0.).is_none());
        layout.rebuild(1120., &spans, LayoutMetrics::default());
        let anchor = layout.anchor_at(425_123.).expect("visible photo");
        for width in [640., 360., 820., 1080., 1120.] {
            layout.rebuild(width, &spans, LayoutMetrics::default());
            let scroll_y = layout.restore_anchor(anchor, 400.);
            let photo = layout.item_rect(anchor.item).expect("same photo");
            let header = layout.metrics.section_header_height;
            assert!(photo.doc_y <= scroll_y + header);
            assert!(photo.doc_y + photo.size > scroll_y + header);
            if width == 1120. {
                assert!((scroll_y - 425_123.).abs() < 0.01);
            }
        }
    }

    #[test]
    fn columns_resize_and_narrow_clamp() {
        let m = LayoutMetrics::default();
        let (cols_narrow, size_narrow) = GridLayout::compute_columns_and_tile_size(80.0, m);
        assert_eq!(cols_narrow, 1);
        assert!((size_narrow - 160.0).abs() < 1e-6);

        let (cols_wide, size_wide) = GridLayout::compute_columns_and_tile_size(1200.0, m);
        assert!(cols_wide >= 6);
        assert!(size_wide >= 160.0);
        let spanned = cols_wide as f64 * size_wide + (cols_wide - 1) as f64 * m.tile_gap;
        // Whole pixels leave less than one of them per column at the right edge.
        let unused = 1200.0 - 2.0 * m.padding_x - spanned;
        assert!((0.0..cols_wide as f64).contains(&unused), "{unused}");
    }

    #[test]
    fn sticky_header_pushes_up_before_next_section() {
        let mut layout = GridLayout::new();
        // Force 4 columns: width = 32*2 + 4*160 + 3*4 = 716 -> 4 cols @ 160px
        layout.rebuild(716.0, &sample_spans(), LayoutMetrics::default());
        assert_eq!(layout.columns(), 4);

        let s0 = layout.sections()[0];
        // When well inside section 0, sticky header sits at y = 0.
        let slice_top = layout.visible_slice(10.0, 500.0, 1, true);
        let sticky_top = slice_top.sticky_header.unwrap();
        assert_eq!(sticky_top.section_index, 0);
        assert_eq!(sticky_top.viewport_y, 0.0);

        // When only 15px of section 0's grid remain, sticky header shifts up by -25px.
        let scroll_push = s0.grid_y_end - 15.0;
        let slice_push = layout.visible_slice(scroll_push, 500.0, 0, true);
        let sticky_push = slice_push.sticky_header.unwrap();
        assert_eq!(sticky_push.section_index, 0);
        assert!((sticky_push.viewport_y - (-25.0)).abs() < 1e-6);
        // Section 0's in-flow header must not also be emitted.
        assert!(slice_push.headers.iter().all(|h| h.section_index != 0));
    }

    #[test]
    fn move_focus_crosses_sections_preserving_column() {
        let mut layout = GridLayout::new();
        layout.rebuild(716.0, &sample_spans(), LayoutMetrics::default());
        assert_eq!(layout.columns(), 4);

        // Section 0 has 5 items: row 0 = [0,1,2,3], row 1 = [4]
        // Down from col 2 (item 2) clamps to item 4 in row 1.
        assert_eq!(layout.move_focus(2, 0, 1), 4);
        // Down from item 4 (row 1, col 0) enters section 1 item 5.
        assert_eq!(layout.move_focus(4, 0, 1), 5);
        // Down from item 6 (sec 1, col 1) enters section 2 col 1 (item 8).
        assert_eq!(layout.move_focus(6, 0, 1), 8);
        // Up from item 10 (sec 2, row 0, col 3) clamps to sec 1 last item (6).
        assert_eq!(layout.move_focus(10, 0, -1), 6);
        // Right from last item of sec 0 wraps linearly into sec 1.
        assert_eq!(layout.move_focus(4, 1, 0), 5);
    }

    #[test]
    fn scroll_into_view_clears_sticky_header() {
        let mut layout = GridLayout::new();
        layout.rebuild(716.0, &sample_spans(), LayoutMetrics::default());
        let rect = layout.item_rect(7).unwrap();
        // Start scrolled slightly below rect.doc_y so the sticky header would cover it.
        let scroll = layout.scroll_into_view(7, rect.doc_y - 10.0, 600.0);
        assert!(scroll + layout.metrics().section_header_height <= rect.doc_y + 1e-6);
    }

    #[test]
    fn hundred_k_two_column_f64_precision() {
        let mut spans = Vec::with_capacity(2000);
        for s in 0..2000_u32 {
            spans.push(SectionSpan {
                section_index: s,
                first_item_index: s * 50,
                item_count: 50,
            });
        }
        let mut layout = GridLayout::new();
        // 2 columns: 32 + 2*160 + 4 = 356
        layout.rebuild(356.0, &spans, LayoutMetrics::default());
        assert_eq!(layout.columns(), 2);
        assert_eq!(layout.item_count(), 100_000);
        assert!(layout.total_height() > 8_000_000.0);

        let last_scroll = layout.max_scroll(800.0);
        let slice = layout.visible_slice(last_scroll, 800.0, 1, false);
        assert!(!slice.tiles.is_empty());
        assert!(slice.tiles.last().unwrap().item_index == 99_999);
        // Viewport-relative positions remain crisp small floats.
        for tile in &slice.tiles {
            let rel_y = (tile.doc_y - last_scroll) as f32;
            assert!(rel_y > -600.0 && rel_y < 1400.0);
        }
        assert!(slice.prefetch_range.is_some());
    }

    #[test]
    fn empty_layout_is_safe() {
        let mut layout = GridLayout::new();
        layout.rebuild(1000.0, &[], LayoutMetrics::default());
        assert_eq!(layout.total_height(), 0.0);
        assert_eq!(layout.max_scroll(800.0), 0.0);
        assert_eq!(layout.move_focus(5, 1, 1), 0);
        assert!(layout.visible_slice(0.0, 800.0, 1, true).tiles.is_empty());
    }

    #[test]
    fn single_item_and_empty_spans_skipped() {
        let spans = [
            SectionSpan {
                section_index: 0,
                first_item_index: 0,
                item_count: 0,
            },
            SectionSpan {
                section_index: 1,
                first_item_index: 0,
                item_count: 1,
            },
        ];
        let mut layout = GridLayout::new();
        layout.rebuild(800.0, &spans, LayoutMetrics::default());
        assert_eq!(layout.item_count(), 1);
        assert_eq!(layout.sections().len(), 1);
        assert_eq!(layout.sections()[0].section_index, 1);
        let slice = layout.visible_slice(0.0, 800.0, 1, true);
        assert_eq!(slice.tiles.len(), 1);
        assert_eq!(slice.tiles[0].item_index, 0);
        assert_eq!(layout.move_focus(0, 1, 1), 0);
        assert_eq!(layout.move_focus(0, -1, -1), 0);
    }

    #[test]
    fn sticky_header_pushes_up_during_section_spacing_bottom() {
        let mut layout = GridLayout::new();
        layout.rebuild(716.0, &sample_spans(), LayoutMetrics::default());
        let s0 = layout.sections()[0];
        // Scroll inside the trailing spacing between s0.grid_y_end and s0.y_end.
        let scroll_y = s0.grid_y_end + 4.0;
        let slice = layout.visible_slice(scroll_y, 500.0, 0, true);
        let sticky = slice.sticky_header.unwrap();
        assert_eq!(sticky.section_index, 0);
        // remaining = -4.0 < 40.0 => viewport_y = -44.0
        assert!((sticky.viewport_y - (-44.0)).abs() < 1e-6);
    }

    #[test]
    fn non_finite_zero_height_and_negative_gap_are_clamped() {
        let m = LayoutMetrics {
            tile_gap: -8.0,
            ..LayoutMetrics::default()
        };
        let (cols, size) = GridLayout::compute_columns_and_tile_size(f64::NAN, m);
        assert_eq!(cols, 1);
        assert!(size >= 160.0);

        let mut layout = GridLayout::new();
        layout.rebuild(716.0, &sample_spans(), m);
        assert_eq!(layout.clamp_scroll(f64::NAN, 400.0), 0.0);
        assert_eq!(layout.clamp_scroll(f64::INFINITY, 400.0), 0.0);
        assert_eq!(layout.section_for_y(f64::NAN).unwrap().section_index, 0);
        assert!(layout.visible_slice(0.0, 0.0, 1, true).tiles.is_empty());
        assert!(
            layout
                .visible_slice(0.0, f64::NAN, 1, true)
                .tiles
                .is_empty()
        );
        // viewport_height shorter than section header must still work without panic.
        let tiny = layout.visible_slice(0.0, 20.0, 0, true);
        assert!(tiny.sticky_header.is_some());
        // scroll_into_view must treat negative tile_gap as 0.0.
        let rect = layout.item_rect(4).unwrap();
        let scroll = layout.scroll_into_view(4, 0.0, 100.0);
        assert!((scroll - (rect.doc_y + rect.size - 100.0)).abs() < 1e-6);
    }

    #[test]
    fn page_focus_and_combined_move_focus() {
        let mut layout = GridLayout::new();
        layout.rebuild(716.0, &sample_spans(), LayoutMetrics::default());
        let p_down = layout.page_focus(0, 1, 220.0);
        assert!(p_down > 0);
        assert_eq!(layout.page_focus(p_down, 0, 220.0), p_down);
        let p_up = layout.page_focus(16, -1, 400.0);
        assert!(p_up < 16);
        assert_eq!(layout.page_focus(0, -1, 400.0), 0);
        assert_eq!(layout.page_focus(16, 1, 400.0), 16);
        // Combined horizontal + vertical step.
        assert_eq!(layout.move_focus(0, 2, 1), 4);
    }
}
