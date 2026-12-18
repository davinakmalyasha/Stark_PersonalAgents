//! Generic durable background-job registry — a trimmed port of upstream
//! `packages/core/src/job.ts` + `job/list.ts` + `job/recovery.ts` and
//! `packages/schema/src/job.ts` (MIT, OpenCode authors).
//!
//! One durable record per background job (shell, subagent, image,
//! video, codemode) under `.deep_agents/jobs/<id>.json`, holding the
//! upstream `Job.Info` shape plus the delivery state the background
//! notice machinery needs. The list surface returns running jobs and
//! finished jobs whose notice has not been consumed, retaining at most
//! 25 delivered finished rows (upstream `COMPLETED_LIMIT`).
//!
//! Producers mirror into the registry (codemode `JobManager`, shell
//! `ShellManager`, durable subagent spawns); the file scan on every
//! read keeps the server view current even for rows written by the
//! detached shell daemon process.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/job.ts): no
//! `experimental.job.updated` bus events yet (list is pull-based), no
//! in-process Deferred/scope machinery (Stark producers own their
//! execution; the registry is the durable index), and recovery actions
//! per kind stay with each producer's existing boot recovery.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Upstream `COMPLETED_LIMIT`: delivered finished rows retained.
const DELIVERED_LIMIT: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Shell,
    Subagent,
    Image,
    Video,
    Codemode,
}

impl JobKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobKind::Shell => "shell",
            JobKind::Subagent => "subagent",
            JobKind::Image => "image",
            JobKind::Video => "video",
            JobKind::Codemode => "codemode",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "shell" => JobKind::Shell,
            "subagent" => JobKind::Subagent,
            "image" => JobKind::Image,
            "video" => JobKind::Video,
            "codemode" => JobKind::Codemode,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Running,
    Completed,
    Error,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Completed => "completed",
            JobStatus::Error => "error",
            JobStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "running" => JobStatus::Running,
            "completed" => JobStatus::Completed,
            "error" => JobStatus::Error,
            "cancelled" => JobStatus::Cancelled,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobTime {
    pub started: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<i64>,
}

/// Upstream `Job.Info` tagged-union shape (schema/job.ts).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub kind: JobKind,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub status: JobStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub time: JobTime,
    // shell
    #[serde(rename = "shellID", default, skip_serializing_if = "Option::is_none")]
    pub shell_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    // subagent
    #[serde(
        rename = "childSessionID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub child_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    // image / video
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Shell persistent marker (`@opencode/schema/shell-persistent`): the
    /// process is meant to outlive the task that started it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub persistent: bool,
}

impl JobInfo {
    pub fn new(id: impl Into<String>, kind: JobKind, session_id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            session_id: session_id.into(),
            status: JobStatus::Running,
            title: None,
            time: JobTime {
                started: now_ms(),
                completed: None,
            },
            shell_id: None,
            command: None,
            child_session_id: None,
            agent: None,
            description: None,
            path: None,
            model: None,
            persistent: false,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredJob {
    info: JobInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default)]
    delivered: bool,
    /// Set by `session.background`: the foreground waiter polls this
    /// and detaches into background observation (upstream job
    /// `backgrounded` Deferred).
    #[serde(default, skip_serializing_if = "is_false")]
    backgrounded: bool,
}

#[derive(Debug, Clone, Default)]
pub struct JobFilter {
    pub session_id: Option<String>,
    pub kind: Option<JobKind>,
    pub status: Option<JobStatus>,
    pub descendants: bool,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone)]
pub struct JobResultInfo {
    pub info: JobInfo,
    pub output: Option<String>,
    pub error: Option<String>,
    pub delivered: bool,
}

pub struct JobRegistry {
    root: PathBuf,
    #[allow(dead_code)]
    lock: Mutex<()>,
}

static REGISTRIES: OnceLock<Mutex<HashMap<PathBuf, Arc<JobRegistry>>>> = OnceLock::new();

fn registries() -> &'static Mutex<HashMap<PathBuf, Arc<JobRegistry>>> {
    REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()))
}

impl JobRegistry {
    pub fn for_root(harness_root: impl Into<PathBuf>) -> Arc<Self> {
        let root = harness_root.into();
        if let Some(existing) = registries().lock().unwrap().get(&root) {
            return existing.clone();
        }
        let registry = Arc::new(Self {
            root: root.clone(),
            lock: Mutex::new(()),
        });
        registries().lock().unwrap().insert(root, registry.clone());
        registry
    }

    /// Test/local handle without the process-global cache.
    pub fn new(harness_root: impl Into<PathBuf>) -> Self {
        Self {
            root: harness_root.into(),
            lock: Mutex::new(()),
        }
    }

    fn dir(&self) -> PathBuf {
        self.root.join(".deep_agents").join("jobs")
    }

    fn file_for(&self, id: &str) -> PathBuf {
        self.dir().join(format!("{id}.json"))
    }

    fn load_all(&self) -> Vec<StoredJob> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(self.dir()) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(stored) = serde_json::from_str::<StoredJob>(&text) {
                out.push(stored);
            }
        }
        out
    }

    fn save(&self, stored: &StoredJob) {
        let path = self.file_for(&stored.info.id);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(stored).unwrap_or_default();
        let temporary = path.with_extension("json.tmp");
        if std::fs::write(&temporary, text).is_ok() {
            let _ = std::fs::rename(&temporary, &path);
        }
    }

    fn load_one(&self, id: &str) -> Option<StoredJob> {
        let text = std::fs::read_to_string(self.file_for(id)).ok()?;
        serde_json::from_str::<StoredJob>(&text).ok()
    }

    /// Registers (or replaces) a job row. Mirrors upstream job start:
    /// later updates flow through `update`.
    pub fn register(&self, info: JobInfo) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut stored = self.load_one(&info.id).unwrap_or(StoredJob {
            info: info.clone(),
            output: None,
            error: None,
            delivered: false,
            backgrounded: false,
        });
        let was_delivered = stored.delivered;
        stored.info = info;
        if stored.info.status == JobStatus::Running {
            stored.delivered = false;
        } else {
            stored.delivered = was_delivered;
        }
        self.save(&stored);
    }

    /// Applies a status transition with its output/error payload.
    pub fn update(
        &self,
        id: &str,
        status: JobStatus,
        output: Option<String>,
        error: Option<String>,
    ) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(mut stored) = self.load_one(id) else {
            return;
        };
        stored.info.status = status;
        if output.is_some() {
            stored.output = output;
        }
        if error.is_some() {
            stored.error = error;
        }
        if status != JobStatus::Running && stored.info.time.completed.is_none() {
            stored.info.time.completed = Some(now_ms());
        }
        if status == JobStatus::Running {
            stored.info.time.completed = None;
        }
        self.save(&stored);
    }

    /// Marks the completion notice consumed and prunes delivered
    /// finished rows beyond `DELIVERED_LIMIT` (oldest completed first).
    pub fn mark_delivered(&self, id: &str) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(mut stored) = self.load_one(id) else {
            return;
        };
        stored.delivered = true;
        self.save(&stored);
        self.prune_delivered_locked();
    }

    /// `session.background` (upstream `Job.backgroundAll`): flags every
    /// running job of the given kinds owned by the session so its
    /// foreground waiter detaches. Returns how many were flagged.
    pub fn mark_session_backgrounded(&self, session_id: &str, kinds: &[JobKind]) -> usize {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut flagged = 0;
        for mut stored in self.load_all() {
            if stored.info.status == JobStatus::Running
                && stored.info.session_id == session_id
                && kinds.contains(&stored.info.kind)
                && !stored.backgrounded
            {
                stored.backgrounded = true;
                self.save(&stored);
                flagged += 1;
            }
        }
        flagged
    }

    /// Whether `session.background` has flagged this job.
    pub fn is_backgrounded(&self, id: &str) -> bool {
        self.load_one(id).is_some_and(|stored| stored.backgrounded)
    }

    fn prune_delivered_locked(&self) {
        let mut delivered: Vec<StoredJob> = self
            .load_all()
            .into_iter()
            .filter(|stored| stored.delivered && stored.info.status != JobStatus::Running)
            .collect();
        if delivered.len() <= DELIVERED_LIMIT {
            return;
        }
        // Deterministic prune order: completion time, then start time,
        // then id. Same-millisecond completions (fast machines) must not
        // fall back to directory read order.
        delivered.sort_by(|left, right| {
            let key = |stored: &StoredJob| {
                (
                    stored
                        .info
                        .time
                        .completed
                        .unwrap_or(stored.info.time.started),
                    stored.info.time.started,
                    stored.info.id.clone(),
                )
            };
            key(left).cmp(&key(right))
        });
        let excess = delivered.len() - DELIVERED_LIMIT;
        for stored in delivered.iter().take(excess) {
            let _ = std::fs::remove_file(self.file_for(&stored.info.id));
        }
    }

    pub fn get(&self, id: &str) -> Option<JobInfo> {
        self.load_one(id).map(|stored| stored.info)
    }

    /// Every retained row's info (including delivered finished rows),
    /// for status refresh against producer stores.
    pub fn all_infos(&self) -> Vec<JobInfo> {
        self.load_all()
            .into_iter()
            .map(|stored| stored.info)
            .collect()
    }

    pub fn output_of(&self, id: &str) -> Option<(Option<String>, Option<String>)> {
        self.load_one(id)
            .map(|stored| (stored.output, stored.error))
    }

    /// Upstream list semantics: every retained durable row (running
    /// and finished; delivered rows are retained up to the prune
    /// limit), filtered by kind/status, and by session (optionally
    /// including descendants via the parent resolver, upstream
    /// `descends`).
    /// Final result payload of one job row (status + output/error).
    pub fn result(&self, id: &str) -> Option<JobResultInfo> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let stored = self.load_one(id)?;
        Some(JobResultInfo {
            info: stored.info,
            output: stored.output,
            error: stored.error,
            delivered: stored.delivered,
        })
    }

    pub fn list(
        &self,
        filter: &JobFilter,
        parent_of: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<JobInfo> {
        let mut items: Vec<JobInfo> = self
            .load_all()
            .into_iter()
            .map(|stored| stored.info)
            .filter(|info| filter.kind.is_none_or(|kind| info.kind == kind))
            .filter(|info| filter.status.is_none_or(|status| info.status == status))
            .collect();
        if let Some(session_id) = &filter.session_id {
            if filter.descendants {
                let session_id = session_id.clone();
                items.retain(|info| descends(parent_of, &info.session_id, &session_id));
            } else {
                items.retain(|info| &info.session_id == session_id);
            }
        }
        items.sort_by_key(|info| info.time.started);
        items
    }
}

fn descends(parent_of: &dyn Fn(&str) -> Option<String>, session_id: &str, ancestor: &str) -> bool {
    let mut seen: HashSet<String> = HashSet::new();
    let mut current: Option<String> = Some(session_id.to_string());
    while let Some(id) = current {
        if id == ancestor {
            return true;
        }
        if !seen.insert(id.clone()) {
            return false;
        }
        current = parent_of(&id);
    }
    false
}

/// Small sleep helper for producers that poll registry-backed state.
pub fn registry_poll_interval() -> Duration {
    Duration::from_millis(100)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;

    fn registry(dir: &Path) -> JobRegistry {
        JobRegistry::new(dir)
    }

    #[test]
    fn register_update_deliver_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path());
        let no_parent = |_id: &str| None;
        for index in 0..30 {
            let mut info = JobInfo::new(format!("job-{index}"), JobKind::Codemode, "session-1");
            info.time.started = index;
            reg.register(info);
            reg.update(
                &format!("job-{index}"),
                JobStatus::Completed,
                Some(format!("out-{index}")),
                None,
            );
            reg.mark_delivered(&format!("job-{index}"));
        }
        let listed = reg.list(&JobFilter::default(), &no_parent);
        // 30 finished+delivered, newest 25 retained.
        assert_eq!(listed.len(), DELIVERED_LIMIT);
        assert_eq!(listed.first().unwrap().id, "job-5");
        assert_eq!(listed.last().unwrap().id, "job-29");

        // Running rows are always listed regardless of delivery state.
        reg.register(JobInfo::new("job-live", JobKind::Shell, "session-1"));
        let listed = reg.list(&JobFilter::default(), &no_parent);
        assert_eq!(listed.len(), DELIVERED_LIMIT + 1);
        let shells = reg.list(
            &JobFilter {
                kind: Some(JobKind::Shell),
                ..Default::default()
            },
            &no_parent,
        );
        assert_eq!(shells.len(), 1);
        assert_eq!(shells[0].id, "job-live");
    }

    #[test]
    fn descendants_filter_walks_parents() {
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path());
        let mut child = JobInfo::new("job-child", JobKind::Subagent, "child-session");
        child.child_session_id = Some("child-session".to_string());
        reg.register(child);
        reg.register(JobInfo::new(
            "job-parent",
            JobKind::Codemode,
            "parent-session",
        ));
        let parent_of = |id: &str| match id {
            "child-session" => Some("parent-session".to_string()),
            _ => None,
        };
        let mine = reg.list(
            &JobFilter {
                session_id: Some("parent-session".to_string()),
                descendants: false,
                ..Default::default()
            },
            &parent_of,
        );
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].id, "job-parent");
        let all = reg.list(
            &JobFilter {
                session_id: Some("parent-session".to_string()),
                descendants: true,
                ..Default::default()
            },
            &parent_of,
        );
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn session_background_flags_running_jobs_only() {
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path());
        reg.register(JobInfo::new("sh-1", JobKind::Shell, "ses-1"));
        reg.register(JobInfo::new("cm-1", JobKind::Codemode, "ses-1"));
        reg.register(JobInfo::new("sh-2", JobKind::Shell, "ses-2"));
        let flagged = reg.mark_session_backgrounded("ses-1", &[JobKind::Shell, JobKind::Codemode]);
        assert_eq!(flagged, 2);
        assert!(reg.is_backgrounded("sh-1"));
        assert!(reg.is_backgrounded("cm-1"));
        assert!(!reg.is_backgrounded("sh-2"));
        assert!(!reg.is_backgrounded("missing"));
        // Re-registering (producer mirror) keeps the flag; finishing
        // does not clear it either (the waiter already detached).
        reg.register(JobInfo::new("sh-1", JobKind::Shell, "ses-1"));
        assert!(reg.is_backgrounded("sh-1"));
        reg.update("cm-1", JobStatus::Completed, Some("ok".to_string()), None);
        assert!(reg.is_backgrounded("cm-1"));
    }

    #[test]
    fn info_serializes_upstream_shape() {
        let mut info = JobInfo::new("sh_1", JobKind::Shell, "ses_1");
        info.shell_id = Some("sh_1".to_string());
        info.command = Some("echo hi".to_string());
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["kind"], json!("shell"));
        assert_eq!(value["sessionID"], json!("ses_1"));
        assert_eq!(value["shellID"], json!("sh_1"));
        assert_eq!(value["status"], json!("running"));
        assert!(value.get("title").is_none());
        assert!(value["time"].get("completed").is_none());
        assert!(value.get("persistent").is_none());
        info.persistent = true;
        let marked = serde_json::to_value(&info).unwrap();
        assert_eq!(marked["persistent"], json!(true));
        let legacy: JobInfo = serde_json::from_value(value).unwrap();
        assert!(!legacy.persistent);
    }
}
