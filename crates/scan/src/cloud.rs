use albumen_model::{
    DualTime, FileId, FileStatus, ImageFormat, ItemRecord, MediaEntry, Orientation, TimeSource,
    VolumeId,
};

/// `FILE_ATTRIBUTE_OFFLINE` (`0x0000_1000`).
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN` (`0x0004_0000`).
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` (`0x0040_0000`).
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// Returns `true` when Win32 `dwFileAttributes` indicates a dehydrated cloud
/// placeholder or offline file that must never be opened during scanning (ADR 0007).
#[cfg(windows)]
pub const fn is_cloud_placeholder_attrs(attributes: u32) -> bool {
    albumen_platform_win::fs::is_cloud_or_offline_attr(attributes)
}

/// Returns `true` when Win32 `dwFileAttributes` indicates a dehydrated cloud
/// placeholder or offline file that must never be opened during scanning (ADR 0007).
#[cfg(not(windows))]
pub const fn is_cloud_placeholder_attrs(attributes: u32) -> bool {
    (attributes
        & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_OFFLINE))
        != 0
}

/// Constructs an [`ItemRecord`] for a dehydrated cloud placeholder without
/// opening the file, computing a content hash, or reading EXIF metadata (ADR 0007).
pub fn cloud_guard_item(
    volume_id: VolumeId,
    rel_path: String,
    file_size: u64,
    mtime_ns: i64,
    format: ImageFormat,
) -> ItemRecord {
    let mtime_ms = mtime_ns.div_euclid(1_000_000);
    ItemRecord {
        entry: MediaEntry {
            id: FileId(0),
            content_hash: None,
            volume_id,
            kind: crate::walk::media_kind(&rel_path),
            time: DualTime {
                local_wall_ms: mtime_ms,
                utc_sort_ms: mtime_ms,
                tz_offset_min: None,
                source: TimeSource::FileMtime,
            },
            width: None,
            height: None,
            orientation: Orientation::IDENTITY,
            status: FileStatus::CloudPlaceholder,
            is_cloud_placeholder: true,
        },
        rel_path,
        file_size,
        mtime_ns,
        format,
        grid_thumb: None,
        preview_thumb: None,
    }
}
