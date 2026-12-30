use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use albumen_model::ContentHash;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

use crate::backup::{MAX_BACKUPS, backup_library};
use crate::schema::{
    LIBRARY_SCHEMA_VERSION, LIBRARY_V1_DDL, apply_common_pragmas, read_user_version,
};
use crate::{DbError, map_sqlite};

/// Precious user database (`data/library.db`) protected by pre-migration
/// backups and schema downgrade refusal (ADR 0010, ADR 0018).
#[derive(Debug)]
pub struct LibraryDb {
    conn: Connection,
    path: PathBuf,
    schema_version: u32,
}

impl LibraryDb {
    /// Opens or creates `data/library.db`, enforcing downgrade protection and
    /// creating a pre-migration snapshot in `backups_dir` before any upgrade.
    pub fn open(db_path: &Path, backups_dir: &Path) -> Result<Self, DbError> {
        Self::open_to_version(
            db_path,
            backups_dir,
            LIBRARY_SCHEMA_VERSION,
            &[(2, crate::schema::LIBRARY_V2_DDL)],
        )
    }

    pub(crate) fn open_to_version(
        db_path: &Path,
        backups_dir: &Path,
        target_version: u32,
        extra_migrations: &[(u32, &str)],
    ) -> Result<Self, DbError> {
        if db_path.exists() {
            let existing_version = probe_library_schema_version(db_path)?;
            if existing_version > target_version {
                return Err(DbError::SchemaTooNew {
                    db_version: existing_version,
                    binary_version: target_version,
                });
            }
        }

        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(map_sqlite)?;

        // Check `PRAGMA user_version` BEFORE calling `apply_common_pragmas` (which
        // switches `journal_mode = WAL`) so a TOCTOU upgrade can never mutate a newer DB.
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(map_sqlite)?;
        let current_version = read_user_version(&conn)?;
        if current_version > target_version {
            return Err(DbError::SchemaTooNew {
                db_version: current_version,
                binary_version: target_version,
            });
        }

        apply_common_pragmas(&conn)?;

        if current_version < target_version {
            if current_version > 0 {
                backup_library(&conn, backups_dir, current_version, MAX_BACKUPS)?;
            }
            apply_library_migrations(&mut conn, current_version, target_version, extra_migrations)?;
        }

        Ok(Self {
            conn,
            path: db_path.to_path_buf(),
            schema_version: target_version,
        })
    }

    pub fn live_decisions(&self) -> Result<albumen_model::LiveDecisions, DbError> {
        let mut stmt = self
            .conn
            .prepare("SELECT photo,movie,paired FROM live_decisions")
            .map_err(map_sqlite)?;
        stmt.query_map([], |r| {
            Ok(((ContentHash(r.get(0)?), ContentHash(r.get(1)?)), r.get(2)?))
        })
        .map_err(map_sqlite)?
        .collect::<Result<_, _>>()
        .map_err(map_sqlite)
    }

    pub fn decide_live(
        &self,
        photo: ContentHash,
        movie: ContentHash,
        pair: bool,
    ) -> Result<(), DbError> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO live_decisions(photo,movie,paired) VALUES(?1,?2,?3)",
                rusqlite::params![photo.0, movie.0, pair],
            )
            .map_err(map_sqlite)?;
        Ok(())
    }

    /// One receipt per completed write. Only the first actual change starts
    /// a batch, so a cancelled operation cannot erase the previous history.
    pub fn record_info_change(
        &mut self,
        path: &str,
        receipt: &str,
        first: bool,
    ) -> Result<(), DbError> {
        let tx = self.conn.transaction().map_err(map_sqlite)?;
        if first {
            tx.execute("DELETE FROM info_undo", [])
                .map_err(map_sqlite)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO info_undo(path,receipt) VALUES(?1,?2)",
            [path, receipt],
        )
        .map_err(map_sqlite)?;
        tx.commit().map_err(map_sqlite)
    }

    pub fn info_receipts(&self) -> Result<Vec<String>, DbError> {
        let mut stmt = self
            .conn
            .prepare("SELECT receipt FROM info_undo ORDER BY rowid DESC")
            .map_err(map_sqlite)?;
        stmt.query_map([], |r| r.get(0))
            .map_err(map_sqlite)?
            .collect::<Result<_, _>>()
            .map_err(map_sqlite)
    }

    pub fn forget_info_change(&self, path: &str) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM info_undo WHERE path=?1", [path])
            .map_err(map_sqlite)?;
        Ok(())
    }

    /// Returns the filesystem path of this database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the active schema version (`PRAGMA user_version`).
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub(crate) fn conn_ref(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Marks or unmarks a photo as a favorite by its stable [`ContentHash`].
    pub fn set_favorite(
        &mut self,
        content_hash: ContentHash,
        is_favorite: bool,
        added_at_ms: i64,
    ) -> Result<(), DbError> {
        if is_favorite {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "INSERT INTO favorites(content_hash, added_at_ms)
                     VALUES (?1, ?2)
                     ON CONFLICT(content_hash) DO NOTHING;",
                )
                .map_err(map_sqlite)?;
            stmt.execute(rusqlite::params![content_hash.0.as_slice(), added_at_ms])
                .map_err(map_sqlite)?;
        } else {
            let mut stmt = self
                .conn
                .prepare_cached("DELETE FROM favorites WHERE content_hash = ?1;")
                .map_err(map_sqlite)?;
            stmt.execute([content_hash.0.as_slice()])
                .map_err(map_sqlite)?;
        }
        Ok(())
    }

    /// Returns whether the given [`ContentHash`] is marked as a favorite.
    pub fn is_favorite(&self, content_hash: ContentHash) -> Result<bool, DbError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT 1 FROM favorites WHERE content_hash = ?1;")
            .map_err(map_sqlite)?;
        let found: Option<i64> = stmt
            .query_row([content_hash.0.as_slice()], |row| row.get(0))
            .optional()
            .map_err(map_sqlite)?;
        Ok(found.is_some())
    }

    /// Lists all favorited [`ContentHash`] values ordered by insertion time descending
    /// with deterministic `content_hash ASC` tie-breaking.
    pub fn list_favorites(&self) -> Result<Vec<ContentHash>, DbError> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT content_hash FROM favorites ORDER BY added_at_ms DESC, content_hash ASC;",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map([], |row| {
                let bytes: Vec<u8> = row.get(0)?;
                Ok(bytes)
            })
            .map_err(map_sqlite)?;
        let mut out = Vec::new();
        for row in rows {
            let bytes = row.map_err(map_sqlite)?;
            if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) {
                out.push(ContentHash(arr));
            }
        }
        Ok(out)
    }
}

/// Reads `PRAGMA user_version` without mutating the database or creating WAL sidecars.
pub fn probe_library_schema_version(db_path: &Path) -> Result<u32, DbError> {
    let wal_exists = sidecar_path(db_path, "-wal").exists();
    if !wal_exists {
        if let Some(uri) = file_uri_immutable(db_path) {
            let conn = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )
            .map_err(map_sqlite)?;
            return read_user_version(&conn);
        }
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sqlite)?;
        return read_user_version(&conn);
    }

    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(map_sqlite)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(map_sqlite)?;
    read_user_version(&conn)
}

fn apply_library_migrations(
    conn: &mut Connection,
    current_version: u32,
    target_version: u32,
    extra_migrations: &[(u32, &str)],
) -> Result<(), DbError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(map_sqlite)?;
    let mut version = current_version;
    if version == 0 && target_version >= 1 {
        tx.execute_batch(LIBRARY_V1_DDL).map_err(map_sqlite)?;
        version = 1;
    }
    for &(step_version, sql) in extra_migrations {
        if step_version > version && step_version <= target_version {
            tx.execute_batch(sql).map_err(map_sqlite)?;
            version = step_version;
        }
    }
    if version != target_version {
        return Err(DbError::MissingMigration {
            from: version,
            to: target_version,
        });
    }
    tx.pragma_update(None, "user_version", target_version)
        .map_err(map_sqlite)?;
    tx.commit().map_err(map_sqlite)
}

pub(crate) fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut raw = OsString::from(db_path.as_os_str());
    raw.push(suffix);
    PathBuf::from(raw)
}

/// Builds a SQLite `file:` immutable URI from `path`, resolving relative paths,
/// handling UNC and `\\?\` prefixes properly, and percent-encoding URI delimiters.
/// Returns `None` if `path` is not valid UTF-8 so callers fall back to non-URI open.
pub(crate) fn file_uri_immutable(path: &Path) -> Option<String> {
    let abs_path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs_path.to_str()?.replace('\\', "/");

    let (prefix, rest) = if let Some(unc) = strip_prefix_ci(&raw, "//?/UNC/") {
        ("file:////", unc)
    } else if let Some(local) = raw.strip_prefix("//?/") {
        ("file:///", local)
    } else if let Some(unc) = raw.strip_prefix("//") {
        ("file:////", unc)
    } else if let Some(unix_abs) = raw.strip_prefix('/') {
        ("file:///", unix_abs)
    } else {
        ("file:///", raw.as_str())
    };

    let mut encoded = String::with_capacity(prefix.len() + rest.len() + 32);
    encoded.push_str(prefix);
    for c in rest.chars() {
        match c {
            ' ' => encoded.push_str("%20"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            '%' => encoded.push_str("%25"),
            '&' => encoded.push_str("%26"),
            ';' => encoded.push_str("%3B"),
            '+' => encoded.push_str("%2B"),
            _ => encoded.push(c),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Some(encoded)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}
