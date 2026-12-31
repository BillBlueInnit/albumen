//! Fast-path single-image viewer session, sibling navigation, and pan/zoom math
//! (M1 WP3, ADR 0008, ADR 0014, ADR 0021).
//!
//! [`fast_open_image`] decodes the target file straight through `albumen-decode`
//! and `albumen-thumb` (ICC → sRGB + EXIF orientation) **without opening**
//! `library.db` or `index.db`, preserving the `< 300 ms` viewer cold-start path.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use albumen_decode::{
    AreaDownscaler, DecodeRequest, DecodedMeta, DecoderRegistry, GifDecoder, JpegDecoder,
    JpegSource, PixelSink, PngDecoder, ScaledDecode, WebpDecoder, orient_in_place,
};
use albumen_jobs::{PoisonJournal, PoisonKey, read_unmatched_begins};
use albumen_model::{ColorSpaceHint, DecodeErrorKind, ImageFormat, MediaKind, Orientation};
use albumen_thumb::{color::to_display, cover_size, downscale_rgba};

/// A conservative limit before a native context exists. Do not budget more than
/// 32 MiB per upload even on drivers advertising 16K textures.
static TEXTURE_EDGE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2048);
pub fn texture_edge() -> u32 {
    TEXTURE_EDGE.load(std::sync::atomic::Ordering::Relaxed)
}
#[cfg(windows)]
pub fn observe_texture_limit() {
    if let Some(max) = albumen_platform_win::window::texture_limit() {
        TEXTURE_EDGE.store(max.min(4096), std::sync::atomic::Ordering::Relaxed);
    }
}

fn bounded((w, h): (u32, u32), limit: u32) -> (u32, u32) {
    let ratio = (f64::from(limit) / f64::from(w.max(h)))
        .min(((8 * 1024 * 1024) as f64 / (f64::from(w) * f64::from(h))).sqrt())
        .min(1.0);
    let side = |v| ((f64::from(v) * ratio).floor() as u32).max(1);
    (side(w), side(h))
}

/// A rectangle in upright source coordinates, and how large it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detail {
    pub rect: [u32; 4],
    pub output: (u32, u32),
}

impl Detail {
    /// What the window shows of the photo, and as much around it as leaves the picture sharp:
    /// up to a third of the window on every side. Going to the lower end of a large JPEG means
    /// reading all of it, so a small move should not need another one.
    pub fn visible(view: ViewerViewport, scale: f64, limit: u32) -> Option<Self> {
        let density = (view.zoom * scale).min(1.);
        let room = |extent: f64| {
            let most = f64::from(limit) / density * view.zoom;
            ((most - extent) / 2. - 1.).clamp(0., extent / 3.)
        };
        Self::around(view, scale, limit, room)
    }

    fn around(
        view: ViewerViewport,
        scale: f64,
        limit: u32,
        room: impl Fn(f64) -> f64,
    ) -> Option<Self> {
        let (x, y, _, _) = view.image_rect();
        if view.zoom <= 0.0 || view.viewport_width <= 0.0 || view.viewport_height <= 0.0 {
            return None;
        }
        let span = |origin: f64, extent: f64, length: f64| {
            let more = room(extent);
            let lo = ((-origin - more) / view.zoom).floor().clamp(0., length);
            let hi = ((extent - origin + more) / view.zoom)
                .ceil()
                .clamp(lo, length);
            (lo as u32, (hi - lo) as u32)
        };
        let (x, w) = span(x, view.viewport_width, view.image_width);
        let (y, h) = span(y, view.viewport_height, view.image_height);
        if w == 0 || h == 0 {
            return None;
        }
        let need = |v| (f64::from(v) * (view.zoom * scale).min(1.)).ceil() as u32;
        Some(Self {
            rect: [x, y, w, h],
            output: bounded((need(w), need(h)), limit),
        })
    }

    /// Whether it still shows everything in the window, as sharp as the photo can be there.
    pub fn suffices(self, view: ViewerViewport, scale: f64, limit: u32) -> bool {
        let Some(seen) = Self::around(view, scale, limit, |_| 0.) else {
            return true;
        };
        let [x, y, w, h] = self.rect;
        let [sx, sy, sw, sh] = seen.rect;
        let covers = x <= sx && y <= sy && x + w >= sx + sw && y + h >= sy + sh;
        let density = |d: Self| f64::from(d.output.0) / f64::from(d.rect[2].max(1));
        covers && density(self) >= density(seen) * 0.98
    }

    pub fn extract(self, source: &ViewerFrame) -> Result<ViewerFrame, ViewerError> {
        let Some((meta, rgba8)) = self.extract_into(source, &|| false, alloc_vec)? else {
            return Err(ViewerError::CorruptData);
        };
        Ok(ViewerFrame {
            path: meta.path,
            width: meta.width,
            height: meta.height,
            full_size: meta.full_size,
            rgba8,
            format: meta.format,
            jpeg: None,
        })
    }

    /// Extracts this region directly into a caller-allocated RGBA8 buffer,
    /// returning `Ok(None)` when `cancelled()` becomes `true`.
    pub fn extract_into<T: RgbaTarget>(
        self,
        source: &ViewerFrame,
        cancelled: &dyn Fn() -> bool,
        alloc: impl FnOnce(u32, u32) -> T,
    ) -> Result<Option<(ViewerMeta, T)>, ViewerError> {
        if cancelled() {
            return Ok(None);
        }
        let [x, y, w, h] = self.rect;
        let (sx, sy) = source.full_size;
        if sx == 0
            || sy == 0
            || x >= sx
            || y >= sy
            || w == 0
            || h == 0
            || w > sx - x
            || h > sy - y
            || self.output != bounded(self.output, texture_edge())
        {
            return Err(ViewerError::CorruptData);
        }
        if let Some(jpeg) = &source.jpeg {
            return jpeg.tile_into(&source.path, self, cancelled, alloc);
        }
        let axis = |start: u32, len: u32, dim: u32, full: u32| {
            let v = |n| u64::from(dim) * u64::from(n);
            let start_px = v(start) / u64::from(full);
            let end_px = v(start + len).div_ceil(u64::from(full));
            (start_px as u32, (end_px - start_px) as u32)
        };
        let (x, w) = axis(x, w, source.width, sx);
        let (y, h) = axis(y, h, source.height, sy);
        let (width, height) = (self.output.0.min(w), self.output.1.min(h));
        let mut target = alloc(width, height);
        let dst = target.as_bytes_mut();
        let expected = width as usize * height as usize * 4;
        if dst.len() < expected {
            return Err(ViewerError::CorruptData);
        }
        let src_stride = source.width as usize * 4;
        let mut scaler =
            AreaDownscaler::new((w, h), (width, height)).map_err(|_| ViewerError::CorruptData)?;
        for row in 0..h as usize {
            if cancelled() {
                return Ok(None);
            }
            let start = (y as usize + row) * src_stride + x as usize * 4;
            let row_slice = &source.rgba8[start..start + w as usize * 4];
            scaler.push_rgba_row(row_slice, false, &mut dst[..expected]);
        }
        Ok(Some((
            ViewerMeta {
                path: source.path.clone(),
                width,
                height,
                full_size: source.full_size,
                format: source.format,
            },
            target,
        )))
    }
}

use thiserror::Error;

/// Default maximum pixel count for fast viewer decode.
/// Capped at 64 MP on 32-bit targets (2–4 GiB address space) and 128 MP on 64-bit.
#[cfg(target_pointer_width = "32")]
pub const DEFAULT_VIEWER_MAX_PIXELS: u64 = 64_000_000;
#[cfg(not(target_pointer_width = "32"))]
pub const DEFAULT_VIEWER_MAX_PIXELS: u64 = 128_000_000;

/// Up to this size, photos get a few more pixels than the window needs, so that they stay
/// sharp when it grows a little. In a large window that would cost too much memory.
const ROOM_TO_GROW: u32 = 1440;
/// The whole image is never drawn at less than this part of its actual size.
const MIN_FIT_ZOOM: f64 = 0.001;
/// Zoom relative to the size at which the image fits the window. Small steps are close
/// together, so one more click always makes a visible difference.
const ZOOM_STEPS: [f64; 14] = [
    0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0, 12.0, 16.0,
];
/// Every pixel can be seen at this size, however large the image is.
const PIXEL_PEEPING_ZOOM: f64 = 4.0;

/// Errors returned by [`fast_open_image`].
#[derive(Debug, Error)]
pub enum ViewerError {
    #[error("unsupported image format")]
    UnsupportedFormat,
    #[error("required OS codec is missing")]
    CodecMissing,
    #[error("cloud placeholder must be hydrated explicitly before viewing")]
    CloudPlaceholderBlocked,
    #[error("file previously crashed a decoder (poisoned)")]
    Poisoned,
    #[error("image dimensions exceed decode limit")]
    PixelLimitExceeded,
    #[error("corrupt or unreadable image data")]
    CorruptData,
    #[error("I/O error: {0}")]
    Io(String),
    #[error("decode failed: {0}")]
    Decode(String),
}

impl ViewerError {
    fn from_decode_kind(kind: DecodeErrorKind, msg: String) -> Self {
        match kind {
            DecodeErrorKind::UnsupportedFormat => Self::UnsupportedFormat,
            DecodeErrorKind::CodecMissing => Self::CodecMissing,
            DecodeErrorKind::CloudPlaceholderBlocked => Self::CloudPlaceholderBlocked,
            DecodeErrorKind::Poisoned => Self::Poisoned,
            DecodeErrorKind::PixelLimitExceeded => Self::PixelLimitExceeded,
            DecodeErrorKind::CorruptData => Self::CorruptData,
            DecodeErrorKind::Io => Self::Io(msg),
        }
    }
}

/// Metadata returned alongside caller-owned RGBA8 pixels from
/// [`fast_open_image_into`] and [`Detail::extract_into`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerMeta {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub full_size: (u32, u32),
    pub format: ImageFormat,
}

/// Caller-owned tightly packed RGBA8 destination buffer (for example Slint's
/// `SharedPixelBuffer<Rgba8Pixel>`).
pub trait RgbaTarget {
    /// Returns a mutable RGBA8 byte slice of length at least `width * height * 4`.
    fn as_bytes_mut(&mut self) -> &mut [u8];
}

impl RgbaTarget for Vec<u8> {
    fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

struct TargetSink<T, F> {
    alloc: Option<F>,
    target: Option<T>,
}

impl<T, F> TargetSink<T, F> {
    fn new(alloc: F) -> Self {
        Self {
            alloc: Some(alloc),
            target: None,
        }
    }
}

impl<T: RgbaTarget, F: FnOnce(u32, u32) -> T> PixelSink for TargetSink<T, F> {
    fn alloc(&mut self, w: u32, h: u32, orient: Orientation) -> Option<&mut [u8]> {
        let alloc = self.alloc.take()?;
        let (uw, uh) = if orient.swaps_axes() { (h, w) } else { (w, h) };
        let slot = self.target.insert(alloc(uw, uh));
        Some(slot.as_bytes_mut())
    }
}

fn alloc_vec(w: u32, h: u32) -> Vec<u8> {
    vec![0u8; w as usize * h as usize * 4]
}

/// Upright frame in the current display space. Only `detail_source` may
/// return a deferred JPEG for use by `Detail::extract` on a worker.
#[derive(Debug, Clone)]
pub struct ViewerFrame {
    pub path: PathBuf,
    /// Decoded size, or logical source size for a deferred JPEG.
    pub width: u32,
    pub height: u32,
    /// Size of the photo, which may be larger.
    pub full_size: (u32, u32),
    /// Premultiplied. Empty for a deferred JPEG until extraction.
    pub rgba8: Vec<u8>,
    pub format: ImageFormat,
    jpeg: Option<Arc<StreamingJpeg>>,
}

/// Inverse EXIF transform on half-open rectangles. Resize in stored order
/// before orienting so a 90-degree turn only needs a tile-sized second buffer.
fn stored_rect(
    [mut x, mut y, mut w, mut h]: [u32; 4],
    source: &JpegSource,
) -> Result<[u32; 4], ViewerError> {
    let (width, height) = source.size();
    let o = source.orientation();
    if o.swaps_axes() {
        (x, y, w, h) = (y, x, h, w);
    }
    if x >= width || y >= height || w > width - x || h > height - y {
        return Err(ViewerError::CorruptData);
    }
    if matches!(o.as_u8(), 2 | 3 | 7 | 8) {
        x = width - x - w;
    }
    if matches!(o.as_u8(), 3 | 4 | 6 | 7) {
        y = height - y - h;
    }
    Ok([x, y, w, h])
}

#[derive(Debug)]
struct StreamingJpeg {
    source: JpegSource,
    journal: Option<PathBuf>,
    key: Option<PoisonKey>,
}

impl StreamingJpeg {
    fn tile_into<T: RgbaTarget>(
        &self,
        path: &Path,
        detail: Detail,
        cancelled: &dyn Fn() -> bool,
        alloc: impl FnOnce(u32, u32) -> T,
    ) -> Result<Option<(ViewerMeta, T)>, ViewerError> {
        if cancelled() {
            return Ok(None);
        }
        let journal = self
            .journal
            .as_deref()
            .and_then(|p| PoisonJournal::open(p).ok());
        let _guard = journal
            .as_ref()
            .zip(self.key)
            .and_then(|(j, key)| j.guard_without_sync(key).ok());
        let [_, _, w, h] = detail.rect;
        let output = (detail.output.0.min(w), detail.output.1.min(h));
        let orientation = self.source.orientation();
        let upright = |(x, y)| {
            if orientation.swaps_axes() {
                (y, x)
            } else {
                (x, y)
            }
        };
        let target_stored = upright(output);
        let rect = stored_rect(detail.rect, &self.source)?;
        let mut target = alloc(output.0, output.1);
        let dst = target.as_bytes_mut();
        let expected = output.0 as usize * output.1 as usize * 4;
        if dst.len() < expected {
            return Err(ViewerError::CorruptData);
        }
        let finished = jpeg_region_into(
            &self.source,
            rect,
            target_stored,
            &mut dst[..expected],
            cancelled,
        )?;
        if !finished || cancelled() {
            return Ok(None);
        }
        let (width, height) = orient_in_place(
            target_stored.0,
            target_stored.1,
            &mut dst[..expected],
            orientation,
        );
        to_display(
            &mut dst[..expected],
            self.source.icc_profile(),
            ColorSpaceHint::Unknown,
        );
        Ok(Some((
            ViewerMeta {
                path: path.to_owned(),
                width,
                height,
                full_size: upright(self.source.size()),
                format: ImageFormat::Jpeg,
            },
            target,
        )))
    }
}

fn jpeg_region_into(
    source: &JpegSource,
    rect: [u32; 4],
    (dst_w, dst_h): (u32, u32),
    dst: &mut [u8],
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, ViewerError> {
    let [_, _, w, h] = rect;
    let mut scaler =
        AreaDownscaler::new((w, h), (dst_w, dst_h)).map_err(|_| ViewerError::CorruptData)?;
    let finished = source
        .read_rows_cancellable(rect, cancelled, |row| {
            scaler.push_rgba_row(row, true, dst);
        })
        .map_err(|e| ViewerError::from_decode_kind(e.kind(), e.to_string()))?;
    Ok(finished)
}

/// Loads unmatched poison keys recorded in `poison_journal_path` without
/// modifying or compacting the journal.
pub fn load_poisoned_keys(poison_journal_path: Option<&Path>) -> HashSet<PoisonKey> {
    let Some(journal_path) = poison_journal_path else {
        return HashSet::new();
    };
    read_unmatched_begins(journal_path)
        .map(|keys| keys.into_iter().collect())
        .unwrap_or_default()
}

/// [`load_poisoned_keys`] for a decoder that runs all the time.
///
/// Only a crash adds to them, and then this process is gone, so they are read once. That
/// has to be before the first photo is decoded: until it is finished, a photo looks like a
/// crash to everybody who reads the journal.
fn known_crashes(journal: Option<&Path>) -> Arc<HashSet<PoisonKey>> {
    static KNOWN: Mutex<Vec<(PathBuf, Arc<HashSet<PoisonKey>>)>> = Mutex::new(Vec::new());
    let Some(journal) = journal else {
        return Arc::default();
    };
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, keys)) = known.iter().find(|(path, _)| path == journal) {
        return Arc::clone(keys);
    }
    let keys = Arc::new(load_poisoned_keys(Some(journal)));
    known.push((journal.to_path_buf(), Arc::clone(&keys)));
    keys
}

/// Decodes `path` directly to upright sRGB RGBA8 without opening any SQLite DB.
///
/// When `poison_journal_path` is provided, rejects keys already present in
/// unmatched `BEGIN` records with [`ViewerError::Poisoned`] **before** invoking
/// any decoder, then wraps fresh decodes in a v2 `PoisonGuard`.
///
/// With `short_edge`, the frame has hardly more pixels than it takes for a shorter side of
/// that length, whatever the decoder can do. A photo that fills the screen needs no more,
/// and all formats use the same amount of memory.
pub fn fast_open_image(
    path: &Path,
    max_pixels: u64,
    short_edge: Option<u32>,
    poison_journal_path: Option<&Path>,
) -> Result<ViewerFrame, ViewerError> {
    open_pixels(path, max_pixels, short_edge, poison_journal_path, true)
}

/// Decodes `path` directly into a caller-allocated RGBA8 buffer (eliminating
/// an intermediate full-frame copy into e.g. Slint's `SharedPixelBuffer`).
///
/// Returns `Ok(None)` when `cancelled()` becomes `true` before decoding finishes.
/// The `alloc` callback receives the final upright `(width, height)` and must
/// return a [`RgbaTarget`] whose mutable slice holds at least `width * height * 4` bytes.
pub fn fast_open_image_into<T: RgbaTarget>(
    path: &Path,
    max_pixels: u64,
    short_edge: Option<u32>,
    poison_journal_path: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
    alloc: impl FnOnce(u32, u32) -> T,
) -> Result<Option<(ViewerMeta, T)>, ViewerError> {
    open_pixels_into(
        path,
        max_pixels,
        short_edge,
        poison_journal_path,
        cancelled,
        alloc,
    )
}

/// The CPU detail backing stays on the decode worker. Never send this buffer to the renderer.
pub fn detail_source(
    path: &Path,
    short_edge: Option<u32>,
    journal: Option<&Path>,
) -> Result<ViewerFrame, ViewerError> {
    open_pixels(path, DEFAULT_VIEWER_MAX_PIXELS, short_edge, journal, false)
}

fn target_for_size(w: u32, h: u32, short_edge: Option<u32>, upload: bool) -> (u32, u32) {
    target_for_limit(w, h, short_edge, upload.then(texture_edge))
}

fn target_for_limit(w: u32, h: u32, short_edge: Option<u32>, max_edge: Option<u32>) -> (u32, u32) {
    let has = w.min(h);
    let edge = short_edge.map_or(has, |edge| edge_to_keep(edge, has));
    let target = cover_size(w, h, edge);
    match max_edge {
        Some(limit) => bounded(target, limit),
        None => target,
    }
}

#[derive(Clone, Copy)]
struct ViewerResizeSpec {
    short_edge: Option<u32>,
    max_edge: Option<u32>,
}

thread_local! {
    static VIEWER_RESIZE_SPEC: std::cell::Cell<Option<ViewerResizeSpec>> =
        const { std::cell::Cell::new(None) };
}

struct ResizeSpecGuard(Option<ViewerResizeSpec>);

impl ResizeSpecGuard {
    fn enter(short_edge: Option<u32>, upload: bool) -> Self {
        let spec = ViewerResizeSpec {
            short_edge,
            max_edge: upload.then(texture_edge),
        };
        Self(VIEWER_RESIZE_SPEC.with(|cell| cell.replace(Some(spec))))
    }
}

impl Drop for ResizeSpecGuard {
    fn drop(&mut self) {
        VIEWER_RESIZE_SPEC.with(|cell| cell.set(self.0));
    }
}

/// Resizes borrowed native decoder rows (`libheif` HEIF/AVIF) straight into the
/// viewer target buffer so no extra full-resolution Rust frame is allocated.
fn viewer_from_rows<'a>(
    size: (u32, u32),
    read: &dyn Fn(usize) -> &'a [u8],
) -> Option<(u32, u32, Vec<u8>)> {
    let spec = VIEWER_RESIZE_SPEC.with(std::cell::Cell::get)?;
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    let target = target_for_limit(size.0, size.1, spec.short_edge, spec.max_edge);
    if target == size || target.0 > size.0 || target.1 > size.1 {
        return None;
    }
    let len = (target.0 as usize)
        .checked_mul(target.1 as usize)
        .and_then(|px| px.checked_mul(4))?;
    let mut out = vec![0u8; len];
    let mut scaler = AreaDownscaler::new(size, target).ok()?;
    for y in 0..size.1 as usize {
        scaler.push_rgba_row(read(y), false, &mut out);
    }
    Some((target.0, target.1, out))
}

fn decode_with_viewer_resize(
    registry: &DecoderRegistry,
    req: &DecodeRequest,
    short_edge: Option<u32>,
    upload: bool,
) -> Result<albumen_decode::DecodedImage, albumen_decode::DecodeError> {
    let _guard = ResizeSpecGuard::enter(short_edge, upload);
    registry.decode_with_resize(req, viewer_from_rows)
}

fn finalize_target<T: RgbaTarget>(
    path: &Path,
    format: ImageFormat,
    meta: DecodedMeta,
    mut target: T,
) -> Result<(ViewerMeta, T), ViewerError> {
    let full_size = if meta.orientation.swaps_axes() {
        (meta.source_size.1, meta.source_size.0)
    } else {
        meta.source_size
    };
    let expected = meta.width as usize * meta.height as usize * 4;
    let dst = target.as_bytes_mut();
    if dst.len() < expected {
        return Err(ViewerError::CorruptData);
    }
    let (width, height) = orient_in_place(
        meta.width,
        meta.height,
        &mut dst[..expected],
        meta.orientation,
    );
    to_display(
        &mut dst[..expected],
        meta.icc_profile.as_deref(),
        meta.color_hint,
    );
    if format != ImageFormat::Jpeg {
        albumen_thumb::premultiply(&mut dst[..expected]);
    }
    Ok((
        ViewerMeta {
            path: path.to_path_buf(),
            width,
            height,
            full_size,
            format,
        },
        target,
    ))
}

fn check_open_prelude(
    path: &Path,
    poison_journal_path: Option<&Path>,
) -> Result<(ImageFormat, Option<PoisonKey>, Option<PoisonJournal>), ViewerError> {
    let poisoned = known_crashes(poison_journal_path);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let format = ImageFormat::from_extension(ext);
    if format == ImageFormat::Unknown {
        return Err(ViewerError::UnsupportedFormat);
    }
    let meta_key = poison_key(VIEWER_POISON_SCOPE, path);
    if let Some(key) = meta_key
        && poisoned.contains(&key)
    {
        return Err(ViewerError::Poisoned);
    }
    let journal = poison_journal_path.and_then(|p| PoisonJournal::open(p).ok());
    Ok((format, meta_key, journal))
}

fn open_pixels_into<T: RgbaTarget>(
    path: &Path,
    max_pixels: u64,
    short_edge: Option<u32>,
    poison_journal_path: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
    alloc: impl FnOnce(u32, u32) -> T,
) -> Result<Option<(ViewerMeta, T)>, ViewerError> {
    if cancelled() {
        return Ok(None);
    }
    let (format, meta_key, journal) = check_open_prelude(path, poison_journal_path)?;
    let _poison_guard = journal.as_ref().zip(meta_key).and_then(|(journal, key)| {
        match format {
            ImageFormat::Heif | ImageFormat::Avif => journal.guard(key),
            _ => journal.guard_without_sync(key),
        }
        .ok()
    });

    let req = DecodeRequest {
        path: Some(path.to_path_buf()),
        bytes: None,
        format,
        short_edge,
        max_pixels,
        is_cloud_placeholder: false,
    };
    let mut target_size = |w, h| target_for_size(w, h, short_edge, true);
    let map_err =
        |e: albumen_decode::DecodeError| ViewerError::from_decode_kind(e.kind(), e.to_string());
    let mut sink = TargetSink::new(alloc);

    let meta = match format {
        ImageFormat::Png => PngDecoder
            .decode_into_sink(&req, &mut target_size, cancelled, &mut sink)
            .map_err(map_err)?,
        ImageFormat::WebP => WebpDecoder
            .decode_into_sink(&req, &mut target_size, cancelled, &mut sink)
            .map_err(map_err)?,
        ImageFormat::Gif => GifDecoder
            .decode_into_sink(&req, &mut target_size, cancelled, &mut sink)
            .map_err(map_err)?,
        ImageFormat::Jpeg => {
            if let Some(edge) = short_edge {
                match JpegDecoder
                    .try_decode_scaled_sink(&req, edge, &mut target_size, cancelled, &mut sink)
                    .map_err(map_err)?
                {
                    ScaledDecode::Decoded(meta) => Some(meta),
                    ScaledDecode::Cancelled => return Ok(None),
                    ScaledDecode::NeedsFull => {
                        let source = JpegSource::open(&req).map_err(map_err)?;
                        let (w, h) = source.size();
                        if u64::from(w) * u64::from(h) > 8 * 1024 * 1024 {
                            let alloc = sink.alloc.take().ok_or(ViewerError::CorruptData)?;
                            let (uw, uh) = if source.orientation().swaps_axes() {
                                (h, w)
                            } else {
                                (w, h)
                            };
                            let output = target_size(uw, uh);
                            let jpeg = StreamingJpeg {
                                source,
                                journal: None,
                                key: None,
                            };
                            return jpeg.tile_into(
                                path,
                                Detail {
                                    rect: [0, 0, uw, uh],
                                    output,
                                },
                                cancelled,
                                alloc,
                            );
                        }
                        JpegDecoder
                            .decode_full_sink(&req, &mut target_size, cancelled, &mut sink)
                            .map_err(map_err)?
                    }
                }
            } else {
                let source = JpegSource::open(&req).map_err(map_err)?;
                let (w, h) = source.size();
                if u64::from(w) * u64::from(h) > 8 * 1024 * 1024 {
                    let alloc = sink.alloc.take().ok_or(ViewerError::CorruptData)?;
                    let (uw, uh) = if source.orientation().swaps_axes() {
                        (h, w)
                    } else {
                        (w, h)
                    };
                    let output = target_size(uw, uh);
                    let jpeg = StreamingJpeg {
                        source,
                        journal: None,
                        key: None,
                    };
                    return jpeg.tile_into(
                        path,
                        Detail {
                            rect: [0, 0, uw, uh],
                            output,
                        },
                        cancelled,
                        alloc,
                    );
                }
                JpegDecoder
                    .decode_full_sink(&req, &mut target_size, cancelled, &mut sink)
                    .map_err(map_err)?
            }
        }
        _ => {
            let registry = DecoderRegistry::default_registry();
            let decoded =
                decode_with_viewer_resize(&registry, &req, short_edge, true).map_err(map_err)?;
            if cancelled() {
                return Ok(None);
            }
            let (dst_w, dst_h) = target_size(decoded.width, decoded.height);
            let dst = sink
                .alloc(dst_w, dst_h, decoded.orientation)
                .ok_or(ViewerError::CorruptData)?;
            let expected = dst_w as usize * dst_h as usize * 4;
            if dst.len() < expected {
                return Err(ViewerError::CorruptData);
            }
            if (dst_w, dst_h) == (decoded.width, decoded.height) {
                dst[..expected].copy_from_slice(&decoded.rgba);
            } else {
                let mut scaler =
                    AreaDownscaler::new((decoded.width, decoded.height), (dst_w, dst_h))
                        .map_err(|e| ViewerError::Decode(e.to_string()))?;
                let stride = decoded.width as usize * 4;
                for y in 0..decoded.height as usize {
                    if cancelled() {
                        return Ok(None);
                    }
                    scaler.push_rgba_row(
                        &decoded.rgba[y * stride..(y + 1) * stride],
                        false,
                        &mut dst[..expected],
                    );
                }
            }
            Some(DecodedMeta {
                width: dst_w,
                height: dst_h,
                source_size: decoded.source_size,
                orientation: decoded.orientation,
                icc_profile: decoded.icc_profile,
                color_hint: decoded.color_hint,
            })
        }
    };

    let Some(meta) = meta else {
        return Ok(None);
    };
    if cancelled() {
        return Ok(None);
    }
    let target = sink.target.ok_or(ViewerError::CorruptData)?;
    Ok(Some(finalize_target(path, format, meta, target)?))
}

fn open_pixels(
    path: &Path,
    max_pixels: u64,
    short_edge: Option<u32>,
    poison_journal_path: Option<&Path>,
    upload: bool,
) -> Result<ViewerFrame, ViewerError> {
    let (format, meta_key, journal) = check_open_prelude(path, poison_journal_path)?;
    let _poison_guard = journal.as_ref().zip(meta_key).and_then(|(journal, key)| {
        // Only system codecs can take down the whole computer. Waiting for the disk with
        // every photo would be felt when going through a folder.
        match format {
            ImageFormat::Heif | ImageFormat::Avif => journal.guard(key),
            _ => journal.guard_without_sync(key),
        }
        .ok()
    });

    let map_err =
        |e: albumen_decode::DecodeError| ViewerError::from_decode_kind(e.kind(), e.to_string());
    let req = DecodeRequest {
        path: Some(path.to_path_buf()),
        bytes: None,
        format,
        short_edge,
        max_pixels,
        is_cloud_placeholder: false,
    };

    if format == ImageFormat::Jpeg && !upload {
        let source = JpegSource::open(&req).map_err(map_err)?;
        let (width, height) = source.size();
        let (width, height) = if source.orientation().swaps_axes() {
            (height, width)
        } else {
            (width, height)
        };
        return Ok(ViewerFrame {
            path: path.to_owned(),
            width,
            height,
            full_size: (width, height),
            rgba8: Vec::new(),
            format,
            jpeg: Some(Arc::new(StreamingJpeg {
                source,
                journal: poison_journal_path.map(Path::to_owned),
                key: meta_key,
            })),
        });
    }

    if upload
        && format == ImageFormat::Jpeg
        && let Some(edge) = short_edge
        && let ScaledDecode::Decoded(decoded) = JpegDecoder
            .try_decode_scaled_owned(&req, edge, &|| false)
            .map_err(map_err)?
    {
        let target = target_for_size(decoded.width, decoded.height, short_edge, true);
        let pixels = if (decoded.width, decoded.height) == target {
            decoded.rgba
        } else {
            downscale_rgba((decoded.width, decoded.height), &decoded.rgba, target)
                .map_err(|e| ViewerError::Decode(e.to_string()))?
        };
        let meta = DecodedMeta {
            width: target.0,
            height: target.1,
            source_size: decoded.source_size,
            orientation: decoded.orientation,
            icc_profile: decoded.icc_profile,
            color_hint: decoded.color_hint,
        };
        let (vm, rgba8) = finalize_target(path, format, meta, pixels)?;
        return Ok(ViewerFrame {
            path: vm.path,
            width: vm.width,
            height: vm.height,
            full_size: vm.full_size,
            rgba8,
            format: vm.format,
            jpeg: None,
        });
    }

    if upload && format == ImageFormat::Jpeg {
        let source = JpegSource::open(&req).map_err(map_err)?;
        let (width, height) = source.size();
        if u64::from(width) * u64::from(height) > 8 * 1024 * 1024 {
            let (uw, uh) = if source.orientation().swaps_axes() {
                (height, width)
            } else {
                (width, height)
            };
            let output = target_for_size(uw, uh, short_edge, true);
            let jpeg = StreamingJpeg {
                source,
                journal: None,
                key: None,
            };
            let Some((vm, rgba8)) = jpeg.tile_into(
                path,
                Detail {
                    rect: [0, 0, uw, uh],
                    output,
                },
                &|| false,
                alloc_vec,
            )?
            else {
                return Err(ViewerError::CorruptData);
            };
            return Ok(ViewerFrame {
                path: vm.path,
                width: vm.width,
                height: vm.height,
                full_size: vm.full_size,
                rgba8,
                format: vm.format,
                jpeg: None,
            });
        }
    }

    if upload
        && matches!(
            format,
            ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif
        )
    {
        let mut target_size = |w, h| target_for_size(w, h, short_edge, true);
        let mut sink = TargetSink::new(alloc_vec);
        let decoded = match format {
            ImageFormat::Png => PngDecoder
                .decode_into_sink(&req, &mut target_size, &|| false, &mut sink)
                .map_err(map_err)?,
            ImageFormat::WebP => WebpDecoder
                .decode_into_sink(&req, &mut target_size, &|| false, &mut sink)
                .map_err(map_err)?,
            _ => GifDecoder
                .decode_into_sink(&req, &mut target_size, &|| false, &mut sink)
                .map_err(map_err)?,
        };
        let Some(meta) = decoded else {
            return Err(ViewerError::CorruptData);
        };
        let pixels = sink.target.ok_or(ViewerError::CorruptData)?;
        let (vm, rgba8) = finalize_target(path, format, meta, pixels)?;
        return Ok(ViewerFrame {
            path: vm.path,
            width: vm.width,
            height: vm.height,
            full_size: vm.full_size,
            rgba8,
            format: vm.format,
            jpeg: None,
        });
    }

    let registry = DecoderRegistry::default_registry();
    let decoded =
        decode_with_viewer_resize(&registry, &req, short_edge, upload).map_err(map_err)?;
    drop(req);
    let size = (decoded.width, decoded.height);
    let target = target_for_size(size.0, size.1, short_edge, upload);
    let pixels = if size == target {
        decoded.rgba
    } else {
        downscale_rgba(size, &decoded.rgba, target)
            .map_err(|e| ViewerError::Decode(e.to_string()))?
    };
    let meta = DecodedMeta {
        width: target.0,
        height: target.1,
        source_size: decoded.source_size,
        orientation: decoded.orientation,
        icc_profile: decoded.icc_profile,
        color_hint: decoded.color_hint,
    };
    let (vm, rgba8) = finalize_target(path, format, meta, pixels)?;
    Ok(ViewerFrame {
        path: vm.path,
        width: vm.width,
        height: vm.height,
        full_size: vm.full_size,
        rgba8,
        format: vm.format,
        jpeg: None,
    })
}

/// How long the shorter side of a decoded photo stays if `needed` is enough and it `has`
/// more. Small differences are not worth another pass over the pixels.
fn edge_to_keep(needed: u32, has: u32) -> u32 {
    let enough = needed.max(needed.saturating_add(needed / 4).min(ROOM_TO_GROW));
    if has > enough.saturating_add(enough / 4) {
        enough
    } else {
        has
    }
}

/// Crashes of the viewer are recorded apart from those of a scan.
pub(crate) const VIEWER_POISON_SCOPE: &str = "viewer-fast-open";

/// Identifies this state of a file in the journal of crashes.
pub(crate) fn poison_key(scope: &str, path: &Path) -> Option<PoisonKey> {
    fs::symlink_metadata(path).ok().map(|meta| {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        PoisonKey::from_volume_and_path(scope, &path.to_string_lossy(), meta.len(), mtime_ns)
    })
}

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(MediaKind::is_video_extension)
}

/// A file name for sorting as file managers do: letters without their case, and numbers by
/// their value, so that `IMG_2` comes before `IMG_10`.
#[derive(Debug, PartialEq, Eq)]
struct NaturalName(String);

impl NaturalName {
    fn new(path: &Path) -> Self {
        let name = path.file_name().unwrap_or_default();
        Self(name.to_string_lossy().to_lowercase())
    }
}

impl Ord for NaturalName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
        let (mut a, mut b) = (self.0.as_str(), other.0.as_str());
        while let (Some(first_a), Some(first_b)) = (a.chars().next(), b.chars().next()) {
            let (len_a, len_b) = (digits(a), digits(b));
            let order = if len_a > 0 && len_b > 0 {
                let (number_a, number_b) = (&a[..len_a], &b[..len_b]);
                (a, b) = (&a[len_a..], &b[len_b..]);
                let value = |number: &str| number.trim_start_matches('0').to_owned();
                let (value_a, value_b) = (value(number_a), value(number_b));
                let order = value_a.len().cmp(&value_b.len());
                order.then_with(|| value_a.cmp(&value_b))
            } else {
                (a, b) = (&a[first_a.len_utf8()..], &b[first_b.len_utf8()..]);
                first_a.cmp(&first_b)
            };
            if order.is_ne() {
                return order;
            }
        }
        a.len().cmp(&b.len()).then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for NaturalName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Lists the images and videos in the folder of `path`, in the order in which a file manager
/// shows them, **without opening any file contents**. Slow on network drives.
pub fn enumerate_siblings(path: &Path) -> Vec<PathBuf> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(parent) else {
        return out;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let candidate = entry.path();
        let ext = candidate.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ImageFormat::from_extension(ext) != ImageFormat::Unknown
            || MediaKind::is_video_extension(ext)
        {
            out.push(candidate);
        }
    }
    out.sort_by_cached_key(|path| (NaturalName::new(path), path.clone()));
    out
}

/// Pure geometric pan/zoom state for the quick viewer (zero NaN/inf).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewerViewport {
    pub image_width: f64,
    pub image_height: f64,
    pub viewport_width: f64,
    pub viewport_height: f64,
    /// Scale factor mapping image pixels to logical viewport pixels.
    pub zoom: f64,
    /// Pan offset relative to the centered image origin (logical px).
    pub pan_x: f64,
    pub pan_y: f64,
    pub fitted: bool,
}

impl Default for ViewerViewport {
    fn default() -> Self {
        Self {
            image_width: 0.0,
            image_height: 0.0,
            viewport_width: 0.0,
            viewport_height: 0.0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            fitted: true,
        }
    }
}

impl ViewerViewport {
    /// Creates a fit-to-window viewport for the given image and window dimensions.
    pub fn new(image_w: u32, image_h: u32, viewport_w: f64, viewport_h: f64) -> Self {
        let mut vp = Self {
            image_width: f64::from(image_w),
            image_height: f64::from(image_h),
            viewport_width: sanitize_dim(viewport_w),
            viewport_height: sanitize_dim(viewport_h),
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            fitted: true,
        };
        vp.fit_to_window();
        vp
    }

    /// Scale at which the whole image is visible. Small images keep their actual size
    /// instead of being blown up.
    pub fn fit_zoom(&self) -> f64 {
        if self.image_width <= 0.0
            || self.image_height <= 0.0
            || self.viewport_width <= 0.0
            || self.viewport_height <= 0.0
        {
            return 1.0;
        }
        let sx = self.viewport_width / self.image_width;
        let sy = self.viewport_height / self.image_height;
        sx.min(sy).clamp(MIN_FIT_ZOOM, 1.0)
    }

    /// Resets pan/zoom so the entire image is centered and visible.
    pub fn fit_to_window(&mut self) {
        self.zoom = self.fit_zoom();
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.fitted = true;
    }

    /// Zoom as shown to the user: 1.0 is the whole image, as large as it fits.
    pub fn scale(&self) -> f64 {
        self.zoom / self.fit_zoom()
    }

    /// Goes to the next round zoom level, around the center.
    pub fn zoom_step(&mut self, closer: bool) {
        let scale = self.scale();
        let next = if closer {
            ZOOM_STEPS.iter().find(|&&step| step > scale * 1.01)
        } else {
            ZOOM_STEPS.iter().rfind(|&&step| step < scale * 0.99)
        };
        if let Some(next) = next {
            let center = (self.viewport_width * 0.5, self.viewport_height * 0.5);
            self.zoom_at_cursor(next / scale, center.0, center.1);
        }
    }

    /// Switches between the whole image and one image pixel per screen pixel.
    pub fn toggle_actual_size(&mut self) {
        if self.fitted {
            self.actual_pixels_1to1();
        } else {
            self.fit_to_window();
        }
    }

    /// Sets zoom to 1:1 physical-logical pixel mapping, centered.
    pub fn actual_pixels_1to1(&mut self) {
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.fitted = false;
        self.clamp_pan();
    }

    /// Switches between the whole image and a closer look at the given point: the actual
    /// size, or twice the current one if the image is small.
    pub fn toggle_zoom(&mut self, x: f64, y: f64) {
        if !self.fitted {
            self.fit_to_window();
            return;
        }
        let closer = if self.zoom < 0.8 {
            1.0
        } else {
            self.zoom * 2.0
        };
        self.zoom_at_cursor(closer / self.zoom, x, y);
    }

    /// Updates viewport dimensions, keeping fit-to-window images fitted.
    pub fn set_viewport_size(&mut self, width: f64, height: f64) {
        self.viewport_width = sanitize_dim(width);
        self.viewport_height = sanitize_dim(height);
        if self.fitted {
            self.fit_to_window();
        } else {
            self.clamp_pan();
        }
    }

    /// Zooms by `factor` while keeping the image point beneath `(cursor_x, cursor_y)`
    /// fixed in viewport space.
    pub fn zoom_at_cursor(&mut self, factor: f64, cursor_x: f64, cursor_y: f64) {
        if !factor.is_finite()
            || factor <= 0.0
            || self.image_width <= 0.0
            || self.image_height <= 0.0
        {
            return;
        }
        let cx = if cursor_x.is_finite() {
            cursor_x
        } else {
            self.viewport_width * 0.5
        };
        let cy = if cursor_y.is_finite() {
            cursor_y
        } else {
            self.viewport_height * 0.5
        };
        let fit = self.fit_zoom();
        let (least, most) = (
            fit * ZOOM_STEPS[0],
            (fit * ZOOM_STEPS[ZOOM_STEPS.len() - 1]).max(PIXEL_PEEPING_ZOOM),
        );
        let old_zoom = self.zoom.clamp(least, most);
        let new_zoom = (old_zoom * factor).clamp(least, most);
        if (new_zoom - old_zoom).abs() < 1e-9 {
            return;
        }
        // The wheel stops at the whole image on its way, so that it is easy to return to.
        let passes_fit = (old_zoom < fit * 0.999) != (new_zoom < fit * 0.999)
            && (old_zoom > fit * 1.001) != (new_zoom > fit * 1.001);
        if passes_fit || (new_zoom / fit - 1.0).abs() < 0.01 {
            self.fit_to_window();
            return;
        }

        // Convert cursor offset from viewport center to image coordinates before zoom.
        let vx = cx - self.viewport_width * 0.5;
        let vy = cy - self.viewport_height * 0.5;
        let img_x = (vx - self.pan_x) / old_zoom;
        let img_y = (vy - self.pan_y) / old_zoom;

        self.zoom = new_zoom;
        self.pan_x = vx - img_x * new_zoom;
        self.pan_y = vy - img_y * new_zoom;
        self.fitted = false;
        self.clamp_pan();
    }

    /// Translates the pan offset by `(dx, dy)` and clamps within image edges.
    pub fn pan_by(&mut self, dx: f64, dy: f64) {
        if dx.is_finite() {
            self.pan_x += dx;
        }
        if dy.is_finite() {
            self.pan_y += dy;
        }
        self.clamp_pan();
    }

    /// Returns the rendered image rectangle `(x, y, width, height)` in viewport coordinates.
    pub fn image_rect(&self) -> (f64, f64, f64, f64) {
        let w = (self.image_width * self.zoom).max(0.0);
        let h = (self.image_height * self.zoom).max(0.0);
        let x = (self.viewport_width - w) * 0.5 + self.pan_x;
        let y = (self.viewport_height - h) * 0.5 + self.pan_y;
        (x, y, w, h)
    }

    /// Clamps pan so an image larger than the viewport cannot be dragged off-screen,
    /// and a smaller image remains centered on that axis.
    pub fn clamp_pan(&mut self) {
        let max_pan_x = ((self.image_width * self.zoom - self.viewport_width) * 0.5).max(0.0);
        let max_pan_y = ((self.image_height * self.zoom - self.viewport_height) * 0.5).max(0.0);
        self.pan_x = if self.pan_x.is_finite() {
            self.pan_x.clamp(-max_pan_x, max_pan_x)
        } else {
            0.0
        };
        self.pan_y = if self.pan_y.is_finite() {
            self.pan_y.clamp(-max_pan_y, max_pan_y)
        } else {
            0.0
        };
    }
}

fn sanitize_dim(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_thumb::apply_orientation_rgba_owned;

    #[test]
    fn detail_never_uploads_the_full_sensor_or_an_oversized_panorama() {
        for (w, h) in [
            (6944, 9280),
            (9280, 6944),
            (8192, 8193),
            (65535, 1),
            (1, 65535),
        ] {
            for max in [1024, 2048, 4096] {
                let (a, b) = bounded((w, h), max);
                assert!(a.max(b) <= max && a * b <= 8 * 1024 * 1024);
                let mut view = ViewerViewport::new(w, h, 1600., 960.);
                for i in 0..32 {
                    view.zoom_at_cursor(1.3, 800., 480.);
                    view.pan_by(if i % 2 == 0 { 100000. } else { -100000. }, -347.);
                    let d = Detail::visible(view, 2., max).unwrap();
                    let [x, y, u, v] = d.rect;
                    assert!(x + u <= w && y + v <= h && u > 0 && v > 0);
                    assert!(d.output.0.max(d.output.1) <= max);
                }
            }
        }
    }

    #[test]
    #[ignore = "requires the synthetic 64MP orange JPEG fixtures"]
    fn synthetic_sensor_zoom_and_pan() {
        let dir = PathBuf::from(std::env::var_os("ALBUMEN_SYNTHETIC").unwrap());
        for (w, h) in [(6944, 9280), (9280, 6944)] {
            let path = dir.join(format!("{w}x{h}.jpg"));
            let preview =
                fast_open_image(&path, DEFAULT_VIEWER_MAX_PIXELS, Some(850), None).unwrap();
            assert_eq!(preview.full_size, (w, h));
            assert!(preview.width.max(preview.height) <= texture_edge());
            let source = detail_source(&path, None, None).unwrap();
            assert_eq!((source.width, source.height), (w, h));
            let mut view = ViewerViewport::new(w, h, 780., 540.);
            for n in 0..9 {
                view.zoom_at_cursor(1.65, 390., 270.);
                view.pan_by(if n % 2 == 0 { 480. } else { -600. }, -120.);
                let tile = Detail::visible(view, 1.5, texture_edge())
                    .unwrap()
                    .extract(&source)
                    .unwrap();
                assert!(tile.width.max(tile.height) <= texture_edge());
                assert!(
                    tile.rgba8
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .step_by(257)
                        .all(|p| p[0] > 230
                            && p[1] > 135
                            && p[1] < 200
                            && p[2] < 25
                            && p[3] == 255)
                );
            }
        }
    }

    #[test]
    fn streamed_jpeg_matches_full_pixels_for_all_exif_transforms() {
        use albumen_decode::{Decoder, JpegDecoder};
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("turn.jpg");
        let pixels: Vec<_> = (0..79 * 53)
            .flat_map(|i| [i as u8, (i / 2) as u8, (i * 11) as u8, 255])
            .collect();
        let base = albumen_thumb::encode_srgb_jpeg(79, 53, &pixels, 93).unwrap();
        for tag in 1..=8 {
            let mut exif = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0".to_vec();
            exif.extend([tag, 0, 0, 0, 0, 0, 0]);
            let mut data = base[..2].to_vec();
            data.extend([0xff, 0xe1]);
            data.extend(((exif.len() + 2) as u16).to_be_bytes());
            data.extend(exif);
            data.extend(&base[2..]);
            fs::File::create(&path).unwrap().write_all(&data).unwrap();
            let req = DecodeRequest::from_path(path.clone(), ImageFormat::Jpeg, 79 * 53);
            let decoded = JpegDecoder.decode(&req).unwrap();
            assert_eq!(decoded.orientation.as_u8(), tag);
            let (width, height, rgba) =
                apply_orientation_rgba_owned(79, 53, decoded.rgba, decoded.orientation).unwrap();
            let source = detail_source(&path, None, None).unwrap();
            assert!(source.rgba8.is_empty());
            assert_eq!(source.full_size, (width, height));
            for (rect, output) in [
                ([7, 3, 37, 23], (37, 23)),
                ([width - 9, height - 2, 9, 2], (9, 2)),
                ([0, 0, width, height], (19, 13)),
                ([3, 9, 45, 39], (29, 16)),
                ([0, 0, 1, 1], (1, 1)),
            ] {
                let tile = Detail { rect, output }.extract(&source).unwrap();
                let expected =
                    albumen_thumb::resize::region_rgba((width, height), &rgba, rect, output)
                        .unwrap();
                assert_eq!((tile.width, tile.height), output);
                let delta = expected
                    .iter()
                    .zip(&tile.rgba8)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max()
                    .unwrap();
                assert_eq!(delta, 0, "tag {tag}, rect {rect:?}");
            }
            assert!(
                Detail {
                    rect: [0, 0, 0, 1],
                    output: (1, 1)
                }
                .extract(&source)
                .is_err()
            );
        }
    }

    #[test]
    fn a_small_move_needs_no_other_detail() {
        let mut view = ViewerViewport::new(9280, 6944, 1920., 1080.);
        view.actual_pixels_1to1();
        for limit in [2048, 4096, 8192] {
            let detail = Detail::visible(view, 1., limit).unwrap();
            assert!(detail.suffices(view, 1., limit), "{limit}");
            assert_eq!(detail.output, (detail.rect[2], detail.rect[3]), "sharp");
            assert!(detail.output.0 <= limit && detail.output.1 <= limit);
        }
        let detail = Detail::visible(view, 1., 4096).unwrap();
        let mut moved = view;
        moved.pan_by(300., -200.);
        assert!(detail.suffices(moved, 1., 4096));
        moved.pan_by(900., 0.);
        assert!(!detail.suffices(moved, 1., 4096));
        // Closer to a photo that is shown smaller than it is, more of it can be seen.
        let mut fitted = view;
        fitted.fit_to_window();
        let overview = Detail::visible(fitted, 1., 4096).unwrap();
        assert!(!overview.suffices(view, 1., 4096));
    }

    #[test]
    fn detail_preserves_the_requested_pixels() {
        let source = ViewerFrame {
            path: "grid.png".into(),
            width: 4,
            height: 3,
            full_size: (4, 3),
            rgba8: (0..12).flat_map(|v| [v, v, v, 255]).collect(),
            format: ImageFormat::Png,
            jpeg: None,
        };
        let d = Detail {
            rect: [1, 1, 2, 2],
            output: (2, 2),
        };
        let tile = d.extract(&source).unwrap();
        assert_eq!(
            tile.rgba8
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0])
                .collect::<Vec<_>>(),
            [5, 6, 9, 10]
        );
    }

    #[test]
    fn viewport_fit_1to1_and_extreme_aspects() {
        let mut vp = ViewerViewport::new(4000, 2000, 1000.0, 800.0);
        assert!((vp.zoom - 0.25).abs() < 1e-6);
        let (x, y, w, h) = vp.image_rect();
        assert!((w - 1000.0).abs() < 1e-6);
        assert!((h - 500.0).abs() < 1e-6);
        assert!((x - 0.0).abs() < 1e-6);
        assert!((y - 150.0).abs() < 1e-6);

        vp.actual_pixels_1to1();
        assert!((vp.zoom - 1.0).abs() < 1e-6);
        assert!(!vp.fitted);

        // Extreme panorama clamped cleanly inside finite bounds.
        let pano = ViewerViewport::new(20_000, 100, 1200.0, 800.0);
        assert!((pano.zoom - 0.06).abs() < 1e-6);
        assert!(pano.image_rect().2.is_finite());

        // Zero/NaN viewport dimensions never produce NaN/inf.
        let mut empty = ViewerViewport::new(0, 0, f64::NAN, -10.0);
        empty.zoom_at_cursor(f64::INFINITY, f64::NAN, 10.0);
        empty.pan_by(f64::NAN, f64::NEG_INFINITY);
        assert!(empty.zoom.is_finite());
        assert_eq!(empty.pan_x, 0.0);
        assert_eq!(empty.pan_y, 0.0);
    }

    #[test]
    fn the_whole_image_is_100_percent() {
        let mut vp = ViewerViewport::new(4000, 2000, 1000.0, 800.0);
        assert_eq!(vp.scale(), 1.0);
        vp.zoom_step(true);
        assert!((vp.scale() - 1.25).abs() < 1e-9);
        vp.zoom_step(false);
        assert!(vp.fitted);
        vp.zoom_step(false);
        assert!((vp.scale() - 0.75).abs() < 1e-9 && !vp.fitted);
        // The wheel does not run past the whole image.
        vp.zoom_at_cursor(2.0, 10.0, 10.0);
        assert!(vp.fitted && vp.scale() == 1.0);
        for _ in 0..40 {
            vp.zoom_step(false);
        }
        assert!((vp.scale() - 0.1).abs() < 1e-9);
        vp.toggle_actual_size();
        assert!(vp.fitted);
        vp.toggle_actual_size();
        assert_eq!(vp.zoom, 1.0);
        assert_eq!(vp.scale(), 4.0);

        // Small images are shown at their actual size.
        assert_eq!(ViewerViewport::new(100, 50, 1000.0, 800.0).zoom, 1.0);
    }

    #[test]
    fn cursor_anchored_zoom_keeps_point_fixed() {
        let mut vp = ViewerViewport::new(2000, 1000, 1000.0, 500.0);
        vp.actual_pixels_1to1();
        // Cursor at (700, 300) before zooming in 2x.
        let (cx, cy) = (700.0, 300.0);
        let (rx0, ry0, _, _) = vp.image_rect();
        let img_u = (cx - rx0) / vp.zoom;
        let img_v = (cy - ry0) / vp.zoom;

        vp.zoom_at_cursor(2.0, cx, cy);
        let (rx1, ry1, _, _) = vp.image_rect();
        let img_u_after = (cx - rx1) / vp.zoom;
        let img_v_after = (cy - ry1) / vp.zoom;
        assert!((img_u - img_u_after).abs() < 1e-6);
        assert!((img_v - img_v_after).abs() < 1e-6);

        // Panning past image edge clamps tightly.
        vp.pan_by(100_000.0, -100_000.0);
        let (rx_c, ry_c, rw_c, rh_c) = vp.image_rect();
        assert!((rx_c - 0.0).abs() < 1e-6);
        assert!((ry_c + rh_c - 500.0).abs() < 1e-6);
        assert!(rw_c > 1000.0);
    }

    #[test]
    fn a_decoded_photo_has_the_pixels_that_the_window_needs() {
        // A small window leaves room to grow, a large one is matched exactly.
        assert_eq!(edge_to_keep(760, 2160), 950);
        assert_eq!(edge_to_keep(2160, 3024), 2160);
        // Never fewer than needed, and nothing is done for a small gain.
        assert_eq!(edge_to_keep(760, 1080), 1080);
        assert_eq!(edge_to_keep(2160, 2160), 2160);
        assert_eq!(edge_to_keep(900, 400), 400);
        for needed in (100..3000).step_by(50) {
            for has in (100..6000).step_by(70) {
                let kept = edge_to_keep(needed, has);
                assert!(kept == has || kept >= needed);
                assert!(f64::from(kept) <= f64::from(needed.max(ROOM_TO_GROW)) * 1.25);
            }
        }
    }

    #[test]
    fn every_format_is_reduced_to_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let (width, height) = (600, 400);
        let rgba = [90, 120, 200, 255].repeat(width as usize * height as usize);
        let path = dir.path().join("a.jpg");
        let jpeg = albumen_thumb::encode_srgb_jpeg(width, height, &rgba, 90).unwrap();
        std::io::Write::write_all(&mut fs::File::create(&path).unwrap(), &jpeg).unwrap();
        // Between the sizes that the JPEG decoder has to offer.
        let open = |edge| fast_open_image(&path, DEFAULT_VIEWER_MAX_PIXELS, edge, None).unwrap();
        let small = open(Some(110));
        assert_eq!((small.width, small.height), (207, 137));
        assert_eq!(small.full_size, (600, 400));
        assert_eq!(small.rgba8.len(), 207 * 137 * 4);
        assert_eq!((open(None).width, open(Some(390)).width), (600, 600));
    }

    #[test]
    fn fast_open_rejects_unknown_and_missing_cleanly() {
        let err = fast_open_image(
            Path::new("file.unknown"),
            DEFAULT_VIEWER_MAX_PIXELS,
            None,
            None,
        );
        assert!(matches!(err, Err(ViewerError::UnsupportedFormat)));

        let missing = fast_open_image(
            Path::new("definitely-does-not-exist-albumen.jpg"),
            DEFAULT_VIEWER_MAX_PIXELS,
            None,
            None,
        );
        assert!(matches!(missing, Err(ViewerError::Io(_))));
    }

    #[test]
    fn names_sort_like_in_a_file_manager() {
        let sorted = [
            "1.jpg",
            "IMG_2.jpg",
            "img_02b.jpg",
            "IMG_10.jpg",
            "IMG_100.jpg",
            "旅行.jpg",
        ];
        let mut names: Vec<&str> = sorted.into_iter().rev().collect();
        names.sort_by_cached_key(|name| NaturalName::new(Path::new(name)));
        assert_eq!(names, sorted);
        let key = |name: &str| NaturalName::new(Path::new(name));
        assert_ne!(key("a1"), key("a01"), "different names are never equal");
        assert!(key("a1").cmp(&key("a01")).is_ne());
        assert!(key("99999999999999999999999.jpg") < key("100000000000000000000000.jpg"));
    }

    #[test]
    fn enumerate_siblings_filters_and_sorts_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("b_img.PNG");
        let b = dir.path().join("A_img.jpg");
        let c = dir.path().join("notes.txt");
        fs::File::create(&a).unwrap();
        fs::File::create(&b).unwrap();
        fs::File::create(&c).unwrap();
        for name in ["c.MOV", "d.mP4", "e.M4V", "f.mp4.bak"] {
            fs::File::create(dir.path().join(name)).unwrap();
        }

        let siblings = enumerate_siblings(&a);
        assert_eq!(siblings.len(), 5);
        assert!(siblings[2..].iter().all(|p| is_video(p)));
        assert_eq!(siblings[0].file_name().unwrap(), "A_img.jpg");
        assert_eq!(siblings[1].file_name().unwrap(), "b_img.PNG");
    }

    #[test]
    fn fast_open_rejects_already_poisoned_file_without_decoding_or_appending() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("crash.jpg");
        fs::File::create(&img_path).unwrap();
        let journal_path = dir.path().join("poison.journal");

        let meta = fs::symlink_metadata(&img_path).unwrap();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        let key = PoisonKey::from_volume_and_path(
            "viewer-fast-open",
            &img_path.to_string_lossy(),
            meta.len(),
            mtime_ns,
        );
        let journal = PoisonJournal::open(&journal_path).unwrap();
        let _ = journal.begin_attempt(key).unwrap();
        drop(journal);
        let before_len = fs::metadata(&journal_path).unwrap().len();

        let err = fast_open_image(
            &img_path,
            DEFAULT_VIEWER_MAX_PIXELS,
            None,
            Some(&journal_path),
        )
        .expect_err("poisoned file must be blocked");
        assert!(matches!(err, ViewerError::Poisoned));
        assert_eq!(fs::metadata(&journal_path).unwrap().len(), before_len);
    }

    #[test]
    fn fast_open_image_into_and_extract_into_match_owned_and_cancel_cleanly() {
        struct CustomBuf(Vec<u8>);
        impl RgbaTarget for CustomBuf {
            fn as_bytes_mut(&mut self) -> &mut [u8] {
                &mut self.0
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (width, height) = (120u32, 80u32);
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|i| [(i * 7) as u8, (i * 13) as u8, (i * 29) as u8, 255])
            .collect();
        let jpg_path = dir.path().join("sample.jpg");
        let jpeg = albumen_thumb::encode_srgb_jpeg(width, height, &rgba, 92).unwrap();
        std::io::Write::write_all(&mut fs::File::create(&jpg_path).unwrap(), &jpeg).unwrap();

        let expected =
            fast_open_image(&jpg_path, DEFAULT_VIEWER_MAX_PIXELS, Some(40), None).unwrap();
        let mut alloc_dims = None;
        let (meta, buf) = fast_open_image_into(
            &jpg_path,
            DEFAULT_VIEWER_MAX_PIXELS,
            Some(40),
            None,
            &|| false,
            |w, h| {
                alloc_dims = Some((w, h));
                CustomBuf(vec![0u8; w as usize * h as usize * 4])
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(alloc_dims, Some((expected.width, expected.height)));
        assert_eq!((meta.width, meta.height), (expected.width, expected.height));
        assert_eq!(meta.full_size, expected.full_size);
        assert_eq!(buf.0, expected.rgba8);

        let cancelled = fast_open_image_into(
            &jpg_path,
            DEFAULT_VIEWER_MAX_PIXELS,
            Some(40),
            None,
            &|| true,
            |w, h| CustomBuf(vec![0u8; w as usize * h as usize * 4]),
        )
        .unwrap();
        assert!(cancelled.is_none());

        let source = detail_source(&jpg_path, None, None).unwrap();
        let detail = Detail {
            rect: [10, 12, 48, 32],
            output: (24, 16),
        };
        let exp_tile = detail.extract(&source).unwrap();
        let (tile_meta, tile_buf) = detail
            .extract_into(&source, &|| false, |w, h| {
                CustomBuf(vec![0u8; w as usize * h as usize * 4])
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            (tile_meta.width, tile_meta.height),
            (exp_tile.width, exp_tile.height)
        );
        assert_eq!(tile_buf.0, exp_tile.rgba8);
        assert!(
            detail
                .extract_into(&source, &|| true, |w, h| {
                    CustomBuf(vec![0u8; w as usize * h as usize * 4])
                })
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn viewer_uses_decode_with_resize_and_matches_downscale_rgba() {
        use albumen_decode::{DecodeError, DecodedImage, Decoder, RgbaResizer};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SpyHeif {
            w: u32,
            h: u32,
            pixels: Vec<u8>,
            used_resize: Arc<AtomicBool>,
            should_panic: bool,
        }

        impl Decoder for SpyHeif {
            fn supports(&self, fmt: ImageFormat) -> bool {
                matches!(fmt, ImageFormat::Heif | ImageFormat::Avif)
            }

            fn decode(&self, _req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
                panic!("viewer must call decode_with_resize instead of decode");
            }

            fn decode_with_resize(
                &self,
                _req: &DecodeRequest,
                resize: RgbaResizer,
            ) -> Result<DecodedImage, DecodeError> {
                self.used_resize.store(true, Ordering::Release);
                if self.should_panic {
                    panic!("simulated decoder panic");
                }
                let stride = self.w as usize * 4;
                let (width, height, rgba) = resize((self.w, self.h), &|y| {
                    &self.pixels[y * stride..(y + 1) * stride]
                })
                .expect("expected viewer resizer to downscale");
                Ok(DecodedImage {
                    width,
                    height,
                    source_size: (self.w, self.h),
                    rgba,
                    orientation: Orientation::IDENTITY,
                    icc_profile: None,
                    color_hint: ColorSpaceHint::Srgb,
                })
            }
        }

        let (w, h) = (800u32, 600u32);
        let pixels: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let a = if (i % w) < 200 { 128 } else { 255 };
                [(i * 7) as u8, (i * 13) as u8, (i * 29) as u8, a]
            })
            .collect();
        let used = Arc::new(AtomicBool::new(false));
        let mut reg = DecoderRegistry::new();
        reg.register(Box::new(SpyHeif {
            w,
            h,
            pixels: pixels.clone(),
            used_resize: Arc::clone(&used),
            should_panic: false,
        }));
        let req = DecodeRequest::from_bytes(Vec::new(), ImageFormat::Heif, 1_000_000);
        let decoded = decode_with_viewer_resize(&reg, &req, Some(200), true).unwrap();
        assert!(used.load(Ordering::Acquire));
        let expected_size = target_for_size(w, h, Some(200), true);
        assert_eq!((decoded.width, decoded.height), expected_size);
        assert_eq!(decoded.source_size, (w, h));
        let expected_px = downscale_rgba((w, h), &pixels, expected_size).unwrap();
        assert_eq!(decoded.rgba, expected_px);
        assert!(VIEWER_RESIZE_SPEC.with(std::cell::Cell::get).is_none());

        // Panic inside decode_with_resize must restore thread-local resize spec.
        let mut panic_reg = DecoderRegistry::new();
        panic_reg.register(Box::new(SpyHeif {
            w,
            h,
            pixels,
            used_resize: Arc::new(AtomicBool::new(false)),
            should_panic: true,
        }));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = decode_with_viewer_resize(&panic_reg, &req, Some(200), false);
        }));
        assert!(res.is_err());
        assert!(VIEWER_RESIZE_SPEC.with(std::cell::Cell::get).is_none());
    }
}
