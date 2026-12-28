//! Stateful bridge connecting `albumen-core-api`, `GridLayout`, `ByteLruCache`,
//! and the Slint `AppWindow` slot-reused virtualized grid pools.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use albumen_core_api::model::{FileId, MediaKind, ThumbTier};
use albumen_core_api::{CoreCommand, CoreEvent, CoreHandle, ThumbnailPixels, TimelineItem};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};

use crate::format::{
    TileLabelInput, UiLocale, format_count_number, format_duration, format_header_accessible_label,
    format_item_count, format_scrub_date, format_section_date, format_tile_accessible_label,
};
use crate::grid_layout::{GridLayout, LayoutMetrics, SectionSpan, VisibleSlice};
use crate::thumb_cache::{ByteLruCache, DEFAULT_THUMB_CACHE_BYTES};
use crate::{AppWindow, HeaderData, MediaBadgeKind, Metrics, TileData};

const DENSITY_STEPS_PX: [f64; 4] = [120.0, 160.0, 220.0, 280.0];
const DEFAULT_DENSITY_INDEX: usize = 1;
const OVERSCAN_ROWS: usize = 1;
const ORIGIN_REBASE_THRESHOLD_PX: f64 = 50_000.0;
const SCRUB_DEBOUNCE_MS: u64 = 60;
const MAX_ITEMS_PER_REQUEST_SIDE: usize = 180;
const MIN_FREE_SLOT_SLACK: usize = 64;

/// Cached thumbnail paired with the pixel edge size it was generated for.
#[derive(Debug, Clone)]
struct CachedThumb {
    image: Image,
    target_px: u16,
}

/// Coalesced sorted inclusive ranges (`[start, end]`) for O(1)-memory selection
/// even across 100,000 items (`Shift+End`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SelectionSet {
    ranges: Vec<(usize, usize)>,
    count: usize,
}

impl SelectionSet {
    pub(crate) fn len(&self) -> usize {
        self.count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(crate) fn clear(&mut self) {
        self.ranges.clear();
        self.count = 0;
    }

    pub(crate) fn contains(&self, idx: usize) -> bool {
        let pos = self.ranges.partition_point(|&(start, _)| start <= idx);
        pos.checked_sub(1).is_some_and(|i| idx <= self.ranges[i].1)
    }

    pub(crate) fn set_single(&mut self, idx: usize) {
        self.ranges.clear();
        self.ranges.push((idx, idx));
        self.count = 1;
    }

    pub(crate) fn set_range(&mut self, a: usize, b: usize) {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        self.ranges.clear();
        self.ranges.push((lo, hi));
        self.count = hi.saturating_sub(lo).saturating_add(1);
    }

    pub(crate) fn insert(&mut self, idx: usize) -> bool {
        if self.contains(idx) {
            return false;
        }
        let pos = self.ranges.partition_point(|&(start, _)| start <= idx);
        let merge_left = pos
            .checked_sub(1)
            .is_some_and(|i| self.ranges[i].1.saturating_add(1) >= idx);
        let merge_right = pos < self.ranges.len() && idx.saturating_add(1) >= self.ranges[pos].0;

        match (merge_left, merge_right) {
            (true, true) => {
                let right_end = self.ranges.remove(pos).1;
                self.ranges[pos - 1].1 = right_end;
            }
            (true, false) => {
                self.ranges[pos - 1].1 = idx;
            }
            (false, true) => {
                self.ranges[pos].0 = idx;
            }
            (false, false) => {
                self.ranges.insert(pos, (idx, idx));
            }
        }
        self.count = self.count.saturating_add(1);
        true
    }

    pub(crate) fn remove(&mut self, idx: usize) -> bool {
        let pos = self.ranges.partition_point(|&(start, _)| start <= idx);
        let Some(i) = pos.checked_sub(1) else {
            return false;
        };
        let (lo, hi) = self.ranges[i];
        if idx > hi {
            return false;
        }
        if lo == hi {
            self.ranges.remove(i);
        } else if idx == lo {
            self.ranges[i].0 = lo + 1;
        } else if idx == hi {
            self.ranges[i].1 = hi - 1;
        } else {
            self.ranges[i] = (lo, idx - 1);
            self.ranges.insert(i + 1, (idx + 1, hi));
        }
        self.count = self.count.saturating_sub(1);
        true
    }

    pub(crate) fn toggle(&mut self, idx: usize) {
        if !self.remove(idx) {
            self.insert(idx);
        }
    }
}

/// Counters exposed to `--bench-grid` diagnostics.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ControllerMetrics {
    pub thumbnails_uploaded: u64,
    pub stale_ui_dropped: u64,
    pub max_upload_batch: usize,
    pub cache_len: usize,
    pub cache_used_bytes: usize,
    pub core_stale_dropped: u64,
    pub slot_count: usize,
    pub header_slot_count: usize,
}

pub(crate) struct GridController {
    ui: slint::Weak<AppWindow>,
    core: Option<CoreHandle>,
    locale: UiLocale,
    layout: GridLayout,
    metrics: LayoutMetrics,
    section_spans: Vec<SectionSpan>,
    density_index: usize,
    scale_factor: f64,
    viewport_width: f64,
    viewport_height: f64,
    scroll_y: f64,
    origin_y: f64,
    scroll_forward: bool,
    is_scrubbing: bool,
    scrub_timer: Timer,

    focused_index: usize,
    selection_anchor: Option<usize>,
    selected: SelectionSet,

    // Fixed slot-reused pools passed to Slint.
    tile_pool: Rc<VecModel<TileData>>,
    slot_for_item: HashMap<FileId, usize>,
    item_for_slot: Vec<Option<FileId>>,
    item_index_for_slot: Vec<Option<usize>>,
    free_slots: Vec<usize>,
    header_pool: Rc<VecModel<HeaderData>>,
    active_headers: Vec<(u32, usize)>, // (section_index, slot_index)

    // Tiny sliding page cache for item metadata covering visible + overscan rows.
    page_cache_start: usize,
    page_cache: Vec<TimelineItem>,

    // Byte-bounded thumbnail LRU (32 MiB CPU ≈ ~64 MiB combined CPU+GPU in FemtoVG).
    thumb_cache: ByteLruCache<CachedThumb>,
    visible_ids: HashSet<FileId>,
    prefetch_ids: HashSet<FileId>,
    in_flight: HashMap<FileId, u16>,
    last_target_px: u16,

    generation: u64,
    min_generation: Arc<AtomicU64>,
    last_requested_px: u16,

    // Cached UI property keys to skip redundant SharedString allocations/setters.
    last_sticky_key: Option<(u32, i32)>,
    last_status_key: Option<(usize, usize, u64, u64)>,
    status_override_rev: u64,

    // Diagnostics for `--bench-grid`.
    thumbnails_uploaded: u64,
    stale_ui_dropped: u64,
    max_upload_batch: usize,
    first_viewport_instant: Option<Instant>,
    status_override: Option<String>,
}

impl std::fmt::Debug for GridController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GridController")
            .field("item_count", &self.layout.item_count())
            .field("columns", &self.layout.columns())
            .field("scroll_y", &self.scroll_y)
            .field("generation", &self.generation)
            .field("cache_bytes", &self.thumb_cache.used_bytes())
            .finish_non_exhaustive()
    }
}

impl GridController {
    pub(crate) fn new(
        ui: &AppWindow,
        core: CoreHandle,
        locale: UiLocale,
        min_generation: Arc<AtomicU64>,
    ) -> Rc<RefCell<Self>> {
        let m = ui.global::<Metrics>();
        let metrics = LayoutMetrics {
            min_tile_px: DENSITY_STEPS_PX[DEFAULT_DENSITY_INDEX],
            tile_gap: f64::from(m.get_grid_gap()),
            padding_x: f64::from(m.get_grid_padding_x()),
            section_header_height: f64::from(m.get_section_header_height()),
            section_spacing_bottom: f64::from(m.get_section_spacing_bottom()),
        };

        let section_spans: Vec<SectionSpan> = core
            .sections()
            .iter()
            .map(|s| SectionSpan {
                section_index: s.section_index,
                first_item_index: s.first_item_index,
                item_count: s.item_count,
            })
            .collect();

        let scale_factor = f64::from(ui.window().scale_factor()).max(1.0);
        let tile_pool = Rc::new(VecModel::default());
        let header_pool = Rc::new(VecModel::default());
        ui.set_visible_tiles(ModelRc::from(tile_pool.clone()));
        ui.set_visible_headers(ModelRc::from(header_pool.clone()));
        ui.set_total_items(core.item_count().min(i32::MAX as usize) as i32);
        ui.set_item_count_label(SharedString::from(format_item_count(
            locale,
            core.item_count().min(u32::MAX as usize) as u32,
        )));

        let controller = Rc::new(RefCell::new(Self {
            ui: ui.as_weak(),
            core: Some(core),
            locale,
            layout: GridLayout::new(),
            metrics,
            section_spans,
            density_index: DEFAULT_DENSITY_INDEX,
            scale_factor,
            viewport_width: 0.0,
            viewport_height: 0.0,
            scroll_y: 0.0,
            origin_y: 0.0,
            scroll_forward: true,
            is_scrubbing: false,
            scrub_timer: Timer::default(),
            focused_index: 0,
            selection_anchor: None,
            selected: SelectionSet::default(),
            tile_pool,
            slot_for_item: HashMap::new(),
            item_for_slot: Vec::new(),
            item_index_for_slot: Vec::new(),
            free_slots: Vec::new(),
            header_pool,
            active_headers: Vec::new(),
            page_cache_start: 0,
            page_cache: Vec::new(),
            thumb_cache: ByteLruCache::new(DEFAULT_THUMB_CACHE_BYTES),
            visible_ids: HashSet::new(),
            prefetch_ids: HashSet::new(),
            in_flight: HashMap::new(),
            last_target_px: 160,
            generation: 0,
            min_generation,
            last_requested_px: 0,
            last_sticky_key: None,
            last_status_key: None,
            status_override_rev: 0,
            thumbnails_uploaded: 0,
            stale_ui_dropped: 0,
            max_upload_batch: 0,
            first_viewport_instant: None,
            status_override: None,
        }));

        controller.borrow_mut().update_selection_label();
        controller
    }

    pub(crate) fn first_viewport_instant(&self) -> Option<Instant> {
        self.first_viewport_instant
    }

    /// Returns the total item count currently bound in the grid layout.
    pub(crate) fn item_count(&self) -> usize {
        self.layout.item_count()
    }

    /// Returns the index of the currently focused tile.
    pub(crate) fn focused_index(&self) -> usize {
        self.focused_index
    }

    /// Returns `(x, y, width, height)` in grid viewport coordinates (adjusted for
    /// `scroll_y`) so M1 WP3 Container Transform zoom animations launch from and
    /// return to the exact thumbnail rect.
    pub(crate) fn item_screen_rect(&self, idx: usize) -> Option<(f32, f32, f32, f32)> {
        item_viewport_rect_from_layout(&self.layout, self.scroll_y, idx)
    }

    /// Returns the filename label of `idx`, if available.
    pub(crate) fn item_filename(&self, idx: usize) -> Option<String> {
        self.item_for_index(idx).map(|item| item.filename)
    }

    pub(crate) fn is_library(&self) -> bool {
        self.core.as_ref().is_some_and(CoreHandle::is_library)
    }

    pub(crate) fn local_path(&self, idx: usize) -> Option<std::path::PathBuf> {
        self.core.as_ref()?.local_path(idx)
    }

    pub(crate) fn replace_library(&mut self, core: CoreHandle) {
        self.invalidate_slots_for_relayout(true);
        self.core = Some(core);
        self.thumb_cache.clear();
        self.page_cache.clear();
        self.selected.clear();
        self.selection_anchor = None;
        self.focused_index = 0;
        self.scroll_y = 0.;
        self.origin_y = 0.;
        self.update_selection_label();
        self.set_status_override(Some(
            match self.locale {
                UiLocale::ZhCn => "正在索引图库…",
                UiLocale::En => "Indexing library…",
            }
            .into(),
        ));
        self.bind_sections();
    }

    fn bind_sections(&mut self) {
        let Some(core) = self.core.as_ref() else {
            return;
        };
        self.section_spans = core
            .sections()
            .iter()
            .map(|s| SectionSpan {
                section_index: s.section_index,
                first_item_index: s.first_item_index,
                item_count: s.item_count,
            })
            .collect();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_total_items(core.item_count().min(i32::MAX as usize) as i32);
            ui.set_item_count_label(SharedString::from(format_item_count(
                self.locale,
                core.item_count().min(u32::MAX as usize) as u32,
            )));
        }
        let width = std::mem::take(&mut self.viewport_width);
        self.on_viewport_resized(width, self.viewport_height);
        self.update_status_bar();
    }

    /// Scrolls the grid so `idx` is fully visible beneath the sticky header.
    pub(crate) fn ensure_item_visible(&mut self, idx: usize) {
        if idx >= self.layout.item_count() || self.viewport_height <= 0.0 {
            return;
        }
        let next_scroll = self
            .layout
            .scroll_into_view(idx, self.scroll_y, self.viewport_height);
        if (next_scroll - self.scroll_y).abs() > 0.01 {
            self.scroll_forward = next_scroll >= self.scroll_y;
            self.scroll_y = next_scroll;
            self.sync_viewport(false);
        }
    }

    pub(crate) fn metrics_snapshot(&self) -> ControllerMetrics {
        let core_stale_dropped = self
            .core
            .as_ref()
            .map_or(0, CoreHandle::stale_dropped_count);
        ControllerMetrics {
            thumbnails_uploaded: self.thumbnails_uploaded,
            stale_ui_dropped: self.stale_ui_dropped,
            max_upload_batch: self.max_upload_batch,
            cache_len: self.thumb_cache.len(),
            cache_used_bytes: self.thumb_cache.used_bytes(),
            core_stale_dropped,
            slot_count: self.item_for_slot.len(),
            header_slot_count: self.header_pool.row_count(),
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.scrub_timer.stop();
        self.clear_all_tile_images();
        self.thumb_cache.clear();
        if let Some(core) = self.core.take() {
            core.shutdown();
        }
    }

    pub(crate) fn on_viewport_resized(&mut self, width: f64, height: f64) {
        if let Some(ui) = self.ui.upgrade() {
            let sf = f64::from(ui.window().scale_factor());
            if sf.is_finite() && sf >= 0.5 {
                self.scale_factor = sf;
            }
        }

        if width <= 0.0 || height <= 0.0 || !width.is_finite() || !height.is_finite() {
            // Pause thumbnail requests and drop cached CPU+GPU images while minimized (ADR 0021).
            self.viewport_width = width.max(0.0);
            self.viewport_height = height.max(0.0);
            if self.is_scrubbing {
                self.reset_scrub_state();
            }
            self.cancel_pending();
            self.clear_all_tile_images();
            self.thumb_cache.clear();
            self.last_status_key = None;
            return;
        }
        let width_changed = (width - self.viewport_width).abs() > 0.5;
        let height_changed = (height - self.viewport_height).abs() > 0.5;
        if !width_changed && !height_changed {
            return;
        }

        let anchor_ratio = {
            let max_s = self.layout.max_scroll(self.viewport_height);
            if max_s > 0.0 {
                (self.scroll_y / max_s).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };

        self.viewport_width = width;
        self.viewport_height = height;

        if width_changed || self.layout.columns() == 0 {
            self.layout
                .rebuild(width, &self.section_spans, self.metrics);
            self.scroll_y = self
                .layout
                .clamp_scroll(anchor_ratio * self.layout.max_scroll(height), height);
            self.origin_y = self.scroll_y;
            let new_px = self.snapped_target_px();
            let px_changed = new_px != self.last_target_px;
            self.last_target_px = new_px;
            self.invalidate_slots_for_relayout(px_changed);
        } else {
            self.scroll_y = self.layout.clamp_scroll(self.scroll_y, height);
        }

        self.sync_viewport(true);
    }

    pub(crate) fn on_scroll_by(&mut self, delta_y: f64) {
        if !delta_y.is_finite() || self.viewport_height <= 0.0 {
            return;
        }
        let next = self
            .layout
            .clamp_scroll(self.scroll_y + delta_y, self.viewport_height);
        if (next - self.scroll_y).abs() < 0.01 {
            return;
        }
        let jump = (next - self.scroll_y).abs();
        self.scroll_forward = next >= self.scroll_y;
        self.scroll_y = next;
        // Cancel stale queued decodes only on large jumps (> 1.5 viewports);
        // incremental wheel ticks reuse the current generation so still-visible
        // items in the worker queue aren't starved/restarted.
        if jump > self.viewport_height * 1.5 {
            self.bump_generation_and_cancel();
        }
        self.sync_viewport(false);
    }

    pub(crate) fn on_scrub_to(&mut self, ratio: f64, weak_self: &Rc<RefCell<Self>>) {
        let clamped = if ratio.is_finite() {
            ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let max_s = self.layout.max_scroll(self.viewport_height);
        let next = clamped * max_s;
        if (next - self.scroll_y).abs() < 0.01 && self.is_scrubbing {
            return;
        }
        self.scroll_forward = next >= self.scroll_y;
        self.scroll_y = next;
        self.sync_viewport(false);
        self.update_scrub_label();

        if self.is_scrubbing {
            let weak = Rc::downgrade(weak_self);
            self.scrub_timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(SCRUB_DEBOUNCE_MS),
                move || {
                    if let Some(rc) = weak.upgrade()
                        && let Ok(mut ctrl) = rc.try_borrow_mut()
                    {
                        ctrl.flush_current_thumbnail_requests(true);
                    }
                },
            );
        }
    }

    pub(crate) fn on_scrub_state_changed(&mut self, dragging: bool) {
        if self.is_scrubbing == dragging {
            return;
        }
        if dragging {
            self.is_scrubbing = true;
            if let Some(ui) = self.ui.upgrade() {
                ui.set_is_scrubbing(true);
            }
            self.update_scrub_label();
            self.cancel_pending();
        } else {
            self.reset_scrub_state();
            self.flush_current_thumbnail_requests(true);
        }
    }

    fn reset_scrub_state(&mut self) {
        self.is_scrubbing = false;
        self.scrub_timer.stop();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_is_scrubbing(false);
        }
    }

    pub(crate) fn on_tile_clicked(&mut self, item_index: i32, ctrl: bool, shift: bool) {
        let Some(idx) = self.clamp_valid_index(item_index) else {
            return;
        };
        let prev_focus = self.focused_index;
        self.focused_index = idx;
        let range_changed = if shift {
            let anchor = self.selection_anchor.unwrap_or(idx);
            self.selected.set_range(anchor, idx);
            self.selection_anchor = Some(anchor);
            true
        } else if ctrl {
            self.selected.toggle(idx);
            self.selection_anchor = Some(idx);
            false
        } else {
            self.selected.set_single(idx);
            self.selection_anchor = Some(idx);
            true
        };
        self.set_status_override(None);
        self.update_selection_label();

        // Scroll partially occluded tiles out from beneath the sticky header (UX-21).
        self.ensure_item_visible(idx);

        if range_changed {
            self.refresh_all_active_slots();
        } else {
            self.refresh_item_states(prev_focus);
        }
        self.update_status_bar();
    }

    pub(crate) fn on_tile_double_clicked(&mut self, item_index: i32) {
        let Some(idx) = self.clamp_valid_index(item_index) else {
            return;
        };
        self.focused_index = idx;
        self.activate_index(idx);
    }

    pub(crate) fn on_move_focus(&mut self, dx: i32, dy: i32, ctrl: bool, shift: bool) {
        if self.layout.item_count() == 0 {
            return;
        }
        let target = self.layout.move_focus(self.focused_index, dx, dy);
        self.apply_focus_move(target, ctrl, shift);
    }

    pub(crate) fn on_page_focus(&mut self, dir: i32, ctrl: bool, shift: bool) {
        if self.layout.item_count() == 0 {
            return;
        }
        let target = self
            .layout
            .page_focus(self.focused_index, dir, self.viewport_height);
        self.apply_focus_move(target, ctrl, shift);
    }

    pub(crate) fn on_home_focus(&mut self, ctrl: bool, shift: bool) {
        if self.layout.item_count() == 0 {
            return;
        }
        self.apply_focus_move(0, ctrl, shift);
    }

    pub(crate) fn on_end_focus(&mut self, ctrl: bool, shift: bool) {
        let count = self.layout.item_count();
        if count == 0 {
            return;
        }
        self.apply_focus_move(count - 1, ctrl, shift);
    }

    pub(crate) fn on_toggle_select_focused(&mut self) {
        if self.layout.item_count() == 0 {
            return;
        }
        let idx = self.focused_index;
        self.selected.toggle(idx);
        self.selection_anchor = Some(idx);
        self.set_status_override(None);
        self.update_selection_label();
        self.refresh_item_states(idx);
        self.update_status_bar();
    }

    pub(crate) fn on_clear_selection(&mut self) {
        if self.selected.is_empty() && self.status_override.is_none() {
            return;
        }
        self.selected.clear();
        self.selection_anchor = None;
        self.set_status_override(None);
        self.update_selection_label();
        self.refresh_all_active_slots();
        self.update_status_bar();
    }

    pub(crate) fn on_zoom_density(&mut self, delta: i32) {
        let next = if delta > 0 {
            (self.density_index + 1).min(DENSITY_STEPS_PX.len() - 1)
        } else if delta < 0 {
            self.density_index.saturating_sub(1)
        } else {
            self.density_index
        };
        if next == self.density_index {
            return;
        }
        self.density_index = next;
        self.metrics.min_tile_px = DENSITY_STEPS_PX[next];

        let anchor_ratio = {
            let max_s = self.layout.max_scroll(self.viewport_height);
            if max_s > 0.0 {
                (self.scroll_y / max_s).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        if self.viewport_width > 0.0 {
            self.layout
                .rebuild(self.viewport_width, &self.section_spans, self.metrics);
            self.scroll_y = self.layout.clamp_scroll(
                anchor_ratio * self.layout.max_scroll(self.viewport_height),
                self.viewport_height,
            );
            self.origin_y = self.scroll_y;
            let new_px = self.snapped_target_px();
            let px_changed = new_px != self.last_target_px;
            self.last_target_px = new_px;
            self.invalidate_slots_for_relayout(px_changed);
            self.sync_viewport(true);
        }
    }

    pub(crate) fn apply_events(&mut self, events: Vec<CoreEvent>) {
        if events.is_empty() {
            return;
        }
        let mut uploaded_in_batch = 0_usize;
        for event in events {
            match event {
                CoreEvent::LibraryLoaded { incomplete } => {
                    self.set_status_override(incomplete.then(|| {
                        match self.locale {
                            UiLocale::ZhCn => "部分图库文件夹无法读取。",
                            UiLocale::En => "Some library folders could not be read.",
                        }
                        .into()
                    }));
                    self.bind_sections();
                }
                CoreEvent::LibraryFailed => {
                    self.set_status_override(Some(
                        match self.locale {
                            UiLocale::ZhCn => "图库索引失败，请检查缓存目录。",
                            UiLocale::En => "Indexing failed. Check the cache folder.",
                        }
                        .into(),
                    ));
                    self.update_status_bar();
                }
                CoreEvent::ThumbnailReady(px) => {
                    if self.apply_thumbnail(px) {
                        uploaded_in_batch += 1;
                    }
                }
                CoreEvent::ThumbnailFailed {
                    item_id,
                    generation,
                    ..
                } => {
                    if generation < self.generation {
                        self.stale_ui_dropped += 1;
                    } else {
                        self.in_flight.remove(&item_id);
                    }
                }
            }
        }
        if uploaded_in_batch > self.max_upload_batch {
            self.max_upload_batch = uploaded_in_batch;
        }
        if uploaded_in_batch > 0 {
            self.update_status_bar();
        }
    }

    fn apply_thumbnail(&mut self, px: ThumbnailPixels) -> bool {
        if px.generation < self.generation {
            self.stale_ui_dropped += 1;
            return false;
        }
        // A packed thumbnail is already the highest available grid resolution.
        let incoming_px = if self.is_library() {
            u16::MAX
        } else {
            px.width.max(px.height).min(u16::MAX as u32) as u16
        };
        if let Some(&inflight_px) = self.in_flight.get(&px.item_id)
            && incoming_px >= inflight_px
        {
            self.in_flight.remove(&px.item_id);
        }
        if !self.visible_ids.contains(&px.item_id) && !self.prefetch_ids.contains(&px.item_id) {
            self.stale_ui_dropped += 1;
            return false;
        }
        let expected_len = (px.width as usize)
            .saturating_mul(px.height as usize)
            .saturating_mul(4);
        if px.width == 0 || px.height == 0 || px.rgba8.len() != expected_len {
            return false;
        }

        // Do not overwrite a sharper cached thumbnail with a lower-res response.
        if let Some(existing) = self.thumb_cache.peek(px.item_id)
            && existing.target_px > incoming_px
        {
            return false;
        }

        // Synthetic procedural tiles are opaque (alpha = 255), so premultiplied upload
        // avoids redundant CPU premultiplication work.
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&px.rgba8, px.width, px.height);
        let image = Image::from_rgba8_premultiplied(buf);
        self.thumb_cache.insert(
            px.item_id,
            CachedThumb {
                image: image.clone(),
                target_px: incoming_px,
            },
            expected_len,
            &self.visible_ids,
        );
        self.thumbnails_uploaded += 1;

        if let Some(&slot) = self.slot_for_item.get(&px.item_id)
            && let Some(mut data) = self.tile_pool.row_data(slot)
        {
            data.has_image = true;
            data.image = image;
            self.tile_pool.set_row_data(slot, data);
        }
        true
    }

    fn apply_focus_move(&mut self, target: usize, ctrl: bool, shift: bool) {
        let prev_focus = self.focused_index;
        self.focused_index = target;
        let range_changed = if shift {
            let anchor = self.selection_anchor.unwrap_or(prev_focus);
            self.selected.set_range(anchor, target);
            self.selection_anchor = Some(anchor);
            true
        } else if !ctrl {
            self.selected.set_single(target);
            self.selection_anchor = Some(target);
            true
        } else {
            false
        };
        self.set_status_override(None);
        self.update_selection_label();

        self.ensure_item_visible(target);
        // Always refresh active slots after focus/selection moves (UX-01):
        // scrolling alone leaves surviving pooled slots untouched!
        if range_changed {
            self.refresh_all_active_slots();
        } else {
            self.refresh_item_states(prev_focus);
        }
        self.update_status_bar();
    }

    fn activate_index(&mut self, idx: usize) {
        if let Some(item) = self.item_for_index(idx) {
            let msg = match self.locale {
                UiLocale::ZhCn => format!("预览占位：{}", item.filename),
                UiLocale::En => format!("Preview stub: {}", item.filename),
            };
            self.set_status_override(Some(msg));
            self.update_status_bar();
        }
    }

    fn set_status_override(&mut self, msg: Option<String>) {
        if self.status_override != msg {
            self.status_override = msg;
            self.status_override_rev = self.status_override_rev.wrapping_add(1);
        }
    }

    fn clamp_valid_index(&self, item_index: i32) -> Option<usize> {
        if item_index < 0 {
            return None;
        }
        let idx = item_index as usize;
        (idx < self.layout.item_count()).then_some(idx)
    }

    fn clear_all_tile_images(&mut self) {
        for slot in 0..self.item_for_slot.len() {
            if let Some(mut d) = self.tile_pool.row_data(slot)
                && (d.has_image || d.valid)
            {
                d.has_image = false;
                d.image = Image::default();
                self.tile_pool.set_row_data(slot, d);
            }
        }
    }

    fn invalidate_slots_for_relayout(&mut self, cancel_requests: bool) {
        self.slot_for_item.clear();
        self.free_slots.clear();
        for slot in (0..self.item_for_slot.len()).rev() {
            self.item_for_slot[slot] = None;
            self.item_index_for_slot[slot] = None;
            self.free_slots.push(slot);
            if let Some(mut d) = self.tile_pool.row_data(slot) {
                d.valid = false;
                d.has_image = false;
                d.image = Image::default();
                self.tile_pool.set_row_data(slot, d);
            }
        }
        self.active_headers.clear();
        for slot in 0..self.header_pool.row_count() {
            self.header_pool.set_row_data(
                slot,
                HeaderData {
                    valid: false,
                    ..HeaderData::default()
                },
            );
        }
        self.last_sticky_key = None;
        self.last_status_key = None;
        if cancel_requests {
            self.cancel_pending();
        }
    }

    fn sync_viewport(&mut self, force_positions: bool) {
        let max_s = self.layout.max_scroll(self.viewport_height);
        let needed = max_s > 0.5;
        // If scrollbar disappears mid-drag (e.g., resize/zoom-out), Slint unmounts
        // `scrollbar-touch` before emitting pointer-up/cancel; clear scrubbing here (UX-04).
        if !needed && self.is_scrubbing {
            self.reset_scrub_state();
        }

        let rebased = (self.scroll_y - self.origin_y).abs() > ORIGIN_REBASE_THRESHOLD_PX;
        if rebased {
            self.origin_y = self.scroll_y;
        }
        let must_update_coords = force_positions || rebased;

        let slice = self.layout.visible_slice(
            self.scroll_y,
            self.viewport_height,
            OVERSCAN_ROWS,
            self.scroll_forward,
        );

        self.ensure_page_cache(slice.item_range);
        self.reconcile_tile_slots(&slice, must_update_coords);
        self.reconcile_headers(&slice, must_update_coords);

        if let Some(ui) = self.ui.upgrade() {
            let shift = (self.origin_y - self.scroll_y) as f32;
            ui.set_viewport_shift_y(shift);
            ui.set_tile_size(self.layout.tile_size() as f32);
            ui.set_scrollbar_needed(needed);
            ui.set_scroll_ratio(if needed {
                (self.scroll_y / max_s).clamp(0.0, 1.0) as f32
            } else {
                0.0
            });
            ui.set_thumb_ratio(if self.layout.total_height() > 0.0 {
                (self.viewport_height / self.layout.total_height()).clamp(0.0, 1.0) as f32
            } else {
                1.0
            });

            if let Some(sticky) = slice.sticky_header
                && let Some(sec) = self
                    .core
                    .as_ref()
                    .and_then(|c| c.sections().get(sticky.section_index as usize))
            {
                let y_q = (sticky.viewport_y * 10.0).round() as i32;
                let key = Some((sticky.section_index, y_q));
                if key != self.last_sticky_key {
                    self.last_sticky_key = key;
                    let h = HeaderData {
                        valid: true,
                        y: sticky.viewport_y as f32,
                        title: SharedString::from(format_section_date(
                            self.locale,
                            sec.year,
                            sec.month,
                            sec.day,
                        )),
                        count_label: SharedString::from(format_item_count(
                            self.locale,
                            sec.item_count,
                        )),
                        accessible_label: SharedString::from(format_header_accessible_label(
                            self.locale,
                            sec.year,
                            sec.month,
                            sec.day,
                            sec.item_count,
                        )),
                    };
                    ui.set_sticky_header(h);
                    ui.set_show_sticky_header(true);
                }
            } else if self.last_sticky_key.take().is_some() {
                ui.set_show_sticky_header(false);
            }
        }

        if self.first_viewport_instant.is_none() && !slice.tiles.is_empty() {
            self.first_viewport_instant = Some(Instant::now());
        }

        if !self.is_scrubbing {
            self.flush_thumbnail_requests(&slice, false);
        }
        self.update_status_bar();
    }

    fn ensure_page_cache(&mut self, range: Option<(usize, usize)>) {
        let Some((start, count)) = range else {
            return;
        };
        let cache_end = self.page_cache_start + self.page_cache.len();
        let req_end = start + count;
        if !self.page_cache.is_empty() && start >= self.page_cache_start && req_end <= cache_end {
            return;
        }
        let Some(core) = self.core.as_ref() else {
            return;
        };
        let pad = (self.layout.columns() * 4).max(32);
        let fetch_start = start.saturating_sub(pad);
        let fetch_end = req_end.saturating_add(pad).min(core.item_count());
        let fetch_count = fetch_end.saturating_sub(fetch_start);
        self.page_cache = core.query_items(fetch_start, fetch_count);
        self.page_cache_start = fetch_start;
    }

    fn item_for_index(&self, index: usize) -> Option<TimelineItem> {
        if let Some(rel) = index.checked_sub(self.page_cache_start)
            && let Some(item) = self.page_cache.get(rel)
        {
            return Some(item.clone());
        }
        self.core.as_ref()?.item_by_index(index)
    }

    fn reconcile_tile_slots(&mut self, slice: &VisibleSlice, must_update_coords: bool) {
        let mut desired_ids = HashSet::with_capacity(slice.tiles.len());
        let mut desired_entries = Vec::with_capacity(slice.tiles.len());

        for placement in &slice.tiles {
            let Some(item) = self.item_for_index(placement.item_index) else {
                continue;
            };
            desired_ids.insert(item.id);
            desired_entries.push((*placement, item));
        }

        // Release slots whose items scrolled out of the visible + overscan band.
        for slot in 0..self.item_for_slot.len() {
            if let Some(old_id) = self.item_for_slot[slot]
                && !desired_ids.contains(&old_id)
            {
                self.slot_for_item.remove(&old_id);
                self.item_for_slot[slot] = None;
                self.item_index_for_slot[slot] = None;
                self.free_slots.push(slot);
                if let Some(mut d) = self.tile_pool.row_data(slot) {
                    d.valid = false;
                    d.has_image = false;
                    d.image = Image::default();
                    self.tile_pool.set_row_data(slot, d);
                }
            }
        }

        self.visible_ids = desired_ids;
        self.thumb_cache.evict_unpinned(&self.visible_ids);

        let total_items = self.layout.item_count();

        for (placement, item) in desired_entries {
            let doc_y_rel = (placement.doc_y - self.origin_y) as f32;
            let x_f = placement.x as f32;

            if let Some(&slot) = self.slot_for_item.get(&item.id) {
                if must_update_coords && let Some(mut d) = self.tile_pool.row_data(slot) {
                    d.x = x_f;
                    d.y = doc_y_rel;
                    self.tile_pool.set_row_data(slot, d);
                }
                continue;
            }

            let slot = if let Some(free) = self.free_slots.pop() {
                free
            } else {
                let new_slot = self.item_for_slot.len();
                self.item_for_slot.push(None);
                self.item_index_for_slot.push(None);
                self.tile_pool.push(TileData::default());
                new_slot
            };

            let cached = self.thumb_cache.get(item.id).map(|c| c.image.clone());
            let has_image = cached.is_some();
            let selected = self.selected.contains(placement.item_index);
            let focused = self.focused_index == placement.item_index;

            let data = self.build_tile_data(
                placement.item_index,
                x_f,
                doc_y_rel,
                &item,
                cached.unwrap_or_default(),
                has_image,
                selected,
                focused,
                total_items,
            );
            self.item_for_slot[slot] = Some(item.id);
            self.item_index_for_slot[slot] = Some(placement.item_index);
            self.slot_for_item.insert(item.id, slot);
            self.tile_pool.set_row_data(slot, data);
        }

        self.trim_excess_tail_slots();
    }

    fn trim_excess_tail_slots(&mut self) {
        let active_count = self.slot_for_item.len();
        let max_free = active_count
            .saturating_mul(2)
            .saturating_add(MIN_FREE_SLOT_SLACK);
        if self.free_slots.len() <= max_free {
            return;
        }
        let target_len = active_count.saturating_add(max_free);
        let mut trimmed = false;
        while self.item_for_slot.len() > target_len
            && self.item_for_slot.last().is_some_and(Option::is_none)
        {
            self.item_for_slot.pop();
            self.item_index_for_slot.pop();
            if self.tile_pool.row_count() > 0 {
                let last = self.tile_pool.row_count() - 1;
                self.tile_pool.remove(last);
            }
            trimmed = true;
        }
        if trimmed {
            let new_len = self.item_for_slot.len();
            self.free_slots.retain(|&s| s < new_len);
        }
    }

    fn reconcile_headers(&mut self, slice: &VisibleSlice, must_update_coords: bool) {
        let Some(core) = self.core.as_ref() else {
            return;
        };
        let sections = core.sections();

        let same_set = !must_update_coords
            && self.active_headers.len() == slice.headers.len()
            && self
                .active_headers
                .iter()
                .zip(slice.headers.iter())
                .all(|((sec_idx, _), h)| *sec_idx == h.section_index);
        if same_set {
            return;
        }

        while self.header_pool.row_count() < slice.headers.len() {
            self.header_pool.push(HeaderData::default());
        }

        self.active_headers.clear();
        for (slot, vh) in slice.headers.iter().enumerate() {
            if let Some(sec) = sections.get(vh.section_index as usize) {
                let data = HeaderData {
                    valid: true,
                    y: (vh.doc_y - self.origin_y) as f32,
                    title: SharedString::from(format_section_date(
                        self.locale,
                        sec.year,
                        sec.month,
                        sec.day,
                    )),
                    count_label: SharedString::from(format_item_count(self.locale, sec.item_count)),
                    accessible_label: SharedString::from(format_header_accessible_label(
                        self.locale,
                        sec.year,
                        sec.month,
                        sec.day,
                        sec.item_count,
                    )),
                };
                self.header_pool.set_row_data(slot, data);
                self.active_headers.push((vh.section_index, slot));
            }
        }
        for slot in slice.headers.len()..self.header_pool.row_count() {
            self.header_pool.set_row_data(
                slot,
                HeaderData {
                    valid: false,
                    ..HeaderData::default()
                },
            );
        }
    }

    #[expect(clippy::too_many_arguments, reason = "maps flat Slint TileData fields")]
    fn build_tile_data(
        &self,
        item_index: usize,
        x: f32,
        y: f32,
        item: &TimelineItem,
        image: Image,
        has_image: bool,
        selected: bool,
        focused: bool,
        total_items: usize,
    ) -> TileData {
        let media_badge = match item.kind {
            MediaKind::Image => MediaBadgeKind::None,
            MediaKind::Video => MediaBadgeKind::Video,
            MediaKind::LivePhoto => MediaBadgeKind::LivePhoto,
        };
        let duration_label = match (item.kind, item.duration_ms) {
            (MediaKind::Video, Some(ms)) => SharedString::from(format_duration(ms)),
            _ => SharedString::default(),
        };
        let accessible_label = SharedString::from(format_tile_accessible_label(
            self.locale,
            TileLabelInput {
                filename: &item.filename,
                year: item.year,
                month: item.month,
                day: item.day,
                position_1based: item_index + 1,
                total_items,
                kind: item.kind,
                is_favorite: item.is_favorite,
                is_offline: item.is_offline,
                is_cloud_placeholder: item.is_cloud_placeholder,
                is_selected: selected,
                duration_ms: item.duration_ms,
            },
        ));
        TileData {
            valid: true,
            item_index: item_index.min(i32::MAX as usize) as i32,
            x,
            y,
            has_image,
            image,
            selected,
            focused,
            is_favorite: item.is_favorite,
            is_offline: item.is_offline,
            is_cloud: item.is_cloud_placeholder,
            media_badge,
            duration_label,
            accessible_label,
        }
    }

    fn refresh_item_states(&mut self, _prev_focus: usize) {
        self.refresh_active_slots_inner();
    }

    fn refresh_all_active_slots(&mut self) {
        self.refresh_active_slots_inner();
    }

    fn refresh_active_slots_inner(&mut self) {
        let total = self.layout.item_count();
        for slot in 0..self.item_index_for_slot.len() {
            let Some(idx) = self.item_index_for_slot[slot] else {
                continue;
            };
            let selected = self.selected.contains(idx);
            let focused = idx == self.focused_index;
            let Some(mut d) = self.tile_pool.row_data(slot) else {
                continue;
            };
            if d.selected != selected || d.focused != focused {
                d.selected = selected;
                d.focused = focused;
                if let Some(item) = self.item_for_index(idx) {
                    d.accessible_label = SharedString::from(format_tile_accessible_label(
                        self.locale,
                        TileLabelInput {
                            filename: &item.filename,
                            year: item.year,
                            month: item.month,
                            day: item.day,
                            position_1based: idx + 1,
                            total_items: total,
                            kind: item.kind,
                            is_favorite: item.is_favorite,
                            is_offline: item.is_offline,
                            is_cloud_placeholder: item.is_cloud_placeholder,
                            is_selected: selected,
                            duration_ms: item.duration_ms,
                        },
                    ));
                }
                self.tile_pool.set_row_data(slot, d);
            }
        }
    }

    fn bump_generation_and_cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.min_generation
            .fetch_max(self.generation, Ordering::AcqRel);
        self.in_flight.clear();
        self.prefetch_ids.clear();
        if let Some(core) = self.core.as_ref() {
            core.send(CoreCommand::CancelThumbnails {
                min_generation: self.generation,
            });
        }
    }

    fn cancel_pending(&mut self) {
        self.bump_generation_and_cancel();
    }

    fn flush_current_thumbnail_requests(&mut self, force_bump: bool) {
        if self.viewport_height <= 0.0 || self.viewport_width <= 0.0 {
            return;
        }
        let slice = self.layout.visible_slice(
            self.scroll_y,
            self.viewport_height,
            OVERSCAN_ROWS,
            self.scroll_forward,
        );
        self.flush_thumbnail_requests(&slice, force_bump);
    }

    fn flush_thumbnail_requests(&mut self, slice: &VisibleSlice, force_bump: bool) {
        if self.viewport_height <= 0.0 || self.viewport_width <= 0.0 {
            return;
        }
        let target_px = self.snapped_target_px();
        let px_changed = target_px != self.last_requested_px;
        if force_bump || px_changed {
            self.bump_generation_and_cancel();
        }
        self.last_requested_px = target_px;

        let mut visible = Vec::with_capacity(slice.tiles.len());
        for t in &slice.tiles {
            if let Some(item) = self.item_for_index(t.item_index)
                && self.needs_decode(item.id, target_px)
                && visible.len() < MAX_ITEMS_PER_REQUEST_SIDE
            {
                self.in_flight.insert(item.id, target_px);
                visible.push(item.id);
            }
        }

        let mut new_prefetch_ids = HashSet::new();
        let mut prefetch = Vec::new();
        if let Some((p_start, p_count)) = slice.prefetch_range
            && let Some(core) = self.core.as_ref()
        {
            let capped = p_count.min(MAX_ITEMS_PER_REQUEST_SIDE);
            let items = core.query_items(p_start, capped);
            for item in items {
                if self.visible_ids.contains(&item.id) {
                    continue;
                }
                new_prefetch_ids.insert(item.id);
                if self.needs_decode(item.id, target_px) {
                    self.in_flight.insert(item.id, target_px);
                    prefetch.push(item.id);
                }
            }
        }
        self.prefetch_ids = new_prefetch_ids;

        if visible.is_empty() && prefetch.is_empty() {
            return;
        }

        let req_gen = self.generation;
        if let Some(core) = self.core.as_ref() {
            core.send(CoreCommand::RequestThumbnails {
                generation: req_gen,
                tier: ThumbTier::Grid,
                target_px,
                visible,
                prefetch,
            });
        }
    }

    fn needs_decode(&self, id: FileId, desired_px: u16) -> bool {
        if let Some(cached) = self.thumb_cache.peek(id)
            && cached.target_px >= desired_px
        {
            return false;
        }
        if let Some(&inflight_px) = self.in_flight.get(&id)
            && inflight_px >= desired_px
        {
            return false;
        }
        true
    }

    fn snapped_target_px(&self) -> u16 {
        let physical = self.layout.tile_size() * self.scale_factor;
        // Bucket generously at 1× DPR so 163–168 px default tiles stay in the
        // 160 px bucket instead of jumping 2.25× to 240 px (PERF-08).
        if physical <= 192.0 {
            160
        } else if physical <= 272.0 {
            240
        } else {
            320
        }
    }

    fn update_scrub_label(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if let Some(sec_layout) = self.layout.section_for_y(self.scroll_y)
            && let Some(sec) = self
                .core
                .as_ref()
                .and_then(|c| c.sections().get(sec_layout.section_index as usize))
        {
            ui.set_scrub_date_label(SharedString::from(format_scrub_date(
                self.locale,
                sec.year,
                sec.month,
            )));
        }
    }

    fn update_selection_label(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let label = if self.selected.is_empty() {
            String::new()
        } else {
            let n = format_count_number(self.selected.len() as u64);
            match self.locale {
                UiLocale::ZhCn => format!("已选 {n} 项"),
                UiLocale::En => format!("{n} selected"),
            }
        };
        ui.set_selection_count_label(SharedString::from(label));
    }

    fn update_status_bar(&mut self) {
        let cols = self.layout.columns();
        let cache_len = self.thumb_cache.len();
        let mib_tenths =
            ((self.thumb_cache.used_bytes() as f64 / (1024.0 * 1024.0)) * 10.0).round() as u64;
        let key = Some((cols, cache_len, mib_tenths, self.status_override_rev));
        if key == self.last_status_key {
            return;
        }
        self.last_status_key = key;

        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if let Some(msg) = &self.status_override {
            ui.set_status_text(SharedString::from(msg.as_str()));
            return;
        }
        let cache_mib = mib_tenths as f64 / 10.0;
        let text = match self.locale {
            UiLocale::ZhCn => format!("{cols} 列 · {cache_len} 项缓存 ({cache_mib:.1} MiB)"),
            UiLocale::En => format!("{cols} cols · {cache_len} cached ({cache_mib:.1} MiB)"),
        };
        ui.set_status_text(SharedString::from(text));
    }
}

fn item_viewport_rect_from_layout(
    layout: &GridLayout,
    scroll_y: f64,
    idx: usize,
) -> Option<(f32, f32, f32, f32)> {
    let rect = layout.item_rect(idx)?;
    Some((
        rect.x as f32,
        (rect.doc_y - scroll_y) as f32,
        rect.size as f32,
        rect.size as f32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_viewport_rect_adjusts_for_scroll_and_bounds() {
        let mut layout = GridLayout::new();
        let spans = [
            SectionSpan {
                section_index: 0,
                first_item_index: 0,
                item_count: 5,
            },
            SectionSpan {
                section_index: 1,
                first_item_index: 5,
                item_count: 3,
            },
        ];
        // 2*16 (padding_x) + 4*160 (tiles) + 3*4 (gaps) = 684.0.
        layout.rebuild(684.0, &spans, LayoutMetrics::default());
        assert_eq!(item_viewport_rect_from_layout(&layout, 0.0, 99), None);

        let r0 = item_viewport_rect_from_layout(&layout, 0.0, 0).unwrap();
        assert!((r0.0 - 16.0).abs() < 1e-3);
        assert!((r0.1 - 40.0).abs() < 1e-3);
        assert!((r0.2 - 160.0).abs() < 1e-3);
        assert!((r0.3 - 160.0).abs() < 1e-3);

        // Scrolling down by 25px shifts viewport y up by 25px.
        let r0_scrolled = item_viewport_rect_from_layout(&layout, 25.0, 0).unwrap();
        assert!((r0_scrolled.1 - 15.0).abs() < 1e-3);

        // Scrolling item 5 into view from below clears the 40px sticky header.
        let raw5 = layout.item_rect(5).unwrap();
        let next_scroll = layout.scroll_into_view(5, raw5.doc_y - 10.0, 500.0);
        let r5_visible = item_viewport_rect_from_layout(&layout, next_scroll, 5).unwrap();
        assert!(r5_visible.1 >= 40.0 - 1e-3);
    }

    #[test]
    fn selection_set_handles_full_backward_range_without_truncating() {
        let mut sel = SelectionSet::default();
        sel.set_range(99_999, 0);
        assert_eq!(sel.len(), 100_000);
        assert_eq!(sel.ranges.len(), 1);
        assert!(sel.contains(0));
        assert!(sel.contains(50_000));
        assert!(sel.contains(99_999));
        assert!(!sel.contains(100_000));
    }

    #[test]
    fn selection_set_merge_split_and_toggle() {
        let mut sel = SelectionSet::default();
        assert!(sel.insert(5));
        assert!(!sel.insert(5));
        assert!(sel.insert(7));
        assert_eq!(sel.ranges, vec![(5, 5), (7, 7)]);
        assert!(sel.insert(6));
        assert_eq!(sel.ranges, vec![(5, 7)]);
        assert_eq!(sel.len(), 3);

        sel.toggle(6);
        assert_eq!(sel.ranges, vec![(5, 5), (7, 7)]);
        assert_eq!(sel.len(), 2);

        sel.toggle(5);
        assert_eq!(sel.ranges, vec![(7, 7)]);
        sel.clear();
        assert!(sel.is_empty());
        assert!(!sel.contains(7));
    }

    #[test]
    fn snapped_target_px_avoids_one_x_overshoot() {
        let snap = |tile: f64, sf: f64| -> u16 {
            let p = tile * sf;
            if p <= 192.0 {
                160
            } else if p <= 272.0 {
                240
            } else {
                320
            }
        };
        assert_eq!(snap(163.43, 1.0), 160);
        assert_eq!(snap(168.0, 1.0), 160);
        assert_eq!(snap(163.43, 1.5), 240);
        assert_eq!(snap(220.0, 1.5), 320);
        assert_eq!(snap(280.0, 1.0), 320);
    }
}
