//! Durable session inbox.
//!
//! This is Stark's equivalent of OpenCode's `session/inbox`: a prompt or
//! notice is a row before it reaches a run, the row's id becomes the user
//! message id when delivered, and delivery is the acknowledgement. A crash
//! leaves the row queued, so the inbox loop or the next run can take it again.

use serde_json::{Value, json};
use sqlx::Row;

use crate::{ChatStore, StoreError, begin_immediate, now_iso, validate_chat_id};

#[derive(Debug, Clone, PartialEq)]
pub struct InboxRecord {
    pub id: String,
    pub chat_id: String,
    pub kind: String,
    pub delivery: String,
    pub status: String,
    pub body: String,
    pub metadata: Value,
    pub command_id: Option<String>,
    pub run_id: Option<String>,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

impl InboxRecord {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Self {
        let metadata: String = row.try_get("metadata_json").unwrap_or_default();
        Self {
            id: row.get("id"),
            chat_id: row.get("chat_id"),
            kind: row.get("kind"),
            delivery: row.get("delivery"),
            status: row.get("status"),
            body: row.get("body"),
            metadata: serde_json::from_str(&metadata).unwrap_or_else(|_| json!({})),
            command_id: row.try_get("command_id").ok().flatten(),
            run_id: row.try_get("run_id").ok().flatten(),
            created_at: row.get("created_at"),
            delivered_at: row.try_get("delivered_at").ok().flatten(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "chat_id": self.chat_id,
            "kind": self.kind,
            "delivery": self.delivery,
            "status": self.status,
            "body": self.body,
            "metadata": self.metadata,
            "command_id": self.command_id,
            "run_id": self.run_id,
            "created_at": self.created_at,
            "delivered_at": self.delivered_at,
        })
    }
}

impl ChatStore {
    /// Insert a prompt or notice before acknowledging it. Returns `true` when
    /// this call created the row; a retry with the same id is a no-op.
    #[allow(clippy::too_many_arguments)]
    pub async fn admit_input(
        &self,
        chat_id: &str,
        id: &str,
        kind: &str,
        delivery: &str,
        body: &str,
        metadata: &Value,
        command_id: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.admit_input_with_status(
            chat_id, id, kind, delivery, body, metadata, command_id, "queued",
        )
        .await
    }

    /// Like `admit_input` with an explicit initial status (`queued`
    /// or `parked` for canonical prompt `resume: false`).
    #[allow(clippy::too_many_arguments)]
    pub async fn admit_input_with_status(
        &self,
        chat_id: &str,
        id: &str,
        kind: &str,
        delivery: &str,
        body: &str,
        metadata: &Value,
        command_id: Option<&str>,
        status: &str,
    ) -> Result<bool, StoreError> {
        self.admit_input_at(
            chat_id,
            id,
            kind,
            delivery,
            body,
            metadata,
            command_id,
            status,
            &now_iso(),
        )
        .await
    }

    /// `admit_input_with_status` with an explicit `created_at`
    /// (RFC3339 millis, the `now_iso` format). The boot restart
    /// sweep admits its synthetic notice retimed just before the
    /// interrupted turn's rows so the resumed run claims the notice
    /// first (upstream publishes the synthetic before resuming).
    #[allow(clippy::too_many_arguments)]
    pub async fn admit_input_at(
        &self,
        chat_id: &str,
        id: &str,
        kind: &str,
        delivery: &str,
        body: &str,
        metadata: &Value,
        command_id: Option<&str>,
        status: &str,
        created_at: &str,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        if id.trim().is_empty() {
            return Err(StoreError::Invalid("inbox id is empty".to_string()));
        }
        let result = sqlx::query(
            r#"
            INSERT OR IGNORE INTO chat_inbox
                (id, chat_id, kind, delivery, status, body, metadata_json, command_id, created_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(id)
        .bind(chat_id)
        .bind(kind)
        .bind(delivery)
        .bind(status)
        .bind(body)
        .bind(metadata.to_string())
        .bind(command_id)
        .bind(created_at)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// One inbox row by id, any status (canonical prompt idempotency
    /// and conflict checks).
    pub async fn input_by_id(&self, id: &str) -> Result<Option<InboxRecord>, StoreError> {
        let row = sqlx::query("SELECT * FROM chat_inbox WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(InboxRecord::from_row))
    }

    /// Whether the chat has a normally-queued (non-parked) row.
    pub async fn has_queued_input(&self, chat_id: &str) -> Result<bool, StoreError> {
        let row = sqlx::query(
            "SELECT EXISTS(SELECT 1 FROM chat_inbox WHERE chat_id = ? AND status = 'queued') AS present",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some_and(|row| row.try_get::<i64, _>("present").unwrap_or(0) != 0))
    }

    /// Move one row to `delivering`. The inbox loop uses this before spawning a
    /// run so a second loop cannot take the same row; a crash resets it.
    pub async fn claim_input(&self, id: &str, run_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET status = 'delivering', run_id = ?, claimed_at = ? WHERE id = ? AND status IN ('queued', 'parked')",
        )
        .bind(run_id)
        .bind(now_iso())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn input(&self, id: &str) -> Result<Option<InboxRecord>, StoreError> {
        let row = sqlx::query("SELECT * FROM chat_inbox WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(InboxRecord::from_row))
    }

    pub async fn input_by_command(
        &self,
        chat_id: &str,
        command_id: &str,
    ) -> Result<Option<InboxRecord>, StoreError> {
        let row = sqlx::query("SELECT * FROM chat_inbox WHERE chat_id = ? AND command_id = ?")
            .bind(chat_id)
            .bind(command_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(InboxRecord::from_row))
    }

    pub async fn list_inputs(&self, chat_id: &str) -> Result<Vec<InboxRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT * FROM chat_inbox WHERE chat_id = ? AND status IN ('queued', 'delivering', 'parked') ORDER BY created_at ASC, id ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(InboxRecord::from_row).collect())
    }

    pub async fn next_input(&self, chat_id: &str) -> Result<Option<InboxRecord>, StoreError> {
        let row = sqlx::query(
            "SELECT * FROM chat_inbox WHERE chat_id = ? AND status IN ('queued', 'parked') ORDER BY created_at ASC, id ASC LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(InboxRecord::from_row))
    }

    /// One chat with undelivered input, in admission order. Used once per tick
    /// by the inbox loop, not for every run step.
    pub async fn pending_input_chats(&self, limit: usize) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT chat_id, MIN(created_at) AS first FROM chat_inbox WHERE status IN ('queued', 'parked') GROUP BY chat_id ORDER BY first ASC LIMIT ?",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|row| row.get("chat_id")).collect())
    }

    /// Deliver an inbox row by inserting the user message with the same id and
    /// marking the row delivered in one transaction.
    ///
    /// `None` means the row is unknown, cancelled, or already delivered; the
    /// caller should not write a second copy.
    pub async fn deliver_input(
        &self,
        id: &str,
        run_id: &str,
        role: &str,
        content: &str,
        is_trace: bool,
        metadata: Option<&Value>,
    ) -> Result<Option<String>, StoreError> {
        let mut tx = begin_immediate(&self.pool).await?;
        let row = sqlx::query("SELECT chat_id, status FROM chat_inbox WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let status: String = row.get("status");
        if status != "queued" && status != "delivering" && status != "parked" {
            tx.rollback().await?;
            return Ok(None);
        }
        let chat_id: String = row.get("chat_id");
        let moment = now_iso();
        let metadata_text = metadata
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        sqlx::query(
            "INSERT OR IGNORE INTO messages (id, chat_id, role, content, timestamp, is_trace, metadata_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&chat_id)
        .bind(role)
        .bind(content)
        .bind(&moment)
        .bind(if is_trace { 1 } else { 0 })
        .bind(metadata_text)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE chat_inbox SET status = 'delivered', run_id = ?, delivered_at = ?, claimed_at = NULL WHERE id = ?",
        )
        .bind(run_id)
        .bind(&moment)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE chats SET message_count = (SELECT COUNT(*) FROM messages WHERE chat_id = ?), updated_at = ? WHERE id = ?",
        )
        .bind(&chat_id)
        .bind(&moment)
        .bind(&chat_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(id.to_string()))
    }

    /// Mark an internal notice delivered without adding it to chat history.
    /// `RUN RESULT` style prompts are hidden by `history()`, so they use this.
    pub async fn deliver_internal_input(&self, id: &str, run_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET status = 'delivered', run_id = ?, delivered_at = ?, claimed_at = NULL WHERE id = ? AND status IN ('queued', 'delivering')",
        )
        .bind(run_id)
        .bind(now_iso())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Changes a pending row's delivery mode (upstream
    /// `SessionInbox.steer`/`queue`). Returns whether a pending row
    /// in this chat was updated.
    pub async fn update_input_delivery(
        &self,
        chat_id: &str,
        id: &str,
        delivery: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET delivery = ? WHERE id = ? AND chat_id = ? AND status IN ('queued', 'parked')",
        )
        .bind(delivery)
        .bind(id)
        .bind(chat_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn cancel_input(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET status = 'cancelled', claimed_at = NULL WHERE id = ? AND status IN ('queued', 'delivering', 'parked')",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn release_input(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET status = 'queued', claimed_at = NULL WHERE id = ? AND status = 'delivering'",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// A process that died while a run was delivering leaves rows `delivering`.
    /// Startup puts them back in the queue. Delivery itself is transactional,
    /// so a `delivering` row was never also written as a message.
    pub async fn recover_inputs(&self) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET status = 'queued', claimed_at = NULL WHERE status = 'delivering'",
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Counts one durable restart-resume attempt for a chat's turn
    /// (upstream `SessionStore.countResume`): incremented BEFORE the
    /// resumed turn runs, so a crash inside it is counted by the
    /// next boot. A different turn_id starts the budget over; a
    /// terminal event clears the row via `clear_resume`.
    pub async fn count_resume(&self, chat_id: &str, turn_id: &str) -> Result<i64, StoreError> {
        validate_chat_id(chat_id)?;
        sqlx::query(
            r#"
            INSERT INTO execution_resume (chat_id, turn_id, attempts) VALUES (?, ?, 1)
            ON CONFLICT(chat_id) DO UPDATE SET
                attempts = CASE
                    WHEN execution_resume.turn_id = excluded.turn_id
                    THEN execution_resume.attempts + 1
                    ELSE 1
                END,
                turn_id = excluded.turn_id
            "#,
        )
        .bind(chat_id)
        .bind(turn_id)
        .execute(&self.pool)
        .await?;
        let attempts: i64 =
            sqlx::query_scalar("SELECT attempts FROM execution_resume WHERE chat_id = ?")
                .bind(chat_id)
                .fetch_one(&self.pool)
                .await?;
        Ok(attempts)
    }

    /// Clears a chat's resume counter (terminal event, or the boot
    /// sweep finding the chat settled).
    pub async fn clear_resume(&self, chat_id: &str) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM execution_resume WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Every resume counter row `(chat_id, turn_id, attempts)` (the
    /// boot sweep prunes rows for chats no longer suspended).
    pub async fn resume_counters(&self) -> Result<Vec<(String, String, i64)>, StoreError> {
        let rows = sqlx::query("SELECT chat_id, turn_id, attempts FROM execution_resume")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get::<String, _>("chat_id"),
                    row.get::<String, _>("turn_id"),
                    row.get::<i64, _>("attempts"),
                )
            })
            .collect())
    }

    /// The oldest `delivering` (claimed by the dead process) row's
    /// `created_at` for a chat, if any.
    pub async fn oldest_delivering_created_at(
        &self,
        chat_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let created: Option<String> = sqlx::query_scalar(
            "SELECT MIN(created_at) FROM chat_inbox WHERE chat_id = ? AND status = 'delivering'",
        )
        .bind(chat_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(created)
    }

    /// Cancels a chat's `delivering` rows (the exhausted-resume
    /// terminal path: the dead turn's claims are dropped, never
    /// requeued). Returns rows cancelled.
    pub async fn cancel_delivering_inputs(&self, chat_id: &str) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_inbox SET status = 'cancelled', claimed_at = NULL WHERE chat_id = ? AND status = 'delivering'",
        )
        .bind(chat_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn store() -> (tempfile::TempDir, ChatStore, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(
                "ws-harness",
                dir.path().to_string_lossy().as_ref(),
                "inbox",
                "mock",
            )
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        (dir, store, chat_id)
    }

    #[tokio::test]
    async fn inbox_rows_are_idempotent_and_deliver_with_the_same_id() {
        let (_dir, store, chat_id) = store().await;
        assert!(
            store
                .admit_input(
                    &chat_id,
                    "msg-1",
                    "prompt",
                    "steer",
                    "hello",
                    &json!({}),
                    Some("cmd-1")
                )
                .await
                .unwrap()
        );
        assert!(
            !store
                .admit_input(
                    &chat_id,
                    "msg-1",
                    "prompt",
                    "steer",
                    "hello",
                    &json!({}),
                    Some("cmd-1")
                )
                .await
                .unwrap()
        );
        let pending = store.list_inputs(&chat_id).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "msg-1");
        assert_eq!(
            store
                .pending_input_chats(10)
                .await
                .unwrap()
                .first()
                .map(String::as_str),
            Some(chat_id.as_str())
        );
        let delivered = store
            .deliver_input("msg-1", "run-1", "user", "hello", false, None)
            .await
            .unwrap();
        assert_eq!(delivered.as_deref(), Some("msg-1"));
        assert!(store.list_inputs(&chat_id).await.unwrap().is_empty());
        // A second delivery is a no-op, not a duplicate message.
        assert!(
            store
                .deliver_input("msg-1", "run-2", "user", "hello", false, None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(store.history(&chat_id, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delivering_rows_are_recovered_and_cancelled_rows_stay_out() {
        let (_dir, store, chat_id) = store().await;
        store
            .admit_input(
                &chat_id,
                "msg-2",
                "prompt",
                "queue",
                "later",
                &json!({}),
                None,
            )
            .await
            .unwrap();
        assert!(store.claim_input("msg-2", "run-1").await.unwrap());
        let claimed = store.list_inputs(&chat_id).await.unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].status, "delivering");
        assert_eq!(store.recover_inputs().await.unwrap(), 1);
        let recovered = store.list_inputs(&chat_id).await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].status, "queued");
        assert!(store.cancel_input("msg-2").await.unwrap());
        assert!(store.list_inputs(&chat_id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn internal_notices_mark_delivered_without_a_message() {
        let (_dir, store, chat_id) = store().await;
        store
            .admit_input(
                &chat_id,
                "msg-3",
                "notice",
                "queue",
                "[GROUP RESULT] done",
                &json!({"project": "p1"}),
                None,
            )
            .await
            .unwrap();
        assert!(
            store
                .deliver_internal_input("msg-3", "run-3")
                .await
                .unwrap()
        );
        assert!(store.list_inputs(&chat_id).await.unwrap().is_empty());
        assert!(store.history(&chat_id, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn parked_rows_wait_and_delivery_updates() {
        let (_dir, store, chat_id) = store().await;
        store
            .admit_input_with_status(
                &chat_id,
                "parked-1",
                "prompt",
                "steer",
                "later",
                &json!({}),
                None,
                "parked",
            )
            .await
            .unwrap();
        store
            .admit_input(
                &chat_id,
                "queued-1",
                "prompt",
                "queue",
                "now",
                &json!({}),
                None,
            )
            .await
            .unwrap();
        assert!(store.has_queued_input(&chat_id).await.unwrap());
        // Oldest first across parked + queued.
        let next = store.next_input(&chat_id).await.unwrap().unwrap();
        assert_eq!(next.id, "parked-1");
        assert_eq!(next.status, "parked");
        assert_eq!(store.list_inputs(&chat_id).await.unwrap().len(), 2);
        // Delivery update works on pending rows only.
        assert!(
            store
                .update_input_delivery(&chat_id, "parked-1", "queue")
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .input_by_id("parked-1")
                .await
                .unwrap()
                .unwrap()
                .delivery,
            "queue"
        );
        assert!(
            !store
                .update_input_delivery(&chat_id, "missing", "steer")
                .await
                .unwrap()
        );
        // Parked rows deliver like queued ones.
        assert_eq!(
            store
                .deliver_input("parked-1", "run-9", "user", "later", false, None)
                .await
                .unwrap()
                .as_deref(),
            Some("parked-1")
        );
        assert!(
            !store
                .update_input_delivery(&chat_id, "parked-1", "steer")
                .await
                .unwrap()
        );
    }
    #[tokio::test]
    async fn resume_counter_increments_per_turn_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        assert_eq!(store.count_resume("chat1", "turn-a").await.unwrap(), 1);
        assert_eq!(store.count_resume("chat1", "turn-a").await.unwrap(), 2);
        assert_eq!(store.count_resume("chat1", "turn-a").await.unwrap(), 3);
        // A new turn starts the budget over.
        assert_eq!(store.count_resume("chat1", "turn-b").await.unwrap(), 1);
        let counters = store.resume_counters().await.unwrap();
        assert_eq!(
            counters,
            vec![("chat1".to_string(), "turn-b".to_string(), 1)]
        );
        store.clear_resume("chat1").await.unwrap();
        assert!(store.resume_counters().await.unwrap().is_empty());
        assert_eq!(store.count_resume("chat1", "turn-b").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn admit_at_retimes_before_delivering_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let created = store
            .admit_input(
                "chat1",
                "row-1",
                "prompt",
                "steer",
                "hello",
                &json!({}),
                None,
            )
            .await
            .unwrap();
        assert!(created);
        // Claim it (delivering), then admit an earlier-retimed synthetic.
        let claimed = store.claim_input("row-1", "run-1").await.unwrap();
        assert!(claimed);
        let first = store
            .oldest_delivering_created_at("chat1")
            .await
            .unwrap()
            .expect("delivering row");
        let synthetic_at = "2000-01-01T00:00:00.000Z";
        let admitted = store
            .admit_input_at(
                "chat1",
                "row-0",
                "synthetic",
                "queue",
                "notice",
                &json!({}),
                None,
                "queued",
                synthetic_at,
            )
            .await
            .unwrap();
        assert!(admitted);
        assert!(synthetic_at < first.as_str());
        // Requeue the delivering row; the synthetic claims first.
        assert_eq!(store.recover_inputs().await.unwrap(), 1);
        let next = store.next_input("chat1").await.unwrap().expect("next");
        assert_eq!(next.id, "row-0");
        // Terminalize path: cancel delivering only.
        let claimed = store.claim_input("row-1", "run-2").await.unwrap();
        assert!(claimed);
        assert_eq!(store.cancel_delivering_inputs("chat1").await.unwrap(), 1);
        assert!(
            store
                .oldest_delivering_created_at("chat1")
                .await
                .unwrap()
                .is_none()
        );
    }
}
