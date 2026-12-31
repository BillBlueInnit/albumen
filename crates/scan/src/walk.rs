use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use albumen_model::{
    DualTime, FileId, FileStatus, ImageFormat, ItemRecord, MediaEntry, MediaKind, Orientation,
    TimeSource, VolumeId,
};
use rayon::prelude::*;

use crate::ScanError;
use crate::cloud::cloud_guard_item;
use crate::hash::compute_content_hash;

/// Raw directory entry consumed by [`scan_root`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDirEntry {
    pub name: OsString,
    pub is_dir: bool,
    pub is_symlink_or_junction: bool,
    pub is_cloud_placeholder: bool,
    /// The system does not show it to users unless they ask for that.
    pub is_hidden: bool,
    pub file_size: u64,
    pub mtime_ns: i64,
}

/// OS directory listing boundary (allows injecting synthetic cloud/error entries in tests).
pub trait DirReader: Send + Sync {
    /// Lists direct children of `path` without opening any files.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<RawDirEntry>>;

    /// Like [`Self::read_dir`], but may leave out files. Used for unchanged directories,
    /// where asking for the details of every file would be most of the work.
    fn read_subdirs(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        self.read_dir(path)
    }

    /// Whether `dir` has a file with this name.
    fn has_file(&self, dir: &Path, name: &str) -> bool {
        fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file())
    }

    /// Reads the directory's own modification time in Unix nanoseconds, if available.
    fn dir_mtime_ns(&self, path: &Path) -> Option<i64> {
        #[cfg(windows)]
        let meta = {
            let extended = albumen_platform_win::fs::to_extended_length_path(path);
            fs::symlink_metadata(Path::new(&extended)).ok()?
        };
        #[cfg(not(windows))]
        let meta = fs::symlink_metadata(path).ok()?;
        system_time_to_unix_ns(meta.modified().ok()?)
    }
}

/// Default directory reader backed by `FindFirstFileExW` on Windows (ADR 0006).
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformDirReader;

impl DirReader for PlatformDirReader {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        #[cfg(windows)]
        {
            let entries = albumen_platform_win::fs::read_dir_fast(path)?;
            Ok(entries
                .into_iter()
                .map(|e| RawDirEntry {
                    name: e.name,
                    is_dir: e.is_dir,
                    is_symlink_or_junction: e.is_symlink_or_junction,
                    is_cloud_placeholder: e.is_cloud_placeholder,
                    is_hidden: e.is_hidden,
                    file_size: e.file_size,
                    mtime_ns: e.mtime_ns.unwrap_or(0),
                })
                .collect())
        }
        #[cfg(not(windows))]
        {
            let entries: Vec<fs::DirEntry> = fs::read_dir(path)?.collect::<io::Result<_>>()?;
            // One system call per file. On a cold disk each of them has to wait.
            entries
                .par_iter()
                .with_min_len(128)
                .map(raw_entry)
                .filter(|entry| !is_gone(entry))
                .collect()
        }
    }

    #[cfg(not(windows))]
    fn read_subdirs(&self, path: &Path) -> io::Result<Vec<RawDirEntry>> {
        let mut dirs = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            // The type comes with the listing, without a look at the file itself.
            if entry.file_type()?.is_dir() {
                let entry = raw_entry(&entry);
                if !is_gone(&entry) {
                    dirs.push(entry?);
                }
            }
        }
        Ok(dirs)
    }
}

/// Deleted between listing the folder and looking at the entry.
#[cfg(not(windows))]
fn is_gone(entry: &io::Result<RawDirEntry>) -> bool {
    matches!(entry, Err(err) if err.kind() == io::ErrorKind::NotFound)
}

/// How everything but Windows hides something.
#[cfg(not(windows))]
pub fn is_dot_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

#[cfg(not(windows))]
fn raw_entry(entry: &fs::DirEntry) -> io::Result<RawDirEntry> {
    let kind = entry.file_type()?;
    let is_hidden = is_dot_name(&entry.file_name());
    if kind.is_symlink() {
        return Ok(RawDirEntry {
            name: entry.file_name(),
            is_dir: false,
            is_symlink_or_junction: true,
            is_cloud_placeholder: false,
            is_hidden,
            file_size: 0,
            mtime_ns: 0,
        });
    }
    let meta = entry.metadata()?;
    #[cfg(target_os = "macos")]
    let (offline, is_hidden) = {
        use std::os::macos::fs::MetadataExt;
        let flags = meta.st_flags();
        // UF_DATALESS and UF_HIDDEN
        (flags & 0x4000_0000 != 0, is_hidden || flags & 0x8000 != 0)
    };
    #[cfg(not(target_os = "macos"))]
    let offline = false;
    Ok(RawDirEntry {
        name: entry.file_name(),
        is_dir: kind.is_dir(),
        is_symlink_or_junction: false,
        is_cloud_placeholder: offline,
        is_hidden,
        file_size: if kind.is_dir() { 0 } else { meta.len() },
        mtime_ns: meta
            .modified()
            .ok()
            .and_then(system_time_to_unix_ns)
            .unwrap_or(0),
    })
}

/// Scan configuration flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOptions {
    /// Bypass directory-mtime pruning and re-process every directory.
    pub full_rescan: bool,
    /// Compute BLAKE3 content hashes for non-cloud media files.
    pub compute_hashes: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            full_rescan: false,
            compute_hashes: true,
        }
    }
}

/// Snapshot of media file paths present inside a directory that walked cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirDeletionSet {
    pub rel_dir: String,
    pub present_rel_paths: Vec<String>,
}

/// Summary counters collected during a scan pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    pub dirs_visited: usize,
    pub dirs_pruned: usize,
    pub dirs_errored: usize,
    pub files_seen: usize,
    pub files_upserted: usize,
    pub cloud_placeholders: usize,
    pub symlinks_skipped: usize,
    pub unsupported_skipped: usize,
    pub hash_errors: usize,
}

/// Batched scan output ready for `albumen-db`'s single writer thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanBatch {
    pub volume_id: VolumeId,
    pub dir_updates: Vec<(String, i64)>,
    pub upserts: Vec<ItemRecord>,
    pub deleted_in_dir: Vec<DirDeletionSet>,
    /// `(rel_dir, present_subdir_rel_paths)` for every directory whose listing
    /// succeeded with zero I/O errors (including pruned directories).
    ///
    /// Cloud/offline subdirectories skipped from descent are retained in
    /// `present_subdir_rel_paths` so previously indexed descendants are not
    /// falsely marked `Missing`; symlinks/junctions are excluded.
    pub present_subdirs: Vec<(String, Vec<String>)>,
    pub stats: ScanStats,
}

impl ScanBatch {
    fn new(volume_id: VolumeId) -> Self {
        Self {
            volume_id,
            dir_updates: Vec::new(),
            upserts: Vec::new(),
            deleted_in_dir: Vec::new(),
            present_subdirs: Vec::new(),
            stats: ScanStats::default(),
        }
    }
}

struct DirOutcome {
    next_dirs: Vec<(PathBuf, String, Option<i64>)>,
    dir_update: Option<(String, i64)>,
    upserts: Vec<ItemRecord>,
    deletion_set: Option<DirDeletionSet>,
    present_subdirs: Option<(String, Vec<String>)>,
    stats: ScanStats,
}

/// Scans `root` using [`PlatformDirReader`].
pub fn scan_root_default(
    root: &Path,
    volume_id: VolumeId,
    cached_dir_mtimes: &HashMap<String, i64>,
    opts: &ScanOptions,
) -> ScanBatch {
    scan_root(root, volume_id, cached_dir_mtimes, opts, &PlatformDirReader)
}

/// Performs a parallel level-by-level walk over `root` using `reader`.
///
/// Even when a directory's mtime matches `cached_dir_mtimes` (pruning file
/// re-parsing/hashing in that directory), non-symlink subdirectories are still
/// descended because descendant edits do not update grandparent mtimes.
///
/// `deleted_in_dir` is emitted only for directories that were read with zero
/// I/O errors and were not pruned.
pub fn scan_root(
    root: &Path,
    volume_id: VolumeId,
    cached_dir_mtimes: &HashMap<String, i64>,
    opts: &ScanOptions,
    reader: &dyn DirReader,
) -> ScanBatch {
    scan_root_with_stop(
        root,
        volume_id,
        cached_dir_mtimes,
        opts,
        reader,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap_or_else(|| ScanBatch::new(volume_id))
}

/// Discard a cancelled walk as a whole. Partial directory listings must
/// never be committed as evidence that files disappeared.
pub fn scan_root_with_stop(
    root: &Path,
    volume_id: VolumeId,
    cached_dir_mtimes: &HashMap<String, i64>,
    opts: &ScanOptions,
    reader: &dyn DirReader,
    stop: &std::sync::atomic::AtomicBool,
) -> Option<ScanBatch> {
    let mut batch = ScanBatch::new(volume_id);

    let mut frontier = vec![(root.to_path_buf(), String::new(), None)];
    while !frontier.is_empty() {
        let outcomes: Vec<DirOutcome> = frontier
            .par_iter()
            .map(|(dir_path, rel_dir, known_mtime_ns)| {
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    return None;
                }
                Some(process_dir(
                    dir_path,
                    rel_dir,
                    *known_mtime_ns,
                    volume_id,
                    cached_dir_mtimes,
                    (opts, stop),
                    reader,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }

        let mut next_frontier = Vec::new();
        for outcome in outcomes {
            next_frontier.extend(outcome.next_dirs);
            if let Some(update) = outcome.dir_update {
                batch.dir_updates.push(update);
            }
            batch.upserts.extend(outcome.upserts);
            if let Some(del) = outcome.deletion_set {
                batch.deleted_in_dir.push(del);
            }
            if let Some(subdirs) = outcome.present_subdirs {
                batch.present_subdirs.push(subdirs);
            }
            merge_stats(&mut batch.stats, outcome.stats);
        }
        frontier = next_frontier;
    }

    Some(batch)
}

fn process_dir(
    dir_path: &Path,
    rel_dir: &str,
    known_mtime_ns: Option<i64>,
    volume_id: VolumeId,
    cached_dir_mtimes: &HashMap<String, i64>,
    (opts, stop): (&ScanOptions, &std::sync::atomic::AtomicBool),
    reader: &dyn DirReader,
) -> DirOutcome {
    let mut stats = ScanStats {
        dirs_visited: 1,
        ..ScanStats::default()
    };

    let dir_mtime = known_mtime_ns.or_else(|| reader.dir_mtime_ns(dir_path));
    let pruned = !opts.full_rescan
        && cached_dir_mtimes
            .get(rel_dir)
            .copied()
            .zip(dir_mtime)
            .is_some_and(|(cached, current)| cached == current);

    let listing = if pruned {
        reader.read_subdirs(dir_path)
    } else {
        reader.read_dir(dir_path)
    };
    let entries = match listing {
        Ok(entries) => entries,
        Err(_) => {
            stats.dirs_errored = 1;
            return DirOutcome {
                next_dirs: Vec::new(),
                dir_update: None,
                upserts: Vec::new(),
                deletion_set: None,
                present_subdirs: None,
                stats,
            };
        }
    };

    let mut next_dirs = Vec::new();
    let mut upserts = Vec::new();
    let mut present_rel_paths = Vec::new();
    let mut present_subdirs = Vec::new();

    if pruned {
        stats.dirs_pruned = 1;
    }

    for entry in entries {
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        // Reject ALL symlinks and junctions (both directory and file) before
        // branching or opening anything to avoid cloud hydration, loops, and
        // arbitrary path traversal (SAFE-01).
        if entry.is_symlink_or_junction {
            stats.symlinks_skipped += 1;
            continue;
        }

        let name_str = entry.name.to_string_lossy();
        let Some(child_rel) = join_rel(rel_dir, &name_str) else {
            continue;
        };

        if entry.is_dir {
            present_subdirs.push(child_rel.clone());
            // Do not descend into dehydrated/offline directories (SAFE-16).
            // Normal synced OneDrive folders carry IO_REPARSE_TAG_CLOUD without
            // RECALL_ON_OPEN/OFFLINE, so `is_cloud_placeholder` remains false.
            if entry.is_cloud_placeholder {
                stats.cloud_placeholders += 1;
                continue;
            }
            let child_path = dir_path.join(&entry.name);
            let child_mtime = (entry.mtime_ns != 0).then_some(entry.mtime_ns);
            next_dirs.push((child_path, child_rel, child_mtime));
            continue;
        }

        if pruned {
            continue;
        }

        stats.files_seen += 1;
        let format = ext_from_name(&name_str)
            .map(ImageFormat::from_extension)
            .unwrap_or(ImageFormat::Unknown);
        let kind = media_kind(&name_str);
        if format == ImageFormat::Unknown && kind != MediaKind::Video {
            stats.unsupported_skipped += 1;
            continue;
        }

        if entry.is_cloud_placeholder {
            stats.cloud_placeholders += 1;
            present_rel_paths.push(child_rel.clone());
            upserts.push(cloud_guard_item(
                volume_id,
                child_rel,
                entry.file_size,
                entry.mtime_ns,
                format,
            ));
            stats.files_upserted += 1;
            continue;
        }

        let full_path = dir_path.join(&entry.name);
        let content_hash = if opts.compute_hashes {
            match compute_content_hash(&full_path, entry.file_size, false) {
                Ok(hash) => Some(hash),
                Err(ScanError::CloudPlaceholderBlocked(_)) => {
                    // File dehydrated between directory listing and open (TOCTOU, SAFE-02).
                    stats.cloud_placeholders += 1;
                    present_rel_paths.push(child_rel.clone());
                    upserts.push(cloud_guard_item(
                        volume_id,
                        child_rel,
                        entry.file_size,
                        entry.mtime_ns,
                        format,
                    ));
                    stats.files_upserted += 1;
                    continue;
                }
                Err(_) => {
                    stats.hash_errors += 1;
                    None
                }
            }
        } else {
            None
        };

        let mtime_ms = entry.mtime_ns.div_euclid(1_000_000);
        present_rel_paths.push(child_rel.clone());
        upserts.push(ItemRecord {
            entry: MediaEntry {
                id: FileId(0),
                content_hash,
                volume_id,
                kind,
                time: DualTime {
                    local_wall_ms: mtime_ms,
                    utc_sort_ms: mtime_ms,
                    tz_offset_min: None,
                    source: TimeSource::FileMtime,
                },
                width: None,
                height: None,
                orientation: Orientation::IDENTITY,
                status: FileStatus::Online,
                is_cloud_placeholder: false,
            },
            rel_path: child_rel,
            file_size: entry.file_size,
            mtime_ns: entry.mtime_ns,
            format,
            grid_thumb: None,
            preview_thumb: None,
        });
        stats.files_upserted += 1;
    }

    let (dir_update, deletion_set) = if pruned {
        (None, None)
    } else {
        (
            dir_mtime.map(|mt| (rel_dir.to_owned(), mt)),
            Some(DirDeletionSet {
                rel_dir: rel_dir.to_owned(),
                present_rel_paths,
            }),
        )
    };

    DirOutcome {
        next_dirs,
        dir_update,
        upserts,
        deletion_set,
        present_subdirs: Some((rel_dir.to_owned(), present_subdirs)),
        stats,
    }
}

pub(crate) fn join_rel(parent: &str, name: &str) -> Option<String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return None;
    }
    if parent.is_empty() {
        Some(name.to_owned())
    } else {
        Some(format!("{parent}/{name}"))
    }
}

pub(crate) fn media_kind(name: &str) -> MediaKind {
    if ext_from_name(name).is_some_and(MediaKind::is_video_extension) {
        MediaKind::Video
    } else {
        MediaKind::Image
    }
}

fn ext_from_name(name: &str) -> Option<&str> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.is_empty() { None } else { Some(ext) }
}

fn system_time_to_unix_ns(time: std::time::SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).ok(),
        Err(e) => {
            let neg = i128::try_from(e.duration().as_nanos()).ok()?;
            i64::try_from(-neg).ok()
        }
    }
}

fn merge_stats(dst: &mut ScanStats, src: ScanStats) {
    dst.dirs_visited += src.dirs_visited;
    dst.dirs_pruned += src.dirs_pruned;
    dst.dirs_errored += src.dirs_errored;
    dst.files_seen += src.files_seen;
    dst.files_upserted += src.files_upserted;
    dst.cloud_placeholders += src.cloud_placeholders;
    dst.symlinks_skipped += src.symlinks_skipped;
    dst.unsupported_skipped += src.unsupported_skipped;
    dst.hash_errors += src.hash_errors;
}
