//! Instruction state storage, mirroring upstream OpenCode
//! (`vendor/opencode/packages/core/src/session/sql.ts` tables
//! `instruction_state`, `instruction_blob`, `instruction_entry`).
//!
//! Values are stored by content hash: `instruction_state` keeps, per session,
//! the epoch baseline (`initial_values`) and the current fold
//! (`current_values`) as key → sha256(canonical JSON) maps, while
//! `instruction_blob` holds the canonical values themselves. Diffing,
//! hashing, and rendering live in `stark-core::instructions`; this module is
//! only the durable fold.

use std::collections::BTreeMap;

use serde_json::Value;
use sqlx::{Row, SqlitePool};

use crate::{ChatStore, StoreError, begin_immediate};

/// Maximum byte length of one `instruction_entry` value (upstream
/// `InstructionEntry.MaxValueBytes`).
pub const INSTRUCTION_ENTRY_MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct InstructionStateRow {
    pub epoch_start: i64,
    pub through_seq: i64,
    pub initial_values: BTreeMap<String, String>,
    pub current_values: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstructionEntryRow {
    pub key: String,
    pub value: Option<Value>,
    pub removed: bool,
}

fn parse_values(text: &str) -> BTreeMap<String, String> {
    serde_json::from_str::<BTreeMap<String, String>>(text).unwrap_or_default()
}

impl ChatStore {
    /// The stored fold for one session, when instruction state exists.
    pub async fn instruction_state(
        &self,
        session_id: &str,
    ) -> Result<Option<InstructionStateRow>, StoreError> {
        let row = sqlx::query(
            "SELECT epoch_start, through_seq, initial_values, current_values \
             FROM instruction_state WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| InstructionStateRow {
            epoch_start: row.try_get("epoch_start").unwrap_or(0),
            through_seq: row.try_get("through_seq").unwrap_or(0),
            initial_values: parse_values(
                row.try_get::<String, _>("initial_values")
                    .unwrap_or_default()
                    .as_str(),
            ),
            current_values: parse_values(
                row.try_get::<String, _>("current_values")
                    .unwrap_or_default()
                    .as_str(),
            ),
        }))
    }

    /// Where the current baseline starts; updates before it are already
    /// folded into the baseline.
    pub async fn instruction_epoch_start(
        &self,
        session_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        Ok(self
            .instruction_state(session_id)
            .await?
            .map(|state| state.epoch_start))
    }

    /// Loads blob values by hash. Missing hashes are absent from the result;
    /// callers that require a blob fail loudly, like upstream's `requireBlob`.
    pub async fn instruction_blobs(
        &self,
        hashes: &[String],
    ) -> Result<BTreeMap<String, Value>, StoreError> {
        let mut out = BTreeMap::new();
        if hashes.is_empty() {
            return Ok(out);
        }
        for chunk in hashes.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql =
                format!("SELECT hash, value FROM instruction_blob WHERE hash IN ({placeholders})");
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for hash in chunk {
                query = query.bind(hash);
            }
            for row in query.fetch_all(&self.pool).await? {
                let hash: String = row.try_get("hash").unwrap_or_default();
                let text: String = row.try_get("value").unwrap_or_default();
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    out.insert(hash, value);
                }
            }
        }
        Ok(out)
    }

    /// Commits one observation: inserts new blobs and folds the delta into
    /// the state row in one transaction (upstream's event commit hook).
    /// A first observation initializes the row with `epoch_start = seq` and
    /// the baseline equal to the current values.
    pub async fn apply_instruction_commit(
        &self,
        session_id: &str,
        seq: i64,
        delta: &BTreeMap<String, String>,
        blobs: &BTreeMap<String, Value>,
        current_values: &BTreeMap<String, String>,
    ) -> Result<(), StoreError> {
        let _ = delta; // The caller folds the delta; the row stores the result.
        let mut tx = begin_immediate(&self.pool).await?;
        for (hash, value) in blobs {
            let text = serde_json::to_string(value)
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            sqlx::query("INSERT INTO instruction_blob (hash, value) VALUES (?, ?) ON CONFLICT(hash) DO NOTHING")
                .bind(hash)
                .bind(text)
                .execute(&mut *tx)
                .await?;
        }
        let current_text = serde_json::to_string(current_values)
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT epoch_start FROM instruction_state WHERE session_id = ?")
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?;
        match existing {
            None => {
                sqlx::query(
                    "INSERT INTO instruction_state (session_id, epoch_start, through_seq, initial_values, current_values) \
                     VALUES (?, ?, ?, ?, ?)",
                )
                .bind(session_id)
                .bind(seq)
                .bind(seq)
                .bind(&current_text)
                .bind(&current_text)
                .execute(&mut *tx)
                .await?;
            }
            Some(_) => {
                sqlx::query(
                    "UPDATE instruction_state SET through_seq = ?, current_values = ? WHERE session_id = ?",
                )
                .bind(seq)
                .bind(current_text)
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Advances the epoch: the current fold becomes the new baseline at
    /// `seq`. Called when a compaction completes, since earlier updates are
    /// no longer in history.
    pub async fn advance_instruction_epoch(
        &self,
        session_id: &str,
        seq: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE instruction_state SET epoch_start = ?, through_seq = ?, \
             initial_values = current_values WHERE session_id = ?",
        )
        .bind(seq)
        .bind(seq)
        .bind(session_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Clears the fold when a committed revert removed an update or the
    /// epoch start (upstream `InstructionState.rewind`).
    pub async fn rewind_instruction_state(
        &self,
        session_id: &str,
        boundary: i64,
    ) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM instruction_state WHERE session_id = ? AND through_seq >= ?")
            .bind(session_id)
            .bind(boundary)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Seeds a fork's baseline from its parent's snapshot, in batches of ten
    /// like upstream `InstructionEntry.initialize` (here: state + blobs via
    /// one transaction so hashes always resolve).
    pub async fn initialize_instruction_state(
        &self,
        session_id: &str,
        seq: i64,
        initial_values: &BTreeMap<String, String>,
        current_values: &BTreeMap<String, String>,
        blobs: &BTreeMap<String, Value>,
    ) -> Result<(), StoreError> {
        let mut tx = begin_immediate(&self.pool).await?;
        for (hash, value) in blobs {
            let text = serde_json::to_string(value)
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            sqlx::query("INSERT INTO instruction_blob (hash, value) VALUES (?, ?) ON CONFLICT(hash) DO NOTHING")
                .bind(hash)
                .bind(text)
                .execute(&mut *tx)
                .await?;
        }
        let initial_text = serde_json::to_string(initial_values)
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        let current_text = serde_json::to_string(current_values)
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        sqlx::query(
            "INSERT INTO instruction_state (session_id, epoch_start, through_seq, initial_values, current_values) \
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(session_id) DO NOTHING",
        )
        .bind(session_id)
        .bind(seq)
        .bind(seq)
        .bind(initial_text)
        .bind(current_text)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Stored `api/<key>` instruction entries for one session, ordered by
    /// key. Removed entries are included only when `include_removed`.
    pub async fn list_instruction_entries(
        &self,
        session_id: &str,
        include_removed: bool,
    ) -> Result<Vec<InstructionEntryRow>, StoreError> {
        let rows = if include_removed {
            sqlx::query(
                "SELECT key, value, removed FROM instruction_entry WHERE session_id = ? ORDER BY key ASC",
            )
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT key, value, removed FROM instruction_entry \
                 WHERE session_id = ? AND removed = 0 ORDER BY key ASC",
            )
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows
            .into_iter()
            .map(|row| {
                let text: Option<String> = row.try_get("value").ok().flatten();
                InstructionEntryRow {
                    key: row.try_get("key").unwrap_or_default(),
                    value: text.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                    removed: row.try_get::<i64, _>("removed").unwrap_or(0) != 0,
                }
            })
            .collect())
    }

    /// Stores one entry value. The byte limit is measured on the JSON text,
    /// matching upstream `Buffer.byteLength(JSON.stringify(value))`.
    pub async fn put_instruction_entry(
        &self,
        session_id: &str,
        key: &str,
        value: &Value,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let text =
            serde_json::to_string(value).map_err(|error| StoreError::Invalid(error.to_string()))?;
        if text.len() > INSTRUCTION_ENTRY_MAX_BYTES {
            return Err(StoreError::Invalid(format!(
                "instruction entry value is {} bytes; the limit is {}",
                text.len(),
                INSTRUCTION_ENTRY_MAX_BYTES
            )));
        }
        sqlx::query(
            "INSERT INTO instruction_entry (session_id, key, value, removed, time_created, time_updated) \
             VALUES (?, ?, ?, 0, ?, ?) \
             ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value, removed = 0, \
             time_updated = excluded.time_updated \
             WHERE instruction_entry.removed = 1 OR instruction_entry.value IS NOT excluded.value",
        )
        .bind(session_id)
        .bind(key)
        .bind(text)
        .bind(now_ms)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn remove_instruction_entry(
        &self,
        session_id: &str,
        key: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE instruction_entry SET value = NULL, removed = 1, time_updated = ? \
             WHERE session_id = ? AND key = ? AND removed = 0",
        )
        .bind(now_ms)
        .bind(session_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Applies a hash delta (`"removed"` deletes the key) to a values map.
pub fn apply_hash_delta(values: &mut BTreeMap<String, String>, delta: &BTreeMap<String, String>) {
    for (key, hash) in delta {
        if hash == "removed" {
            values.remove(key);
        } else {
            values.insert(key.clone(), hash.clone());
        }
    }
}

pub(crate) async fn ensure_instruction_tables(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS instruction_blob (
            hash TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS instruction_state (
            session_id TEXT PRIMARY KEY,
            epoch_start INTEGER NOT NULL,
            through_seq INTEGER NOT NULL,
            initial_values TEXT NOT NULL,
            current_values TEXT NOT NULL
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS instruction_entry (
            session_id TEXT NOT NULL,
            key TEXT NOT NULL,
            value TEXT,
            removed INTEGER NOT NULL DEFAULT 0,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            PRIMARY KEY (session_id, key)
        )
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn commit_initializes_then_folds_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let blobs = BTreeMap::from([("h1".to_string(), json!("one"))]);
        let current = BTreeMap::from([("core/date".to_string(), "h1".to_string())]);
        store
            .apply_instruction_commit("chat-1", 3, &BTreeMap::new(), &blobs, &current)
            .await
            .unwrap();
        let state = store.instruction_state("chat-1").await.unwrap().unwrap();
        assert_eq!(state.epoch_start, 3);
        assert_eq!(state.initial_values, current);
        assert_eq!(state.current_values, current);

        // Fold a change + a removal.
        let blobs2 = BTreeMap::from([("h2".to_string(), json!("two"))]);
        let delta = BTreeMap::from([
            ("core/date".to_string(), "h2".to_string()),
            ("core/gone".to_string(), "removed".to_string()),
        ]);
        let current2 = BTreeMap::from([("core/date".to_string(), "h2".to_string())]);
        store
            .apply_instruction_commit("chat-1", 7, &delta, &blobs2, &current2)
            .await
            .unwrap();
        let state = store.instruction_state("chat-1").await.unwrap().unwrap();
        assert_eq!(state.through_seq, 7);
        assert_eq!(state.epoch_start, 3);
        assert_eq!(state.initial_values, current);
        assert_eq!(state.current_values, current2);
        let loaded = store
            .instruction_blobs(&["h1".to_string(), "h2".to_string()])
            .await
            .unwrap();
        assert_eq!(loaded["h2"], json!("two"));

        // Advance epoch: baseline becomes current at the new seq.
        store.advance_instruction_epoch("chat-1", 9).await.unwrap();
        let state = store.instruction_state("chat-1").await.unwrap().unwrap();
        assert_eq!(state.epoch_start, 9);
        assert_eq!(state.initial_values, current2);
    }

    #[tokio::test]
    async fn entries_put_remove_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .put_instruction_entry("chat-1", "ctx", &json!({"a": 1}), 100)
            .await
            .unwrap();
        let rows = store
            .list_instruction_entries("chat-1", true)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, Some(json!({"a": 1})));
        assert!(!rows[0].removed);

        store
            .remove_instruction_entry("chat-1", "ctx", 200)
            .await
            .unwrap();
        let live = store
            .list_instruction_entries("chat-1", false)
            .await
            .unwrap();
        assert!(live.is_empty());
        let all = store
            .list_instruction_entries("chat-1", true)
            .await
            .unwrap();
        assert!(all[0].removed);
        assert_eq!(all[0].value, None);

        let big = json!("x".repeat(INSTRUCTION_ENTRY_MAX_BYTES));
        assert!(
            store
                .put_instruction_entry("chat-1", "big", &big, 300)
                .await
                .is_err()
        );
    }
}
