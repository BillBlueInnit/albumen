use albumen_model::{FileStatus, ImageFormat, MediaKind, ThumbTier, TimeSource};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::{DbError, map_sqlite};

/// Current schema version for precious user database `data/library.db`.
pub const LIBRARY_SCHEMA_VERSION: u32 = 2;

pub(crate) const LIBRARY_V2_DDL:&str="
    CREATE TABLE info_undo (path TEXT PRIMARY KEY, receipt TEXT NOT NULL);
    CREATE TABLE live_decisions (photo BLOB NOT NULL, movie BLOB NOT NULL, paired INTEGER NOT NULL, PRIMARY KEY(photo,movie));
";

/// Current schema version for rebuildable cache database `cache/index.db`.
///
/// Version 4 has no word index any more. Older indexes also sorted photos by file time
/// and never recorded their size in pixels, so they are rebuilt. Version 5 has larger
/// thumbnails. Version 7 knows Live Photos, which takes another look at every file. There
/// were development builds with a different version 6. Version 8 knows which thumbnails are out
/// of date and by which rules folders were read. It is made from version 7 without reading any file
/// again.
pub const INDEX_SCHEMA_VERSION: u32 = 8;

pub(crate) const LIBRARY_V1_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY,
    volume_key TEXT NOT NULL,
    rel_root TEXT NOT NULL,
    display_name TEXT,
    added_at_ms INTEGER NOT NULL,
    UNIQUE(volume_key, rel_root)
);

CREATE TABLE IF NOT EXISTS favorites (
    content_hash BLOB PRIMARY KEY,
    added_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tags (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS item_tags (
    content_hash BLOB NOT NULL,
    tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY(content_hash, tag_id)
);

CREATE TABLE IF NOT EXISTS user_overrides (
    content_hash BLOB PRIMARY KEY,
    local_wall_ms INTEGER,
    utc_sort_ms INTEGER,
    tz_offset_min INTEGER,
    orientation INTEGER,
    rating INTEGER,
    title TEXT,
    description TEXT,
    updated_at_ms INTEGER NOT NULL
);
"#;

pub(crate) const INDEX_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS volumes (
    id INTEGER PRIMARY KEY,
    volume_key TEXT NOT NULL UNIQUE,
    mount_point TEXT NOT NULL,
    fs_type TEXT,
    last_seen_ms INTEGER NOT NULL,
    is_online INTEGER NOT NULL DEFAULT 1,
    -- What the last complete scan left out. With other rules, every folder is read again.
    scan_rules TEXT
);

CREATE TABLE IF NOT EXISTS dirs (
    volume_id INTEGER NOT NULL REFERENCES volumes(id),
    rel_dir TEXT NOT NULL,
    mtime_ns INTEGER NOT NULL,
    PRIMARY KEY(volume_id, rel_dir)
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY,
    volume_id INTEGER NOT NULL REFERENCES volumes(id),
    rel_path TEXT NOT NULL,
    dir_path TEXT NOT NULL,
    file_name TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    content_hash BLOB,
    media_kind INTEGER NOT NULL,
    format INTEGER NOT NULL,
    width INTEGER,
    height INTEGER,
    orientation INTEGER NOT NULL DEFAULT 1,
    local_wall_ms INTEGER NOT NULL,
    utc_sort_ms INTEGER NOT NULL,
    tz_offset_min INTEGER,
    time_source INTEGER NOT NULL,
    status INTEGER NOT NULL,
    is_cloud_placeholder INTEGER NOT NULL DEFAULT 0,
    grid_pack_id INTEGER,
    grid_offset INTEGER,
    grid_len INTEGER,
    -- The thumbnail was made in an older way. It is shown until there is a new one.
    grid_stale INTEGER NOT NULL DEFAULT 0,
    prev_pack_id INTEGER,
    prev_offset INTEGER,
    prev_len INTEGER,
    camera_make TEXT,
    camera_model TEXT,
    lens_model TEXT,
    keywords TEXT,
    title TEXT,
    description TEXT,
    rating INTEGER,
    dhash INTEGER,
    duration_ms INTEGER,
    video_codec TEXT,
    video_created_ms INTEGER,
    -- Live Photos. What the file says about itself: the identifier that photo and movie
    -- share, or where the movie is inside of the photo.
    live_id BLOB,
    clip_offset INTEGER,
    clip_len INTEGER,
    -- What `live::pair_live_photos` made of it: the movie of a photo, and its photo.
    clip_id INTEGER,
    photo_id INTEGER,
    UNIQUE(volume_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_files_timeline ON files(utc_sort_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_files_dir ON files(volume_id, dir_path);
CREATE INDEX IF NOT EXISTS idx_files_hash ON files(content_hash) WHERE content_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_no_grid ON files(volume_id, mtime_ns DESC, id DESC)
    WHERE (grid_pack_id IS NULL OR grid_stale = 1) AND is_cloud_placeholder = 0;
-- What is in use of the packs, without reading the files.
CREATE INDEX IF NOT EXISTS idx_files_grid ON files(grid_pack_id, grid_offset, grid_len)
    WHERE grid_pack_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_status ON files(volume_id, status) WHERE status != 0;
CREATE INDEX IF NOT EXISTS idx_files_size_hash ON files(file_size, content_hash)
    WHERE content_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_dhash ON files(dhash) WHERE dhash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_rating ON files(rating) WHERE rating IS NOT NULL;

-- One row: `ThumbTier::RECIPE` of the thumbnails that are not stale.
CREATE TABLE IF NOT EXISTS thumb_recipe (version INTEGER NOT NULL);
"#;

/// Whether an index of this version can be used, perhaps after [`upgrade_index`].
pub(crate) const fn is_usable_index(version: u32) -> bool {
    matches!(version, 7 | INDEX_SCHEMA_VERSION)
}

/// From version 7. Everything else in it is the same, and reading a large library again would take
/// minutes in which the timeline is empty.
const INDEX_V8_UPGRADE: &str = "
    ALTER TABLE files ADD COLUMN grid_stale INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE volumes ADD COLUMN scan_rules TEXT;
    DROP INDEX IF EXISTS idx_files_missing_grid;
";

/// `checkpoint_fullfsync` makes a difference on macOS only, where a sync otherwise ends in the
/// cache of the drive.
pub(crate) fn apply_common_pragmas(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA checkpoint_fullfsync = ON;
         PRAGMA foreign_keys = ON;
         PRAGMA cache_size = -16384;",
    )
    .map_err(map_sqlite)
}

pub(crate) fn read_user_version(conn: &Connection) -> Result<u32, DbError> {
    conn.query_row("PRAGMA user_version;", [], |row| row.get::<_, u32>(0))
        .map_err(map_sqlite)
}

pub(crate) fn init_index(conn: &mut Connection) -> Result<(), DbError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(map_sqlite)?;
    // Another process may have been faster.
    if read_user_version(&tx)? != 0 {
        return Ok(());
    }
    tx.execute_batch(INDEX_DDL).map_err(map_sqlite)?;
    tx.execute(
        "INSERT INTO thumb_recipe(version) VALUES (?1);",
        [ThumbTier::RECIPE],
    )
    .map_err(map_sqlite)?;
    tx.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)
        .map_err(map_sqlite)?;
    tx.commit().map_err(map_sqlite)
}

pub(crate) fn upgrade_index(conn: &mut Connection) -> Result<(), DbError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(map_sqlite)?;
    // Another process may have been faster.
    if read_user_version(&tx)? == 7 {
        tx.execute_batch(INDEX_V8_UPGRADE).map_err(map_sqlite)?;
        tx.execute_batch(INDEX_DDL).map_err(map_sqlite)?;
        tx.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)
            .map_err(map_sqlite)?;
    }
    tx.commit().map_err(map_sqlite)
}

/// Marks the thumbnails that were made in another way than today. The next scan makes them again.
/// Those of videos come from the system and stay.
pub(crate) fn mark_stale_thumbnails(conn: &mut Connection, recipe: u32) -> Result<(), DbError> {
    let made_with = |conn: &Connection| {
        conn.query_row("SELECT version FROM thumb_recipe;", [], |row| {
            row.get::<_, u32>(0)
        })
        .optional()
        .map_err(map_sqlite)
    };
    if made_with(conn)? == Some(recipe) {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite)?;
    // Somebody else may have done it while this waited, and made some of them again since then.
    if made_with(&tx)? == Some(recipe) {
        return Ok(());
    }
    tx.execute(
        "UPDATE files SET grid_stale = 1
         WHERE grid_pack_id IS NOT NULL AND grid_stale = 0 AND media_kind <> ?1;",
        [media_kind_to_i64(MediaKind::Video)],
    )
    .map_err(map_sqlite)?;
    tx.execute("DELETE FROM thumb_recipe;", [])
        .map_err(map_sqlite)?;
    tx.execute("INSERT INTO thumb_recipe(version) VALUES (?1);", [recipe])
        .map_err(map_sqlite)?;
    tx.commit().map_err(map_sqlite)
}

pub(crate) const fn media_kind_to_i64(kind: MediaKind) -> i64 {
    match kind {
        MediaKind::Image => 0,
        MediaKind::Video => 1,
        MediaKind::LivePhoto => 2,
    }
}

pub(crate) const fn media_kind_from_i64(value: i64) -> MediaKind {
    match value {
        1 => MediaKind::Video,
        2 => MediaKind::LivePhoto,
        _ => MediaKind::Image,
    }
}

pub(crate) const fn image_format_to_i64(fmt: ImageFormat) -> i64 {
    match fmt {
        ImageFormat::Unknown => 0,
        ImageFormat::Jpeg => 1,
        ImageFormat::Png => 2,
        ImageFormat::WebP => 3,
        ImageFormat::Gif => 4,
        ImageFormat::Heif => 5,
        ImageFormat::Avif => 6,
    }
}

pub(crate) const fn image_format_from_i64(value: i64) -> ImageFormat {
    match value {
        1 => ImageFormat::Jpeg,
        2 => ImageFormat::Png,
        3 => ImageFormat::WebP,
        4 => ImageFormat::Gif,
        5 => ImageFormat::Heif,
        6 => ImageFormat::Avif,
        _ => ImageFormat::Unknown,
    }
}

pub(crate) const fn time_source_to_i64(source: TimeSource) -> i64 {
    match source {
        TimeSource::FileMtime => 0,
        TimeSource::FileName => 1,
        TimeSource::Container => 2,
        TimeSource::ExifLocalOnly => 3,
        TimeSource::ExifWithGpsOffset => 4,
        TimeSource::ExifWithOffset => 5,
        TimeSource::UserOverride => 6,
    }
}

pub(crate) const fn time_source_from_i64(value: i64) -> TimeSource {
    match value {
        1 => TimeSource::FileName,
        2 => TimeSource::Container,
        3 => TimeSource::ExifLocalOnly,
        4 => TimeSource::ExifWithGpsOffset,
        5 => TimeSource::ExifWithOffset,
        6 => TimeSource::UserOverride,
        _ => TimeSource::FileMtime,
    }
}

pub(crate) const fn file_status_to_i64(status: FileStatus) -> i64 {
    match status {
        FileStatus::Online => 0,
        FileStatus::Offline => 1,
        FileStatus::Missing => 2,
        FileStatus::CloudPlaceholder => 3,
        FileStatus::Poisoned => 4,
        FileStatus::Unsupported => 5,
    }
}

pub(crate) const fn file_status_from_i64(value: i64) -> FileStatus {
    match value {
        1 => FileStatus::Offline,
        2 => FileStatus::Missing,
        3 => FileStatus::CloudPlaceholder,
        4 => FileStatus::Poisoned,
        5 => FileStatus::Unsupported,
        _ => FileStatus::Online,
    }
}
