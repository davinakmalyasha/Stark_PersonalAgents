//! Space rows — a port of upstream `packages/core/src/space.ts`
//! (`SpaceRows`): one table of `(space, key, value|null tombstone,
//! revision)` rows plus meta rows in the empty space (epoch, floors).

use sqlx::Row as _;
use uuid::Uuid;

use crate::{ChatStore, StoreError};

/// Tombstones a space keeps once `purge` runs.
pub const TOMBSTONE_LIMIT: i64 = 10_000;

const META: &str = "";

fn floor_key(space: &str) -> String {
    format!("floor:{space}")
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpaceRow {
    pub key: String,
    pub value: Option<String>,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WrittenChange {
    pub space: String,
    pub key: String,
    pub value: Option<String>,
    pub revision: i64,
}

/// Where a read starts (upstream `SpaceRows.From`).
#[derive(Clone, Debug, PartialEq)]
pub enum SpaceFrom {
    Delta { since: i64, snapshot: bool },
    Snapshot { since: i64, until: Option<i64> },
}

impl ChatStore {
    async fn spaces_ensure(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS space_rows (
                space TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT,
                revision INTEGER NOT NULL,
                PRIMARY KEY (space, key)
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// This database's epoch: created once, then kept.
    pub async fn space_epoch(&self) -> Result<String, StoreError> {
        self.spaces_ensure().await?;
        let epoch = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO space_rows (space, key, value, revision) VALUES (?, 'epoch', ?, 0) ON CONFLICT(space, key) DO NOTHING",
        )
        .bind(META)
        .bind(&epoch)
        .execute(&self.pool)
        .await?;
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM space_rows WHERE space = ? AND key = 'epoch'")
                .bind(META)
                .fetch_optional(&self.pool)
                .await?;
        Ok(value.unwrap_or(epoch))
    }

    /// Replaces the epoch so every saved cursor becomes unusable.
    pub async fn space_reset_epoch(&self) -> Result<String, StoreError> {
        self.spaces_ensure().await?;
        let epoch = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO space_rows (space, key, value, revision) VALUES (?, 'epoch', ?, 0)
             ON CONFLICT(space, key) DO UPDATE SET value = excluded.value",
        )
        .bind(META)
        .bind(&epoch)
        .execute(&self.pool)
        .await?;
        Ok(epoch)
    }

    /// The highest purged revision of the space, 0 before any.
    pub async fn space_floor(&self, space: &str) -> Result<i64, StoreError> {
        self.spaces_ensure().await?;
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM space_rows WHERE space = ? AND key = ?")
                .bind(META)
                .bind(floor_key(space))
                .fetch_optional(&self.pool)
                .await?;
        Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    /// The space's highest revision, 0 before its first write.
    pub async fn space_head(&self, space: &str) -> Result<i64, StoreError> {
        self.spaces_ensure().await?;
        let head: Option<i64> =
            sqlx::query_scalar("SELECT MAX(revision) FROM space_rows WHERE space = ?")
                .bind(space)
                .fetch_one(&self.pool)
                .await?;
        Ok(head.unwrap_or(0))
    }

    /// Applies changes in order in one transaction. Each change that
    /// changes a row takes its space's next revision. Returns the
    /// written changes and each touched space's head in order of
    /// first appearance in `changes`.
    pub async fn space_write(
        &self,
        changes: &[(String, String, Option<String>)],
    ) -> Result<(Vec<WrittenChange>, Vec<(String, i64)>), StoreError> {
        self.spaces_ensure().await?;
        let mut tx = self.pool.begin().await?;
        let mut written: Vec<WrittenChange> = Vec::new();
        let mut order: Vec<String> = Vec::new();
        for (space, key, value) in changes {
            if !order.contains(space) {
                order.push(space.clone());
            }
            let revision: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(revision), 0) + 1 FROM space_rows WHERE space = ?",
            )
            .bind(space)
            .fetch_one(&mut *tx)
            .await?;
            match value {
                Some(value) => {
                    sqlx::query(
                        "INSERT INTO space_rows (space, key, value, revision) VALUES (?, ?, ?, ?)
                         ON CONFLICT(space, key) DO UPDATE SET value = excluded.value, revision = excluded.revision",
                    )
                    .bind(space)
                    .bind(key)
                    .bind(value)
                    .bind(revision)
                    .execute(&mut *tx)
                    .await?;
                    written.push(WrittenChange {
                        space: space.clone(),
                        key: key.clone(),
                        value: Some(value.clone()),
                        revision,
                    });
                }
                None => {
                    let result = sqlx::query(
                        "UPDATE space_rows SET value = NULL, revision = ? WHERE space = ? AND key = ? AND value IS NOT NULL",
                    )
                    .bind(revision)
                    .bind(space)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
                    if result.rows_affected() > 0 {
                        written.push(WrittenChange {
                            space: space.clone(),
                            key: key.clone(),
                            value: None,
                            revision,
                        });
                    }
                }
            }
        }
        let mut heads: Vec<(String, i64)> = Vec::new();
        for space in &order {
            let last = written
                .iter()
                .rev()
                .find(|row| &row.space == space)
                .map(|row| row.revision);
            let head = match last {
                Some(revision) => revision,
                None => sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT MAX(revision) FROM space_rows WHERE space = ?",
                )
                .bind(space)
                .fetch_one(&mut *tx)
                .await?
                .unwrap_or(0),
            };
            heads.push((space.clone(), head));
        }
        tx.commit().await?;
        Ok((written, heads))
    }

    /// Purges oldest tombstones past `limit` and raises the floor.
    pub async fn space_purge(&self, space: &str, limit: i64) -> Result<(), StoreError> {
        self.spaces_ensure().await?;
        let mut tx = self.pool.begin().await?;
        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM space_rows WHERE space = ? AND value IS NULL")
                .bind(space)
                .fetch_one(&mut *tx)
                .await?;
        if stored <= limit {
            return Ok(());
        }
        let purged: Option<i64> = sqlx::query_scalar(
            "SELECT revision FROM space_rows WHERE space = ? AND value IS NULL ORDER BY revision ASC LIMIT 1 OFFSET ?",
        )
        .bind(space)
        .bind(stored - limit - 1)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(purged) = purged else {
            return Ok(());
        };
        sqlx::query("DELETE FROM space_rows WHERE space = ? AND value IS NULL AND revision <= ?")
            .bind(space)
            .bind(purged)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO space_rows (space, key, value, revision) VALUES (?, ?, ?, 0)
             ON CONFLICT(space, key) DO UPDATE SET value = excluded.value",
        )
        .bind(META)
        .bind(floor_key(space))
        .bind(purged.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Reads the head plus up to `limit` rows from `from` (upstream
    /// `SpaceRows.read`, computed in Rust over the same predicates).
    pub async fn space_read(
        &self,
        space: &str,
        from: &SpaceFrom,
        limit: usize,
    ) -> Result<(i64, bool, Vec<SpaceRow>), StoreError> {
        self.spaces_ensure().await?;
        let head = self.space_head(space).await?;
        let floor = self.space_floor(space).await?;
        let continued = match from {
            SpaceFrom::Delta { since, .. } => head >= *since && floor <= *since,
            SpaceFrom::Snapshot {
                until: Some(until), ..
            } => head >= *until,
            SpaceFrom::Snapshot { until: None, .. } => false,
        };
        let rows: Vec<SpaceRow> = match from {
            SpaceFrom::Delta { since, snapshot } => {
                if continued {
                    self.space_rows_range(space, *since, None, limit, true)
                        .await?
                } else if *snapshot {
                    // Delta branch reads past head (empty); union with
                    // every live row up to head.
                    self.space_rows_range(space, 0, Some(head), limit, false)
                        .await?
                } else {
                    self.space_rows_range(space, head, None, limit, true)
                        .await?
                }
            }
            SpaceFrom::Snapshot { since, until } => {
                let low = if continued { *since } else { 0 };
                let high = if continued { until.unwrap_or(0) } else { head };
                self.space_rows_range(space, low, Some(high), limit, false)
                    .await?
            }
        };
        Ok((head, continued, rows))
    }

    async fn space_rows_range(
        &self,
        space: &str,
        since: i64,
        until: Option<i64>,
        limit: usize,
        include_tombstones: bool,
    ) -> Result<Vec<SpaceRow>, StoreError> {
        // `live_only` is a compile-time branch between two literal
        // queries (no user data in SQL text).
        let rows = if include_tombstones {
            sqlx::query(
                "SELECT key, value, revision FROM space_rows WHERE space = ? AND revision > ? AND (? IS NULL OR revision <= ?) ORDER BY revision ASC LIMIT ?",
            )
            .bind(space)
            .bind(since)
            .bind(until)
            .bind(until)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT key, value, revision FROM space_rows WHERE space = ? AND value IS NOT NULL AND revision > ? AND (? IS NULL OR revision <= ?) ORDER BY revision ASC LIMIT ?",
            )
            .bind(space)
            .bind(since)
            .bind(until)
            .bind(until)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                Some(SpaceRow {
                    key: row.try_get::<String, _>("key").ok()?,
                    value: row.try_get::<Option<String>, _>("value").ok()?,
                    revision: row.try_get::<i64, _>("revision").ok()?,
                })
            })
            .collect())
    }
}

/// Cursor helpers (`epoch.revision[.head]`), upstream `parse` in
/// space-store.ts.
pub fn parse_cursor(epoch: &str, cursor: &str) -> Option<(i64, Option<i64>)> {
    let rest = cursor.strip_prefix(&format!("{epoch}."))?;
    let parts: Vec<&str> = rest.split('.').collect();
    if parts.len() > 2 {
        return None;
    }
    let mut nums = Vec::new();
    for part in &parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(part.parse::<i64>().ok()?);
    }
    Some((nums[0], nums.get(1).copied()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_read_delta_snapshot_and_purge() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let epoch = store.space_epoch().await.unwrap();
        assert_eq!(epoch, store.space_epoch().await.unwrap());

        let changes = vec![
            ("s1".to_string(), "a".to_string(), Some("1".to_string())),
            ("s1".to_string(), "b".to_string(), Some("2".to_string())),
            ("s1".to_string(), "a".to_string(), Some("3".to_string())),
            ("s1".to_string(), "b".to_string(), None),
            ("s1".to_string(), "missing".to_string(), None),
            ("s2".to_string(), "x".to_string(), Some("9".to_string())),
        ];
        let (written, heads) = store.space_write(&changes).await.unwrap();
        assert_eq!(written.len(), 5);
        assert_eq!(written[2].revision, 3);
        assert_eq!(heads, vec![("s1".to_string(), 4), ("s2".to_string(), 1)]);

        // Delta since 2: a=3 (rev3), b tombstone (rev4).
        let (head, continued, rows) = store
            .space_read(
                "s1",
                &SpaceFrom::Delta {
                    since: 2,
                    snapshot: false,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(head, 4);
        assert!(continued);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].value.as_deref(), Some("3"));
        assert_eq!(rows[1].value, None);

        // Snapshot: only live rows.
        let (_, _, rows) = store
            .space_read(
                "s1",
                &SpaceFrom::Snapshot {
                    since: 0,
                    until: None,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "a");

        // Purge past limit 0 tombstones → floor rises, old delta unusable.
        store.space_purge("s1", 0).await.unwrap();
        assert_eq!(store.space_floor("s1").await.unwrap(), 4);
        let (_, continued, rows) = store
            .space_read(
                "s1",
                &SpaceFrom::Delta {
                    since: 2,
                    snapshot: true,
                },
                10,
            )
            .await
            .unwrap();
        assert!(!continued);
        assert_eq!(rows.len(), 1); // snapshot fallback: live rows only

        // Reset epoch rotates.
        let epoch2 = store.space_reset_epoch().await.unwrap();
        assert_ne!(epoch, epoch2);
        assert!(parse_cursor(&epoch2, &format!("{epoch}.4")).is_none());
        assert_eq!(
            parse_cursor(&epoch2, &format!("{epoch2}.4.9")),
            Some((4, Some(9)))
        );
    }
}
