//! Favorites, `user_overrides`, and undo log persistence in
//! `data/library.db` (M2 Wave 3a, ADR 0010).
//!
//! All user curation (favorites, metadata overrides, undo log)
//! is keyed by [`ContentHash`] so file moves and renames never break membership.
//! No `rusqlite` types leak publicly and no raw user paths appear in errors.

use albumen_model::ContentHash;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::library::LibraryDb;
use crate::{DbError, map_sqlite};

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
                return Err(invalid_override("override field_key cannot be empty"));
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

    /// Re-keys favorites, override fields, and undo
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

fn invalid_override(message: &str) -> DbError {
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

        // Rekey moves favorites, override fields, and undo history.
        lib.rekey_content_hash(h_old, h_new).unwrap();
        assert!(!lib.is_favorite(h_old).unwrap());
        assert!(lib.is_favorite(h_new).unwrap());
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
