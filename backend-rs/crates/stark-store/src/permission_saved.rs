//! Saved permission rules (upstream `PermissionSaved`): per-project
//! allow rules recorded when a permission request is answered
//! "always". Project ids are Stark workspace ids.

use sqlx::Row;

use crate::{ChatStore, StoreError};

/// Upstream permission request ids are `per_` + an ascending
/// identifier; uniqueness and the prefix are the contract.
pub fn new_permission_id() -> String {
    format!("per_{}", &uuid::Uuid::new_v4().simple().to_string()[..26])
}

/// Upstream saved-permission ids use the `psv_` prefix.
pub fn new_saved_permission_id() -> String {
    format!("psv_{}", &uuid::Uuid::new_v4().simple().to_string()[..26])
}

#[derive(Debug, Clone, PartialEq)]
pub struct SavedPermission {
    pub id: String,
    pub project_id: String,
    pub action: String,
    pub resource: String,
    pub created_ms: i64,
    pub updated_ms: i64,
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl SavedPermission {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Self {
        Self {
            id: row.get("id"),
            project_id: row.get("project_id"),
            action: row.get("action"),
            resource: row.get("resource"),
            created_ms: row.get("time_created"),
            updated_ms: row.get("time_updated"),
        }
    }
}

impl ChatStore {
    pub async fn permission_saved_list(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<SavedPermission>, StoreError> {
        let rows = match project_id {
            Some(project_id) => {
                sqlx::query("SELECT * FROM permission_saved WHERE project_id = ? ORDER BY time_created ASC, rowid ASC")
                    .bind(project_id)
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("SELECT * FROM permission_saved ORDER BY time_created ASC, rowid ASC")
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows.iter().map(SavedPermission::from_row).collect())
    }

    /// Inserts one allow rule per resource, ignoring duplicates
    /// (upstream `onConflictDoNothing` over the unique index).
    pub async fn permission_saved_add(
        &self,
        project_id: &str,
        action: &str,
        resources: &[String],
    ) -> Result<(), StoreError> {
        if resources.is_empty() {
            return Ok(());
        }
        let now = now_millis();
        for resource in resources {
            sqlx::query(
                "INSERT OR IGNORE INTO permission_saved (id, project_id, action, resource, time_created, time_updated) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(new_saved_permission_id())
            .bind(project_id)
            .bind(action)
            .bind(resource)
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn permission_saved_update(
        &self,
        id: &str,
        action: Option<&str>,
        resource: Option<&str>,
    ) -> Result<SavedPermission, StoreError> {
        let current = sqlx::query("SELECT * FROM permission_saved WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(current) = current else {
            return Err(StoreError::SavedPermissionNotFound(id.to_string()));
        };
        let current = SavedPermission::from_row(&current);
        let action = action.unwrap_or(&current.action).to_string();
        let resource = resource.unwrap_or(&current.resource).to_string();
        let clash = sqlx::query(
            "SELECT id FROM permission_saved WHERE project_id = ? AND action = ? AND resource = ? AND id != ?",
        )
        .bind(&current.project_id)
        .bind(&action)
        .bind(&resource)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        if clash.is_some() {
            return Err(StoreError::SavedPermissionConflict { action, resource });
        }
        let now = now_millis();
        let updated = match sqlx::query(
            "UPDATE permission_saved SET action = ?, resource = ?, time_updated = ? WHERE id = ? RETURNING *",
        )
        .bind(&action)
        .bind(&resource)
        .bind(now)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        {
            Ok(row) => row,
            Err(error)
                if error
                    .to_string()
                    .contains("UNIQUE constraint failed") =>
            {
                return Err(StoreError::SavedPermissionConflict { action, resource });
            }
            Err(error) => return Err(error.into()),
        };
        match updated {
            Some(row) => Ok(SavedPermission::from_row(&row)),
            None => Err(StoreError::SavedPermissionNotFound(id.to_string())),
        }
    }

    pub async fn permission_saved_remove(&self, id: &str) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM permission_saved WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saved_crud_and_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .permission_saved_add("ws-1", "bash", &["ls".to_string(), "pwd".to_string()])
            .await
            .unwrap();
        // Duplicate insert is ignored.
        store
            .permission_saved_add("ws-1", "bash", &["ls".to_string()])
            .await
            .unwrap();
        let rows = store.permission_saved_list(Some("ws-1")).await.unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].id.starts_with("psv_"), "{}", rows[0].id);
        let first = rows[0].clone();
        let updated = store
            .permission_saved_update(&first.id, None, Some("git status"))
            .await
            .unwrap();
        assert_eq!(updated.resource, "git status");
        // Updating the second row onto the first's pair conflicts.
        let second = rows[1].clone();
        let err = store
            .permission_saved_update(&second.id, None, Some("git status"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreError::SavedPermissionConflict { .. }),
            "{err}"
        );
        store.permission_saved_remove(&first.id).await.unwrap();
        let rows = store.permission_saved_list(Some("ws-1")).await.unwrap();
        assert_eq!(rows.len(), 1);
    }
}
