//! Code Mode background jobs: OpenCode v2 `packages/core/src/codemode/job.ts`,
//! adapted to Stark's follow-up mechanism.
//!
//! With `full_codemode`, foreground `execute` blocks up to `timeout` (default
//! 2 minutes). If the script is still running, the call returns immediately
//! with `Script cm_... is still running; its result will arrive in this
//! session.` and `metadata: { jobID }`, while the script keeps running. On
//! completion the result is delivered as a synthetic
//! `<background-result kind="codemode" ...>` message through the run's
//! background hook.
//!
//! A running job whose handoff suspended it carries a snapshot
//! (`snapshots.rs`): the next server resumes it and delivers the real
//! result. A running job with no snapshot becomes
//! `Interrupted by server restart.` We persist enough to deliver that
//! notice exactly once.
//!
//! MIT attribution: job shape and notice text © OpenCode authors (MIT).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// Foreground block before a script moves to the background.
/// OpenCode `BLOCK_TIMEOUT = "2 minutes"`.
pub const BLOCK_TIMEOUT_MS: u64 = 2 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobInfo {
    pub id: String,
    pub chat_id: String,
    pub status: JobStatus,
    pub output: Option<String>,
    pub error: Option<String>,
    pub started_at_ms: u64,
    pub completed_at_ms: Option<u64>,
    /// Session working directory the script ran in (resume context).
    pub cwd: String,
    pub scope: String,
    pub access: String,
    /// Chat mode at launch (`build`/`plan`).
    pub mode: String,
    /// Launched under full Code Mode (the only mode a handoff saves).
    pub full: bool,
    /// Launched with the codemode-agents extension.
    pub agents: bool,
    /// Launched as a REPL-mode execute (resume needs the session path).
    pub repl: bool,
    /// Launched from a subagent session (REPL idle TTL class).
    pub subagent: bool,
    pub allowed_tools: Option<Vec<String>>,
    pub mcp_servers: Option<Vec<String>>,
    /// A handoff saved this run's snapshot; the next server resumes it.
    pub snapshot: bool,
}

impl Default for JobInfo {
    fn default() -> Self {
        Self {
            id: String::new(),
            chat_id: String::new(),
            status: JobStatus::Running,
            output: None,
            error: None,
            started_at_ms: 0,
            completed_at_ms: None,
            cwd: String::new(),
            scope: String::new(),
            access: String::new(),
            mode: String::new(),
            full: false,
            agents: false,
            repl: false,
            subagent: false,
            allowed_tools: None,
            mcp_servers: None,
            snapshot: false,
        }
    }
}

/// Launch context persisted beside a job so a restart can rebuild the tool
/// context a resumed run executes under.
#[derive(Debug, Clone, Default)]
pub struct JobMeta {
    pub cwd: String,
    pub scope: String,
    pub access: String,
    pub mode: String,
    pub full: bool,
    pub agents: bool,
    pub repl: bool,
    pub subagent: bool,
    pub allowed_tools: Option<Vec<String>>,
    pub mcp_servers: Option<Vec<String>>,
}

/// A restart notice owed to a chat. OpenCode's `SessionRestart` delivers these
/// once, then acknowledges the durable job row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobNotice {
    pub job_id: String,
    pub chat_id: String,
    pub message: String,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// OpenCode `CodeModeJob.notice`: state mapping is byte-identical, including
/// `"Interrupted by server restart."` for jobs that were running.
///
/// DIVERGES FROM vendor/opencode (packages/core/src/codemode/job.ts):
/// foreground scripts interrupted by a restart resume as background
/// results (the snapshot settles the job row) instead of settling the
/// original foreground call, which no longer exists after a restart.
pub fn notice(id: &str, status: &JobStatus, output: Option<&str>, error: Option<&str>) -> Value {
    let state = match status {
        JobStatus::Running => "cancelled",
        JobStatus::Completed => "completed",
        JobStatus::Error => "error",
        JobStatus::Cancelled => "cancelled",
    };
    let body = match status {
        JobStatus::Running => "Interrupted by server restart.".to_string(),
        _ => output.or(error).unwrap_or(state).to_string(),
    };
    json!({
        "description": "Script",
        "text": background_result(&format!("kind=\"codemode\" id=\"{id}\" state=\"{state}\""), &body),
        "metadata": {"source": "codemode", "jobID": id, "state": state},
    })
}

/// OpenCode `BackgroundResult.render`: `<background-result ...>\nbody\n</background-result>`.
pub fn background_result(attributes: &str, body: &str) -> String {
    format!("<background-result {attributes}>\n{body}\n</background-result>")
}

/// The follow-up message delivered when a background script finishes.
pub fn completion_message(info: &JobInfo) -> String {
    notice(
        &info.id,
        &info.status,
        info.output.as_deref(),
        info.error.as_deref(),
    )
    .get("text")
    .and_then(Value::as_str)
    .unwrap_or("")
    .to_string()
}

/// Upstream receipt for `background: true` (`job.ts`): the script started in
/// the background at once.
fn code_mode_waited_hint() -> &'static str {
    if crate::codemode::wait_offered() {
        "Do other work meanwhile, or call `wait` when you have nothing else to do; don't poll, sleep, or run it again."
    } else {
        "You'll be notified when it finishes. Don't poll, sleep, or run it again."
    }
}

/// Upstream job receipt when a script starts in the background at once.
pub fn background_started_text(id: &str) -> String {
    format!(
        "Script {id} started in the background. {}",
        code_mode_waited_hint()
    )
}

/// How long a call waited before its script moved to the background, as its
/// receipt says it (upstream `waited`).
fn waited(timeout_ms: Option<u64>) -> String {
    match timeout_ms {
        None => "2 minutes".to_string(),
        Some(ms) if ms % 60_000 == 0 => {
            let minutes = ms / 60_000;
            format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
        }
        Some(ms) => format!("{} seconds", ms as f64 / 1_000.0),
    }
}

/// Upstream receipt when `session.background` released the foreground
/// wait (`codemode/job.ts` `backgrounded`).
pub fn backgrounded_text(id: &str) -> String {
    format!("Script {id} is still running; its result will arrive in this session.")
}

/// Upstream receipt when the foreground wait expired and the script moved
/// to the background (`job.ts`).
pub fn background_moved_text(id: &str, timeout_ms: Option<u64>) -> String {
    format!(
        "Script {id} is still running after {waited} and moved to the background. {}",
        code_mode_waited_hint(),
        waited = waited(timeout_ms)
    )
}

/// Upstream `CodeModeJob.noticeID`: `msg_` + the run ID behind its
/// `cm_`/`cmr_` prefix, so a restart notice sorts with session messages.
pub fn notice_id(run_id: &str) -> String {
    let stripped = run_id
        .strip_prefix("cmr_")
        .or_else(|| run_id.strip_prefix("cm_"))
        .unwrap_or(run_id);
    format!("msg_{stripped}")
}

fn snapshot_dir(harness_root: &Path) -> PathBuf {
    harness_root.join(".deep_agents").join("codemode")
}

fn job_file(harness_root: &Path, id: &str) -> PathBuf {
    snapshot_dir(harness_root).join(format!("{id}.json"))
}

#[allow(clippy::too_many_arguments)]
fn write_job(
    path: &Path,
    status: &JobStatus,
    chat_id: &str,
    output: Option<&str>,
    error: Option<&str>,
    started_at_ms: u64,
    completed_at_ms: Option<u64>,
    delivered: bool,
    meta: Option<&JobInfo>,
) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut value = json!({
        "status": status.as_str(),
        "chat_id": chat_id,
        "output": output,
        "error": error,
        "started_at_ms": started_at_ms,
        "completed_at_ms": completed_at_ms,
        "notice_delivered": delivered,
    });
    if let Some(info) = meta {
        let object = value.as_object_mut().expect("job object");
        if !info.cwd.is_empty() {
            object.insert("cwd".to_string(), json!(info.cwd));
        }
        if !info.scope.is_empty() {
            object.insert("scope".to_string(), json!(info.scope));
        }
        if !info.access.is_empty() {
            object.insert("access".to_string(), json!(info.access));
        }
        if !info.mode.is_empty() {
            object.insert("mode".to_string(), json!(info.mode));
        }
        if info.full {
            object.insert("full".to_string(), json!(true));
        }
        if info.agents {
            object.insert("agents".to_string(), json!(true));
        }
        if info.repl {
            object.insert("repl".to_string(), json!(true));
        }
        if info.subagent {
            object.insert("subagent".to_string(), json!(true));
        }
        if let Some(tools) = &info.allowed_tools {
            object.insert("allowed_tools".to_string(), json!(tools));
        }
        if let Some(servers) = &info.mcp_servers {
            object.insert("mcp_servers".to_string(), json!(servers));
        }
        if info.snapshot {
            object.insert("snapshot".to_string(), json!(true));
        }
    }
    let _ = std::fs::write(
        path,
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    );
}

fn job_info_from(id: &str, stored: &Value) -> JobInfo {
    let status = match stored.get("status").and_then(Value::as_str) {
        Some("running") => JobStatus::Running,
        Some("completed") => JobStatus::Completed,
        Some("error") => JobStatus::Error,
        Some("cancelled") => JobStatus::Cancelled,
        _ => JobStatus::Cancelled,
    };
    let strings = |key: &str| {
        stored
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let string_list = |key: &str| {
        stored.get(key).and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
    };
    JobInfo {
        id: id.to_string(),
        chat_id: strings("chat_id"),
        status,
        output: stored
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_string),
        error: stored
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string),
        started_at_ms: stored
            .get("started_at_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        completed_at_ms: stored.get("completed_at_ms").and_then(Value::as_u64),
        cwd: strings("cwd"),
        scope: strings("scope"),
        access: strings("access"),
        mode: strings("mode"),
        full: stored.get("full").and_then(Value::as_bool).unwrap_or(false),
        agents: stored
            .get("agents")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        repl: stored.get("repl").and_then(Value::as_bool).unwrap_or(false),
        subagent: stored
            .get("subagent")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        allowed_tools: string_list("allowed_tools"),
        mcp_servers: string_list("mcp_servers"),
        snapshot: stored
            .get("snapshot")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

#[derive(Debug, Clone)]
struct StoredJob {
    info: JobInfo,
    delivered: bool,
}

pub struct JobManager {
    harness_root: PathBuf,
    jobs: Mutex<HashMap<String, StoredJob>>,
}

impl JobManager {
    fn global() -> &'static Mutex<HashMap<String, Arc<JobManager>>> {
        use std::sync::OnceLock as StdOnceLock;
        static MANAGERS: StdOnceLock<Mutex<HashMap<String, Arc<JobManager>>>> = StdOnceLock::new();
        MANAGERS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub fn for_root(harness_root: &Path) -> Arc<Self> {
        let key = harness_root.to_string_lossy().to_string();
        let mut managers = Self::global().lock().unwrap();
        if let Some(manager) = managers.get(&key) {
            return manager.clone();
        }
        let manager = Arc::new(Self {
            harness_root: harness_root.to_path_buf(),
            jobs: Mutex::new(HashMap::new()),
        });
        managers.insert(key, manager.clone());
        manager
    }

    /// Starts (or restarts) a job with its launch context.
    pub fn start_with_meta(&self, id: &str, chat_id: &str, meta: JobMeta) {
        let now = now_ms();
        let mut jobs = self.jobs.lock().unwrap();
        jobs.insert(
            id.to_string(),
            StoredJob {
                info: JobInfo {
                    id: id.to_string(),
                    chat_id: chat_id.to_string(),
                    status: JobStatus::Running,
                    output: None,
                    error: None,
                    started_at_ms: now,
                    completed_at_ms: None,
                    cwd: meta.cwd,
                    scope: meta.scope,
                    access: meta.access,
                    mode: meta.mode,
                    full: meta.full,
                    agents: meta.agents,
                    repl: meta.repl,
                    subagent: meta.subagent,
                    allowed_tools: meta.allowed_tools,
                    mcp_servers: meta.mcp_servers,
                    snapshot: false,
                },
                delivered: false,
            },
        );
        drop(jobs);
        self.persist(id);
        // Mirror into the generic job registry (upstream Job durable row).
        let mut info =
            crate::job_registry::JobInfo::new(id, crate::job_registry::JobKind::Codemode, chat_id);
        info.time.started = now as i64;
        crate::job_registry::JobRegistry::for_root(self.harness_root.clone()).register(info);
    }

    /// Starts a job only when no row exists yet (foreground runs that may
    /// be adopted into the background keep their original start).
    pub fn start_if_absent(&self, id: &str, chat_id: &str, meta: JobMeta) {
        if self.get(id).is_none() {
            self.start_with_meta(id, chat_id, meta);
        }
    }

    /// Records that a handoff saved this run's snapshot.
    pub fn mark_snapshot_saved(&self, id: &str) {
        {
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(stored) = jobs.get_mut(id) {
                stored.info.snapshot = true;
            }
        }
        self.persist(id);
        if self.get(id).is_none() {
            // Row only on disk (fresh manager): patch the file directly.
            let path = job_file(&self.harness_root, id);
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(mut stored) = serde_json::from_str::<Value>(&raw)
                && let Some(object) = stored.as_object_mut()
            {
                object.insert("snapshot".to_string(), json!(true));
                let _ = std::fs::write(path, stored.to_string());
            }
        }
    }

    /// All running jobs known to this manager (in-memory view).
    #[allow(dead_code)]
    pub fn running(&self) -> Vec<JobInfo> {
        self.jobs
            .lock()
            .unwrap()
            .values()
            .filter(|stored| stored.info.status == JobStatus::Running)
            .map(|stored| stored.info.clone())
            .collect()
    }

    pub fn finish(
        &self,
        id: &str,
        status: JobStatus,
        output: Option<String>,
        error: Option<String>,
    ) {
        let registry_status = match status {
            JobStatus::Running => crate::job_registry::JobStatus::Running,
            JobStatus::Completed => crate::job_registry::JobStatus::Completed,
            JobStatus::Error => crate::job_registry::JobStatus::Error,
            JobStatus::Cancelled => crate::job_registry::JobStatus::Cancelled,
        };
        {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(stored) = jobs.get_mut(id) else {
                return;
            };
            stored.info.status = status;
            stored.info.output = output.clone();
            stored.info.error = error.clone();
            stored.info.completed_at_ms = Some(now_ms());
        }
        self.persist(id);
        crate::job_registry::JobRegistry::for_root(self.harness_root.clone()).update(
            id,
            registry_status,
            output,
            error,
        );
    }

    pub fn harness_root(&self) -> &Path {
        &self.harness_root
    }

    pub fn get(&self, id: &str) -> Option<JobInfo> {
        self.jobs
            .lock()
            .unwrap()
            .get(id)
            .map(|stored| stored.info.clone())
    }

    /// Marks the durable row's completion notice as delivered, then drops the
    /// row. OpenCode deletes a delivered background job instead of keeping its
    /// output in memory and on disk forever (`Job.completeBackground`).
    pub fn mark_delivered(&self, id: &str) {
        {
            let mut jobs = self.jobs.lock().unwrap();
            if jobs.remove(id).is_none() {
                return;
            }
        }
        let _ = std::fs::remove_file(job_file(&self.harness_root, id));
        // The generic registry keeps the delivered row (pruned past 25)
        // even though the codemode-local row is deleted above.
        crate::job_registry::JobRegistry::for_root(self.harness_root.clone()).mark_delivered(id);
    }

    fn persist(&self, id: &str) {
        let stored = self.jobs.lock().unwrap().get(id).cloned();
        let Some(stored) = stored else { return };
        write_job(
            &job_file(&self.harness_root, id),
            &stored.info.status,
            &stored.info.chat_id,
            stored.info.output.as_deref(),
            stored.info.error.as_deref(),
            stored.info.started_at_ms,
            stored.info.completed_at_ms,
            stored.delivered,
            Some(&stored.info),
        );
    }
}

/// Deletes a delivered notice row. OpenCode removes the durable background
/// row only after the synthetic message is recorded (`completeBackground`).
pub fn acknowledge_notice(harness_root: &Path, id: &str) {
    let _ = std::fs::remove_file(job_file(harness_root, id));
}

/// Scans persisted Code Mode jobs at server boot. Running jobs with a
/// saved snapshot are resumed by the caller (`recover_resumable_jobs`);
/// other running jobs become `Interrupted by server restart.`; finished
/// jobs whose notice never reached the session are returned too. A row
/// stays on disk until the server acknowledges delivery, so a crash
/// between recovery and delivery produces the notice again rather than
/// losing it.
pub fn recover_notices(harness_root: &Path) -> Vec<JobNotice> {
    let mut notices = Vec::new();
    for (id, stored) in persisted_jobs(harness_root) {
        if stored_delivered(&stored) {
            // No row should carry this bit now, but a pre-ack build may have
            // left one. It has already been delivered, so remove it.
            let _ = std::fs::remove_file(job_file(harness_root, &id));
            continue;
        }
        let info = job_info_from(&id, &stored);
        if info.chat_id.is_empty() {
            continue;
        }
        if info.status == JobStatus::Running && info.snapshot {
            continue;
        }
        notices.push(JobNotice {
            job_id: id,
            chat_id: info.chat_id.clone(),
            message: completion_message(&info),
        });
    }
    notices
}

/// Running jobs whose handoff saved a snapshot: the next server resumes
/// them instead of delivering an interrupted notice.
pub fn recover_resumable_jobs(harness_root: &Path) -> Vec<JobInfo> {
    persisted_jobs(harness_root)
        .into_iter()
        .filter_map(|(id, stored)| {
            if stored_delivered(&stored) {
                return None;
            }
            let info = job_info_from(&id, &stored);
            (info.status == JobStatus::Running && info.snapshot && !info.chat_id.is_empty())
                .then_some(info)
        })
        .collect()
}

fn stored_delivered(stored: &Value) -> bool {
    stored
        .get("notice_delivered")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn persisted_jobs(harness_root: &Path) -> Vec<(String, Value)> {
    let dir = snapshot_dir(harness_root);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    paths.sort();
    let mut jobs = Vec::new();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(stored) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("")
            .to_string();
        if !id.is_empty() {
            jobs.push((id, stored));
        }
    }
    jobs
}

/// OpenCode `Identifier.create(false)`: 12 lowercase hex characters encoding
/// `Date.now() * 0x1000 + counter`, then 14 base62 random characters. The
/// random tail differs per call, but the id shape is the same.
pub fn new_identifier() -> String {
    use std::sync::Mutex;
    static CLOCK: Mutex<(u64, u64)> = Mutex::new((0, 0));
    let timestamp = now_ms();
    let counter = {
        let mut clock = CLOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        if clock.0 != timestamp {
            clock.0 = timestamp;
            clock.1 = 0;
        }
        clock.1 += 1;
        clock.1
    };
    let value = timestamp.saturating_mul(0x1000).saturating_add(counter);
    let mut id = String::with_capacity(26);
    for shift in [40u64, 32, 24, 16, 8, 0] {
        id.push_str(&format!("{:02x}", (value >> shift) & 0xff));
    }
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let bytes = uuid::Uuid::new_v4();
    for byte in bytes.as_bytes().iter().take(14) {
        id.push(CHARS[(*byte as usize) % CHARS.len()] as char);
    }
    id
}

/// OpenCode `CodeModeJob` id: `cm_` plus an ascending identifier.
pub fn new_job_id() -> String {
    format!("cm_{}", new_identifier())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_running_script_reports_interruption_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = job_file(dir.path(), "cm_test");
        write_job(
            &path,
            &JobStatus::Running,
            "chat-1",
            None,
            None,
            1,
            None,
            false,
            None,
        );
        let notices = recover_notices(dir.path());
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].chat_id, "chat-1");
        assert_eq!(
            notices[0].message,
            "<background-result kind=\"codemode\" id=\"cm_test\" state=\"cancelled\">\nInterrupted by server restart.\n</background-result>"
        );
        // Recovery does not acknowledge by itself: a crash before delivery
        // must produce the notice again.
        assert_eq!(recover_notices(dir.path()).len(), 1);
        acknowledge_notice(dir.path(), "cm_test");
        assert!(recover_notices(dir.path()).is_empty());
    }

    #[test]
    fn delivered_job_row_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let manager = JobManager::for_root(dir.path());
        manager.start_with_meta("cm_delivered", "chat-1", JobMeta::default());
        manager.finish(
            "cm_delivered",
            JobStatus::Completed,
            Some("done".to_string()),
            None,
        );
        let path = job_file(dir.path(), "cm_delivered");
        assert!(path.is_file());
        manager.mark_delivered("cm_delivered");
        assert!(manager.get("cm_delivered").is_none());
        assert!(!path.exists());
    }

    #[test]
    fn background_receipts_match_upstream_job_texts() {
        assert_eq!(
            background_started_text("cm_x"),
            "Script cm_x started in the background. You'll be notified when it finishes. Don't poll, sleep, or run it again."
        );
        assert_eq!(
            background_moved_text("cm_x", None),
            "Script cm_x is still running after 2 minutes and moved to the background. You'll be notified when it finishes. Don't poll, sleep, or run it again."
        );
        assert!(background_moved_text("cm_x", Some(60_000)).contains("after 1 minute and"));
        assert!(background_moved_text("cm_x", Some(180_000)).contains("after 3 minutes and"));
        assert!(background_moved_text("cm_x", Some(45_000)).contains("after 45 seconds and"));
        assert!(background_moved_text("cm_x", Some(1_500)).contains("after 1.5 seconds and"));
        assert_eq!(notice_id("cm_abc"), "msg_abc");
        assert_eq!(notice_id("cmr_abc"), "msg_abc");
    }

    #[test]
    fn snapshot_running_job_resumes_instead_of_interrupted_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut info = JobInfo {
            id: "cm_resume".to_string(),
            chat_id: "chat-9".to_string(),
            status: JobStatus::Running,
            started_at_ms: 1,
            cwd: dir.path().to_string_lossy().to_string(),
            scope: "developer".to_string(),
            full: true,
            snapshot: true,
            ..JobInfo::default()
        };
        info.id = "cm_resume".to_string();
        write_job(
            &job_file(dir.path(), "cm_resume"),
            &info.status,
            &info.chat_id,
            None,
            None,
            1,
            None,
            false,
            Some(&info),
        );
        assert!(recover_notices(dir.path()).is_empty());
        let resumable = recover_resumable_jobs(dir.path());
        assert_eq!(resumable.len(), 1);
        assert_eq!(resumable[0].id, "cm_resume");
        assert_eq!(resumable[0].scope, "developer");
        assert!(resumable[0].full);
        assert!(resumable[0].snapshot);
    }

    #[test]
    fn restart_completed_script_reports_its_result_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = job_file(dir.path(), "cm_done");
        write_job(
            &path,
            &JobStatus::Completed,
            "chat-2",
            Some("done"),
            None,
            1,
            Some(2),
            false,
            None,
        );
        let notices = recover_notices(dir.path());
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("done"));
        acknowledge_notice(dir.path(), "cm_done");
        assert!(recover_notices(dir.path()).is_empty());
    }
}
