//! Schedule/automation store — Stark's original `orchestrator_schedules`
//! table extended with the upstream automation model
//! (`vendor/opencode/packages/schema/src/automation.ts`): JSON
//! trigger/action, tz, expires/timeout, code state, run counters and
//! outcomes. Legacy rows keep working: a missing trigger synthesizes
//! from the legacy recurrence/next_run_at on read.
//!
//! The time engine ports upstream `automation.ts`: duration strings
//! (`"90 seconds"`), `"in …"` relatives, offset instants, wall-clock
//! times in an IANA tz, phase-keeping `every` (missed slots skipped),
//! and cron with fall-back dedup (a repeated wall-clock slot maps to
//! its first occurrence, already past during the repeated hour).

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::StoreError;

#[derive(Clone, Debug, Default)]
pub struct ScheduleRecord {
    pub id: String,
    pub chat_id: String,
    pub workspace_id: String,
    pub workspace_path: String,
    pub scope: String,
    pub role: Option<String>,
    pub model: String,
    pub temperature: f64,
    pub name: String,
    pub prompt: String,
    pub next_run_at: String,
    pub recurrence: String,
    pub status: String,
    // Upstream automation fields (JSON text; empty = synthesize legacy).
    pub trigger_json: String,
    pub action_json: String,
    pub tz: String,
    pub expires_at: Option<String>,
    pub timeout: Option<String>,
    pub state_json: Option<String>,
    /// MCP event watch position `{agent, cursor}` (upstream
    /// `event_position`); internal, never exposed in `record_json`.
    pub event_position_json: Option<String>,
    pub run_count: i64,
    pub last_outcome: Option<String>,
    pub last_output: Option<String>,
    pub failures: i64,
    pub retry_at: Option<String>,
    pub last_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ScheduleRecord {
    /// The upstream trigger JSON for this record (synthesized from the
    /// legacy recurrence when the row predates automations).
    pub fn trigger(&self) -> Value {
        if !self.trigger_json.trim().is_empty()
            && let Ok(value) = serde_json::from_str(&self.trigger_json)
        {
            return value;
        }
        let recurrence = self.recurrence.trim().to_lowercase();
        match recurrence.as_str() {
            "" | "none" | "once" => json!({"type": "at", "at": self.next_run_at}),
            "daily" => json!({"type": "every", "every": "24 hours"}),
            "weekly" => json!({"type": "every", "every": "7 days"}),
            "monthly" => {
                let at = parse_rfc3339(&self.next_run_at).unwrap_or_else(Utc::now);
                json!({"type": "cron", "cron": format!("{} {} {} * *", at.minute(), at.hour(), at.day().min(28))})
            }
            _ if recurrence.starts_with("interval-") => {
                let minutes = recurrence.trim_start_matches("interval-");
                json!({"type": "every", "every": format!("{minutes} minutes")})
            }
            _ => json!({"type": "at", "at": self.next_run_at}),
        }
    }

    /// The upstream action JSON (synthesized prompt-to-own-chat).
    pub fn action(&self) -> Value {
        if !self.action_json.trim().is_empty()
            && let Ok(value) = serde_json::from_str(&self.action_json)
        {
            return value;
        }
        json!({
            "type": "prompt",
            "prompt": self.prompt,
            "to": {"session": self.chat_id},
        })
    }

    pub fn tz_name(&self) -> String {
        if self.tz.trim().is_empty() {
            "local".to_string()
        } else {
            self.tz.clone()
        }
    }
}

#[derive(Clone)]
pub struct ScheduleStore {
    pool: SqlitePool,
}

impl ScheduleStore {
    pub async fn open(harness_root: &Path) -> Result<Self, StoreError> {
        let path = harness_root.join(".deep_agents").join("schedules.db");
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let options = crate::sqlite_options(&path, true);
        let pool = SqlitePoolOptions::new()
            .max_connections(3)
            .connect_with(options)
            .await?;
        let store = Self { pool };
        store.init().await?;
        Ok(store)
    }

    async fn init(&self) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS orchestrator_schedules (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                workspace_id TEXT NOT NULL,
                workspace_path TEXT NOT NULL,
                scope TEXT NOT NULL,
                role TEXT,
                model TEXT NOT NULL,
                temperature REAL NOT NULL,
                name TEXT NOT NULL,
                prompt TEXT NOT NULL,
                run_at TEXT NOT NULL,
                next_run_at TEXT NOT NULL,
                recurrence TEXT NOT NULL,
                status TEXT NOT NULL,
                last_run_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        for (column, kind) in [
            ("trigger_json", "TEXT"),
            ("action_json", "TEXT"),
            ("tz", "TEXT"),
            ("expires_at", "TEXT"),
            ("timeout", "TEXT"),
            ("state_json", "TEXT"),
            ("run_count", "INTEGER"),
            ("last_outcome", "TEXT"),
            ("last_output", "TEXT"),
            ("failures", "INTEGER"),
            ("retry_at", "TEXT"),
            ("event_position", "TEXT"),
        ] {
            crate::migrate::ensure_column(&self.pool, "orchestrator_schedules", column, kind)
                .await?;
        }
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS ix_schedules_due ON orchestrator_schedules(status, next_run_at)",
        )
        .execute(&self.pool)
        .await?;
        crate::migrate::baseline(&self.pool, "schedules").await?;
        Ok(())
    }

    pub async fn create(&self, mut record: ScheduleRecord) -> Result<ScheduleRecord, StoreError> {
        record.workspace_id = crate::canonical_workspace_id(&record.workspace_id);
        let now = Utc::now();
        if record.trigger_json.trim().is_empty() && record.recurrence.is_empty() {
            record.recurrence = "none".to_string();
        }
        // Materialize legacy rows into trigger/action JSON so every
        // later read/update sees the upstream shape.
        let trigger = record.trigger();
        record.trigger_json = trigger.to_string();
        let action = record.action();
        record.action_json = action.to_string();
        if record.id.is_empty() {
            let suffix = &Uuid::new_v4().simple().to_string()[..10];
            // Legacy-created rows keep the sched- prefix; automation
            // rows (explicit trigger JSON supplied by callers via
            // create_automation) use aut_.
            record.id = format!("sched-{suffix}");
        }
        let now_text = now.to_rfc3339();
        record.created_at = now_text.clone();
        record.updated_at = now_text.clone();
        record.status = "scheduled".to_string();
        sqlx::query(
            r#"
            INSERT INTO orchestrator_schedules
                (id, chat_id, workspace_id, workspace_path, scope, role, model, temperature,
                 name, prompt, run_at, next_run_at, recurrence, status, created_at, updated_at,
                 trigger_json, action_json, tz, expires_at, timeout, state_json, event_position)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&record.id)
        .bind(&record.chat_id)
        .bind(&record.workspace_id)
        .bind(&record.workspace_path)
        .bind(&record.scope)
        .bind(&record.role)
        .bind(&record.model)
        .bind(record.temperature)
        .bind(&record.name)
        .bind(&record.prompt)
        .bind(&record.next_run_at)
        .bind(&record.next_run_at)
        .bind(&record.recurrence)
        .bind(&record.status)
        .bind(&record.created_at)
        .bind(&record.updated_at)
        .bind(&record.trigger_json)
        .bind(&record.action_json)
        .bind(&record.tz)
        .bind(&record.expires_at)
        .bind(&record.timeout)
        .bind(&record.state_json)
        .bind(&record.event_position_json)
        .execute(&self.pool)
        .await?;
        Ok(record)
    }

    /// Creates an automation from upstream-shaped trigger/action JSON:
    /// validates the trigger, computes the first due slot, and rejects
    /// an expiry that falls before the first run.
    pub async fn create_automation(
        &self,
        mut record: ScheduleRecord,
        trigger: &Value,
        action: &Value,
    ) -> Result<ScheduleRecord, StoreError> {
        validate_trigger(trigger).map_err(StoreError::Invalid)?;
        let now = Utc::now();
        let tz = if record.tz.trim().is_empty() {
            resolve_local_tz()
        } else {
            record.tz.clone()
        };
        record.tz = tz.clone();
        record.trigger_json = trigger.to_string();
        record.action_json = action.to_string();
        // Legacy prompt column mirrors a prompt action's text.
        if action.get("type").and_then(Value::as_str) == Some("prompt")
            && let Some(prompt) = action.get("prompt").and_then(Value::as_str)
        {
            record.prompt = prompt.to_string();
        }
        let is_event = trigger.get("type").and_then(Value::as_str) == Some("event");
        let first_due = first_due_at(trigger, &tz, now);
        if !is_event {
            let first_due = first_due
                .ok_or_else(|| StoreError::Invalid("trigger has no upcoming run".to_string()))?;
            if let Some(expires) = record.expires_at.as_deref().and_then(parse_rfc3339)
                && first_due > expires
            {
                return Err(StoreError::Invalid(
                    "The automation expires before it first runs".to_string(),
                ));
            }
            record.next_run_at = first_due.to_rfc3339();
        } else {
            // Event triggers have no due slot (upstream `following`
            // returns undefined); the watch reconcile owns them.
            record.next_run_at = String::new();
        }
        record.recurrence = String::new();
        if record.id.is_empty() {
            let suffix = &Uuid::new_v4().simple().to_string()[..10];
            record.id = format!("aut_{suffix}");
        }
        self.create(record).await
    }

    pub async fn get(&self, id: &str) -> Result<Option<ScheduleRecord>, StoreError> {
        let row = sqlx::query("SELECT * FROM orchestrator_schedules WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(row_to_record))
    }

    pub async fn list(&self, chat_id: &str) -> Result<Vec<ScheduleRecord>, StoreError> {
        let rows = if chat_id.is_empty() {
            sqlx::query(
                "SELECT * FROM orchestrator_schedules WHERE status IN ('scheduled','queued','running') ORDER BY next_run_at ASC",
            )
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT * FROM orchestrator_schedules WHERE chat_id = ? AND status IN ('scheduled','queued','running') ORDER BY next_run_at ASC",
            )
            .bind(chat_id)
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows.into_iter().map(row_to_record).collect())
    }

    /// Every non-cancelled row in a workspace (REST/tool listing).
    pub async fn list_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<ScheduleRecord>, StoreError> {
        let rows = if workspace_id.is_empty() {
            sqlx::query(
                "SELECT * FROM orchestrator_schedules WHERE status != 'cancelled' ORDER BY created_at ASC, id ASC",
            )
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT * FROM orchestrator_schedules WHERE workspace_id = ? AND status != 'cancelled' ORDER BY created_at ASC, id ASC",
            )
            .bind(workspace_id)
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows.into_iter().map(row_to_record).collect())
    }

    /// Requests an immediate manual run without advancing the
    /// schedule: stamps `retry_at=now`, which the due query treats as
    /// eligible for scheduled rows and for paused rows (a manual run
    /// of a paused automation fires once; settle keeps it paused).
    pub async fn run_now(&self, id: &str) -> Result<Option<ScheduleRecord>, StoreError> {
        let Some(record) = self.get(id).await? else {
            return Ok(None);
        };
        if matches!(record.status.as_str(), "completed" | "cancelled") {
            return Err(StoreError::Invalid(format!(
                "automation '{id}' is {} and cannot run",
                record.status
            )));
        }
        sqlx::query("UPDATE orchestrator_schedules SET retry_at = ?, updated_at = ? WHERE id = ?")
            .bind(Utc::now().to_rfc3339())
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.get(id).await
    }

    /// Claims a paused manual run (clears the run-now stamp).
    pub async fn claim_manual_run(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE orchestrator_schedules SET retry_at = NULL, updated_at = ? WHERE id = ? AND status = 'paused' AND retry_at IS NOT NULL",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Claims a manual run-now on a scheduled row (event watches
    /// fire it without advancing): clears the run-now stamp.
    pub async fn claim_scheduled_manual_run(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE orchestrator_schedules SET retry_at = NULL, updated_at = ? WHERE id = ? AND status = 'scheduled' AND retry_at IS NOT NULL",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn due(&self, limit: usize) -> Result<Vec<ScheduleRecord>, StoreError> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "SELECT * FROM orchestrator_schedules WHERE (status = 'scheduled' AND next_run_at != '' AND next_run_at <= ? AND (retry_at IS NULL OR retry_at <= ?)) OR (status = 'paused' AND retry_at IS NOT NULL AND retry_at <= ?) ORDER BY next_run_at ASC LIMIT ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(row_to_record).collect())
    }

    pub async fn cancel(&self, schedule_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE orchestrator_schedules SET status = 'cancelled', updated_at = ? WHERE id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(schedule_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Hard delete (upstream automation remove).
    pub async fn remove(&self, schedule_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM orchestrator_schedules WHERE id = ?")
            .bind(schedule_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn mark_queued(&self, schedule_id: &str) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE orchestrator_schedules SET status = 'queued', updated_at = ? WHERE id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(schedule_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Put a queued schedule back for the next tick without advancing.
    pub async fn release_queued(&self, schedule_id: &str) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE orchestrator_schedules SET status = 'scheduled', updated_at = ? WHERE id = ? AND status = 'queued'",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(schedule_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A crash between `mark_queued` and settle leaves a row claimed
    /// forever. Startup puts every queued row back.
    pub async fn recover_queued(&self) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE orchestrator_schedules SET status = 'scheduled', updated_at = ? WHERE status = 'queued'",
        )
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Pauses (scheduled → paused). Returns whether the row exists.
    pub async fn pause(&self, id: &str) -> Result<Option<ScheduleRecord>, StoreError> {
        sqlx::query(
            "UPDATE orchestrator_schedules SET status = 'paused', updated_at = ? WHERE id = ? AND status = 'scheduled'",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        self.get(id).await
    }

    /// Resumes a paused (or finished repeating) automation.
    pub async fn resume(&self, id: &str) -> Result<Option<ScheduleRecord>, StoreError> {
        let Some(mut record) = self.get(id).await? else {
            return Ok(None);
        };
        if record.status == "paused"
            || (record.status == "completed"
                && record.trigger().get("type").and_then(Value::as_str) != Some("at"))
        {
            let now = Utc::now();
            let trigger = record.trigger();
            let next = following_due(&trigger, &record.tz_name(), None, now);
            record.status = "scheduled".to_string();
            if let Some(next) = next {
                record.next_run_at = next.to_rfc3339();
            }
            sqlx::query(
                "UPDATE orchestrator_schedules SET status = 'scheduled', next_run_at = ?, updated_at = ? WHERE id = ?",
            )
            .bind(&record.next_run_at)
            .bind(now.to_rfc3339())
            .bind(id)
            .execute(&self.pool)
            .await?;
        }
        self.get(id).await
    }

    /// Applies an update (upstream `Automation.Update`): omitted
    /// fields stay; a new trigger reschedules from now; a finished
    /// repeating automation given a new expiry restarts.
    #[allow(clippy::too_many_arguments)]
    pub async fn update(
        &self,
        id: &str,
        name: Option<&str>,
        trigger: Option<&Value>,
        action: Option<&Value>,
        expires: Option<Option<String>>,
        timeout: Option<Option<String>>,
        state_json: Option<Option<String>>,
        has_expiry_field: bool,
        event_agent: Option<&str>,
    ) -> Result<Option<ScheduleRecord>, StoreError> {
        let Some(mut record) = self.get(id).await? else {
            return Ok(None);
        };
        let now = Utc::now();
        let was_done = record.status == "completed";
        let trigger_changed = trigger.is_some();
        let previous_trigger = record.trigger();
        let previous_position = record.event_position_json.clone();
        if let Some(name) = name {
            record.name = name.to_string();
        }
        if let Some(trigger) = trigger {
            validate_trigger(trigger).map_err(StoreError::Invalid)?;
            record.trigger_json = trigger.to_string();
        }
        if let Some(action) = action {
            record.action_json = action.to_string();
            if action.get("type").and_then(Value::as_str) == Some("prompt")
                && let Some(prompt) = action.get("prompt").and_then(Value::as_str)
            {
                record.prompt = prompt.to_string();
            }
        }
        if let Some(expires) = expires {
            record.expires_at = expires;
        }
        if let Some(timeout) = timeout {
            record.timeout = timeout;
        }
        if let Some(state) = state_json {
            record.state_json = state;
        }
        let trigger = record.trigger();
        let trigger_type = trigger.get("type").and_then(Value::as_str).unwrap_or("");
        // Event watch position (upstream `prepare`): kept while the
        // trigger is unchanged, reset to the authorizing agent when
        // it changes to an event trigger, cleared when it stops
        // being one.
        if trigger_changed {
            if trigger_type == "event" {
                if trigger != previous_trigger {
                    record.event_position_json = Some(
                        json!({"agent": event_agent.unwrap_or(""), "cursor": null}).to_string(),
                    );
                } else {
                    record.event_position_json = previous_position;
                }
            } else {
                record.event_position_json = None;
            }
        }
        let restarts = was_done
            && record.next_run_at.is_empty()
            && has_expiry_field
            && trigger.get("type").and_then(Value::as_str) != Some("at");
        if trigger_type == "event" {
            // Event triggers never complete from scheduling: the
            // watch owns the row until expiry/pause/delete.
            record.next_run_at = String::new();
            if record.status == "completed" && (trigger_changed || restarts) {
                record.status = "scheduled".to_string();
            }
        } else if trigger_changed || restarts {
            match first_due_at(&trigger, &record.tz_name(), now) {
                Some(next) => {
                    record.next_run_at = next.to_rfc3339();
                    if record.status == "completed" || record.status == "paused" {
                        record.status = "scheduled".to_string();
                    }
                }
                None => {
                    record.next_run_at = String::new();
                    record.status = "completed".to_string();
                }
            }
        }
        sqlx::query(
            "UPDATE orchestrator_schedules SET name = ?, prompt = ?, trigger_json = ?, action_json = ?,
             expires_at = ?, timeout = ?, state_json = ?, next_run_at = ?, status = ?, event_position = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&record.name)
        .bind(&record.prompt)
        .bind(&record.trigger_json)
        .bind(&record.action_json)
        .bind(&record.expires_at)
        .bind(&record.timeout)
        .bind(&record.state_json)
        .bind(&record.next_run_at)
        .bind(&record.status)
        .bind(&record.event_position_json)
        .bind(now.to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        self.get(id).await
    }

    /// Settles one claimed run (upstream settle): counts the run,
    /// records outcome/output, applies code state when present, and
    /// advances the schedule — unless an update changed the trigger
    /// or expiry mid-run, in which case the update's schedule wins
    /// (the run still counts).
    #[allow(clippy::too_many_arguments)]
    pub async fn settle_run(
        &self,
        snapshot: &ScheduleRecord,
        outcome: &str,
        output: Option<String>,
        done: bool,
        new_state_json: Option<String>,
    ) -> Result<(), StoreError> {
        self.settle_run_inner(snapshot, outcome, output, done, new_state_json, None)
            .await
    }

    /// Settles one event-triggered run: like `settle_run`, plus the
    /// watch cursor advance committed atomically (upstream
    /// `advance` with an event).
    #[allow(clippy::too_many_arguments)]
    pub async fn settle_run_event(
        &self,
        snapshot: &ScheduleRecord,
        outcome: &str,
        output: Option<String>,
        done: bool,
        new_state_json: Option<String>,
        event_position_json: String,
    ) -> Result<(), StoreError> {
        self.settle_run_inner(
            snapshot,
            outcome,
            output,
            done,
            new_state_json,
            Some(event_position_json),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn settle_run_inner(
        &self,
        snapshot: &ScheduleRecord,
        outcome: &str,
        output: Option<String>,
        done: bool,
        new_state_json: Option<String>,
        event_position_json: Option<String>,
    ) -> Result<(), StoreError> {
        let now = Utc::now();
        let Some(mut current) = self.get(&snapshot.id).await? else {
            return Ok(());
        };
        current.run_count += 1;
        current.last_run_at = Some(now.to_rfc3339());
        current.last_outcome = Some(outcome.to_string());
        if let Some(output) = output {
            current.last_output = Some(output.chars().take(100_000).collect());
        }
        if outcome == "failed" {
            current.failures += 1;
            current.retry_at = Some((now + chrono::Duration::minutes(5)).to_rfc3339());
        } else {
            current.failures = 0;
            current.retry_at = None;
        }
        if let Some(state) = new_state_json {
            current.state_json = Some(state);
        }
        if let Some(position) = &event_position_json {
            current.event_position_json = Some(position.clone());
        }
        let trigger_changed = current.trigger_json != snapshot.trigger_json
            || current.expires_at != snapshot.expires_at;
        let is_event = current.trigger().get("type").and_then(Value::as_str) == Some("event");
        if done {
            current.status = "completed".to_string();
            current.next_run_at = String::new();
        } else if current.status == "paused" || current.status == "cancelled" {
            // Mid-run pause/cancel wins; outcome still recorded.
        } else if trigger_changed {
            // Keep the updated row's schedule/status untouched.
            if current.status == "queued" {
                current.status = "scheduled".to_string();
            }
        } else if is_event {
            // Event runs advance the cursor (above), never a due
            // slot; the watch keeps following.
            current.status = "scheduled".to_string();
            current.next_run_at = String::new();
        } else {
            let trigger = current.trigger();
            let due = parse_rfc3339(&current.next_run_at);
            match following_due(&trigger, &current.tz_name(), due, now) {
                Some(next) => {
                    let finished = current
                        .expires_at
                        .as_deref()
                        .and_then(parse_rfc3339)
                        .is_some_and(|expires| next > expires);
                    current.next_run_at = next.to_rfc3339();
                    current.status = if finished {
                        "completed".to_string()
                    } else {
                        "scheduled".to_string()
                    };
                }
                None => {
                    current.status = "completed".to_string();
                    current.next_run_at = String::new();
                }
            }
        }
        sqlx::query(
            "UPDATE orchestrator_schedules SET status = ?, next_run_at = ?, run_count = ?, failures = ?,
             retry_at = ?, last_outcome = ?, last_output = ?, last_run_at = ?, state_json = ?, event_position = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&current.status)
        .bind(&current.next_run_at)
        .bind(current.run_count)
        .bind(current.failures)
        .bind(&current.retry_at)
        .bind(&current.last_outcome)
        .bind(&current.last_output)
        .bind(&current.last_run_at)
        .bind(&current.state_json)
        .bind(&current.event_position_json)
        .bind(now.to_rfc3339())
        .bind(&current.id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Legacy settle (prompt fired): outcome `fired`, advance per
    /// trigger phase.
    pub async fn mark_after_run(&self, record: &ScheduleRecord) -> Result<(), StoreError> {
        self.settle_run(record, "fired", None, false, None).await
    }

    /// Active event-triggered automations whose watch may open now
    /// (upstream reconcile query: active, no due slot, retry passed).
    pub async fn active_event_automations(&self) -> Result<Vec<ScheduleRecord>, StoreError> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "SELECT * FROM orchestrator_schedules WHERE status = 'scheduled' AND (retry_at IS NULL OR retry_at <= ?)",
        )
        .bind(&now)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(row_to_record)
            .filter(|record| record.trigger().get("type").and_then(Value::as_str) == Some("event"))
            .collect())
    }

    /// Persists a watch position-only update (upstream position
    /// settle: cursor move without a run).
    pub async fn set_event_position(
        &self,
        id: &str,
        position_json: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE orchestrator_schedules SET event_position = ?, updated_at = ? WHERE id = ?",
        )
        .bind(position_json)
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Watch lifecycle settle without a run (upstream `disableWatch`
    /// / `expireWatch`): outcome, optional retry stamp, optional
    /// status, optional position replacement.
    #[allow(clippy::too_many_arguments)]
    pub async fn settle_watch(
        &self,
        id: &str,
        outcome: &str,
        retry_at: Option<Option<String>>,
        status: Option<&str>,
        position_json: Option<String>,
    ) -> Result<(), StoreError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE orchestrator_schedules SET last_outcome = ?,
             retry_at = CASE WHEN ? = 1 THEN ? ELSE retry_at END,
             status = CASE WHEN ? = 1 THEN ? ELSE status END,
             event_position = CASE WHEN ? = 1 THEN ? ELSE event_position END,
             updated_at = ? WHERE id = ?",
        )
        .bind(outcome)
        .bind(i64::from(retry_at.is_some()))
        .bind(retry_at.flatten())
        .bind(i64::from(status.is_some()))
        .bind(status)
        .bind(i64::from(position_json.is_some()))
        .bind(position_json)
        .bind(now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Pauses with a failure reason (upstream `pauseWith`): status
    /// paused, outcome failed, output = reason (bounded by caller).
    pub async fn pause_with_reason(&self, id: &str, reason: &str) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE orchestrator_schedules SET status = 'paused', last_outcome = 'failed', last_output = ?, retry_at = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(reason)
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn parse_rfc3339(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

// ---------------------------------------------------------------------------
// Time engine (upstream automation.ts parseTime/following/nextCron)

pub fn resolve_local_tz() -> String {
    std::env::var("TZ")
        .ok()
        .filter(|tz| tz.parse::<Tz>().is_ok())
        .unwrap_or_else(|| "local".to_string())
}

enum Zone {
    Local,
    Tz(Tz),
}

fn tz_zone(name: &str) -> Zone {
    match name.trim() {
        "" | "local" => Zone::Local,
        other => Zone::Tz(other.parse::<Tz>().unwrap_or(chrono_tz::UTC)),
    }
}

impl Zone {
    fn earliest_utc(&self, naive: &NaiveDateTime) -> Option<DateTime<Utc>> {
        match self {
            Zone::Local => chrono::Local
                .from_local_datetime(naive)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc)),
            Zone::Tz(tz) => tz
                .from_local_datetime(naive)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc)),
        }
    }

    fn naive_local(&self, instant: DateTime<Utc>) -> NaiveDateTime {
        match self {
            Zone::Local => instant.with_timezone(&chrono::Local).naive_local(),
            Zone::Tz(tz) => instant.with_timezone(tz).naive_local(),
        }
    }
}

/// Milliseconds in a duration string ("90 seconds", "5m", compound
/// space-separated terms), or None when not a duration.
pub fn parse_duration_ms(text: &str) -> Option<i64> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total: f64 = 0.0;
    let mut saw_any = false;
    while !rest.is_empty() {
        let number_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if number_end == 0 {
            return None;
        }
        let amount: f64 = rest[..number_end].parse().ok()?;
        let after = rest[number_end..].trim_start();
        let unit_end = after
            .find(|c: char| !(c.is_ascii_alphabetic()))
            .unwrap_or(after.len());
        let unit = &after[..unit_end];
        let millis = match unit {
            "ns" | "nanos" | "nanosecond" | "nanoseconds" => 0.000001,
            "us" | "µs" | "micros" | "microsecond" | "microseconds" => 0.001,
            "ms" | "millis" | "millisecond" | "milliseconds" => 1.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            "w" | "week" | "weeks" => 604_800_000.0,
            "y" | "year" | "years" => 31_536_000_000.0,
            _ => return None,
        };
        total += amount * millis;
        saw_any = true;
        rest = after[unit_end..].trim();
    }
    if saw_any && total.is_finite() {
        Some(total as i64)
    } else {
        None
    }
}

/// Parses "in 10 minutes", an offset instant, or a wall-clock time
/// in `tz` (upstream `parseTime`). Legacy clock/date forms keep
/// working in the zone.
pub fn parse_automation_time(
    raw: &str,
    tz_name: &str,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let input = raw.trim();
    if input.is_empty() {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("in ") {
        let delay = parse_duration_ms(rest)?;
        return (delay > 0).then(|| now + chrono::Duration::milliseconds(delay));
    }
    // Offset instant: trailing Z or ±HH:MM / ±HHMM after a digit.
    let bytes = input.as_bytes();
    let has_offset = bytes.last().is_some_and(|b| b.eq_ignore_ascii_case(&b'Z'))
        || bytes.windows(3).any(|w| {
            (w[0] == b'+' || w[0] == b'-') && w[1].is_ascii_digit() && w[2].is_ascii_digit()
        })
        || bytes.windows(5).any(|w| {
            (w[0] == b'+' || w[0] == b'-')
                && w[1].is_ascii_digit()
                && w[2].is_ascii_digit()
                && w[3] == b':'
                && w[4].is_ascii_digit()
        });
    if has_offset {
        // Normalize ±HHMM to ±HH:MM for RFC3339.
        let normalized = normalize_offset(input);
        if let Some(parsed) = parse_rfc3339(&normalized) {
            return Some(parsed);
        }
        if let Ok(parsed) = DateTime::parse_from_str(input, "%Y-%m-%dT%H:%M:%S%z") {
            return Some(parsed.with_timezone(&Utc));
        }
    }
    let zone = tz_zone(tz_name);
    // Wall-clock naive forms in zone.
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(input, format) {
            return zone.earliest_utc(&naive);
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(input, "%Y-%m-%d") {
        let naive = date.and_hms_opt(9, 0, 0)?;
        return zone.earliest_utc(&naive);
    }
    // Legacy HH:MM today/tomorrow in zone.
    if let Some((hour, minute)) = input.split_once(':')
        && let (Ok(hour), Ok(minute)) = (hour.trim().parse::<u32>(), minute.trim().parse::<u32>())
        && hour < 24
        && minute < 60
    {
        let today = zone.naive_local(now).date();
        let naive = today.and_hms_opt(hour, minute, 0)?;
        let mut candidate = zone.earliest_utc(&naive)?;
        if candidate <= now {
            let tomorrow = naive + chrono::Duration::days(1);
            candidate = zone.earliest_utc(&tomorrow)?;
        }
        return Some(candidate);
    }
    None
}

fn normalize_offset(input: &str) -> String {
    let bytes = input.as_bytes();
    if bytes.len() >= 5 {
        let tail = &input[input.len() - 5..];
        let mut chars = tail.chars();
        if matches!(chars.next(), Some('+' | '-')) && tail[1..].chars().all(|c| c.is_ascii_digit())
        {
            return format!(
                "{}:{}",
                &input[..input.len() - 2],
                &input[input.len() - 2..]
            );
        }
    }
    input.to_string()
}

/// Legacy clock/date/RFC3339 parser (kept for the legacy tool and
/// REST create paths). Delegates to the tz-aware engine in local tz.
pub fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    parse_automation_time(value, "local", Utc::now())
}

/// Validates a trigger JSON shape (upstream schema checks we can
/// enforce without a schema runtime).
pub fn validate_trigger(trigger: &Value) -> Result<(), String> {
    let Some(object) = trigger.as_object() else {
        return Err("trigger must be an object".to_string());
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "at" => {
            let at = object.get("at").and_then(Value::as_str).unwrap_or("");
            if at.trim().is_empty() {
                return Err("at trigger requires `at`".to_string());
            }
            let tz = object.get("tz").and_then(Value::as_str).unwrap_or("local");
            parse_automation_time(at, tz, Utc::now())
                .ok_or_else(|| format!("invalid `at` time: {at}"))?;
        }
        "every" => {
            let every = object.get("every").and_then(Value::as_str).unwrap_or("");
            match parse_duration_ms(every) {
                Some(ms) if ms > 0 => {}
                _ => return Err(format!("invalid duration: {every}")),
            }
        }
        "cron" => {
            let cron = object.get("cron").and_then(Value::as_str).unwrap_or("");
            parse_cron(cron).ok_or_else(|| format!("invalid cron expression: {cron}"))?;
        }
        "event" => {
            for field in ["server", "event"] {
                if object
                    .get(field)
                    .and_then(Value::as_str)
                    .is_none_or(|v| v.trim().is_empty())
                {
                    return Err(format!("event trigger requires `{field}`"));
                }
            }
            if let Some(args) = object.get("args")
                && !args.is_object()
            {
                return Err("event trigger `args` must be an object".to_string());
            }
            // Authorization (tool-call invocation + events check) is
            // enforced by creation callers, mirroring upstream
            // `prepare`: REST rejects event triggers outright; the
            // schedule tool checks the server/push/args first.
        }
        _ => return Err(format!("unknown trigger type: {kind}")),
    }
    if let Some(tz) = object.get("tz").and_then(Value::as_str)
        && !tz.is_empty()
        && tz != "local"
        && tz.parse::<Tz>().is_err()
    {
        return Err(format!("invalid time zone: {tz}"));
    }
    Ok(())
}

/// The first due slot strictly after `now` for a fresh automation,
/// or undefined for `at` in the past / event triggers.
pub fn first_due_at(trigger: &Value, tz: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match trigger.get("type").and_then(Value::as_str) {
        Some("at") => {
            let at = trigger.get("at").and_then(Value::as_str)?;
            let zone = trigger.get("tz").and_then(Value::as_str).unwrap_or(tz);
            parse_automation_time(at, zone, now)
        }
        Some("every") => {
            let every = trigger.get("every").and_then(Value::as_str)?;
            let ms = parse_duration_ms(every)?;
            (ms > 0).then(|| now + chrono::Duration::milliseconds(ms))
        }
        Some("cron") => {
            let cron = trigger.get("cron").and_then(Value::as_str)?;
            cron_next_due(cron, tz, now)
        }
        _ => None,
    }
}

/// The slot strictly after `now` following a fire (upstream
/// `following`): phase-kept `every`, cron next, none for at/event.
pub fn following_due(
    trigger: &Value,
    tz: &str,
    next_due: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match trigger.get("type").and_then(Value::as_str) {
        Some("every") => {
            let every = trigger.get("every").and_then(Value::as_str)?;
            let ms = parse_duration_ms(every)?;
            if ms <= 0 {
                return None;
            }
            let due = next_due.unwrap_or(now);
            if now < due {
                return Some(due);
            }
            let skipped = ((now - due).num_milliseconds() / ms) + 1;
            Some(due + chrono::Duration::milliseconds(ms * skipped))
        }
        Some("cron") => {
            let cron = trigger.get("cron").and_then(Value::as_str)?;
            cron_next_due(cron, tz, now)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Cron (5-field, upstream effect Cron subset: lists, ranges, steps,
// month/weekday names; dom/dow OR semantics when both restricted)

struct CronSpec {
    minutes: BTreeSet<u32>,
    hours: BTreeSet<u32>,
    doms: BTreeSet<u32>,
    months: BTreeSet<u32>,
    dows: BTreeSet<u32>, // 0=Sunday..6
    dom_restricted: bool,
    dow_restricted: bool,
}

fn cron_field(
    text: &str,
    min: u32,
    max: u32,
    names: Option<&[(&str, u32)]>,
) -> Option<BTreeSet<u32>> {
    let mut out = BTreeSet::new();
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().ok()?),
            None => (part, 1),
        };
        if step == 0 {
            return None;
        }
        let value_of = |token: &str| -> Option<u32> {
            if let Some(names) = names {
                for (name, value) in names {
                    if token.eq_ignore_ascii_case(name) {
                        return Some(*value);
                    }
                }
            }
            token.parse::<u32>().ok()
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((lo, hi)) = range.split_once('-') {
            (value_of(lo)?, value_of(hi)?)
        } else {
            let value = value_of(range)?;
            (value, value)
        };
        if lo < min || hi > max || lo > hi {
            return None;
        }
        let mut value = lo;
        while value <= hi {
            out.insert(value);
            value += step;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn parse_cron(expression: &str) -> Option<CronSpec> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    let months: &[(&str, u32)] = &[
        ("jan", 1),
        ("feb", 2),
        ("mar", 3),
        ("apr", 4),
        ("may", 5),
        ("jun", 6),
        ("jul", 7),
        ("aug", 8),
        ("sep", 9),
        ("oct", 10),
        ("nov", 11),
        ("dec", 12),
    ];
    let dows: &[(&str, u32)] = &[
        ("sun", 0),
        ("mon", 1),
        ("tue", 2),
        ("wed", 3),
        ("thu", 4),
        ("fri", 5),
        ("sat", 6),
    ];
    Some(CronSpec {
        minutes: cron_field(fields[0], 0, 59, None)?,
        hours: cron_field(fields[1], 0, 23, None)?,
        doms: cron_field(fields[2], 1, 31, None)?,
        months: cron_field(fields[3], 1, 12, Some(months))?,
        dows: {
            let mut set = cron_field(fields[4], 0, 7, Some(dows))?;
            if set.contains(&7) {
                set.remove(&7);
                set.insert(0);
            }
            set
        },
        dom_restricted: fields[2] != "*",
        dow_restricted: fields[4] != "*",
    })
}

/// First cron slot strictly after `now`, with fall-back dedup:
/// candidates iterate in zone wall-clock minutes; a repeated local
/// time resolves to its first (earliest) occurrence only.
pub fn cron_next_due(cron: &str, tz_name: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let spec = parse_cron(cron)?;
    let zone = tz_zone(tz_name);
    let start_local = zone.naive_local(now) + chrono::Duration::minutes(1);
    let mut cursor = start_local;
    // Bound the scan to ~4 years of minutes.
    for _ in 0..2_200_000 {
        let dom_match = spec.doms.contains(&cursor.day());
        let dow_match = spec.dows.contains(&cursor.weekday().num_days_from_sunday());
        let day_match = if spec.dom_restricted && spec.dow_restricted {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        };
        if spec.minutes.contains(&cursor.minute())
            && spec.hours.contains(&cursor.hour())
            && spec.months.contains(&cursor.month())
            && day_match
            && let Some(instant) = zone.earliest_utc(&cursor)
            && instant > now
        {
            return Some(instant);
        }
        cursor += chrono::Duration::minutes(1);
    }
    None
}

fn row_to_record(row: sqlx::sqlite::SqliteRow) -> ScheduleRecord {
    let text = |column: &str| row.try_get::<String, _>(column).unwrap_or_default();
    let opt_text = |column: &str| row.try_get::<Option<String>, _>(column).ok().flatten();
    ScheduleRecord {
        id: row.get("id"),
        chat_id: row.get("chat_id"),
        workspace_id: row.get("workspace_id"),
        workspace_path: row.get("workspace_path"),
        scope: row.get("scope"),
        role: row.try_get::<Option<String>, _>("role").ok().flatten(),
        model: row.get("model"),
        temperature: row.try_get::<f64, _>("temperature").unwrap_or(0.0),
        name: row.get("name"),
        prompt: row.get("prompt"),
        next_run_at: row.try_get::<String, _>("next_run_at").unwrap_or_default(),
        recurrence: row.try_get::<String, _>("recurrence").unwrap_or_default(),
        status: row.get("status"),
        trigger_json: text("trigger_json"),
        action_json: text("action_json"),
        tz: text("tz"),
        expires_at: opt_text("expires_at"),
        timeout: opt_text("timeout"),
        state_json: opt_text("state_json"),
        event_position_json: opt_text("event_position"),
        run_count: row.try_get::<i64, _>("run_count").unwrap_or(0),
        last_outcome: opt_text("last_outcome"),
        last_output: opt_text("last_output"),
        failures: row.try_get::<i64, _>("failures").unwrap_or(0),
        retry_at: opt_text("retry_at"),
        last_run_at: opt_text("last_run_at"),
        created_at: text("created_at"),
        updated_at: text("updated_at"),
    }
}

fn millis_of(text: Option<&str>) -> Option<i64> {
    text.and_then(parse_rfc3339).map(|t| t.timestamp_millis())
}

/// Upstream `Automation.Info` plus Stark's legacy fields (kept during
/// transition; `status` maps scheduled→active, completed→done).
pub fn record_json(record: &ScheduleRecord) -> Value {
    let trigger = record.trigger();
    let status = match record.status.as_str() {
        "paused" => "paused",
        "completed" | "cancelled" => "done",
        _ => "active",
    };
    let mut info = json!({
        "id": record.id,
        "name": record.name,
        "projectID": record.workspace_id,
        "sessionID": record.chat_id,
        "directory": record.workspace_path,
        "trigger": trigger,
        "tz": record.tz_name(),
        "action": record.action(),
        "status": status,
        "runCount": record.run_count,
        "time": {
            "created": millis_of(Some(&record.created_at)).unwrap_or(0),
            "updated": millis_of(Some(&record.updated_at)).unwrap_or(0),
        },
        // Legacy Stark fields (transition aliases).
        "prompt": record.prompt,
        "chatId": record.chat_id,
        "workspaceId": record.workspace_id,
        "workspacePath": record.workspace_path,
        "recurrence": record.recurrence,
    });
    if (status == "active" || status == "paused")
        && let Some(next) = millis_of(Some(&record.next_run_at))
    {
        info["nextDueAt"] = json!(next);
    }
    if let Some(expires) = millis_of(record.expires_at.as_deref()) {
        info["expires"] = json!(expires);
    }
    if let Some(last) = millis_of(record.last_run_at.as_deref()) {
        info["lastRunAt"] = json!(last);
    }
    if let Some(outcome) = &record.last_outcome {
        info["lastOutcome"] = json!(outcome);
    }
    if let Some(output) = &record.last_output {
        info["lastOutput"] = json!(output);
    }
    if let Some(timeout) = &record.timeout {
        info["timeout"] = json!(timeout);
    }
    if let Some(state) = &record.state_json
        && let Ok(parsed) = serde_json::from_str::<Value>(state)
    {
        info["state"] = parsed;
    }
    info["nextRunAt"] = json!(record.next_run_at);
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_at(at: String, recurrence: &str) -> ScheduleRecord {
        ScheduleRecord {
            id: String::new(),
            chat_id: "chat".to_string(),
            workspace_id: "ws-harness".to_string(),
            workspace_path: String::new(),
            scope: "orchestrator".to_string(),
            role: Some("Orchestrator".to_string()),
            model: "mock".to_string(),
            temperature: 0.0,
            name: "check".to_string(),
            prompt: "check now".to_string(),
            next_run_at: at,
            recurrence: recurrence.to_string(),
            status: String::new(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn schedules_round_trip_and_recur() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::open(dir.path()).await.unwrap();
        let at = (Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
        let record = store.create(record_at(at, "daily")).await.unwrap();
        assert!(record.id.starts_with("sched-"));
        assert_eq!(store.due(10).await.unwrap().len(), 1);
        store.mark_queued(&record.id).await.unwrap();
        assert!(store.due(10).await.unwrap().is_empty());
        store.mark_after_run(&record).await.unwrap();
        let after = store.list("chat").await.unwrap();
        assert_eq!(after[0].status, "scheduled");
        assert_eq!(after[0].run_count, 1);
        assert_eq!(after[0].last_outcome.as_deref(), Some("fired"));
        store.cancel(&record.id).await.unwrap();
        assert!(store.list("chat").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn queued_schedules_are_released_and_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::open(dir.path()).await.unwrap();
        let at = (Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
        let record = store.create(record_at(at, "daily")).await.unwrap();
        store.mark_queued(&record.id).await.unwrap();
        assert!(store.due(10).await.unwrap().is_empty());
        store.release_queued(&record.id).await.unwrap();
        assert_eq!(store.due(10).await.unwrap().len(), 1);
        store.mark_queued(&record.id).await.unwrap();
        assert_eq!(store.recover_queued().await.unwrap(), 1);
        assert_eq!(store.due(10).await.unwrap().len(), 1);
    }

    #[test]
    fn parses_clock_times() {
        assert!(parse_time("09:30").is_some());
        assert!(parse_time("2026-01-02T03:04:05Z").is_some());
    }

    #[test]
    fn duration_and_relative_parsing() {
        assert_eq!(parse_duration_ms("90 seconds"), Some(90_000));
        assert_eq!(parse_duration_ms("5 minutes"), Some(300_000));
        assert_eq!(parse_duration_ms("2h"), Some(7_200_000));
        assert_eq!(parse_duration_ms("1 hour 30 minutes"), Some(5_400_000));
        assert_eq!(parse_duration_ms("bogus"), None);
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_automation_time("in 10 minutes", "UTC", now).map(|t| t.timestamp()),
            Some(now.timestamp() + 600)
        );
        // Wall clock in tz: Tokyo is UTC+9.
        let tokyo = parse_automation_time("2026-01-01T09:00", "Asia/Tokyo", now).unwrap();
        assert_eq!(tokyo.timestamp(), now.timestamp());
    }

    #[test]
    fn every_phase_keeping_and_cron() {
        let due = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = due + chrono::Duration::minutes(25);
        let next = following_due(
            &json!({"type": "every", "every": "10 minutes"}),
            "UTC",
            Some(due),
            now,
        )
        .unwrap();
        assert_eq!(next.timestamp(), due.timestamp() + 30 * 60);

        // Weekday cron: Mondays 09:00 UTC. 2026-01-05 is a Monday.
        let from = DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = cron_next_due("0 9 * * 1", "UTC", from).unwrap();
        assert_eq!(
            next.format("%Y-%m-%d %H:%M").to_string(),
            "2026-01-05 09:00"
        );
        // Dom/dow OR: 15th OR Monday.
        let next = cron_next_due("0 0 15 * 1", "UTC", from).unwrap();
        assert_eq!(next.format("%Y-%m-%d").to_string(), "2026-01-05");
        // Steps and lists.
        assert!(cron_next_due("*/15 9-17/2 * jan mon", "UTC", from).is_some());
        assert!(cron_next_due("bogus", "UTC", from).is_none());
        assert!(parse_cron("61 * * * *").is_none());
    }

    #[tokio::test]
    async fn automation_create_pause_resume_update() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::open(dir.path()).await.unwrap();
        let mut record = record_at(String::new(), "");
        record.chat_id = "chat-auto".to_string();
        let created = store
            .create_automation(
                record,
                &json!({"type": "every", "every": "1 hour"}),
                &json!({"type": "prompt", "prompt": "ping", "to": {"session": "chat-auto"}}),
            )
            .await
            .unwrap();
        assert!(created.id.starts_with("aut_"));
        assert_eq!(created.run_count, 0);
        let info = record_json(&created);
        assert_eq!(info["status"], "active");
        assert_eq!(info["trigger"]["type"], "every");
        assert!(info["nextDueAt"].is_number());

        let paused = store.pause(&created.id).await.unwrap().unwrap();
        assert_eq!(paused.status, "paused");
        let resumed = store.resume(&created.id).await.unwrap().unwrap();
        assert_eq!(resumed.status, "scheduled");

        // Update trigger to cron; next due recomputes.
        let updated = store
            .update(
                &created.id,
                None,
                Some(&json!({"type": "every", "every": "30 minutes"})),
                None,
                None,
                None,
                None,
                false,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.trigger()["every"], "30 minutes");

        // Expires-before-first-run rejected on create.
        let mut record2 = record_at(String::new(), "");
        record2.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        assert!(
            store
                .create_automation(
                    record2,
                    &json!({"type": "every", "every": "1 hour"}),
                    &json!({"type": "prompt", "prompt": "x"}),
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn event_trigger_validates_fields_and_args() {
        // Field validation still runs first.
        let missing = validate_trigger(&json!({"type": "event", "server": "srv"})).unwrap_err();
        assert!(
            missing.contains("event trigger requires `event`"),
            "{missing}"
        );
        let bad_args = validate_trigger(
            &json!({"type": "event", "server": "srv", "event": "push", "args": 3}),
        )
        .unwrap_err();
        assert!(bad_args.contains("`args` must be an object"), "{bad_args}");
        validate_trigger(&json!({
            "type": "event", "server": "srv", "event": "push", "args": {"room": "a"}
        }))
        .unwrap();
    }

    #[tokio::test]
    async fn event_automation_lifecycle_stays_scheduled() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::open(dir.path()).await.unwrap();
        let record = record_at(String::new(), "");
        let created = store
            .create_automation(
                record,
                &json!({"type": "event", "server": "srv", "event": "push", "args": {"room": "a"}}),
                &json!({"type": "prompt", "prompt": "ping"}),
            )
            .await
            .unwrap();
        // No due slot; the watch reconcile owns the row.
        assert_eq!(created.status, "scheduled");
        assert_eq!(created.next_run_at, "");
        assert_eq!(store.active_event_automations().await.unwrap().len(), 1);
        // A settled event run advances the cursor, never completes.
        store
            .settle_run_event(
                &created,
                "fired",
                None,
                false,
                None,
                json!({"agent": "build", "cursor": "c1"}).to_string(),
            )
            .await
            .unwrap();
        let after = store.get(&created.id).await.unwrap().unwrap();
        assert_eq!(after.status, "scheduled");
        assert_eq!(after.run_count, 1);
        let position: Value =
            serde_json::from_str(after.event_position_json.as_deref().unwrap()).unwrap();
        assert_eq!(position["cursor"], "c1");
        // Driven by the timer due query? No: event rows are excluded
        // from active watches only while retry is in the future.
        store
            .settle_watch(
                &created.id,
                "disabled",
                Some(Some((Utc::now() + chrono::Duration::hours(1)).to_rfc3339())),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(store.active_event_automations().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn event_trigger_update_resets_position() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScheduleStore::open(dir.path()).await.unwrap();
        let record = record_at(String::new(), "");
        let created = store
            .create_automation(
                record,
                &json!({"type": "every", "every": "1 hour"}),
                &json!({"type": "prompt", "prompt": "ping"}),
            )
            .await
            .unwrap();
        let updated = store
            .update(
                &created.id,
                None,
                Some(&json!({"type": "event", "server": "srv", "event": "push"})),
                None,
                None,
                None,
                None,
                false,
                Some("build"),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, "scheduled");
        assert_eq!(updated.trigger()["type"], "event");
        let position: Value =
            serde_json::from_str(updated.event_position_json.as_deref().unwrap()).unwrap();
        assert_eq!(position["agent"], "build");
        assert_eq!(position["cursor"], Value::Null);
        // Same-trigger update keeps the position.
        store
            .set_event_position(
                &created.id,
                &json!({"agent": "build", "cursor": "c9"}).to_string(),
            )
            .await
            .unwrap();
        let updated = store
            .update(
                &created.id,
                None,
                Some(&json!({"type": "event", "server": "srv", "event": "push"})),
                None,
                None,
                None,
                None,
                false,
                Some("other"),
            )
            .await
            .unwrap()
            .unwrap();
        let position: Value =
            serde_json::from_str(updated.event_position_json.as_deref().unwrap()).unwrap();
        assert_eq!(position["cursor"], "c9");
    }
}
