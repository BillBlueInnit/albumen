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
use albumen_core_api::pointer::ScrollSource;
use albumen_core_api::{
    CoreCommand, CoreEvent, CoreHandle, PREVIEW_GENERATION, ThumbnailPixels, TimelineItem,
    local_today,
};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};

use self::flow::{Flow, Shape};
use self::layout::{GridLayout, LayoutMetrics, ScrollAnchor, SectionSpan, VisibleSlice};
use self::selection::SelectionSet;
use self::thumb_cache::{ByteLruCache, DEFAULT_THUMB_CACHE_BYTES};
use crate::format::{
    TileLabelInput, UiLocale, format_day_heading, format_duration, format_header_accessible_label,
    format_item_count, format_scrub_date, format_tile_accessible_label,
};
use crate::{AppWindow, GridState, HeaderData, MediaBadgeKind, Metrics, TileData};

mod flow;
pub(crate) mod layout;
mod library;
pub(crate) mod selection;
pub(crate) mod thumb_cache;

const DENSITY_STEPS_PX: [f64; 4] = [120.0, 160.0, 220.0, 280.0];
const DEFAULT_DENSITY_INDEX: usize = 1;
const OVERSCAN_ROWS: usize = 1;
const ORIGIN_REBASE_THRESHOLD_PX: f64 = 50_000.0;
const SCRUB_DEBOUNCE_MS: u64 = 60;
/// How far into a glide its first frame is.
const FIRST_STEP: Duration = Duration::from_millis(12);
const MAX_ITEMS_PER_REQUEST_SIDE: usize = 180;
const MIN_FREE_SLOT_SLACK: usize = 64;

/// Cached thumbnail paired with the pixel edge size it was generated for.
/// Makes the wheel precise when it turns slowly and fast when it spins.
#[derive(Debug, Default)]
struct Wheel {
    last: Option<Instant>,
    /// Notches per second, smoothed. Its sign is the direction.
    rate: f64,
}

impl Wheel {
    /// What a wheel reports for one notch.
    const NOTCH: f64 = 60.0;
    /// A slow notch moves about half a row.
    const SLOW_STEP: f64 = 1.5;
    /// Leisurely turning stays below this rate, where every notch counts the same.
    const LEISURE: f64 = 9.0;
    const MOST_GAIN: f64 = 6.0;
    const PAUSE: Duration = Duration::from_millis(220);
    const SAME_NOTCH: Duration = Duration::from_millis(12);

    /// How far to scroll for `delta`.
    fn step(&mut self, delta: f64, now: Instant) -> f64 {
        let notches = delta / Self::NOTCH;
        let since = self.last.replace(now).map(|last| now.duration_since(last));
        self.rate = match since {
            // X11 reports one notch as several events.
            Some(since) if since < Self::SAME_NOTCH && self.rate * delta >= 0.0 => self.rate,
            Some(since) if since < Self::PAUSE && self.rate * delta >= 0.0 => {
                let current = notches / since.as_secs_f64();
                self.rate * 0.6 + current * 0.4
            }
            // A pause or a change of direction means looking for something.
            _ => 0.0,
        };
        delta * Self::SLOW_STEP * Self::gain(self.rate.abs())
    }

    fn gain(rate: f64) -> f64 {
        (rate / Self::LEISURE).powf(1.3).clamp(1.0, Self::MOST_GAIN)
    }
}

/// How much larger two fingers make the tiles for one step, as a logarithm: about a third.
const PINCH_STEP: f64 = 0.3;

/// The last movements of fingers that push the photos.
#[derive(Debug, Default)]
struct Push(Vec<(Instant, f64)>);

impl Push {
    /// Fingers that slow down before they leave do not push.
    const COUNTS: Duration = Duration::from_millis(80);
    const LEAST: f64 = 150.0;
    const MOST: f64 = 9_000.0;

    fn add(&mut self, delta: f64, now: Instant) {
        self.0
            .retain(|(at, _)| now.duration_since(*at) < Self::COUNTS);
        self.0.push((now, delta));
    }

    /// Pixels per second when the fingers left.
    fn speed(&self, now: Instant) -> f64 {
        let recent: Vec<_> = self
            .0
            .iter()
            .filter(|(at, _)| now.duration_since(*at) < Self::COUNTS)
            .collect();
        let (Some((first, _)), Some((last, _))) = (recent.first(), recent.last()) else {
            return 0.0;
        };
        // The first movement took place before it was reported.
        let moved: f64 = recent.iter().skip(1).map(|(_, delta)| delta).sum();
        let time = last.duration_since(*first).as_secs_f64();
        // The pause that notices a lift is a little longer than one frame of fingers.
        if time < 0.005 || now.duration_since(*last) > Duration::from_millis(70) {
            return 0.0;
        }
        (moved / time).clamp(-Self::MOST, Self::MOST)
    }
}

/// Whether the photos rush by. One date pushing the other out of the way is a movement as long
/// as it can be followed. Many times a second it only flickers.
#[derive(Debug, Default)]
struct Rush {
    last: Option<(Instant, f64)>,
    /// Pixels per second, smoothed.
    speed: f64,
    on: bool,
}

impl Rush {
    /// A date is pushed away within 40 px. Two limits, so it does not go back and forth.
    const BEGINS: f64 = 1_300.0;
    const ENDS: f64 = 600.0;
    /// Without a movement for this long, the photos have stopped.
    const PAUSE: Duration = Duration::from_millis(110);

    fn moved(&mut self, to: f64, now: Instant) {
        let Some((at, from)) = self.last.replace((now, to)) else {
            return;
        };
        let time = now.duration_since(at);
        if time >= Self::PAUSE {
            self.speed = 0.0;
        } else {
            let dt = time.as_secs_f64().max(0.004);
            self.speed += ((to - from).abs() / dt - self.speed) * (1.0 - (-dt / 0.05).exp());
        }
        self.on = self.speed > if self.on { Self::ENDS } else { Self::BEGINS };
    }
}

/// A critically damped spring that pulls the scroll position to `target`.
#[derive(Debug)]
struct Glide {
    target: f64,
    /// Pixels per second.
    speed: f64,
    at: Instant,
    /// Runs out by itself after fingers have pushed it, instead of being pulled to `target`.
    coasts: bool,
}

impl Glide {
    /// 2π divided by the duration of 0.3 s, like the springs in `motion.slint`.
    const STIFFNESS: f64 = 21.0;
    /// Seconds in which a push loses most of its speed.
    const COASTS_FOR: f64 = 0.35;

    fn advance(&mut self, position: f64, now: Instant) -> f64 {
        let dt = now.duration_since(self.at).as_secs_f64().min(0.1);
        self.at = now;
        if self.coasts {
            let before = self.speed;
            self.speed *= (-dt / Self::COASTS_FOR).exp();
            return position + (before - self.speed) * Self::COASTS_FOR;
        }
        let offset = position - self.target;
        let pull = self.speed + Self::STIFFNESS * offset;
        let decay = (-Self::STIFFNESS * dt).exp();
        self.speed = (self.speed - Self::STIFFNESS * pull * dt) * decay;
        self.target + (offset + pull * dt) * decay
    }
}

#[derive(Debug, Clone)]
struct CachedThumb {
    image: Image,
    target_px: u16,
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

/// How photos get to their places in another layout.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reflow {
    /// At once, because something is being pulled.
    Follow,
    /// Row by row, with the same photos in the same order.
    Glide,
    /// There are other photos. Those that stay in their row slide, the others fade in.
    Rearrange,
}

pub(crate) struct GridController {
    ui: slint::Weak<AppWindow>,
    core: Option<CoreHandle>,
    locale: UiLocale,
    layout: GridLayout,
    metrics: LayoutMetrics,
    section_spans: Vec<SectionSpan>,
    density_index: usize,
    viewport_width: f64,
    viewport_height: f64,
    scroll_y: f64,
    /// Where the timeline was left while something else is shown.
    timeline_scroll: f64,
    reflow_anchor: Option<ScrollAnchor>,
    origin_y: f64,
    /// Photos move to their place in the next layout.
    tiles_move: bool,
    /// The last movement of all rows. Another one takes over from where it is.
    flow: Option<Flow>,
    leaving: Rc<VecModel<TileData>>,
    /// Where the wheel is taking the grid.
    glide: Option<Glide>,
    wheel: Wheel,
    push: Push,
    /// Windows and macOS do not say when the fingers leave. A pause in their scrolling does.
    coast_timer: Timer,
    /// What a pinch adds up to since the last step, as a logarithm.
    stretched: f64,
    stretched_at: Option<Instant>,
    scroll_forward: bool,
    is_scrubbing: bool,
    /// Another page is shown, and the grid has let go of its tiles.
    is_resting: bool,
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
    /// What the timeline showed when an album or a search took its place.
    timeline_ids: HashSet<FileId>,
    prefetch_ids: HashSet<FileId>,
    in_flight: HashMap<FileId, u16>,
    last_target_px: u16,

    generation: u64,
    min_generation: Arc<AtomicU64>,
    last_requested_px: u16,

    // Cached UI property keys to skip redundant SharedString allocations/setters.
    last_sticky_key: Option<(u32, i32, bool)>,
    rush: Rush,
    rush_timer: Timer,

    // Diagnostics for `--bench-grid`.
    thumbnails_uploaded: u64,
    stale_ui_dropped: u64,
    max_upload_batch: usize,
    first_viewport_instant: Option<Instant>,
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
            scale_factor: f64::from(ui.window().scale_factor()).max(1.0),
        };

        let section_spans = library::section_spans(&core);
        let tile_pool = Rc::new(VecModel::default());
        let header_pool = Rc::new(VecModel::default());
        let leaving = Rc::new(VecModel::default());
        let state = ui.global::<GridState>();
        state.set_tiles(ModelRc::from(tile_pool.clone()));
        state.set_headers(ModelRc::from(header_pool.clone()));
        state.set_leaving(ModelRc::from(leaving.clone()));
        state.set_item_count(count_i32(core.item_count()));

        Rc::new(RefCell::new(Self {
            ui: ui.as_weak(),
            core: Some(core),
            locale,
            layout: GridLayout::new(),
            metrics,
            section_spans,
            density_index: DEFAULT_DENSITY_INDEX,
            viewport_width: 0.0,
            viewport_height: 0.0,
            scroll_y: 0.0,
            timeline_scroll: 0.0,
            reflow_anchor: None,
            origin_y: 0.0,
            tiles_move: false,
            flow: None,
            leaving,
            glide: None,
            wheel: Wheel::default(),
            push: Push::default(),
            coast_timer: Timer::default(),
            stretched: 0.0,
            stretched_at: None,
            scroll_forward: true,
            is_scrubbing: false,
            is_resting: false,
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
            timeline_ids: HashSet::new(),
            prefetch_ids: HashSet::new(),
            in_flight: HashMap::new(),
            last_target_px: 160,
            generation: 0,
            min_generation,
            last_requested_px: 0,
            last_sticky_key: None,
            rush: Rush::default(),
            rush_timer: Timer::default(),
            thumbnails_uploaded: 0,
            stale_ui_dropped: 0,
            max_upload_batch: 0,
            first_viewport_instant: None,
        }))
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

    /// Returns the pixel size of `idx`, if the index knows it.
    pub(crate) fn item_size(&self, idx: usize) -> Option<(u32, u32)> {
        self.item_for_index(idx)
            .map(|item| (item.width, item.height))
            .filter(|&(width, height)| width > 0 && height > 0)
    }

    /// The photo at a place in the grid as it is scrolled now. The date at the top covers it.
    pub(crate) fn item_at(&self, x: f64, y: f64) -> Option<usize> {
        let below_date = self.metrics.section_header_height..self.viewport_height;
        let is_inside = below_date.contains(&y);
        self.layout
            .item_at(x, y + self.scroll_y)
            .filter(|_| is_inside)
    }

    /// Returns the thumbnail of `idx` if it is still cached.
    pub(crate) fn thumbnail(&self, idx: usize) -> Option<Image> {
        self.cached_thumbnail(self.item_for_index(idx)?.id)
    }

    /// Scrolls the grid so `idx` is fully visible beneath the sticky header.
    pub(crate) fn cached_thumbnail(&self, id: FileId) -> Option<Image> {
        self.thumb_cache.peek(id).map(|thumb| thumb.image.clone())
    }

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
            self.reflow_anchor = None;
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
            if sf.is_finite() && sf >= 0.5 && sf != self.metrics.scale_factor {
                self.metrics.scale_factor = sf;
                self.viewport_width = 0.0;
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
            return;
        }
        let width_changed = (width - self.viewport_width).abs() > 0.5;
        let height_changed = (height - self.viewport_height).abs() > 0.5;
        if !width_changed && !height_changed {
            return;
        }

        // A panel that opens moves everything at once. Dragging the edge of the window does
        // so in small steps, which photos have to follow without delay.
        let is_jump = self.viewport_width > 0.0 && (width - self.viewport_width).abs() > 40.0;
        self.viewport_width = width;
        self.viewport_height = height;

        if width_changed || self.layout.columns() == 0 {
            self.reflow(if is_jump {
                Reflow::Glide
            } else {
                Reflow::Follow
            });
        } else {
            self.scroll_y = self.layout.clamp_scroll(self.scroll_y, height);
        }

        self.sync_viewport(true);
    }

    /// Lays out the grid again.
    fn reflow(&mut self, how: Reflow) {
        let shift = self.origin_y - self.scroll_y;
        // Capture once until the next intentional scroll. Recomputing the
        // first index on every resize step would drift toward earlier rows.
        if self.reflow_anchor.is_none() {
            self.reflow_anchor = self.layout.anchor_at(self.scroll_y);
        }
        let how = if self.reduced_motion() {
            Reflow::Follow
        } else {
            how
        };
        let is_glide = how == Reflow::Glide && self.layout.columns() > 0;
        let before = self
            .reflow_anchor
            .filter(|_| is_glide)
            .map(|anchor| (anchor.item, self.shape(anchor.item)));
        self.layout
            .rebuild(self.viewport_width, &self.section_spans, self.metrics);
        self.scroll_y = self
            .reflow_anchor
            .map_or(0., |a| self.layout.restore_anchor(a, self.viewport_height));
        self.tiles_move = how != Reflow::Follow;
        // The layer with all photos stays where it is while they move inside of it.
        let shift = if self.tiles_move { shift } else { 0.0 };
        self.origin_y = self.snap(self.scroll_y + shift);
        let last = self.flow.take().zip(self.travelled());
        self.flow = before.map(|(item, before)| Flow::new(item, before, self.shape(item), last));
        let new_px = self.target_px();
        let px_changed = new_px != self.last_target_px;
        self.last_target_px = new_px;
        if self.tiles_move {
            self.invalidate_headers();
            if px_changed {
                self.cancel_pending();
            }
        } else {
            self.invalidate_slots_for_relayout(px_changed);
        }
    }

    /// What is on the screen now. The row of photo `anchor` stays where it is.
    fn shape(&self, anchor: usize) -> Shape {
        let at = (self.origin_y, self.scroll_y);
        Shape::new(&self.layout, at, self.viewport_height, anchor)
    }

    /// How far the photos have come on their way, unless they have arrived.
    fn travelled(&self) -> Option<f64> {
        let ui = self.ui.upgrade()?;
        let share = f64::from(ui.global::<GridState>().get_travelled());
        (share < 1.0).then_some(share.max(0.0))
    }

    fn reduced_motion(&self) -> bool {
        self.ui
            .upgrade()
            .is_none_or(|ui| ui.global::<Metrics>().get_reduced_motion())
    }

    /// Scrolls by what a wheel or a touchpad reported. A wheel moves in steps and glides through
    /// them. Fingers are followed exactly.
    pub(crate) fn on_scroll(&mut self, delta_y: f64, source: ScrollSource) {
        let turns_wheel = match source {
            ScrollSource::Wheel => true,
            ScrollSource::Touchpad => false,
            ScrollSource::Unknown => delta_y.abs() >= 40.0,
        };
        if turns_wheel && !self.reduced_motion() {
            self.coast_timer.stop();
            return self.on_wheel(delta_y);
        }
        self.push.add(delta_y, Instant::now());
        self.on_scroll_by(delta_y);
        // Keep the last speed. A later pause starts the coast if nobody reported the lift.
        self.coast_timer
            .start(TimerMode::SingleShot, Duration::from_millis(40), || {
                crate::shell::with_shell(crate::shell::AppShell::coast_grid);
            });
    }

    /// The fingers have left the touchpad, so the photos go on with the speed they had.
    pub(crate) fn on_lifted(&mut self) {
        self.coast_timer.stop();
        let now = Instant::now();
        let speed = self.push.speed(now);
        self.push = Push::default();
        if self.reduced_motion() || speed.abs() < Push::LEAST {
            return;
        }
        let target = self.layout.clamp_scroll(
            self.scroll_y + speed * Glide::COASTS_FOR,
            self.viewport_height,
        );
        self.set_glide(Some(Glide {
            target,
            speed,
            at: now.checked_sub(FIRST_STEP).unwrap_or(now),
            coasts: true,
        }));
    }

    /// Fingers on the touchpad hold what is still moving.
    pub(crate) fn on_rested(&mut self) {
        self.coast_timer.stop();
        self.push = Push::default();
        if self.glide.as_ref().is_some_and(|glide| glide.coasts) {
            self.set_glide(None);
        }
    }

    /// Two fingers change the size of the tiles in the steps that there are.
    pub(crate) fn on_pinch(&mut self, factor: f32) {
        if factor.is_finite() && factor > 0.0 {
            self.stretch(f64::from(factor).ln());
        }
    }

    pub(crate) fn on_pinch_ended(&mut self) {
        self.stretched = 0.0;
    }

    /// Ctrl with a wheel, which is also how Windows delivers a pinch.
    pub(crate) fn on_zoom_wheel(&mut self, delta_y: f64, source: ScrollSource) {
        let notches = delta_y / Wheel::NOTCH;
        let turns_wheel = source == ScrollSource::Wheel
            || (source == ScrollSource::Unknown && notches.fract() == 0.0);
        if turns_wheel {
            // A whole notch is a step.
            self.stretch(notches * PINCH_STEP);
        } else {
            self.stretch(notches);
        }
    }

    /// `by` is the logarithm of how much larger.
    fn stretch(&mut self, by: f64) {
        let now = Instant::now();
        let is_new = self
            .stretched_at
            .replace(now)
            .is_none_or(|at| now.duration_since(at) > Duration::from_millis(400));
        if is_new || self.stretched * by < 0.0 {
            self.stretched = 0.0;
        }
        self.stretched += by;
        // Rounding must not cost a notch.
        while self.stretched.abs() >= PINCH_STEP * 0.999 {
            let step = self.stretched.signum();
            self.stretched -= step * PINCH_STEP;
            self.on_zoom_density(step as i32);
        }
    }

    /// Moves the target of the running glide, or starts one.
    pub(crate) fn on_wheel(&mut self, delta_y: f64) {
        if !delta_y.is_finite() || self.viewport_height <= 0.0 {
            return;
        }
        let now = Instant::now();
        // One turn never skips photos that were not on screen at all.
        let most = self.viewport_height * 0.9;
        let delta_y = self.wheel.step(delta_y, now).clamp(-most, most);
        let (from, speed) = self
            .glide
            .as_ref()
            .map_or((self.scroll_y, 0.0), |glide| (glide.target, glide.speed));
        let target = self
            .layout
            .clamp_scroll(from + delta_y, self.viewport_height);
        self.set_glide(((target - self.scroll_y).abs() > 0.5).then(|| {
            Glide {
                target,
                speed,
                coasts: false,
                // The first frame moves already.
                at: self
                    .glide
                    .as_ref()
                    .map_or_else(|| now.checked_sub(FIRST_STEP).unwrap_or(now), |g| g.at),
            }
        }));
    }

    /// Continues the glide until now. Called once per frame.
    pub(crate) fn on_glide(&mut self) {
        let Some(mut glide) = self.glide.take() else {
            return self.set_glide(None);
        };
        let next = glide.advance(self.scroll_y, Instant::now());
        self.on_scroll_by(next - self.scroll_y);
        let is_there = (glide.target - self.scroll_y).abs() < 0.3;
        let is_done = if glide.coasts {
            is_there || glide.speed.abs() < 15.0
        } else {
            is_there && glide.speed.abs() < 10.0
        };
        self.set_glide((!is_done).then_some(glide));
    }

    fn set_glide(&mut self, glide: Option<Glide>) {
        self.glide = glide;
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<GridState>().set_gliding(self.glide.is_some());
        }
    }

    pub(crate) fn on_scroll_by(&mut self, delta_y: f64) {
        // Every other movement ends a glide. `on_glide` puts its own back.
        if self.glide.is_some() {
            self.set_glide(None);
        }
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
        self.reflow_anchor = None;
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
        self.reflow_anchor = None;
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
                ui.global::<GridState>().set_is_scrubbing(true);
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
            ui.global::<GridState>().set_is_scrubbing(false);
        }
    }

    /// Handles a click on a photo. Returns its position if it should be opened.
    ///
    /// A plain click opens. While photos are selected it adds to the selection or takes
    /// away from it, like a click with Ctrl always does.
    pub(crate) fn on_tile_clicked(
        &mut self,
        item_index: i32,
        ctrl: bool,
        shift: bool,
    ) -> Option<usize> {
        let idx = self.clamp_valid_index(item_index)?;
        self.focused_index = idx;
        let opens = !ctrl && !shift && self.selected.is_empty();
        if shift {
            let anchor = self.selection_anchor.unwrap_or(idx);
            self.selected.set_range(anchor, idx);
            self.selection_anchor = Some(anchor);
        } else if !opens {
            self.selected.toggle(idx);
            self.selection_anchor = (!self.selected.is_empty()).then_some(idx);
        }
        // Scroll partially occluded tiles out from beneath the sticky header (UX-21).
        self.ensure_item_visible(idx);
        self.refresh_all_active_slots();
        opens.then_some(idx)
    }

    /// The photos that a menu opened on `item_index` is about: the selection if the photo
    /// belongs to it, otherwise only this one.
    pub(crate) fn menu_items(&mut self, item_index: i32) -> Vec<FileId> {
        let Some(idx) = self.clamp_valid_index(item_index) else {
            return Vec::new();
        };
        self.focus_item(idx);
        if self.selected.contains(idx) {
            self.selected_ids()
        } else {
            self.item_for_index(idx)
                .map(|item| item.id)
                .into_iter()
                .collect()
        }
    }

    /// Moves the keyboard focus without selecting anything.
    pub(crate) fn focus_item(&mut self, idx: usize) {
        if idx < self.layout.item_count() {
            self.focused_index = idx;
            self.refresh_all_active_slots();
        }
    }

    pub(crate) fn select_item(&mut self, idx: usize) {
        if idx < self.layout.item_count() {
            self.selected.insert(idx);
            self.selection_anchor = Some(idx);
            self.refresh_all_active_slots();
        }
    }

    pub(crate) fn on_move_focus(&mut self, dx: i32, dy: i32, shift: bool) {
        if self.layout.item_count() == 0 {
            return;
        }
        let target = self.layout.move_focus(self.focused_index, dx, dy);
        self.apply_focus_move(target, shift);
    }

    pub(crate) fn on_page_focus(&mut self, dir: i32, shift: bool) {
        if self.layout.item_count() == 0 {
            return;
        }
        let target = self
            .layout
            .page_focus(self.focused_index, dir, self.viewport_height);
        self.apply_focus_move(target, shift);
    }

    pub(crate) fn on_home_focus(&mut self, shift: bool) {
        if self.layout.item_count() == 0 {
            return;
        }
        self.apply_focus_move(0, shift);
    }

    pub(crate) fn on_end_focus(&mut self, shift: bool) {
        let count = self.layout.item_count();
        if count == 0 {
            return;
        }
        self.apply_focus_move(count - 1, shift);
    }

    pub(crate) fn on_select_all(&mut self) {
        let count = self.layout.item_count();
        if count > 0 {
            self.selected.set_range(0, count - 1);
            self.selection_anchor = Some(0);
            self.refresh_all_active_slots();
        }
    }

    pub(crate) fn on_clear_selection(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        self.selected.clear();
        self.selection_anchor = None;
        self.refresh_all_active_slots();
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

        if self.viewport_width > 0.0 {
            self.reflow(Reflow::Glide);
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
                CoreEvent::LibraryChanged => self.refresh_library(),
                CoreEvent::ScanProgress { .. }
                | CoreEvent::ScanFinished { .. }
                | CoreEvent::LibraryFailed
                | CoreEvent::EditFinished(_) => {}
                CoreEvent::ThumbnailReady(px) if px.generation >= PREVIEW_GENERATION => {}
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
        self.tell_loading();
        if uploaded_in_batch > self.max_upload_batch {
            self.max_upload_batch = uploaded_in_batch;
        }
    }

    fn apply_thumbnail(&mut self, px: ThumbnailPixels) -> bool {
        if px.generation < self.generation {
            self.stale_ui_dropped += 1;
            return false;
        }
        let target_px = self
            .in_flight
            .remove(&px.item_id)
            .unwrap_or(self.last_requested_px);
        if !self.visible_ids.contains(&px.item_id) && !self.prefetch_ids.contains(&px.item_id) {
            self.stale_ui_dropped += 1;
            return false;
        }

        let byte_size = px.rgba8.len();
        let Some(image) = image_from_pixels(&px) else {
            return false;
        };
        self.thumb_cache.insert(
            px.item_id,
            CachedThumb {
                image: image.clone(),
                target_px,
            },
            byte_size,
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

    /// Moving the focus leaves the selection alone, except with Shift, which extends it.
    fn apply_focus_move(&mut self, target: usize, shift: bool) {
        let previous = std::mem::replace(&mut self.focused_index, target);
        if shift {
            let anchor = *self.selection_anchor.get_or_insert(previous);
            self.selected.set_range(anchor, target);
        }
        self.ensure_item_visible(target);
        // Scrolling alone leaves surviving pooled slots untouched (UX-01).
        self.refresh_all_active_slots();
    }

    fn clamp_valid_index(&self, item_index: i32) -> Option<usize> {
        if item_index < 0 {
            return None;
        }
        let idx = item_index as usize;
        (idx < self.layout.item_count()).then_some(idx)
    }

    pub(crate) fn monitor_changed(&mut self) {
        self.thumb_cache.clear();
        self.invalidate_slots_for_relayout(true);
        self.sync_viewport(true);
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
        self.invalidate_headers();
        if cancel_requests {
            self.cancel_pending();
        }
    }

    fn invalidate_headers(&mut self) {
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
    }

    fn sync_viewport(&mut self, force_positions: bool) {
        if self.is_resting {
            return;
        }
        let max_s = self.layout.max_scroll(self.viewport_height);
        let needed = max_s > 0.5;
        // If scrollbar disappears mid-drag (e.g., resize/zoom-out), Slint unmounts
        // `scrollbar-touch` before emitting pointer-up/cancel; clear scrubbing here (UX-04).
        if !needed && self.is_scrubbing {
            self.reset_scrub_state();
        }

        let rebased = (self.scroll_y - self.origin_y).abs() > ORIGIN_REBASE_THRESHOLD_PX;
        if rebased {
            self.origin_y = self.snap(self.scroll_y);
        }
        let must_update_coords = force_positions || rebased;

        let slice = self.layout.visible_slice(
            self.scroll_y,
            self.viewport_height,
            OVERSCAN_ROWS,
            self.scroll_forward,
        );

        self.ensure_page_cache(slice.item_range);
        self.show_leaving(&slice);
        self.reconcile_tile_slots(&slice, must_update_coords);
        self.reconcile_headers(&slice, must_update_coords);
        let rearranged = std::mem::take(&mut self.tiles_move);

        self.rush.moved(self.scroll_y, Instant::now());
        if self.rush.on {
            // Movements that just end do not tell.
            self.rush_timer
                .start(TimerMode::SingleShot, Rush::PAUSE, || {
                    crate::shell::with_shell(crate::shell::AppShell::calm_grid);
                });
        }
        if let Some(ui) = self.ui.upgrade() {
            let state = ui.global::<GridState>();
            state.set_rushing(self.rush.on);
            let shift = self.snap(self.origin_y - self.scroll_y) as f32;
            state.set_shift_y(shift);
            state.set_tile_size(self.layout.tile_size() as f32);
            if rearranged {
                state.set_arrangement(state.get_arrangement().wrapping_add(1));
            }
            state.set_scrollbar_needed(needed);
            state.set_scroll_ratio(if needed {
                (self.scroll_y / max_s).clamp(0.0, 1.0) as f32
            } else {
                0.0
            });
            state.set_thumb_ratio(if self.layout.total_height() > 0.0 {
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
                let key = Some((sticky.section_index, y_q, self.rush.on));
                if key != self.last_sticky_key {
                    self.last_sticky_key = key;
                    let h = HeaderData {
                        valid: true,
                        y: sticky.viewport_y as f32,
                        from_y: sticky.viewport_y as f32,
                        title: if self.rush.on {
                            format_scrub_date(self.locale, sec.year, sec.month)
                        } else {
                            let day = (sec.year, sec.month, sec.day);
                            format_day_heading(self.locale, day, local_today())
                        }
                        .into(),
                        count_label: if self.rush.on {
                            SharedString::default()
                        } else {
                            format_item_count(self.locale, sec.item_count).into()
                        },
                        accessible_label: SharedString::from(format_header_accessible_label(
                            self.locale,
                            sec.year,
                            sec.month,
                            sec.day,
                            sec.item_count,
                        )),
                    };
                    state.set_sticky_header(h);
                    state.set_show_sticky_header(true);
                }
            } else {
                // Also when the photos were replaced by none, which forgets the key.
                self.last_sticky_key = None;
                state.set_show_sticky_header(false);
            }
        }

        if self.first_viewport_instant.is_none() && !slice.tiles.is_empty() {
            self.first_viewport_instant = Some(Instant::now());
        }

        if !self.is_scrubbing {
            self.flush_thumbnail_requests(&slice, false);
        }
    }

    /// Every date and label is written anew.
    pub(crate) fn set_locale(&mut self, locale: UiLocale) {
        self.locale = locale;
        self.invalidate_headers();
        self.refresh_all_active_slots();
        self.sync_viewport(true);
    }

    /// The photos have stopped rushing by.
    pub(crate) fn calm(&mut self) {
        if std::mem::take(&mut self.rush).on {
            self.sync_viewport(false);
        }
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

    pub(crate) fn item_for_index(&self, index: usize) -> Option<TimelineItem> {
        if let Some(rel) = index.checked_sub(self.page_cache_start)
            && let Some(item) = self.page_cache.get(rel)
        {
            return Some(item.clone());
        }
        self.core.as_ref()?.item_by_index(index)
    }

    /// Photos that go to another row are there twice for a moment: they leave here and arrive
    /// there.
    fn show_leaving(&self, slice: &VisibleSlice) {
        let flow = self.flow.as_ref().filter(|_| self.tiles_move);
        let Some(flow) = flow else {
            if self.leaving.row_count() > 0 && (self.tiles_move || self.travelled().is_none()) {
                self.leaving.set_vec(Vec::new());
            }
            return;
        };
        let staying: HashSet<usize> = slice.tiles.iter().map(|tile| tile.item_index).collect();
        let total = self.layout.item_count();
        let leaving = flow.leaving(|item| staying.contains(&item));
        let tiles = leaving.into_iter().filter_map(|leaving| {
            let item = self.item_for_index(leaving.item)?;
            let image = self.thumb_cache.peek(item.id).map(|c| c.image.clone());
            let (has_image, selected) = (image.is_some(), self.selected.contains(leaving.item));
            let ([x, y, _], image) = (leaving.to, image.unwrap_or_default());
            let (x, y) = (x as f32, y as f32);
            let mut data = self.build_tile_data(
                leaving.item,
                x,
                y,
                &item,
                image,
                has_image,
                selected,
                false,
                total,
            );
            glide_from(&mut data, leaving.from);
            Some(data)
        });
        self.leaving.set_vec(tiles.collect::<Vec<_>>());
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

            let known_slot = self.slot_for_item.get(&item.id).copied();
            if let Some(slot) = known_slot.filter(|_| !self.tiles_move) {
                if must_update_coords && let Some(mut d) = self.tile_pool.row_data(slot) {
                    d.x = x_f;
                    d.y = doc_y_rel;
                    d.moves = false;
                    d.arrives = false;
                    d.glides = false;
                    self.tile_pool.set_row_data(slot, d);
                }
                continue;
            }

            let slot = if let Some(slot) = known_slot {
                slot
            } else if let Some(free) = self.free_slots.pop() {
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

            let mut data = self.build_tile_data(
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
            let start = self.flow.as_ref().filter(|_| self.tiles_move);
            if let Some(start) = start.and_then(|flow| flow.start(placement.item_index)) {
                glide_from(&mut data, start);
            } else if self.tiles_move {
                // Photos of one row keep their order and distance. What leaves the row would
                // cross the others on its way.
                let same_row = known_slot
                    .and_then(|slot| self.tile_pool.row_data(slot))
                    .is_some_and(|old| (old.y - doc_y_rel).abs() < placement.size as f32 * 0.6);
                data.moves = same_row;
                data.arrives = !same_row;
            }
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

        let flow = self.flow.as_ref().filter(|_| self.tiles_move);
        let mut headings: Vec<(u32, [f32; 2])> = Vec::new();
        for shown in &slice.headers {
            let y = (shown.doc_y - self.origin_y) as f32;
            let start = flow.and_then(|flow| flow.header_y(shown.section_index));
            let from = start.map_or(y, |start| start as f32);
            headings.push((shown.section_index, [from, y]));
        }
        let staying = headings.len();
        if let Some(flow) = flow {
            let sticky = slice.sticky_header.map(|h| h.section_index);
            let is_shown = |section| {
                Some(section) == sticky || slice.headers.iter().any(|h| h.section_index == section)
            };
            let leaving = flow.leaving_headings(is_shown).into_iter();
            headings.extend(leaving.map(|(section, way)| (section, way.map(|y| y as f32))));
        }

        while self.header_pool.row_count() < headings.len() {
            self.header_pool.push(HeaderData::default());
        }
        self.active_headers.clear();
        for (slot, &(section, [from_y, y])) in headings.iter().enumerate() {
            let Some(sec) = sections.get(section as usize) else {
                continue;
            };
            let day = (sec.year, sec.month, sec.day);
            let data = HeaderData {
                valid: true,
                y,
                from_y,
                title: format_day_heading(self.locale, day, local_today()).into(),
                count_label: format_item_count(self.locale, sec.item_count).into(),
                accessible_label: SharedString::from(format_header_accessible_label(
                    self.locale,
                    sec.year,
                    sec.month,
                    sec.day,
                    sec.item_count,
                )),
            };
            self.header_pool.set_row_data(slot, data);
            // Those that leave end out of sight, and are gone as soon as other dates are shown.
            if slot < staying {
                self.active_headers.push((section, slot));
            }
        }
        for slot in headings.len()..self.header_pool.row_count() {
            self.header_pool.set_row_data(slot, HeaderData::default());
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
            moves: false,
            arrives: false,
            glides: false,
            from_x: x,
            from_y: y,
            from_size: 0.0,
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

    fn refresh_all_active_slots(&mut self) {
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
        if self.viewport_height <= 0.0 || self.viewport_width <= 0.0 || self.is_resting {
            return;
        }
        let target_px = self.target_px();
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

    /// A picture of another size stays visible until the right one arrives.
    fn needs_decode(&self, id: FileId, desired_px: u16) -> bool {
        let cached = self.thumb_cache.peek(id).map(|cached| cached.target_px);
        let requested = self.in_flight.get(&id).copied();
        cached != Some(desired_px) && requested != Some(desired_px)
    }

    /// Size of a tile in physical pixels.
    fn target_px(&self) -> u16 {
        let physical = self.layout.tile_size() * self.metrics.scale_factor;
        physical.round().clamp(1.0, 2048.0) as u16
    }

    /// Nearest whole physical pixel.
    fn snap(&self, y: f64) -> f64 {
        (y * self.metrics.scale_factor).round() / self.metrics.scale_factor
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
            ui.global::<GridState>()
                .set_scrub_date_label(SharedString::from(format_scrub_date(
                    self.locale,
                    sec.year,
                    sec.month,
                )));
        }
    }
}

fn glide_from(tile: &mut TileData, [x, y, size]: flow::Place) {
    tile.glides = true;
    (tile.from_x, tile.from_y, tile.from_size) = (x as f32, y as f32, size as f32);
}

/// Thumbnails are opaque, so they can be uploaded as they are.
pub(crate) fn image_from_pixels(px: &ThumbnailPixels) -> Option<Image> {
    let expected = u64::from(px.width) * u64::from(px.height) * 4;
    if expected == 0 || px.rgba8.len() as u64 != expected {
        return None;
    }
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&px.rgba8, px.width, px.height);
    Some(Image::from_rgba8_premultiplied(buffer))
}

fn count_i32(count: usize) -> i32 {
    i32::try_from(count).unwrap_or(i32::MAX)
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
    fn the_wheel_is_precise_when_slow_and_fast_when_spun() {
        let spin = |interval: u64, delta: f64| {
            let start = Instant::now();
            let mut wheel = Wheel::default();
            let steps: Vec<f64> = (1..=12)
                .map(|n| wheel.step(delta, start + Duration::from_millis(interval * n)))
                .collect();
            steps
        };
        assert!(spin(250, 60.0).iter().all(|&step| step == 90.0));
        assert!(spin(125, 60.0).iter().all(|&step| step == 90.0));
        let fast = spin(25, 60.0);
        assert!(fast[0] == 90.0 && fast[11] > 500.0, "{fast:?}");
        assert!(fast.is_sorted(), "{fast:?}");
        assert!(spin(25, -60.0)[11] < -500.0);

        // Two events at once are a single notch.
        let mut wheel = Wheel::default();
        let now = Instant::now();
        assert_eq!(wheel.step(60.0, now), 90.0);
        assert_eq!(wheel.step(60.0, now + Duration::from_millis(1)), 90.0);

        // Turning back is precise at once.
        let start = Instant::now();
        let mut wheel = Wheel::default();
        for n in 1..=12 {
            wheel.step(60.0, start + Duration::from_millis(25 * n));
        }
        let back = wheel.step(-60.0, start + Duration::from_millis(325));
        assert_eq!(back, -90.0);
    }

    #[test]
    fn a_push_runs_out_smoothly_and_a_stop_before_lifting_does_not_push() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut push = Push::default();
        for i in 0..10 {
            push.add(16.0, at(i * 8));
        }
        let speed = push.speed(at(80));
        assert!((speed - 2000.0).abs() < 1.0, "{speed}");
        assert_eq!(push.speed(at(160)), 0.0);
        assert_eq!(Push::default().speed(start), 0.0);
        let mut glide = Glide {
            target: speed * Glide::COASTS_FOR,
            speed,
            at: start,
            coasts: true,
        };
        let (mut position, mut step) = (0.0, f64::INFINITY);
        for frame in 1..=300 {
            let next = glide.advance(position, start + frame * Duration::from_millis(8));
            assert!(
                next >= position && next - position < step,
                "it only slows down"
            );
            (step, position) = (next - position, next);
        }
        assert!((position - 700.0).abs() < 3.0, "{position}");
    }

    #[test]
    fn a_glide_arrives_without_overshooting() {
        let start = Instant::now();
        let frame = Duration::from_millis(16);
        let mut glide = Glide {
            target: 300.0,
            speed: 0.0,
            at: start,
            coasts: false,
        };
        let mut position = 0.0;
        for step in 1..=30 {
            let next = glide.advance(position, start + frame * step);
            assert!(next >= position && next <= 300.0, "{position} -> {next}");
            position = next;
            // A second turn of the wheel keeps the speed.
            if step == 5 {
                assert!(position > 100.0, "{position}");
            }
        }
        assert!(300.0 - position < 0.5, "{position}");
    }

    #[test]
    fn dates_only_hold_still_while_photos_rush_by() {
        let start = Instant::now();
        let scroll = |rush: &mut Rush, from: u64, for_ms: u64, speed: f64, y: &mut f64| {
            for at in (from..from + for_ms).step_by(16) {
                *y += speed * 0.016;
                rush.moved(*y, start + Duration::from_millis(at));
            }
        };
        let (mut rush, mut y) = (Rush::default(), 0.0);
        scroll(&mut rush, 0, 500, 500.0, &mut y);
        assert!(!rush.on, "a date can be followed at this speed");
        scroll(&mut rush, 500, 300, -5_000.0, &mut y);
        assert!(rush.on);
        scroll(&mut rush, 800, 300, 900.0, &mut y);
        assert!(rush.on, "in between it stays as it is");
        scroll(&mut rush, 1_100, 400, 300.0, &mut y);
        assert!(!rush.on);
        // Going somewhere else at once is no movement.
        rush.moved(y + 90_000.0, start + Duration::from_millis(3_000));
        assert!(!rush.on);
    }
}
