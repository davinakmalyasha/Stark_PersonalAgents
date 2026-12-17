//! Durable shell command records (upstream `Shell.Info`).
//!
//! One row per shell command created through the Shell service: capture
//! metadata, lifecycle status, and the output file path. Output bytes live
//! in `.deep_agents/shell/<id>.out`; rows are the index over them. This
//! mirrors `vendor/opencode/packages/core/src/shell.ts` + the
//! `@opencode/schema` Shell contract (`sh_…` ids, statuses
//! running/exited/timeout/killed).

use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Row, SqlitePool};

use crate::StoreError;

pub const SHELL_DIR: &str = "shell";
/// Upstream retention for finished shell records and their output files.
pub const SHELL_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
/// Upstream cap on retained exited shells (non-retained ones are evicted).
pub const SHELL_EXITED_LIMIT: usize = 25;

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn new_shell_id() -> String {
    // Upstream ids are `sh_` + an ascending identifier; uniqueness and the
    // prefix are the contract, ordering is not observable by clients.
    format!("sh_{}", &uuid::Uuid::new_v4().simple().to_string()[..26])
}

#[derive(Clone, Debug)]
pub struct ShellRecord {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub shell: String,
    pub file: String,
    pub pid: Option<i64>,
    pub status: String,
    pub exit: Option<i64>,
    pub signal: Option<String>,
    pub killed: Option<String>,
    pub metadata: Value,
    pub tool_call: Option<Value>,
    pub session_id: Option<String>,
    pub call_id: Option<String>,
    pub timeout_deadline_ms: Option<i64>,
    pub stop_reason: Option<String>,
    pub retain: bool,
    pub started_ms: i64,
    pub completed_ms: Option<i64>,
    pub read_cursor: i64,
}

impl ShellRecord {
    /// Upstream `Shell.Info` wire shape.
    pub fn to_info_json(&self) -> Value {
        let mut info = json!({
            "id": self.id,
            "status": self.status,
            "command": self.command,
            "cwd": self.cwd,
            "shell": self.shell,
            "file": self.file,
            "metadata": self.metadata,
            "time": {
                "started": self.started_ms,
            },
        });
        if let Some(pid) = self.pid {
            info["pid"] = json!(pid);
        }
        if let Some(exit) = self.exit {
            info["exit"] = json!(exit);
        }
        if let Some(signal) = &self.signal {
            info["signal"] = json!(signal);
        }
        if let Some(completed) = self.completed_ms {
            info["time"]["completed"] = json!(completed);
        }
        info
    }

    pub fn is_terminal(&self) -> bool {
        self.status != "running"
    }
}

fn row_record(row: &sqlx::sqlite::SqliteRow) -> ShellRecord {
    let parse = |column: &str| -> Value {
        row.try_get::<Option<String>, _>(column)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)
    };
    let metadata = parse("metadata_json");
    ShellRecord {
        id: row.get("id"),
        command: row.try_get("command").unwrap_or_default(),
        cwd: row.try_get("cwd").unwrap_or_default(),
        shell: row.try_get("shell").unwrap_or_default(),
        file: row.try_get("file").unwrap_or_default(),
        pid: row.try_get("pid").ok().flatten(),
        status: row.try_get("status").unwrap_or_default(),
        exit: row.try_get("exit_code").ok().flatten(),
        signal: row.try_get("signal").ok().flatten(),
        killed: row.try_get("killed").ok().flatten(),
        metadata: if metadata.is_null() {
            json!({})
        } else {
            metadata
        },
        tool_call: parse("tool_call_json").null_if(),
        session_id: row.try_get("session_id").ok().flatten(),
        call_id: row.try_get("call_id").ok().flatten(),
        timeout_deadline_ms: row.try_get("timeout_deadline_ms").ok().flatten(),
        stop_reason: row.try_get("stop_reason").ok().flatten(),
        retain: row.try_get::<i64, _>("retain").unwrap_or(0) != 0,
        started_ms: row.try_get("started_ms").unwrap_or(0),
        completed_ms: row.try_get("completed_ms").ok().flatten(),
        read_cursor: row.try_get("read_cursor").unwrap_or(0),
    }
}

trait NullIf {
    fn null_if(self) -> Option<Value>;
}
impl NullIf for Value {
    fn null_if(self) -> Option<Value> {
        if self.is_null() { None } else { Some(self) }
    }
}

#[derive(Clone)]
pub struct ShellStore {
    pool: SqlitePool,
    root: PathBuf,
}

impl ShellStore {
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = root.into();
        let db_path = root.join(".deep_agents").join("chats.db");
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let options = crate::sqlite_options(&db_path, true);
        let pool = SqlitePoolOptions::new()
            .max_connections(3)
            .connect_with(options)
            .await?;
        let store = Self { pool, root };
        store.init().await?;
        Ok(store)
    }

    async fn init(&self) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS shell_commands (
                id TEXT PRIMARY KEY,
                command TEXT NOT NULL,
                cwd TEXT NOT NULL,
                shell TEXT NOT NULL,
                file TEXT NOT NULL,
                pid INTEGER,
                status TEXT NOT NULL,
                exit_code INTEGER,
                signal TEXT,
                killed TEXT,
                metadata_json TEXT,
                tool_call_json TEXT,
                session_id TEXT,
                call_id TEXT,
                timeout_deadline_ms INTEGER,
                stop_reason TEXT,
                retain INTEGER NOT NULL DEFAULT 0,
                started_ms INTEGER NOT NULL,
                completed_ms INTEGER,
                read_cursor INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS ix_shell_commands_status ON shell_commands(status, started_ms)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS ix_shell_commands_session ON shell_commands(session_id, started_ms)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS ix_shell_commands_tool_call ON shell_commands(session_id, call_id)",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory holding capture files (`<harness>/.deep_agents/shell`).
    pub fn shell_dir(&self) -> PathBuf {
        self.root.join(".deep_agents").join(SHELL_DIR)
    }

    pub fn output_path(&self, id: &str) -> PathBuf {
        self.shell_dir().join(format!("{id}.out"))
    }

    pub async fn create(&self, record: &ShellRecord) -> Result<(), StoreError> {
        let now = now_iso();
        sqlx::query(
            r#"
            INSERT INTO shell_commands
                (id, command, cwd, shell, file, pid, status, exit_code, signal, killed,
                 metadata_json, tool_call_json, session_id, call_id, timeout_deadline_ms,
                 stop_reason, retain, started_ms, completed_ms, read_cursor, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&record.id)
        .bind(&record.command)
        .bind(&record.cwd)
        .bind(&record.shell)
        .bind(&record.file)
        .bind(record.pid)
        .bind(&record.status)
        .bind(record.exit)
        .bind(&record.signal)
        .bind(&record.killed)
        .bind(record.metadata.to_string())
        .bind(record.tool_call.as_ref().map(Value::to_string))
        .bind(&record.session_id)
        .bind(&record.call_id)
        .bind(record.timeout_deadline_ms)
        .bind(&record.stop_reason)
        .bind(i64::from(record.retain))
        .bind(record.started_ms)
        .bind(record.completed_ms)
        .bind(record.read_cursor)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Result<Option<ShellRecord>, StoreError> {
        let row = sqlx::query("SELECT * FROM shell_commands WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(row_record))
    }

    pub async fn list_running(&self) -> Result<Vec<ShellRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT * FROM shell_commands WHERE status = 'running' ORDER BY started_ms ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_record).collect())
    }

    /// Rows finished as killed with a specific reason at/after a
    /// completion timestamp (the boot shell sweep finds shells the
    /// local manager reconciled at startup).
    pub async fn list_killed_since(
        &self,
        killed_reason: &str,
        since_ms: i64,
    ) -> Result<Vec<ShellRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT * FROM shell_commands WHERE status = 'killed' AND killed = ? AND completed_ms >= ? ORDER BY completed_ms ASC",
        )
        .bind(killed_reason)
        .bind(since_ms)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_record).collect())
    }

    pub async fn list_by_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<ShellRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT * FROM shell_commands WHERE session_id = ? ORDER BY started_ms DESC LIMIT ?",
        )
        .bind(session_id)
        .bind(limit.max(1) as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_record).collect())
    }

    pub async fn by_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
    ) -> Result<Option<ShellRecord>, StoreError> {
        let row = sqlx::query(
            "SELECT * FROM shell_commands WHERE session_id = ? AND call_id = ? ORDER BY started_ms DESC LIMIT 1",
        )
        .bind(session_id)
        .bind(call_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(row_record))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finish(
        &self,
        id: &str,
        status: &str,
        exit: Option<i64>,
        signal: Option<&str>,
        killed: Option<&str>,
        completed_ms: i64,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE shell_commands SET status = ?, exit_code = ?, signal = ?, killed = ?, completed_ms = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(exit)
        .bind(signal)
        .bind(killed)
        .bind(completed_ms)
        .bind(now_iso())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_pid(&self, id: &str, pid: i64) -> Result<(), StoreError> {
        sqlx::query("UPDATE shell_commands SET pid = ?, updated_at = ? WHERE id = ?")
            .bind(pid)
            .bind(now_iso())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_timeout_deadline(
        &self,
        id: &str,
        deadline_ms: Option<i64>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE shell_commands SET timeout_deadline_ms = ?, updated_at = ? WHERE id = ?",
        )
        .bind(deadline_ms)
        .bind(now_iso())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_stop_reason(&self, id: &str, reason: &str) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE shell_commands SET stop_reason = ?, timeout_deadline_ms = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(reason)
        .bind(now_iso())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_retain(&self, id: &str, retain: bool) -> Result<(), StoreError> {
        sqlx::query("UPDATE shell_commands SET retain = ?, updated_at = ? WHERE id = ?")
            .bind(i64::from(retain))
            .bind(now_iso())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_read_cursor(&self, id: &str, cursor: i64) -> Result<(), StoreError> {
        sqlx::query("UPDATE shell_commands SET read_cursor = ?, updated_at = ? WHERE id = ?")
            .bind(cursor)
            .bind(now_iso())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes the record row, returning its output file path.
    pub async fn delete(&self, id: &str) -> Result<Option<String>, StoreError> {
        let file: Option<String> =
            sqlx::query_scalar("SELECT file FROM shell_commands WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        sqlx::query("DELETE FROM shell_commands WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(file)
    }

    /// Age sweep: deletes terminal rows completed before `cutoff_ms` and
    /// returns their output paths (caller removes the files).
    pub async fn prune_age(&self, cutoff_ms: i64) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, file FROM shell_commands WHERE status != 'running' AND COALESCE(completed_ms, started_ms) < ?",
        )
        .bind(cutoff_ms)
        .fetch_all(&self.pool)
        .await?;
        let mut files = Vec::new();
        for row in &rows {
            let id: String = row.get("id");
            sqlx::query("DELETE FROM shell_commands WHERE id = ?")
                .bind(&id)
                .execute(&self.pool)
                .await?;
            files.push(row.get::<String, _>("file"));
        }
        Ok(files)
    }

    /// Eviction past the exited cap: deletes the oldest non-retained
    /// terminal rows (output files are kept for later readers).
    pub async fn evict_excess(&self, cap: usize) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT id FROM shell_commands WHERE status != 'running' AND retain = 0 ORDER BY completed_ms ASC, started_ms ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        if rows.len() <= cap {
            return Ok(Vec::new());
        }
        let mut evicted = Vec::new();
        for row in rows.iter().take(rows.len() - cap) {
            let id: String = row.get("id");
            sqlx::query("DELETE FROM shell_commands WHERE id = ?")
                .bind(&id)
                .execute(&self.pool)
                .await?;
            evicted.push(id);
        }
        Ok(evicted)
    }
}

impl Default for ShellRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            command: String::new(),
            cwd: String::new(),
            shell: String::new(),
            file: String::new(),
            pid: None,
            status: "running".to_string(),
            exit: None,
            signal: None,
            killed: None,
            metadata: json!({}),
            tool_call: None,
            session_id: None,
            call_id: None,
            timeout_deadline_ms: None,
            stop_reason: None,
            retain: false,
            started_ms: 0,
            completed_ms: None,
            read_cursor: 0,
        }
    }
}
