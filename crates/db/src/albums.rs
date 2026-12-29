//! Favorites, manual albums, `user_overrides`, and undo log persistence in
//! `data/library.db` (M2 Wave 3a, ADR 0010).
//!
//! All user curation (favorites, manual albums, metadata overrides, undo log)
//! is keyed by [`ContentHash`] so file moves and renames never break membership.
//! No `rusqlite` types leak publicly and no raw user paths appear in errors.

use albumen_model::ContentHash;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::library::LibraryDb;
use crate::{DbError, map_sqlite};

/// Maximum Unicode scalar values allowed in an album name.
pub const MAX_ALBUM_NAME_CHARS: usize = 200;

const OVERRIDE_TABLES_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS user_override_fields (
    content_hash BLOB NOT NULL,
    field_key TEXT NOT NULL,
    value_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY(content_hash, field_key)
);

CREATE TABLE IF NOT EXISTS override_history (
    id INTEGER PRIMARY KEY,
    content_hash BLOB NOT NULL,
    field_key TEXT NOT NULL,
    prev_value_json TEXT,
    new_value_json TEXT,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_override_history_hash
    ON override_history(content_hash, id DESC);
"#;

/// Summary row for a user-created manual album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumSummary {
    pub id: i64,
    pub name: String,
    pub item_count: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Key/value metadata override stored in `library.db` for an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideFieldRecord {
    pub content_hash: ContentHash,
    pub field_key: String,
    pub value_json: String,
    pub updated_at_ms: i64,
}

/// Single override mutation submitted to [`LibraryDb::upsert_overrides_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideMutation {
    pub content_hash: ContentHash,
    pub field_key: String,
    /// `Some(json)` sets/updates the field; `None` deletes it (recording prior value for undo).
    pub value_json: Option<String>,
}

/// Partial user override patch used by higher-level APIs and batch tools.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserOverridePatch {
    pub content_hash: Option<ContentHash>,
    pub local_wall_ms: Option<i64>,
    pub utc_sort_ms: Option<i64>,
    pub tz_offset_min: Option<i16>,
    pub orientation: Option<u8>,
    pub rating: Option<i8>,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// Reversible override edit entry returned by [`LibraryDb::undo_last_override`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoEntry {
    pub id: i64,
    pub content_hash: ContentHash,
    pub field_key: String,
    pub prev_value_json: Option<String>,
    pub new_value_json: Option<String>,
    pub created_at_ms: i64,
}

impl LibraryDb {
    /// Creates a new manual album and returns its row ID.
    pub fn create_album(&mut self, name: &str, now_ms: i64) -> Result<i64, DbError> {
        let trimmed = validate_album_name(name)?;
        let mut stmt = self
            .conn_mut()
            .prepare_cached(
                "INSERT INTO albums(name, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?2);",
            )
            .map_err(map_sqlite)?;
        stmt.execute(params![trimmed, now_ms]).map_err(map_sqlite)?;
        drop(stmt);
        Ok(self.conn_ref().last_insert_rowid())
    }

    /// Renames an existing album, returning `false` when `album_id` does not exist.
    pub fn rename_album(
        &mut self,
        album_id: i64,
        new_name: &str,
        now_ms: i64,
    ) -> Result<bool, DbError> {
        let trimmed = validate_album_name(new_name)?;
        let mut stmt = self
            .conn_mut()
            .prepare_cached("UPDATE albums SET name = ?1, updated_at_ms = ?2 WHERE id = ?3;")
            .map_err(map_sqlite)?;
        let changed = stmt
            .execute(params![trimmed, now_ms, album_id])
            .map_err(map_sqlite)?;
        Ok(changed > 0)
    }

    /// Deletes a manual album and cascades its `album_items` links (never touches user files).
    pub fn delete_album(&mut self, album_id: i64) -> Result<bool, DbError> {
        let mut stmt = self
            .conn_mut()
            .prepare_cached("DELETE FROM albums WHERE id = ?1;")
            .map_err(map_sqlite)?;
        let changed = stmt.execute([album_id]).map_err(map_sqlite)?;
        Ok(changed > 0)
    }

    /// Adds content-hash items to `album_id` atomically, ignoring duplicates.
    /// Returns the number of newly inserted links.
    pub fn add_album_items(
        &mut self,
        album_id: i64,
        items: &[ContentHash],
        added_at_ms: i64,
    ) -> Result<usize, DbError> {
        if items.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;

        let exists: Option<i64> = tx
            .query_row("SELECT id FROM albums WHERE id = ?1;", [album_id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(map_sqlite)?;
        if exists.is_none() {
            return Err(invalid_album_input("album does not exist"));
        }

        let next_order: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM album_items WHERE album_id = ?1;",
                [album_id],
                |r| r.get(0),
            )
            .map_err(map_sqlite)?;

        let mut inserted = 0usize;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO album_items(album_id, content_hash, sort_order, added_at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(album_id, content_hash) DO NOTHING;",
                )
                .map_err(map_sqlite)?;
            for (idx, hash) in items.iter().enumerate() {
                let order = next_order.saturating_add(i64::try_from(idx).unwrap_or(i64::MAX));
                inserted += stmt
                    .execute(params![album_id, hash.0.as_slice(), order, added_at_ms])
                    .map_err(map_sqlite)?;
            }
        }

        if inserted > 0 {
            tx.execute(
                "UPDATE albums SET updated_at_ms = ?1 WHERE id = ?2;",
                params![added_at_ms, album_id],
            )
            .map_err(map_sqlite)?;
        }
        tx.commit().map_err(map_sqlite)?;
        Ok(inserted)
    }

    /// Removes content-hash items from `album_id` atomically.
    /// Returns the number of removed membership links.
    pub fn remove_album_items(
        &mut self,
        album_id: i64,
        items: &[ContentHash],
        now_ms: i64,
    ) -> Result<usize, DbError> {
        if items.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let mut removed = 0usize;
        {
            let mut stmt = tx
                .prepare_cached(
                    "DELETE FROM album_items WHERE album_id = ?1 AND content_hash = ?2;",
                )
                .map_err(map_sqlite)?;
            for hash in items {
                removed += stmt
                    .execute(params![album_id, hash.0.as_slice()])
                    .map_err(map_sqlite)?;
            }
        }
        if removed > 0 {
            tx.execute(
                "UPDATE albums SET updated_at_ms = ?1 WHERE id = ?2;",
                params![now_ms, album_id],
            )
            .map_err(map_sqlite)?;
        }
        tx.commit().map_err(map_sqlite)?;
        Ok(removed)
    }

    /// Lists all manual albums with item counts in deterministic order
    /// (`updated_at_ms DESC, name COLLATE NOCASE ASC, id ASC`).
    pub fn list_albums(&self) -> Result<Vec<AlbumSummary>, DbError> {
        let mut stmt = self
            .conn_ref()
            .prepare_cached(
                "SELECT a.id, a.name, a.created_at_ms, a.updated_at_ms, COUNT(ai.content_hash)
                 FROM albums a
                 LEFT JOIN album_items ai ON ai.album_id = a.id
                 GROUP BY a.id
                 ORDER BY a.updated_at_ms DESC, a.name COLLATE NOCASE ASC, a.id ASC;",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map([], |row| {
                let count_i64: i64 = row.get(4)?;
                Ok(AlbumSummary {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at_ms: row.get(2)?,
                    updated_at_ms: row.get(3)?,
                    item_count: u64::try_from(count_i64).unwrap_or(0),
                })
            })
            .map_err(map_sqlite)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
    }

    /// Lists [`ContentHash`] members of `album_id` in deterministic order
    /// (`sort_order ASC, added_at_ms ASC, content_hash ASC`).
    ///
    /// Fails with an error if a stored `content_hash` blob is not exactly 32 bytes.
    pub fn list_album_items(&self, album_id: i64) -> Result<Vec<ContentHash>, DbError> {
        let mut stmt = self
            .conn_ref()
            .prepare_cached(
                "SELECT content_hash FROM album_items
                 WHERE album_id = ?1
                 ORDER BY sort_order ASC, added_at_ms ASC, content_hash ASC;",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map([album_id], |row| row.get::<_, Vec<u8>>(0))
            .map_err(map_sqlite)?;
        let mut out = Vec::new();
        for row in rows {
            let bytes = row.map_err(map_sqlite)?;
            out.push(decode_content_hash(&bytes)?);
        }
        Ok(out)
    }

    /// Upserts a metadata override field for `content_hash` inside an atomic
    /// `IMMEDIATE` transaction.
    ///
    /// The actual prior database value is queried inside the transaction and
    /// recorded in `override_history` (`_prev_value_json` is ignored so callers
    /// cannot desynchronize undo history).
    pub fn upsert_override(
        &mut self,
        content_hash: ContentHash,
        field_key: &str,
        value_json: &str,
        _prev_value_json: Option<&str>,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let mutation = OverrideMutation {
            content_hash,
            field_key: field_key.to_owned(),
            value_json: Some(value_json.to_owned()),
        };
        self.upsert_overrides_batch(&[mutation], updated_at_ms)
    }

    /// Applies one or more override upserts/deletions in a single atomic
    /// `IMMEDIATE` transaction, reading the true prior value of each row from
    /// SQLite before writing its `override_history` entry.
    pub fn upsert_overrides_batch(
        &mut self,
        mutations: &[OverrideMutation],
        now_ms: i64,
    ) -> Result<(), DbError> {
        if mutations.is_empty() {
            return Ok(());
        }
        for mutation in mutations {
            if mutation.field_key.trim().is_empty() {
                return Err(invalid_album_input("override field_key cannot be empty"));
            }
        }
        self.ensure_override_tables()?;
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        for mutation in mutations {
            let key = mutation.field_key.trim();
            let actual_prev: Option<String> = tx
                .query_row(
                    "SELECT value_json FROM user_override_fields
                     WHERE content_hash = ?1 AND field_key = ?2;",
                    params![mutation.content_hash.0.as_slice(), key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sqlite)?;

            match mutation.value_json.as_deref() {
                Some(new_val) => {
                    tx.execute(
                        "INSERT INTO user_override_fields(content_hash, field_key, value_json, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(content_hash, field_key) DO UPDATE SET
                             value_json = excluded.value_json,
                             updated_at_ms = excluded.updated_at_ms;",
                        params![mutation.content_hash.0.as_slice(), key, new_val, now_ms],
                    )
                    .map_err(map_sqlite)?;
                    tx.execute(
                        "INSERT INTO override_history(content_hash, field_key, prev_value_json, new_value_json, created_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5);",
                        params![
                            mutation.content_hash.0.as_slice(),
                            key,
                            actual_prev.as_deref(),
                            Some(new_val),
                            now_ms
                        ],
                    )
                    .map_err(map_sqlite)?;
                }
                None => {
                    if let Some(prev) = actual_prev {
                        tx.execute(
                            "DELETE FROM user_override_fields
                             WHERE content_hash = ?1 AND field_key = ?2;",
                            params![mutation.content_hash.0.as_slice(), key],
                        )
                        .map_err(map_sqlite)?;
                        tx.execute(
                            "INSERT INTO override_history(content_hash, field_key, prev_value_json, new_value_json, created_at_ms)
                             VALUES (?1, ?2, ?3, NULL, ?4);",
                            params![mutation.content_hash.0.as_slice(), key, prev, now_ms],
                        )
                        .map_err(map_sqlite)?;
                    }
                }
            }
        }
        tx.commit().map_err(map_sqlite)
    }

    /// Re-keys favorites, manual album memberships, override fields, and undo
    /// history from `old` to `new` inside a single atomic transaction (used
    /// after verified in-place metadata edits change a file's BLAKE3 hash).
    pub fn rekey_content_hash(
        &mut self,
        old: ContentHash,
        new: ContentHash,
    ) -> Result<(), DbError> {
        if old == new {
            return Ok(());
        }
        let has_override_tables = self.override_tables_exist()?;
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let old_b = old.0.as_slice();
        let new_b = new.0.as_slice();

        tx.execute(
            "INSERT OR IGNORE INTO favorites(content_hash, added_at_ms)
             SELECT ?2, added_at_ms FROM favorites WHERE content_hash = ?1;",
            params![old_b, new_b],
        )
        .map_err(map_sqlite)?;
        tx.execute("DELETE FROM favorites WHERE content_hash = ?1;", [old_b])
            .map_err(map_sqlite)?;

        tx.execute(
            "INSERT OR IGNORE INTO album_items(album_id, content_hash, sort_order, added_at_ms)
             SELECT album_id, ?2, sort_order, added_at_ms FROM album_items WHERE content_hash = ?1;",
            params![old_b, new_b],
        )
        .map_err(map_sqlite)?;
        tx.execute("DELETE FROM album_items WHERE content_hash = ?1;", [old_b])
            .map_err(map_sqlite)?;

        if has_override_tables {
            tx.execute(
                "INSERT OR IGNORE INTO user_override_fields(content_hash, field_key, value_json, updated_at_ms)
                 SELECT ?2, field_key, value_json, updated_at_ms
                 FROM user_override_fields WHERE content_hash = ?1;",
                params![old_b, new_b],
            )
            .map_err(map_sqlite)?;
            tx.execute(
                "DELETE FROM user_override_fields WHERE content_hash = ?1;",
                [old_b],
            )
            .map_err(map_sqlite)?;
            tx.execute(
                "UPDATE override_history SET content_hash = ?2 WHERE content_hash = ?1;",
                params![old_b, new_b],
            )
            .map_err(map_sqlite)?;
        }

        tx.commit().map_err(map_sqlite)
    }

    /// Lists the value of one field for every photo that overrides it.
    pub fn list_field_overrides(
        &self,
        field_key: &str,
    ) -> Result<Vec<(ContentHash, String)>, DbError> {
        if !self.override_tables_exist()? {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn_ref()
            .prepare_cached(
                "SELECT content_hash, value_json FROM user_override_fields WHERE field_key = ?1;",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map([field_key], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get(1)?))
            })
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        Ok(rows
            .into_iter()
            .filter_map(|(hash, value)| Some((ContentHash(hash.try_into().ok()?), value)))
            .collect())
    }

    /// Lists all active override fields for `content_hash` sorted by `field_key ASC`.
    pub fn list_overrides(
        &self,
        content_hash: ContentHash,
    ) -> Result<Vec<OverrideFieldRecord>, DbError> {
        if !self.override_tables_exist()? {
            return Ok(Vec::new());
        }
        let mut stmt = self
            .conn_ref()
            .prepare_cached(
                "SELECT field_key, value_json, updated_at_ms
                 FROM user_override_fields
                 WHERE content_hash = ?1
                 ORDER BY field_key ASC;",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map([content_hash.0.as_slice()], |row| {
                Ok(OverrideFieldRecord {
                    content_hash,
                    field_key: row.get(0)?,
                    value_json: row.get(1)?,
                    updated_at_ms: row.get(2)?,
                })
            })
            .map_err(map_sqlite)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
    }

    /// Deletes a single override field for `content_hash`, recording its prior
    /// value in `override_history` so the deletion can be undone.
    pub fn delete_override(
        &mut self,
        content_hash: ContentHash,
        field_key: &str,
        deleted_at_ms: i64,
    ) -> Result<bool, DbError> {
        if !self.override_tables_exist()? {
            return Ok(false);
        }
        let key = field_key.trim();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT value_json FROM user_override_fields
                 WHERE content_hash = ?1 AND field_key = ?2;",
                params![content_hash.0.as_slice(), key],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        let Some(prev) = existing else {
            return Ok(false);
        };
        tx.execute(
            "DELETE FROM user_override_fields WHERE content_hash = ?1 AND field_key = ?2;",
            params![content_hash.0.as_slice(), key],
        )
        .map_err(map_sqlite)?;
        tx.execute(
            "INSERT INTO override_history(content_hash, field_key, prev_value_json, new_value_json, created_at_ms)
             VALUES (?1, ?2, ?3, NULL, ?4);",
            params![content_hash.0.as_slice(), key, prev, deleted_at_ms],
        )
        .map_err(map_sqlite)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(true)
    }

    /// Undoes the most recent override mutation recorded for `content_hash`.
    pub fn undo_last_override(
        &mut self,
        content_hash: ContentHash,
    ) -> Result<Option<UndoEntry>, DbError> {
        if !self.override_tables_exist()? {
            return Ok(None);
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let entry: Option<UndoEntry> = tx
            .query_row(
                "SELECT id, field_key, prev_value_json, new_value_json, created_at_ms
                 FROM override_history
                 WHERE content_hash = ?1
                 ORDER BY id DESC
                 LIMIT 1;",
                [content_hash.0.as_slice()],
                |r| {
                    Ok(UndoEntry {
                        id: r.get(0)?,
                        content_hash,
                        field_key: r.get(1)?,
                        prev_value_json: r.get(2)?,
                        new_value_json: r.get(3)?,
                        created_at_ms: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(map_sqlite)?;
        let Some(entry) = entry else {
            return Ok(None);
        };
        match &entry.prev_value_json {
            Some(prev) => {
                tx.execute(
                    "INSERT INTO user_override_fields(content_hash, field_key, value_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(content_hash, field_key) DO UPDATE SET
                         value_json = excluded.value_json,
                         updated_at_ms = excluded.updated_at_ms;",
                    params![
                        content_hash.0.as_slice(),
                        entry.field_key,
                        prev,
                        entry.created_at_ms
                    ],
                )
                .map_err(map_sqlite)?;
            }
            None => {
                tx.execute(
                    "DELETE FROM user_override_fields WHERE content_hash = ?1 AND field_key = ?2;",
                    params![content_hash.0.as_slice(), entry.field_key],
                )
                .map_err(map_sqlite)?;
            }
        }
        tx.execute("DELETE FROM override_history WHERE id = ?1;", [entry.id])
            .map_err(map_sqlite)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(Some(entry))
    }

    fn ensure_override_tables(&self) -> Result<(), DbError> {
        self.conn_ref()
            .execute_batch(OVERRIDE_TABLES_DDL)
            .map_err(map_sqlite)
    }

    fn override_tables_exist(&self) -> Result<bool, DbError> {
        let count: i64 = self
            .conn_ref()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('user_override_fields', 'override_history');",
                [],
                |r| r.get(0),
            )
            .map_err(map_sqlite)?;
        Ok(count == 2)
    }
}

fn validate_album_name(name: &str) -> Result<&str, DbError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(invalid_album_input("album name cannot be empty"));
    }
    if trimmed.chars().count() > MAX_ALBUM_NAME_CHARS {
        return Err(invalid_album_input(
            "album name exceeds maximum length of 200 characters",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid_album_input(
            "album name cannot contain control characters",
        ));
    }
    Ok(trimmed)
}

fn decode_content_hash(bytes: &[u8]) -> Result<ContentHash, DbError> {
    let arr = <[u8; 32]>::try_from(bytes)
        .map_err(|_| invalid_album_input("corrupt content_hash length in database"))?;
    Ok(ContentHash(arr))
}

fn invalid_album_input(message: &str) -> DbError {
    DbError::Sqlite {
        message: message.to_owned(),
        code: None,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn open_test_lib() -> (TempDir, LibraryDb) {
        let tmp = TempDir::new().unwrap();
        let lib = LibraryDb::open(
            &tmp.path().join("data/library.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        (tmp, lib)
    }

    #[test]
    fn albums_validate_name_and_corrupt_content_hash_and_duplicate_safety() {
        let (_tmp, mut lib) = open_test_lib();
        let h1 = ContentHash([1u8; 32]);
        let h2 = ContentHash([2u8; 32]);

        assert!(lib.create_album(&"a".repeat(201), 100).is_err());
        assert!(lib.create_album("bad\nname", 100).is_err());
        assert!(lib.create_album("bad\0name", 100).is_err());

        lib.set_favorite(h1, true, 100).unwrap();
        assert!(lib.is_favorite(h1).unwrap());

        let album_id = lib.create_album("Kyoto Trip", 1000).unwrap();
        assert_eq!(
            lib.add_album_items(album_id, &[h1, h2, h1], 1010).unwrap(),
            2
        );
        assert_eq!(lib.add_album_items(album_id, &[h2], 1020).unwrap(), 0);
        assert_eq!(lib.list_album_items(album_id).unwrap(), vec![h1, h2]);

        let list = lib.list_albums().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Kyoto Trip");
        assert_eq!(list[0].item_count, 2);

        assert!(lib.rename_album(album_id, "Kyoto 2026", 1030).unwrap());
        assert!(!lib.rename_album(9999, "Ghost", 1030).unwrap());
        assert!(lib.rename_album(album_id, "   ", 1030).is_err());
        assert!(lib.rename_album(album_id, &"x".repeat(201), 1030).is_err());

        assert_eq!(lib.remove_album_items(album_id, &[h1], 1040).unwrap(), 1);
        assert_eq!(lib.list_album_items(album_id).unwrap(), vec![h2]);
        assert!(lib.is_favorite(h1).unwrap());

        // Inject corrupt hash blob -> must error instead of silently skipping.
        lib.conn_mut()
            .execute(
                "INSERT INTO album_items(album_id, content_hash, sort_order, added_at_ms)
                 VALUES (?1, X'010203', 99, 1050);",
                [album_id],
            )
            .unwrap();
        assert!(lib.list_album_items(album_id).is_err());

        assert!(lib.delete_album(album_id).unwrap());
        assert!(lib.list_albums().unwrap().is_empty());
        assert!(!lib.delete_album(album_id).unwrap());
    }

    #[test]
    fn user_overrides_ignore_bogus_prev_value_and_rekey_preserves_everything() {
        let (_tmp, mut lib) = open_test_lib();
        let h_old = ContentHash([9u8; 32]);
        let h_new = ContentHash([10u8; 32]);

        assert!(lib.list_overrides(h_old).unwrap().is_empty());
        assert!(lib.undo_last_override(h_old).unwrap().is_none());

        // Caller passes bogus prev value `"Bogus"`; DB must record actual prior NULL.
        lib.upsert_override(h_old, "ifd0.artist", r#""Alice""#, Some(r#""Bogus""#), 100)
            .unwrap();
        // Caller passes None; DB must record actual prior `"Alice"`.
        lib.upsert_override(h_old, "ifd0.artist", r#""Bob""#, None, 200)
            .unwrap();
        assert_eq!(lib.list_overrides(h_old).unwrap()[0].value_json, r#""Bob""#);

        lib.set_favorite(h_old, true, 150).unwrap();
        let album_id = lib.create_album("Portraits", 160).unwrap();
        lib.add_album_items(album_id, &[h_old], 165).unwrap();

        // Rekey moves favorites, album membership, override fields, and undo history.
        lib.rekey_content_hash(h_old, h_new).unwrap();
        assert!(!lib.is_favorite(h_old).unwrap());
        assert!(lib.is_favorite(h_new).unwrap());
        assert_eq!(lib.list_album_items(album_id).unwrap(), vec![h_new]);
        assert!(lib.list_overrides(h_old).unwrap().is_empty());
        assert_eq!(lib.list_overrides(h_new).unwrap()[0].value_json, r#""Bob""#);

        let u1 = lib.undo_last_override(h_new).unwrap().unwrap();
        assert_eq!(u1.prev_value_json.as_deref(), Some(r#""Alice""#));
        assert_eq!(
            lib.list_overrides(h_new).unwrap()[0].value_json,
            r#""Alice""#
        );

        let u2 = lib.undo_last_override(h_new).unwrap().unwrap();
        assert_eq!(u2.prev_value_json, None);
        assert!(lib.list_overrides(h_new).unwrap().is_empty());
        assert!(lib.undo_last_override(h_new).unwrap().is_none());
    }

    #[test]
    fn batch_overrides_commit_atomically_and_missing_history_table_is_detected() {
        let (_tmp, mut lib) = open_test_lib();
        let h1 = ContentHash([1u8; 32]);
        let h2 = ContentHash([2u8; 32]);

        let err = lib
            .upsert_overrides_batch(
                &[
                    OverrideMutation {
                        content_hash: h1,
                        field_key: "ifd0.artist".to_owned(),
                        value_json: Some(r#""A""#.to_owned()),
                    },
                    OverrideMutation {
                        content_hash: h2,
                        field_key: "   ".to_owned(),
                        value_json: Some(r#""B""#.to_owned()),
                    },
                ],
                100,
            )
            .unwrap_err();
        assert!(err.to_string().contains("field_key"));
        assert!(lib.list_overrides(h1).unwrap().is_empty());

        lib.upsert_overrides_batch(
            &[
                OverrideMutation {
                    content_hash: h1,
                    field_key: "ifd0.artist".to_owned(),
                    value_json: Some(r#""A""#.to_owned()),
                },
                OverrideMutation {
                    content_hash: h2,
                    field_key: "ifd0.artist".to_owned(),
                    value_json: Some(r#""B""#.to_owned()),
                },
            ],
            200,
        )
        .unwrap();
        assert_eq!(lib.list_overrides(h1).unwrap().len(), 1);
        assert_eq!(lib.list_overrides(h2).unwrap().len(), 1);

        // Drop override_history only -> override_tables_exist() must return false.
        lib.conn_mut()
            .execute_batch("DROP TABLE override_history;")
            .unwrap();
        assert!(!lib.override_tables_exist().unwrap());
    }
}
