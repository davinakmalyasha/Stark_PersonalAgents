use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use thiserror::Error;
use uuid::Uuid;

mod agents;
mod artifacts;
mod blob_store;
mod canvas;
pub mod console_access;
pub mod console_artifacts;
pub mod env_secrets;
mod groups;
mod inbox;
mod instructions;
mod jobs;
mod machines;
mod migrate;
mod permission_saved;
pub mod rollout;
mod schedules;
mod session_search;
pub mod shells;
pub mod spaces;
pub mod websearch;
mod workspaces;
pub use agents::{AgentRecord, AgentStore};
pub use artifacts::ArtifactRecord;
pub use blob_store::{
    BlobData, BlobDelete, BlobInfo, LIST_DEFAULT_LIMIT, LIST_MAX_LIMIT, MAX_BLOB_BYTES, blob_hash,
    detect_media_type,
};
pub use canvas::CanvasStore;
pub use groups::{GroupStore, NewGroupMessage};
pub use inbox::InboxRecord;
pub use instructions::{
    INSTRUCTION_ENTRY_MAX_BYTES, InstructionEntryRow, InstructionStateRow, apply_hash_delta,
};
pub use jobs::{JobRecord, JobStore};
pub use machines::MachineRecord;
pub use permission_saved::{SavedPermission, new_permission_id, new_saved_permission_id};
pub use schedules::{
    ScheduleRecord, ScheduleStore, parse_automation_time, parse_duration_ms,
    parse_time as parse_schedule_time, record_json as schedule_json, resolve_local_tz,
    validate_trigger,
};
pub use session_search::SessionHit;
pub use shells::{
    SHELL_DIR, SHELL_EXITED_LIMIT, SHELL_RETENTION_MS, ShellRecord, ShellStore, new_shell_id,
};
pub use workspaces::{
    DFD_FOLDER, DFD_WORKSPACE_ID, DFD_WORKSPACE_NAME, HARNESS_WORKSPACE_ID, HARNESS_WORKSPACE_NAME,
    PROJECTS_ROOT_TOKEN, WorkspaceRecord, WorkspaceRegistry, canonical_workspace_id,
    is_legacy_virtual_workspace_id, is_scratch_workspace_id, projects_root, rebase_record,
    resolve_record, safe_relative_path, validate_branch_name, validate_repo_url,
    validate_workspace_id,
};

/// Rebases `path` from `old_root` (lowercased, backslash-normalized) onto
/// `new_root`. Returns `None` when the path is outside the old root.
fn rebase_path(path: &str, old_root: &str, new_root: &Path) -> Option<String> {
    let candidate = path.trim().replace('/', "\\").to_lowercase();
    if candidate == old_root {
        return Some(new_root.to_string_lossy().to_string());
    }
    let rest = candidate.strip_prefix(old_root)?.trim_start_matches('\\');
    if rest.is_empty() {
        return Some(new_root.to_string_lossy().to_string());
    }
    // Use the original case for the relative segments; only the prefix match
    // is case-insensitive (Windows), the rest is copied verbatim.
    let offset = path.replace('/', "\\").len().saturating_sub(rest.len());
    let original_rest = &path.replace('/', "\\")[offset..];
    let mut out = new_root.to_path_buf();
    for part in original_rest.split('\\').filter(|part| !part.is_empty()) {
        out.push(part);
    }
    Some(out.to_string_lossy().to_string())
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid chat id: {0}")]
    InvalidChatId(String),
    #[error("rollout locked: {0}")]
    Locked(String),
    #[error("invalid state: {0}")]
    Invalid(String),
    #[error("saved permission not found: {0}")]
    SavedPermissionNotFound(String),
    #[error("saved permission conflict: {action} {resource}")]
    SavedPermissionConflict { action: String, resource: String },
}

/// One stored integration credential (upstream `Credential.Entry`).
#[derive(Clone, Debug)]
pub struct CredentialRecord {
    pub id: String,
    pub integration_id: String,
    pub label: String,
    pub active: bool,
    pub value: Value,
}

/// Bridge for upstream `credential.updated` / `credential.switched`
/// events (global feed): `(event type, integrationID, credentialID)`.
/// `credentialID` is `None` only for a switch to no active credential.
/// Registered by the server at startup; absent in tests/library use.
pub type CredentialEventHook = std::sync::Arc<dyn Fn(&str, &str, Option<&str>) + Send + Sync>;

static CREDENTIAL_EVENT_HOOK: std::sync::OnceLock<std::sync::Mutex<Option<CredentialEventHook>>> =
    std::sync::OnceLock::new();

pub fn set_credential_event_hook(hook: Option<CredentialEventHook>) {
    let slot = CREDENTIAL_EVENT_HOOK.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = hook;
}

pub(crate) fn emit_credential_event(
    event_type: &str,
    integration_id: &str,
    credential_id: Option<&str>,
) {
    let slot = CREDENTIAL_EVENT_HOOK.get_or_init(|| std::sync::Mutex::new(None));
    let hook = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(hook) = hook {
        hook(event_type, integration_id, credential_id);
    }
}

fn credential_record(row: &sqlx::sqlite::SqliteRow) -> Option<CredentialRecord> {
    use sqlx::Row as _;
    let text: String = row.try_get::<String, _>("value_json").ok()?;
    Some(CredentialRecord {
        id: row.try_get::<String, _>("id").ok()?,
        integration_id: row.try_get::<String, _>("integration_id").ok()?,
        label: row.try_get::<String, _>("label").unwrap_or_default(),
        active: row.try_get::<i64, _>("active").unwrap_or(0) != 0,
        value: serde_json::from_str(&text).ok()?,
    })
}

#[derive(Debug, Clone)]
pub struct StoredMessage {
    pub role: String,
    pub content: String,
}

/// Consistent snapshot of a standalone SQLite database (schedules, group
/// state, or any other store without an exposed pool). Uses `VACUUM INTO` so
/// the copy is valid even while the source is live.
/// Shared SQLite tuning for every harness database: WAL + busy timeout for
/// concurrency, NORMAL synchronous (all WAL mode needs), mmap disabled so a
/// large DB file is never mapped into the process address space, a 64MB
/// page-cache cap, and in-memory temp tables. Applied per connection via
/// `pragma()`, so every pooled connection inherits it.
pub fn sqlite_options(db_path: &Path, create: bool) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(create)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .pragma("mmap_size", "0")
        .pragma("cache_size", "-64000")
        .pragma("temp_store", "MEMORY")
}

/// Starts a write transaction with an immediate write lock.
///
/// A deferred transaction that reads first can fail with `SQLITE_BUSY` when it
/// later tries to upgrade to a writer, and `busy_timeout` does not retry that
/// snapshot conflict. `BEGIN IMMEDIATE` takes the write lock up front. Only
/// acquiring the transaction is retried: once a commit has been attempted its
/// outcome is unknown, and retrying could apply the transaction twice.
pub async fn begin_immediate(
    pool: &SqlitePool,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, StoreError> {
    // Match SQLite's own bounded retry shape: one initial attempt plus two
    // short retries. `busy_timeout` on the connection handles ordinary lock
    // waits; these retries cover snapshot conflicts that return immediately.
    let mut delays = [Duration::from_millis(100), Duration::from_millis(200)].into_iter();
    loop {
        match pool.begin_with("BEGIN IMMEDIATE").await {
            Ok(transaction) => return Ok(transaction),
            Err(error) => {
                if sqlite_is_busy(&error)
                    && let Some(delay) = delays.next()
                {
                    tokio::time::sleep(delay).await;
                    continue;
                }
                return Err(error.into());
            }
        }
    }
}

/// SQLite reports extended result codes (for example 517 for
/// `SQLITE_BUSY_SNAPSHOT`). The primary code is the low byte. Message matching
/// is a fallback for wrappers that do not expose a numeric code.
fn sqlite_is_busy(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(database) = error else {
        return false;
    };
    if let Some(code) = database.code()
        && sqlite_code_is_busy(code.trim())
    {
        return true;
    }
    let message = database.message().to_ascii_lowercase();
    message.contains("database is locked") || message.contains("database table is locked")
}

fn sqlite_code_is_busy(code: &str) -> bool {
    if let Ok(code) = code.parse::<i32>()
        && matches!(code & 0xff, 5 | 6)
    {
        return true;
    }
    code.eq_ignore_ascii_case("SQLITE_BUSY") || code.eq_ignore_ascii_case("SQLITE_LOCKED")
}

pub async fn vacuum_sqlite(src: &Path, dest: &Path) -> Result<(), StoreError> {
    if !src.is_file() {
        return Err(StoreError::Invalid(format!(
            "database not found: {}",
            src.display()
        )));
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_file(dest).await;
    let options = crate::sqlite_options(src, false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let dest_text = dest.to_string_lossy().replace('\'', "''");
    let sql = format!("VACUUM INTO '{dest_text}'");
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
        .execute(&pool)
        .await;
    pool.close().await;
    result?;
    Ok(())
}

/// Ordered schema changes after the version-1 baseline created by `init`.
/// Keep each statement idempotent; `migrate::apply` wraps the whole entry in
/// `BEGIN IMMEDIATE` and records its version atomically.
const CHAT_MIGRATIONS: &[migrate::Migration] = &[migrate::Migration {
    version: 2,
    name: "rollout_recency_index",
    statements: &["CREATE INDEX IF NOT EXISTS idx_rollouts_updated ON rollouts(updated_at)"],
    columns: &[],
}];

/// (normalized reasoning prefix, took_ms) for each reasoning item in a
/// rollout, in order. The boundary is the turn start or the preceding tool
/// output; the reasoning line's timestamp is its completion.
fn reasoning_timings(lines: &[crate::rollout::RolloutLine]) -> Vec<(String, u64)> {
    use crate::rollout::{EventMsgPayload, ResponseItemPayload, RolloutItem};
    let millis = |stamp: &str| {
        chrono::DateTime::parse_from_rfc3339(stamp)
            .ok()
            .map(|value| value.timestamp_millis())
    };
    let mut boundary = None;
    let mut out = Vec::new();
    for line in lines {
        match &line.item {
            RolloutItem::EventMsg {
                payload: EventMsgPayload::TurnStarted { .. },
            } => boundary = millis(&line.timestamp),
            RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::Reasoning {
                        summary, content, ..
                    },
                ..
            } => {
                let text = content
                    .clone()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| {
                        summary
                            .iter()
                            .map(|part| part.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    });
                let completed = millis(&line.timestamp);
                if let (Some(start), Some(end), false) =
                    (boundary, completed, text.trim().is_empty())
                {
                    out.push((reasoning_prefix(&text), (end - start).max(0) as u64));
                }
                boundary = completed;
            }
            RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::FunctionCall { .. }
                    | ResponseItemPayload::FunctionCallOutput { .. }
                    | ResponseItemPayload::Message { .. },
                ..
            } => boundary = millis(&line.timestamp),
            RolloutItem::EventMsg {
                payload: EventMsgPayload::TurnComplete { .. } | EventMsgPayload::TurnAborted { .. },
            } => boundary = millis(&line.timestamp),
            _ => {}
        }
    }
    out
}

fn reasoning_prefix(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .take(96)
        .collect()
}

/// The next rollout reasoning item matching `body`, or the next in order when
/// the text was normalized differently by the projection.
fn match_timing(timings: &[(String, u64)], cursor: usize, body: &str) -> usize {
    let target = reasoning_prefix(body);
    for (index, timing) in timings.iter().enumerate().skip(cursor) {
        let candidate = &timing.0;
        if !target.is_empty() && (candidate.starts_with(&target) || target.starts_with(candidate)) {
            return index;
        }
    }
    cursor.min(timings.len().saturating_sub(1))
}

fn metadata_value_missing(metadata: &serde_json::Map<String, Value>, key: &str) -> bool {
    match metadata.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(values)) => values.is_empty(),
        Some(Value::Object(values)) => values.is_empty(),
        _ => false,
    }
}

/// Duplicate trace rows for one agent turn are written in stages: a
/// reasoning-only projection, a duration/timeline row, and finally a
/// usage-only row. The UI dedupes them by content, so keep every useful
/// metadata field from the dropped row instead of losing the reasoning.
fn merge_trace_metadata(previous: &Value, current: &mut Value) {
    let Some(previous) = previous.get("metadata").and_then(Value::as_object) else {
        return;
    };
    if current.get("metadata").is_none() {
        current["metadata"] = Value::Object(serde_json::Map::new());
    }
    let Some(metadata) = current.get_mut("metadata").and_then(Value::as_object_mut) else {
        return;
    };
    for (key, value) in previous {
        match key.as_str() {
            "thinking" | "duration" => {
                if metadata_value_missing(metadata, key) {
                    metadata.insert(key.clone(), value.clone());
                }
            }
            "liveTimeline" => {
                let previous_len = value.as_array().map_or(0, Vec::len);
                let current_len = metadata
                    .get(key)
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if current_len == 0 || previous_len > current_len {
                    metadata.insert(key.clone(), value.clone());
                }
            }
            "steps" | "usage" | "artifacts" => {
                if metadata_value_missing(metadata, key) {
                    metadata.insert(key.clone(), value.clone());
                }
            }
            "isTrace" | "stopped" => {
                if value.as_bool() == Some(true) {
                    metadata.insert(key.clone(), Value::Bool(true));
                } else if !metadata.contains_key(key) {
                    metadata.insert(key.clone(), value.clone());
                }
            }
            _ => {
                if !metadata.contains_key(key) {
                    metadata.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct ChatStore {
    pool: SqlitePool,
    harness_root: PathBuf,
    jobs: JobStore,
}

/// Outcome of merging a cloud chat snapshot into an existing local chat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatMergeReport {
    pub inserted: usize,
    pub updated: usize,
    pub skipped: usize,
    pub conflicts: usize,
}

/// True when `path` is a structurally sound SQLite database. A crashed
/// `VACUUM INTO` can leave a file with a valid header but missing pages;
/// `PRAGMA quick_check(1)` catches that before the snapshot is trusted.
async fn sqlite_snapshot_is_intact(path: &Path) -> bool {
    use sqlx::Connection;

    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    let Ok(mut connection) = sqlx::SqliteConnection::connect_with(&options).await else {
        return false;
    };
    let result: Result<String, _> = sqlx::query_scalar("PRAGMA quick_check(1)")
        .fetch_one(&mut connection)
        .await;
    let _ = connection.close().await;
    result.is_ok_and(|value| value.eq_ignore_ascii_case("ok"))
}

/// Keep the newest 7 `chats-YYYYMMDD.db` snapshots. Runs after a fresh backup
/// and after a same-day skip, so a long-lived install never accumulates.
async fn prune_backups(dir: &Path) -> Result<(), StoreError> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    let mut snaps: Vec<PathBuf> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("chats-") && name.ends_with(".db"))
        {
            snaps.push(path);
        }
    }
    snaps.sort();
    while snaps.len() > 7 {
        if let Some(oldest) = snaps.first().cloned() {
            let _ = tokio::fs::remove_file(&oldest).await;
            snaps.remove(0);
        } else {
            break;
        }
    }
    Ok(())
}

impl ChatStore {
    pub async fn open(harness_root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let harness_root = harness_root.into();
        let db_path = harness_root.join(".deep_agents").join("chats.db");
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let options = crate::sqlite_options(&db_path, true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        let jobs = JobStore::open(&harness_root).await?;
        jobs.fail_stale().await?;
        let store = Self {
            pool,
            harness_root,
            jobs,
        };
        store.init().await?;
        Ok(store)
    }

    pub fn harness_root(&self) -> &Path {
        &self.harness_root
    }

    pub fn jobs(&self) -> &JobStore {
        &self.jobs
    }

    /// Checkpoints WAL and closes every pooled connection owned by this store.
    /// Call after active runs have stopped so shutdown does not race a writer.
    pub async fn close(&self) {
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await;
        self.pool.close().await;
        self.jobs.close().await;
    }

    async fn init(&self) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS chats (
                id TEXT PRIMARY KEY,
                workspace_id TEXT,
                workspace_path TEXT,
                title TEXT,
                model TEXT,
                created_at TEXT,
                updated_at TEXT,
                message_count INTEGER DEFAULT 0,
                mode TEXT DEFAULT 'build',
                pinned INTEGER DEFAULT 0,
                tasks_json TEXT
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        migrate::ensure_column(&self.pool, "chats", "parent_chat_id", "TEXT").await?;
        migrate::ensure_column(&self.pool, "chats", "parent_workspace_id", "TEXT").await?;
        migrate::ensure_column(&self.pool, "chats", "token_usage_json", "TEXT").await?;
        // The resolved agent key, so a custom agent survives every follow-up
        // turn instead of being re-derived from the workspace path.
        migrate::ensure_column(&self.pool, "chats", "agent_key", "TEXT").await?;
        // Hash of the agent definition used for the last run. A later run with
        // the same key but a different hash reports `agent_changed`.
        migrate::ensure_column(&self.pool, "chats", "agent_hash", "TEXT").await?;
        // Session view watermark (upstream `time.viewed`, epoch ms as text).
        migrate::ensure_column(&self.pool, "chats", "viewed_at", "TEXT").await?;
        // Staged session revert `{messageID, snapshot, files}` (upstream
        // `Session.Info.revert`); internal staging blobs live with the
        // checkpoint snapshots.
        migrate::ensure_column(&self.pool, "chats", "revert_json", "TEXT").await?;
        // Upstream Session.Info mutable fields (session.update).
        migrate::ensure_column(&self.pool, "chats", "archived_at", "TEXT").await?;
        migrate::ensure_column(&self.pool, "chats", "metadata_json", "TEXT").await?;
        migrate::ensure_column(&self.pool, "chats", "permissions_json", "TEXT").await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS workspace_agent_bindings (
                workspace_path TEXT PRIMARY KEY,
                agent_key TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS audit_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                chat_id TEXT,
                run_id TEXT,
                kind TEXT NOT NULL,
                subject TEXT,
                workspace_path TEXT,
                detail_json TEXT
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_events(ts)")
            .execute(&self.pool)
            .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_audit_kind ON audit_events(kind)")
            .execute(&self.pool)
            .await?;
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(90))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("DELETE FROM audit_events WHERE ts < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                chat_id TEXT,
                role TEXT,
                content TEXT,
                timestamp TEXT,
                is_trace INTEGER DEFAULT 0,
                metadata_json TEXT,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_id, timestamp)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS chat_inbox (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'prompt',
                delivery TEXT NOT NULL DEFAULT 'steer',
                status TEXT NOT NULL DEFAULT 'queued',
                body TEXT NOT NULL,
                metadata_json TEXT,
                command_id TEXT,
                run_id TEXT,
                created_at TEXT NOT NULL,
                claimed_at TEXT,
                delivered_at TEXT
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_chat_inbox_pending ON chat_inbox(chat_id, status, created_at)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_chat_inbox_command ON chat_inbox(chat_id, command_id) WHERE command_id IS NOT NULL",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS execution_resume (
                chat_id TEXT PRIMARY KEY,
                turn_id TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS permission_saved (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                action TEXT NOT NULL,
                resource TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_permission_saved_unique ON permission_saved(project_id, action, resource)",
        )
        .execute(&self.pool)
        .await?;
        // Delivered/cancelled rows are evidence for dedupe and receipt checks,
        // not permanent history. Keep a bounded window so the table cannot
        // grow for the life of the harness.
        let inbox_cutoff =
            (Utc::now() - chrono::Duration::days(30)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let _ = sqlx::query(
            "DELETE FROM chat_inbox WHERE status IN ('delivered', 'cancelled') AND COALESCE(delivered_at, created_at) < ?",
        )
        .bind(inbox_cutoff)
        .execute(&self.pool)
        .await;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS agent_notes (
                id TEXT PRIMARY KEY,
                scope_type TEXT NOT NULL,
                scope_id TEXT NOT NULL,
                workspace_path TEXT DEFAULT '',
                title TEXT DEFAULT '',
                body TEXT DEFAULT '',
                todos_json TEXT DEFAULT '[]',
                created_by TEXT DEFAULT 'orchestrator',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS rollouts (
                chat_id TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                last_ordinal INTEGER NOT NULL DEFAULT 0,
                parent_chat_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        instructions::ensure_instruction_tables(&self.pool).await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_agent_notes_scope ON agent_notes(scope_type, scope_id)",
        )
        .execute(&self.pool)
        .await?;
        // One-time cleanup: internal wake prompts were briefly persisted as
        // user messages ([AGENT/GROUP/DELEGATION RESULT]). They read as if
        // the user typed them, so delete them and repair message counts.
        // Idempotent: a no-op once the rows are gone.
        let _ = sqlx::query(
            "DELETE FROM messages WHERE role = 'user' AND (content LIKE '[AGENT RESULT]%' OR content LIKE '[GROUP RESULT]%' OR content LIKE '[DELEGATION RESULT]%')",
        )
        .execute(&self.pool)
        .await;
        let _ = sqlx::query(
            "UPDATE chats SET message_count = (SELECT COUNT(*) FROM messages WHERE messages.chat_id = chats.id) WHERE EXISTS (SELECT 1 FROM messages WHERE messages.chat_id = chats.id)",
        )
        .execute(&self.pool)
        .await;
        migrate::baseline(&self.pool, "chats").await?;
        migrate::apply(&self.pool, "chats", CHAT_MIGRATIONS).await?;
        self.backfill_reasoning_timings().await?;
        self.migrate_legacy_workspaces().await?;
        Ok(())
    }

    /// One-time recovery of per-thought timing for rows written before the
    /// client persisted `ms`. The rollout JSONL is the canonical trace and
    /// still has each reasoning item's timestamp, so this fills the existing
    /// `liveTimeline` reasoning segments without inventing a duration.
    async fn backfill_reasoning_timings(&self) -> Result<(), StoreError> {
        const VERSION: i64 = 3;
        let applied: Option<i64> = sqlx::query_scalar(
            "SELECT version FROM _stark_migrations WHERE namespace = 'chats' AND version = ?",
        )
        .bind(VERSION)
        .fetch_optional(&self.pool)
        .await?;
        if applied.is_some() {
            return Ok(());
        }
        let rollouts = sqlx::query("SELECT chat_id, path FROM rollouts")
            .fetch_all(&self.pool)
            .await?;
        for rollout in rollouts {
            let chat_id: String = rollout.try_get("chat_id").unwrap_or_default();
            let path: String = rollout.try_get("path").unwrap_or_default();
            if chat_id.is_empty() || path.is_empty() {
                continue;
            }
            let lines = crate::rollout::read_rollout(&self.harness_root.join(path));
            let timings = reasoning_timings(&lines);
            if timings.is_empty() {
                continue;
            }
            let messages = sqlx::query(
                "SELECT id, metadata_json FROM messages WHERE chat_id = ? AND metadata_json IS NOT NULL ORDER BY timestamp ASC, rowid ASC",
            )
            .bind(&chat_id)
            .fetch_all(&self.pool)
            .await?;
            let mut cursor = 0usize;
            for message in messages {
                let id: String = message.try_get("id").unwrap_or_default();
                let text: String = message.try_get("metadata_json").unwrap_or_default();
                let Ok(mut metadata) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let Some(timeline) = metadata
                    .get_mut("liveTimeline")
                    .and_then(Value::as_array_mut)
                else {
                    continue;
                };
                let mut changed = false;
                for segment in timeline {
                    if segment.get("type").and_then(Value::as_str) != Some("reasoning") {
                        continue;
                    }
                    let Some(body) = segment.get("text").and_then(Value::as_str) else {
                        continue;
                    };
                    if cursor >= timings.len() {
                        break;
                    }
                    let index = match_timing(&timings, cursor, body);
                    cursor = index + 1;
                    if segment.get("ms").is_none() {
                        segment["ms"] = json!(timings[index].1);
                        changed = true;
                    }
                }
                if changed {
                    let _ = sqlx::query("UPDATE messages SET metadata_json = ? WHERE id = ?")
                        .bind(metadata.to_string())
                        .bind(&id)
                        .execute(&self.pool)
                        .await;
                }
            }
        }
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO _stark_migrations (namespace, version, name, applied_at) VALUES ('chats', ?, 'reasoning_timings', ?)",
        )
        .bind(VERSION)
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await;
        Ok(())
    }

    /// One-time (and idempotent) move from the legacy virtual workspaces
    /// (`_general`/`_personal`/`_house`/`_dfd`) to canonical registered
    /// projects. Runs on every open: once no legacy rows remain each update
    /// is a no-op, which also covers legacy data arriving later via import.
    /// When legacy chats exist the database is backed up first.
    async fn migrate_legacy_workspaces(&self) -> Result<(), StoreError> {
        let registry = WorkspaceRegistry::new(&self.harness_root);
        let superseded = registry
            .ensure_canonical_projects()
            .map_err(StoreError::Invalid)?;
        let mut mapping: Vec<(String, String)> = vec![
            ("_general".to_string(), HARNESS_WORKSPACE_ID.to_string()),
            ("_personal".to_string(), HARNESS_WORKSPACE_ID.to_string()),
            ("_house".to_string(), HARNESS_WORKSPACE_ID.to_string()),
            ("_dfd".to_string(), DFD_WORKSPACE_ID.to_string()),
        ];
        for (old, new) in superseded {
            if !old.is_empty() && old != new && !mapping.iter().any(|(source, _)| source == &old) {
                mapping.push((old, new));
            }
        }

        let mut legacy_chats: i64 = 0;
        for (source, _) in &mapping {
            legacy_chats +=
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chats WHERE workspace_id = ?")
                    .bind(source)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap_or(0);
        }
        if legacy_chats > 0 {
            let stamp = Utc::now().format("%Y%m%d%H%M%S").to_string();
            let dest = self
                .harness_root
                .join(".deep_agents")
                .join("backups")
                .join(format!("pre-workspace-migration-{stamp}.db"));
            vacuum_sqlite(
                &self.harness_root.join(".deep_agents").join("chats.db"),
                &dest,
            )
            .await?;
        }

        // Directories first: a crash mid-migration re-runs harmlessly
        // because every move tolerates an already-moved source.
        self.move_legacy_dirs(&mapping)?;

        let has_agents = table_exists(&self.pool, "agents").await;
        let has_stage1 = table_exists(&self.pool, "memory_stage1").await;
        let has_entries = table_exists(&self.pool, "memory_entries").await;
        let has_summary = table_exists(&self.pool, "memory_summary").await;
        for (source, target) in &mapping {
            sqlx::query("UPDATE chats SET workspace_id = ? WHERE workspace_id = ?")
                .bind(target)
                .bind(source)
                .execute(&self.pool)
                .await?;
            sqlx::query("UPDATE chats SET parent_workspace_id = ? WHERE parent_workspace_id = ?")
                .bind(target)
                .bind(source)
                .execute(&self.pool)
                .await?;
            sqlx::query(
                "UPDATE agent_notes SET scope_id = ? WHERE scope_type = 'workspace' AND scope_id = ?",
            )
            .bind(target)
            .bind(source)
            .execute(&self.pool)
            .await?;
            // Queued inbox prompts carry their workspace in metadata.
            sqlx::query(
                "UPDATE chat_inbox SET metadata_json = REPLACE(metadata_json, ?, ?) WHERE metadata_json LIKE ?",
            )
            .bind(format!("\"{source}\""))
            .bind(format!("\"{target}\""))
            .bind(format!("%\"{source}\"%"))
            .execute(&self.pool)
            .await?;
            if has_agents {
                sqlx::query("UPDATE agents SET workspace_id = ? WHERE workspace_id = ?")
                    .bind(target)
                    .bind(source)
                    .execute(&self.pool)
                    .await?;
            }
            if has_stage1 {
                sqlx::query("UPDATE memory_stage1 SET workspace_id = ? WHERE workspace_id = ?")
                    .bind(target)
                    .bind(source)
                    .execute(&self.pool)
                    .await?;
            }
            if has_entries {
                // The (workspace, topic, text) unique index would collide
                // when two legacy rooms merge into the harness; drop the
                // incoming duplicates (the target row already says it).
                sqlx::query(
                    "DELETE FROM memory_entries WHERE workspace_id = ? AND EXISTS (SELECT 1 FROM memory_entries e WHERE e.workspace_id = ? AND e.topic = memory_entries.topic AND e.text = memory_entries.text)",
                )
                .bind(source)
                .bind(target)
                .execute(&self.pool)
                .await?;
                sqlx::query("UPDATE memory_entries SET workspace_id = ? WHERE workspace_id = ?")
                    .bind(target)
                    .bind(source)
                    .execute(&self.pool)
                    .await?;
            }
            if has_summary {
                let target_exists: Option<String> = sqlx::query_scalar(
                    "SELECT workspace_id FROM memory_summary WHERE workspace_id = ?",
                )
                .bind(target)
                .fetch_optional(&self.pool)
                .await?;
                if target_exists.is_some() {
                    // Consolidated summary is rebuilt from merged entries.
                    sqlx::query("DELETE FROM memory_summary WHERE workspace_id = ?")
                        .bind(source)
                        .execute(&self.pool)
                        .await?;
                } else {
                    sqlx::query(
                        "UPDATE memory_summary SET workspace_id = ? WHERE workspace_id = ?",
                    )
                    .bind(target)
                    .bind(source)
                    .execute(&self.pool)
                    .await?;
                }
            }
        }

        // Chat rows written against the virtual rooms carry the legacy
        // token (or folder name) as their path; point them at the real
        // folder of the canonical project.
        let harness_text = self.harness_root.to_string_lossy().to_string();
        sqlx::query(
            "UPDATE chats SET workspace_path = ? WHERE workspace_id = ? AND workspace_path IN ('_general', '_personal', '_house')",
        )
        .bind(&harness_text)
        .bind(HARNESS_WORKSPACE_ID)
        .execute(&self.pool)
        .await?;
        let dfd_text = self
            .harness_root
            .join(DFD_FOLDER)
            .to_string_lossy()
            .to_string();
        sqlx::query(
            "UPDATE chats SET workspace_path = ? WHERE workspace_id = ? AND workspace_path = '_dfd'",
        )
        .bind(&dfd_text)
        .bind(DFD_WORKSPACE_ID)
        .execute(&self.pool)
        .await?;

        self.migrate_schedules_db(&mapping).await?;
        Ok(())
    }

    fn move_legacy_dirs(&self, mapping: &[(String, String)]) -> Result<(), StoreError> {
        let deep = self.harness_root.join(".deep_agents");
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (kind, legacy, target) in [
            ("general", "_general", HARNESS_WORKSPACE_ID),
            ("personal", "_personal", HARNESS_WORKSPACE_ID),
            ("house", "_house", HARNESS_WORKSPACE_ID),
            ("dfd", "_dfd", DFD_WORKSPACE_ID),
        ] {
            moves.push((
                deep.join("sessions").join(kind).join(legacy),
                deep.join("sessions").join("project").join(target),
            ));
        }
        for (source, target) in mapping {
            moves.push((
                deep.join("sessions").join("project").join(source),
                deep.join("sessions").join("project").join(target),
            ));
            moves.push((
                deep.join("uploads").join(source),
                deep.join("uploads").join(target),
            ));
        }
        for (source, target) in &moves {
            if source != target {
                move_workspace_dir(source, target)?;
            }
        }
        Ok(())
    }

    async fn migrate_schedules_db(&self, mapping: &[(String, String)]) -> Result<(), StoreError> {
        let path = self.harness_root.join(".deep_agents").join("schedules.db");
        if !path.is_file() {
            return Ok(());
        }
        let options = crate::sqlite_options(&path, false);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        if table_exists(&pool, "orchestrator_schedules").await {
            for (source, target) in mapping {
                sqlx::query(
                    "UPDATE orchestrator_schedules SET workspace_id = ? WHERE workspace_id = ?",
                )
                .bind(target)
                .bind(source)
                .execute(&pool)
                .await?;
            }
        }
        pool.close().await;
        Ok(())
    }

    pub async fn record_rollout(
        &self,
        chat_id: &str,
        path: &str,
        last_ordinal: i64,
        parent_chat_id: Option<&str>,
    ) -> Result<(), StoreError> {
        validate_chat_id(chat_id)?;
        let now = now_iso();
        sqlx::query(
            r#"
            INSERT INTO rollouts (chat_id, path, last_ordinal, parent_chat_id, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(chat_id) DO UPDATE SET
                path = excluded.path,
                last_ordinal = excluded.last_ordinal,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(chat_id)
        .bind(path)
        .bind(last_ordinal)
        .bind(parent_chat_id)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn rollout_info(&self, chat_id: &str) -> Result<Option<Value>, StoreError> {
        validate_chat_id(chat_id)?;
        let row = sqlx::query("SELECT chat_id, path, last_ordinal FROM rollouts WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| {
            json!({
                "chat_id": row.get::<String, _>("chat_id"),
                "path": row.get::<String, _>("path"),
                "last_ordinal": row.get::<i64, _>("last_ordinal"),
            })
        }))
    }

    pub fn workspace_id_for_path(&self, workspace_path: &str) -> String {
        let path = workspace_path.trim();
        if path.is_empty() || is_legacy_virtual_workspace_id(path) {
            return canonical_workspace_id(path);
        }
        let registry = WorkspaceRegistry::new(&self.harness_root);
        if let Some(id) = registry.scratch_project_id(path) {
            let _ = registry.ensure_scratch_project(path);
            return id;
        }
        registry
            .find_by_path(path)
            .map(|workspace| workspace.id)
            .unwrap_or_else(|| path.to_string())
    }

    /// Cache/routing affinity for a chat: a child shares its parent's id,
    /// because provider prompt caches are keyed by conversation family.
    pub async fn chat_affinity(&self, chat_id: &str) -> Result<String, StoreError> {
        let affinity = sqlx::query_scalar::<_, String>(
            "SELECT COALESCE(NULLIF(parent_chat_id, ''), id) FROM chats WHERE id = ?",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(affinity.unwrap_or_else(|| chat_id.to_string()))
    }

    /// Rewrites stored absolute workspace paths after data is moved to a new
    /// machine/root. Chat rows, queued canvas wakes and watches all carry a
    /// copy of the path, so a prefix sweep is required for imports to resolve.
    /// Returns the number of rows changed.
    pub async fn rebase_workspace_paths(
        &self,
        old_root: &Path,
        new_root: &Path,
    ) -> Result<u64, StoreError> {
        let old = old_root
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_lowercase();
        if old.is_empty() {
            return Ok(0);
        }
        let mut changed = 0u64;

        let rows = sqlx::query("SELECT id, workspace_path FROM chats")
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            let path: String = row.try_get("workspace_path").unwrap_or_default();
            let Some(replacement) = rebase_path(&path, &old, new_root) else {
                continue;
            };
            let id: String = row.try_get("id").unwrap_or_default();
            sqlx::query("UPDATE chats SET workspace_path = ? WHERE id = ?")
                .bind(&replacement)
                .bind(&id)
                .execute(&self.pool)
                .await?;
            changed += 1;
        }

        // Optional tables: present only when the canvas feature has run.
        for table in ["canvas_watches", "pending_wakes"] {
            let exists: Option<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_optional(&self.pool)
            .await?;
            if exists.is_none() {
                continue;
            }
            let select = format!("SELECT rowid, workspace_path FROM {table}");
            let rows = sqlx::query(sqlx::AssertSqlSafe(select))
                .fetch_all(&self.pool)
                .await?;
            for row in rows {
                let path: String = row.try_get("workspace_path").unwrap_or_default();
                let Some(replacement) = rebase_path(&path, &old, new_root) else {
                    continue;
                };
                let rowid: i64 = row.try_get("rowid").unwrap_or_default();
                let update = format!("UPDATE {table} SET workspace_path = ? WHERE rowid = ?");
                sqlx::query(sqlx::AssertSqlSafe(update))
                    .bind(&replacement)
                    .bind(rowid)
                    .execute(&self.pool)
                    .await?;
                changed += 1;
            }
        }
        Ok(changed)
    }

    /// Write a consistent snapshot of the database to `dest` (VACUUM INTO).
    /// Used by export so the zip never contains a half-written DB or WAL.
    pub async fn vacuum_into(&self, dest: &Path) -> Result<(), StoreError> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let _ = tokio::fs::remove_file(dest).await;
        let dest_text = dest.to_string_lossy().replace('\'', "''");
        let sql = format!("VACUUM INTO '{dest_text}'");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Daily `VACUUM INTO` snapshot of chats.db, keeping the newest 7.
    /// Runs on startup and once a day from the server loop. Best-effort:
    /// a failed backup never breaks the run.
    pub async fn backup_database(&self) -> Result<PathBuf, StoreError> {
        let dir = self.harness_root.join(".deep_agents").join("backups");
        tokio::fs::create_dir_all(&dir).await?;
        let date = chrono::Utc::now().format("%Y%m%d").to_string();
        let dest = dir.join(format!("chats-{date}.db"));
        // A restart must not delete and re-VACUUM a good snapshot from
        // earlier today. `quick_check` validates structure, so a truncated
        // file with a valid header is replaced instead of trusted.
        if sqlite_snapshot_is_intact(&dest).await {
            prune_backups(&dir).await?;
            return Ok(dest);
        }
        // VACUUM INTO fails if the destination exists; remove a partial file
        // first so the backup is always complete.
        let _ = tokio::fs::remove_file(&dest).await;
        let dest_text = dest.to_string_lossy().replace('\'', "''");
        // The path is generated, not user input (date-stamped filename under
        // our own backups dir); single quotes are escaped above. sqlx 0.9
        // requires an explicit opt-in for dynamic SQL.
        let sql = format!("VACUUM INTO '{dest_text}'");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&self.pool)
            .await?;
        prune_backups(&dir).await?;
        Ok(dest)
    }

    pub async fn chat_workspace_id(&self, chat_id: &str) -> Result<Option<String>, StoreError> {
        validate_chat_id(chat_id)?;
        let row = sqlx::query("SELECT workspace_id FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|row| {
            row.try_get::<Option<String>, _>("workspace_id")
                .ok()
                .flatten()
                .filter(|value| !value.trim().is_empty())
                .map(|value| canonical_workspace_id(&value))
        }))
    }

    pub async fn ensure_chat(
        &self,
        chat_id: &str,
        workspace_id: &str,
        workspace_path: &str,
        model: &str,
        prompt: &str,
    ) -> Result<(), StoreError> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        validate_chat_id(chat_id)?;
        let now = now_iso();
        let title = title_from(prompt);
        sqlx::query(
            r#"
            INSERT INTO chats
                (id, workspace_id, workspace_path, title, model, created_at, updated_at, message_count, mode)
            VALUES (?, ?, ?, ?, ?, ?, ?, 0, 'build')
            ON CONFLICT(id) DO UPDATE SET
                workspace_path = excluded.workspace_path,
                model = CASE
                    WHEN chats.model IS NULL OR trim(chats.model) = '' THEN excluded.model
                    ELSE chats.model
                END,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(chat_id)
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(title)
        .bind(model)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Persist the canonical agent key for a chat. Follow-up turns read this
    /// instead of re-deriving an agent from the workspace path.
    pub async fn set_chat_agent(&self, chat_id: &str, agent_key: &str) -> Result<(), StoreError> {
        self.set_chat_agent_with_hash(chat_id, agent_key, None)
            .await
    }

    /// Links a chat under a parent chat (session import with parentID).
    pub async fn set_parent_chat(
        &self,
        chat_id: &str,
        parent_chat_id: &str,
        parent_workspace_id: &str,
    ) -> Result<(), StoreError> {
        validate_chat_id(chat_id)?;
        sqlx::query(
            "UPDATE chats SET parent_chat_id = ?, parent_workspace_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(parent_chat_id)
        .bind(parent_workspace_id)
        .bind(now_iso())
        .bind(chat_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_chat_agent_with_hash(
        &self,
        chat_id: &str,
        agent_key: &str,
        agent_hash: Option<&str>,
    ) -> Result<(), StoreError> {
        validate_chat_id(chat_id)?;
        sqlx::query("UPDATE chats SET agent_key = ?, agent_hash = ?, updated_at = ? WHERE id = ?")
            .bind(agent_key.trim().to_ascii_lowercase())
            .bind(agent_hash.map(str::trim).filter(|hash| !hash.is_empty()))
            .bind(now_iso())
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn chat_agent_hash(&self, chat_id: &str) -> Result<Option<String>, StoreError> {
        validate_chat_id(chat_id)?;
        let hash: Option<String> = sqlx::query_scalar("SELECT agent_hash FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
        Ok(hash.filter(|hash| !hash.trim().is_empty()))
    }

    /// Explicit workspace → agent pin. Only written by the user-facing API;
    /// routing never persists a binding on its own.
    pub async fn set_workspace_agent_binding(
        &self,
        workspace_path: &str,
        agent_key: &str,
    ) -> Result<(), StoreError> {
        let workspace_path = workspace_path.trim();
        let agent_key = agent_key.trim().to_ascii_lowercase();
        if workspace_path.is_empty() || agent_key.is_empty() {
            return Err(StoreError::Invalid(
                "workspace path and agent key are required".to_string(),
            ));
        }
        sqlx::query(
            "INSERT INTO workspace_agent_bindings (workspace_path, agent_key, updated_at)
             VALUES (?, ?, ?)
             ON CONFLICT(workspace_path) DO UPDATE SET
               agent_key = excluded.agent_key,
               updated_at = excluded.updated_at",
        )
        .bind(workspace_path)
        .bind(&agent_key)
        .bind(now_iso())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_workspace_agent_binding(
        &self,
        workspace_path: &str,
    ) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM workspace_agent_bindings WHERE workspace_path = ?")
            .bind(workspace_path.trim())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn workspace_agent_binding(
        &self,
        workspace_path: &str,
    ) -> Result<Option<String>, StoreError> {
        let key: Option<String> = sqlx::query_scalar(
            "SELECT agent_key FROM workspace_agent_bindings WHERE workspace_path = ?",
        )
        .bind(workspace_path.trim())
        .fetch_optional(&self.pool)
        .await?;
        Ok(key.filter(|key| !key.trim().is_empty()))
    }

    /// Append a security/operations audit event. Callers treat this as
    /// best-effort; audit failures never block a run.
    pub async fn record_audit(
        &self,
        chat_id: Option<&str>,
        run_id: Option<&str>,
        kind: &str,
        subject: Option<&str>,
        workspace_path: Option<&str>,
        detail: &Value,
    ) -> Result<(), StoreError> {
        let kind = kind.trim();
        if kind.is_empty() {
            return Err(StoreError::Invalid("audit kind is required".to_string()));
        }
        sqlx::query(
            "INSERT INTO audit_events
             (ts, chat_id, run_id, kind, subject, workspace_path, detail_json)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(now_iso())
        .bind(chat_id)
        .bind(run_id)
        .bind(kind)
        .bind(subject)
        .bind(workspace_path)
        .bind(serde_json::to_string(detail).unwrap_or_else(|_| "null".to_string()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn audit_counts(&self) -> Result<Value, StoreError> {
        let rows = sqlx::query("SELECT kind, COUNT(*) AS n FROM audit_events GROUP BY kind")
            .fetch_all(&self.pool)
            .await?;
        let mut counts = serde_json::Map::new();
        for row in rows {
            let kind: String = row.try_get("kind")?;
            let count: i64 = row.try_get("n")?;
            counts.insert(kind, json!(count));
        }
        Ok(Value::Object(counts))
    }

    pub async fn list_audit(
        &self,
        limit: usize,
        kind: Option<&str>,
        chat_id: Option<&str>,
        since: Option<&str>,
    ) -> Result<Vec<Value>, StoreError> {
        let mut sql = String::from(
            "SELECT ts, chat_id, run_id, kind, subject, workspace_path, detail_json
             FROM audit_events WHERE 1 = 1",
        );
        if kind.is_some() {
            sql.push_str(" AND kind = ?");
        }
        if chat_id.is_some() {
            sql.push_str(" AND chat_id = ?");
        }
        if since.is_some() {
            sql.push_str(" AND ts >= ?");
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        // Only fixed clauses and `?` placeholders are appended; values are
        // bound, never interpolated.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(kind) = kind {
            query = query.bind(kind);
        }
        if let Some(chat_id) = chat_id {
            query = query.bind(chat_id);
        }
        if let Some(since) = since {
            query = query.bind(since);
        }
        query = query.bind(limit.clamp(1, 1_000) as i64);
        let rows = query.fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let detail = row
                    .try_get::<Option<String>, _>("detail_json")
                    .ok()
                    .flatten()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .unwrap_or(Value::Null);
                json!({
                    "ts": row.try_get::<String, _>("ts").ok(),
                    "chat_id": row.try_get::<Option<String>, _>("chat_id").ok().flatten(),
                    "run_id": row.try_get::<Option<String>, _>("run_id").ok().flatten(),
                    "kind": row.try_get::<String, _>("kind").ok(),
                    "subject": row.try_get::<Option<String>, _>("subject").ok().flatten(),
                    "workspace_path": row.try_get::<Option<String>, _>("workspace_path").ok().flatten(),
                    "detail": detail,
                })
            })
            .collect())
    }

    pub async fn append_message(
        &self,
        chat_id: &str,
        role: &str,
        content: &str,
        is_trace: bool,
    ) -> Result<String, StoreError> {
        self.append_message_with_metadata(chat_id, role, content, is_trace, None)
            .await
    }

    pub async fn append_message_with_metadata(
        &self,
        chat_id: &str,
        role: &str,
        content: &str,
        is_trace: bool,
        metadata: Option<&Value>,
    ) -> Result<String, StoreError> {
        validate_chat_id(chat_id)?;
        let id = Uuid::new_v4().to_string();
        let now = now_iso();
        let metadata_text = metadata
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let mut tx = begin_immediate(&self.pool).await?;
        sqlx::query(
            "INSERT INTO messages (id, chat_id, role, content, timestamp, is_trace, metadata_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(chat_id)
        .bind(role)
        .bind(content)
        .bind(&now)
        .bind(if is_trace { 1 } else { 0 })
        .bind(metadata_text)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE chats SET message_count = (SELECT COUNT(*) FROM messages WHERE chat_id = ?), updated_at = ? WHERE id = ?",
        )
        .bind(chat_id)
        .bind(&now)
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// One message by id, scoped to its chat. Used by the client's delivery
    /// receipt check (`GET /api/chats/{id}/messages/{message_id}`).
    pub async fn message(&self, chat_id: &str, id: &str) -> Result<Option<Value>, StoreError> {
        let row = sqlx::query(
            "SELECT id, chat_id, role, content, timestamp, is_trace, metadata_json FROM messages WHERE chat_id = ? AND id = ?",
        )
        .bind(chat_id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let metadata: String = row.try_get("metadata_json").unwrap_or_default();
        Ok(Some(json!({
            "id": row.get::<String, _>("id"),
            "chat_id": row.get::<String, _>("chat_id"),
            "role": row.get::<String, _>("role"),
            "content": row.get::<String, _>("content"),
            "timestamp": row.get::<String, _>("timestamp"),
            "is_trace": row.try_get::<i64, _>("is_trace").unwrap_or(0) != 0,
            "metadata": serde_json::from_str::<Value>(&metadata).unwrap_or_else(|_| json!({})),
        })))
    }

    pub async fn history(
        &self,
        chat_id: &str,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, StoreError> {
        let rows = sqlx::query(
            r#"
            SELECT role, content FROM (
                SELECT role, content, timestamp, rowid
                FROM messages
                WHERE chat_id = ? AND is_trace = 0
                    AND content NOT LIKE '[AGENT RESULT]%'
                    AND content NOT LIKE '[GROUP RESULT]%'
                    AND content NOT LIKE '[DELEGATION RESULT]%'
                ORDER BY timestamp DESC, rowid DESC
                LIMIT ?
            )
            ORDER BY timestamp ASC, rowid ASC
            "#,
        )
        .bind(chat_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| StoredMessage {
                role: row.get::<String, _>("role"),
                content: row.get::<String, _>("content"),
            })
            .collect())
    }

    pub async fn recent_user_prompts(&self, limit: usize) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT content FROM messages WHERE role = 'user' AND is_trace = 0 AND content NOT LIKE '[AGENT RESULT]%' AND content NOT LIKE '[GROUP RESULT]%' AND content NOT LIKE '[DELEGATION RESULT]%' ORDER BY rowid DESC LIMIT ?",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut prompts: Vec<String> = rows
            .into_iter()
            .map(|row| row.get::<String, _>("content"))
            .collect();
        prompts.reverse();
        Ok(prompts)
    }

    pub async fn list_notes(&self, scope_type: &str, scope_id: &str) -> Vec<Value> {
        let rows = sqlx::query(
            "SELECT id, scope_type, scope_id, workspace_path, title, body, todos_json, created_by, created_at, updated_at FROM agent_notes WHERE scope_type = ? AND scope_id = ? ORDER BY updated_at DESC",
        )
        .bind(scope_type)
        .bind(scope_id)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        rows.into_iter().map(note_row).collect()
    }

    pub async fn create_note(
        &self,
        scope_type: &str,
        scope_id: &str,
        title: &str,
        body: &str,
        todos: &Value,
    ) -> Result<Value, StoreError> {
        let id = format!("note-{}", &Uuid::new_v4().simple().to_string()[..10]);
        let now = now_iso();
        let title = if title.trim().is_empty() {
            "Note".to_string()
        } else {
            title.trim().to_string()
        };
        let todos = normalize_todos(todos);
        sqlx::query(
            "INSERT INTO agent_notes (id, scope_type, scope_id, workspace_path, title, body, todos_json, created_by, created_at, updated_at) VALUES (?, ?, ?, '', ?, ?, ?, 'user', ?, ?)",
        )
        .bind(&id)
        .bind(scope_type)
        .bind(scope_id)
        .bind(&title)
        .bind(body)
        .bind(todos.to_string())
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(json!({
            "id": id,
            "scopeType": scope_type,
            "scopeId": scope_id,
            "workspacePath": "",
            "title": title,
            "body": body,
            "todos": todos,
            "createdBy": "user",
            "createdAt": now,
            "updatedAt": now,
        }))
    }

    pub async fn update_note(
        &self,
        note_id: &str,
        title: Option<&str>,
        body: Option<&str>,
        todos: Option<&Value>,
    ) -> Result<Option<Value>, StoreError> {
        let existing = sqlx::query(
            "SELECT id, scope_type, scope_id, workspace_path, title, body, todos_json, created_by, created_at, updated_at FROM agent_notes WHERE id = ?",
        )
        .bind(note_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = existing else {
            return Ok(None);
        };
        let title = title
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| row.get::<String, _>("title"));
        let body = body
            .map(str::to_string)
            .unwrap_or_else(|| row.get::<String, _>("body"));
        let todos = todos.map(normalize_todos).unwrap_or_else(|| {
            serde_json::from_str(&row.get::<String, _>("todos_json")).unwrap_or_else(|_| json!([]))
        });
        let now = now_iso();
        sqlx::query("UPDATE agent_notes SET title = ?, body = ?, todos_json = ?, updated_at = ? WHERE id = ?")
            .bind(&title)
            .bind(&body)
            .bind(todos.to_string())
            .bind(&now)
            .bind(note_id)
            .execute(&self.pool)
            .await?;
        Ok(Some(json!({
            "id": note_id,
            "scopeType": row.get::<String, _>("scope_type"),
            "scopeId": row.get::<String, _>("scope_id"),
            "workspacePath": row.get::<String, _>("workspace_path"),
            "title": title,
            "body": body,
            "todos": todos,
            "createdBy": row.get::<String, _>("created_by"),
            "createdAt": row.get::<String, _>("created_at"),
            "updatedAt": now,
        })))
    }

    pub async fn delete_note(&self, note_id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM agent_notes WHERE id = ?")
            .bind(note_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn chat_stats(&self, workspace_id: &str) -> (i64, String) {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        let row = sqlx::query(
            "SELECT COUNT(*), COALESCE(MAX(updated_at), '') FROM chats WHERE workspace_id = ?",
        )
        .bind(workspace_id)
        .fetch_one(&self.pool)
        .await;
        match row {
            Ok(row) => (row.get::<i64, _>(0), row.get::<String, _>(1)),
            Err(_) => (0, String::new()),
        }
    }

    pub async fn list_chats(&self, workspace_id: &str) -> Vec<Value> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        let rows = sqlx::query(
            r#"
            SELECT c.id, c.title, c.model, c.created_at, c.updated_at, c.message_count,
                   c.parent_chat_id, c.parent_workspace_id,
                   (SELECT m.content FROM messages m WHERE m.chat_id = c.id AND m.role != 'system'
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_message,
                   (SELECT m.role FROM messages m WHERE m.chat_id = c.id AND m.role != 'system'
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_role,
                   (SELECT m.metadata_json FROM messages m WHERE m.chat_id = c.id AND m.role != 'system'
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_metadata,
                   (SELECT m.id FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_id,
                   (SELECT m.content FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_content,
                   (SELECT m.timestamp FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_timestamp,
                   (SELECT m.role FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_role,
                   (SELECT m.metadata_json FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_metadata,
                   (SELECT m.id FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_id,
                   (SELECT m.content FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_content,
                   (SELECT m.timestamp FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_timestamp,
                   (SELECT m.role FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_role,
                   (SELECT m.metadata_json FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_metadata
            FROM chats c
            WHERE c.workspace_id = ?
            ORDER BY c.updated_at DESC
            "#,
        )
        .bind(workspace_id)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();

        rows.into_iter()
            .map(|row| {
                let mut item = json!({
                    "id": row.get::<String, _>("id"),
                    "title": row.get::<String, _>("title"),
                    "messageCount": row.get::<i64, _>("message_count"),
                    "model": row.get::<String, _>("model"),
                    "createdAt": row.get::<String, _>("created_at"),
                    "updatedAt": row.get::<String, _>("updated_at"),
                });
                if let Some(parent) = row
                    .try_get::<Option<String>, _>("parent_chat_id")
                    .ok()
                    .flatten()
                {
                    item["parentChatId"] = Value::String(parent);
                }
                if let Some(parent) = row
                    .try_get::<Option<String>, _>("parent_workspace_id")
                    .ok()
                    .flatten()
                {
                    item["parentWorkspaceId"] = Value::String(parent);
                }
                if let Some(last) = row
                    .try_get::<Option<String>, _>("last_message")
                    .ok()
                    .flatten()
                {
                    let snippet: String = last.split_whitespace().collect::<Vec<_>>().join(" ");
                    item["lastMessage"] = Value::String(snippet.chars().take(180).collect());
                }
                if let Some(role) = row.try_get::<Option<String>, _>("last_role").ok().flatten() {
                    item["lastRole"] = Value::String(display_role(&role));
                }
                if let Some(raw) = row
                    .try_get::<Option<String>, _>("last_metadata")
                    .ok()
                    .flatten()
                    && let Ok(metadata) = serde_json::from_str::<Value>(&raw)
                    && let Some(kind) = metadata.get("kind").and_then(Value::as_str)
                {
                    item["lastKind"] = Value::String(kind.to_string());
                }
                if let Some(archived) = row
                    .try_get::<Option<String>, _>("archived_at")
                    .ok()
                    .flatten()
                    .filter(|text| !text.trim().is_empty())
                {
                    item["archivedAt"] = Value::String(archived);
                }
                for (column, key) in [
                    ("metadata_json", "metadata"),
                    ("permissions_json", "permissions"),
                ] {
                    if let Some(raw) = row
                        .try_get::<Option<String>, _>(column)
                        .ok()
                        .flatten()
                        .filter(|text| !text.trim().is_empty())
                        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
                    {
                        item[key] = parsed;
                    }
                }
                if let Some(message) = preview_from_row(
                    &row,
                    "last_user_id",
                    "last_user_content",
                    "last_user_timestamp",
                    "last_user_role",
                    "last_user_metadata",
                ) {
                    item["lastUser"] = message;
                }
                if let Some(message) = preview_from_row(
                    &row,
                    "last_agent_id",
                    "last_agent_content",
                    "last_agent_timestamp",
                    "last_agent_role",
                    "last_agent_metadata",
                ) {
                    item["lastAgent"] = message;
                }
                item
            })
            .collect()
    }

    /// Direct child chats of a parent, most recently updated first
    /// (compaction checkpoint subagent lists).
    pub async fn child_chats(&self, parent_chat_id: &str) -> Vec<Value> {
        let rows = sqlx::query(
            "SELECT id, title, agent_key, updated_at FROM chats \
             WHERE parent_chat_id = ? ORDER BY updated_at DESC",
        )
        .bind(parent_chat_id)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        rows.into_iter()
            .map(|row| {
                json!({
                    "id": row.try_get::<String, _>("id").unwrap_or_default(),
                    "title": row.try_get::<String, _>("title").unwrap_or_default(),
                    "agent_key": row.try_get::<String, _>("agent_key").unwrap_or_default(),
                    "updated_at": row.try_get::<String, _>("updated_at").unwrap_or_default(),
                })
            })
            .collect()
    }

    /// Every chat across workspaces with its workspace/parent metadata.
    /// Canvas mode needs the global view; `list_chats` stays workspace-scoped.
    pub async fn all_chats(&self) -> Vec<Value> {
        let rows = sqlx::query(
            r#"
            SELECT c.id, c.workspace_id, c.workspace_path, c.title, c.model,
                   c.created_at, c.updated_at, c.message_count, c.parent_chat_id,
                   c.archived_at, c.metadata_json, c.permissions_json,
                   (SELECT m.content FROM messages m WHERE m.chat_id = c.id AND m.role != 'system'
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_message,
                   (SELECT m.role FROM messages m WHERE m.chat_id = c.id AND m.role != 'system'
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_role,
                   (SELECT m.metadata_json FROM messages m WHERE m.chat_id = c.id AND m.role != 'system'
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_metadata,
                   (SELECT m.id FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_id,
                   (SELECT m.content FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_content,
                   (SELECT m.timestamp FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_timestamp,
                   (SELECT m.role FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_role,
                   (SELECT m.metadata_json FROM messages m WHERE m.chat_id = c.id AND m.role = 'user' AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_user_metadata,
                   (SELECT m.id FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_id,
                   (SELECT m.content FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_content,
                   (SELECT m.timestamp FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_timestamp,
                   (SELECT m.role FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_role,
                   (SELECT m.metadata_json FROM messages m WHERE m.chat_id = c.id AND m.role IN ('assistant', 'error') AND m.is_trace = 0
                    AND m.content NOT LIKE '[AGENT RESULT]%' AND m.content NOT LIKE '[GROUP RESULT]%' AND m.content NOT LIKE '[DELEGATION RESULT]%'
                    ORDER BY m.timestamp DESC, m.rowid DESC LIMIT 1) AS last_agent_metadata
            FROM chats c
            ORDER BY c.updated_at DESC
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        rows.into_iter()
            .map(|row| {
                let last = row
                    .try_get::<Option<String>, _>("last_message")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let snippet: String = last.split_whitespace().collect::<Vec<_>>().join(" ");
                let last_kind = row
                    .try_get::<Option<String>, _>("last_metadata")
                    .ok()
                    .flatten()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|metadata| metadata.get("kind").and_then(Value::as_str).map(str::to_string));
                let mut item = json!({
                    "id": row.get::<String, _>("id"),
                    "workspaceId": row.get::<String, _>("workspace_id"),
                    "workspacePath": row.get::<String, _>("workspace_path"),
                    "title": row.get::<String, _>("title"),
                    "model": row.get::<String, _>("model"),
                    "createdAt": row.get::<String, _>("created_at"),
                    "updatedAt": row.get::<String, _>("updated_at"),
                    "messageCount": row.get::<i64, _>("message_count"),
                    "parentChatId": row.try_get::<Option<String>, _>("parent_chat_id").ok().flatten(),
                    "lastRole": row
                        .try_get::<Option<String>, _>("last_role")
                        .ok()
                        .flatten()
                        .map(|role| display_role(&role))
                        .unwrap_or_default(),
                    "lastKind": last_kind,
                    "lastMessage": snippet.chars().take(1200).collect::<String>(),
                });
                if let Some(message) = preview_from_row(
                    &row,
                    "last_user_id",
                    "last_user_content",
                    "last_user_timestamp",
                    "last_user_role",
                    "last_user_metadata",
                ) {
                    item["lastUser"] = message;
                }
                if let Some(message) = preview_from_row(
                    &row,
                    "last_agent_id",
                    "last_agent_content",
                    "last_agent_timestamp",
                    "last_agent_role",
                    "last_agent_metadata",
                ) {
                    item["lastAgent"] = message;
                }
                item
            })
            .collect()
    }

    /// Whether a chat is archived (boot restart sweep skips
    /// archived sessions; `all_chats` carries no archived key).
    pub async fn chat_is_archived(&self, chat_id: &str) -> bool {
        sqlx::query_scalar::<_, Option<String>>("SELECT archived_at FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten()
            .flatten()
            .is_some_and(|archived| !archived.is_empty())
    }

    pub async fn create_chat(
        &self,
        workspace_id: &str,
        workspace_path: &str,
        title: &str,
        model: &str,
    ) -> Result<Value, StoreError> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        let id = format!("chat-{}", &Uuid::new_v4().simple().to_string()[..12]);
        validate_chat_id(&id)?;
        let title = if title.trim().is_empty() {
            "New Chat".to_string()
        } else {
            title.trim().to_string()
        };
        let now = now_iso();
        sqlx::query(
            r#"
            INSERT INTO chats
                (id, workspace_id, workspace_path, title, model, created_at, updated_at, message_count, mode)
            VALUES (?, ?, ?, ?, ?, ?, ?, 0, 'build')
            "#,
        )
        .bind(&id)
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(&title)
        .bind(model)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(json!({
            "id": id,
            "title": title,
            "model": model,
            "createdAt": now,
            "updatedAt": now,
            "messages": [],
        }))
    }

    /// Duplicate a chat into a new one (messages + session transcript), so the
    /// copy can be rewound or continued independently. File state is shared;
    /// use checkpoints/rewind for file rollback.
    pub async fn fork_chat(
        &self,
        workspace_id: &str,
        workspace_path: &str,
        source_chat_id: &str,
        title: &str,
        before: Option<&str>,
    ) -> Result<Value, StoreError> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        validate_chat_id(source_chat_id)?;
        let source = sqlx::query("SELECT title, model, mode FROM chats WHERE id = ?")
            .bind(source_chat_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::Invalid(format!("unknown chat {source_chat_id}")))?;
        let source_title: String = source.try_get("title").unwrap_or_default();
        let model: String = source.try_get("model").unwrap_or_default();
        let mode: String = source
            .try_get::<String, _>("mode")
            .unwrap_or_else(|_| "build".to_string());
        let id = format!("chat-{}", &Uuid::new_v4().simple().to_string()[..12]);
        validate_chat_id(&id)?;
        let title = if title.trim().is_empty() {
            format!("{source_title} (fork)")
        } else {
            title.trim().to_string()
        };
        let now = now_iso();
        sqlx::query(
            r#"
            INSERT INTO chats
                (id, workspace_id, workspace_path, title, model, created_at, updated_at, message_count, mode)
            VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?)
            "#,
        )
        .bind(&id)
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(&title)
        .bind(&model)
        .bind(&now)
        .bind(&now)
        .bind(&mode)
        .execute(&self.pool)
        .await?;

        let rows = sqlx::query(
            "SELECT id, role, content, timestamp, is_trace, metadata_json FROM messages WHERE chat_id = ? ORDER BY rowid",
        )
        .bind(source_chat_id)
        .fetch_all(&self.pool)
        .await?;
        // Forking before a prompt keeps the history above it, exactly like
        // OpenCode's `session.fork({ before })`; a plain fork copies all rows.
        let keep = match before.map(str::trim).filter(|id| !id.is_empty()) {
            Some(message_id) => rows
                .iter()
                .position(|row| row.try_get::<String, _>("id").ok().as_deref() == Some(message_id))
                .ok_or_else(|| StoreError::Invalid(format!("unknown message {message_id}")))?,
            None => rows.len(),
        };
        let user_cut = rows[..keep]
            .iter()
            .filter(|row| row.try_get::<String, _>("role").ok().as_deref() == Some("user"))
            .count();
        let rows = &rows[..keep];
        for row in rows {
            sqlx::query(
                "INSERT INTO messages (id, chat_id, role, content, timestamp, is_trace, metadata_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(format!("msg-{}", Uuid::new_v4().simple()))
            .bind(&id)
            .bind(row.try_get::<String, _>("role").unwrap_or_default())
            .bind(row.try_get::<String, _>("content").unwrap_or_default())
            .bind(row.try_get::<String, _>("timestamp").unwrap_or_default())
            .bind(row.try_get::<i64, _>("is_trace").unwrap_or(0))
            .bind(row.try_get::<Option<String>, _>("metadata_json").unwrap_or(None))
            .execute(&self.pool)
            .await?;
        }
        sqlx::query("UPDATE chats SET message_count = ? WHERE id = ?")
            .bind(rows.len() as i64)
            .bind(&id)
            .execute(&self.pool)
            .await?;

        let source_path = session_path_for(Path::new(workspace_path), workspace_id, source_chat_id);
        if source_path.is_file() {
            let target = session_path_for(Path::new(workspace_path), workspace_id, &id);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if before.is_some() {
                copy_session_prefix(&source_path, &target, user_cut)?;
            } else {
                std::fs::copy(&source_path, &target)?;
            }
        }
        Ok(json!({
            "id": id,
            "title": title,
            "model": model,
            "createdAt": now,
            "updatedAt": now,
        }))
    }

    pub async fn create_child_chat(
        &self,
        workspace_id: &str,
        workspace_path: &str,
        title: &str,
        model: &str,
        parent_chat_id: &str,
    ) -> Result<Value, StoreError> {
        self.create_linked_chat(
            workspace_id,
            workspace_path,
            title,
            model,
            parent_chat_id,
            workspace_id,
        )
        .await
    }

    pub async fn create_linked_chat(
        &self,
        workspace_id: &str,
        workspace_path: &str,
        title: &str,
        model: &str,
        parent_chat_id: &str,
        parent_workspace_id: &str,
    ) -> Result<Value, StoreError> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        let canonical_parent = canonical_workspace_id(parent_workspace_id);
        let parent_workspace_id = canonical_parent.as_str();
        let id = format!("del-{}", &Uuid::new_v4().simple().to_string()[..10]);
        validate_chat_id(&id)?;
        let title = if title.trim().is_empty() {
            "New Chat".to_string()
        } else {
            title.trim().chars().take(80).collect()
        };
        let now = now_iso();
        sqlx::query(
            r#"
            INSERT INTO chats
                (id, workspace_id, workspace_path, title, model, created_at, updated_at, message_count, mode, parent_chat_id, parent_workspace_id)
            VALUES (?, ?, ?, ?, ?, ?, ?, 0, 'build', ?, ?)
            "#,
        )
        .bind(&id)
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(&title)
        .bind(model)
        .bind(&now)
        .bind(&now)
        .bind(parent_chat_id)
        .bind(parent_workspace_id)
        .execute(&self.pool)
        .await?;
        Ok(json!({
            "id": id,
            "title": title,
            "model": model,
            "createdAt": now,
            "updatedAt": now,
            "messages": [],
            "parentChatId": parent_chat_id,
        }))
    }

    pub async fn get_chat(&self, chat_id: &str) -> Result<Option<Value>, StoreError> {
        validate_chat_id(chat_id)?;
        let row = sqlx::query(
            "SELECT id, workspace_id, workspace_path, title, model, created_at, updated_at, pinned, token_usage_json, parent_chat_id, parent_workspace_id, agent_key, agent_hash, viewed_at, revert_json, archived_at, metadata_json, permissions_json FROM chats WHERE id = ?",
        )
        .bind(chat_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };

        let messages = sqlx::query(
            "SELECT id, role, content, timestamp, is_trace, metadata_json FROM messages WHERE chat_id = ? ORDER BY timestamp ASC, rowid ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;
        let messages: Vec<Value> = messages
            .into_iter()
            .map(|message| {
                let is_trace = message.get::<i64, _>("is_trace") != 0;
                let metadata: Option<String> = message.get("metadata_json");
                let mut value = json!({
                    "id": message.get::<String, _>("id"),
                    "role": display_role(&message.get::<String, _>("role")),
                    "content": message.get::<String, _>("content"),
                    "timestamp": message.get::<String, _>("timestamp"),
                });
                if let Some(raw) = metadata {
                    if let Ok(mut metadata) = serde_json::from_str::<Value>(&raw) {
                        if is_trace {
                            metadata["isTrace"] = Value::Bool(true);
                        }
                        value["metadata"] = metadata;
                    }
                } else if is_trace {
                    value["metadata"] = json!({"isTrace": true});
                }
                value
            })
            .collect();

        let mut deduped: Vec<Value> = Vec::with_capacity(messages.len());
        for mut message in messages {
            let duplicate = deduped.last().is_some_and(|previous| {
                previous["role"] == "agent"
                    && message["role"] == "agent"
                    && previous["content"] == message["content"]
            });
            if duplicate && let Some(previous) = deduped.pop() {
                merge_trace_metadata(&previous, &mut message);
            }
            deduped.push(message);
        }
        let messages = deduped;

        let mut chat = json!({
            "id": row.get::<String, _>("id"),
            "title": row.get::<String, _>("title"),
            "model": row.get::<String, _>("model"),
            "createdAt": row.get::<String, _>("created_at"),
            "updatedAt": row.get::<String, _>("updated_at"),
            "messages": messages,
            "isPinned": row.get::<i64, _>("pinned") != 0,
            "workspaceId": row.get::<String, _>("workspace_id"),
            "workspacePath": row.get::<String, _>("workspace_path"),
        });
        if let Some(parent) = row
            .try_get::<Option<String>, _>("parent_chat_id")
            .ok()
            .flatten()
        {
            chat["parentChatId"] = Value::String(parent);
        }
        if let Some(parent) = row
            .try_get::<Option<String>, _>("parent_workspace_id")
            .ok()
            .flatten()
        {
            chat["parentWorkspaceId"] = Value::String(parent);
        }
        if let Some(agent_key) = row
            .try_get::<Option<String>, _>("agent_key")
            .ok()
            .flatten()
            .filter(|key| !key.trim().is_empty())
        {
            chat["agentKey"] = Value::String(agent_key);
        }
        if let Some(agent_hash) = row
            .try_get::<Option<String>, _>("agent_hash")
            .ok()
            .flatten()
            .filter(|hash| !hash.trim().is_empty())
        {
            chat["agentHash"] = Value::String(agent_hash);
        }
        if let Some(archived) = row
            .try_get::<Option<String>, _>("archived_at")
            .ok()
            .flatten()
            .filter(|text| !text.trim().is_empty())
        {
            chat["archivedAt"] = Value::String(archived);
        }
        for (column, key) in [
            ("metadata_json", "metadata"),
            ("permissions_json", "permissions"),
        ] {
            if let Some(raw) = row
                .try_get::<Option<String>, _>(column)
                .ok()
                .flatten()
                .filter(|text| !text.trim().is_empty())
                && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            {
                chat[key] = parsed;
            }
        }
        if let Some(revert) = row
            .try_get::<Option<String>, _>("revert_json")
            .ok()
            .flatten()
            .filter(|text| !text.trim().is_empty())
            && let Ok(parsed) = serde_json::from_str::<Value>(&revert)
        {
            chat["revert"] = parsed;
        }
        if let Some(viewed) = row
            .try_get::<Option<String>, _>("viewed_at")
            .ok()
            .flatten()
            .filter(|viewed| !viewed.trim().is_empty())
        {
            chat["viewedAt"] = Value::String(viewed);
        }
        if let Some(raw) = row
            .try_get::<Option<String>, _>("token_usage_json")
            .ok()
            .flatten()
            && let Ok(usage) = serde_json::from_str::<Value>(&raw)
        {
            chat["token_usage"] = usage;
        }
        Ok(Some(chat))
    }

    /// Staged session revert JSON for a chat, if any.
    pub async fn get_revert(&self, chat_id: &str) -> Result<Option<Value>, StoreError> {
        validate_chat_id(chat_id)?;
        let row = sqlx::query("SELECT revert_json FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(row
            .try_get::<Option<String>, _>("revert_json")
            .ok()
            .flatten()
            .filter(|text| !text.trim().is_empty())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok()))
    }

    /// Sets (or clears, with `None`) the staged session revert.
    pub async fn set_revert(
        &self,
        chat_id: &str,
        revert: Option<&Value>,
    ) -> Result<(), StoreError> {
        validate_chat_id(chat_id)?;
        let text = revert.map(|value| value.to_string());
        sqlx::query("UPDATE chats SET revert_json = ?, updated_at = ? WHERE id = ?")
            .bind(text)
            .bind(now_iso())
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Ordered `(id, role, timestamp)` for a chat's messages (the
    /// seq order upstream turn/revert math runs over).
    pub async fn ordered_message_stubs(
        &self,
        chat_id: &str,
    ) -> Result<Vec<(String, String, String)>, StoreError> {
        validate_chat_id(chat_id)?;
        let rows = sqlx::query(
            "SELECT id, role, timestamp FROM messages WHERE chat_id = ? ORDER BY timestamp ASC, rowid ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get::<String, _>("id"),
                    row.get::<String, _>("role"),
                    row.get::<String, _>("timestamp"),
                )
            })
            .collect())
    }

    /// Deletes messages at or after `boundary_id` in chat order
    /// (upstream revert commit truncation). Returns the boundary
    /// message timestamp, when found.
    pub async fn truncate_messages_from(
        &self,
        chat_id: &str,
        boundary_id: &str,
    ) -> Result<Option<String>, StoreError> {
        validate_chat_id(chat_id)?;
        let mut tx = begin_immediate(&self.pool).await?;
        let row = sqlx::query("SELECT rowid, timestamp FROM messages WHERE chat_id = ? AND id = ?")
            .bind(chat_id)
            .bind(boundary_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let rowid: i64 = row.get("rowid");
        let timestamp: String = row.get("timestamp");
        sqlx::query("DELETE FROM messages WHERE chat_id = ? AND rowid >= ?")
            .bind(chat_id)
            .bind(rowid)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE chats SET message_count = (SELECT COUNT(*) FROM messages WHERE chat_id = ?), updated_at = ? WHERE id = ?",
        )
        .bind(chat_id)
        .bind(now_iso())
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(timestamp))
    }

    /// Deletes still-queued inbox items enqueued at or after `since`
    /// (upstream commit inbox purge by enqueued seq).
    pub async fn delete_queued_inbox_since(
        &self,
        chat_id: &str,
        since: &str,
    ) -> Result<u64, StoreError> {
        validate_chat_id(chat_id)?;
        let result = sqlx::query(
            "DELETE FROM chat_inbox WHERE chat_id = ? AND status = 'queued' AND created_at >= ?",
        )
        .bind(chat_id)
        .bind(since)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn delete_chat(&self, chat_id: &str) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let mut tx = begin_immediate(&self.pool).await?;
        sqlx::query("DELETE FROM messages WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
        let result = sqlx::query("DELETE FROM chats WHERE id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Conditional rename: applies only when the stored title still
    /// equals `expected` (title-generation race guard).
    pub async fn update_chat_title_if_current(
        &self,
        chat_id: &str,
        title: &str,
        expected: &str,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result =
            sqlx::query("UPDATE chats SET title = ?, updated_at = ? WHERE id = ? AND title = ?")
                .bind(title)
                .bind(now_iso())
                .bind(chat_id)
                .bind(expected)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn update_chat_title(&self, chat_id: &str, title: &str) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result = sqlx::query("UPDATE chats SET title = ?, updated_at = ? WHERE id = ?")
            .bind(title)
            .bind(now_iso())
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// (Re)indexes one session for full-text search from its stored
    /// title/messages. Returns `true` when the index row was rewritten
    /// (unchanged sessions are skipped via their content hash).
    pub async fn index_session(&self, session_id: &str) -> Result<bool, StoreError> {
        session_search::rebuild_session(&self.pool, session_id).await
    }

    /// Ranked full-text search over indexed session titles + message
    /// text. Empty queries return no hits (see `session_search` docs).
    pub async fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionHit>, StoreError> {
        session_search::search_sessions(&self.pool, query, limit).await
    }

    /// Full search-index rebuild over every chat (idempotent; rewrites
    /// only changed sessions and prunes deleted ones). Returns how many
    /// sessions were rewritten. Callers spawn this as a background task.
    pub async fn rebuild_search_index(&self) -> Result<usize, StoreError> {
        session_search::rebuild_all(&self.pool).await
    }

    /// Removes one session from the search index.
    pub async fn remove_session_search(&self, session_id: &str) -> Result<bool, StoreError> {
        session_search::remove_session(&self.pool, session_id).await
    }

    /// Patches the indexed title of a session (canonical title stays in
    /// `chats.title`; update that first, e.g. via `update_chat_title`).
    pub async fn rename_session_search(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<bool, StoreError> {
        session_search::rename_session(&self.pool, session_id, title).await
    }

    /// Stores `data` as a content-addressed blob (SHA-256 hex key).
    /// Identical bytes dedup: the existing row is returned with
    /// `deduplicated: true`. Mime is sniffed from the first 64 bytes,
    /// falling back to `mime`, then `application/octet-stream`.
    /// Payloads over `MAX_BLOB_BYTES` are rejected (see `blob_store`).
    pub async fn put_blob(&self, data: &[u8], mime: Option<&str>) -> Result<BlobInfo, StoreError> {
        blob_store::put_blob(&self.pool, data, mime).await
    }

    /// The stored bytes for `hash`, or `None` when absent. A malformed
    /// hash (not 64 lowercase hex chars) is an `Invalid` error.
    pub async fn get_blob(&self, hash: &str) -> Result<Option<BlobData>, StoreError> {
        blob_store::get_blob(&self.pool, hash).await
    }

    /// Metadata only (no bytes) for `hash`, or `None` when absent.
    pub async fn blob_info(&self, hash: &str) -> Result<Option<BlobInfo>, StoreError> {
        blob_store::blob_info(&self.pool, hash).await
    }

    /// Records session->blob references for one message (upstream
    /// `recordRefs`); idempotent per (session, message, hash).
    pub async fn record_blob_refs(
        &self,
        session_id: &str,
        message_id: &str,
        seq: Option<i64>,
        hashes: &[String],
    ) -> Result<(), StoreError> {
        blob_store::record_blob_refs(&self.pool, session_id, message_id, seq, hashes).await
    }

    /// Whether any session message still references `hash`.
    pub async fn blob_is_referenced(&self, hash: &str) -> Result<bool, StoreError> {
        blob_store::blob_is_referenced(&self.pool, hash).await
    }

    /// Drops every reference owned by `session_id`.
    pub async fn release_blob_refs_session(&self, session_id: &str) -> Result<(), StoreError> {
        blob_store::release_blob_refs_session(&self.pool, session_id).await
    }

    /// Drops references at or after rollout ordinal `seq`.
    pub async fn release_blob_refs_from(
        &self,
        session_id: &str,
        seq: i64,
    ) -> Result<(), StoreError> {
        blob_store::release_blob_refs_from(&self.pool, session_id, seq).await
    }

    /// Rebuilds a session's references from its rollout file
    /// (fork/import resync).
    pub async fn sync_blob_refs_from_rollout(&self, session_id: &str) -> Result<(), StoreError> {
        blob_store::sync_blob_refs_from_rollout(&self.pool, self.harness_root(), session_id).await
    }

    /// Deletes `hash` only when unreferenced, atomically (upstream
    /// `remove` InUseError inside the write transaction).
    pub async fn delete_blob_if_unreferenced(
        &self,
        hash: &str,
    ) -> Result<blob_store::BlobDelete, StoreError> {
        blob_store::delete_blob_if_unreferenced(&self.pool, hash).await
    }

    /// Deletes the blob named `hash`; returns whether a row was removed.
    /// Callers gate on `blob_is_referenced` for the in-use refusal.
    pub async fn delete_blob(&self, hash: &str) -> Result<bool, StoreError> {
        blob_store::delete_blob(&self.pool, hash).await
    }

    /// Newest-first page of blobs, optionally filtered by literal
    /// case-sensitive mime prefix. `limit` defaults to 50 (see
    /// `LIST_DEFAULT_LIMIT`) and is clamped to `1..=LIST_MAX_LIMIT`.
    pub async fn list_blobs(
        &self,
        mime: Option<&str>,
        limit: Option<usize>,
        offset: usize,
    ) -> Result<Vec<BlobInfo>, StoreError> {
        blob_store::list_blobs(&self.pool, mime, limit, offset).await
    }

    /// Updates client-owned name/metadata (outer `None` = unchanged,
    /// inner `None` = clear). Returns the updated info, or `None` when
    /// the blob does not exist.
    pub async fn update_blob_meta(
        &self,
        hash: &str,
        name: Option<Option<&str>>,
        metadata: Option<Option<&Value>>,
    ) -> Result<Option<BlobInfo>, StoreError> {
        blob_store::update_blob_meta(&self.pool, hash, name, metadata).await
    }

    pub async fn chat_mode(&self, chat_id: &str) -> Result<Option<String>, StoreError> {
        validate_chat_id(chat_id)?;
        let row = sqlx::query("SELECT mode FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.get::<String, _>("mode")))
    }

    pub async fn set_chat_mode(&self, chat_id: &str, mode: &str) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        if !matches!(mode, "plan" | "build") {
            return Ok(false);
        }
        let result = sqlx::query("UPDATE chats SET mode = ?, updated_at = ? WHERE id = ?")
            .bind(mode)
            .bind(now_iso())
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn chat_workspace_path(&self, chat_id: &str) -> Result<Option<String>, StoreError> {
        validate_chat_id(chat_id)?;
        let row = sqlx::query("SELECT workspace_path FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|row| {
            row.try_get::<Option<String>, _>("workspace_path")
                .ok()
                .flatten()
        }))
    }

    /// Moves a chat to another workspace directory/id (session move).
    pub async fn set_chat_workspace(
        &self,
        chat_id: &str,
        workspace_id: &str,
        workspace_path: &str,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result = sqlx::query(
            "UPDATE chats SET workspace_id = ?, workspace_path = ?, updated_at = ? WHERE id = ?",
        )
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(now_iso())
        .bind(chat_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Switches the model a chat's next runs use (upstream
    /// `session.switchModel`).
    pub async fn set_chat_model(&self, chat_id: &str, model: &str) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result = sqlx::query("UPDATE chats SET model = ?, updated_at = ? WHERE id = ?")
            .bind(model)
            .bind(now_iso())
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Marks the chat viewed at an epoch-ms watermark (upstream
    /// `session.view`): stored only when newer than the current mark.
    pub async fn set_chat_viewed(&self, chat_id: &str, viewed_ms: i64) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let viewed = chrono::DateTime::from_timestamp_millis(viewed_ms)
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_default();
        let result = sqlx::query(
            "UPDATE chats SET viewed_at = ? WHERE id = ? AND (viewed_at IS NULL OR viewed_at < ?)",
        )
        .bind(&viewed)
        .bind(chat_id)
        .bind(&viewed)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Archives (stamps `archived_at`) or restores (clears) a chat.
    /// Returns whether the state changed (upstream archive/unarchive
    /// are no-ops when already in the target state).
    pub async fn set_chat_archived(
        &self,
        chat_id: &str,
        archived: bool,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let stamp: Option<String> = if archived { Some(now_iso()) } else { None };
        let result = sqlx::query(
            "UPDATE chats SET archived_at = ?, updated_at = ? WHERE id = ? AND ((? IS NOT NULL AND archived_at IS NULL) OR (? IS NULL AND archived_at IS NOT NULL))",
        )
        .bind(&stamp)
        .bind(now_iso())
        .bind(chat_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Replaces the opaque session metadata document (upstream
    /// `session.setMetadata`).
    pub async fn set_chat_metadata(
        &self,
        chat_id: &str,
        metadata: &Value,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result = sqlx::query("UPDATE chats SET metadata_json = ?, updated_at = ? WHERE id = ?")
            .bind(metadata.to_string())
            .bind(now_iso())
            .bind(chat_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Replaces the session permission ruleset (upstream
    /// `session.setPermissions`); enforcement rides the permission
    /// service slice.
    pub async fn set_chat_permissions(
        &self,
        chat_id: &str,
        permissions: &Value,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result =
            sqlx::query("UPDATE chats SET permissions_json = ?, updated_at = ? WHERE id = ?")
                .bind(permissions.to_string())
                .bind(now_iso())
                .bind(chat_id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Per-session environment overlay (upstream `session.environment`):
    /// variables merged into every shell spawn of the session.
    pub async fn set_session_environment(
        &self,
        chat_id: &str,
        vars: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), StoreError> {
        validate_chat_id(chat_id)?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS session_environment (
                session_id TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY (session_id, key)
            )",
        )
        .execute(&self.pool)
        .await?;
        for (key, value) in vars {
            sqlx::query(
                "INSERT INTO session_environment (session_id, key, value) VALUES (?, ?, ?)
                 ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value",
            )
            .bind(chat_id)
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn session_environment(
        &self,
        chat_id: &str,
    ) -> Result<std::collections::BTreeMap<String, String>, StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS session_environment (
                session_id TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY (session_id, key)
            )",
        )
        .execute(&self.pool)
        .await?;
        let rows = sqlx::query("SELECT key, value FROM session_environment WHERE session_id = ?")
            .bind(chat_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.try_get::<String, _>("key").unwrap_or_default(),
                    row.try_get::<String, _>("value").unwrap_or_default(),
                )
            })
            .collect())
    }

    /// Per-plugin storage (upstream plugin host `storage` domain,
    /// namespaced `plugin:<hex(id)>:` over the shared KV store).
    pub async fn plugin_kv_ensure(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS plugin_kv (
                plugin_id TEXT NOT NULL,
                key TEXT NOT NULL,
                value_json TEXT NOT NULL,
                PRIMARY KEY (plugin_id, key)
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn plugin_kv_get(
        &self,
        plugin_id: &str,
        key: &str,
    ) -> Result<Option<Value>, StoreError> {
        self.plugin_kv_ensure().await?;
        let row = sqlx::query("SELECT value_json FROM plugin_kv WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(row) => row
                .try_get::<String, _>("value_json")
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok()),
            None => None,
        })
    }

    pub async fn plugin_kv_set(
        &self,
        plugin_id: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), StoreError> {
        self.plugin_kv_ensure().await?;
        sqlx::query(
            "INSERT INTO plugin_kv (plugin_id, key, value_json) VALUES (?, ?, ?)
             ON CONFLICT(plugin_id, key) DO UPDATE SET value_json = excluded.value_json",
        )
        .bind(plugin_id)
        .bind(key)
        .bind(value.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Session working directory override (upstream `SessionCwd`):
    /// `{absolute, environment}` JSON, `None` = session default.
    /// Stored in the session plugin namespace keyed by session id.
    pub async fn session_cwd_get(&self, session_id: &str) -> Result<Option<Value>, StoreError> {
        self.plugin_kv_get("opencode.session", &format!("cwd:{session_id}"))
            .await
    }

    pub async fn session_cwd_set(
        &self,
        session_id: &str,
        cwd: Option<&Value>,
    ) -> Result<(), StoreError> {
        match cwd {
            Some(value) => {
                self.plugin_kv_set("opencode.session", &format!("cwd:{session_id}"), value)
                    .await
            }
            None => {
                self.plugin_kv_remove("opencode.session", &format!("cwd:{session_id}"))
                    .await
            }
        }
    }

    pub async fn plugin_kv_remove(&self, plugin_id: &str, key: &str) -> Result<(), StoreError> {
        self.plugin_kv_ensure().await?;
        sqlx::query("DELETE FROM plugin_kv WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// All entries of one plugin whose key starts with `prefix`
    /// (upstream `storage.scan`), ordered by key.
    pub async fn plugin_kv_scan(
        &self,
        plugin_id: &str,
        prefix: &str,
    ) -> Result<Vec<(String, Value)>, StoreError> {
        self.plugin_kv_ensure().await?;
        let rows = sqlx::query(
            "SELECT key, value_json FROM plugin_kv WHERE plugin_id = ? AND key LIKE ? ORDER BY key ASC",
        )
        .bind(plugin_id)
        .bind(format!("{prefix}%"))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let key = row.try_get::<String, _>("key").ok()?;
                let text = row.try_get::<String, _>("value_json").ok()?;
                let value = serde_json::from_str(&text).ok()?;
                Some((key, value))
            })
            .collect())
    }

    // -----------------------------------------------------------------
    // Integration credentials (upstream Credential service): one
    // active credential per integration; values are the upstream
    // tagged shapes (`key` / `oauth` / `external`) stored as JSON.

    async fn credentials_ensure(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS credentials (
                id TEXT PRIMARY KEY,
                integration_id TEXT NOT NULL,
                label TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 0,
                value_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS credentials_integration_idx ON credentials (integration_id)",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Creates a credential. `activate` makes it the integration's
    /// active credential (transactionally deactivating siblings);
    /// a duplicate id is `Invalid("conflict: …")`.
    #[allow(clippy::too_many_arguments)]
    pub async fn credential_create(
        &self,
        id: &str,
        integration_id: &str,
        label: &str,
        value: &Value,
        activate: bool,
    ) -> Result<(), StoreError> {
        self.credentials_ensure().await?;
        if id.is_empty() || integration_id.is_empty() {
            return Err(StoreError::Invalid(
                "credential id and integrationID are required".to_string(),
            ));
        }
        let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM credentials WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        if exists > 0 {
            return Err(StoreError::Invalid(format!(
                "conflict: credential '{id}' already exists"
            )));
        }
        let now = now_iso();
        let mut tx = self.pool.begin().await?;
        // Upstream `create`: activates unless told not to, and always
        // activates when the integration has no active credential yet.
        let has_active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM credentials WHERE integration_id = ? AND active = 1",
        )
        .bind(integration_id)
        .fetch_one(&mut *tx)
        .await?;
        let activate = activate || has_active == 0;
        sqlx::query(
            "INSERT INTO credentials (id, integration_id, label, active, value_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(integration_id)
        .bind(label)
        .bind(if activate { 1 } else { 0 })
        .bind(value.to_string())
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        if activate {
            sqlx::query(
                "UPDATE credentials SET active = 0, updated_at = ? WHERE integration_id = ? AND id != ?",
            )
            .bind(&now)
            .bind(integration_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        emit_credential_event("credential.updated", integration_id, Some(id));
        if activate {
            emit_credential_event("credential.switched", integration_id, Some(id));
        }
        Ok(())
    }

    pub async fn credential_list(&self) -> Result<Vec<CredentialRecord>, StoreError> {
        self.credentials_ensure().await?;
        let rows = sqlx::query(
            "SELECT id, integration_id, label, active, value_json FROM credentials ORDER BY integration_id ASC, created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| credential_record(&row))
            .collect())
    }

    pub async fn credential_get(&self, id: &str) -> Result<Option<CredentialRecord>, StoreError> {
        self.credentials_ensure().await?;
        let row = sqlx::query(
            "SELECT id, integration_id, label, active, value_json FROM credentials WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|row| credential_record(&row)))
    }

    pub async fn credential_active(
        &self,
        integration_id: &str,
    ) -> Result<Option<CredentialRecord>, StoreError> {
        self.credentials_ensure().await?;
        let row = sqlx::query(
            "SELECT id, integration_id, label, active, value_json FROM credentials WHERE integration_id = ? AND active = 1",
        )
        .bind(integration_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(|row| credential_record(&row)))
    }

    /// Replaces a credential's stored value (token rotation), keeping
    /// id/label/active untouched.
    pub async fn credential_update_value(
        &self,
        id: &str,
        value: &Value,
    ) -> Result<bool, StoreError> {
        self.credentials_ensure().await?;
        let result =
            sqlx::query("UPDATE credentials SET value_json = ?, updated_at = ? WHERE id = ?")
                .bind(value.to_string())
                .bind(now_iso())
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn credential_update_label(&self, id: &str, label: &str) -> Result<bool, StoreError> {
        self.credentials_ensure().await?;
        let Some(record) = self.credential_get(id).await? else {
            return Ok(false);
        };
        let changed = record.label != label;
        sqlx::query("UPDATE credentials SET label = ?, updated_at = ? WHERE id = ?")
            .bind(label)
            .bind(now_iso())
            .bind(id)
            .execute(&self.pool)
            .await?;
        if changed {
            emit_credential_event("credential.updated", &record.integration_id, Some(id));
        }
        Ok(true)
    }

    /// Marks one credential active for its integration. Emits
    /// `credential.switched` only when the active credential changes
    /// (upstream `activate` early-return).
    pub async fn credential_activate(&self, id: &str) -> Result<bool, StoreError> {
        self.credentials_ensure().await?;
        let Some(record) = self.credential_get(id).await? else {
            return Ok(false);
        };
        if record.active {
            return Ok(true);
        }
        let now = now_iso();
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE credentials SET active = 0, updated_at = ? WHERE integration_id = ?")
            .bind(&now)
            .bind(&record.integration_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE credentials SET active = 1, updated_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        emit_credential_event("credential.switched", &record.integration_id, Some(id));
        Ok(true)
    }

    /// Removes a credential. Removing the active credential promotes
    /// the newest remaining one (upstream `remove`), so the
    /// integration keeps an active credential when others remain.
    pub async fn credential_remove(&self, id: &str) -> Result<bool, StoreError> {
        self.credentials_ensure().await?;
        let now = now_iso();
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT integration_id, active FROM credentials WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let integration_id: String = row.try_get("integration_id")?;
        let was_active: bool = row.try_get::<i64, _>("active").unwrap_or(0) != 0;
        sqlx::query("DELETE FROM credentials WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let mut replacement: Option<String> = None;
        if was_active {
            replacement = sqlx::query_scalar(
                "SELECT id FROM credentials WHERE integration_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(&integration_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(replacement_id) = &replacement {
                sqlx::query("UPDATE credentials SET active = 1, updated_at = ? WHERE id = ?")
                    .bind(&now)
                    .bind(replacement_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        emit_credential_event("credential.updated", &integration_id, Some(id));
        if was_active {
            emit_credential_event(
                "credential.switched",
                &integration_id,
                replacement.as_deref(),
            );
        }
        Ok(true)
    }

    pub async fn set_chat_workspace_path(
        &self,
        chat_id: &str,
        workspace_path: &str,
    ) -> Result<bool, StoreError> {
        validate_chat_id(chat_id)?;
        let result =
            sqlx::query("UPDATE chats SET workspace_path = ?, updated_at = ? WHERE id = ?")
                .bind(workspace_path)
                .bind(now_iso())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Faithful chat import for cloud handoffs: upserts the chat row by id
    /// (same id on both machines, so canvas watches and delegations keep
    /// working) and replaces its messages, preserving timestamps, trace flags
    /// and metadata. The `chat` value is the shape `get_chat` returns.
    ///
    /// `upload_dir` rewrites attachment paths from the sender's absolute paths
    /// to the receiver's upload folder.
    pub async fn import_chat_snapshot(
        &self,
        chat: &Value,
        workspace_id: &str,
        workspace_path: &str,
        upload_dir: Option<&Path>,
    ) -> Result<(), StoreError> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        let id = chat
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| StoreError::Invalid("chat snapshot has no id".to_string()))?;
        validate_chat_id(id)?;
        let title = chat
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("New Chat");
        let model = chat.get("model").and_then(Value::as_str).unwrap_or("");
        let created_at = chat
            .get("createdAt")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(now_iso);
        let mut tx = begin_immediate(&self.pool).await?;
        sqlx::query(
            r#"
            INSERT INTO chats
                (id, workspace_id, workspace_path, title, model, created_at, updated_at, message_count, mode)
            VALUES (?, ?, ?, ?, ?, ?, ?, 0, 'build')
            ON CONFLICT(id) DO UPDATE SET
                workspace_id = excluded.workspace_id,
                workspace_path = excluded.workspace_path,
                title = excluded.title,
                model = excluded.model,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(id)
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(title)
        .bind(model)
        .bind(&created_at)
        .bind(now_iso())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM messages WHERE chat_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let empty = Vec::new();
        let messages = chat
            .get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for message in messages {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let content = message.get("content").and_then(Value::as_str).unwrap_or("");
            let timestamp = message
                .get("timestamp")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(now_iso);
            let mut metadata = message.get("metadata").cloned();
            if let (Some(metadata), Some(dir)) = (metadata.as_mut(), upload_dir)
                && let Some(attachments) = metadata
                    .get_mut("attachments")
                    .and_then(Value::as_array_mut)
            {
                for attachment in attachments {
                    let Some(stored) = attachment
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    else {
                        continue;
                    };
                    attachment["path"] =
                        Value::String(dir.join(stored).to_string_lossy().to_string());
                }
            }
            let is_trace = metadata
                .as_ref()
                .and_then(|metadata| metadata.get("isTrace"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let metadata_text = metadata
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let msg_id = message
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4().simple()));
            sqlx::query(
                "INSERT INTO messages (id, chat_id, role, content, timestamp, is_trace, metadata_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&msg_id)
            .bind(id)
            .bind(role)
            .bind(content)
            .bind(&timestamp)
            .bind(if is_trace { 1 } else { 0 })
            .bind(metadata_text)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE chats SET message_count = (SELECT COUNT(*) FROM messages WHERE chat_id = ?), updated_at = ? WHERE id = ?",
        )
        .bind(id)
        .bind(now_iso())
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Merge a cloud chat snapshot into the local copy. New remote messages are
    /// inserted by id; existing messages keep the local text unless `replace`
    /// is true. This is the safe default for "bring back" because both sides
    /// may have appended messages while the handoff was in flight.
    pub async fn merge_chat_snapshot(
        &self,
        chat: &Value,
        workspace_id: &str,
        workspace_path: &str,
        upload_dir: Option<&Path>,
        replace: bool,
    ) -> Result<ChatMergeReport, StoreError> {
        let canonical_id = canonical_workspace_id(workspace_id);
        let workspace_id = canonical_id.as_str();
        let id = chat
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| StoreError::Invalid("chat snapshot has no id".to_string()))?;
        validate_chat_id(id)?;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM chats WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let empty = Vec::new();
        let messages = chat
            .get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        if exists.is_none() || replace {
            self.import_chat_snapshot(chat, workspace_id, workspace_path, upload_dir)
                .await?;
            return Ok(ChatMergeReport {
                inserted: messages.len(),
                ..ChatMergeReport::default()
            });
        }

        let title = chat
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("New Chat");
        let model = chat.get("model").and_then(Value::as_str).unwrap_or("");
        let mut tx = begin_immediate(&self.pool).await?;
        sqlx::query(
            "UPDATE chats SET title = ?, model = ?, workspace_id = ?, workspace_path = ?, updated_at = ? WHERE id = ?",
        )
        .bind(title)
        .bind(model)
        .bind(workspace_id)
        .bind(workspace_path)
        .bind(now_iso())
        .bind(id)
        .execute(&mut *tx)
        .await?;

        let rows = sqlx::query(
            "SELECT id, role, content, timestamp, is_trace, metadata_json FROM messages WHERE chat_id = ?",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let mut existing = std::collections::HashMap::<String, (String, String)>::new();
        for row in rows {
            existing.insert(
                row.get::<String, _>("id"),
                (
                    row.get::<String, _>("role"),
                    row.get::<String, _>("content"),
                ),
            );
        }

        let mut report = ChatMergeReport::default();
        for message in messages {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let content = message.get("content").and_then(Value::as_str).unwrap_or("");
            let timestamp = message
                .get("timestamp")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(now_iso);
            let mut metadata = message.get("metadata").cloned();
            if let (Some(metadata), Some(dir)) = (metadata.as_mut(), upload_dir)
                && let Some(attachments) = metadata
                    .get_mut("attachments")
                    .and_then(Value::as_array_mut)
            {
                for attachment in attachments {
                    let Some(stored) = attachment
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|stored| !stored.is_empty())
                    else {
                        continue;
                    };
                    attachment["path"] =
                        Value::String(dir.join(stored).to_string_lossy().to_string());
                }
            }
            let is_trace = metadata
                .as_ref()
                .and_then(|metadata| metadata.get("isTrace"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let metadata_text = metadata
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let msg_id = message
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("msg-{}", Uuid::new_v4().simple()));
            if let Some((existing_role, existing_content)) = existing.get(&msg_id) {
                if existing_role == role && existing_content == content {
                    report.skipped += 1;
                } else {
                    report.conflicts += 1;
                }
                continue;
            }
            sqlx::query(
                "INSERT INTO messages (id, chat_id, role, content, timestamp, is_trace, metadata_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&msg_id)
            .bind(id)
            .bind(role)
            .bind(content)
            .bind(&timestamp)
            .bind(if is_trace { 1 } else { 0 })
            .bind(metadata_text)
            .execute(&mut *tx)
            .await?;
            existing.insert(msg_id, (role.to_string(), content.to_string()));
            report.inserted += 1;
        }
        sqlx::query(
            "UPDATE chats SET message_count = (SELECT COUNT(*) FROM messages WHERE chat_id = ?), updated_at = ? WHERE id = ?",
        )
        .bind(id)
        .bind(now_iso())
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(report)
    }

    pub async fn messages_from(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<Option<Vec<Value>>, StoreError> {
        validate_chat_id(chat_id)?;
        let rows = sqlx::query(
            "SELECT id, role, content FROM messages WHERE chat_id = ? ORDER BY timestamp ASC, rowid ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;
        let Some(index) = rows
            .iter()
            .position(|row| row.get::<String, _>("id") == message_id)
        else {
            return Ok(None);
        };
        Ok(Some(
            rows[index..]
                .iter()
                .map(|row| {
                    json!({
                        "id": row.get::<String, _>("id"),
                        "role": display_role(&row.get::<String, _>("role")),
                        "content": row.get::<String, _>("content"),
                    })
                })
                .collect(),
        ))
    }

    pub async fn truncate_from_message(
        &self,
        chat_id: &str,
        message_id: &str,
    ) -> Result<Option<(String, Vec<Value>)>, StoreError> {
        validate_chat_id(chat_id)?;
        if message_id.is_empty() {
            return Ok(None);
        }
        let rows = sqlx::query(
            "SELECT id, role, content FROM messages WHERE chat_id = ? ORDER BY timestamp ASC, rowid ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;
        let Some(index) = rows
            .iter()
            .position(|row| row.get::<String, _>("id") == message_id)
        else {
            return Ok(None);
        };
        let prompt = rows[index].get::<String, _>("content");
        let removed: Vec<Value> = rows[index..]
            .iter()
            .map(|row| {
                json!({
                    "id": row.get::<String, _>("id"),
                    "role": display_role(&row.get::<String, _>("role")),
                })
            })
            .collect();
        let keep = &rows[..index];

        let mut tx = begin_immediate(&self.pool).await?;
        for row in &rows[index..] {
            sqlx::query("DELETE FROM messages WHERE id = ? AND chat_id = ?")
                .bind(row.get::<String, _>("id"))
                .bind(chat_id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("UPDATE chats SET updated_at = ?, message_count = ? WHERE id = ?")
            .bind(now_iso())
            .bind(keep.len() as i64)
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some((prompt, removed)))
    }

    pub async fn add_message(
        &self,
        chat_id: &str,
        role: &str,
        content: &str,
        metadata: Option<&Value>,
    ) -> Result<Value, StoreError> {
        let id = self
            .append_message_with_metadata(chat_id, role, content, false, metadata)
            .await?;
        let mut message = json!({
            "id": id,
            "role": role,
            "content": content,
            "timestamp": now_iso(),
        });
        if let Some(metadata) = metadata {
            message["metadata"] = metadata.clone();
        }
        Ok(message)
    }

    /// Reads the session-entries projection file (`type: "message"` rows
    /// only). The rollout is the canonical history; this projection exists
    /// for forks and legacy readers and carries no compaction state —
    /// compaction boundaries are derived from the rollout by
    /// `stark-core::history`, never from this file.
    pub async fn read_session_entries(
        &self,
        workspace_id: &str,
        workspace: &Path,
        chat_id: &str,
    ) -> Result<Vec<Value>, StoreError> {
        validate_chat_id(chat_id)?;
        let path = session_path_for(workspace, workspace_id, chat_id);
        let Ok(text) = tokio::fs::read_to_string(path).await else {
            return Ok(Vec::new());
        };
        Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("message"))
            .collect())
    }

    pub async fn append_session_entry(
        &self,
        workspace: &Path,
        chat_id: &str,
        entry: Value,
    ) -> Result<(), StoreError> {
        let workspace_id = self.workspace_id_for_path(workspace.to_string_lossy().as_ref());
        self.append_session_entry_for(&workspace_id, workspace, chat_id, entry)
            .await
    }

    pub async fn append_session_entry_for(
        &self,
        workspace_id: &str,
        workspace: &Path,
        chat_id: &str,
        mut entry: Value,
    ) -> Result<(), StoreError> {
        validate_chat_id(chat_id)?;
        let path = session_path_for(workspace, workspace_id, chat_id);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let is_new = !path.exists();
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await?;

        use tokio::io::AsyncWriteExt;
        if is_new {
            let header = json!({
                "type": "session",
                "version": 1,
                "id": Uuid::new_v4().to_string(),
                "timestamp": Utc::now().timestamp_millis(),
                "cwd": workspace,
                "parent_session": null,
                "delegation_depth": 0,
                "name": null,
                "chat_id": chat_id,
            });
            file.write_all(format!("{header}\n").as_bytes()).await?;
        }

        if let Some(object) = entry.as_object_mut() {
            object
                .entry("id")
                .or_insert_with(|| Value::String(Uuid::new_v4().to_string()));
            object.entry("parent_id").or_insert(Value::Null);
            object
                .entry("timestamp")
                .or_insert_with(|| Value::from(Utc::now().timestamp_millis()));
        }
        file.write_all(format!("{entry}\n").as_bytes()).await?;
        file.flush().await?;
        Ok(())
    }
}

fn note_row(row: sqlx::sqlite::SqliteRow) -> Value {
    let todos = serde_json::from_str::<Value>(&row.get::<String, _>("todos_json"))
        .unwrap_or_else(|_| json!([]));
    json!({
        "id": row.get::<String, _>("id"),
        "scopeType": row.get::<String, _>("scope_type"),
        "scopeId": row.get::<String, _>("scope_id"),
        "workspacePath": row.get::<String, _>("workspace_path"),
        "title": row.get::<String, _>("title"),
        "body": row.get::<String, _>("body"),
        "todos": todos,
        "createdBy": row.get::<String, _>("created_by"),
        "createdAt": row.get::<String, _>("created_at"),
        "updatedAt": row.get::<String, _>("updated_at"),
    })
}

fn normalize_todos(value: &Value) -> Value {
    let items = value.as_array().cloned().unwrap_or_default();
    let normalized: Vec<Value> = items
        .into_iter()
        .filter_map(|item| match item {
            Value::String(text) => {
                let text = text.trim().to_string();
                (!text.is_empty()).then(|| json!({"text": text, "done": false}))
            }
            Value::Object(object) => {
                let text = object
                    .get("text")
                    .or_else(|| object.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                (!text.is_empty()).then(|| {
                    json!({
                        "text": text,
                        "done": object.get("done").and_then(Value::as_bool).unwrap_or(false)
                    })
                })
            }
            _ => None,
        })
        .collect();
    Value::Array(normalized)
}

fn display_role(role: &str) -> String {
    if role == "assistant" {
        "agent".to_string()
    } else {
        role.to_string()
    }
}

/// One card-sized message preview: the latest visible user/agent row with the
/// id needed by copy/rewind, without loading the full conversation.
fn preview_from_row(
    row: &sqlx::sqlite::SqliteRow,
    id_col: &str,
    content_col: &str,
    timestamp_col: &str,
    role_col: &str,
    metadata_col: &str,
) -> Option<Value> {
    let id = row.try_get::<Option<String>, _>(id_col).ok().flatten()?;
    let content = row
        .try_get::<Option<String>, _>(content_col)
        .ok()
        .flatten()
        .unwrap_or_default();
    let timestamp = row
        .try_get::<Option<String>, _>(timestamp_col)
        .ok()
        .flatten()
        .unwrap_or_default();
    let role = row
        .try_get::<Option<String>, _>(role_col)
        .ok()
        .flatten()
        .unwrap_or_else(|| "user".to_string());
    let mut value = json!({
        "id": id,
        "role": display_role(&role),
        "content": content.chars().take(1200).collect::<String>(),
        "timestamp": timestamp,
    });
    if let Some(raw) = row
        .try_get::<Option<String>, _>(metadata_col)
        .ok()
        .flatten()
        && let Ok(metadata) = serde_json::from_str::<Value>(&raw)
        && let Some(kind) = metadata.get("kind").and_then(Value::as_str)
    {
        value["kind"] = Value::String(kind.to_string());
    }
    Some(value)
}

fn validate_chat_id(chat_id: &str) -> Result<(), StoreError> {
    if chat_id.is_empty()
        || !chat_id.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(StoreError::InvalidChatId(chat_id.to_string()));
    }
    Ok(())
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Current time in epoch milliseconds (machine registry timestamps).
pub(crate) fn now_iso_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn title_from(prompt: &str) -> String {
    let title: String = prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(60)
        .collect();
    if title.is_empty() {
        "New Chat".to_string()
    } else {
        title
    }
}

/// Copy a session transcript up to (but not including) the `user_cut`-th user
/// message. Message rows and transcript entries are separate stores, so the
/// cut is expressed in user turns: everything the forked chat's history above
/// the chosen prompt needs is kept, and nothing after it leaks into the model
/// context. A transcript that cannot be parsed is copied whole, matching the
/// pre-fork behaviour rather than dropping history.
fn copy_session_prefix(source: &Path, target: &Path, user_cut: usize) -> std::io::Result<()> {
    let text = std::fs::read_to_string(source)?;
    let mut out = String::with_capacity(text.len());
    let mut seen = 0usize;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            // Unparseable tail: keep the source exactly as it was.
            return std::fs::copy(source, target).map(|_| ());
        };
        let is_user = entry.get("type").and_then(Value::as_str) == Some("message")
            && entry.get("role").and_then(Value::as_str) == Some("user");
        if is_user && seen >= user_cut {
            break;
        }
        if is_user {
            seen += 1;
        }
        out.push_str(line);
        out.push('\n');
    }
    std::fs::write(target, out)
}

async fn table_exists(pool: &SqlitePool, name: &str) -> bool {
    sqlx::query_scalar::<_, String>(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Moves a workspace directory onto its canonical location. A missing
/// source is a no-op; when the destination already exists (three legacy
/// rooms merge into the harness) files are merged in, keeping the
/// destination copy on a name collision.
fn move_workspace_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    if !source.is_dir() {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !target.exists() && std::fs::rename(source, target).is_ok() {
        return Ok(());
    }
    merge_workspace_dir(source, target)?;
    let _ = std::fs::remove_dir_all(source);
    Ok(())
}

fn merge_workspace_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let dest = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            merge_workspace_dir(&entry.path(), &dest)?;
        } else if kind.is_file() && !dest.exists() {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn session_path_for(workspace: &Path, workspace_id: &str, chat_id: &str) -> PathBuf {
    let canonical = canonical_workspace_id(workspace_id);
    let id = if canonical.starts_with("ws-") {
        canonical
    } else {
        "_unregistered".to_string()
    };
    workspace
        .join(".deep_agents")
        .join("sessions")
        .join("project")
        .join(id)
        .join(format!("{chat_id}.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_path_moves_a_project_between_roots() {
        let moved = rebase_path(
            r"D:\MyProject\coffee-shop",
            r"d:\myproject",
            Path::new("/srv/stark-projects"),
        );
        let expected = Path::new("/srv/stark-projects")
            .join("coffee-shop")
            .to_string_lossy()
            .to_string();
        assert_eq!(moved.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn rebase_path_leaves_unrelated_paths_alone() {
        assert!(
            rebase_path(
                r"D:\Other\app",
                r"d:\myproject",
                Path::new("/srv/stark-projects")
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn legacy_reasoning_gets_rollout_timings() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "Timing",
                "model",
            )
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        let relative = ".deep_agents/rollouts/2026/12/01/rollout-timing.jsonl";
        let path = dir.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines = [
            json!({"timestamp":"2026-12-01T17:11:56.220Z","type":"event_msg","payload":{"type":"turn_started","turn_id":"t1"}}),
            json!({"timestamp":"2026-12-01T17:12:02.285Z","type":"response_item","payload":{"type":"reasoning","summary":[{"text":"Weigh the options"}],"content":"Weigh the options"}}),
            json!({"timestamp":"2026-12-01T17:12:03.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","name":"delegate","output":"ok","is_error":false}}),
            json!({"timestamp":"2026-12-01T17:12:04.500Z","type":"response_item","payload":{"type":"reasoning","summary":[{"text":"Relay briefly"}],"content":"Relay briefly"}}),
            json!({"timestamp":"2026-12-01T17:12:05.000Z","type":"event_msg","payload":{"type":"turn_complete","turn_id":"t1"}}),
        ];
        let text = lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, text).unwrap();
        store
            .record_rollout(&chat_id, relative, 5, None)
            .await
            .unwrap();
        store
            .append_message_with_metadata(
                &chat_id,
                "agent",
                "answer",
                false,
                Some(&json!({"liveTimeline":[
                    {"type":"reasoning","text":"Weigh the options"},
                    {"type":"tool","ev":{"id":"t","name":"delegate","status":"done"}},
                    {"type":"reasoning","text":"Relay briefly"},
                    {"type":"text","text":"answer"}
                ]})),
            )
            .await
            .unwrap();
        sqlx::query("DELETE FROM _stark_migrations WHERE namespace = 'chats' AND version = 3")
            .execute(&store.pool)
            .await
            .unwrap();
        store.backfill_reasoning_timings().await.unwrap();
        let metadata: String = sqlx::query_scalar(
            "SELECT metadata_json FROM messages WHERE chat_id = ? ORDER BY rowid DESC LIMIT 1",
        )
        .bind(&chat_id)
        .fetch_one(&store.pool)
        .await
        .unwrap();
        let metadata: Value = serde_json::from_str(&metadata).unwrap();
        let timeline = metadata["liveTimeline"].as_array().unwrap();
        assert_eq!(timeline[0]["ms"], json!(6065));
        assert_eq!(timeline[2]["ms"], json!(1500));
    }

    #[tokio::test]
    async fn fork_chat_copies_messages_and_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let chat = store
            .create_chat("ws-harness", &workspace, "Source", "model")
            .await
            .unwrap();
        let source_id = chat["id"].as_str().unwrap().to_string();
        store
            .append_message(&source_id, "user", "hello", false)
            .await
            .unwrap();
        store
            .append_session_entry_for(
                "ws-harness",
                dir.path(),
                &source_id,
                json!({"type": "message", "role": "user", "content": "hello"}),
            )
            .await
            .unwrap();

        let fork = store
            .fork_chat("ws-harness", &workspace, &source_id, "", None)
            .await
            .unwrap();
        let fork_id = fork["id"].as_str().unwrap().to_string();
        assert_ne!(fork_id, source_id);
        assert_eq!(fork["title"], "Source (fork)");
        assert_eq!(
            store.get_chat(&fork_id).await.unwrap().unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .read_session_entries("ws-harness", dir.path(), &fork_id)
                .await
                .unwrap()
                .len(),
            1
        );
        // The source chat is untouched.
        assert_eq!(
            store.get_chat(&source_id).await.unwrap().unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn fork_chat_before_keeps_only_the_history_above_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let chat = store
            .create_chat("ws-harness", &workspace, "Source", "model")
            .await
            .unwrap();
        let source_id = chat["id"].as_str().unwrap().to_string();
        let mut ids = Vec::new();
        for (role, text) in [
            ("user", "first"),
            ("agent", "answer one"),
            ("user", "second"),
            ("agent", "answer two"),
        ] {
            let message = store
                .append_message(&source_id, role, text, false)
                .await
                .unwrap();
            ids.push(message);
            store
                .append_session_entry_for(
                    "ws-harness",
                    dir.path(),
                    &source_id,
                    json!({"type": "message", "role": role, "content": text}),
                )
                .await
                .unwrap();
        }

        let fork = store
            .fork_chat("ws-harness", &workspace, &source_id, "", Some(&ids[2]))
            .await
            .unwrap();
        let fork_id = fork["id"].as_str().unwrap();
        let messages = store.get_chat(fork_id).await.unwrap().unwrap();
        assert_eq!(messages["messages"].as_array().unwrap().len(), 2);
        assert_eq!(messages["messages"][0]["content"], "first");
        assert_eq!(messages["messages"][1]["content"], "answer one");
        let transcript = store
            .read_session_entries("ws-harness", dir.path(), fork_id)
            .await
            .unwrap();
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[1]["content"], "answer one");
        // The source still holds the full turn.
        assert_eq!(
            store.get_chat(&source_id).await.unwrap().unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert!(
            store
                .fork_chat("ws-harness", &workspace, &source_id, "", Some("missing"))
                .await
                .is_err()
        );

        // Forking before the first prompt opens an empty history, header only.
        let empty = store
            .fork_chat("ws-harness", &workspace, &source_id, "", Some(&ids[0]))
            .await
            .unwrap();
        let empty_id = empty["id"].as_str().unwrap();
        assert_eq!(
            store.get_chat(empty_id).await.unwrap().unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert!(
            store
                .read_session_entries("ws-harness", dir.path(), empty_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn notes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let note = store
            .create_note(
                "chat",
                "chat-1",
                "Title",
                "Body",
                &json!(["one", {"text": "two", "done": true}]),
            )
            .await
            .unwrap();
        let id = note["id"].as_str().unwrap();
        assert_eq!(note["todos"][0]["text"], "one");
        assert_eq!(note["todos"][1]["done"], true);

        let notes = store.list_notes("chat", "chat-1").await;
        assert_eq!(notes.len(), 1);

        let updated = store
            .update_note(id, Some("Renamed"), None, Some(&json!(["done"])))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated["title"], "Renamed");
        assert_eq!(updated["todos"][0]["text"], "done");

        assert!(store.delete_note(id).await.unwrap());
        assert!(store.list_notes("chat", "chat-1").await.is_empty());
    }

    #[tokio::test]
    async fn truncate_and_mode_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat("ws-harness", "", "Mode", "mock")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap();
        let first = store
            .add_message(chat_id, "user", "one", None)
            .await
            .unwrap();
        store
            .add_message(chat_id, "assistant", "two", None)
            .await
            .unwrap();
        let last = store
            .add_message(chat_id, "user", "three", None)
            .await
            .unwrap();

        assert_eq!(
            store.chat_mode(chat_id).await.unwrap().as_deref(),
            Some("build")
        );
        assert!(store.set_chat_mode(chat_id, "plan").await.unwrap());
        assert_eq!(
            store.chat_mode(chat_id).await.unwrap().as_deref(),
            Some("plan")
        );

        let (prompt, removed) = store
            .truncate_from_message(chat_id, last["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prompt, "three");
        assert_eq!(removed.len(), 1);
        assert_eq!(
            store.get_chat(chat_id).await.unwrap().unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let (prompt, removed) = store
            .truncate_from_message(chat_id, first["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prompt, "one");
        assert_eq!(removed.len(), 2);
        assert!(
            store.get_chat(chat_id).await.unwrap().unwrap()["messages"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn chat_crud_uses_workspace_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let registry = WorkspaceRegistry::new(dir.path());
        let record = registry
            .add(project.to_string_lossy().as_ref(), "Project")
            .unwrap();

        let store = ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(&record.id, &record.path, "New Chat", "mock")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap();

        store
            .add_message(chat_id, "user", "hello", None)
            .await
            .unwrap();
        store.update_chat_title(chat_id, "Renamed").await.unwrap();

        let chats = store.list_chats(&record.id).await;
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0]["title"], "Renamed");
        assert_eq!(chats[0]["messageCount"], 1);
        assert_eq!(chats[0]["lastMessage"], "hello");
        assert_eq!(
            store.chat_workspace_id(chat_id).await.unwrap().as_deref(),
            Some(record.id.as_str())
        );
        assert_eq!(store.chat_affinity(chat_id).await.unwrap(), chat_id);

        let loaded = store.get_chat(chat_id).await.unwrap().unwrap();
        assert_eq!(loaded["messages"][0]["content"], "hello");
        assert!(loaded.get("agentKey").is_none());
        store.set_chat_agent(chat_id, "backend").await.unwrap();
        let loaded = store.get_chat(chat_id).await.unwrap().unwrap();
        assert_eq!(loaded["agentKey"], "backend");
        store
            .set_chat_agent_with_hash(chat_id, "backend", Some("sha256:test"))
            .await
            .unwrap();
        assert_eq!(
            store.chat_agent_hash(chat_id).await.unwrap().as_deref(),
            Some("sha256:test")
        );
        let loaded = store.get_chat(chat_id).await.unwrap().unwrap();
        assert_eq!(loaded["agentHash"], "sha256:test");
        assert!(store.delete_chat(chat_id).await.unwrap());
        assert!(store.list_chats(&record.id).await.is_empty());
    }

    #[tokio::test]
    async fn legacy_virtual_workspaces_migrate_to_canonical_projects() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = ChatStore::open(dir.path()).await.unwrap();
            for (id, workspace, path) in [
                ("chat-old1", "_general", ""),
                ("chat-old2", "_personal", "_personal"),
                ("chat-old3", "_dfd", "_dfd"),
            ] {
                sqlx::query(
                    "INSERT INTO chats (id, workspace_id, workspace_path, title, model, created_at, updated_at) VALUES (?, ?, ?, 'Old', 'm', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                )
                .bind(id)
                .bind(workspace)
                .bind(path)
                .execute(&store.pool)
                .await
                .unwrap();
            }
            store.close().await;
        }
        let deep = dir.path().join(".deep_agents");
        for (relative, text) in [
            ("sessions/general/_general/chat-old1.jsonl", "one"),
            ("sessions/personal/_personal/chat-old2.jsonl", "two"),
            ("sessions/dfd/_dfd/chat-old3.jsonl", "three"),
            ("memory/_personal/MEMORY.md", "mem"),
            ("uploads/_house/chat-old9/f.txt", "upload"),
        ] {
            let path = deep.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        let store = ChatStore::open(dir.path()).await.unwrap();
        let harness_chats = store.list_chats(HARNESS_WORKSPACE_ID).await;
        let ids: Vec<&str> = harness_chats
            .iter()
            .filter_map(|chat| chat["id"].as_str())
            .collect();
        assert!(
            ids.contains(&"chat-old1") && ids.contains(&"chat-old2"),
            "{ids:?}"
        );
        // Legacy ids still resolve at the boundary.
        assert_eq!(
            store.list_chats("_general").await.len(),
            harness_chats.len()
        );
        let dfd = store.get_chat("chat-old3").await.unwrap().unwrap();
        assert_eq!(dfd["workspaceId"], DFD_WORKSPACE_ID);
        assert!(dfd["workspacePath"].as_str().unwrap().ends_with("_dfd"));

        assert!(
            deep.join("sessions/project/ws-harness/chat-old1.jsonl")
                .is_file()
        );
        assert!(
            deep.join("sessions/project/ws-harness/chat-old2.jsonl")
                .is_file()
        );
        assert!(
            deep.join("sessions/project/ws-dfd/chat-old3.jsonl")
                .is_file()
        );
        assert!(deep.join("uploads/ws-harness/chat-old9/f.txt").is_file());
        assert!(!deep.join("sessions/general/_general").exists());
        // The deleted memory concept is not migrated; stale files stay inert.
        assert!(deep.join("memory/_personal/MEMORY.md").is_file());

        let backups = deep.join("backups");
        let backed_up = std::fs::read_dir(&backups)
            .map(|mut entries| {
                entries.any(|entry| {
                    entry
                        .ok()
                        .and_then(|entry| entry.file_name().into_string().ok())
                        .is_some_and(|name| name.starts_with("pre-workspace-migration-"))
                })
            })
            .unwrap_or(false);
        assert!(backed_up, "pre-migration backup written");

        let registry = WorkspaceRegistry::new(dir.path());
        let names: Vec<String> = registry.list().iter().map(|r| r.id.clone()).collect();
        assert!(
            names.iter().any(|id| id == HARNESS_WORKSPACE_ID),
            "{names:?}"
        );
        assert_eq!(
            registry.get(DFD_WORKSPACE_ID).unwrap().agent_key.as_deref(),
            Some("dfd")
        );

        // Reopening is a no-op: canonical projects exist exactly once.
        store.close().await;
        let again = ChatStore::open(dir.path()).await.unwrap();
        assert_eq!(WorkspaceRegistry::new(dir.path()).list().len(), 2);
        assert_eq!(again.list_chats(HARNESS_WORKSPACE_ID).await.len(), 2);
    }

    #[tokio::test]
    async fn workspace_agent_binding_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        assert!(
            store
                .workspace_agent_binding("C:/work")
                .await
                .unwrap()
                .is_none()
        );
        store
            .set_workspace_agent_binding("C:/work", "Backend")
            .await
            .unwrap();
        assert_eq!(
            store
                .workspace_agent_binding("C:/work")
                .await
                .unwrap()
                .as_deref(),
            Some("backend")
        );
        store
            .clear_workspace_agent_binding("C:/work")
            .await
            .unwrap();
        assert!(
            store
                .workspace_agent_binding("C:/work")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn audit_events_round_trip_and_filter() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .record_audit(
                Some("chat-a"),
                Some("run-1"),
                "acl_denied",
                Some("bash"),
                Some("C:/work"),
                &json!({"reason": "read_only"}),
            )
            .await
            .unwrap();
        store
            .record_audit(
                Some("chat-b"),
                None,
                "route_decision",
                Some("backend"),
                None,
                &json!({"workspace_kind": "coding"}),
            )
            .await
            .unwrap();
        let all = store.list_audit(20, None, None, None).await.unwrap();
        assert_eq!(all.len(), 2);
        let denied = store
            .list_audit(20, Some("acl_denied"), None, None)
            .await
            .unwrap();
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0]["subject"], "bash");
        assert_eq!(denied[0]["detail"]["reason"], "read_only");
        let chat = store
            .list_audit(20, None, Some("chat-b"), None)
            .await
            .unwrap();
        assert_eq!(chat.len(), 1);
        assert_eq!(chat[0]["kind"], "route_decision");
    }

    #[tokio::test]
    async fn child_chat_keeps_parent_link_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_child_chat("_general", "", "Delegated task", "mock", "parent-chat")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap();
        assert!(chat_id.starts_with("del-"));
        assert_eq!(chat["title"], "Delegated task");
        let loaded = store.get_chat(chat_id).await.unwrap().unwrap();
        assert_eq!(loaded["parentChatId"], "parent-chat");
        assert_eq!(loaded["title"], "Delegated task");
        assert_eq!(store.chat_affinity(chat_id).await.unwrap(), "parent-chat");
    }

    #[tokio::test]
    async fn session_entries_are_plain_message_projection() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        for entry in [
            json!({"type": "message", "role": "user", "content": "old"}),
            json!({"type": "compaction", "summary": "ignored here"}),
            json!({"type": "message", "role": "user", "content": "after"}),
        ] {
            store
                .append_session_entry_for("_general", dir.path(), "chat-proj", entry)
                .await
                .unwrap();
        }
        let entries = store
            .read_session_entries("_general", dir.path(), "chat-proj")
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["content"], "old");
        assert_eq!(entries[1]["content"], "after");
    }

    #[tokio::test]
    async fn ensure_chat_preserves_an_existing_canonical_model() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat(
                "chat-model",
                "ws",
                dir.path().to_string_lossy().as_ref(),
                "opencode/mock",
                "Hello",
            )
            .await
            .unwrap();
        store
            .ensure_chat(
                "chat-model",
                "ws",
                dir.path().to_string_lossy().as_ref(),
                "mock",
                "Hello again",
            )
            .await
            .unwrap();
        let chat = store.get_chat("chat-model").await.unwrap().unwrap();
        assert_eq!(chat["model"], "opencode/mock");
    }

    #[tokio::test]
    async fn chat_round_trip_and_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat(
                "chat-1",
                "_general",
                dir.path().to_string_lossy().as_ref(),
                "mock",
                "Hello",
            )
            .await
            .unwrap();
        store
            .append_message("chat-1", "user", "Hello", false)
            .await
            .unwrap();
        store
            .append_message("chat-1", "assistant", "Hi there", false)
            .await
            .unwrap();

        let history = store.history("chat-1", 10).await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].content, "Hello");
        assert_eq!(history[1].role, "assistant");

        let prompts = store.recent_user_prompts(10).await.unwrap();
        assert_eq!(prompts, vec!["Hello"]);

        store
            .append_session_entry_for(
                "_general",
                dir.path(),
                "chat-1",
                json!({"type": "message", "role": "user", "content": "Hello"}),
            )
            .await
            .unwrap();
        let path = session_path_for(dir.path(), "_general", "chat-1");
        let raw = tokio::fs::read_to_string(path).await.unwrap();
        assert!(raw.contains("\"type\":\"session\""));
        assert!(raw.contains("\"role\":\"user\""));
    }

    #[tokio::test]
    async fn internal_wake_prompts_never_surface_in_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat(
                "chat-internal",
                "_general",
                dir.path().to_string_lossy().as_ref(),
                "mock",
                "Hello",
            )
            .await
            .unwrap();
        // Legacy rows may already exist in the wild; the open-time cleanup
        // deletes them even when inserted directly.
        for content in [
            "Hello",
            "[AGENT RESULT] workspace:_general:developer · Developer · completed chat: del-1 4 Review the child result and continue.",
            "[GROUP RESULT] project=p item=i (t) status=completed\n\nreport",
            "[DELEGATION RESULT] job done",
        ] {
            store
                .append_message("chat-internal", "user", content, false)
                .await
                .unwrap();
        }
        // Simulate a pre-fix database by re-running the cleanup path.
        let _ = sqlx::query(
            "DELETE FROM messages WHERE role = 'user' AND (content LIKE '[AGENT RESULT]%' OR content LIKE '[GROUP RESULT]%' OR content LIKE '[DELEGATION RESULT]%')",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        let history = store.history("chat-internal", 10).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "Hello");
        let prompts = store.recent_user_prompts(10).await.unwrap();
        assert_eq!(prompts, vec!["Hello"]);
    }

    #[tokio::test]
    async fn chat_summaries_carry_the_latest_exchange_for_canvas_cards() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat(
                "chat-preview",
                "_general",
                dir.path().to_string_lossy().as_ref(),
                "mock",
                "Hello",
            )
            .await
            .unwrap();
        store
            .append_message("chat-preview", "user", "first prompt", false)
            .await
            .unwrap();
        store
            .append_message("chat-preview", "assistant", "first answer", false)
            .await
            .unwrap();
        store
            .append_message("chat-preview", "user", "second prompt", false)
            .await
            .unwrap();
        store
            .append_message("chat-preview", "assistant", "second answer", false)
            .await
            .unwrap();
        let chats = store.list_chats("_general").await;
        let summary = chats
            .iter()
            .find(|chat| chat["id"] == "chat-preview")
            .expect("summary");
        assert_eq!(summary["lastUser"]["content"], "second prompt");
        assert_eq!(summary["lastUser"]["role"], "user");
        assert!(summary["lastUser"]["id"].as_str().is_some());
        assert_eq!(summary["lastAgent"]["content"], "second answer");
        assert_eq!(summary["lastAgent"]["role"], "agent");

        let all = store.all_chats().await;
        let summary = all
            .iter()
            .find(|chat| chat["id"] == "chat-preview")
            .expect("global summary");
        assert_eq!(summary["lastUser"]["content"], "second prompt");
        assert_eq!(summary["lastAgent"]["content"], "second answer");
    }

    #[tokio::test]
    async fn message_metadata_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat(
                "chat-meta",
                "_general",
                dir.path().to_string_lossy().as_ref(),
                "mock",
                "Hello",
            )
            .await
            .unwrap();
        let metadata = json!({
            "thinking": "partial reasoning",
            "liveTimeline": [{"kind": "reasoning", "text": "partial reasoning"}],
            "stopped": true,
        });
        store
            .append_message_with_metadata(
                "chat-meta",
                "assistant",
                "partial",
                false,
                Some(&metadata),
            )
            .await
            .unwrap();
        let chat = store.get_chat("chat-meta").await.unwrap().unwrap();
        let messages = chat["messages"].as_array().cloned().unwrap_or_default();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["metadata"]["thinking"], "partial reasoning");
        assert_eq!(messages[0]["metadata"]["stopped"], true);
        // History projection excludes trace-only fields but keeps content.
        let history = store.history("chat-meta", 10).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "partial");
    }

    #[tokio::test]
    async fn duplicate_agent_rows_merge_reasoning_timeline_and_usage() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .ensure_chat(
                "chat-merge",
                "_general",
                dir.path().to_string_lossy().as_ref(),
                "mock",
                "Merge",
            )
            .await
            .unwrap();
        store
            .append_message_with_metadata(
                "chat-merge",
                "assistant",
                "Hey — Orchestrator here.",
                false,
                Some(&json!({
                    "thinking": "Bare liveness probe; answer briefly."
                })),
            )
            .await
            .unwrap();
        store
            .append_message_with_metadata(
                "chat-merge",
                "assistant",
                "Hey — Orchestrator here.",
                false,
                Some(&json!({
                    "duration": "3s",
                    "liveTimeline": [{
                        "type": "reasoning",
                        "text": "Bare liveness probe; answer briefly."
                    }],
                    "thinking": "Bare liveness probe; answer briefly."
                })),
            )
            .await
            .unwrap();
        store
            .append_message_with_metadata(
                "chat-merge",
                "assistant",
                "Hey — Orchestrator here.",
                true,
                Some(&json!({
                    "isTrace": true,
                    "steps": [],
                    "usage": {"total_input_tokens": 10, "total_output_tokens": 4}
                })),
            )
            .await
            .unwrap();

        let chat = store.get_chat("chat-merge").await.unwrap().unwrap();
        let messages = chat["messages"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            messages.len(),
            1,
            "duplicate rows should collapse: {messages:?}"
        );
        let metadata = &messages[0]["metadata"];
        assert_eq!(
            metadata["thinking"],
            json!("Bare liveness probe; answer briefly.")
        );
        assert_eq!(metadata["duration"], json!("3s"));
        assert_eq!(
            metadata["liveTimeline"]
                .as_array()
                .map(Vec::len)
                .unwrap_or_default(),
            1
        );
        assert_eq!(metadata["usage"]["total_input_tokens"], json!(10));
        assert_eq!(metadata["isTrace"], json!(true));
    }

    #[tokio::test]
    async fn rollout_index_records_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        store
            .record_rollout(
                "chat-roll",
                ".deep_agents/rollouts/chat-roll.jsonl",
                7,
                None,
            )
            .await
            .unwrap();
        let info = store.rollout_info("chat-roll").await.unwrap().unwrap();
        assert_eq!(info["last_ordinal"], 7);
        assert!(info["path"].as_str().unwrap().contains("chat-roll.jsonl"));
    }

    #[tokio::test]
    async fn backup_database_is_idempotent_for_the_same_day() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let chat = store
            .create_chat("_general", &workspace, "Backup", "model")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        store
            .append_message(&chat_id, "user", "hello", false)
            .await
            .unwrap();
        let first = store.backup_database().await.unwrap();
        let before = tokio::fs::read(&first).await.unwrap();
        assert!(!before.is_empty());
        // A restart restarts this loop; it must not delete and re-VACUUM a
        // good snapshot from earlier today.
        let second = store.backup_database().await.unwrap();
        assert_eq!(first, second);
        let after = tokio::fs::read(&second).await.unwrap();
        assert_eq!(before, after);

        // A valid header does not make a complete database: truncating the
        // snapshot must cause a fresh backup instead of trusting it.
        let mut truncated = after.clone();
        truncated.truncate(32);
        tokio::fs::write(&second, &truncated).await.unwrap();
        let repaired = store.backup_database().await.unwrap();
        assert_eq!(second, repaired);
        let repaired_bytes = tokio::fs::read(&repaired).await.unwrap();
        assert!(repaired_bytes.len() > 32);
    }

    #[test]
    fn sqlite_busy_codes_are_retryable() {
        for code in ["5", "517", "6", "262", "SQLITE_BUSY", "SQLITE_LOCKED"] {
            assert!(sqlite_code_is_busy(code), "{code}");
        }
        for code in ["19", "SQLITE_CONSTRAINT", ""] {
            assert!(!sqlite_code_is_busy(code), "{code}");
        }
    }

    #[tokio::test]
    async fn existing_chat_database_is_baselined_and_columns_added() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".deep_agents").join("chats.db");
        tokio::fs::create_dir_all(db.parent().unwrap())
            .await
            .unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlite_options(&db, true))
            .await
            .unwrap();
        // The pre-migration schema: no parent_chat_id, parent_workspace_id,
        // or token_usage_json, and no version table.
        sqlx::query(
            r#"
            CREATE TABLE chats (
                id TEXT PRIMARY KEY,
                workspace_id TEXT,
                workspace_path TEXT,
                title TEXT,
                model TEXT,
                created_at TEXT,
                updated_at TEXT,
                message_count INTEGER DEFAULT 0,
                mode TEXT DEFAULT 'build',
                pinned INTEGER DEFAULT 0,
                tasks_json TEXT
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO chats (id, title) VALUES ('chat-old', 'Old')")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let store = ChatStore::open(dir.path()).await.unwrap();
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('chats')")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        for column in ["parent_chat_id", "parent_workspace_id", "token_usage_json"] {
            assert!(columns.iter().any(|value| value == column), "{column}");
        }
        let version: i64 = sqlx::query_scalar(
            "SELECT MAX(version) FROM _stark_migrations WHERE namespace = 'chats'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(version, 3);
        let title: String = sqlx::query_scalar("SELECT title FROM chats WHERE id = 'chat-old'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(title, "Old");
        store.close().await;
    }

    #[tokio::test]
    async fn close_checkpoints_and_truncates_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let chat = store
            .create_chat("_general", &workspace, "Close", "model")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        store
            .append_message(&chat_id, "user", "checkpoint me", false)
            .await
            .unwrap();
        let wal = dir.path().join(".deep_agents").join("chats.db-wal");
        assert!(wal.is_file(), "the write should create a WAL");
        store.close().await;
        let remaining = std::fs::metadata(&wal).map(|meta| meta.len()).unwrap_or(0);
        assert_eq!(remaining, 0, "close must checkpoint the WAL");
    }

    #[tokio::test]
    async fn concurrent_appends_do_not_fail_with_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let chat = store
            .create_chat("_general", &workspace, "Concurrent", "model")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        let mut tasks = Vec::new();
        for worker in 0..8 {
            let store = store.clone();
            let chat_id = chat_id.clone();
            tasks.push(tokio::spawn(async move {
                for item in 0..10 {
                    store
                        .append_message(&chat_id, "user", &format!("worker-{worker}-{item}"), false)
                        .await
                        .unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(store.history(&chat_id, 200).await.unwrap().len(), 80);
        store.close().await;
    }

    #[tokio::test]
    async fn merge_chat_snapshot_keeps_local_messages_and_reports_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let chat = store
            .create_chat("_general", &workspace, "Merge", "model")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        store
            .append_message(&chat_id, "user", "local only", false)
            .await
            .unwrap();
        let mut snapshot = store.get_chat(&chat_id).await.unwrap().unwrap();
        let messages = snapshot["messages"].as_array_mut().unwrap();
        messages.push(json!({
            "id": "msg-cloud1",
            "role": "agent",
            "content": "cloud reply",
            "timestamp": "2026-12-02T00:00:00Z"
        }));
        let report = store
            .merge_chat_snapshot(&snapshot, "_general", &workspace, None, false)
            .await
            .unwrap();
        assert_eq!(report.inserted, 1);
        let merged = store.get_chat(&chat_id).await.unwrap().unwrap();
        let text = merged["messages"].to_string();
        assert!(text.contains("local only"));
        assert!(text.contains("cloud reply"));

        let mut conflicting = merged.clone();
        conflicting["messages"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|message| message["id"] == "msg-cloud1")
            .unwrap()["content"] = json!("changed on cloud");
        let report = store
            .merge_chat_snapshot(&conflicting, "_general", &workspace, None, false)
            .await
            .unwrap();
        assert_eq!(report.conflicts, 1);
        let unchanged = store.get_chat(&chat_id).await.unwrap().unwrap();
        assert!(unchanged["messages"].to_string().contains("cloud reply"));
        store
            .merge_chat_snapshot(&conflicting, "_general", &workspace, None, true)
            .await
            .unwrap();
        let replaced = store.get_chat(&chat_id).await.unwrap().unwrap();
        assert!(
            replaced["messages"]
                .to_string()
                .contains("changed on cloud")
        );
        store.close().await;
    }
}
