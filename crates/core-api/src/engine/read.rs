//! Reads one file: hash, metadata and thumbnail from a single pass over the disk.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use albumen_db::{
    FileContents, IndexReader, ItemSearchMeta, KnownPicture, PendingItem, VideoContents,
};
use albumen_decode::{
    DecodeRequest, DecoderRegistry, ImageHeader, PngDecoder, WebpDecoder, probe_image_header,
};
use albumen_jobs::{PoisonJournal, PoisonKey};
use albumen_metadata::{MetadataSnapshot, detect_format_from_bytes, read_embedded_fields};
use albumen_model::{
    ColorSpaceHint, ContentHash, DecodeErrorKind, FileStatus, ImageFormat, MediaKind, Orientation,
    ThumbLocation, ThumbTier,
};
use albumen_scan::{
    FULL_HASH_THRESHOLD, compute_content_hash, hash_bytes, open_local, read_local_file,
};
use albumen_thumb::{
    BuiltThumbnail, PackWriter, ThumbError, build_thumbnail_from_decoded,
    build_thumbnail_from_rgba, decode_and_build_thumbnail, encode_frame_bytes,
};

use crate::capture_time::{capture_time, container_time};
use crate::metadata_api::{probe_is_cloud_placeholder, search_metadata};

const MB: u64 = 1024 * 1024;

/// Larger files are decoded from disk and go without embedded metadata, so they lose the time at
/// which they were taken. Cameras write JPEGs of 60 MB and more. What a file takes up here is part
/// of the estimate, so a low limit is not needed to save memory.
#[cfg(target_pointer_width = "32")]
const MAX_IN_MEMORY: u64 = 64 * MB;
#[cfg(not(target_pointer_width = "32"))]
const MAX_IN_MEMORY: u64 = 256 * MB;

/// Process-lifetime bitmask of formats whose decoder returned `CodecMissing`.
/// Kept separate for `Heif` and `Avif` because codecs are packaged independently.
#[derive(Debug)]
pub(super) struct MissingCodecs(AtomicU8);

impl MissingCodecs {
    pub(super) const fn new() -> Self {
        Self(AtomicU8::new(0))
    }

    const fn bit(format: ImageFormat) -> u8 {
        match format {
            ImageFormat::Jpeg => 1 << 0,
            ImageFormat::Png => 1 << 1,
            ImageFormat::WebP => 1 << 2,
            ImageFormat::Gif => 1 << 3,
            ImageFormat::Heif => 1 << 4,
            ImageFormat::Avif => 1 << 5,
            ImageFormat::Unknown => 0,
        }
    }

    pub(super) fn is_missing(&self, format: ImageFormat) -> bool {
        let bit = Self::bit(format);
        bit != 0 && (self.0.load(Ordering::Acquire) & bit) != 0
    }

    pub(super) fn mark(&self, format: ImageFormat) {
        let bit = Self::bit(format);
        if bit != 0 {
            self.0.fetch_or(bit, Ordering::Release);
        }
    }

    pub(super) fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
}

pub(super) static PROCESS_MISSING_CODECS: MissingCodecs = MissingCodecs::new();

/// Clears the process-wide missing-codec cache so a user-initiated manual scan
/// retries formats that previously reported [`DecodeErrorKind::CodecMissing`].
pub(crate) fn clear_missing_codecs() {
    PROCESS_MISSING_CODECS.clear();
}

/// Pictures that need not be made again, because a file with the same content has one. That may be
/// a copy, or the same photo in the folder where it was before.
#[derive(Debug)]
pub(super) struct KnownPictures {
    index: Mutex<IndexReader>,
    /// Made by this scan, and not in the index yet.
    unsaved: Mutex<HashMap<ContentHash, KnownPicture>>,
}

impl KnownPictures {
    pub(super) fn new(index: IndexReader) -> Self {
        Self {
            index: Mutex::new(index),
            unsaved: Mutex::default(),
        }
    }

    fn find(&self, content: ContentHash) -> Option<KnownPicture> {
        let unsaved = self.unsaved.lock().ok()?.get(&content).copied();
        // What is no longer in the map is in the index, so the order matters.
        unsaved.or_else(|| self.index.lock().ok()?.picture_of(content).ok()?)
    }

    fn add(&self, content: ContentHash, picture: KnownPicture) {
        if let Ok(mut unsaved) = self.unsaved.lock() {
            unsaved.insert(content, picture);
        }
    }

    /// These are in the index now.
    pub(super) fn forget(&self, contents: &[ContentHash]) {
        if let Ok(mut unsaved) = self.unsaved.lock() {
            for content in contents {
                unsaved.remove(content);
            }
        }
    }
}

/// What the threads that read files share.
#[derive(Debug, Clone)]
pub(super) struct ReadContext {
    pub(super) decoders: Arc<DecoderRegistry>,
    pub(super) journal: Arc<PoisonJournal>,
    pub(super) packs: Arc<Mutex<PackWriter>>,
    pub(super) max_pixels: u64,
    pub(super) known: Arc<KnownPictures>,
}

#[derive(Debug)]
pub(super) struct FileJob {
    pub(super) item: PendingItem,
    pub(super) path: PathBuf,
    pub(super) key: PoisonKey,
    pub(super) header: Option<ImageHeader>,
    pub(super) file: Option<File>,
    pub(super) actual_size: u64,
}

/// Checks cloud attributes, opens a local handle once, and probes only the tiny
/// image header so the scheduler budgets by pixel count and format instead of
/// compressed file size. Returns `None` if the file should be skipped now
/// (missing codec, cloud placeholder, or temporary I/O failure).
pub(super) fn prepare_job(item: PendingItem, path: PathBuf, key: PoisonKey) -> Option<FileJob> {
    prepare_job_with(item, path, key, &PROCESS_MISSING_CODECS)
}

pub(super) fn prepare_job_with(
    item: PendingItem,
    path: PathBuf,
    key: PoisonKey,
    missing_codecs: &MissingCodecs,
) -> Option<FileJob> {
    if item.kind == MediaKind::Video {
        let actual_size = item.file_size;
        return Some(FileJob {
            item,
            path,
            key,
            header: None,
            file: None,
            actual_size,
        });
    }
    if missing_codecs.is_missing(item.format) {
        return None;
    }
    if item.format == ImageFormat::Jpeg {
        // Decoded at reduced size, it hardly needs more than the file itself. One thread gets here
        // for all files, and virus scanners make opening a file slow. The workers open JPEGs, which
        // most photos are, side by side.
        let actual_size = item.file_size;
        return Some(FileJob {
            item,
            path,
            key,
            header: None,
            file: None,
            actual_size,
        });
    }
    // Check cloud placeholder attributes before opening the file (ADR 0007).
    if !probe_is_cloud_placeholder(&path).is_ok_and(|cloud| !cloud) {
        return None;
    }
    let mut file = open_local(&path).ok()?;
    let actual_size = file.metadata().ok().map_or(item.file_size, |m| m.len());
    let header = probe_image_header(&mut file);
    if header
        .as_ref()
        .is_some_and(|hdr| missing_codecs.is_missing(hdr.format))
    {
        return None;
    }
    let kept_file = if actual_size <= MAX_IN_MEMORY && file.seek(SeekFrom::Start(0)).is_ok() {
        Some(file)
    } else {
        None
    };
    Some(FileJob {
        item,
        path,
        key,
        header,
        file: kept_file,
        actual_size,
    })
}

/// Estimates peak decode memory from header pixel count and format (never from
/// compressed size alone). All arithmetic uses saturating `u64` math so 32-bit
/// targets never overflow.
pub(super) fn estimate_image_memory(
    header: Option<&ImageHeader>,
    fallback_format: ImageFormat,
    file_size: u64,
    max_pixels: u64,
) -> u64 {
    let in_memory = if file_size <= MAX_IN_MEMORY {
        file_size
    } else {
        0
    };
    let Some(hdr) = header else {
        return match fallback_format {
            ImageFormat::Heif | ImageFormat::Avif => file_size.saturating_add(128 * MB),
            ImageFormat::WebP => file_size.saturating_mul(24).max(16 * MB),
            ImageFormat::Png => file_size.saturating_mul(4).max(16 * MB),
            ImageFormat::Jpeg => in_memory.saturating_add(8 * MB),
            _ => in_memory.saturating_add(16 * MB),
        };
    };
    let pixels = hdr.pixels();
    // Decoders reject images above `max_pixels` before allocating pixel buffers.
    if pixels == 0 || pixels > max_pixels {
        let base = if matches!(hdr.format, ImageFormat::Heif | ImageFormat::Avif) {
            file_size
        } else {
            in_memory
        };
        return base.saturating_add(4 * MB);
    }
    let (file_bytes, decode_bytes) = match hdr.format {
        ImageFormat::Heif => {
            // Measured no-alpha thumb peaks (H21.1 / H25): 12 MP ~121 MiB (viewer),
            // 24 MP 166 MiB, 48 MP 312 MiB, 100 MP 629 MiB (~6.6 B/px + ~16 MiB).
            let bpp = if hdr.hdr_transfer { 14 } else { 7 };
            let overhead = if hdr.hdr_transfer { 32 * MB } else { 16 * MB };
            (
                file_size,
                pixels.saturating_mul(bpp).saturating_add(overhead),
            )
        }
        ImageFormat::Avif => {
            // Measured no-alpha peaks (H21.1 / H25): 12 MP ~125 MiB (viewer),
            // 24 MP 224 MiB, 48 MP 427 MiB, 100 MP 862 MiB (~9.0 B/px + ~16 MiB).
            let bpp = if hdr.hdr_transfer { 16 } else { 9 };
            let overhead = if hdr.hdr_transfer { 32 * MB } else { 16 * MB };
            (
                file_size,
                pixels.saturating_mul(bpp).saturating_add(overhead),
            )
        }
        ImageFormat::WebP => {
            // `image-webp 0.2.5` decodes the full frame (VP8 ~4.5 B/px, opaque VP8L ~7.0 B/px).
            let decode = if hdr.webp_lossless {
                pixels.saturating_mul(15) / 2
            } else {
                pixels.saturating_mul(5)
            };
            (in_memory, decode.saturating_add(16 * MB))
        }
        ImageFormat::Png => {
            if hdr.interlaced || hdr.hdr_cicp {
                // Adam7 interlaced and HDR cICP PNGs fall back to full-frame + `into_sdr`.
                let bpp = if hdr.bit_depth_gt8 { 12 } else { 8 };
                (
                    in_memory,
                    pixels.saturating_mul(bpp).saturating_add(16 * MB),
                )
            } else {
                // Non-interlaced SDR PNGs stream row-by-row via `AreaDownscaler`.
                (
                    in_memory,
                    u64::from(hdr.width)
                        .saturating_mul(32)
                        .saturating_add(8 * MB),
                )
            }
        }
        ImageFormat::Jpeg => {
            let decode = if hdr.progressive {
                pixels.saturating_mul(2).saturating_add(4 * MB)
            } else {
                // Grid thumbnails decode sequential JPEGs at 1/8 IDCT resolution.
                (pixels / 4).saturating_add(4 * MB)
            };
            (in_memory, decode)
        }
        ImageFormat::Gif => (in_memory, pixels.saturating_mul(5).saturating_add(8 * MB)),
        ImageFormat::Unknown => (in_memory, 16 * MB),
    };
    file_bytes.saturating_add(decode_bytes).max(4 * MB)
}

impl FileJob {
    /// Rough peak memory while this file is read, to limit how many are read at once.
    pub(super) fn memory(&self, max_pixels: u64) -> u64 {
        if self.item.kind == MediaKind::Video {
            return 32 * MB;
        }
        estimate_image_memory(
            self.header.as_ref(),
            self.item.format,
            self.item.file_size,
            max_pixels,
        )
    }
}

impl ReadContext {
    /// Returns `None` if the file could not be read now but may be later.
    pub(super) fn read(&self, job: FileJob) -> Option<FileContents> {
        self.read_with(job, &PROCESS_MISSING_CODECS)
    }

    pub(super) fn read_with(
        &self,
        mut job: FileJob,
        missing_codecs: &MissingCodecs,
    ) -> Option<FileContents> {
        let already_opened = job.file.is_some();
        if !already_opened && !probe_is_cloud_placeholder(&job.path).is_ok_and(|cloud| !cloud) {
            return None;
        }
        if job.item.kind == MediaKind::Video {
            self.read_video(&job)
        } else {
            self.read_image(&mut job, missing_codecs)
        }
    }

    fn read_image(
        &self,
        job: &mut FileJob,
        missing_codecs: &MissingCodecs,
    ) -> Option<FileContents> {
        let preopened = job.file.take();
        if missing_codecs.is_missing(job.item.format)
            || job
                .header
                .as_ref()
                .is_some_and(|h| missing_codecs.is_missing(h.format))
        {
            return None;
        }
        let bytes = match preopened {
            Some(file) => read_open_file(file, job.actual_size, MAX_IN_MEMORY).ok()?,
            None => read_local_file(&job.path, MAX_IN_MEMORY).ok()?,
        };
        let content_hash = match (&job.item.content_hash, &bytes) {
            (Some(known), _) => *known,
            (None, Some(bytes)) => hash_bytes(bytes),
            (None, None) => compute_content_hash(&job.path, job.item.file_size, false).ok()?,
        };
        let format = bytes
            .as_deref()
            .map(detect_format_from_bytes)
            .filter(|&format| format != ImageFormat::Unknown)
            .or_else(|| {
                job.header
                    .map(|h| h.format)
                    .filter(|&f| f != ImageFormat::Unknown)
            })
            .unwrap_or(job.item.format);
        if missing_codecs.is_missing(format) {
            return None;
        }

        // From here on, untrusted bytes are parsed. System codecs may take down the whole
        // machine, so their record has to reach the disk first.
        let guard = match format {
            ImageFormat::Heif | ImageFormat::Avif => self.journal.guard(job.key),
            _ => self.journal.guard_without_sync(job.key),
        }
        .ok()?;
        let embedded = bytes
            .as_deref()
            .map(|bytes| read_embedded_fields(bytes, format));
        let clip = bytes.as_deref().and_then(|bytes| {
            let xmp = embedded.as_ref()?.xmp_packet.as_deref();
            albumen_media::embedded_clip(bytes, format, xmp)
        });
        // Of larger files, the hash covers only parts.
        let is_exact = job.actual_size <= FULL_HASH_THRESHOLD;
        let known = is_exact.then(|| self.known.find(content_hash)).flatten();
        if let Some(known) = known {
            drop(bytes);
            guard.finish().ok()?;
            let mut contents = describe_image(job, content_hash, embedded.as_ref());
            contents.clip = clip;
            contents.size = Some(known.size);
            contents.dhash = known.dhash;
            contents.grid_thumb = Some(known.thumb);
            return Some(contents);
        }
        let request = DecodeRequest {
            path: Some(job.path.clone()),
            bytes,
            format,
            short_edge: Some(ThumbTier::GRID_DECODE_EDGE),
            max_pixels: self.max_pixels,
            is_cloud_placeholder: false,
        };
        let built = match format {
            ImageFormat::Png | ImageFormat::WebP => {
                let target = |w, h| ThumbTier::Grid.target_size(w, h);
                let alloc = |w: u32, h: u32, _| vec![0u8; w as usize * h as usize * 4];
                let decoded = if format == ImageFormat::Png {
                    PngDecoder.decode_into(&request, target, &|| false, alloc)
                } else {
                    WebpDecoder.decode_into(&request, target, &|| false, alloc)
                };
                match decoded {
                    Ok(Some((meta, rgba))) => {
                        build_thumbnail_from_decoded(meta.with_rgba(rgba), ThumbTier::Grid)
                    }
                    Ok(None) => return None,
                    Err(err) => Err(ThumbError::Decode(err)),
                }
            }
            _ => decode_and_build_thumbnail(&self.decoders, &request, ThumbTier::Grid),
        };
        drop(request);
        guard.finish().ok()?;
        let trim_on_drop = TrimOnDrop(matches!(format, ImageFormat::Heif | ImageFormat::Avif));

        let mut contents = describe_image(job, content_hash, embedded.as_ref());
        contents.clip = clip;
        match built {
            Ok(built) => {
                contents.size = Some(built.source_size);
                contents.dhash = Some(built.dhash);
                let thumb = self.store(&built, content_hash)?;
                contents.grid_thumb = Some(thumb);
                if is_exact {
                    let picture = KnownPicture {
                        thumb,
                        dhash: contents.dhash,
                        size: built.source_size,
                    };
                    self.known.add(content_hash, picture);
                }
            }
            Err(ThumbError::Decode(err)) if err.kind() == DecodeErrorKind::CodecMissing => {
                missing_codecs.mark(format);
                return None;
            }
            Err(ThumbError::Decode(err))
                if matches!(
                    err.kind(),
                    DecodeErrorKind::CorruptData
                        | DecodeErrorKind::PixelLimitExceeded
                        | DecodeErrorKind::UnsupportedFormat
                ) =>
            {
                contents.status = FileStatus::Unsupported;
            }
            Err(_) => return None,
        }
        drop(trim_on_drop);
        Some(contents)
    }

    fn read_video(&self, job: &FileJob) -> Option<FileContents> {
        let content_hash = match job.item.content_hash {
            Some(known) => known,
            None => compute_content_hash(&job.path, job.item.file_size, false).ok()?,
        };
        let guard = self.journal.guard(job.key).ok()?;
        let probe = albumen_media::probe_video(&job.path);
        let live_id = open_local(&job.path)
            .ok()
            .and_then(|file| albumen_media::movie_identifier(&mut BufReader::new(file)));
        guard.finish().ok()?;
        let mut contents = FileContents {
            content_hash,
            size: None,
            orientation: Orientation::IDENTITY,
            time: Some(capture_time(|_| None, file_name(&job.path), mtime_ms(job))),
            dhash: None,
            search: ItemSearchMeta::default(),
            grid_thumb: None,
            video: None,
            live_id,
            clip: None,
            status: FileStatus::Online,
        };
        let Some(probe) = probe else {
            // On Linux, formats are often missing. An empty codec keeps later scans from
            // trying again until the next start, when they may have been installed.
            contents.video = (!cfg!(windows)).then(|| VideoContents {
                duration_ms: None,
                codec: String::new(),
                created_ms: None,
            });
            return Some(contents);
        };
        contents.size = Some((probe.width, probe.height));
        if let Some(created) = probe.created_ms {
            contents.time = Some(container_time(created, mtime_ms(job)));
        }
        contents.video = Some(VideoContents {
            duration_ms: probe.duration_ms.and_then(|ms| i64::try_from(ms).ok()),
            codec: probe.codec,
            created_ms: probe.created_ms,
        });
        let poster = probe.poster.and_then(|rgba| {
            build_thumbnail_from_rgba(
                probe.width,
                probe.height,
                rgba,
                None,
                ColorSpaceHint::Srgb,
                Orientation::IDENTITY,
                ThumbTier::Grid,
            )
            .ok()
        });
        if let Some(poster) = poster {
            contents.dhash = Some(poster.dhash);
            contents.grid_thumb = Some(self.store(&poster, content_hash)?);
        }
        Some(contents)
    }

    fn store(&self, built: &BuiltThumbnail, content_hash: ContentHash) -> Option<ThumbLocation> {
        // The checksum is computed before taking the lock that all threads share.
        let frame = encode_frame_bytes(built.tier, content_hash, &built.jpeg_bytes).ok()?;
        self.packs.lock().ok()?.append_encoded(&frame).ok()
    }
}

struct TrimOnDrop(bool);

impl Drop for TrimOnDrop {
    fn drop(&mut self) {
        if self.0 {
            crate::return_unused_memory();
        }
    }
}

fn read_open_file(file: File, len: u64, max_len: u64) -> std::io::Result<Option<Vec<u8>>> {
    if len > max_len {
        return Ok(None);
    }
    let cap = usize::try_from(len).unwrap_or(0).saturating_add(1);
    let mut bytes = Vec::with_capacity(cap);
    file.take(max_len.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max_len).then_some(bytes))
}

/// Everything about an image except what needs its pixels.
fn describe_image(
    job: &FileJob,
    content_hash: ContentHash,
    embedded: Option<&MetadataSnapshot>,
) -> FileContents {
    let field = |id: &str| embedded.and_then(|fields| fields.get(id));
    FileContents {
        content_hash,
        size: embedded.and_then(|fields| fields.width.zip(fields.height)),
        orientation: embedded.map_or(Orientation::IDENTITY, MetadataSnapshot::orientation),
        time: Some(capture_time(field, file_name(&job.path), mtime_ms(job))),
        dhash: None,
        search: search_metadata(&job.path, embedded),
        grid_thumb: None,
        video: None,
        live_id: embedded.and_then(|fields| fields.live_id),
        clip: None,
        status: FileStatus::Online,
    }
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

fn mtime_ms(job: &FileJob) -> i64 {
    job.item.mtime_ns.div_euclid(1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use albumen_decode::{DecodeError, DecodedImage, Decoder};
    use albumen_model::FileId;
    use albumen_thumb::DEFAULT_MAX_PACK_BYTES;
    use std::sync::atomic::AtomicUsize;

    fn sample_header(format: ImageFormat, width: u32, height: u32) -> ImageHeader {
        ImageHeader {
            format,
            width,
            height,
            interlaced: false,
            hdr_cicp: false,
            bit_depth_gt8: false,
            webp_lossless: false,
            has_alpha: false,
            progressive: false,
            hdr_transfer: false,
        }
    }

    #[test]
    fn the_time_of_a_large_photo_is_still_read() {
        const {
            assert!(MAX_IN_MEMORY >= 64 * MB);
        }
    }

    #[test]
    fn estimate_uses_header_pixels_and_format_not_compressed_size() {
        const MAX_PX: u64 = 256_000_000;

        // 100 MP AVIF compressed to 70 KiB must exceed the 400 MiB solo threshold.
        let avif_hdr = sample_header(ImageFormat::Avif, 12256, 8160);
        let avif_mem = estimate_image_memory(Some(&avif_hdr), ImageFormat::Avif, 71_716, MAX_PX);
        assert!(avif_mem > 800 * MB, "avif_mem={}", avif_mem / MB);

        // 100 MP HEIC (no alpha) must exceed the 400 MiB solo threshold.
        let heic_hdr = sample_header(ImageFormat::Heif, 12256, 8160);
        let heic_mem =
            estimate_image_memory(Some(&heic_hdr), ImageFormat::Heif, 31_138_652, MAX_PX);
        assert!(heic_mem > 600 * MB, "heic_mem={}", heic_mem / MB);

        // 12 MP HEIC and AVIF stay tight to measured single-image peaks (~100–125 MiB).
        let heic12_hdr = sample_header(ImageFormat::Heif, 4000, 3000);
        let heic12_mem =
            estimate_image_memory(Some(&heic12_hdr), ImageFormat::Heif, 3_798_280, MAX_PX);
        assert!(
            (90 * MB..=130 * MB).contains(&heic12_mem),
            "heic12_mem={} MiB",
            heic12_mem / MB
        );
        let avif12_hdr = sample_header(ImageFormat::Avif, 4000, 3000);
        let avif12_mem =
            estimate_image_memory(Some(&avif12_hdr), ImageFormat::Avif, 16_216, MAX_PX);
        assert!(
            (100 * MB..=140 * MB).contains(&avif12_mem),
            "avif12_mem={} MiB",
            avif12_mem / MB
        );

        // 100 MP lossy WebP compressed to 1.4 MiB must exceed the 400 MiB solo threshold.
        let webp_hdr = sample_header(ImageFormat::WebP, 12256, 8160);
        let webp_mem = estimate_image_memory(Some(&webp_hdr), ImageFormat::WebP, 1_497_668, MAX_PX);
        assert!(webp_mem > 400 * MB, "webp_mem={}", webp_mem / MB);

        // 100 MP lossless WebP estimates higher than lossy WebP.
        let mut webp_ll = webp_hdr;
        webp_ll.webp_lossless = true;
        assert!(
            estimate_image_memory(Some(&webp_ll), ImageFormat::WebP, 100_000, MAX_PX) > webp_mem
        );

        // A PNG that is not interlaced is scaled row by row, so only the file itself counts.
        let png_hdr = sample_header(ImageFormat::Png, 12256, 8160);
        let png = |size| estimate_image_memory(Some(&png_hdr), ImageFormat::Png, size, MAX_PX);
        assert!(png(MAX_IN_MEMORY) < MAX_IN_MEMORY + 16 * MB);
        assert!(png(MAX_IN_MEMORY + 1) < 16 * MB);

        // 100 MP interlaced 16-bit PNG falls back to full frame + into_sdr (> 1 GiB).
        let mut png_inter = png_hdr;
        png_inter.interlaced = true;
        png_inter.bit_depth_gt8 = true;
        assert!(
            estimate_image_memory(Some(&png_inter), ImageFormat::Png, 100_000, MAX_PX) > 1024 * MB
        );

        // 12 MP sequential JPEG (1 MiB) stays light so all workers run concurrently.
        let jpg_hdr = sample_header(ImageFormat::Jpeg, 4000, 3000);
        let jpg_mem = estimate_image_memory(Some(&jpg_hdr), ImageFormat::Jpeg, MB, MAX_PX);
        assert!(jpg_mem <= 12 * MB, "jpg_mem={}", jpg_mem / MB);

        // Pixel bomb above max_pixels is rejected before pixel allocation.
        let bomb_hdr = sample_header(ImageFormat::Avif, 50_000, 50_000);
        let bomb_mem = estimate_image_memory(Some(&bomb_hdr), ImageFormat::Avif, 100_000, MAX_PX);
        assert!(bomb_mem < 16 * MB, "bomb_mem={}", bomb_mem / MB);
    }

    struct MissingCodecSpy {
        calls: Arc<AtomicUsize>,
    }

    impl Decoder for MissingCodecSpy {
        fn supports(&self, fmt: ImageFormat) -> bool {
            fmt == ImageFormat::Heif
        }

        fn decode(&self, _req: &DecodeRequest) -> Result<DecodedImage, DecodeError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            Err(DecodeError::new(
                DecodeErrorKind::CodecMissing,
                "simulated missing HEVC extension",
            ))
        }
    }

    #[test]
    fn missing_codec_is_remembered_and_skipped_before_reading_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.heic");
        std::io::Write::write_all(&mut File::create(&file).unwrap(), b"placeholder-bytes").unwrap();
        let missing_path = dir.path().join("never_opened.heic");

        let calls = Arc::new(AtomicUsize::new(0));
        let mut reg = DecoderRegistry::new();
        reg.register(Box::new(MissingCodecSpy {
            calls: Arc::clone(&calls),
        }));
        let index = albumen_db::IndexDb::open(&dir.path().join("index.db")).unwrap();
        let index = index.db.open_reader().unwrap();
        let ctx = ReadContext {
            known: Arc::new(KnownPictures::new(index)),
            decoders: Arc::new(reg),
            journal: Arc::new(PoisonJournal::open(dir.path().join("poison.journal")).unwrap()),
            packs: Arc::new(Mutex::new(
                PackWriter::open(dir.path(), ThumbTier::Grid, DEFAULT_MAX_PACK_BYTES).unwrap(),
            )),
            max_pixels: 16_000_000,
        };
        let missing = MissingCodecs::new();
        let make_item = |id| PendingItem {
            id: FileId(id),
            rel_path: "photo.heic".to_owned(),
            file_size: 17,
            mtime_ns: 0,
            content_hash: None,
            kind: MediaKind::Image,
            format: ImageFormat::Heif,
        };

        let first = FileJob {
            item: make_item(1),
            path: file.clone(),
            key: PoisonKey::from_volume_and_path("v", "photo.heic", 17, 0),
            header: None,
            file: None,
            actual_size: 17,
        };
        assert!(ctx.read_with(first, &missing).is_none());
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert!(missing.is_missing(ImageFormat::Heif));
        assert!(!missing.is_missing(ImageFormat::Avif));

        // Second file is skipped inside `prepare_job_with` before touching disk.
        assert!(
            prepare_job_with(
                make_item(2),
                missing_path.clone(),
                PoisonKey::from_volume_and_path("v", "never_opened.heic", 17, 0),
                &missing,
            )
            .is_none()
        );
        // `read_with` also skips before decoding if the job was queued earlier.
        let queued = FileJob {
            item: make_item(3),
            path: file.clone(),
            key: PoisonKey::from_volume_and_path("v", "photo.heic", 17, 0),
            header: None,
            file: None,
            actual_size: 17,
        };
        assert!(ctx.read_with(queued, &missing).is_none());
        assert_eq!(calls.load(Ordering::Acquire), 1);

        // Clearing (manual scan / restart) lets decoding be retried.
        missing.clear();
        let retry = FileJob {
            item: make_item(4),
            path: file,
            key: PoisonKey::from_volume_and_path("v", "photo.heic", 17, 0),
            header: None,
            file: None,
            actual_size: 17,
        };
        assert!(ctx.read_with(retry, &missing).is_none());
        assert_eq!(calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn clear_missing_codecs_resets_process_cache() {
        PROCESS_MISSING_CODECS.mark(ImageFormat::Avif);
        assert!(PROCESS_MISSING_CODECS.is_missing(ImageFormat::Avif));
        clear_missing_codecs();
        assert!(!PROCESS_MISSING_CODECS.is_missing(ImageFormat::Avif));
    }

    #[test]
    fn prepare_job_probes_real_file_header_and_estimates_by_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let make_box = |kind: &[u8; 4], payload: &[u8]| {
            let mut b = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(kind);
            b.extend_from_slice(payload);
            b
        };
        let make_full = |kind: &[u8; 4], ver: u8, body: &[u8]| {
            let mut p = vec![ver, 0, 0, 0];
            p.extend_from_slice(body);
            make_box(kind, &p)
        };
        let mut ispe_body = Vec::new();
        ispe_body.extend_from_slice(&12256u32.to_be_bytes());
        ispe_body.extend_from_slice(&8160u32.to_be_bytes());
        let ipco = make_box(b"ipco", &make_full(b"ispe", 0, &ispe_body));
        let iprp = make_box(b"iprp", &ipco);
        let meta = make_full(b"meta", 0, &iprp);
        let ftyp = make_box(b"ftyp", b"avif\0\0\0\0mif1");
        let avif_bytes = [ftyp, meta].concat();
        let path = dir.path().join("renamed_as.heic");
        std::io::Write::write_all(&mut File::create(&path).unwrap(), &avif_bytes).unwrap();

        let item = PendingItem {
            id: FileId(9),
            rel_path: "renamed_as.heic".to_owned(),
            file_size: avif_bytes.len() as u64,
            mtime_ns: 0,
            content_hash: None,
            kind: MediaKind::Image,
            // Intentionally wrong extension format; header probe detects real AVIF.
            format: ImageFormat::Heif,
        };
        let missing = MissingCodecs::new();
        let key = PoisonKey::from_volume_and_path("v", "renamed_as.heic", item.file_size, 0);
        let job = prepare_job_with(item, path, key, &missing).expect("prepared");
        assert_eq!(job.header.unwrap().format, ImageFormat::Avif);
        assert!(job.file.is_some());
        let mem = job.memory(256_000_000);
        assert!(mem > 800 * MB, "expected >800 MiB, got {} MiB", mem / MB);
    }

    /// Virus scanners make opening slow, and one thread prepares all files.
    #[test]
    fn a_jpeg_is_not_opened_before_a_worker_has_it() {
        let item = PendingItem {
            id: FileId(1),
            rel_path: "a.jpg".into(),
            file_size: 3 * MB,
            mtime_ns: 0,
            kind: MediaKind::Image,
            format: ImageFormat::Jpeg,
            content_hash: None,
        };
        let key = PoisonKey::from_volume_and_path("v", "a.jpg", 3 * MB, 0);
        let job = prepare_job(item, "not/there/a.jpg".into(), key).expect("a job");
        assert!(job.file.is_none() && job.header.is_none());
        assert_eq!(job.memory(256_000_000), 11 * MB);
    }
}
