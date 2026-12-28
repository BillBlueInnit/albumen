use albumen_model::{FileStatus, ImageFormat, MediaKind, TimeSource};
use rusqlite::{Connection, TransactionBehavior};

use crate::{DbError, map_sqlite};

/// Current schema version for precious user database `data/library.db`.
pub const LIBRARY_SCHEMA_VERSION: u32 = 1;

/// Current schema version for rebuildable cache database `cache/index.db`.
pub const INDEX_SCHEMA_VERSION: u32 = 3;

pub(crate) const LIBRARY_V1_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY,
    volume_key TEXT NOT NULL,
    rel_root TEXT NOT NULL,
    display_name TEXT,
    added_at_ms INTEGER NOT NULL,
    UNIQUE(volume_key, rel_root)
);

CREATE TABLE IF NOT EXISTS albums (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS album_items (
    album_id INTEGER NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    content_hash BLOB NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    added_at_ms INTEGER NOT NULL,
    PRIMARY KEY(album_id, content_hash)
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

pub(crate) const INDEX_V3_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS volumes (
    id INTEGER PRIMARY KEY,
    volume_key TEXT NOT NULL UNIQUE,
    mount_point TEXT NOT NULL,
    fs_type TEXT,
    last_seen_ms INTEGER NOT NULL,
    is_online INTEGER NOT NULL DEFAULT 1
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
    UNIQUE(volume_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_files_timeline ON files(utc_sort_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_files_dir ON files(volume_id, dir_path);
CREATE INDEX IF NOT EXISTS idx_files_hash ON files(content_hash) WHERE content_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_missing_grid ON files(volume_id, id)
    WHERE grid_pack_id IS NULL AND is_cloud_placeholder = 0;
CREATE INDEX IF NOT EXISTS idx_files_status ON files(volume_id, status) WHERE status != 0;
CREATE INDEX IF NOT EXISTS idx_files_size_hash ON files(file_size, content_hash)
    WHERE content_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_dhash ON files(dhash) WHERE dhash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_files_rating ON files(rating) WHERE rating IS NOT NULL;

CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
    file_name,
    rel_path,
    camera_make,
    camera_model,
    lens_model,
    keywords,
    title,
    description,
    content='files',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS files_ai AFTER INSERT ON files BEGIN
    INSERT INTO files_fts(
        rowid, file_name, rel_path, camera_make, camera_model,
        lens_model, keywords, title, description
    )
    VALUES (
        new.id, new.file_name, new.rel_path, new.camera_make, new.camera_model,
        new.lens_model, new.keywords, new.title, new.description
    );
END;

CREATE TRIGGER IF NOT EXISTS files_ad AFTER DELETE ON files BEGIN
    INSERT INTO files_fts(
        files_fts, rowid, file_name, rel_path, camera_make, camera_model,
        lens_model, keywords, title, description
    )
    VALUES (
        'delete', old.id, old.file_name, old.rel_path, old.camera_make, old.camera_model,
        old.lens_model, old.keywords, old.title, old.description
    );
END;

CREATE TRIGGER IF NOT EXISTS files_au AFTER UPDATE OF
    file_name, rel_path, camera_make, camera_model,
    lens_model, keywords, title, description
ON files
WHEN old.file_name IS NOT new.file_name
  OR old.rel_path IS NOT new.rel_path
  OR old.camera_make IS NOT new.camera_make
  OR old.camera_model IS NOT new.camera_model
  OR old.lens_model IS NOT new.lens_model
  OR old.keywords IS NOT new.keywords
  OR old.title IS NOT new.title
  OR old.description IS NOT new.description
BEGIN
    INSERT INTO files_fts(
        files_fts, rowid, file_name, rel_path, camera_make, camera_model,
        lens_model, keywords, title, description
    )
    VALUES (
        'delete', old.id, old.file_name, old.rel_path, old.camera_make, old.camera_model,
        old.lens_model, old.keywords, old.title, old.description
    );
    INSERT INTO files_fts(
        rowid, file_name, rel_path, camera_make, camera_model,
        lens_model, keywords, title, description
    )
    VALUES (
        new.id, new.file_name, new.rel_path, new.camera_make, new.camera_model,
        new.lens_model, new.keywords, new.title, new.description
    );
END;
"#;

pub(crate) fn apply_common_pragmas(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA cache_size = -16384;",
    )
    .map_err(map_sqlite)
}

pub(crate) fn read_user_version(conn: &Connection) -> Result<u32, DbError> {
    conn.query_row("PRAGMA user_version;", [], |row| row.get::<_, u32>(0))
        .map_err(map_sqlite)
}

pub(crate) fn init_index_v3(conn: &mut Connection) -> Result<(), DbError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(map_sqlite)?;
    tx.execute_batch(INDEX_V3_DDL).map_err(map_sqlite)?;
    tx.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)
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
