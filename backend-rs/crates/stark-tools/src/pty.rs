//! PTY session service, ported from
//! `vendor/opencode/packages/core/src/pty.ts`
//! (`@opencode/schema` Pty contract: `pty_…` ids, running/exited,
//! create/update/remove/write/attach with cursor replay).
//!
//! Behavior mirrors upstream: retained output ring (2 MB) with an
//! absolute byte cursor, attach replay (`-1` tails), exited sessions
//! stay observable until the exited cap (25) evicts them, resize via
//! `update`. Stark divergence: the wire transport is cursor polling
//! (see server routes) instead of the upstream WebSocket socket, and
//! the environment is built from the sandbox secret set rather than
//! inheriting the server process env wholesale.
//! DIVERGES FROM vendor/opencode (packages/server/src/handlers/pty-socket.ts):
//! poll attach instead of WebSocket frames; attach on an exited session
//! returns remaining output for the poll transport instead of closing.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::processes::{ProcessManager, ProcessStatus, SpawnSpec};

pub const BUFFER_LIMIT: usize = 1024 * 1024 * 2;
pub const EXITED_LIMIT: usize = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyError {
    NotFound(String),
    Exited(String),
    Failed(String),
}

impl std::fmt::Display for PtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PtyError::NotFound(id) => write!(f, "PTY session not found: {id}"),
            PtyError::Exited(id) => write!(f, "PTY session exited: {id}"),
            PtyError::Failed(message) => write!(f, "{message}"),
        }
    }
}
impl std::error::Error for PtyError {}

pub type PtyResult<T> = Result<T, PtyError>;

pub fn new_pty_id() -> String {
    format!("pty_{}", &uuid::Uuid::new_v4().simple().to_string()[..26])
}

#[derive(Debug, Clone)]
pub struct PtyInfo {
    pub id: String,
    pub title: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub status: String,
    pub pid: i64,
    pub exit_code: Option<i64>,
}

impl PtyInfo {
    pub fn to_json(&self) -> Value {
        let mut info = json!({
            "id": self.id,
            "title": self.title,
            "command": self.command,
            "args": self.args,
            "cwd": self.cwd,
            "status": self.status,
            "pid": self.pid,
        });
        if let Some(exit) = self.exit_code {
            info["exitCode"] = json!(exit);
        }
        info
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreatePtyInput {
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    pub title: Option<String>,
    pub env: Vec<(String, String)>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct AttachOutput {
    pub replay: String,
    pub cursor: i64,
    pub status: String,
    pub exit_code: Option<i64>,
    /// Subscriber token from `attach` (for `detach`); empty for the
    /// poll-friendly `output_since` path.
    pub token: String,
}

struct Ring {
    data: VecDeque<u8>,
    start: i64,
}

impl Ring {
    fn new() -> Self {
        Self {
            data: VecDeque::new(),
            start: 0,
        }
    }
    fn append(&mut self, chunk: &[u8]) {
        self.data.extend(chunk.iter().copied());
        if self.data.len() > BUFFER_LIMIT {
            let excess = self.data.len() - BUFFER_LIMIT;
            self.data.drain(..excess);
            self.start += excess as i64;
        }
    }
    fn end(&self) -> i64 {
        self.start + self.data.len() as i64
    }
    fn read_from(&self, cursor: i64) -> (String, i64) {
        let end = self.end();
        if cursor < 0 {
            return (String::new(), end);
        }
        let from = cursor.max(self.start);
        if from >= end {
            return (String::new(), end);
        }
        let offset = (from - self.start) as usize;
        let bytes: Vec<u8> = self.data.iter().skip(offset).copied().collect();
        (String::from_utf8_lossy(&bytes).into_owned(), end)
    }
}

struct Session {
    info: Mutex<PtyInfo>,
    ring: Mutex<Ring>,
    subscribers: DashMap<String, mpsc::UnboundedSender<String>>,
}

impl Session {
    fn append(&self, chunk: &[u8]) {
        // Ring append and subscriber fan-out under one lock hold so
        // `attach` (insert + snapshot under the same lock) can never
        // deliver a chunk both in replay and as a live frame.
        let mut ring = self.ring.lock().unwrap();
        ring.append(chunk);
        let text = String::from_utf8_lossy(chunk).into_owned();
        for entry in self.subscribers.iter() {
            let _ = entry.value().send(text.clone());
        }
    }
}

pub struct PtyManager {
    processes: Arc<ProcessManager>,
    sessions: DashMap<String, Arc<Session>>,
    exit_order: Mutex<Vec<String>>,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyManager {
    pub fn new() -> Self {
        Self {
            processes: Arc::new(ProcessManager::new()),
            sessions: DashMap::new(),
            exit_order: Mutex::new(Vec::new()),
        }
    }

    pub fn processes(&self) -> &Arc<ProcessManager> {
        &self.processes
    }

    fn refresh(&self, session: &Session) {
        let id = session.info.lock().unwrap().id.clone();
        // Killed processes never transition to Exited in the process
        // manager, but upstream counts them as exited sessions.
        if let Ok(status) = self.processes.status(&id)
            && matches!(status, ProcessStatus::Exited(_) | ProcessStatus::Killed)
        {
            let mut info = session.info.lock().unwrap();
            if info.status == "running" {
                info.status = "exited".to_string();
                if let ProcessStatus::Exited(code) = status {
                    info.exit_code = code.map(i64::from);
                }
            }
        }
    }

    pub fn list(&self) -> Vec<PtyInfo> {
        self.sessions
            .iter()
            .map(|entry| {
                self.refresh(entry.value());
                entry.value().info.lock().unwrap().clone()
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> PtyResult<PtyInfo> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| PtyError::NotFound(id.to_string()))?;
        self.refresh(session.value());
        Ok(session.value().info.lock().unwrap().clone())
    }

    pub async fn create(self: &Arc<Self>, input: CreatePtyInput) -> PtyResult<PtyInfo> {
        let cwd = input
            .cwd
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        if !cwd.is_dir() {
            return Err(PtyError::Failed(format!(
                "Working directory does not exist: {}",
                cwd.display()
            )));
        }
        let program = input.command.clone().unwrap_or_else(|| {
            crate::shell_select::resolve(crate::shell_select::ShellPriority::Config)
        });
        let mut args = input.args.clone().unwrap_or_default();
        if crate::shell_select::login(&program) {
            args.push("-l".to_string());
        }
        let id = new_pty_id();
        let title = input
            .title
            .clone()
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| format!("Terminal {}", &id[id.len() - 4..]));
        let mut env = input.env.clone();
        env.push(("OPENCODE_TERMINAL".to_string(), "1".to_string()));
        env.push(("STARK_TERMINAL".to_string(), "1".to_string()));
        let session = Arc::new(Session {
            info: Mutex::new(PtyInfo {
                id: id.clone(),
                title,
                command: program.clone(),
                args: args.clone(),
                cwd: cwd.to_string_lossy().to_string(),
                status: "running".to_string(),
                pid: 0,
                exit_code: None,
            }),
            ring: Mutex::new(Ring::new()),
            subscribers: DashMap::new(),
        });
        let on_chunk_owner = session.clone();
        let on_chunk: crate::processes::ChunkHook =
            Arc::new(move |chunk: &[u8]| on_chunk_owner.append(chunk));
        let spec = SpawnSpec {
            program: program.clone(),
            args: args.clone(),
            env,
            sink: None,
            on_chunk: Some(on_chunk),
            size: match (input.cols, input.rows) {
                (Some(cols), Some(rows)) => Some((cols, rows)),
                _ => None,
            },
        };
        let spawned = self
            .processes
            .spawn_spec(&spec, &program, &cwd, "pty", Some(id.clone()), true)
            .map_err(PtyError::Failed)?;
        {
            let mut info = session.info.lock().unwrap();
            info.pid = spawned.pid as i64;
        }
        self.sessions.insert(id.clone(), session.clone());
        let manager = self.clone();
        let monitor_id = id.clone();
        tokio::spawn(async move {
            let _ = manager.processes().wait_status(&monitor_id, u64::MAX).await;
            manager.on_exit(&monitor_id);
        });
        Ok(session.info.lock().unwrap().clone())
    }

    fn on_exit(&self, id: &str) {
        let Some(session) = self.sessions.get(id).map(|entry| entry.value().clone()) else {
            return;
        };
        self.refresh(&session);
        // End every attachment (upstream `notifyEnd`): dropping the
        // senders closes each subscriber channel, which the connect
        // handler turns into Close(1000).
        session.subscribers.clear();
        {
            let mut order = self.exit_order.lock().unwrap();
            if !order.iter().any(|existing| existing == id) {
                order.push(id.to_string());
            }
            while order.len() > EXITED_LIMIT {
                let oldest = order.remove(0);
                self.sessions.remove(&oldest);
            }
        }
    }

    pub fn update(
        &self,
        id: &str,
        title: Option<&str>,
        size: Option<(u16, u16)>,
    ) -> PtyResult<PtyInfo> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| PtyError::NotFound(id.to_string()))?;
        self.refresh(session.value());
        {
            let mut info = session.value().info.lock().unwrap();
            if let Some(title) = title.filter(|value| !value.is_empty()) {
                info.title = title.to_string();
            }
        }
        if let Some((cols, rows)) = size
            && session.value().info.lock().unwrap().status == "running"
        {
            self.processes
                .resize_pty(id, cols, rows)
                .map_err(PtyError::Failed)?;
        }
        Ok(session.value().info.lock().unwrap().clone())
    }

    pub async fn write(&self, id: &str, data: &str) -> PtyResult<()> {
        let info = self.get(id)?;
        if info.status != "running" {
            return Ok(());
        }
        self.processes
            .write_input(id, data)
            .await
            .map_err(PtyError::Failed)
    }

    pub fn remove(&self, id: &str) -> PtyResult<()> {
        let (_, session) = self
            .sessions
            .remove(id)
            .ok_or_else(|| PtyError::NotFound(id.to_string()))?;
        let _ = self.processes.kill(id);
        let _ = self.processes.remove(id);
        session.subscribers.clear();
        Ok(())
    }

    /// Attach with replay (upstream `Pty.attach`): exited sessions error.
    pub fn attach(
        &self,
        id: &str,
        cursor: Option<i64>,
    ) -> PtyResult<(AttachOutput, mpsc::UnboundedReceiver<String>)> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| PtyError::NotFound(id.to_string()))?;
        let session = session.value().clone();
        self.refresh(&session);
        let info = session.info.lock().unwrap().clone();
        if info.status != "running" {
            return Err(PtyError::Exited(id.to_string()));
        }
        let token = format!("sub-{}", uuid::Uuid::new_v4().simple());
        let (tx, rx) = mpsc::unbounded_channel();
        let from = cursor.unwrap_or(0);
        // Insert + snapshot under the ring lock (see `Session::append`):
        // no chunk can land in both the replay and the live stream.
        let (replay, end) = {
            let ring = session.ring.lock().unwrap();
            // Recheck under the lock: an exit/remove landing between
            // the status check above and this insert would orphan
            // the subscriber (its channel would never close).
            if session.info.lock().unwrap().status != "running" {
                return Err(PtyError::Exited(id.to_string()));
            }
            if !self
                .sessions
                .get(id)
                .is_some_and(|entry| Arc::ptr_eq(entry.value(), &session))
            {
                return Err(PtyError::NotFound(id.to_string()));
            }
            session.subscribers.insert(token.clone(), tx);
            ring.read_from(from)
        };
        Ok((
            AttachOutput {
                replay,
                cursor: end,
                status: info.status,
                exit_code: info.exit_code,
                token,
            },
            rx,
        ))
    }

    /// Poll-friendly attach: exited sessions return remaining output with
    /// their status instead of erroring.
    pub fn output_since(&self, id: &str, cursor: Option<i64>) -> PtyResult<AttachOutput> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| PtyError::NotFound(id.to_string()))?;
        let session = session.value().clone();
        self.refresh(&session);
        let info = session.info.lock().unwrap().clone();
        let from = cursor.unwrap_or(0);
        let (replay, end) = session.ring.lock().unwrap().read_from(from);
        Ok(AttachOutput {
            replay,
            cursor: end,
            status: info.status,
            exit_code: info.exit_code,
            token: String::new(),
        })
    }

    pub fn detach(&self, id: &str, token: &str) {
        if let Some(session) = self.sessions.get(id) {
            session.value().subscribers.remove(token);
        }
    }

    pub fn kill_all(&self) {
        for entry in self.sessions.iter() {
            let _ = self.processes.kill(entry.key());
        }
        self.processes.kill_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_replays_from_cursor_and_tails() {
        let mut ring = Ring::new();
        ring.append(b"hello ");
        ring.append(b"world");
        let (replay, end) = ring.read_from(0);
        assert_eq!(replay, "hello world");
        assert_eq!(end, 11);
        let (replay, end) = ring.read_from(6);
        assert_eq!(replay, "world");
        assert_eq!(end, 11);
        let (replay, end) = ring.read_from(-1);
        assert_eq!(replay, "");
        assert_eq!(end, 11);
        // Stale cursor before the retained window clamps to the window.
        let (replay, _) = ring.read_from(2);
        assert_eq!(replay, "llo world");
    }

    #[test]
    fn ring_truncates_to_cap_adjusting_start() {
        let mut ring = Ring::new();
        ring.append(&vec![b'a'; BUFFER_LIMIT + 5]);
        assert_eq!(ring.data.len(), BUFFER_LIMIT);
        assert_eq!(ring.start, 5);
        let (replay, end) = ring.read_from(0);
        assert_eq!(replay.len(), BUFFER_LIMIT);
        assert_eq!(end, BUFFER_LIMIT as i64 + 5);
    }
}
