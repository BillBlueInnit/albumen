//! Facade for EXIF/XMP inspection, editing, filtering, D4 rotation, and verified
//! atomic write-back (M2 Wave 3a, ADR 0007, ADR 0009, ADR 0020).
//!
//! `crates/app` depends solely on `albumen-core-api`, so this module exposes
//! plain-data view DTOs and re-exports the minimal enums needed by UI controllers
//! (`RotationStep`, `TagCategory`, `TagLocale`, `ValueKind`, `Editability`,
//! `MetadataErrorCode`). No raw user paths or GPS coordinates appear in errors.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use albumen_db::albums::{OverrideFieldRecord, OverrideMutation};
use albumen_db::{DbError, LibraryDb};
pub use albumen_metadata::MetadataErrorCode;
pub use albumen_metadata::rotate::RotationStep;
pub use albumen_metadata::tags::{Editability, TagCategory, TagLocale, ValueKind};
use albumen_metadata::writer::{
    MetadataEditRequest, MetadataWriteRequest, apply_metadata_edits, rotate_file_orientation,
};
use albumen_metadata::xmp::{XmpDocument, parse_xmp_packet, read_sidecar, write_sidecar_atomic};
use albumen_metadata::{
    MetadataError, MetadataHooks, TAG_CATALOG, TagDef, TagValue, find_tag_by_id,
    is_safe_editable_user_comment, read_file_metadata, rotate_orientation, search_tags_with_values,
    sidecar_path_for, supports_in_place_write, tags_by_category, validate_tag_value,
};
use albumen_model::{ContentHash, DualTime, ImageFormat, Orientation, TimeSource};
use albumen_scan::{SelfWriteSuppressor, compute_content_hash};
use thiserror::Error;

const DEFAULT_SELF_WRITE_SUPPRESS_TTL: Duration = Duration::from_secs(5);

/// Filter chips exposed by the Albumen-native metadata inspector/editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetadataFilterMode {
    #[default]
    All,
    Common,
    Populated,
    Empty,
    Modified,
}

/// Origin of a field value surfaced in [`MetadataFieldView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataValueSource {
    Empty,
    File,
    Sidecar,
    LibraryOverride,
}

/// Plain-data view model for a single canonical catalog field inside the UI inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataFieldView {
    pub tag_id: String,
    pub ifd_path: String,
    pub english_name: String,
    pub label: String,
    pub zh_label: String,
    pub en_label: String,
    pub category: TagCategory,
    pub category_key: String,
    pub category_label: String,
    pub value: String,
    pub placeholder: String,
    pub value_kind: ValueKind,
    pub is_common: bool,
    pub is_read_only: bool,
    pub is_enum: bool,
    pub is_modified: bool,
    pub source: MetadataValueSource,
}

/// Plain-data metadata snapshot returned to `crates/app` controllers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataSnapshotView {
    pub format: ImageFormat,
    pub is_format_read_only: bool,
    pub xmp_sidecar_present: bool,
    pub has_maker_note: bool,
    pub maker_note_len: Option<usize>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Orientation,
    pub image_data_hash: Option<[u8; 32]>,
    pub fields: Vec<MetadataFieldView>,
}

/// One pending or saved tag edit submitted through [`MetadataService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataEdit {
    pub tag_id: String,
    pub value: Option<String>,
    pub prev_value: Option<String>,
}

/// Parameters for [`MetadataService::apply_edits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyEditsRequest<'a> {
    pub target: &'a Path,
    pub format: ImageFormat,
    pub is_cloud_placeholder: bool,
    pub content_hash: Option<ContentHash>,
    pub edits: &'a [MetadataEdit],
    pub write_xmp_sidecar: bool,
    pub now_ms: i64,
}

/// Where [`MetadataService::apply_edits`] persisted the user's changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteDestination {
    /// Written directly into JPEG/PNG/WebP via the 6-step verified atomic pipeline.
    InPlaceFile,
    /// Read-only format (HEIF/AVIF/GIF/Unknown): stored safely in `library.db`
    /// `user_overrides` with optional `.xmp` sidecar.
    LibraryOverride { sidecar_written: bool },
}

/// Errors produced by metadata service operations (never exposes raw user paths or GPS).
#[derive(Debug, Error)]
pub enum MetadataApiError {
    #[error("metadata error ({code:?}): {message}")]
    Metadata {
        code: MetadataErrorCode,
        message: String,
    },
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("cloud placeholder files cannot be edited or read before explicit download")]
    CloudPlaceholderBlocked,
    #[error("content hash is required for read-only library overrides")]
    MissingContentHash,
    #[error("validation failed for tag {tag_id}: {reason}")]
    Validation { tag_id: String, reason: String },
}

impl From<MetadataError> for MetadataApiError {
    fn from(err: MetadataError) -> Self {
        if err.code() == MetadataErrorCode::CloudPlaceholderBlocked {
            Self::CloudPlaceholderBlocked
        } else {
            Self::Metadata {
                code: err.code(),
                message: err.message().to_owned(),
            }
        }
    }
}

/// [`MetadataHooks`] bridge connecting `albumen-metadata` to the live watcher
/// self-write suppressor and OS atomic replace (`ReplaceFileW` / `MoveFileExW` on Windows).
#[derive(Debug, Clone)]
pub struct PlatformMetadataHooks {
    suppressor: Arc<SelfWriteSuppressor>,
    suppress_ttl: Duration,
}

impl PlatformMetadataHooks {
    /// Builds hooks backed by `suppressor` with the default suppression TTL.
    pub fn new(suppressor: Arc<SelfWriteSuppressor>) -> Self {
        Self {
            suppressor,
            suppress_ttl: DEFAULT_SELF_WRITE_SUPPRESS_TTL,
        }
    }

    /// Overrides the self-write suppression duration.
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.suppress_ttl = ttl;
        self
    }
}

impl MetadataHooks for PlatformMetadataHooks {
    fn before_replace(&self, target: &Path) -> Result<(), MetadataError> {
        self.suppressor.register(target, self.suppress_ttl);
        Ok(())
    }

    fn replace_atomic(&self, target: &Path, staged: &Path) -> Result<(), MetadataError> {
        replace_atomic_impl(target, staged)
    }
}

#[cfg(windows)]
fn replace_atomic_impl(target: &Path, staged: &Path) -> Result<(), MetadataError> {
    use albumen_platform_win::file_ops::{FileOpError, move_file_new_atomic, replace_file_atomic};

    // Call `ReplaceFileW` first (no `target.exists()` TOCTOU). Only when `target`
    // truly does not exist yet (for example a brand-new `.xmp` sidecar), invoke
    // `MoveFileExW` WITHOUT `MOVEFILE_REPLACE_EXISTING`, retrying `ReplaceFileW`
    // only if a concurrent writer created `target` in between.
    match replace_file_atomic(target, staged, None) {
        Ok(()) => Ok(()),
        Err(FileOpError::Io(ref err)) if err.kind() == ErrorKind::NotFound => {
            match move_file_new_atomic(target, staged) {
                Ok(()) => Ok(()),
                Err(FileOpError::AlreadyExists) => replace_file_atomic(target, staged, None)
                    .map_err(|err| {
                        MetadataError::new(
                            MetadataErrorCode::HookFailed,
                            format!("atomic replace retry failed: {err}"),
                        )
                    }),
                Err(err) => Err(MetadataError::new(
                    MetadataErrorCode::HookFailed,
                    format!("atomic create move failed: {err}"),
                )),
            }
        }
        Err(err) => Err(MetadataError::new(
            MetadataErrorCode::HookFailed,
            format!("atomic replace failed: {err}"),
        )),
    }
}

#[cfg(not(windows))]
fn replace_atomic_impl(target: &Path, staged: &Path) -> Result<(), MetadataError> {
    fs::rename(staged, target)
        .map_err(|err| MetadataError::new(MetadataErrorCode::Io, format!("rename failed: {err}")))
}

/// Computes the sibling `.xmp` sidecar path (`photo.heic` -> `photo.heic.xmp`).
pub fn xmp_sidecar_path(path: &Path) -> PathBuf {
    sidecar_path_for(path)
}

/// Inspects `path` via `symlink_metadata` **without** opening or hydrating it
/// (ADR 0007). Returns `Ok(true)` for cloud placeholders/offline files,
/// `Ok(false)` for regular local files or missing paths, and `Err` if metadata
/// cannot be read or indicates a symlink.
pub fn probe_is_cloud_placeholder(path: &Path) -> Result<bool, MetadataApiError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(MetadataApiError::Metadata {
                code: MetadataErrorCode::Io,
                message: format!("failed to inspect file metadata ({:?})", err.kind()),
            });
        }
    };
    if meta.file_type().is_symlink() {
        return Err(MetadataApiError::Metadata {
            code: MetadataErrorCode::InvalidStagingPath,
            message: "refusing to open symlink target".to_owned(),
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if albumen_scan::is_cloud_placeholder_attrs(meta.file_attributes()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Computes the two-level BLAKE3 [`ContentHash`] for a verified local file,
/// refusing cloud placeholders before opening disk (ADR 0007).
pub fn compute_local_content_hash(
    path: &Path,
    is_cloud_placeholder: bool,
) -> Result<ContentHash, MetadataApiError> {
    if is_cloud_placeholder {
        return Err(MetadataApiError::CloudPlaceholderBlocked);
    }
    let len =
        fs::symlink_metadata(path)
            .map(|m| m.len())
            .map_err(|err| MetadataApiError::Metadata {
                code: MetadataErrorCode::Io,
                message: format!("failed to stat file ({:?})", err.kind()),
            })?;
    compute_content_hash(path, len, false).map_err(|err| MetadataApiError::Metadata {
        code: MetadataErrorCode::Io,
        message: format!("failed to hash file: {err}"),
    })
}

/// Extracts the real capture [`DualTime`] from a loaded snapshot (`DateTimeOriginal`
/// and optional `OffsetTimeOriginal`), falling back to filesystem `mtime` (never
/// `SystemTime::now()`).
pub fn resolve_snapshot_dual_time(snap: &MetadataSnapshotView, path: &Path) -> Option<DualTime> {
    let raw_dt = snap
        .fields
        .iter()
        .find(|f| f.tag_id == "exif.date_time_original")
        .map(|f| f.value.trim())
        .filter(|v| !v.is_empty());
    if let Some(dt_str) = raw_dt
        && let Some(civil) = parse_exif_civil_datetime(dt_str)
    {
        let raw_off = snap
            .fields
            .iter()
            .find(|f| f.tag_id == "exif.offset_time_original")
            .map(|f| f.value.trim())
            .filter(|v| !v.is_empty());
        if let Some(off_str) = raw_off
            && let Some(off_min) = parse_exif_offset_minutes(off_str)
            && let Some(dual) = albumen_metadata::time::civil_with_offset_to_dual(
                civil,
                off_min,
                TimeSource::ExifWithOffset,
            )
        {
            return Some(dual);
        }
        let (y, mo, d, h, mi, s) = civil;
        if let Some(wall_ms) = albumen_metadata::time::civil_to_wall_ms(y, mo, d, h, mi, s) {
            return Some(DualTime {
                local_wall_ms: wall_ms,
                utc_sort_ms: wall_ms,
                tz_offset_min: None,
                source: TimeSource::ExifLocalOnly,
            });
        }
    }
    let mtime = fs::symlink_metadata(path).ok()?.modified().ok()?;
    let mtime_ms = i64::try_from(
        mtime
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()?;
    Some(DualTime {
        local_wall_ms: mtime_ms,
        utc_sort_ms: mtime_ms,
        tz_offset_min: None,
        source: TimeSource::FileMtime,
    })
}

fn parse_exif_civil_datetime(raw: &str) -> Option<(i16, u8, u8, u8, u8, u8)> {
    let trimmed = raw.trim();
    if trimmed.len() < 19 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let sep_date = bytes[4] == b':' || bytes[4] == b'-';
    let sep_date2 = bytes[7] == b':' || bytes[7] == b'-';
    let sep_mid = bytes[10] == b' ' || bytes[10] == b'T';
    if !(sep_date && sep_date2 && sep_mid && bytes[13] == b':' && bytes[16] == b':') {
        return None;
    }
    let y = trimmed.get(0..4)?.parse::<i16>().ok()?;
    let mo = trimmed.get(5..7)?.parse::<u8>().ok()?;
    let d = trimmed.get(8..10)?.parse::<u8>().ok()?;
    let h = trimmed.get(11..13)?.parse::<u8>().ok()?;
    let mi = trimmed.get(14..16)?.parse::<u8>().ok()?;
    let s = trimmed.get(17..19)?.parse::<u8>().ok()?;
    Some((y, mo, d, h, mi, s))
}

fn parse_exif_offset_minutes(raw: &str) -> Option<i16> {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("Z") {
        return Some(0);
    }
    let (sign, rest) = if let Some(r) = t.strip_prefix('+') {
        (1i32, r)
    } else {
        let r = t.strip_prefix('-')?;
        (-1i32, r)
    };
    let (h_s, m_s) = rest.split_once(':')?;
    let h = h_s.parse::<i32>().ok()?;
    let m = m_s.parse::<i32>().ok()?;
    if !(0..=14).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    let total = sign.checked_mul(h.checked_mul(60)?.checked_add(m)?)?;
    if !(-840..=840).contains(&total) {
        return None;
    }
    i16::try_from(total).ok()
}

/// Maps a [`TagCategory`] to the stable section slug used by `metadata-editor.slint`.
pub const fn category_key(category: TagCategory) -> &'static str {
    match category {
        TagCategory::DateTime => "datetime",
        TagCategory::Camera => "camera",
        TagCategory::Lens => "lens",
        TagCategory::Exposure => "exposure",
        TagCategory::Color => "color",
        TagCategory::Image => "image",
        TagCategory::Location => "location",
        TagCategory::Description => "description",
        TagCategory::Organization => "organization",
        TagCategory::Container => "container",
        TagCategory::Composite => "composite",
    }
}

/// Checks whether a sibling `.xmp` sidecar exists without opening or hydrating
/// cloud placeholders (ADR 0007). Rejects cloud-placeholder or symlink sidecars.
fn check_sidecar_safe(media_path: &Path) -> Result<bool, MetadataApiError> {
    let sidecar = sidecar_path_for(media_path);
    let meta = match fs::symlink_metadata(&sidecar) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(MetadataApiError::Metadata {
                code: MetadataErrorCode::Io,
                message: format!("failed to inspect sidecar metadata ({:?})", err.kind()),
            });
        }
    };
    if meta.file_type().is_symlink() {
        return Err(MetadataApiError::Metadata {
            code: MetadataErrorCode::InvalidStagingPath,
            message: "refusing to use symlinked XMP sidecar".to_owned(),
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if albumen_scan::is_cloud_placeholder_attrs(meta.file_attributes()) {
            return Err(MetadataApiError::CloudPlaceholderBlocked);
        }
    }
    Ok(true)
}

/// Extract only indexable fields, without constructing the editor's localized catalog.
/// Sidecar and embedded parsing failures are independent, and never block thumbnails.
pub(crate) fn search_metadata(path: &Path, size: u64) -> albumen_db::ItemSearchMeta {
    // The editor reads the whole file. Bound extra memory per background worker.
    let embedded = (size <= 32 * 1024 * 1024)
        .then(|| read_file_metadata(path, false).ok())
        .flatten();
    let sidecar = check_sidecar_safe(path)
        .ok()
        .filter(|ok| *ok)
        .and_then(|_| read_sidecar(path, false).ok().flatten());
    let field = |id: &str| {
        let key = xmp_key_for_tag_id(id).or_else(|| sidecar_mirror_xmp_key(id));
        key.and_then(|k| sidecar.as_ref()?.property(k))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                embedded
                    .as_ref()?
                    .get(id)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(|s| s[..s.floor_char_boundary(4096)].to_owned())
    };
    albumen_db::ItemSearchMeta {
        camera_make: field("ifd0.make"),
        camera_model: field("ifd0.model"),
        lens_model: field("exif.lens_model"),
        title: field("xmp.dc.title").or_else(|| field("iptc.headline")),
        description: field("xmp.dc.description").or_else(|| field("ifd0.image_description")),
        keywords: field("xmp.dc.subject"),
        rating: field("xmp.xmp.rating")
            .and_then(|v| v.parse().ok())
            .filter(|n| (0..=5).contains(n)),
    }
}

/// Metadata facade exposed to `crates/app`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MetadataService;

impl MetadataService {
    /// Returns the static catalog of supported metadata tags.
    pub fn catalog() -> &'static [TagDef] {
        TAG_CATALOG
    }

    /// Returns tags belonging to `category`, optionally restricted to common fields.
    pub fn catalog_by_category(category: TagCategory, common_only: bool) -> Vec<&'static TagDef> {
        tags_by_category(category, common_only)
    }

    /// Searches and filters the tag catalog against current values and dirty/modified IDs.
    pub fn search_and_filter(
        query: &str,
        filter: MetadataFilterMode,
        values: &[TagValue<'_>],
        modified_ids: &BTreeSet<String>,
    ) -> Vec<&'static TagDef> {
        let common_only = filter == MetadataFilterMode::Common;
        let matches = search_tags_with_values(query, common_only, values);
        matches
            .into_iter()
            .filter(|tag| match filter {
                MetadataFilterMode::All | MetadataFilterMode::Common => true,
                MetadataFilterMode::Populated => values
                    .iter()
                    .any(|tv| tv.tag_id == tag.id && !tv.value.trim().is_empty()),
                MetadataFilterMode::Empty => !values
                    .iter()
                    .any(|tv| tv.tag_id == tag.id && !tv.value.trim().is_empty()),
                MetadataFilterMode::Modified => modified_ids.contains(tag.id),
            })
            .collect()
    }

    /// Reads file EXIF/XMP metadata, overlays any safe local `.xmp` sidecar, and
    /// overlays `library.db` overrides (including JSON `null` tombstones that
    /// clear file/sidecar values on read-only containers).
    ///
    /// Refuses cloud placeholders before touching disk (ADR 0007).
    pub fn load_snapshot(
        path: &Path,
        format_hint: ImageFormat,
        content_hash: Option<ContentHash>,
        is_cloud_placeholder: bool,
        locale: TagLocale,
        library: Option<&LibraryDb>,
    ) -> Result<MetadataSnapshotView, MetadataApiError> {
        if is_cloud_placeholder {
            return Err(MetadataApiError::CloudPlaceholderBlocked);
        }

        let snap = read_file_metadata(path, false)?;
        let effective_format = if snap.format != ImageFormat::Unknown {
            snap.format
        } else {
            format_hint
        };
        let is_format_read_only = !supports_in_place_write(effective_format);

        let sidecar = if check_sidecar_safe(path)? {
            read_sidecar(path, false)?
        } else {
            None
        };
        let xmp_sidecar_present = sidecar.is_some();

        let overrides = match (content_hash, library) {
            (Some(hash), Some(lib)) => lib.list_overrides(hash)?,
            _ => Vec::new(),
        };

        let mut fields = Vec::with_capacity(TAG_CATALOG.len());
        let mut orientation = snap.orientation();

        for def in TAG_CATALOG {
            let mut value = snap.get(def.id).unwrap_or_default().to_owned();
            let mut source = if value.is_empty() {
                MetadataValueSource::Empty
            } else {
                MetadataValueSource::File
            };

            if let Some(doc) = sidecar.as_ref()
                && let Some(xmp_key) = xmp_key_for_tag_id(def.id)
                && let Some(sv) = doc.property(xmp_key)
                && !sv.is_empty()
            {
                value = sv.to_owned();
                source = MetadataValueSource::Sidecar;
            }

            let mut is_modified = false;
            if let Some(ov) = overrides.iter().find(|r| r.field_key == def.id) {
                value = decode_override_value(&ov.value_json);
                source = MetadataValueSource::LibraryOverride;
                is_modified = true;
            }

            if def.id == "ifd0.orientation"
                && let Ok(parsed) = value.trim().parse::<u8>()
            {
                orientation = Orientation::from_exif(parsed);
            }

            let is_unsafe_comment = def.ifd_path.eq_ignore_ascii_case("ExifIFD:UserComment")
                && !value.is_empty()
                && !is_safe_editable_user_comment(&value);
            let is_read_only = !matches!(def.editability, Editability::ReadWrite)
                || is_unsafe_comment
                || (!is_format_read_only && !def.writable_formats.supports(effective_format));

            fields.push(MetadataFieldView {
                tag_id: def.id.to_owned(),
                ifd_path: def.ifd_path.to_owned(),
                english_name: def.english_name.to_owned(),
                label: def.label(locale).to_owned(),
                zh_label: def.zh_label.to_owned(),
                en_label: def.en_label.to_owned(),
                category: def.category,
                category_key: category_key(def.category).to_owned(),
                category_label: def.category.label(locale).to_owned(),
                value,
                placeholder: def.placeholder(locale).to_owned(),
                value_kind: def.value_kind,
                is_common: def.is_common,
                is_read_only,
                is_enum: !def.enum_options.is_empty() || def.value_kind == ValueKind::Enum,
                is_modified,
                source,
            });
        }

        Ok(MetadataSnapshotView {
            format: effective_format,
            is_format_read_only,
            xmp_sidecar_present,
            has_maker_note: snap.has_maker_note,
            maker_note_len: snap.maker_note_len,
            width: snap.width,
            height: snap.height,
            orientation,
            image_data_hash: snap.image_data_hash,
            fields,
        })
    }

    /// Validates edits and routes persistence (preserving `WriteDestination` return type).
    ///
    /// When `req.content_hash` is provided and an in-place write modifies file bytes,
    /// favorites, albums, overrides, and undo history are automatically re-keyed in
    /// `library.db`. Call [`Self::apply_edits_with_rekey`] when callers need the new
    /// [`ContentHash`] returned explicitly.
    pub fn apply_edits(
        req: &ApplyEditsRequest<'_>,
        library: &mut LibraryDb,
        hooks: &dyn MetadataHooks,
    ) -> Result<WriteDestination, MetadataApiError> {
        let (dest, _new_hash) = Self::apply_edits_with_rekey(req, library, hooks)?;
        Ok(dest)
    }

    /// Same as [`Self::apply_edits`], additionally returning the new [`ContentHash`]
    /// when an in-place edit re-keyed `library.db` entries (`arch H-05`).
    pub fn apply_edits_with_rekey(
        req: &ApplyEditsRequest<'_>,
        library: &mut LibraryDb,
        hooks: &dyn MetadataHooks,
    ) -> Result<(WriteDestination, Option<ContentHash>), MetadataApiError> {
        if req.is_cloud_placeholder {
            return Err(MetadataApiError::CloudPlaceholderBlocked);
        }

        let mut exif_edits = Vec::new();
        let mut xmp_updates: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut exif_mirror_updates: BTreeMap<String, Option<String>> = BTreeMap::new();

        for edit in req.edits {
            let def = find_tag_by_id(&edit.tag_id).ok_or_else(|| MetadataApiError::Metadata {
                code: MetadataErrorCode::UnknownTag,
                message: "unknown metadata tag".to_owned(),
            })?;
            // Reject edits on read-only tags even when clearing (`value: None`).
            if !matches!(def.editability, Editability::ReadWrite) {
                return Err(MetadataApiError::Metadata {
                    code: MetadataErrorCode::ReadOnlyTag,
                    message: "cannot modify or remove read-only metadata tag".to_owned(),
                });
            }
            if let Some(val) = edit.value.as_deref() {
                validate_tag_value(def, val).map_err(|err| MetadataApiError::Validation {
                    tag_id: edit.tag_id.clone(),
                    reason: err.message().to_owned(),
                })?;
            }
            if let Some(xmp_key) = xmp_key_for_tag_id(def.id) {
                xmp_updates.insert(xmp_key.to_owned(), edit.value.clone());
            } else {
                exif_edits.push(MetadataWriteRequest {
                    ifd_path: def.ifd_path.to_owned(),
                    value: edit.value.clone(),
                });
                if let Some(sidecar_key) = sidecar_mirror_xmp_key(def.id) {
                    exif_mirror_updates.insert(sidecar_key.to_owned(), edit.value.clone());
                }
            }
        }

        // Deduplicate sidecar updates with explicit XMP/IPTC edits winning over EXIF mirrors.
        let mut merged_sidecar = exif_mirror_updates;
        for (k, v) in &xmp_updates {
            merged_sidecar.insert(k.clone(), v.clone());
        }
        let sidecar_updates: Vec<(String, Option<String>)> = merged_sidecar.into_iter().collect();
        let xmp_update_list: Vec<(String, Option<String>)> = xmp_updates.into_iter().collect();

        if supports_in_place_write(req.format) {
            let sidecar_exists = if req.write_xmp_sidecar || !sidecar_updates.is_empty() {
                check_sidecar_safe(req.target)?
            } else {
                false
            };

            let updated_xmp_packet = if !xmp_update_list.is_empty() {
                let snap = read_file_metadata(req.target, false)?;
                if snap.has_unreadable_xmp {
                    return Err(MetadataApiError::Metadata {
                        code: MetadataErrorCode::UnsupportedWriteFormat,
                        message:
                            "cannot update embedded XMP because the existing packet is compressed or unreadable"
                                .to_owned(),
                    });
                }
                let mut doc = match snap.xmp {
                    Some(existing) => existing,
                    None => match snap.xmp_packet.as_deref() {
                        Some(raw) => parse_xmp_packet(raw)?,
                        None => XmpDocument::default(),
                    },
                };
                doc.apply_updates(&xmp_update_list);
                Some(doc.serialize_packet()?)
            } else {
                None
            };

            let wrote_file = !exif_edits.is_empty() || updated_xmp_packet.is_some();
            if wrote_file {
                let write_req = MetadataEditRequest {
                    edits: exif_edits,
                    xmp_packet: updated_xmp_packet,
                    is_cloud_placeholder: false,
                };
                apply_metadata_edits(req.target, req.format, &write_req, hooks)?;
            }

            // Update sidecar when explicitly requested OR when an existing sidecar
            // would otherwise mask the newly written file values.
            if req.write_xmp_sidecar || (sidecar_exists && !sidecar_updates.is_empty()) {
                let mut sidecar_doc = if sidecar_exists {
                    read_sidecar(req.target, false)?.unwrap_or_default()
                } else {
                    XmpDocument::default()
                };
                sidecar_doc.apply_updates(&sidecar_updates);
                let sidecar_bytes = sidecar_doc.serialize_packet()?;
                let _ = write_sidecar_atomic(req.target, &sidecar_bytes, false, hooks)?;
            }

            let new_hash = if wrote_file {
                rekey_after_in_place_write(req.target, req.content_hash, library)?
            } else {
                req.content_hash
            };

            return Ok((WriteDestination::InPlaceFile, new_hash));
        }

        let hash = req
            .content_hash
            .ok_or(MetadataApiError::MissingContentHash)?;
        let sidecar_exists = if req.write_xmp_sidecar {
            check_sidecar_safe(req.target)?
        } else {
            false
        };

        // Record explicit JSON `null` tombstones for cleared fields so file or
        // sidecar values remain suppressed on subsequent `load_snapshot` calls.
        let mutations: Vec<OverrideMutation> = req
            .edits
            .iter()
            .map(|edit| {
                let json = match edit.value.as_deref() {
                    Some(val) => serde_json::to_string(val).unwrap_or_default(),
                    None => "null".to_owned(),
                };
                OverrideMutation {
                    content_hash: hash,
                    field_key: edit.tag_id.clone(),
                    value_json: Some(json),
                }
            })
            .collect();
        library.upsert_overrides_batch(&mutations, req.now_ms)?;

        let sidecar_written = if req.write_xmp_sidecar {
            let mut sidecar_doc = if sidecar_exists {
                read_sidecar(req.target, false)?.unwrap_or_default()
            } else {
                XmpDocument::default()
            };
            sidecar_doc.apply_updates(&sidecar_updates);
            let sidecar_bytes = sidecar_doc.serialize_packet()?;
            let _ = write_sidecar_atomic(req.target, &sidecar_bytes, false, hooks)?;
            true
        } else {
            false
        };

        Ok((
            WriteDestination::LibraryOverride { sidecar_written },
            Some(hash),
        ))
    }

    /// Rotates `path` losslessly by `step` using the full $D_4$ orientation table.
    ///
    /// * Writable formats (JPEG/PNG/WebP): uses single-read
    ///   [`rotate_file_orientation`] against the file's actual orientation,
    ///   clears any stale `ifd0.orientation` override in `library.db`, and
    ///   re-keys favorites/albums/overrides if the content hash changed.
    /// * Read-only formats (HEIF/AVIF/GIF/Unknown): persists the composed
    ///   orientation as a `library.db` override.
    #[allow(clippy::too_many_arguments)]
    pub fn rotate_item(
        path: &Path,
        content_hash: Option<ContentHash>,
        format: ImageFormat,
        step: RotationStep,
        is_cloud_placeholder: bool,
        now_ms: i64,
        library: &mut LibraryDb,
        hooks: &dyn MetadataHooks,
    ) -> Result<(Orientation, WriteDestination), MetadataApiError> {
        let (orientation, dest, _new_hash) = Self::rotate_item_with_rekey(
            path,
            content_hash,
            format,
            step,
            is_cloud_placeholder,
            now_ms,
            library,
            hooks,
        )?;
        Ok((orientation, dest))
    }

    /// Same as [`Self::rotate_item`], also returning the new [`ContentHash`]
    /// when an in-place rotation re-keyed `library.db` entries.
    #[allow(clippy::too_many_arguments)]
    pub fn rotate_item_with_rekey(
        path: &Path,
        content_hash: Option<ContentHash>,
        format: ImageFormat,
        step: RotationStep,
        is_cloud_placeholder: bool,
        now_ms: i64,
        library: &mut LibraryDb,
        hooks: &dyn MetadataHooks,
    ) -> Result<(Orientation, WriteDestination, Option<ContentHash>), MetadataApiError> {
        if is_cloud_placeholder {
            return Err(MetadataApiError::CloudPlaceholderBlocked);
        }

        if supports_in_place_write(format) {
            let (new_tag, _digest) = rotate_file_orientation(path, format, step, false, hooks)?;
            let next_orientation =
                Orientation::from_exif(u8::try_from(new_tag).unwrap_or(Orientation::IDENTITY.0));
            if let Some(hash) = content_hash {
                let _ = library.delete_override(hash, "ifd0.orientation", now_ms)?;
            }
            let new_hash = rekey_after_in_place_write(path, content_hash, library)?;
            return Ok((next_orientation, WriteDestination::InPlaceFile, new_hash));
        }

        let existing_override = match content_hash {
            Some(hash) => library
                .list_overrides(hash)?
                .into_iter()
                .find(|r| r.field_key == "ifd0.orientation")
                .map(|r| decode_override_value(&r.value_json)),
            None => None,
        };

        let current_orientation = if let Some(ref raw) = existing_override
            && !raw.is_empty()
        {
            raw.trim()
                .parse::<u8>()
                .map_or(Orientation::IDENTITY, Orientation::from_exif)
        } else {
            read_file_metadata(path, false)?.orientation()
        };

        let next_orientation = rotate_orientation(current_orientation, step);
        let edit = MetadataEdit {
            tag_id: "ifd0.orientation".to_owned(),
            value: Some(next_orientation.as_u8().to_string()),
            prev_value: existing_override,
        };
        let req = ApplyEditsRequest {
            target: path,
            format,
            is_cloud_placeholder: false,
            content_hash,
            edits: &[edit],
            write_xmp_sidecar: false,
            now_ms,
        };
        let (dest, new_hash) = Self::apply_edits_with_rekey(&req, library, hooks)?;
        Ok((next_orientation, dest, new_hash))
    }

    /// Reads active `library.db` metadata overrides for `content_hash`.
    pub fn list_library_overrides(
        library: &LibraryDb,
        content_hash: ContentHash,
    ) -> Result<Vec<OverrideFieldRecord>, MetadataApiError> {
        Ok(library.list_overrides(content_hash)?)
    }

    /// Validates a single field value against `TAG_CATALOG` for live inline editor feedback.
    pub fn validate_field(tag_id: &str, value: &str) -> Result<(), String> {
        let def = find_tag_by_id(tag_id).ok_or_else(|| "unknown metadata tag".to_owned())?;
        if !matches!(def.editability, Editability::ReadWrite) {
            return Err("read-only metadata tag".to_owned());
        }
        validate_tag_value(def, value).map_err(|err| err.message().to_owned())
    }

    /// Returns `MetadataErrorCode::Ok` for contract checks.
    pub const fn ok_code() -> MetadataErrorCode {
        MetadataErrorCode::Ok
    }
}

fn rekey_after_in_place_write(
    path: &Path,
    old_hash: Option<ContentHash>,
    library: &mut LibraryDb,
) -> Result<Option<ContentHash>, MetadataApiError> {
    let Some(old) = old_hash else {
        return Ok(None);
    };
    let len = fs::metadata(path)
        .map(|m| m.len())
        .map_err(|err| MetadataApiError::Metadata {
            code: MetadataErrorCode::Io,
            message: format!("failed to stat updated file ({:?})", err.kind()),
        })?;
    let new = compute_content_hash(path, len, false).map_err(|err| MetadataApiError::Metadata {
        code: MetadataErrorCode::Io,
        message: format!("failed to re-hash updated file: {err}"),
    })?;
    if new != old {
        library.rekey_content_hash(old, new)?;
    }
    Ok(Some(new))
}

fn xmp_key_for_tag_id(tag_id: &str) -> Option<&'static str> {
    match tag_id {
        "xmp.dc.title" => Some("dc:title"),
        "xmp.dc.description" => Some("dc:description"),
        "xmp.dc.creator" => Some("dc:creator"),
        "xmp.dc.rights" => Some("dc:rights"),
        "xmp.dc.subject" => Some("dc:subject"),
        "xmp.xmp.rating" => Some("xmp:Rating"),
        "xmp.xmp.label" => Some("xmp:Label"),
        "xmp.xmp.create_date" => Some("xmp:CreateDate"),
        "xmp.xmp.modify_date" => Some("xmp:ModifyDate"),
        "xmp.aux.firmware" => Some("aux:Firmware"),
        "iptc.headline" => Some("photoshop:Headline"),
        "iptc.city" => Some("photoshop:City"),
        "iptc.country" => Some("photoshop:Country"),
        _ => None,
    }
}

fn sidecar_mirror_xmp_key(tag_id: &str) -> Option<&'static str> {
    match tag_id {
        "ifd0.artist" => Some("dc:creator"),
        "ifd0.image_description" => Some("dc:description"),
        "ifd0.copyright" => Some("dc:rights"),
        "ifd0.software" => Some("xmp:CreatorTool"),
        "exif.lens_model" => Some("aux:Lens"),
        "exif.date_time_original" => Some("photoshop:DateCreated"),
        _ => None,
    }
}

fn decode_override_value(value_json: &str) -> String {
    if value_json.trim() == "null" {
        return String::new();
    }
    serde_json::from_str::<String>(value_json).unwrap_or_else(|_| value_json.to_owned())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;

    use albumen_metadata::NoopMetadataHooks;
    use tempfile::TempDir;

    use super::*;

    fn build_minimal_jpeg() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, 0xD8]); // SOI
        out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        out.extend_from_slice(b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00");
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        out.extend_from_slice(&[16u8; 64]);
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x0C, 0x00, 0x10, 0x01]);
        out.extend_from_slice(&[0x01, 0x11, 0x00]);
        out.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x00]);
        out.extend_from_slice(&[0u8; 16]);
        out.push(0x00);
        out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        out.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn build_minimal_heif() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&20u32.to_be_bytes());
        out.extend_from_slice(b"ftypheic");
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"heic");
        out
    }

    fn write_bytes(path: &Path, bytes: &[u8]) {
        let mut f = File::create(path).expect("create file");
        f.write_all(bytes).expect("write bytes");
        f.sync_all().expect("sync_all");
    }

    #[test]
    fn search_and_filter_covers_all_modes() {
        let vals = [
            TagValue {
                tag_id: "ifd0.artist",
                value: "Alice",
            },
            TagValue {
                tag_id: "ifd0.make",
                value: "Fujifilm",
            },
        ];
        let mut modified = BTreeSet::new();
        modified.insert("ifd0.artist".to_owned());

        let populated =
            MetadataService::search_and_filter("", MetadataFilterMode::Populated, &vals, &modified);
        assert_eq!(populated.len(), 2);

        let only_modified =
            MetadataService::search_and_filter("", MetadataFilterMode::Modified, &vals, &modified);
        assert_eq!(only_modified.len(), 1);
        assert_eq!(only_modified[0].id, "ifd0.artist");

        let by_val = MetadataService::search_and_filter(
            "fujifilm",
            MetadataFilterMode::All,
            &vals,
            &modified,
        );
        assert!(by_val.iter().any(|t| t.id == "ifd0.make"));

        let empty =
            MetadataService::search_and_filter("", MetadataFilterMode::Empty, &vals, &modified);
        assert!(!empty.iter().any(|t| t.id == "ifd0.artist"));
        assert_eq!(
            empty.len() + populated.len(),
            MetadataService::catalog().len()
        );
    }

    #[test]
    fn jpeg_edit_rekeys_library_updates_existing_sidecar_and_clears_stale_orientation() {
        let tmp = TempDir::new().unwrap();
        let mut lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        let jpg_path = tmp.path().join("photo.jpg");
        let raw_jpg = build_minimal_jpeg();
        write_bytes(&jpg_path, &raw_jpg);
        let old_hash = compute_content_hash(&jpg_path, raw_jpg.len() as u64, false).unwrap();

        lib.set_favorite(old_hash, true, 100).unwrap();
        let album_id = lib.create_album("Favorites", 100).unwrap();
        lib.add_album_items(album_id, &[old_hash], 100).unwrap();
        lib.upsert_override(old_hash, "ifd0.orientation", r#""8""#, None, 100)
            .unwrap();

        let suppressor = Arc::new(SelfWriteSuppressor::new());
        let hooks = PlatformMetadataHooks::new(Arc::clone(&suppressor));

        let initial = MetadataService::load_snapshot(
            &jpg_path,
            ImageFormat::Jpeg,
            Some(old_hash),
            false,
            TagLocale::En,
            Some(&lib),
        )
        .unwrap();
        let orig_digest = initial.image_data_hash;

        // First edit creates sidecar + updates file + re-keys library.db.
        let edits = [
            MetadataEdit {
                tag_id: "ifd0.artist".to_owned(),
                value: Some("Alice".to_owned()),
                prev_value: None,
            },
            MetadataEdit {
                tag_id: "xmp.dc.title".to_owned(),
                value: Some("Kyoto Dusk".to_owned()),
                prev_value: None,
            },
        ];
        let (dest, new_hash_opt) = MetadataService::apply_edits_with_rekey(
            &ApplyEditsRequest {
                target: &jpg_path,
                format: ImageFormat::Jpeg,
                is_cloud_placeholder: false,
                content_hash: Some(old_hash),
                edits: &edits,
                write_xmp_sidecar: true,
                now_ms: 1000,
            },
            &mut lib,
            &hooks,
        )
        .unwrap();
        assert_eq!(dest, WriteDestination::InPlaceFile);
        let new_hash = new_hash_opt.unwrap();
        assert_ne!(new_hash, old_hash);
        assert!(lib.is_favorite(new_hash).unwrap());
        assert_eq!(lib.list_album_items(album_id).unwrap(), vec![new_hash]);
        assert!(suppressor.is_suppressed(&jpg_path));

        // Second edit without explicit write_xmp_sidecar must still update existing sidecar!
        let update_title = [MetadataEdit {
            tag_id: "xmp.dc.title".to_owned(),
            value: Some("Kyoto Night".to_owned()),
            prev_value: None,
        }];
        let (_, h2) = MetadataService::apply_edits_with_rekey(
            &ApplyEditsRequest {
                target: &jpg_path,
                format: ImageFormat::Jpeg,
                is_cloud_placeholder: false,
                content_hash: Some(new_hash),
                edits: &update_title,
                write_xmp_sidecar: false,
                now_ms: 1005,
            },
            &mut lib,
            &hooks,
        )
        .unwrap();
        let h2 = h2.unwrap();
        let sidecar_doc = read_sidecar(&jpg_path, false).unwrap().unwrap();
        assert_eq!(sidecar_doc.property("dc:title"), Some("Kyoto Night"));

        // Rotate on writable JPEG reads file base (1 -> 6) and clears stale DB override ("8").
        let (rotated, rot_dest, h3) = MetadataService::rotate_item_with_rekey(
            &jpg_path,
            Some(h2),
            ImageFormat::Jpeg,
            RotationStep::Cw90,
            false,
            1010,
            &mut lib,
            &hooks,
        )
        .unwrap();
        assert_eq!(rotated, Orientation::from_exif(6));
        assert_eq!(rot_dest, WriteDestination::InPlaceFile);
        let h3 = h3.unwrap();
        assert!(
            lib.list_overrides(h3)
                .unwrap()
                .iter()
                .all(|r| r.field_key != "ifd0.orientation")
        );

        let after = MetadataService::load_snapshot(
            &jpg_path,
            ImageFormat::Jpeg,
            Some(h3),
            false,
            TagLocale::En,
            Some(&lib),
        )
        .unwrap();
        assert_eq!(after.image_data_hash, orig_digest);
        assert_eq!(after.orientation, Orientation::from_exif(6));
        assert_eq!(
            after
                .fields
                .iter()
                .find(|f| f.tag_id == "xmp.dc.title")
                .unwrap()
                .value,
            "Kyoto Night"
        );
    }

    #[test]
    fn rejects_clearing_readonly_tags_and_writes_tombstone_for_readonly_container() {
        let tmp = TempDir::new().unwrap();
        let mut lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        let hash = ContentHash([7u8; 32]);
        let path = tmp.path().join("shot.heic");
        let original = build_minimal_heif();
        write_bytes(&path, &original);
        let hooks = PlatformMetadataHooks::new(Arc::new(SelfWriteSuppressor::new()));

        // Clearing a read-only derived tag must fail cleanly.
        let ro_err = MetadataService::apply_edits(
            &ApplyEditsRequest {
                target: &path,
                format: ImageFormat::Heif,
                is_cloud_placeholder: false,
                content_hash: Some(hash),
                edits: &[MetadataEdit {
                    tag_id: "composite.image_size".to_owned(),
                    value: None,
                    prev_value: None,
                }],
                write_xmp_sidecar: false,
                now_ms: 150,
            },
            &mut lib,
            &hooks,
        )
        .unwrap_err();
        assert!(matches!(
            ro_err,
            MetadataApiError::Metadata {
                code: MetadataErrorCode::ReadOnlyTag,
                ..
            }
        ));

        // Write sidecar value, then clear via tombstone -> load_snapshot must stay empty.
        let dest = MetadataService::apply_edits(
            &ApplyEditsRequest {
                target: &path,
                format: ImageFormat::Heif,
                is_cloud_placeholder: false,
                content_hash: Some(hash),
                edits: &[MetadataEdit {
                    tag_id: "xmp.dc.title".to_owned(),
                    value: Some("Alpine Dawn".to_owned()),
                    prev_value: None,
                }],
                write_xmp_sidecar: true,
                now_ms: 200,
            },
            &mut lib,
            &hooks,
        )
        .unwrap();
        assert_eq!(
            dest,
            WriteDestination::LibraryOverride {
                sidecar_written: true
            }
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        MetadataService::apply_edits(
            &ApplyEditsRequest {
                target: &path,
                format: ImageFormat::Heif,
                is_cloud_placeholder: false,
                content_hash: Some(hash),
                edits: &[MetadataEdit {
                    tag_id: "xmp.dc.title".to_owned(),
                    value: None,
                    prev_value: Some("Alpine Dawn".to_owned()),
                }],
                write_xmp_sidecar: false,
                now_ms: 250,
            },
            &mut lib,
            &hooks,
        )
        .unwrap();

        let loaded = MetadataService::load_snapshot(
            &path,
            ImageFormat::Heif,
            Some(hash),
            false,
            TagLocale::En,
            Some(&lib),
        )
        .unwrap();
        let title = loaded
            .fields
            .iter()
            .find(|f| f.tag_id == "xmp.dc.title")
            .unwrap();
        assert_eq!(title.value, "");
        assert!(title.is_modified);
        assert_eq!(title.source, MetadataValueSource::LibraryOverride);
    }

    #[test]
    fn refuses_cloud_placeholders_and_compressed_unreadable_xmp() {
        let tmp = TempDir::new().unwrap();
        let mut lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        let hash = ContentHash([11u8; 32]);
        let missing_cloud = Path::new(r"Z:\never-open-cloud\private.jpg");

        assert!(matches!(
            MetadataService::load_snapshot(
                missing_cloud,
                ImageFormat::Jpeg,
                Some(hash),
                true,
                TagLocale::En,
                Some(&lib),
            ),
            Err(MetadataApiError::CloudPlaceholderBlocked)
        ));
        assert!(matches!(
            MetadataService::apply_edits(
                &ApplyEditsRequest {
                    target: missing_cloud,
                    format: ImageFormat::Jpeg,
                    is_cloud_placeholder: true,
                    content_hash: Some(hash),
                    edits: &[],
                    write_xmp_sidecar: true,
                    now_ms: 100,
                },
                &mut lib,
                &NoopMetadataHooks,
            ),
            Err(MetadataApiError::CloudPlaceholderBlocked)
        ));
        assert!(matches!(
            MetadataService::rotate_item(
                missing_cloud,
                Some(hash),
                ImageFormat::Jpeg,
                RotationStep::Cw90,
                true,
                100,
                &mut lib,
                &NoopMetadataHooks,
            ),
            Err(MetadataApiError::CloudPlaceholderBlocked)
        ));

        // Compressed PNG iTXt XMP chunk (with valid IEEE CRC-32) -> must set
        // has_unreadable_xmp and refuse overwrite.
        let crc32_ieee = |kind: &[u8; 4], data: &[u8]| -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in kind.iter().chain(data.iter()) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        };
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let mut push_chunk = |kind: [u8; 4], data: &[u8]| {
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            png.extend_from_slice(&kind);
            png.extend_from_slice(data);
            png.extend_from_slice(&crc32_ieee(&kind, data).to_be_bytes());
        };
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&1u32.to_be_bytes());
        ihdr[4..8].copy_from_slice(&1u32.to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = 2;
        push_chunk(*b"IHDR", &ihdr);
        let mut itxt = b"XML:com.adobe.xmp\0".to_vec();
        itxt.extend_from_slice(&[1, 0, 0, 0]); // compression_flag = 1
        itxt.extend_from_slice(b"\x78\x9c\x03\x00\x00\x00\x00\x01");
        push_chunk(*b"iTXt", &itxt);
        push_chunk(
            *b"IDAT",
            &[0x08, 0x1d, 0x01, 0x04, 0x00, 0xfb, 0xff, 0, 0, 0, 0],
        );
        push_chunk(*b"IEND", &[]);

        let png_path = tmp.path().join("compressed_xmp.png");
        write_bytes(&png_path, &png);
        let err = MetadataService::apply_edits(
            &ApplyEditsRequest {
                target: &png_path,
                format: ImageFormat::Png,
                is_cloud_placeholder: false,
                content_hash: None,
                edits: &[MetadataEdit {
                    tag_id: "xmp.dc.title".to_owned(),
                    value: Some("Should Fail".to_owned()),
                    prev_value: None,
                }],
                write_xmp_sidecar: false,
                now_ms: 300,
            },
            &mut lib,
            &NoopMetadataHooks,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            MetadataApiError::Metadata {
                code: MetadataErrorCode::UnsupportedWriteFormat,
                ..
            }
        ));
    }
}
