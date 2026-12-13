//! Machine registry rows — upstream `Machine` core store subset:
//! paired machines by name with reach addresses and join state.
//! The worker link protocol (Noise handshake over WS) lands with
//! the machine-link slice; rows created here stay `unpaired`.

use sqlx::Row as _;

use crate::{ChatStore, StoreError};

#[derive(Clone, Debug)]
pub struct MachineRecord {
    pub name: String,
    pub reach_json: String,
    pub join_token_hash: String,
    pub join_expires_ms: i64,
    pub paired_key: Option<String>,
    /// Every worker key ever paired with this machine (base64url),
    /// JSON list. Upstream keeps one key per machine row; Stark
    /// rotates keys on re-join, so historical keys stay admissible
    /// for reconnects (upstream `Machines.identify` semantics).
    pub paired_keys_json: String,
    /// Last hello-refusal reason JSON (upstream `incompatible`
    /// status), cleared on the next accepted hello.
    pub incompatible_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

fn row_to_record(row: sqlx::sqlite::SqliteRow) -> MachineRecord {
    MachineRecord {
        name: row.get("name"),
        reach_json: row.try_get("reach_json").unwrap_or_default(),
        join_token_hash: row.try_get("join_token_hash").unwrap_or_default(),
        join_expires_ms: row.try_get("join_expires_ms").unwrap_or(0),
        paired_key: row.try_get("paired_key").ok().flatten(),
        paired_keys_json: row
            .try_get("paired_keys_json")
            .unwrap_or_else(|_| "[]".to_string()),
        incompatible_json: row.try_get("incompatible_json").ok().flatten(),
        created_at: row.try_get("created_at").unwrap_or(0),
        updated_at: row.try_get("updated_at").unwrap_or(0),
    }
}

impl MachineRecord {
    /// All paired worker keys (base64url), oldest first; includes the
    /// legacy single `paired_key` when present.
    pub fn paired_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> =
            serde_json::from_str(&self.paired_keys_json).unwrap_or_default();
        if let Some(single) = &self.paired_key
            && !keys.contains(single)
        {
            keys.push(single.clone());
        }
        keys
    }

    pub fn is_paired_with(&self, key_b64: &str) -> bool {
        self.paired_keys().iter().any(|key| key == key_b64)
    }
}

impl ChatStore {
    async fn machines_ensure(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS machines (
                name TEXT PRIMARY KEY,
                reach_json TEXT NOT NULL,
                join_token_hash TEXT NOT NULL,
                join_expires_ms INTEGER NOT NULL,
                paired_key TEXT,
                paired_keys_json TEXT NOT NULL DEFAULT '[]',
                incompatible_json TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        // Additive columns for pre-existing slice-A databases.
        for column in [
            ("paired_keys_json", "TEXT NOT NULL DEFAULT '[]'"),
            ("incompatible_json", "TEXT"),
        ] {
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE machines ADD COLUMN {} {}",
                column.0, column.1
            )))
            .execute(&self.pool)
            .await;
        }
        Ok(())
    }

    pub async fn machine_put(&self, record: &MachineRecord) -> Result<(), StoreError> {
        self.machines_ensure().await?;
        sqlx::query(
            "INSERT INTO machines (name, reach_json, join_token_hash, join_expires_ms, paired_key, paired_keys_json, incompatible_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET reach_json = excluded.reach_json,
               join_token_hash = excluded.join_token_hash,
               join_expires_ms = excluded.join_expires_ms,
               paired_keys_json = excluded.paired_keys_json,
               incompatible_json = excluded.incompatible_json,
               updated_at = excluded.updated_at",
        )
        .bind(&record.name)
        .bind(&record.reach_json)
        .bind(&record.join_token_hash)
        .bind(record.join_expires_ms)
        .bind(&record.paired_key)
        .bind(&record.paired_keys_json)
        .bind(&record.incompatible_json)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn machine_get(&self, name: &str) -> Result<Option<MachineRecord>, StoreError> {
        self.machines_ensure().await?;
        let row = sqlx::query("SELECT * FROM machines WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_record))
    }

    pub async fn machine_list(&self) -> Result<Vec<MachineRecord>, StoreError> {
        self.machines_ensure().await?;
        let rows = sqlx::query("SELECT * FROM machines ORDER BY name ASC")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(row_to_record).collect())
    }

    /// Pairs a worker key with a machine (upstream `Machines.join`
    /// success): appends to the key list, clears incompatibility and
    /// the join token (a paired machine needs no invite anymore).
    pub async fn machine_pair_key(&self, name: &str, key_b64: &str) -> Result<bool, StoreError> {
        self.machines_ensure().await?;
        let Some(mut record) = self.machine_get(name).await? else {
            return Ok(false);
        };
        let mut keys = record.paired_keys();
        if !keys.iter().any(|key| key == key_b64) {
            keys.push(key_b64.to_string());
        }
        record.paired_keys_json = serde_json::to_string(&keys).unwrap_or_else(|_| "[]".into());
        record.paired_key = Some(key_b64.to_string());
        record.incompatible_json = None;
        record.join_token_hash = String::new();
        record.join_expires_ms = 0;
        record.updated_at = crate::now_iso_ms();
        self.machine_put(&record).await?;
        Ok(true)
    }

    /// Records (or clears) the last hello refusal for status
    /// rendering (upstream `incompatible` status).
    pub async fn machine_set_incompatible(
        &self,
        name: &str,
        reason: Option<&serde_json::Value>,
    ) -> Result<bool, StoreError> {
        self.machines_ensure().await?;
        let now = crate::now_iso_ms();
        let result =
            sqlx::query("UPDATE machines SET incompatible_json = ?, updated_at = ? WHERE name = ?")
                .bind(reason.map(|value| value.to_string()))
                .bind(now)
                .bind(name)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn machine_delete(&self, name: &str) -> Result<bool, StoreError> {
        self.machines_ensure().await?;
        let result = sqlx::query("DELETE FROM machines WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}
