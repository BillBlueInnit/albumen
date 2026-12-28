//! Build the library snapshot on a background thread. Grid workers read only
//! cached JPEG frames, never originals or cloud placeholders.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{ThumbJob, ThumbnailPixels, TimelineItem, TimelineSection, civil_from_days};
use crate::{EngineConfig, EngineError, EnginePaths, HeadlessEngine};
use albumen_decode::{DecodeRequest, DecoderRegistry};
use albumen_model::{FileId, FileStatus, ImageFormat, ThumbLocation, ThumbTier};
use albumen_thumb::PackReader;

pub(super) struct Library {
    pub(super) sections: Vec<TimelineSection>,
    pub(super) items: Vec<TimelineItem>,
    paths: Vec<Option<PathBuf>>,
    locations: HashMap<FileId, ThumbLocation>,
    shell_paths: HashMap<FileId, PathBuf>,
    reader: PackReader,
    decoders: DecoderRegistry,
}

impl Library {
    pub(super) fn scan(
        paths: EnginePaths,
        roots: Vec<PathBuf>,
        stop: &AtomicBool,
    ) -> Result<(Self, bool), EngineError> {
        let engine = HeadlessEngine::open(EngineConfig::new(paths.clone()))?;
        let favorites = engine.favorites()?;
        let reader = albumen_db::open_index_reader(&paths.index_db_path())?;
        let mut online = HashSet::new();
        let mut durations = HashMap::new();
        let mut shell_paths = HashMap::new();
        let configured: HashSet<_> = roots.iter().cloned().collect();
        let mut rows = Vec::new();
        let mut incomplete = false;
        for root in roots {
            if stop.load(Ordering::Acquire) {
                break;
            }
            if !root.is_absolute()
                || !root.is_dir()
                || !crate::albums::safe_ancestors(&root.join("entry"))
            {
                incomplete = true;
                continue;
            }
            let Ok(summary) = engine.scan_with_stop(&root, false, true, stop) else {
                incomplete = true;
                continue;
            };
            incomplete |= summary.dirs_errored != 0;
            online.insert(summary.volume_id);
        }
        for volume in reader.list_volumes()? {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let root = PathBuf::from(volume.mount_point);
            let offline = !online.contains(&volume.id);
            if offline {
                let removed = !configured.contains(&root);
                engine.deactivate_root(volume.id, removed)?;
                if removed {
                    continue;
                }
            }
            durations.extend(reader.video_durations(volume.id)?);
            let mut after = FileId(0);
            while !stop.load(Ordering::Acquire) {
                let batch = reader.timeline_batch(volume.id, after)?;
                let Some(last) = batch.last() else {
                    break;
                };
                after = last.entry.id;
                for row in batch {
                    let Some(rel) = crate::engine::validate_rel_path(&row.rel_path) else {
                        continue;
                    };
                    let Some(name) = rel.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    let mut e = row.entry;
                    if offline {
                        e.status = FileStatus::Offline;
                    }
                    let local = e.status == FileStatus::Online && !e.is_cloud_placeholder;
                    if !offline
                        && row.grid_thumb.is_none()
                        && (e.is_cloud_placeholder || e.kind == albumen_model::MediaKind::Video)
                        && !matches!(e.status, FileStatus::Poisoned | FileStatus::Unsupported)
                    {
                        shell_paths.insert(e.id, root.join(&rel));
                    }
                    rows.push((
                        e,
                        name.to_owned(),
                        local.then(|| root.join(&rel)),
                        row.grid_thumb,
                    ));
                }
            }
        }
        engine.shutdown()?;
        rows.sort_unstable_by_key(|(e, ..)| {
            std::cmp::Reverse((
                e.time.local_wall_ms.div_euclid(86_400_000),
                e.time.utc_sort_ms,
                e.id,
            ))
        });
        let mut data = Self {
            items: Vec::with_capacity(rows.len()),
            sections: Vec::new(),
            paths: Vec::with_capacity(rows.len()),
            locations: HashMap::new(),
            shell_paths,
            reader: PackReader::new(paths.thumbs_dir(), ThumbTier::Grid),
            decoders: DecoderRegistry::default_registry(),
        };
        for (e, filename, path, thumb) in rows {
            let wall = e.time.local_wall_ms;
            let (year, month, day) = civil_from_days(wall.div_euclid(86_400_000));
            if data
                .sections
                .last()
                .is_none_or(|s| (s.year, s.month, s.day) != (year, month, day))
            {
                data.sections.push(TimelineSection {
                    year,
                    month,
                    day,
                    section_index: data.sections.len() as u32,
                    first_item_index: data.items.len() as u32,
                    item_count: 0,
                });
            }
            let Some(section) = data.sections.last_mut() else {
                continue;
            };
            section.item_count += 1;
            let minutes = wall.rem_euclid(86_400_000) / 60_000;
            data.items.push(TimelineItem {
                id: e.id,
                section_index: section.section_index,
                filename,
                kind: e.kind,
                width: e.width.unwrap_or(0),
                height: e.height.unwrap_or(0),
                year,
                month,
                day,
                hour: (minutes / 60) as u8,
                minute: (minutes % 60) as u8,
                is_favorite: e.content_hash.is_some_and(|h| favorites.contains(&h)),
                is_offline: e.status == FileStatus::Offline,
                is_cloud_placeholder: e.is_cloud_placeholder,
                duration_ms: durations.get(&e.id).and_then(|&ms| u32::try_from(ms).ok()),
            });
            data.paths.push(path);
            if let Some(location) = thumb {
                data.locations.insert(e.id, location);
            }
        }
        Ok((data, incomplete))
    }

    pub(super) fn path(&self, index: usize) -> Option<PathBuf> {
        self.paths.get(index)?.clone()
    }

    pub(super) fn thumbnail(&self, job: ThumbJob) -> Option<ThumbnailPixels> {
        if let Some(path) = self.shell_paths.get(&job.item_id) {
            let crate::cloud::CloudThumbOutcome::Cached {
                width,
                height,
                rgba8,
            } = crate::cloud::fetch_cached_cloud_thumbnail(path, ThumbTier::Grid.max_edge())
            else {
                return None;
            };
            return Some(ThumbnailPixels {
                item_id: job.item_id,
                generation: job.generation,
                width,
                height,
                rgba8,
            });
        }
        let bytes = self.reader.read(*self.locations.get(&job.item_id)?).ok()?;
        let edge = u64::from(ThumbTier::Grid.max_edge());
        let req = DecodeRequest::from_bytes(bytes, ImageFormat::Jpeg, edge * edge);
        let image = self.decoders.decode(&req).ok()?;
        Some(ThumbnailPixels {
            item_id: job.item_id,
            generation: job.generation,
            width: image.width,
            height: image.height,
            rgba8: image.rgba,
        })
    }
}
