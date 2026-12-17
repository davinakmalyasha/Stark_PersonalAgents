//! Shell command service, ported from
//! `vendor/opencode/packages/core/src/shell.ts` (+ `shell/result.ts`,
//! `shell/capture.ts`, `@opencode/schema` Shell contract).
//!
//! Behavior mirrors upstream: durable records, file-backed output with
//! cursor paging, `result` bounded ends with a cut note, graceful stop
//! (SIGTERM → SIGKILL after 3 s), timeout arming, retained/exited caps,
//! and 7-day retention. Execution runs in the detached persistent-PTY
//! daemon's pipes (protocol v9) so commands outlive server restarts
//! like upstream's process daemon; records stay in the local store.
//!
//! Stark divergence: the permission/sandbox decision happens in the tool
//! layer before `create` (upstream's `prepare` hook point); this service
//! only executes.
//! DIVERGES FROM vendor/opencode (packages/core/src/shell.ts): an
//! in-process fallback backend remains for `STARK_SHELL_DAEMON=0` and
//! environments where the daemon binary cannot spawn (upstream always
//! uses the daemon).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use stark_store::{SHELL_EXITED_LIMIT, SHELL_RETENTION_MS, ShellRecord, ShellStore, new_shell_id};

use crate::processes::{ProcessManager, ProcessStatus, SpawnSpec};

pub const MAX_LINES: usize = 2_000;
pub const MAX_BYTES: usize = 50 * 1024;
pub const DEFAULT_TIMEOUT_MS: i64 = 120_000;
pub const STOP_GRACE: Duration = Duration::from_secs(3);
/// Upstream killed-reason when the local (non-daemon) runner is lost.
pub const LOCAL_LOST: &str = "Command was killed";
/// Upstream killed-reason when the process daemon stopped.
pub const DAEMON_LOST: &str = "Command was killed: the process daemon stopped";
pub const UNAVAILABLE_OUTPUT: &str = "Shell command output is no longer available.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellError {
    NotFound(String),
    Exited(String),
    Failed(String),
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShellError::NotFound(id) => write!(f, "shell command not found: {id}"),
            ShellError::Exited(id) => write!(f, "shell command exited: {id}"),
            ShellError::Failed(message) => write!(f, "{message}"),
        }
    }
}
impl std::error::Error for ShellError {}

pub type ShellResult<T> = Result<T, ShellError>;

#[derive(Debug, Clone, Serialize)]
pub struct CreateShellInput {
    pub command: String,
    pub cwd: PathBuf,
    pub timeout_ms: i64,
    pub shell_program: Option<String>,
    /// Resolve the shell with the compat priority (tool layer), vs config.
    pub compat: bool,
    pub env_extra: Vec<(String, String)>,
    pub metadata: Value,
    pub tool_call: Option<Value>,
    pub session_id: Option<String>,
    pub call_id: Option<String>,
    pub retain: bool,
}

#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub output: String,
    pub cursor: i64,
    pub size: i64,
    pub truncated: bool,
}

impl ShellOutput {
    pub fn unavailable() -> Self {
        Self {
            output: UNAVAILABLE_OUTPUT.to_string(),
            cursor: UNAVAILABLE_OUTPUT.len() as i64,
            size: UNAVAILABLE_OUTPUT.len() as i64,
            truncated: false,
        }
    }
    pub fn to_json(&self) -> Value {
        json!({
            "output": self.output,
            "cursor": self.cursor,
            "size": self.size,
            "truncated": self.truncated,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Capture {
    pub output: String,
    pub truncated: bool,
    pub killed: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ShellCaptureResult {
    pub info: ShellRecord,
    pub capture: Option<Capture>,
}

enum Backend {
    Local,
    Daemon(DaemonClient),
}

pub struct ShellManager {
    processes: Arc<ProcessManager>,
    store: ShellStore,
    backend: Backend,
    arms: Arc<Mutex<HashMap<String, u64>>>,
    harness_root: PathBuf,
}

static MANAGERS: OnceLock<Mutex<HashMap<PathBuf, Arc<ShellManager>>>> = OnceLock::new();

fn managers() -> &'static Mutex<HashMap<PathBuf, Arc<ShellManager>>> {
    MANAGERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn now_ms_pub() -> i64 {
    now_ms()
}

impl ShellManager {
    /// Harness-global manager (one per harness root): tool contexts are
    /// per-run, shell commands are not.
    pub async fn for_harness(harness_root: impl Into<PathBuf>) -> Arc<ShellManager> {
        let root = harness_root.into();
        if let Some(existing) = managers().lock().unwrap().get(&root) {
            return existing.clone();
        }
        let store = ShellStore::open(&root).await.expect("shell store opens");
        let daemon = if std::env::var("STARK_SHELL_DAEMON").ok().as_deref() == Some("0") {
            None
        } else {
            DaemonClient::from_file(&root).await
        };
        let manager = Arc::new(ShellManager {
            processes: Arc::new(ProcessManager::new()),
            store,
            backend: if let Some(client) = daemon {
                Backend::Daemon(client)
            } else {
                Backend::Local
            },
            arms: Arc::new(Mutex::new(HashMap::new())),
            harness_root: root.clone(),
        });
        if matches!(manager.backend, Backend::Local) {
            manager.reconcile_local().await;
        }
        manager.spawn_retention_sweep();
        managers().lock().unwrap().insert(root, manager.clone());
        manager
    }

    /// Local-only manager (daemon process, tests).
    pub async fn local(harness_root: impl Into<PathBuf>) -> Arc<ShellManager> {
        Self::local_with_lost(harness_root, LOCAL_LOST).await
    }

    pub async fn local_with_lost(
        harness_root: impl Into<PathBuf>,
        killed_reason: &str,
    ) -> Arc<ShellManager> {
        let root = harness_root.into();
        let store = ShellStore::open(&root).await.expect("shell store opens");
        let manager = Arc::new(ShellManager {
            processes: Arc::new(ProcessManager::new()),
            store,
            backend: Backend::Local,
            arms: Arc::new(Mutex::new(HashMap::new())),
            harness_root: root.clone(),
        });
        manager.reconcile_local_with(killed_reason).await;
        manager
    }

    pub fn processes(&self) -> &Arc<ProcessManager> {
        &self.processes
    }

    pub fn is_daemon(&self) -> bool {
        matches!(self.backend, Backend::Daemon(_))
    }

    fn spawn_retention_sweep(self: &Arc<Self>) {
        let manager = self.clone();
        tokio::spawn(async move {
            loop {
                let _ = manager.prune().await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
    }

    /// Age sweep: terminal records older than retention lose row + file.
    /// (Backend-agnostic: records live in the local store either way.)
    pub async fn prune(&self) -> ShellResult<()> {
        let cutoff = now_ms() - SHELL_RETENTION_MS;
        let files = self
            .store
            .prune_age(cutoff)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        for file in files {
            let _ = tokio::fs::remove_file(file).await;
        }
        Ok(())
    }

    /// Local backend startup: shells recorded running by a previous server
    /// process are dead here; mark them killed (upstream `lost` text).
    async fn reconcile_local(&self) {
        self.reconcile_local_with(LOCAL_LOST).await;
    }

    async fn reconcile_local_with(&self, killed_reason: &str) {
        if let Ok(running) = self.store.list_running().await {
            for record in running {
                let _ = self
                    .store
                    .finish(
                        &record.id,
                        "killed",
                        None,
                        None,
                        Some(killed_reason),
                        now_ms(),
                    )
                    .await;
            }
        }
    }

    fn registry(&self) -> Arc<crate::job_registry::JobRegistry> {
        crate::job_registry::JobRegistry::for_root(self.harness_root.clone())
    }

    /// Mirrors a shell record into the generic job registry (upstream
    /// durable job row for shell jobs). Best-effort: registry writes
    /// never fail the shell path.
    fn mirror_register_shell(&self, record: &ShellRecord) {
        let mut info = crate::job_registry::JobInfo::new(
            record.id.clone(),
            crate::job_registry::JobKind::Shell,
            record.session_id.clone().unwrap_or_default(),
        );
        info.title = Some(record.command.clone());
        info.shell_id = Some(record.id.clone());
        info.command = Some(record.command.clone());
        info.persistent = record
            .metadata
            .get("persistent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        info.time.started = record.started_ms;
        self.registry().register(info);
    }

    /// Upstream shell `create.before` env-secret injection
    /// (`tool/plugin/env-secret.ts`): resolved secrets for the
    /// session's project land in the child environment, after the
    /// caller's own env extras (secrets win on duplicate keys).
    async fn env_secret_env(&self, session_id: Option<&str>) -> Vec<(String, String)> {
        if !stark_config::flags::enabled("env_secrets") {
            return Vec::new();
        }
        let Some(session_id) = session_id else {
            return Vec::new();
        };
        let Ok(store) = stark_store::env_secrets::cached_store(&self.harness_root).await else {
            return Vec::new();
        };
        let project_id = store
            .get_chat(session_id)
            .await
            .ok()
            .flatten()
            .and_then(|chat| {
                chat.get("workspaceId")
                    .or_else(|| chat.get("workspace_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "ws-harness".to_string());
        store
            .env_secret_resolve(&project_id)
            .await
            .map(|resolved| resolved.into_iter().collect())
            .unwrap_or_default()
    }

    pub async fn create(self: &Arc<Self>, mut input: CreateShellInput) -> ShellResult<ShellRecord> {
        let secrets = self.env_secret_env(input.session_id.as_deref()).await;
        input.env_extra.extend(secrets);
        if let Backend::Daemon(client) = &self.backend {
            let record = client.create(&input).await?;
            self.mirror_register_shell(&record);
            return Ok(record);
        }
        if !input.cwd.is_dir() {
            return Err(ShellError::Failed(format!(
                "Working directory does not exist: {}",
                input.cwd.display()
            )));
        }
        let id = new_shell_id();
        let program = match &input.shell_program {
            Some(program) => program.clone(),
            None => crate::shell_select::resolve(if input.compat {
                crate::shell_select::ShellPriority::Compat
            } else {
                crate::shell_select::ShellPriority::Config
            }),
        };
        let file = self.store.output_path(&id);
        if let Some(parent) = file.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let _ = tokio::fs::write(&file, []).await;
        let mut env: Vec<(String, String)> = vec![
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("OPENCODE_TERMINAL".to_string(), "1".to_string()),
            ("STARK_TERMINAL".to_string(), "1".to_string()),
        ];
        env.extend(input.env_extra.iter().cloned());
        let spec = SpawnSpec {
            program: program.clone(),
            args: crate::shell_select::args(&program, &input.command),
            env,
            sink: Some(file.clone()),
            on_chunk: None,
            size: None,
        };
        let owner = input
            .session_id
            .clone()
            .unwrap_or_else(|| "shell".to_string());
        let spawned = self
            .processes
            .spawn_spec(
                &spec,
                &input.command,
                &input.cwd,
                &owner,
                Some(id.clone()),
                false,
            )
            .map_err(ShellError::Failed)?;
        let started = now_ms();
        let deadline = (input.timeout_ms > 0).then(|| started + input.timeout_ms);
        let record = ShellRecord {
            id: id.clone(),
            command: input.command.clone(),
            cwd: input.cwd.to_string_lossy().to_string(),
            shell: program,
            file: file.to_string_lossy().to_string(),
            pid: Some(spawned.pid as i64),
            status: "running".to_string(),
            exit: None,
            signal: None,
            killed: None,
            metadata: input.metadata.clone(),
            tool_call: input.tool_call.clone(),
            session_id: input.session_id.clone(),
            call_id: input.call_id.clone(),
            timeout_deadline_ms: deadline,
            stop_reason: None,
            retain: input.retain,
            started_ms: started,
            completed_ms: None,
            read_cursor: 0,
        };
        self.store
            .create(&record)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        if let Some(deadline) = deadline {
            self.arm(&id, deadline);
        }
        self.mirror_register_shell(&record);
        self.spawn_monitor(id.clone());
        Ok(record)
    }

    fn spawn_monitor(self: &Arc<Self>, id: String) {
        let manager = self.clone();
        tokio::spawn(async move {
            loop {
                match manager.processes.wait_status(&id, 500).await {
                    Ok((status, _)) => {
                        if !matches!(status, ProcessStatus::Running) {
                            manager.finish_from_status(&id, &status).await;
                            break;
                        }
                    }
                    Err(_) => break,
                }
                // Exit raced with removal; the record is gone, stop polling.
                if manager.store.get(&id).await.ok().flatten().is_none() {
                    break;
                }
            }
        });
    }

    async fn finish_from_status(&self, id: &str, status: &ProcessStatus) {
        let Ok(Some(record)) = self.store.get(id).await else {
            return;
        };
        if record.is_terminal() {
            return;
        }
        let exit: Option<i32> = match status {
            ProcessStatus::Exited(code) => *code,
            _ => None,
        };
        let final_status = match record.stop_reason.as_deref() {
            Some("timeout") => "timeout",
            Some("killed") => "killed",
            _ => "exited",
        };
        let _ = self
            .store
            .finish(id, final_status, exit.map(i64::from), None, None, now_ms())
            .await;
        let (job_status, job_error) = match final_status {
            "killed" => (crate::job_registry::JobStatus::Cancelled, None),
            "timeout" => (
                crate::job_registry::JobStatus::Error,
                Some("timed out".to_string()),
            ),
            _ => match exit {
                Some(0) | None => (crate::job_registry::JobStatus::Completed, None),
                Some(code) => (
                    crate::job_registry::JobStatus::Error,
                    Some(format!("Exit code: {code}")),
                ),
            },
        };
        self.registry().update(id, job_status, None, job_error);
        let _ = self.store.evict_excess(SHELL_EXITED_LIMIT).await;
    }

    /// Sync a running record from its live process; returns the fresh row.
    async fn refresh(&self, record: &ShellRecord) -> ShellResult<ShellRecord> {
        if record.is_terminal() {
            return Ok(record.clone());
        }
        if let Backend::Daemon(client) = &self.backend {
            // The daemon owns liveness; the row it returns is authoritative.
            return client.get(&record.id).await;
        }
        match self.processes.status(&record.id) {
            Ok(status) if !matches!(status, ProcessStatus::Running) => {
                self.finish_from_status(&record.id, &status).await;
            }
            _ => {}
        }
        self.store
            .get(&record.id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?
            .ok_or_else(|| ShellError::NotFound(record.id.clone()))
    }

    pub async fn get(&self, id: &str) -> ShellResult<ShellRecord> {
        if let Backend::Daemon(client) = &self.backend {
            return client.get(id).await;
        }
        let record = self
            .store
            .get(id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?
            .ok_or_else(|| ShellError::NotFound(id.to_string()))?;
        self.refresh(&record).await
    }

    pub async fn list(&self) -> ShellResult<Vec<ShellRecord>> {
        if let Backend::Daemon(client) = &self.backend {
            return client.list().await;
        }
        let running = self
            .store
            .list_running()
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        let mut out = Vec::with_capacity(running.len());
        for record in &running {
            if let Ok(fresh) = self.refresh(record).await
                && fresh.status == "running"
            {
                out.push(fresh);
            }
        }
        Ok(out)
    }

    pub async fn list_by_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> ShellResult<Vec<ShellRecord>> {
        if let Backend::Daemon(client) = &self.backend {
            return client.list_by_session(session_id, limit).await;
        }
        let rows = self
            .store
            .list_by_session(session_id, limit)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for record in &rows {
            out.push(
                self.refresh(record)
                    .await
                    .unwrap_or_else(|_| record.clone()),
            );
        }
        Ok(out)
    }

    pub async fn by_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
    ) -> ShellResult<Option<ShellRecord>> {
        if let Backend::Daemon(client) = &self.backend {
            return client.by_tool_call(session_id, call_id).await;
        }
        let record = self
            .store
            .by_tool_call(session_id, call_id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        match record {
            Some(record) => Ok(Some(self.refresh(&record).await?)),
            None => Ok(None),
        }
    }

    pub async fn wait(&self, id: &str) -> ShellResult<ShellRecord> {
        if let Backend::Daemon(client) = &self.backend {
            return client.wait(id).await;
        }
        loop {
            let record = self.get(id).await?;
            if record.is_terminal() {
                return Ok(record);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// `result`: wait (optionally bounded), then bounded capture.
    /// `wait_ms = None` waits indefinitely; `Some(0)` never waits.
    pub async fn result(
        &self,
        started: &ShellRecord,
        wait_ms: Option<u64>,
    ) -> ShellResult<ShellCaptureResult> {
        let info = match wait_ms {
            None => match self.wait(&started.id).await {
                Ok(info) => info,
                Err(ShellError::NotFound(_)) => killed_snapshot(started),
                Err(error) => return Err(error),
            },
            Some(limit) => {
                let waited =
                    tokio::time::timeout(Duration::from_millis(limit), self.wait(&started.id))
                        .await;
                match waited {
                    Ok(Ok(info)) => info,
                    Ok(Err(ShellError::NotFound(_))) => killed_snapshot(started),
                    Ok(Err(error)) => return Err(error),
                    Err(_) => match self.get(&started.id).await {
                        Ok(info) => info,
                        Err(ShellError::NotFound(_)) => killed_snapshot(started),
                        Err(error) => return Err(error),
                    },
                }
            }
        };
        let capture = self.capture(&info).await;
        Ok(ShellCaptureResult { info, capture })
    }

    async fn capture(&self, info: &ShellRecord) -> Option<Capture> {
        let bytes = tokio::fs::read(&info.file).await.ok()?;
        Some(capture_output(
            &bytes,
            info.status == "running",
            info.killed.as_deref(),
            &info.file,
        ))
    }

    /// Cursor paging over the output file (upstream `Shell.output`).
    pub async fn output(&self, id: &str, cursor: i64, limit: i64) -> ShellResult<ShellOutput> {
        if let Backend::Daemon(client) = &self.backend {
            return client.output(id, cursor, limit).await;
        }
        let record = self.get(id).await?;
        let bytes = tokio::fs::read(&record.file).await.unwrap_or_default();
        Ok(page_output(
            &bytes,
            cursor,
            limit,
            record.status == "running",
        ))
    }

    /// Graceful stop (SIGTERM, SIGKILL after grace); record stays observable.
    pub async fn stop(&self, id: &str, reason: &str) -> ShellResult<ShellRecord> {
        if let Backend::Daemon(client) = &self.backend {
            return client.stop(id, reason).await;
        }
        let record = self.get(id).await?;
        if record.is_terminal() || record.stop_reason.is_some() {
            return Ok(record);
        }
        self.store
            .set_stop_reason(id, reason)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        self.bump_arm(id);
        let signaled = self.processes.signal_term(id);
        if !signaled {
            let _ = self.processes.kill(id);
        }
        let manager_id = id.to_string();
        let processes = self.processes.clone();
        tokio::spawn(async move {
            tokio::time::sleep(STOP_GRACE).await;
            let _ = processes.kill(&manager_id);
        });
        self.get(id).await
    }

    /// Replace the running command's timeout from now; 0 clears it.
    /// (Backend-agnostic: the arm timer stops through `stop`, which
    /// dispatches per backend.)
    pub async fn timeout(self: &Arc<Self>, id: &str, duration_ms: i64) -> ShellResult<ShellRecord> {
        let record = self.get(id).await?;
        if record.is_terminal() || record.stop_reason.is_some() {
            return Ok(record);
        }
        let deadline = (duration_ms > 0).then(|| now_ms() + duration_ms);
        self.store
            .set_timeout_deadline(id, deadline)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        match deadline {
            Some(deadline) => self.arm(id, deadline),
            None => {
                self.bump_arm(id);
            }
        }
        self.get(id).await
    }

    pub async fn remove(&self, id: &str) -> ShellResult<()> {
        if let Backend::Daemon(client) = &self.backend {
            return client.remove(id).await;
        }
        let record = self.get(id).await?;
        let _ = self.processes.kill(id);
        let _ = self.processes.remove(id);
        if let Some(file) = self
            .store
            .delete(id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?
        {
            let _ = tokio::fs::remove_file(&file).await;
        }
        let _ = record;
        Ok(())
    }

    pub async fn release(&self, id: &str) -> ShellResult<()> {
        let record = self.get(id).await?;
        if record.retain {
            self.store
                .set_retain(id, false)
                .await
                .map_err(|e| ShellError::Failed(e.to_string()))?;
            let _ = self.store.evict_excess(SHELL_EXITED_LIMIT).await;
        }
        self.registry().mark_delivered(id);
        Ok(())
    }

    /// Job-tool read cursor (output since previous read for this record).
    pub async fn read_new_output(&self, id: &str, wait_ms: Option<u64>) -> ShellResult<String> {
        if let Some(limit) = wait_ms {
            let _ = tokio::time::timeout(Duration::from_millis(limit), self.wait(id)).await;
        }
        let record = self.get(id).await?;
        let page = self.output(id, record.read_cursor, i64::MAX / 4).await?;
        self.store
            .set_read_cursor(id, page.cursor)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        Ok(page.output)
    }

    fn bump_arm(&self, id: &str) -> u64 {
        let mut arms = self.arms.lock().unwrap();
        let generation = arms.get(id).copied().unwrap_or(0) + 1;
        arms.insert(id.to_string(), generation);
        generation
    }

    fn arm(self: &Arc<Self>, id: &str, deadline_ms: i64) {
        let generation = self.bump_arm(id);
        let manager = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let delay = deadline_ms.saturating_sub(now_ms()).max(0) as u64;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let current = manager.arms.lock().unwrap().get(&id).copied();
            if current != Some(generation) {
                return;
            }
            match manager.store.get(&id).await {
                Ok(Some(record))
                    if record.status == "running"
                        && record.timeout_deadline_ms == Some(deadline_ms) =>
                {
                    let _ = manager.stop(&id, "timeout").await;
                }
                _ => {}
            }
        });
    }
}

fn killed_snapshot(started: &ShellRecord) -> ShellRecord {
    let mut record = started.clone();
    record.status = "killed".to_string();
    record.completed_ms = Some(now_ms());
    record
}

// ---------------------------------------------------------------------------
// Capture: bounded result output (upstream `Shell.result` + `keepEnds`).

pub fn capture_output(bytes: &[u8], running: bool, killed: Option<&str>, file: &str) -> Capture {
    let size = if running {
        trim_partial_tail(bytes)
    } else {
        bytes.len()
    };
    let whole = &bytes[..size];
    let line_count = count_lines(whole);
    if size <= MAX_BYTES && line_count <= MAX_LINES {
        return Capture {
            output: String::from_utf8_lossy(whole).into_owned(),
            truncated: false,
            killed: killed.map(str::to_string),
        };
    }
    let (head, tail, tail_from) = if size <= MAX_BYTES + 3 {
        let tail_from = size.saturating_sub(MAX_BYTES / 2 + 3);
        (whole, &whole[tail_from..], tail_from)
    } else {
        let head = &bytes[..(MAX_BYTES / 2 + 3).min(size)];
        let tail_from = size.saturating_sub(MAX_BYTES / 2 + 3);
        (head, &bytes[tail_from..size], tail_from)
    };
    let (start, end, end_cuts_line, cut) = keep_ends(head, tail, tail_from, size);
    let note = cut_note(&start, &end, end_cuts_line, line_count, cut, file);
    let mut parts: Vec<String> = Vec::new();
    let start_text = String::from_utf8_lossy(&start).into_owned();
    let end_text = String::from_utf8_lossy(&end).into_owned();
    for part in [start_text, note, end_text] {
        if !part.is_empty() {
            parts.push(
                part.trim_end_matches(['\n'])
                    .trim_end_matches('\r')
                    .to_string(),
            );
        }
    }
    // Upstream joins trimmed ends with a blank line; the note sits between.
    let output = parts.join("\n\n");
    Capture {
        output,
        truncated: true,
        killed: killed.map(str::to_string),
    }
}

fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    newlines + usize::from(bytes.last() != Some(&b'\n'))
}

fn trim_partial_tail(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let mut end = bytes.len();
    // Walk back over continuation bytes to the lead byte, then check width.
    let mut start = end - 1;
    while start > 0 && (bytes[start] & 0xC0) == 0x80 {
        start -= 1;
    }
    let lead = bytes[start];
    let want = if lead < 0x80 {
        1
    } else if lead >> 5 == 0b110 {
        2
    } else if lead >> 4 == 0b1110 {
        3
    } else if lead >> 3 == 0b11110 {
        4
    } else {
        1
    };
    if end - start < want {
        end = start;
    }
    end
}

/// First char boundary at or after `idx` (idx itself when aligned).
fn boundary_after(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && (bytes[idx] & 0xC0) == 0x80 {
        idx += 1;
    }
    idx
}

/// Last char boundary at or before `idx`.
fn boundary_before(bytes: &[u8], mut idx: usize) -> usize {
    while idx > 0 && idx <= bytes.len() && (bytes[idx.min(bytes.len() - 1)] & 0xC0) == 0x80 {
        idx -= 1;
    }
    idx.min(bytes.len())
}

fn keep_ends(
    head: &[u8],
    tail: &[u8],
    tail_from: usize,
    size: usize,
) -> (Vec<u8>, Vec<u8>, bool, usize) {
    let head_size = size.min(MAX_BYTES.div_ceil(2));
    let tail_start = size.saturating_sub(MAX_BYTES / 2);
    let start_len = start_end(
        head,
        head_size,
        MAX_LINES.div_ceil(2),
        head_size == size,
        tail_start,
    );
    let start = head[..start_len].to_vec();
    let from = end_start(tail, tail_start.saturating_sub(tail_from), MAX_LINES / 2);
    let end = tail[from..].to_vec();
    let end_cuts_line = !end.is_empty() && tail_from + from > 0 && tail[from - 1] != b'\n';
    let cut = size.saturating_sub(start.len() + end.len());
    (start, end, end_cuts_line, cut)
}

fn start_end(bytes: &[u8], limit: usize, count: usize, whole: bool, tail_start: usize) -> usize {
    let bound = limit.min(bytes.len());
    if bound == 0 {
        return 0;
    }
    let mut end = 0usize;
    for _ in 0..count {
        match bytes[end..bound].iter().position(|&b| b == b'\n') {
            None => {
                if whole {
                    return bound;
                }
                if bytes.get(bound) == Some(&b'\n') && bound + 1 < tail_start {
                    return bound + 1;
                }
                let line_end = bytes[..bound]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|idx| idx + 1)
                    .unwrap_or(0);
                if line_end > bound / 2 {
                    return line_end;
                }
                if bytes.get(bound - 1) == Some(&b'\r') && bytes.get(bound) == Some(&b'\n') {
                    return bound - 1;
                }
                return boundary_before(bytes, bound);
            }
            Some(pos) => {
                end = end + pos + 1;
                if end > bound {
                    return bound;
                }
            }
        }
    }
    end
}

fn end_start(bytes: &[u8], from: usize, count: usize) -> usize {
    let min_from = from.min(bytes.len());
    if count == 0 || min_from >= bytes.len() {
        return bytes.len();
    }
    let mut start = bytes.len() - usize::from(bytes.last() == Some(&b'\n'));
    for _ in 0..count {
        let previous = if start > 0 {
            bytes[..start].iter().rposition(|&b| b == b'\n')
        } else {
            None
        };
        match previous {
            Some(idx) if idx + 1 >= min_from => start = idx,
            _ => {
                if min_from == 0 || bytes[min_from - 1] == b'\n' {
                    return min_from;
                }
                let line_start = bytes[min_from..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|pos| min_from + pos + 1)
                    .unwrap_or(bytes.len());
                if line_start > min_from
                    && line_start < bytes.len()
                    && line_start - min_from < (bytes.len() - min_from) / 2
                {
                    return boundary_after(bytes, line_start);
                }
                return boundary_after(bytes, min_from);
            }
        }
    }
    boundary_after(bytes, start)
}

fn cut_note(
    start: &[u8],
    end: &[u8],
    end_cuts_line: bool,
    total: usize,
    cut: usize,
    file: &str,
) -> String {
    let size = format_size(cut);
    let first = start.iter().filter(|&&b| b == b'\n').count() + 1;
    let end_lines = count_lines(end);
    let last = total.saturating_sub(end_lines) + usize::from(end_cuts_line && !end.is_empty());
    let partly = (!start.is_empty() && start.last() != Some(&b'\n')) || end_cuts_line;
    let range = if first == last {
        format!("line {first}")
    } else {
        format!("lines {first}-{last}")
    };
    format!(
        "[{} {range} of {total} cut ({size}); full output saved to {file}]",
        if partly { "part of" } else { "" }
    )
    .replace("  ", " ")
}

pub fn format_size(bytes: usize) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb > 1024.0 {
        format!("{:.1} MB", kb / 1024.0)
    } else {
        format!("{} KB", kb.round())
    }
}

/// Cursor paging (upstream `Shell.output`): byte cursor, UTF-8-safe edges.
pub fn page_output(bytes: &[u8], cursor: i64, limit: i64, running: bool) -> ShellOutput {
    let size = bytes.len() as i64;
    let start = cursor.max(0);
    if start >= size {
        return ShellOutput {
            output: String::new(),
            cursor: size,
            size,
            truncated: false,
        };
    }
    if limit <= 0 {
        return ShellOutput {
            output: String::new(),
            cursor: start,
            size,
            truncated: false,
        };
    }
    let start_usize = start as usize;
    let offset = start_usize.saturating_sub(3);
    let want_end = (start_usize + limit as usize).min(bytes.len());
    let first = boundary_after(bytes, start_usize).max(offset);
    let end = if running {
        boundary_before(bytes, want_end)
    } else {
        boundary_after(bytes, want_end)
    };
    let end = end.min(bytes.len());
    let text = String::from_utf8_lossy(&bytes[first..end]).into_owned();
    ShellOutput {
        cursor: end as i64,
        output: text,
        size,
        truncated: false,
    }
}

// ---------------------------------------------------------------------------
// Daemon client (persistent-PTY daemon pipes, protocol v9).
//
// Shell processes run inside the detached `stark-server pty-daemon`
// (upstream `packages/core/src/persistent-pty` pipe surface) instead of
// the old loopback-HTTP shell daemon. Records stay in the local
// ShellStore; the daemon owns only the live processes. Pipe identity is
// kept in memory and recovered from daemon pipe metadata (`shellID`)
// after a server restart.

pub struct DaemonClient {
    service: Arc<crate::persistent_pty::PersistentPtyService>,
    store: ShellStore,
    harness_root: PathBuf,
    pipes: Arc<Mutex<HashMap<String, u64>>>,
}

impl DaemonClient {
    pub async fn from_file(root: &Path) -> Option<Self> {
        let store = ShellStore::open(root).await.ok()?;
        let service = Arc::new(crate::persistent_pty::PersistentPtyService::new(
            root.join(".deep_agents").join("pty"),
        ));
        // Available when a daemon is already answering, or when the
        // spawn binary is the real server binary (src/bin) / an explicit
        // STARK_PTY_BIN override — the transport then spawns the daemon
        // lazily on first use. In unit tests current_exe is the test
        // binary, whose `pty-daemon` arg would be eaten by libtest, so
        // stay on the local backend there.
        let ping_ok = service.ping().await.is_ok();
        let spawnable = std::env::var_os("STARK_PTY_BIN").is_some_and(|value| !value.is_empty())
            || std::env::current_exe()
                .ok()
                .and_then(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .is_some_and(|name| name.starts_with("stark-server"));
        (ping_ok || spawnable).then(|| Self {
            service,
            store,
            harness_root: root.to_path_buf(),
            pipes: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn registry(&self) -> Arc<crate::job_registry::JobRegistry> {
        crate::job_registry::JobRegistry::for_root(self.harness_root.clone())
    }

    async fn pipe_id(&self, shell_id: &str) -> Option<u64> {
        if let Some(id) = self.pipes.lock().unwrap().get(shell_id).copied() {
            return Some(id);
        }
        let pipes = self.service.list_pipes().await.ok()?;
        let found = pipes
            .iter()
            .find(|pipe| pipe.metadata.get("shellID").and_then(Value::as_str) == Some(shell_id));
        found.map(|pipe| {
            self.pipes
                .lock()
                .unwrap()
                .insert(shell_id.to_string(), pipe.id);
            pipe.id
        })
    }

    /// Syncs a running record from its daemon pipe (upstream daemon is
    /// authoritative for liveness once spawned).
    async fn refresh(&self, record: &ShellRecord) -> ShellResult<ShellRecord> {
        if record.is_terminal() {
            return Ok(record.clone());
        }
        let Some(pipe_id) = self.pipe_id(&record.id).await else {
            return Ok(record.clone());
        };
        let pipes = self.service.list_pipes().await.unwrap_or_default();
        let Some(pipe) = pipes.iter().find(|pipe| pipe.id == pipe_id) else {
            return Ok(record.clone());
        };
        let (final_status, exit) = match &pipe.lifecycle {
            crate::persistent_pty::TerminalLifecycle::Running => return Ok(record.clone()),
            crate::persistent_pty::TerminalLifecycle::Exited { exit_code, .. } => {
                let status = match record.stop_reason.as_deref() {
                    Some("timeout") => "timeout",
                    Some("killed") => "killed",
                    _ => "exited",
                };
                (status, exit_code.map(i64::from))
            }
            crate::persistent_pty::TerminalLifecycle::Failed { .. } => ("exited", None),
        };
        self.store
            .finish(&record.id, final_status, exit, None, None, now_ms())
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        let (job_status, job_error) = match final_status {
            "killed" => (crate::job_registry::JobStatus::Cancelled, None),
            "timeout" => (
                crate::job_registry::JobStatus::Error,
                Some("timed out".to_string()),
            ),
            _ => match exit {
                Some(0) | None => (crate::job_registry::JobStatus::Completed, None),
                Some(code) => (
                    crate::job_registry::JobStatus::Error,
                    Some(format!("Exit code: {code}")),
                ),
            },
        };
        self.registry()
            .update(&record.id, job_status, None, job_error);
        self.store
            .get(&record.id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?
            .ok_or_else(|| ShellError::NotFound(record.id.clone()))
    }

    async fn create(&self, input: &CreateShellInput) -> ShellResult<ShellRecord> {
        if !input.cwd.is_dir() {
            return Err(ShellError::Failed(format!(
                "Working directory does not exist: {}",
                input.cwd.display()
            )));
        }
        let id = new_shell_id();
        let program = match &input.shell_program {
            Some(program) => program.clone(),
            None => crate::shell_select::resolve(if input.compat {
                crate::shell_select::ShellPriority::Compat
            } else {
                crate::shell_select::ShellPriority::Config
            }),
        };
        let args = crate::shell_select::args(&program, &input.command);
        let file = self.store.output_path(&id);
        if let Some(parent) = file.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let _ = tokio::fs::write(&file, []).await;
        // Base = sandbox secret allowlist (SystemRoot & friends — managed
        // shells such as Windows PowerShell will not even load without
        // them), exactly like the local wrap path; then our markers and
        // per-spawn extras override.
        let mut env: HashMap<String, String> = stark_sandbox::secrets::env_pairs()
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("OPENCODE_TERMINAL".to_string(), "1".to_string());
        env.insert("STARK_TERMINAL".to_string(), "1".to_string());
        for (key, value) in &input.env_extra {
            env.insert(key.clone(), value.clone());
        }
        let mut metadata = serde_json::Map::new();
        metadata.insert("shellID".to_string(), json!(id.clone()));
        let pipe = self
            .service
            .create_pipe(crate::persistent_pty::CreatePipeInput {
                program: program.clone(),
                args: args.clone(),
                cwd: input.cwd.clone(),
                env,
                group_id: input.session_id.clone().unwrap_or_else(|| "shell".to_string()),
                output_path: file.clone(),
                metadata,
            })
            .await
            .map_err(|error| {
                ShellError::Failed(format!(
                    "failed to start process: {error}. If bash is missing, install Git Bash or set STARK_BASH to a bash executable."
                ))
            })?;
        self.pipes.lock().unwrap().insert(id.clone(), pipe.id);
        let started = now_ms();
        let deadline = (input.timeout_ms > 0).then(|| started + input.timeout_ms);
        let record = ShellRecord {
            id: id.clone(),
            command: input.command.clone(),
            cwd: input.cwd.to_string_lossy().to_string(),
            shell: program,
            file: file.to_string_lossy().to_string(),
            pid: pipe.pid.map(i64::from),
            status: "running".to_string(),
            exit: None,
            signal: None,
            killed: None,
            metadata: input.metadata.clone(),
            tool_call: input.tool_call.clone(),
            session_id: input.session_id.clone(),
            call_id: input.call_id.clone(),
            timeout_deadline_ms: deadline,
            stop_reason: None,
            retain: input.retain,
            started_ms: started,
            completed_ms: None,
            read_cursor: 0,
        };
        self.store
            .create(&record)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        Ok(record)
    }

    async fn get(&self, id: &str) -> ShellResult<ShellRecord> {
        let record = self
            .store
            .get(id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?
            .ok_or_else(|| ShellError::NotFound(id.to_string()))?;
        self.refresh(&record).await
    }

    async fn list(&self) -> ShellResult<Vec<ShellRecord>> {
        let running = self
            .store
            .list_running()
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        let mut out = Vec::with_capacity(running.len());
        for record in &running {
            if let Ok(fresh) = self.refresh(record).await
                && fresh.status == "running"
            {
                out.push(fresh);
            }
        }
        Ok(out)
    }

    async fn list_by_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> ShellResult<Vec<ShellRecord>> {
        let rows = self
            .store
            .list_by_session(session_id, limit)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for record in &rows {
            out.push(
                self.refresh(record)
                    .await
                    .unwrap_or_else(|_| record.clone()),
            );
        }
        Ok(out)
    }

    async fn by_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
    ) -> ShellResult<Option<ShellRecord>> {
        let record = self
            .store
            .by_tool_call(session_id, call_id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        match record {
            Some(record) => Ok(Some(self.refresh(&record).await?)),
            None => Ok(None),
        }
    }

    async fn wait(&self, id: &str) -> ShellResult<ShellRecord> {
        loop {
            let record = self.get(id).await?;
            if record.is_terminal() {
                return Ok(record);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn output(&self, id: &str, cursor: i64, limit: i64) -> ShellResult<ShellOutput> {
        let record = self.get(id).await?;
        let bytes = tokio::fs::read(&record.file).await.unwrap_or_default();
        Ok(crate::shell::page_output(
            &bytes,
            cursor,
            limit,
            record.status == "running",
        ))
    }

    async fn stop(&self, id: &str, reason: &str) -> ShellResult<ShellRecord> {
        let record = self.get(id).await?;
        if record.is_terminal() || record.stop_reason.is_some() {
            return Ok(record);
        }
        self.store
            .set_stop_reason(id, reason)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?;
        if let Some(pipe_id) = self.pipe_id(id).await {
            match self
                .service
                .signal_pipe(pipe_id, crate::persistent_pty::ProcessSignal::Term)
                .await
            {
                Ok(()) => {
                    let service = self.service.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(STOP_GRACE).await;
                        let _ = service.terminate_pipe(pipe_id).await;
                    });
                }
                Err(_) => {
                    let _ = self.service.terminate_pipe(pipe_id).await;
                }
            }
        }
        self.get(id).await
    }

    async fn remove(&self, id: &str) -> ShellResult<()> {
        let record = self.get(id).await?;
        if let Some(pipe_id) = self.pipe_id(id).await {
            let _ = self.service.terminate_pipe(pipe_id).await;
            self.pipes.lock().unwrap().remove(id);
        }
        if let Some(file) = self
            .store
            .delete(id)
            .await
            .map_err(|e| ShellError::Failed(e.to_string()))?
        {
            let _ = tokio::fs::remove_file(&file).await;
        }
        let _ = record;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_backend_runs_shells_through_persistent_pipes() {
        // Point the transport at the built stark-server binary (sibling
        // of the test binary: deps/ -> debug/). Skips when unavailable
        // (e.g. libtest-only builds without the bin artifact).
        let exe = std::env::current_exe().unwrap();
        let server_bin = exe.parent().and_then(|deps| deps.parent()).map(|debug| {
            debug.join(if cfg!(windows) {
                "stark-server.exe"
            } else {
                "stark-server"
            })
        });
        let Some(server_bin) = server_bin.filter(|path| path.exists()) else {
            eprintln!("skipping daemon shell test: no stark-server binary");
            return;
        };
        // SAFETY: unique env read by the PTY transport binary resolver.
        unsafe { std::env::set_var("STARK_PTY_BIN", &server_bin) };

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let manager = ShellManager::for_harness(dir.path()).await;
        assert!(manager.is_daemon(), "expected daemon backend");

        let record = manager
            .create(CreateShellInput {
                command: "echo daemon-pipe-ok".to_string(),
                cwd: work.clone(),
                timeout_ms: 0,
                shell_program: None,
                compat: true,
                env_extra: vec![],
                metadata: json!({}),
                tool_call: None,
                session_id: Some("chat-daemon".to_string()),
                call_id: None,
                retain: false,
            })
            .await
            .expect("daemon create");
        let settled = manager.wait(&record.id).await.expect("daemon wait");
        assert_eq!(settled.status, "exited", "{settled:?}");
        let output = manager.output(&record.id, 0, 4096).await.expect("output");
        assert!(
            output.output.contains("daemon-pipe-ok"),
            "{}",
            output.output
        );

        // Background sleep + stop through the daemon pipe.
        let sleeper = manager
            .create(CreateShellInput {
                command: "sleep 30".to_string(),
                cwd: work.clone(),
                timeout_ms: 0,
                shell_program: None,
                compat: true,
                env_extra: vec![],
                metadata: json!({}),
                tool_call: None,
                session_id: Some("chat-daemon".to_string()),
                call_id: None,
                retain: false,
            })
            .await
            .expect("daemon create sleeper");
        let stopped = manager
            .stop(&sleeper.id, "killed")
            .await
            .expect("daemon stop");
        // Stop signals now; the record settles on the next refresh.
        let _ = stopped;
        let settled = manager
            .wait(&sleeper.id)
            .await
            .expect("daemon wait sleeper");
        assert_eq!(settled.status, "killed", "{settled:?}");
    }

    #[test]
    fn capture_whole_output_is_untouched() {
        let capture = capture_output(b"hello\nworld\n", false, None, "/tmp/x.out");
        assert!(!capture.truncated);
        assert_eq!(capture.output, "hello\nworld\n");
    }

    #[test]
    fn capture_truncates_with_cut_note() {
        let line = "x".repeat(100);
        let mut text = String::new();
        for _ in 0..3000 {
            text.push_str(&line);
            text.push('\n');
        }
        let capture = capture_output(text.as_bytes(), false, None, "/tmp/x.out");
        assert!(capture.truncated);
        assert!(capture.output.contains("cut"), "{}", &capture.output[..200]);
        assert!(capture.output.len() < 80_000);
    }

    #[test]
    fn paging_is_utf8_safe_and_monotonic() {
        let bytes = "héllo wörld, héllo".as_bytes();
        let mut cursor = 0i64;
        let mut joined = String::new();
        for _ in 0..20 {
            let page = page_output(bytes, cursor, 5, false);
            assert!(page.cursor > cursor || page.output.is_empty());
            joined.push_str(&page.output);
            cursor = page.cursor;
            if cursor >= page.size {
                break;
            }
        }
        assert_eq!(joined, "héllo wörld, héllo");
        assert_eq!(cursor, bytes.len() as i64);
    }

    #[test]
    fn paging_running_excludes_partial_char() {
        // "é" is two bytes; a page ending mid-char must not consume it.
        let bytes = "aé".as_bytes();
        let page = page_output(bytes, 0, 2, true);
        assert_eq!(page.output, "a");
        assert_eq!(page.cursor, 1);
    }
}
