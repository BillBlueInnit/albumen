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

use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_jobs::{PoisonJournal, PoisonKey, read_unmatched_begins};
use albumen_model::{DecodeErrorKind, ImageFormat, MediaKind};
use albumen_scan::read_local_file;
use albumen_thumb::color::{ColorConvertOutcome, to_srgb_rgba};
use albumen_thumb::orient::apply_orientation_rgba_owned;
use thiserror::Error;

/// Default maximum pixel count for fast viewer decode (128 MP ≈ 512 MiB RGBA).
pub const DEFAULT_VIEWER_MAX_PIXELS: u64 = 128_000_000;

/// Larger files are decoded from disk at full size.
const MAX_IN_MEMORY: u64 = 256 << 20;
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

/// Upright, sRGB RGBA8 frame ready for upload to `slint::Image`.
#[derive(Debug, Clone)]
pub struct ViewerFrame {
    pub path: PathBuf,
    /// Size of the pixels in `rgba8`.
    pub width: u32,
    pub height: u32,
    /// Size of the photo, which may be larger.
    pub full_size: (u32, u32),
    pub rgba8: Vec<u8>,
    pub color_outcome: ColorConvertOutcome,
    pub format: ImageFormat,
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

/// Decodes `path` directly to upright sRGB RGBA8 without opening any SQLite DB.
///
/// When `poison_journal_path` is provided, rejects keys already present in
/// unmatched `BEGIN` records with [`ViewerError::Poisoned`] **before** invoking
/// any decoder, then wraps fresh decodes in a v2 `PoisonGuard`.
///
/// With `short_edge`, the frame may have fewer pixels than the photo, as long as its
/// shorter side has that many. A photo that fills the screen needs no more, and saves
/// three quarters of the memory.
pub fn fast_open_image(
    path: &Path,
    max_pixels: u64,
    short_edge: Option<u32>,
    poison_journal_path: Option<&Path>,
) -> Result<ViewerFrame, ViewerError> {
    let poisoned = load_poisoned_keys(poison_journal_path);
    fast_open_image_checked(path, max_pixels, short_edge, poison_journal_path, &poisoned)
}

/// Same as [`fast_open_image`], reusing a caller-loaded `poisoned` blocklist so
/// repeated sibling opens avoid rescanning `poison.journal`.
pub fn fast_open_image_checked(
    path: &Path,
    max_pixels: u64,
    short_edge: Option<u32>,
    poison_journal_path: Option<&Path>,
    poisoned: &HashSet<PoisonKey>,
) -> Result<ViewerFrame, ViewerError> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let format = ImageFormat::from_extension(ext);
    if format == ImageFormat::Unknown {
        return Err(ViewerError::UnsupportedFormat);
    }

    let meta_key = viewer_poison_key(path);

    if let Some(key) = meta_key
        && poisoned.contains(&key)
    {
        return Err(ViewerError::Poisoned);
    }

    let journal = poison_journal_path.and_then(|p| PoisonJournal::open(p).ok());
    let _poison_guard = journal
        .as_ref()
        .zip(meta_key)
        .and_then(|(j, key)| j.guard(key).ok());

    let registry = DecoderRegistry::default_registry();
    let mut req = DecodeRequest::from_path(path.to_path_buf(), format, max_pixels);
    if short_edge.is_some() {
        req.short_edge = short_edge;
        // Only decoders that have the whole file can leave out detail.
        req.bytes = read_local_file(path, MAX_IN_MEMORY).ok().flatten();
    }
    let mut decoded = registry
        .decode(&req)
        .map_err(|e| ViewerError::from_decode_kind(e.kind(), e.to_string()))?;

    // Free encoded input before orientation may need another full pixel buffer.
    drop(req);
    let full_size = if decoded.orientation.as_u8() >= 5 {
        (decoded.source_size.1, decoded.source_size.0)
    } else {
        decoded.source_size
    };
    let color_outcome = to_srgb_rgba(
        &mut decoded.rgba,
        decoded.icc_profile.as_deref(),
        decoded.color_hint,
    );
    let (width, height, rgba8) = apply_orientation_rgba_owned(
        decoded.width,
        decoded.height,
        decoded.rgba,
        decoded.orientation,
    )
    .map_err(|e| ViewerError::Decode(e.to_string()))?;

    Ok(ViewerFrame {
        path: path.to_path_buf(),
        width,
        height,
        full_size,
        rgba8,
        color_outcome,
        format,
    })
}

pub(crate) fn viewer_poison_key(path: &Path) -> Option<PoisonKey> {
    fs::symlink_metadata(path).ok().map(|meta| {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok())
            .unwrap_or(0);
        PoisonKey::from_volume_and_path(
            "viewer-fast-open",
            &path.to_string_lossy(),
            meta.len(),
            mtime_ns,
        )
    })
}

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(MediaKind::is_video_extension)
}

/// Enumerates sibling images and videos in `path`'s parent directory in deterministic
/// case-insensitive filename order **without opening any file contents**.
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
    out.sort_by(|a, b| {
        let na = a
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let nb = b
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        na.cmp(&nb).then_with(|| a.cmp(b))
    });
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
}
