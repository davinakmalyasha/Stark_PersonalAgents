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
        created_at: row.try_get("created_at").unwrap_or(0),
        updated_at: row.try_get("updated_at").unwrap_or(0),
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
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn machine_put(&self, record: &MachineRecord) -> Result<(), StoreError> {
        self.machines_ensure().await?;
        sqlx::query(
            "INSERT INTO machines (name, reach_json, join_token_hash, join_expires_ms, paired_key, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET reach_json = excluded.reach_json,
               join_token_hash = excluded.join_token_hash,
               join_expires_ms = excluded.join_expires_ms,
               paired_key = excluded.paired_key,
               updated_at = excluded.updated_at",
        )
        .bind(&record.name)
        .bind(&record.reach_json)
        .bind(&record.join_token_hash)
        .bind(record.join_expires_ms)
        .bind(&record.paired_key)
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

    pub async fn machine_delete(&self, name: &str) -> Result<bool, StoreError> {
        self.machines_ensure().await?;
        let result = sqlx::query("DELETE FROM machines WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}
