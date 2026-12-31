//! Reads one file: hash, metadata and thumbnail from a single pass over the disk.
#![forbid(unsafe_code)]

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use albumen_db::{FileContents, ItemSearchMeta, PendingItem, VideoContents};
use albumen_decode::{DecodeRequest, DecoderRegistry, PngDecoder, WebpDecoder};
use albumen_jobs::{PoisonJournal, PoisonKey};
use albumen_metadata::{MetadataSnapshot, detect_format_from_bytes, read_embedded_fields};
use albumen_model::{
    ColorSpaceHint, ContentHash, DecodeErrorKind, FileStatus, ImageFormat, MediaKind, Orientation,
    ThumbLocation, ThumbTier,
};
use albumen_scan::{compute_content_hash, hash_bytes, open_local, read_local_file};
use albumen_thumb::{
    BuiltThumbnail, PackWriter, ThumbError, build_thumbnail_from_decoded,
    build_thumbnail_from_rgba, decode_and_build_thumbnail, encode_frame_bytes,
};

use crate::capture_time::{capture_time, container_time};
use crate::metadata_api::{probe_is_cloud_placeholder, search_metadata};

/// Larger files are decoded from disk and go without embedded metadata.
const MAX_IN_MEMORY: u64 = 256 * 1024 * 1024;
const MB: u64 = 1024 * 1024;

/// What the threads that read files share.
#[derive(Debug, Clone)]
pub(super) struct ReadContext {
    pub(super) decoders: Arc<DecoderRegistry>,
    pub(super) journal: Arc<PoisonJournal>,
    pub(super) packs: Arc<Mutex<PackWriter>>,
    pub(super) max_pixels: u64,
}

#[derive(Debug)]
pub(super) struct FileJob {
    pub(super) item: PendingItem,
    pub(super) path: PathBuf,
    pub(super) key: PoisonKey,
}

impl FileJob {
    /// Rough peak memory while this file is read, to limit how many are read at once.
    pub(super) fn memory(&self) -> u64 {
        let size = self.item.file_size;
        match (self.item.kind, self.item.format) {
            (MediaKind::Video, _) => 32 * MB,
            // Decoded at reduced size, hardly more than the file itself.
            (_, ImageFormat::Jpeg) => size + 4 * MB,
            (_, ImageFormat::Heif | ImageFormat::Avif) => size + 48 * MB,
            (_, ImageFormat::WebP) => size.saturating_mul(24),
            _ => size.saturating_mul(4),
        }
        .max(4 * MB)
    }
}

impl ReadContext {
    /// Returns `None` if the file could not be read now but may be later.
    pub(super) fn read(&self, job: &FileJob) -> Option<FileContents> {
        // It may have been replaced by a placeholder since the folder was listed.
        if !probe_is_cloud_placeholder(&job.path).is_ok_and(|cloud| !cloud) {
            return None;
        }
        if job.item.kind == MediaKind::Video {
            self.read_video(job)
        } else {
            self.read_image(job)
        }
    }

    fn read_image(&self, job: &FileJob) -> Option<FileContents> {
        let bytes = read_local_file(&job.path, MAX_IN_MEMORY).ok()?;
        let content_hash = match (&job.item.content_hash, &bytes) {
            (Some(known), _) => *known,
            (None, Some(bytes)) => hash_bytes(bytes),
            (None, None) => compute_content_hash(&job.path, job.item.file_size, false).ok()?,
        };
        let format = bytes
            .as_deref()
            .map(detect_format_from_bytes)
            .filter(|&format| format != ImageFormat::Unknown)
            .unwrap_or(job.item.format);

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

        let mut contents = describe_image(job, content_hash, embedded.as_ref());
        contents.clip = clip;
        match built {
            Ok(built) => {
                contents.size = Some(built.source_size);
                contents.dhash = Some(built.dhash);
                contents.grid_thumb = Some(self.store(&built, content_hash)?);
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
