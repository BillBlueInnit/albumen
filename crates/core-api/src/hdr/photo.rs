//! HDR photo probing and linear-light decoding (ADR 0014).
//!
//! Public API contract (shared with the display half in `hdr/screen.rs`):
//! - [`HdrKind`]
//! - [`kind`]
//! - [`HdrPhoto`]
//! - [`load`]
//!
//! Output pixels are upright RGBA IEEE 754 binary16 values in extended linear BT.709
//! (scRGB / extended linear sRGB) where `1.0` = ITU-R BT.2408-7 diffuse white (203 cd/m²),
//! wide-gamut values may be negative, highlights exceed `1.0`, and alpha is always `1.0`.

mod apple;
mod color;
mod gainmap;
mod isobmff;
mod jpeg;
mod png;

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use albumen_decode::JpegDecoder;
use albumen_jobs::{PoisonJournal, PoisonKey};
use albumen_model::ImageFormat;

use crate::metadata_api::probe_is_cloud_placeholder;
use crate::paths::AppPaths;
use crate::viewer::{DEFAULT_VIEWER_MAX_PIXELS, ViewerError, load_poisoned_keys, poison_key};

use self::color::{apply_eetf_in_place, icc_to_bt709_matrix};
use self::gainmap::{BaseImage, GainMapImage, apply_gain_map_u8};
use self::isobmff::parse_isobmff_hdr;
use self::jpeg::resolve_jpeg_gain_map;
use self::png::{decode_png_hdr, probe_png_kind};

/// Maximum encoded file size opened for HDR decoding (`256 MiB`, matching `viewer.rs`).
const MAX_HDR_FILE_BYTES: u64 = 256 << 20;
/// Fast header read size for `kind()`.
const HEADER_PROBE_BYTES: usize = 256 * 1024;
/// Upper bound when growing header probe for files with large ICC/meta boxes.
const MAX_PROBE_BYTES: usize = 16 * 1024 * 1024;
/// Distinct poison scope so concurrent `viewer.rs` decodes never cross-trigger.
const HDR_POISON_SCOPE: &str = "hdr-decode";

/// Kind of HDR encoding detected in a photo's container header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrKind {
    Pq,
    Hlg,
    GainMap,
}

/// Decoded HDR photo ready for direct display scaling (no further tone mapping required).
#[derive(Debug, Clone)]
pub struct HdrPhoto {
    pub width: u32,
    pub height: u32,
    pub full_size: (u32, u32),
    /// RGBA, IEEE 754 binary16 bits, linear light, BT.709 primaries (extended linear sRGB).
    /// `1.0` = UI white (BT.2408 203 cd/m²). Wide-gamut values may be negative, highlights > 1.
    /// Alpha is always `1.0` (`0x3C00`).
    pub pixels: Vec<u16>,
    /// Brightest content luminance as a multiple of UI white (metadata for the display).
    pub peak: f32,
}

/// 只看文件头，几毫秒内回答。不是 HDR 就是 None。
pub fn kind(path: &Path) -> Option<HdrKind> {
    if !matches!(probe_is_cloud_placeholder(path), Ok(false)) {
        return None;
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let format = ImageFormat::from_extension(ext);
    let file = open_local_file(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len == 0 || file_len > MAX_HDR_FILE_BYTES {
        return None;
    }
    match format {
        ImageFormat::Png => probe_png_kind(BufReader::new(file)),
        ImageFormat::Jpeg => {
            let mut file = file;
            let mut limit = HEADER_PROBE_BYTES.min(file_len as usize);
            loop {
                file.seek(SeekFrom::Start(0)).ok()?;
                let head = read_prefix(&file, limit)?;
                if let Some(meta) = self::jpeg::parse_jpeg_header(&head) {
                    return meta
                        .looks_like_gain_map_header()
                        .then_some(HdrKind::GainMap);
                }
                if limit >= file_len as usize
                    || limit >= MAX_PROBE_BYTES
                    || !head.starts_with(&[0xFF, 0xD8])
                {
                    return None;
                }
                let next = (limit * 4).min(file_len as usize).min(MAX_PROBE_BYTES);
                if next == limit {
                    return None;
                }
                limit = next;
            }
        }
        ImageFormat::Heif | ImageFormat::Avif => {
            let mut file = file;
            let mut limit = HEADER_PROBE_BYTES.min(file_len as usize);
            loop {
                file.seek(SeekFrom::Start(0)).ok()?;
                let head = read_prefix(&file, limit)?;
                if let Some(info) = parse_isobmff_hdr(&head) {
                    if let Some((base_off, ref extents)) = info.tmap_deferred_extents {
                        let payload =
                            read_extents_from_file(&mut file, file_len, base_off, extents)?;
                        return self::gainmap::parse_tmap_payload(&payload)
                            .map(|_| HdrKind::GainMap);
                    }
                    return info.kind();
                }
                if limit >= file_len as usize || limit >= MAX_PROBE_BYTES {
                    return None;
                }
                let next = (limit * 4).min(file_len as usize).min(MAX_PROBE_BYTES);
                if next == limit {
                    return None;
                }
                limit = next;
            }
        }
        _ => None,
    }
}

/// `short_edge`：缩小到短边不小于它；`headroom`：显示器峰值是界面白的几倍，增益图按它取权重。
pub fn load(
    path: &Path,
    short_edge: Option<u32>,
    headroom: f32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    let journal = default_poison_journal();
    load_with_journal(path, short_edge, headroom, journal.as_deref(), cancelled)
}

pub(crate) fn load_with_journal(
    path: &Path,
    short_edge: Option<u32>,
    headroom: f32,
    poison_journal_path: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    if !headroom.is_finite() || headroom <= 1.0 {
        return Ok(None);
    }
    if cancelled() {
        return Ok(None);
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let format = ImageFormat::from_extension(ext);
    if !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::Heif | ImageFormat::Avif
    ) {
        return Ok(None);
    }

    match probe_is_cloud_placeholder(path) {
        Ok(false) => {}
        Ok(true) => return Err(ViewerError::CloudPlaceholderBlocked),
        Err(err) => return Err(ViewerError::Io(err.to_string())),
    }

    let poisoned = known_crashes(poison_journal_path);
    let meta_key = poison_key(HDR_POISON_SCOPE, path);
    if let Some(key) = meta_key
        && poisoned.contains(&key)
    {
        return Err(ViewerError::Poisoned);
    }

    let journal = poison_journal_path.and_then(|p| PoisonJournal::open(p).ok());
    let _poison_guard = journal.as_ref().zip(meta_key).and_then(|(journal, key)| {
        // System codecs (`libheif`, WIC, ImageIO) must sync BEGIN before calling out.
        match format {
            ImageFormat::Heif | ImageFormat::Avif => journal.guard(key),
            _ => journal.guard_without_sync(key),
        }
        .ok()
    });

    let file = open_local_file(path).map_err(map_open_err)?;
    let file_len = file
        .metadata()
        .map_err(|e| ViewerError::Io(e.to_string()))?
        .len();
    if file_len == 0 {
        return Ok(None);
    }
    if file_len > MAX_HDR_FILE_BYTES {
        return Err(ViewerError::PixelLimitExceeded);
    }

    match format {
        ImageFormat::Png => decode_png_hdr(BufReader::new(file), short_edge, headroom, cancelled),
        ImageFormat::Jpeg => {
            let bytes = read_bounded_file(file, file_len)?;
            if cancelled() {
                return Ok(None);
            }
            load_jpeg_gain_map(&bytes, short_edge, headroom, cancelled)
        }
        ImageFormat::Heif | ImageFormat::Avif => {
            load_heif_or_avif(path, file, file_len, short_edge, headroom, cancelled)
        }
        _ => Ok(None),
    }
}

fn load_jpeg_gain_map(
    file_bytes: &[u8],
    short_edge: Option<u32>,
    headroom: f32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    let Some(resolved) = resolve_jpeg_gain_map(file_bytes) else {
        return Ok(None);
    };
    let base_to_bt709 = match icc_to_bt709_matrix(resolved.base_icc.as_deref()) {
        Ok(m) => m,
        Err(()) => return Ok(None),
    };
    let apply_to_bt709 = if resolved.params.use_base_colour_space {
        base_to_bt709
    } else {
        match resolved.secondary_icc.as_deref() {
            Some(icc) => match icc_to_bt709_matrix(Some(icc)) {
                Ok(m) => m,
                Err(()) => return Ok(None),
            },
            None => return Ok(None),
        }
    };
    if cancelled() {
        return Ok(None);
    }

    let edge = short_edge.unwrap_or(0);
    let mut base = JpegDecoder::thumbnail(
        resolved.primary_bytes,
        DEFAULT_VIEWER_MAX_PIXELS,
        edge,
        Vec::new(),
    )
    .map_err(|e| map_decode_err(e.kind(), e.to_string()))?;
    // Ensure downscaled short edge never drops below requested `short_edge`.
    if edge > 0
        && base.width.min(base.height) < edge
        && base.source_size.0.min(base.source_size.1) >= edge
    {
        base = JpegDecoder::thumbnail(
            resolved.primary_bytes,
            DEFAULT_VIEWER_MAX_PIXELS,
            0,
            Vec::new(),
        )
        .map_err(|e| map_decode_err(e.kind(), e.to_string()))?;
    }
    if cancelled() {
        return Ok(None);
    }
    let gm = JpegDecoder::thumbnail(
        resolved.secondary_bytes,
        DEFAULT_VIEWER_MAX_PIXELS,
        0,
        Vec::new(),
    )
    .map_err(|e| map_decode_err(e.kind(), e.to_string()))?;
    if cancelled() {
        return Ok(None);
    }

    let orientation = if resolved.orientation != albumen_model::Orientation::IDENTITY {
        resolved.orientation
    } else {
        base.orientation
    };
    let full_size = if orientation.swaps_axes() {
        (base.source_size.1, base.source_size.0)
    } else {
        base.source_size
    };
    let Some((width, height, pixels, peak)) = apply_gain_map_u8(
        BaseImage {
            size: (base.width, base.height),
            rgba: &base.rgba,
            to_bt709: base_to_bt709,
        },
        GainMapImage {
            size: (gm.width, gm.height),
            data: &gm.rgba,
            stride_px: 4,
            apply_to_bt709,
        },
        &resolved.params,
        headroom,
        orientation,
        cancelled,
    ) else {
        return Ok(None);
    };
    Ok(Some(HdrPhoto {
        width,
        height,
        full_size,
        pixels,
        peak,
    }))
}

#[cfg(target_os = "linux")]
fn load_heif_or_avif(
    _path: &Path,
    file: File,
    file_len: u64,
    short_edge: Option<u32>,
    headroom: f32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    use albumen_platform_linux::heif::{self, HeifError};

    let bytes = read_bounded_file(file, file_len)?;
    if cancelled() {
        return Ok(None);
    }
    let Some(iso) = parse_isobmff_hdr(&bytes) else {
        return Ok(None);
    };
    if iso.kind().is_none() {
        return Ok(None);
    }
    let data = heif::decode_hdr_data(&bytes, DEFAULT_VIEWER_MAX_PIXELS, iso.tmap_gain_map_id)
        .map_err(|e| match e {
            HeifError::LibraryMissing | HeifError::CodecMissing(_) => ViewerError::CodecMissing,
            HeifError::PixelLimit { .. } => ViewerError::PixelLimitExceeded,
            HeifError::Invalid(_) => ViewerError::CorruptData,
        })?;
    if cancelled() {
        return Ok(None);
    }

    // 1. ISO 21496-1 `tmap` gain map
    if let Some(params) = iso.tmap_params {
        let Some(gm) = data.gain_maps.iter().find(|g| g.aux_type == "iso-tmap") else {
            return Ok(None);
        };
        if gm.bits != 8 || data.bits != 8 {
            return Ok(None);
        }
        let base_to_bt709 = if let Some(icc) = data.icc_profile.as_deref() {
            match icc_to_bt709_matrix(Some(icc)) {
                Ok(m) => m,
                Err(()) => return Ok(None),
            }
        } else if let Some((p, _, _, _)) = data.nclx {
            match self::color::Primaries::from_h273(p) {
                Some(prim) => prim.to_bt709_matrix(),
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        let apply_to_bt709 = if params.use_base_colour_space {
            base_to_bt709
        } else {
            match iso
                .tmap_nclx
                .and_then(|n| self::color::Primaries::from_h273(n.primaries))
            {
                Some(p) => p.to_bt709_matrix(),
                None => return Ok(None),
            }
        };
        let gm_stride = if gm.is_monochrome { 1 } else { 4 };
        let Some((w, h, pixels, peak)) = apply_gain_map_u8(
            BaseImage {
                size: (data.width, data.height),
                rgba: &data.rgba,
                to_bt709: base_to_bt709,
            },
            GainMapImage {
                size: (gm.width, gm.height),
                data: &gm.data,
                stride_px: gm_stride,
                apply_to_bt709,
            },
            &params,
            headroom,
            albumen_model::Orientation::IDENTITY,
            cancelled,
        ) else {
            return Ok(None);
        };
        return Ok(Some(HdrPhoto {
            width: w,
            height: h,
            full_size: data.source_size,
            pixels,
            peak,
        }));
    }

    // 2. Apple HEIC gain map auxiliary image + MakerNote tags 33 & 48
    if iso.has_apple_gain_map {
        let Some(gm) = data
            .gain_maps
            .iter()
            .find(|g| g.aux_type == apple::APPLE_GAIN_MAP_URN && g.is_monochrome && g.bits == 8)
        else {
            return Ok(None);
        };
        let Some(native_headroom) = data
            .exif
            .as_deref()
            .and_then(apple::extract_apple_headroom_from_exif)
        else {
            return Ok(None);
        };
        let base_to_bt709 = match data
            .nclx
            .and_then(|(p, _, _, _)| self::color::Primaries::from_h273(p))
        {
            Some(p) => p.to_bt709_matrix(),
            None => match icc_to_bt709_matrix(data.icc_profile.as_deref()) {
                Ok(m) => m,
                Err(()) => return Ok(None),
            },
        };
        let Some((w, h, pixels, peak)) = apple::apply_apple_gain_map(
            BaseImage {
                size: (data.width, data.height),
                rgba: &data.rgba,
                to_bt709: base_to_bt709,
            },
            (gm.width, gm.height),
            &gm.data,
            native_headroom,
            headroom,
            albumen_model::Orientation::IDENTITY,
            cancelled,
        ) else {
            return Ok(None);
        };
        return Ok(Some(HdrPhoto {
            width: w,
            height: h,
            full_size: data.source_size,
            pixels,
            peak,
        }));
    }

    // 3. Direct PQ / HLG primary image
    let Some((prim_code, transfer_code, matrix_code, nclx_full_range)) = data.nclx else {
        return Ok(None);
    };
    let Some(primaries) = self::color::Primaries::from_h273(prim_code) else {
        return Ok(None);
    };
    let transfer = match transfer_code {
        16 => self::png::PngTransfer::Pq,
        18 => self::png::PngTransfer::Hlg,
        _ => return Ok(None),
    };
    // After libheif converts YCbCr to RGB, samples are full range; identity RGB keeps coded range.
    let full_range = if matrix_code == 0 {
        nclx_full_range
    } else {
        true
    };
    let cicp = self::png::PngCicp {
        primaries,
        transfer,
        full_range,
    };
    let Some(mut linear) = self::png::decode_samples_to_linear_bt709(
        &data.rgba,
        (data.width, data.height),
        4,
        data.bits,
        cicp,
        cancelled,
    ) else {
        return Ok(None);
    };
    let (lw, lh) = match short_edge.filter(|&e| e > 0 && e < data.width.min(data.height)) {
        Some(edge) => {
            let short = data.width.min(data.height);
            let dst_w =
                ((u64::from(data.width) * u64::from(edge)).div_ceil(u64::from(short))) as u32;
            let dst_h =
                ((u64::from(data.height) * u64::from(edge)).div_ceil(u64::from(short))) as u32;
            linear =
                self::png::downscale_linear_rgb(&linear, (data.width, data.height), (dst_w, dst_h));
            (dst_w, dst_h)
        }
        None => (data.width, data.height),
    };
    let peak = apply_eetf_in_place(&mut linear, headroom);
    let (width, height, pixels) =
        self::png::pack_oriented_f16(&linear, (lw, lh), albumen_model::Orientation::IDENTITY);
    Ok(Some(HdrPhoto {
        width,
        height,
        full_size: data.source_size,
        pixels,
        peak,
    }))
}

#[cfg(windows)]
fn load_heif_or_avif(
    path: &Path,
    file: File,
    file_len: u64,
    short_edge: Option<u32>,
    headroom: f32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    use albumen_model::Orientation;
    use albumen_platform_win::wic::{WicError, WicHdrPixels, decode_hdr_wic};

    let bytes = read_bounded_file(file, file_len)?;
    if cancelled() {
        return Ok(None);
    }
    let Some(iso) = parse_isobmff_hdr(&bytes) else {
        return Ok(None);
    };
    let Some(hdr_kind) = iso.kind() else {
        return Ok(None);
    };
    if !matches!(hdr_kind, HdrKind::Pq | HdrKind::Hlg) {
        // WIC frame 0 does not expose HEIF auxiliary gain-map items directly.
        return Ok(None);
    }
    let Some(nclx) = iso.primary_nclx else {
        return Ok(None);
    };
    let Some(primaries) = self::color::Primaries::from_h273(nclx.primaries) else {
        return Ok(None);
    };
    let transfer = match nclx.transfer {
        16 => self::png::PngTransfer::Pq,
        18 => self::png::PngTransfer::Hlg,
        _ => return Ok(None),
    };
    let frame = decode_hdr_wic(path, DEFAULT_VIEWER_MAX_PIXELS).map_err(|e| match e {
        WicError::CodecMissing { .. } => ViewerError::CodecMissing,
        WicError::PixelLimitExceeded { .. } => ViewerError::PixelLimitExceeded,
        WicError::InvalidDimensions { .. } | WicError::BufferOverflow { .. } => {
            ViewerError::CorruptData
        }
        other => ViewerError::Decode(other.to_string()),
    })?;
    if cancelled() {
        return Ok(None);
    }
    let orientation = frame
        .orientation
        .map_or(Orientation::IDENTITY, Orientation::from_exif);
    let full_size = if orientation.swaps_axes() {
        (frame.height, frame.width)
    } else {
        (frame.width, frame.height)
    };
    let to_linear = |words: Vec<u16>, bits, cicp| {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        drop(words);
        let size = (frame.width, frame.height);
        self::png::decode_samples_to_linear_bt709(&bytes, size, 4, bits, cicp, cancelled)
    };
    let mut linear = match frame.pixels {
        WicHdrPixels::Hdr10(words) => {
            let cicp = self::png::PngCicp {
                primaries: self::color::Primaries::Bt2020,
                transfer: self::png::PngTransfer::Pq,
                full_range: true,
            };
            let Some(linear) = to_linear(words, 10, cicp) else {
                return Ok(None);
            };
            linear
        }
        WicHdrPixels::RgbaF32(_) => {
            // WIC `IWICFormatConverter` does not report whether float output is
            // scRGB (BT.709, 80 cd/m²), extended linear sRGB (203 cd/m²), or
            // encoded PQ/HLG without an explicit color transform. Fail closed
            // rather than guessing primaries or white point until verified on Windows.
            return Ok(None);
        }
        WicHdrPixels::Rgba16(words) => {
            let cicp = self::png::PngCicp {
                primaries,
                transfer,
                full_range: if nclx.matrix == 0 {
                    nclx.full_range
                } else {
                    true
                },
            };
            let Some(linear) = to_linear(words, 16, cicp) else {
                return Ok(None);
            };
            linear
        }
        WicHdrPixels::Rgba8(_) => return Ok(None),
    };
    let (lw, lh) = match short_edge.filter(|&e| e > 0 && e < frame.width.min(frame.height)) {
        Some(edge) => {
            let short = frame.width.min(frame.height);
            let dst_w =
                ((u64::from(frame.width) * u64::from(edge)).div_ceil(u64::from(short))) as u32;
            let dst_h =
                ((u64::from(frame.height) * u64::from(edge)).div_ceil(u64::from(short))) as u32;
            linear = self::png::downscale_linear_rgb(
                &linear,
                (frame.width, frame.height),
                (dst_w, dst_h),
            );
            (dst_w, dst_h)
        }
        None => (frame.width, frame.height),
    };
    let peak = apply_eetf_in_place(&mut linear, headroom);
    let (width, height, pixels) = self::png::pack_oriented_f16(&linear, (lw, lh), orientation);
    Ok(Some(HdrPhoto {
        width,
        height,
        full_size,
        pixels,
        peak,
    }))
}

#[cfg(target_os = "macos")]
fn load_heif_or_avif(
    _path: &Path,
    file: File,
    file_len: u64,
    short_edge: Option<u32>,
    headroom: f32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    use albumen_platform_mac::image::{ImageError, decode_hdr_float};

    let bytes = read_bounded_file(file, file_len)?;
    if cancelled() {
        return Ok(None);
    }
    let Some(iso) = parse_isobmff_hdr(&bytes) else {
        return Ok(None);
    };
    if iso.kind().is_none() {
        return Ok(None);
    }
    let decoded =
        decode_hdr_float(&bytes, DEFAULT_VIEWER_MAX_PIXELS, short_edge).map_err(|e| match e {
            ImageError::Unsupported => ViewerError::CodecMissing,
            ImageError::PixelLimit { .. } => ViewerError::PixelLimitExceeded,
            ImageError::Invalid => ViewerError::CorruptData,
        })?;
    if cancelled() {
        return Ok(None);
    }
    let mut linear: Vec<[f32; 3]> = decoded
        .rgba_f32
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| [px[0], px[1], px[2]])
        .collect();
    let peak = apply_eetf_in_place(&mut linear, headroom);
    let (width, height, pixels) = self::png::pack_oriented_f16(
        &linear,
        (decoded.width, decoded.height),
        albumen_model::Orientation::IDENTITY,
    );
    Ok(Some(HdrPhoto {
        width,
        height,
        full_size: decoded.source_size,
        pixels,
        peak,
    }))
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn load_heif_or_avif(
    _path: &Path,
    _file: File,
    _file_len: u64,
    _short_edge: Option<u32>,
    _headroom: f32,
    _cancelled: &dyn Fn() -> bool,
) -> Result<Option<HdrPhoto>, ViewerError> {
    Ok(None)
}

fn default_poison_journal() -> Option<PathBuf> {
    AppPaths::resolve_from_env(None)
        .ok()
        .map(|p| p.poison_journal_path())
        .filter(|p| p.is_file())
}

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

fn open_local_file(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        albumen_platform_win::fs::open_local_readonly_no_recall(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

fn map_open_err(err: std::io::Error) -> ViewerError {
    if err.kind() == std::io::ErrorKind::Unsupported {
        ViewerError::CloudPlaceholderBlocked
    } else {
        ViewerError::Io(err.to_string())
    }
}

fn map_decode_err(kind: albumen_model::DecodeErrorKind, msg: String) -> ViewerError {
    match kind {
        albumen_model::DecodeErrorKind::UnsupportedFormat => ViewerError::UnsupportedFormat,
        albumen_model::DecodeErrorKind::CodecMissing => ViewerError::CodecMissing,
        albumen_model::DecodeErrorKind::CloudPlaceholderBlocked => {
            ViewerError::CloudPlaceholderBlocked
        }
        albumen_model::DecodeErrorKind::Poisoned => ViewerError::Poisoned,
        albumen_model::DecodeErrorKind::PixelLimitExceeded => ViewerError::PixelLimitExceeded,
        albumen_model::DecodeErrorKind::CorruptData => ViewerError::CorruptData,
        albumen_model::DecodeErrorKind::Io => ViewerError::Io(msg),
    }
}

fn read_extents_from_file(
    file: &mut File,
    file_len: u64,
    base_offset: u64,
    extents: &[(u64, u64)],
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for &(off, len) in extents {
        let start = base_offset.checked_add(off)?;
        let end = start.checked_add(len)?;
        if end > file_len || len > 1024 * 1024 {
            return None;
        }
        if out.len().checked_add(len as usize)? > 1024 * 1024 {
            return None;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut chunk = vec![0u8; len as usize];
        file.read_exact(&mut chunk).ok()?;
        out.extend_from_slice(&chunk);
    }
    Some(out)
}

fn read_prefix(file: &File, max_bytes: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(max_bytes);
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn read_bounded_file(file: File, expected_len: u64) -> Result<Vec<u8>, ViewerError> {
    let cap = usize::try_from(expected_len).map_err(|_| ViewerError::PixelLimitExceeded)?;
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_HDR_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| ViewerError::Io(e.to_string()))?;
    if buf.len() as u64 > MAX_HDR_FILE_BYTES {
        return Err(ViewerError::PixelLimitExceeded);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests;
