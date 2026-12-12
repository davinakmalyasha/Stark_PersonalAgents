//! Artifact records — the metadata half of upstream
//! `packages/core/src/artifact.ts` (`ArtifactTable`). Snapshot files
//! live on disk under the harness artifacts directory (service-owned).

use sqlx::Row as _;

use crate::{ChatStore, StoreError};

#[derive(Clone, Debug)]
pub struct ArtifactRecord {
    pub id: String,
    pub project_id: String,
    pub session_id: Option<String>,
    pub directory: String,
    pub provider: String,
    pub title: String,
    pub entry: String,
    pub url: String,
    pub visibility: Option<String>,
    pub destination: String,
    pub manifest_json: String,
    pub receipt: Option<String>,
    pub time_created: i64,
    pub time_updated: i64,
}

fn row_to_record(row: sqlx::sqlite::SqliteRow) -> ArtifactRecord {
    ArtifactRecord {
        id: row.get("id"),
        project_id: row.try_get("project_id").unwrap_or_default(),
        session_id: row.try_get("session_id").ok().flatten(),
        directory: row.try_get("directory").unwrap_or_default(),
        provider: row.get("provider"),
        title: row.get("title"),
        entry: row.get("entry"),
        url: row.get("url"),
        visibility: row.try_get("visibility").ok().flatten(),
        destination: row.try_get("destination").unwrap_or_default(),
        manifest_json: row.try_get("manifest_json").unwrap_or_default(),
        receipt: row.try_get("receipt").ok().flatten(),
        time_created: row.try_get("time_created").unwrap_or(0),
        time_updated: row.try_get("time_updated").unwrap_or(0),
    }
}

impl ChatStore {
    async fn artifacts_ensure(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                session_id TEXT,
                directory TEXT NOT NULL,
                provider TEXT NOT NULL,
                title TEXT NOT NULL,
                entry TEXT NOT NULL,
                url TEXT NOT NULL,
                visibility TEXT,
                destination TEXT NOT NULL,
                manifest_json TEXT NOT NULL,
                receipt TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn artifact_create(&self, record: &ArtifactRecord) -> Result<(), StoreError> {
        self.artifacts_ensure().await?;
        sqlx::query(
            "INSERT INTO artifacts (id, project_id, session_id, directory, provider, title, entry, url, visibility, destination, manifest_json, receipt, time_created, time_updated)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.project_id)
        .bind(&record.session_id)
        .bind(&record.directory)
        .bind(&record.provider)
        .bind(&record.title)
        .bind(&record.entry)
        .bind(&record.url)
        .bind(&record.visibility)
        .bind(&record.destination)
        .bind(&record.manifest_json)
        .bind(&record.receipt)
        .bind(record.time_created)
        .bind(record.time_updated)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn artifact_get(&self, id: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        self.artifacts_ensure().await?;
        let row = sqlx::query("SELECT * FROM artifacts WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_record))
    }

    /// Newest update first (upstream list ordering).
    pub async fn artifact_list(
        &self,
        project_id: &str,
        session_id: Option<&str>,
        provider: Option<&str>,
    ) -> Result<Vec<ArtifactRecord>, StoreError> {
        self.artifacts_ensure().await?;
        let rows = sqlx::query(
            "SELECT * FROM artifacts WHERE project_id = ?
             AND (? IS NULL OR session_id = ?)
             AND (? IS NULL OR provider = ?)
             ORDER BY time_updated DESC, id DESC",
        )
        .bind(project_id)
        .bind(session_id)
        .bind(session_id)
        .bind(provider)
        .bind(provider)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(row_to_record).collect())
    }

    pub async fn artifact_update(&self, record: &ArtifactRecord) -> Result<(), StoreError> {
        self.artifacts_ensure().await?;
        sqlx::query(
            "UPDATE artifacts SET session_id = ?, title = ?, entry = ?, url = ?, visibility = ?,
             destination = ?, manifest_json = ?, receipt = ?, time_updated = ? WHERE id = ?",
        )
        .bind(&record.session_id)
        .bind(&record.title)
        .bind(&record.entry)
        .bind(&record.url)
        .bind(&record.visibility)
        .bind(&record.destination)
        .bind(&record.manifest_json)
        .bind(&record.receipt)
        .bind(record.time_updated)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn artifact_delete(&self, id: &str) -> Result<bool, StoreError> {
        self.artifacts_ensure().await?;
        let result = sqlx::query("DELETE FROM artifacts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}
