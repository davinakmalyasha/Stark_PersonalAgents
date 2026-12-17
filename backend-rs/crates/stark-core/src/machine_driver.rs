//! Machine process driver — a port of upstream
//! `packages/core/src/machine/driver.ts` process lifecycle
//! (`startProcess`/`receive`/`write`/`stop`) and machine filesystem
//! over the wire-v3/v4 links in `machine_link.rs` / `machine_mux.rs`
//! (MIT, OpenCode authors).
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/machine/driver.ts):
//! - Link failover follows upstream `connect`: a restarted instance
//!   loses the old link and every draining link at once (tracked
//!   processes fail `Restarted`/`Unknown`); a same-instance
//!   replacement drains make-before-break (GOAWAY Superseded, 5s
//!   grace) while pending replies land. The serve loop lingers
//!   until its next message or carrier end after the grace fires,
//!   where upstream interrupts the stream at once.
//! - Peer links are implemented in `machine_peer`; their requests use
//!   the generic pending-`req` surface below (`peer_request`).
//! - Process output is retained in bounded in-memory queues keyed by
//!   stream; consumers poll snapshots rather than Effect streams.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::machine_link::MachineConnection;
use crate::machine_mux::{self as mux, ChannelClass, MuxChannel, OpenPayload, reset_code};

/// Upstream `START_GRACE`: after link loss during start, wait this
/// long before failing `Unknown`.
pub const START_GRACE: Duration = Duration::from_secs(15);
/// Upstream `RELEASE_FORCE_KILL_AFTER` (CrossSpawnSpawner).
pub const RELEASE_FORCE_KILL_AFTER: Duration = Duration::from_secs(3);
/// Upstream `MAX_STDIN_CHUNK_SIZE`.
pub const MAX_STDIN_CHUNK: usize = 64 * 1024;
/// Files over 64 KiB (and all unbounded reads/streams) use binary
/// `mux-v1` `bulk` channels when available.
pub const BULK_THRESHOLD: usize = 64 * 1024;
/// Cap whole-file buffered `files.read` over `bulk-read` (64 MiB on
/// Node/Bun, 16 MiB on workerd's 128 MB isolates; use `stream` for
/// larger files).
pub const MAX_BUFFERED_BULK_READ: u64 = 64 * 1024 * 1024;
pub const MAX_WORKERD_BUFFERED_BULK_READ: u64 = 16 * 1024 * 1024;
/// Largest safe JSON integer (upstream `Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
/// Retained output per process/stream (driver queues are unbounded
/// upstream; Stark bounds them for the poll surface).
const OUTPUT_CAP: usize = 8 * 1024 * 1024;

fn b64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn b64_decode(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
        .or_else(|| base64::engine::general_purpose::STANDARD.decode(text).ok())
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProcessLostReason {
    Restarted,
    Missing,
    Refused { detail: String },
    Disconnected,
}

#[derive(Debug, Clone)]
pub struct MachineProcessError {
    pub message: String,
    pub lost: Option<ProcessLostReason>,
}

impl std::fmt::Display for MachineProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for MachineProcessError {}

#[derive(Clone, Debug)]
pub struct StartedProcess {
    pub id: String,
    pub pid: i64,
}

#[derive(Default, Clone)]
struct OutputQueues {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    all: Vec<u8>,
}

struct ProcessState {
    started: Option<Result<i64, MachineProcessError>>,
    started_waiters: Vec<tokio::sync::oneshot::Sender<Result<i64, MachineProcessError>>>,
    exited: Option<Value>,
    delivered: usize,
    output: Option<OutputQueues>,
    stdin_pending_req: Option<i64>,
}

impl ProcessState {
    fn push_output(&mut self, stream: &str, bytes: &[u8]) {
        let Some(output) = self.output.as_mut() else {
            return;
        };
        match stream {
            "stdout" => {
                output.stdout.extend_from_slice(bytes);
                trim_head(&mut output.stdout);
            }
            "stderr" => {
                output.stderr.extend_from_slice(bytes);
                trim_head(&mut output.stderr);
            }
            _ => {}
        }
        output.all.extend_from_slice(bytes);
        trim_head(&mut output.all);
    }
}

fn trim_head(buffer: &mut Vec<u8>) {
    if buffer.len() > OUTPUT_CAP {
        let drain = buffer.len() - OUTPUT_CAP;
        buffer.drain(..drain);
    }
}

struct PendingEntry {
    tx: tokio::sync::oneshot::Sender<Value>,
    /// Connection the request was sent on (upstream per-Link
    /// `pending`): failover drains only the superseded link's
    /// entries; `None` when no connection was live at send time.
    conn_id: Option<u64>,
}

fn current_conn_id(machine: &str) -> Option<u64> {
    crate::machine_link::live_connection(machine).map(|connection| connection.id)
}

struct MachineDriver {
    instance: Option<String>,
    processes: HashMap<String, ProcessState>,
    pending: HashMap<i64, PendingEntry>,
    next_req: i64,
    /// When the current link was lost (None while online). Unstarted
    /// processes fail `Unknown` only after START_GRACE from this
    /// instant (upstream `live.lost` + grace race).
    link_lost_at: Option<std::time::Instant>,
}

fn drivers() -> &'static Mutex<HashMap<String, Arc<Mutex<MachineDriver>>>> {
    static DRIVERS: OnceLock<Mutex<HashMap<String, Arc<Mutex<MachineDriver>>>>> = OnceLock::new();
    DRIVERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn driver_for(machine: &str) -> Arc<Mutex<MachineDriver>> {
    drivers()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(machine.to_string())
        .or_insert_with(|| {
            Arc::new(Mutex::new(MachineDriver {
                instance: None,
                processes: HashMap::new(),
                pending: HashMap::new(),
                next_req: 1,
                link_lost_at: None,
            }))
        })
        .clone()
}

/// On (re)connect hello: a new worker instance means every tracked
/// process is gone (`Restarted`); same instance reattaches running
/// processes from their delivered offsets (upstream `serve` resume).
/// Returns the `attach` messages the caller must send on the NEW
/// connection (upstream sends on `current` in the same step).
pub fn on_hello(
    machine: &str,
    hello: &Value,
    previous: Option<&MachineConnection>,
) -> (Vec<Value>, HelloPreviousDisposition) {
    let instance = hello
        .get("instance")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let driver = driver_for(machine);
    let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
    let restarted = guard
        .instance
        .as_deref()
        .is_some_and(|current| current != instance);
    guard.instance = Some(instance.clone());
    guard.link_lost_at = None;
    let mut attaches = Vec::new();
    let disposition = if restarted {
        // Pending RPCs fail (upstream `lose`-equivalent on restart).
        let pending: Vec<_> = guard.pending.drain().collect();
        drop(pending);
        let ids: Vec<String> = guard.processes.keys().cloned().collect();
        for id in ids {
            let unstarted = guard
                .processes
                .get(&id)
                .is_some_and(|process| process.started.is_none());
            fail_process_locked(
                &mut guard,
                &id,
                if unstarted {
                    // Upstream: unstarted + restarted => Unknown (the
                    // start may or may not have happened on the new worker).
                    MachineProcessError {
                        message: format!(
                            "Lost connection to {machine}. The command may or may not have started."
                        ),
                        lost: Some(ProcessLostReason::Disconnected),
                    }
                } else {
                    MachineProcessError {
                        message: format!("{machine}'s worker restarted, the process was lost"),
                        lost: Some(ProcessLostReason::Restarted),
                    }
                },
            );
        }
        HelloPreviousDisposition::Restarted
    } else {
        // Same instance: the previous link drains while it still has
        // pending replies or open mux channels (upstream `connect`),
        // and is lost at once otherwise.
        let disposition = match previous {
            None => HelloPreviousDisposition::NoPrevious,
            Some(previous) => {
                let has_pending = guard
                    .pending
                    .values()
                    .any(|entry| entry.conn_id == Some(previous.id));
                let open_channels = previous
                    .mux
                    .as_ref()
                    .map(|mux| mux.open_channels())
                    .unwrap_or(0);
                if has_pending || open_channels > 0 {
                    HelloPreviousDisposition::Draining
                } else {
                    HelloPreviousDisposition::Lost
                }
            }
        };
        // Same instance: reattach from delivered offsets.
        let listed: HashMap<String, i64> = hello
            .get("processes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some((
                            item.get("id")?.as_str()?.to_string(),
                            item.get("pid")?.as_i64()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let tracked: Vec<String> = guard.processes.keys().cloned().collect();
        for id in tracked {
            let unstarted = guard
                .processes
                .get(&id)
                .is_some_and(|p| p.started.is_none());
            match listed.get(&id) {
                Some(pid) => {
                    let delivered = guard.processes.get(&id).map(|p| p.delivered).unwrap_or(0);
                    if let Some(process) = guard.processes.get_mut(&id)
                        && process.started.is_none()
                    {
                        settle_started(process, Ok(*pid));
                    }
                    attaches.push(json!({"type": "attach", "id": id, "from": delivered}));
                }
                None => {
                    if unstarted {
                        // Upstream: unstarted + missing on same instance =>
                        // NotSent-equivalent (never reached the worker).
                        fail_process_locked(
                            &mut guard,
                            &id,
                            MachineProcessError {
                                message: format!("{machine} is offline, command not sent"),
                                lost: Some(ProcessLostReason::Disconnected),
                            },
                        );
                    } else {
                        fail_process_locked(
                            &mut guard,
                            &id,
                            MachineProcessError {
                                message: format!("{machine}'s worker no longer has the process"),
                                lost: Some(ProcessLostReason::Missing),
                            },
                        );
                    }
                }
            }
        }
        disposition
    };
    // Upstream cleanup on every connect (first hello, restart and
    // same-instance alike): hello-listed processes nobody tracks are
    // killed when still running and released (forgotten starts).
    for entry in hello
        .get("processes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        if guard.processes.contains_key(id) {
            continue;
        }
        if entry.get("state").and_then(Value::as_str) == Some("running") {
            attaches.push(json!({"type": "kill", "id": id, "signal": "SIGKILL"}));
        }
        attaches.push(json!({"type": "release", "id": id}));
    }
    (attaches, disposition)
}

/// What happens to the link a reconnect supersedes (upstream
/// driver `connect`): a restarted instance loses it and every
/// draining link at once; a same-instance link with pending
/// replies or open mux channels drains make-before-break; any
/// other superseded link is lost immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloPreviousDisposition {
    NoPrevious,
    Lost,
    Draining,
    Restarted,
}

/// How long a replaced same-instance link keeps draining in-flight
/// replies before they are failed (upstream `DRAIN_GRACE`).
pub const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// A draining link is drained once it has no pending RPCs tagged
/// to it and no open mux channels (upstream `checkDrained`).
pub fn link_drained(machine: &str, connection_id: u64, mux_open_channels: usize) -> bool {
    if mux_open_channels > 0 {
        return false;
    }
    let driver = driver_for(machine);
    let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
    !guard
        .pending
        .values()
        .any(|entry| entry.conn_id == Some(connection_id))
}

/// A draining (superseded) link ended or its grace expired:
/// fail only the pending RPCs sent on it (upstream `lose` for a
/// drained link); the current link and its pending are untouched.
pub fn on_draining_link_ended(machine: &str, connection_id: u64) {
    let driver = driver_for(machine);
    let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
    let doomed: Vec<i64> = guard
        .pending
        .iter()
        .filter(|(_, entry)| entry.conn_id == Some(connection_id))
        .map(|(req, _)| *req)
        .collect();
    for req in &doomed {
        guard.pending.remove(req);
    }
    if !doomed.is_empty() {
        for process in guard.processes.values_mut() {
            if process
                .stdin_pending_req
                .is_some_and(|req| doomed.contains(&req))
            {
                process.stdin_pending_req = None;
            }
        }
    }
}

fn settle_started(process: &mut ProcessState, result: Result<i64, MachineProcessError>) {
    if process.started.is_some() {
        return;
    }
    process.started = Some(result.clone());
    for waiter in process.started_waiters.drain(..) {
        let _ = waiter.send(result.clone());
    }
}

fn fail_process_locked(driver: &mut MachineDriver, id: &str, error: MachineProcessError) {
    let Some(mut process) = driver.processes.remove(id) else {
        return;
    };
    settle_started(
        &mut process,
        Err(MachineProcessError {
            message: error.message.clone(),
            lost: error.lost.clone(),
        }),
    );
    if process.exited.is_none() {
        process.exited = Some(json!({"error": error.message}));
    }
    driver.processes.insert(id.to_string(), process);
}

fn send_to_worker(machine: &str, message: Value) -> Result<(), MachineProcessError> {
    let Some(connection) = crate::machine_link::live_connection(machine) else {
        return Err(MachineProcessError {
            message: format!(
                "Lost connection to {machine}. The command may or may not have started."
            ),
            lost: Some(ProcessLostReason::Disconnected),
        });
    };
    connection
        .outbox
        .send(message)
        .map_err(|_| MachineProcessError {
            message: format!(
                "Lost connection to {machine}. The command may or may not have started."
            ),
            lost: Some(ProcessLostReason::Disconnected),
        })
}

/// Removes a pending RPC entry when its caller drops (timeout,
/// cancellation, failed send), mirroring upstream `sendRequest`'s
/// `Effect.ensuring(() => current.pending.delete(requestID))`.
struct PendingRequestGuard {
    machine: String,
    req: i64,
    armed: bool,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        driver_for(&self.machine)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .remove(&self.req);
    }
}

/// Generic pending-RPC send (fs/stdin/peer/update share `req`
/// matching upstream `sendRequest`).
pub async fn call_worker(
    machine: &str,
    mut message: Value,
    timeout: Duration,
) -> Result<Value, MachineProcessError> {
    let req = {
        let driver = driver_for(machine);
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        let req = guard.next_req;
        guard.next_req += 1;
        req
    };
    message["req"] = json!(req);
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let driver = driver_for(machine);
        driver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .insert(
                req,
                PendingEntry {
                    tx,
                    conn_id: current_conn_id(machine),
                },
            );
    }
    let mut pending = PendingRequestGuard {
        machine: machine.to_string(),
        req,
        armed: true,
    };
    send_to_worker(machine, message)?;
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(reply)) => {
            pending.armed = false;
            Ok(reply)
        }
        // The connection went away before an answer (link lost or a
        // superseded draining link gave up): `Unknown` to the caller.
        Ok(Err(_)) => Err(MachineProcessError {
            message: format!(
                "Lost connection to {machine}. The command may or may not have started."
            ),
            lost: Some(ProcessLostReason::Disconnected),
        }),
        // The link is alive but the worker did not answer in time:
        // not a loss (`lost: None`), so `update_machine` reports the
        // upstream `UpdateTimeout` instead of `Unknown`.
        Err(_) => Err(MachineProcessError {
            message: format!("{machine}'s worker did not answer within {timeout:?}"),
            lost: None,
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerRpcError {
    /// No live connection to send on (upstream `Machine.NotSent`).
    NotSent,
    /// The connection went away before an answer arrived (`Machine.Unknown`).
    Unknown,
    /// The worker answered with `ok: false` (`Machine.PeerFailed` reason).
    Failed(String),
}

/// Sends one peer request on the machine's current connection and
/// waits for its `{type:"peer", req, ok}` answer (upstream driver
/// `peer` + `sendRequest`). Link up/down bookkeeping for
/// `peer-accept`/`peer-connect`/`peer-close` applies on success to the
/// active connection.
pub async fn peer_request(machine: &str, mut request: Value) -> Result<Value, PeerRpcError> {
    let Some(connection) = crate::machine_link::live_connection(machine) else {
        return Err(PeerRpcError::NotSent);
    };
    let kind = request
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let link = request
        .get("link")
        .and_then(Value::as_str)
        .map(str::to_string);
    let req = {
        let driver = driver_for(machine);
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        let req = guard.next_req;
        guard.next_req += 1;
        req
    };
    request["req"] = json!(req);
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let driver = driver_for(machine);
        driver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .insert(
                req,
                PendingEntry {
                    tx,
                    conn_id: current_conn_id(machine),
                },
            );
    }
    let mut pending = PendingRequestGuard {
        machine: machine.to_string(),
        req,
        armed: true,
    };
    if connection.outbox.send(request).is_err() {
        return Err(PeerRpcError::Unknown);
    }
    match rx.await {
        Ok(reply) => {
            pending.armed = false;
            if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                if let Some(link) = link {
                    let is_open =
                        matches!(kind.as_deref(), Some("peer-accept") | Some("peer-connect"));
                    let is_close = kind.as_deref() == Some("peer-close");
                    if (is_open || is_close)
                        && let Some(active) = crate::machine_link::live_connection(machine)
                    {
                        if is_open {
                            active.add_link(&link);
                        } else {
                            active.remove_link(&link);
                        }
                    }
                }
                Ok(reply)
            } else {
                Err(PeerRpcError::Failed(
                    reply
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("peer request refused")
                        .to_string(),
                ))
            }
        }
        Err(_) => Err(PeerRpcError::Unknown),
    }
}

// ---------------------------------------------------------------------------
// Machine filesystem (upstream driver `environment.files` overrides):
// small operations ride control-channel JSON; mux-v1 links stream files
// over binary `bulk-read` / `bulk-write` channels.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpErrorKind {
    NotFound,
    WrongKind { actual: String },
    Failed { transient: bool },
}

/// A machine filesystem error (upstream `Environment.NotFound` /
/// `WrongKind` / `Failed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOpError {
    pub kind: FileOpErrorKind,
    pub path: String,
    pub message: String,
}

impl FileOpError {
    fn failed(path: &str, message: impl Into<String>, transient: bool) -> Self {
        Self {
            kind: FileOpErrorKind::Failed { transient },
            path: path.to_string(),
            message: message.into(),
        }
    }

    /// Wire `FsError` JSON (`kind`, `message`, optional `actual`).
    pub fn fs_error_json(&self) -> Value {
        match &self.kind {
            FileOpErrorKind::NotFound => {
                json!({"kind": "not_found", "message": self.message})
            }
            FileOpErrorKind::WrongKind { actual } => {
                json!({"kind": "wrong_kind", "message": self.message, "actual": actual})
            }
            FileOpErrorKind::Failed { .. } => {
                json!({"kind": "failed", "message": self.message})
            }
        }
    }
}

impl std::fmt::Display for FileOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for FileOpError {}

#[derive(Debug, Clone)]
pub struct FileReadResult {
    pub info: Value,
    pub bytes: Vec<u8>,
}

fn file_op_error_from_reply(path: &str, call: &str, reply: &Value) -> FileOpError {
    let error = reply.get("error").cloned().unwrap_or(Value::Null);
    let kind = error
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{call} failed: {path}"));
    let allowed = match call {
        "read" | "list" => matches!(kind, "not_found" | "wrong_kind"),
        "stat" | "move" => kind == "not_found",
        _ => false,
    };
    if allowed && kind == "not_found" {
        return FileOpError {
            kind: FileOpErrorKind::NotFound,
            path: path.to_string(),
            message,
        };
    }
    if allowed && kind == "wrong_kind" && error.get("actual").is_some_and(valid_file_type) {
        return FileOpError {
            kind: FileOpErrorKind::WrongKind {
                actual: error
                    .get("actual")
                    .and_then(Value::as_str)
                    .unwrap_or("other")
                    .to_string(),
            },
            path: path.to_string(),
            message,
        };
    }
    FileOpError {
        kind: FileOpErrorKind::Failed { transient: false },
        path: path.to_string(),
        message,
    }
}

fn valid_file_type(value: &Value) -> bool {
    matches!(
        value.as_str(),
        Some("file" | "directory" | "symlink" | "other")
    )
}

fn valid_file_info(value: &Value) -> bool {
    value.is_object()
        && value.get("type").is_some_and(valid_file_type)
        && value
            .get("size")
            .and_then(Value::as_u64)
            .is_some_and(|size| size <= MAX_SAFE_INTEGER)
        && value.get("mtimeMs").is_some_and(Value::is_number)
}

fn matches_reply(call: &str, result: &Value) -> bool {
    match call {
        "read" => {
            result.is_object()
                && result.get("info").is_some_and(valid_file_info)
                && result.get("bytes").is_some_and(Value::is_string)
        }
        "write" | "append" | "remove" | "mkdir" | "move" => result.is_null(),
        _ => true,
    }
}

impl FileOpError {
    fn not_sent(connection: &MachineConnection, path: &str) -> Self {
        Self::failed(
            path,
            format!("{} is offline, command not sent", connection.machine),
            true,
        )
    }

    fn unknown(connection: &MachineConnection, path: &str) -> Self {
        Self::failed(
            path,
            format!(
                "Lost connection to {}. The command may or may not have started.",
                connection.machine
            ),
            true,
        )
    }
}

/// Sends one control-channel `fs` call with upstream `call`
/// semantics: offline check, read range validation, control message
/// size check, no timeout, pending-entry cleanup on cancellation.
/// Returns the raw reply (`ok`/`error`/`result`).
pub async fn call_fs(
    connection: &Arc<MachineConnection>,
    request: Value,
) -> Result<Value, FileOpError> {
    let call_name = request
        .get("call")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let path = request
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if crate::machine_link::live_connection(&connection.machine).is_none() {
        return Err(FileOpError::not_sent(connection, &path));
    }
    if call_name == "read"
        && let Some(range) = request.get("range")
    {
        let valid = range
            .get("offset")
            .and_then(Value::as_u64)
            .is_some_and(|value| value <= MAX_SAFE_INTEGER)
            && range
                .get("length")
                .and_then(Value::as_u64)
                .is_some_and(|value| value <= MAX_SAFE_INTEGER);
        if !valid {
            return Err(FileOpError::failed(&path, "Invalid read range", false));
        }
    }
    let estimate = driver_for(&connection.machine)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .next_req;
    let mut map = serde_json::Map::new();
    map.insert("type".to_string(), json!("fs"));
    map.insert("req".to_string(), json!(estimate));
    if let Some(object) = request.as_object() {
        for (key, value) in object {
            map.insert(key.clone(), value.clone());
        }
    }
    let mut message = Value::Object(map);
    let max = if connection.mux.is_some() {
        mux::MAX_CONTROL_MESSAGE
    } else {
        crate::machine_link::MAX_MESSAGE
    };
    let size = if call_name == "write" || call_name == "append" {
        let bytes_len = request
            .get("bytes")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        let mut envelope = message.clone();
        if let Some(object) = envelope.as_object_mut() {
            object.insert("bytes".to_string(), json!(""));
        }
        serde_json::to_string(&envelope)
            .map(|text| text.len())
            .unwrap_or(0)
            + bytes_len
    } else {
        serde_json::to_string(&message)
            .map(|text| text.len())
            .unwrap_or(0)
    };
    if size > max {
        return Err(FileOpError::failed(
            &path,
            format!("File {call_name} exceeds maximum message size ({max} bytes)"),
            false,
        ));
    }
    let req = {
        let driver = driver_for(&connection.machine);
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        let req = guard.next_req;
        guard.next_req += 1;
        req
    };
    message["req"] = json!(req);
    let (tx, rx) = tokio::sync::oneshot::channel();
    driver_for(&connection.machine)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pending
        .insert(
            req,
            PendingEntry {
                tx,
                conn_id: Some(connection.id),
            },
        );
    let mut pending = PendingRequestGuard {
        machine: connection.machine.clone(),
        req,
        armed: true,
    };
    if connection.outbox.send(message).is_err() {
        return Err(FileOpError::unknown(connection, &path));
    }
    match rx.await {
        Ok(reply) => {
            pending.armed = false;
            Ok(reply)
        }
        Err(_) => Err(FileOpError::unknown(connection, &path)),
    }
}

/// Maps an unsuccessful `fs` reply for `call` into an error (None
/// when the reply is `ok: true`).
pub fn reply_error(path: &str, call: &str, reply: &Value) -> Option<FileOpError> {
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    Some(file_op_error_from_reply(path, call, reply))
}

fn map_channel_write_error(path: &str, error: &mux::ChannelError) -> FileOpError {
    if let Some(fs_error) = &error.fs_error {
        let message = fs_error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(&error.message)
            .to_string();
        return FileOpError {
            kind: FileOpErrorKind::Failed { transient: false },
            path: path.to_string(),
            message,
        };
    }
    let transient = error.code == reset_code::SUPERSEDED || error.code == reset_code::CANCEL;
    FileOpError {
        kind: FileOpErrorKind::Failed { transient },
        path: path.to_string(),
        message: error.message.clone(),
    }
}

fn map_channel_read_error(path: &str, error: &mux::ChannelError) -> FileOpError {
    if let Some(fs_error) = &error.fs_error {
        let kind = fs_error
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        let message = fs_error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(&error.message)
            .to_string();
        return match kind {
            "not_found" => FileOpError {
                kind: FileOpErrorKind::NotFound,
                path: path.to_string(),
                message,
            },
            "wrong_kind" => FileOpError {
                kind: FileOpErrorKind::WrongKind {
                    actual: fs_error
                        .get("actual")
                        .and_then(Value::as_str)
                        .unwrap_or("other")
                        .to_string(),
                },
                path: path.to_string(),
                message,
            },
            _ => FileOpError {
                kind: FileOpErrorKind::Failed { transient: false },
                path: path.to_string(),
                message,
            },
        };
    }
    map_channel_write_error(path, error)
}

/// Opens a `bulk-read` channel on a mux-v1 link (upstream
/// `openBulkRead`): validates the range, requests the relayed or
/// direct per-channel credit, and requires the `FileInfo` on the ack.
pub async fn open_bulk_read(
    connection: &Arc<MachineConnection>,
    path: &str,
    range: Option<(u64, u64)>,
) -> Result<(Value, Arc<MuxChannel>), FileOpError> {
    if let Some((offset, length)) = range
        && (offset > MAX_SAFE_INTEGER || length > MAX_SAFE_INTEGER)
    {
        return Err(FileOpError::failed(path, "Invalid read range", false));
    }
    let Some(session) = connection.mux.as_ref() else {
        return Err(FileOpError::failed(
            path,
            "Link does not support mux bulk",
            false,
        ));
    };
    let credit = if session.is_relayed() {
        mux::RELAYED_PER_CHANNEL_BULK_CREDIT
    } else {
        mux::PER_CHANNEL_BULK_CREDIT
    };
    let channel = session
        .open(
            OpenPayload::BulkRead {
                path: path.to_string(),
                range,
                initial_credit: credit,
            },
            ChannelClass::Bulk,
        )
        .await
        .map_err(|error| map_channel_read_error(path, &error))?;
    let Some(info) = channel.ack.info.clone() else {
        channel.reset(
            reset_code::PROTOCOL_ERROR,
            Some("missing FileInfo on bulk-read ack"),
        );
        return Err(FileOpError::failed(
            path,
            "Worker omitted FileInfo on bulk-read",
            false,
        ));
    };
    Ok((info, channel))
}

struct ReadReleaseGuard {
    channel: Arc<MuxChannel>,
}

impl Drop for ReadReleaseGuard {
    fn drop(&mut self) {
        // No-op once the channel already closed cleanly on remote
        // FIN; covers errors and cancellation like upstream's
        // acquireUseRelease release finalizer.
        self.channel
            .reset(reset_code::CANCEL, Some("Read finished"));
    }
}

struct WriteAbortGuard {
    channel: Arc<MuxChannel>,
    armed: bool,
}

impl Drop for WriteAbortGuard {
    fn drop(&mut self) {
        if self.armed {
            self.channel
                .reset(reset_code::CANCEL, Some("Write aborted"));
        }
    }
}

/// Reads a whole file (or range) over `bulk-read` into memory
/// (upstream `bulkReadAll`), with the buffered-read cap selected by
/// the bulk budget and a cancel reset on early exit.
pub async fn bulk_read_all(
    connection: &Arc<MachineConnection>,
    path: &str,
    range: Option<(u64, u64)>,
) -> Result<FileReadResult, FileOpError> {
    let Some(session) = connection.mux.clone() else {
        return Err(FileOpError::failed(
            path,
            "Link does not support mux bulk",
            false,
        ));
    };
    let (info, channel) = open_bulk_read(connection, path, range).await?;
    let _release = ReadReleaseGuard {
        channel: channel.clone(),
    };
    let cap = if session.bulk_budget() <= mux::WORKERD_BUDGETS.bulk {
        MAX_WORKERD_BUFFERED_BULK_READ
    } else {
        MAX_BUFFERED_BULK_READ
    };
    let size = info.get("size").and_then(Value::as_u64).unwrap_or(0);
    let expected_size = match range {
        None => size,
        Some((offset, length)) => size.saturating_sub(offset).min(length),
    };
    if expected_size > cap {
        return Err(FileOpError::failed(
            path,
            format!("File read exceeds maximum buffered size ({cap} bytes); use stream"),
            false,
        ));
    }
    let mut out: Vec<u8> = Vec::new();
    out.reserve_exact(expected_size as usize);
    let mut offset: u64 = 0;
    while let Some(chunk) = channel.recv().await {
        let chunk = chunk.map_err(|error| map_channel_read_error(path, &error))?;
        let next = offset.saturating_add(chunk.len() as u64);
        if next > cap {
            return Err(FileOpError::failed(
                path,
                format!("File read exceeds maximum buffered size ({cap} bytes); use stream"),
                false,
            ));
        }
        if next > out.capacity() as u64 {
            let target = cap.min(next.max((out.capacity() as u64).saturating_mul(2)));
            out.reserve_exact(target.saturating_sub(out.len() as u64) as usize);
        }
        out.extend_from_slice(&chunk);
        offset = next;
    }
    Ok(FileReadResult { info, bytes: out })
}

/// Collects and decodes the worker's `bulk-write` outcome JSON
/// (upstream `readBulkWriteOutcome`).
pub async fn read_bulk_write_outcome(
    path: &str,
    channel: &Arc<MuxChannel>,
) -> Result<(), FileOpError> {
    let mut reply: Vec<u8> = Vec::new();
    while let Some(chunk) = channel.recv().await {
        match chunk {
            Ok(bytes) => reply.extend_from_slice(&bytes),
            Err(error) => return Err(map_channel_write_error(path, &error)),
        }
    }
    let text = String::from_utf8_lossy(&reply);
    match mux::decode_bulk_write_outcome(&text) {
        None => Err(FileOpError::failed(
            path,
            "Worker returned unreadable bulk-write outcome",
            false,
        )),
        Some(mux::BulkWriteOutcome::Ok) => Ok(()),
        Some(mux::BulkWriteOutcome::Err(error)) => Err(FileOpError::failed(
            path,
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("write failed"),
            false,
        )),
    }
}

async fn bulk_write_slices(
    connection: &Arc<MachineConnection>,
    path: &str,
    mode: &str,
    chunks: &[&[u8]],
) -> Result<(), FileOpError> {
    let Some(session) = connection.mux.as_ref() else {
        return Err(FileOpError::failed(
            path,
            "Link does not support mux bulk",
            false,
        ));
    };
    let channel = session
        .open(
            OpenPayload::BulkWrite {
                path: path.to_string(),
                mode: mode.to_string(),
                initial_credit: 4096,
            },
            ChannelClass::Bulk,
        )
        .await
        .map_err(|error| map_channel_write_error(path, &error))?;
    let mut guard = WriteAbortGuard {
        channel: channel.clone(),
        armed: true,
    };
    let send_channel = channel.clone();
    let send_path = path.to_string();
    let mut send_fut = std::pin::pin!(async move {
        for chunk in chunks {
            send_channel
                .send(chunk, false)
                .await
                .map_err(|error| map_channel_write_error(&send_path, &error))?;
        }
        send_channel
            .finish()
            .await
            .map_err(|error| map_channel_write_error(&send_path, &error))
    });
    let outcome_channel = channel.clone();
    let mut outcome_fut =
        std::pin::pin!(async move { read_bulk_write_outcome(path, &outcome_channel).await });
    let mut send_result: Option<Result<(), FileOpError>> = None;
    let mut outcome_result: Option<Result<(), FileOpError>> = None;
    loop {
        if send_result.is_some() && outcome_result.is_some() {
            break;
        }
        tokio::select! {
            result = &mut send_fut, if send_result.is_none() => {
                let failed = result.is_err();
                send_result = Some(result);
                if failed { break; }
            }
            result = &mut outcome_fut, if outcome_result.is_none() => {
                let failed = result.is_err();
                outcome_result = Some(result);
                if failed { break; }
            }
        }
    }
    let failure = send_result
        .and_then(Result::err)
        .or_else(|| outcome_result.and_then(Result::err));
    match failure {
        Some(error) => Err(error),
        None => {
            guard.armed = false;
            Ok(())
        }
    }
}

/// Streams chunks over a `bulk-write` channel and reads the outcome
/// concurrently (upstream `bulkWriteStream`). A failed transfer
/// resets the channel with `Cancel, "Write aborted"`.
pub async fn bulk_write_stream(
    connection: &Arc<MachineConnection>,
    path: &str,
    mode: &str,
    chunks: Vec<Vec<u8>>,
) -> Result<(), FileOpError> {
    let slices: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
    bulk_write_slices(connection, path, mode, &slices).await
}

/// Incremental `bulk-write` stream (upstream `muxWriteStream` /
/// `bulkWriteStream`): chunks are sent as they arrive while the worker's
/// outcome is read concurrently so a mid-write disk error interrupts a
/// blocked sender. Dropping an unfinished stream resets the channel with
/// `Cancel, "Write aborted"`.
pub struct FileWriteStream {
    channel: Arc<MuxChannel>,
    path: String,
    outcome: Option<tokio::task::JoinHandle<Result<(), FileOpError>>>,
    outcome_result: Option<Result<(), FileOpError>>,
    armed: bool,
}

fn outcome_join_result(
    joined: Result<Result<(), FileOpError>, tokio::task::JoinError>,
    path: &str,
) -> Result<(), FileOpError> {
    match joined {
        Ok(result) => result,
        Err(error) => Err(FileOpError::failed(
            path,
            format!("write outcome task failed: {error}"),
            false,
        )),
    }
}

enum WriteSelect {
    Outcome(Result<Result<(), FileOpError>, tokio::task::JoinError>),
    Send(Result<(), mux::ChannelError>),
    Finish(Result<(), mux::ChannelError>),
}

/// Opens a streaming `bulk-write` channel (`mode` is `"write"` or `"append"`).
pub async fn open_file_write_stream(
    connection: &Arc<MachineConnection>,
    path: &str,
    mode: &str,
) -> Result<FileWriteStream, FileOpError> {
    let Some(session) = connection.mux.as_ref() else {
        return Err(FileOpError::failed(
            path,
            "Link does not support mux bulk",
            false,
        ));
    };
    let channel = session
        .open(
            OpenPayload::BulkWrite {
                path: path.to_string(),
                mode: mode.to_string(),
                initial_credit: 4096,
            },
            ChannelClass::Bulk,
        )
        .await
        .map_err(|error| map_channel_write_error(path, &error))?;
    let outcome_channel = channel.clone();
    let outcome_path = path.to_string();
    let outcome =
        tokio::spawn(async move { read_bulk_write_outcome(&outcome_path, &outcome_channel).await });
    Ok(FileWriteStream {
        channel,
        path: path.to_string(),
        outcome: Some(outcome),
        outcome_result: None,
        armed: true,
    })
}

impl FileWriteStream {
    pub async fn send_chunk(&mut self, chunk: &[u8]) -> Result<(), FileOpError> {
        let path = self.path.clone();
        if let Some(Err(error)) = &self.outcome_result {
            return Err(error.clone());
        }
        let channel = self.channel.clone();
        let mut send = Box::pin(channel.send(chunk, false));
        if let Some(mut handle) = self.outcome.take() {
            let selected = tokio::select! {
                biased;
                outcome = &mut handle => WriteSelect::Outcome(outcome),
                result = &mut send => WriteSelect::Send(result),
            };
            match selected {
                WriteSelect::Outcome(outcome) => {
                    let result = outcome_join_result(outcome, &path);
                    self.outcome_result = Some(result.clone());
                    result?;
                    return send
                        .await
                        .map_err(|error| map_channel_write_error(&path, &error));
                }
                WriteSelect::Send(result) => {
                    self.outcome = Some(handle);
                    return result.map_err(|error| map_channel_write_error(&path, &error));
                }
                WriteSelect::Finish(_) => unreachable!(),
            }
        }
        send.await
            .map_err(|error| map_channel_write_error(&path, &error))
    }

    pub async fn finish(mut self) -> Result<(), FileOpError> {
        let path = self.path.clone();
        let mut finish = Box::pin(self.channel.finish());
        let mut outcome_handle = self.outcome.take();
        let mut stored_outcome: Option<Result<(), FileOpError>> = None;
        if let Some(handle) = outcome_handle.as_mut() {
            let selected = tokio::select! {
                biased;
                outcome = handle => WriteSelect::Outcome(outcome),
                result = &mut finish => WriteSelect::Finish(result),
            };
            match selected {
                WriteSelect::Outcome(outcome) => {
                    let result = outcome_join_result(outcome, &path);
                    outcome_handle = None;
                    stored_outcome = Some(result.clone());
                    result?;
                    finish
                        .await
                        .map_err(|error| map_channel_write_error(&path, &error))?;
                }
                WriteSelect::Finish(result) => {
                    let result = result.map_err(|error| map_channel_write_error(&path, &error));
                    if let Err(error) = result {
                        if let Some(handle) = outcome_handle.take() {
                            handle.abort();
                        }
                        return Err(error);
                    }
                }
                WriteSelect::Send(_) => unreachable!(),
            }
        } else {
            finish
                .await
                .map_err(|error| map_channel_write_error(&path, &error))?;
        }
        let outcome_result = match stored_outcome {
            Some(result) => result,
            None => match outcome_handle.take() {
                Some(handle) => outcome_join_result(handle.await, &path),
                None => self.outcome_result.take().unwrap_or(Ok(())),
            },
        };
        outcome_result?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for FileWriteStream {
    fn drop(&mut self) {
        if let Some(handle) = self.outcome.take() {
            handle.abort();
        }
        if self.armed {
            self.channel
                .reset(reset_code::CANCEL, Some("Write aborted"));
        }
    }
}

/// Reads a file through a machine connection (upstream driver
/// `files.read` override): files over `BULK_THRESHOLD` (and all
/// unbounded reads) use `bulk-read` when the link is mux-v1.
pub async fn read_file(
    connection: &Arc<MachineConnection>,
    path: &str,
    range: Option<(u64, u64)>,
) -> Result<FileReadResult, FileOpError> {
    let use_bulk = connection.mux.is_some()
        && match range {
            None => true,
            Some((_, length)) => length > BULK_THRESHOLD as u64,
        };
    if use_bulk {
        return bulk_read_all(connection, path, range).await;
    }
    let mut request = json!({"call": "read", "path": path});
    if let Some((offset, length)) = range {
        request["range"] = json!({"offset": offset, "length": length});
    }
    let reply = call_fs(connection, request).await?;
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(file_op_error_from_reply(path, "read", &reply));
    }
    let result = reply.get("result").cloned().unwrap_or(Value::Null);
    if !matches_reply("read", &result) {
        return Err(FileOpError::failed(
            path,
            "Worker answered read with an unexpected result",
            false,
        ));
    }
    let info = result.get("info").cloned().unwrap_or(Value::Null);
    let Some(bytes) = result
        .get("bytes")
        .and_then(Value::as_str)
        .and_then(b64_decode)
    else {
        return Err(FileOpError::failed(
            path,
            "Worker answered read with an unexpected result",
            false,
        ));
    };
    Ok(FileReadResult { info, bytes })
}

/// Writes or appends bytes through a machine connection (upstream
/// driver `files.write` / `files.append` overrides): payloads over
/// `BULK_THRESHOLD` use `bulk-write` when the link is mux-v1.
pub async fn write_file(
    connection: &Arc<MachineConnection>,
    path: &str,
    bytes: &[u8],
    append: bool,
) -> Result<(), FileOpError> {
    let call_name = if append { "append" } else { "write" };
    if connection.mux.is_some() && bytes.len() > BULK_THRESHOLD {
        return bulk_write_slices(connection, path, call_name, &[bytes]).await;
    }
    let request = json!({
        "call": call_name,
        "path": path,
        "bytes": b64_encode(bytes),
    });
    let reply = call_fs(connection, request).await?;
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        if !matches_reply(call_name, &result) {
            return Err(FileOpError::failed(
                path,
                format!("Worker answered {call_name} with an unexpected result"),
                false,
            ));
        }
        return Ok(());
    }
    Err(file_op_error_from_reply(path, call_name, &reply))
}

/// Native `stream` handle over `bulk-read` (upstream `muxStream`):
/// resets the channel with `Cancel, "Stream closed"` when dropped.
pub struct FileReadStream {
    channel: Arc<MuxChannel>,
    path: String,
}

impl FileReadStream {
    pub async fn next_chunk(&self) -> Option<Result<Vec<u8>, FileOpError>> {
        self.channel
            .recv()
            .await
            .map(|chunk| chunk.map_err(|error| map_channel_read_error(&self.path, &error)))
    }
}

impl Drop for FileReadStream {
    fn drop(&mut self) {
        self.channel
            .reset(reset_code::CANCEL, Some("Stream closed"));
    }
}

/// Opens a streaming read over `bulk-read` (upstream `muxStream`).
/// `None` `bytes_to_read` reads to the end of the file; zero reads
/// nothing.
pub async fn read_file_stream(
    connection: &Arc<MachineConnection>,
    path: &str,
    offset: Option<u64>,
    bytes_to_read: Option<u64>,
) -> Result<Option<FileReadStream>, FileOpError> {
    if bytes_to_read == Some(0) {
        return Ok(None);
    }
    let range = if offset.is_some() || bytes_to_read.is_some() {
        Some((
            offset.unwrap_or(0),
            bytes_to_read.unwrap_or(MAX_SAFE_INTEGER),
        ))
    } else {
        None
    };
    let (_, channel) = open_bulk_read(connection, path, range).await?;
    Ok(Some(FileReadStream {
        channel,
        path: path.to_string(),
    }))
}

/// Streaming write over `bulk-write` (upstream `muxWriteStream`).
pub async fn write_file_stream(
    connection: &Arc<MachineConnection>,
    path: &str,
    chunks: Vec<Vec<u8>>,
) -> Result<(), FileOpError> {
    if connection.mux.is_none() {
        return Err(FileOpError::failed(
            path,
            "Link does not support mux bulk",
            false,
        ));
    }
    bulk_write_stream(connection, path, "write", chunks).await
}

/// Reference worker-side `onOpen` handler for `bulk-read` and
/// `bulk-write` (upstream worker handler / test `makeBulkHandler`).
pub async fn serve_incoming_channel(hello: &Value, incoming: mux::IncomingChannel) {
    let open = incoming.open.clone();
    match &open {
        OpenPayload::BulkRead { path, range, .. } => {
            let mut call = json!({"type": "fs", "call": "read", "path": path});
            if let Some((offset, length)) = range {
                call["range"] = json!({"offset": offset, "length": length});
            }
            let reply = execute_fs_call(hello, &call).await;
            if reply.get("ok").and_then(Value::as_bool) != Some(true) {
                let error = reply
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!({"kind": "failed", "message": "read failed"}));
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("read failed")
                    .to_string();
                incoming.reject(reset_code::IO_ERROR, &message, Some(error));
                return;
            }
            let result = reply.get("result").cloned().unwrap_or(Value::Null);
            let info = result.get("info").cloned();
            let bytes = result
                .get("bytes")
                .and_then(Value::as_str)
                .and_then(b64_decode)
                .unwrap_or_default();
            let Some(channel) = incoming.accept(0, info).await else {
                return;
            };
            if channel.send(&bytes, false).await.is_ok() {
                let _ = channel.finish().await;
            }
        }
        OpenPayload::BulkWrite { path, mode, .. } => {
            let Some(channel) = incoming.accept(256 * 1024, None).await else {
                return;
            };
            let mut body = Vec::new();
            loop {
                match channel.recv().await {
                    Some(Ok(chunk)) => body.extend_from_slice(&chunk),
                    Some(Err(_)) => return,
                    None => break,
                }
            }
            let call = json!({
                "type": "fs",
                "call": if mode == "append" { "append" } else { "write" },
                "path": path,
                "bytes": b64_encode(&body),
            });
            let reply = execute_fs_call(hello, &call).await;
            let outcome = if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                mux::BulkWriteOutcome::Ok
            } else {
                let error = reply
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!({"kind": "failed", "message": "write failed"}));
                mux::BulkWriteOutcome::Err(error)
            };
            let text = mux::encode_bulk_write_outcome(&outcome).unwrap_or_else(|_| {
                "{\"ok\":false,\"error\":{\"kind\":\"failed\",\"message\":\"write failed\"}}"
                    .to_string()
            });
            let _ = channel.send(text.as_bytes(), true).await;
            let _ = channel.finish().await;
        }
    }
}

/// Routes one inbound worker message into driver state. Returns true
/// when handled (fs/stdin/peer replies, process lifecycle). Malformed
/// process messages are ignored like upstream's `processes.get`
/// miss; JSON validity is the link layer's job upstream.
pub fn handle_worker_message(machine: &str, message: &Value) {
    handle_worker_message_on(machine, message, None);
}

/// `handle_worker_message` for a message that arrived on a specific
/// connection (upstream `receive(current, …)`): pending-type
/// replies (`fs`/`stdin`/`peer`) settle waiters on current and
/// draining links alike, but lifecycle messages from a draining
/// link are dropped — only the active link drives process state.
pub fn handle_worker_message_on(machine: &str, message: &Value, connection_id: Option<u64>) {
    let active = match connection_id {
        None => true,
        Some(id) => crate::machine_link::live_connection(machine)
            .is_some_and(|connection| connection.id == id),
    };
    let driver = driver_for(machine);
    let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "fs" | "stdin" | "peer" => {
            let req = message.get("req").and_then(Value::as_i64).unwrap_or(0);
            let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = guard.pending.remove(&req) {
                let _ = entry.tx.send(message.clone());
            }
            if kind == "stdin"
                && let Some(id) = message.get("id").and_then(Value::as_str)
                && let Some(process) = guard.processes.get_mut(id)
            {
                process.stdin_pending_req = None;
            }
        }
        _ if !active => {
            // Draining link: only pending replies above are
            // delivered; lifecycle traffic is for the active link.
        }
        "peer-closed" => {
            let Some(link) = message.get("link").and_then(Value::as_str) else {
                return;
            };
            if let Some(connection) = crate::machine_link::live_connection(machine) {
                connection.remove_link(link);
            }
            crate::machine_peer::forget_ended_link(machine, link);
        }
        "started" => {
            let Some(id) = message.get("id").and_then(Value::as_str) else {
                return;
            };
            let pid = message.get("pid").and_then(Value::as_i64).unwrap_or(0);
            let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(process) = guard.processes.get_mut(id) {
                settle_started(process, Ok(pid));
            }
        }
        "failed" => {
            let Some(id) = message
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return;
            };
            let request = message
                .get("request")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let detail = message
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            match request.as_str() {
                "start" => {
                    let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
                    fail_process_locked(
                        &mut guard,
                        &id,
                        MachineProcessError {
                            message: detail,
                            lost: None,
                        },
                    );
                }
                "kill" => {
                    let delivered = {
                        let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
                        guard
                            .processes
                            .get(&id)
                            .map(|process| process.delivered)
                            .unwrap_or(0)
                    };
                    let _ = send_to_worker(
                        machine,
                        json!({"type": "attach", "id": id, "from": delivered}),
                    );
                }
                "attach" => {
                    let _ = send_to_worker(
                        machine,
                        json!({"type": "kill", "id": id, "signal": "SIGKILL"}),
                    );
                    let _ = send_to_worker(machine, json!({"type": "release", "id": id}));
                    let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
                    fail_process_locked(
                        &mut guard,
                        &id,
                        MachineProcessError {
                            message: format!("{machine} lost the process"),
                            lost: Some(ProcessLostReason::Refused { detail }),
                        },
                    );
                }
                _ => {}
            }
        }
        "output" => {
            let Some(id) = message.get("id").and_then(Value::as_str) else {
                return;
            };
            let offset = message.get("offset").and_then(Value::as_i64).unwrap_or(0) as usize;
            let stream = message
                .get("stream")
                .and_then(Value::as_str)
                .unwrap_or("stdout")
                .to_string();
            let Some(data) = message
                .get("data")
                .and_then(Value::as_str)
                .and_then(b64_decode)
            else {
                return;
            };
            let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            let Some(process) = guard.processes.get_mut(id) else {
                return;
            };
            // A chunk past delivered follows a lost one: drop it; the
            // exit's byte count re-attaches from the gap.
            if offset > process.delivered {
                return;
            }
            let fresh = &data[(process.delivered - offset).min(data.len())..];
            process.delivered += fresh.len();
            if !fresh.is_empty() {
                process.push_output(&stream, fresh);
            }
        }
        "exit" => {
            let Some(id) = message
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return;
            };
            let total = message.get("bytes").and_then(Value::as_i64).unwrap_or(0) as usize;
            let delivered = {
                let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
                guard
                    .processes
                    .get(&id)
                    .map(|process| process.delivered)
                    .unwrap_or(0)
            };
            if total > delivered {
                let _ = send_to_worker(
                    machine,
                    json!({"type": "attach", "id": id, "from": delivered}),
                );
                return;
            }
            let _ = send_to_worker(machine, json!({"type": "release", "id": id}));
            let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(process) = guard.processes.get_mut(&id) {
                // Retained until `release_process`: consumers poll
                // exit + output after this point.
                process.exited = Some(message.clone());
            }
        }
        _ => {}
    }
}

/// Waits until the process exits (upstream `Deferred.await(exited)`).
pub async fn wait_exit(machine: &str, process_id: &str) {
    loop {
        {
            let driver = driver_for(machine);
            let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            let done = guard
                .processes
                .get(process_id)
                .is_none_or(|process| process.exited.is_some());
            if done {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Snapshot of retained output for one process/stream.
pub fn process_output(machine: &str, process_id: &str, stream: &str) -> Vec<u8> {
    let driver = driver_for(machine);
    let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
    let Some(process) = guard.processes.get(process_id) else {
        return Vec::new();
    };
    let Some(output) = &process.output else {
        return Vec::new();
    };
    match stream {
        "stderr" => output.stderr.clone(),
        "all" => output.all.clone(),
        _ => output.stdout.clone(),
    }
}

/// Terminal exit record for a finished process (kept after removal
/// via the exited snapshot taken at exit time by `poll_exit`).
pub fn process_state(machine: &str, process_id: &str) -> Option<Value> {
    let driver = driver_for(machine);
    let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
    guard
        .processes
        .get(process_id)
        .and_then(|process| process.exited.clone())
}

/// Starts a process on a machine (upstream `startProcess` core):
/// registers, sends `start`, waits for `started` (link loss races a
/// 15s grace, then `Unknown`).
pub async fn start_process(
    machine: &str,
    argv: Vec<String>,
    cwd: &str,
    env: &BTreeMap<String, String>,
    stdin: bool,
    output_file: Option<&str>,
) -> Result<StartedProcess, MachineProcessError> {
    let connection =
        crate::machine_link::live_connection(machine).ok_or_else(|| MachineProcessError {
            // Upstream NotSent text (driver.ts `notSent`).
            message: format!("{machine} is offline, command not sent"),
            lost: Some(ProcessLostReason::Disconnected),
        })?;
    if let Some(_file) = output_file
        && !connection
            .hello
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|caps| caps.iter().any(|cap| cap.as_str() == Some("output-file")))
    {
        return Err(MachineProcessError {
            message: format!(
                "{machine}'s worker does not support output-file; update opencode-worker on that machine"
            ),
            lost: None,
        });
    }
    let process_id = format!("proc_{}", uuid::Uuid::new_v4().simple());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    {
        let driver = driver_for(machine);
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        guard.processes.insert(
            process_id.clone(),
            ProcessState {
                started: None,
                started_waiters: vec![started_tx],
                exited: None,
                delivered: 0,
                output: Some(OutputQueues::default()),
                stdin_pending_req: None,
            },
        );
    }
    let mut start = json!({
        "type": "start",
        "id": process_id,
        "argv": argv,
        "cwd": cwd,
        "env": env,
        "stdin": stdin,
    });
    if let Some(file) = output_file {
        start["outputFile"] = json!(file);
    }
    if let Err(error) = send_to_worker(machine, start) {
        let driver = driver_for(machine);
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        guard.processes.remove(&process_id);
        return Err(error);
    }
    // Upstream: race `started` against (link lost + START_GRACE).
    let driver = driver_for(machine);
    let loss_wait = {
        let driver = driver.clone();
        let machine = machine.to_string();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let lost_at = {
                    let guard = driver.lock().unwrap_or_else(|p| p.into_inner());
                    guard.link_lost_at
                };
                if let Some(lost_at) = lost_at {
                    let remaining = START_GRACE.saturating_sub(lost_at.elapsed());
                    tokio::time::sleep(remaining).await;
                    let _ = &machine;
                    return;
                }
                if crate::machine_link::live_connection(&machine).is_none() {
                    // Link dropped without on_disconnect bookkeeping
                    // (superseded): treat as lost now.
                    let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
                    guard
                        .link_lost_at
                        .get_or_insert_with(std::time::Instant::now);
                }
            }
        }
    };
    match tokio::select! {
        result = started_rx => Some(result),
        _ = loss_wait => None,
    } {
        Some(Ok(Ok(pid))) => Ok(StartedProcess {
            id: process_id.clone(),
            pid,
        }),
        Some(Ok(Err(error))) => Err(error),
        _ => {
            let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            guard.processes.remove(&process_id);
            Err(MachineProcessError {
                message: format!(
                    "Lost connection to {machine}. The command may or may not have started."
                ),
                lost: Some(ProcessLostReason::Disconnected),
            })
        }
    }
}

/// Writes one stdin chunk (upstream `write`, ≤64KiB chunks enforced
/// by the caller splitting). `None` closes stdin and is acked like
/// any write, never replayed. The pending req is registered on the
/// process so a second concurrent write refuses (upstream guard).
pub async fn write_stdin(
    machine: &str,
    process_id: &str,
    data: Option<&[u8]>,
) -> Result<(), MachineProcessError> {
    let driver = driver_for(machine);
    let req = {
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .processes
            .get(process_id)
            .is_some_and(|process| process.stdin_pending_req.is_some())
        {
            return Err(MachineProcessError {
                message: "stdin write already pending".to_string(),
                lost: None,
            });
        }
        let req = guard.next_req;
        guard.next_req += 1;
        if let Some(process) = guard.processes.get_mut(process_id) {
            process.stdin_pending_req = Some(req);
        }
        req
    };
    let clear_pending = |driver: &Arc<Mutex<MachineDriver>>, process_id: &str| {
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(process) = guard.processes.get_mut(process_id) {
            process.stdin_pending_req = None;
        }
    };
    let payload = data.map(|bytes| json!(b64_encode(bytes)));
    let mut message = json!({
        "type": "stdin",
        "id": process_id,
        "data": payload.unwrap_or(Value::Null),
    });
    message["req"] = json!(req);
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
        guard.pending.insert(
            req,
            PendingEntry {
                tx,
                conn_id: current_conn_id(machine),
            },
        );
    }
    if let Err(error) = send_to_worker(machine, message) {
        driver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .remove(&req);
        clear_pending(&driver, process_id);
        return Err(error);
    }
    let result = match tokio::time::timeout(Duration::from_secs(30), rx).await {
        Ok(Ok(reply)) => Ok(reply),
        _ => {
            driver
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pending
                .remove(&req);
            Err(MachineProcessError {
                message: format!(
                    "Lost connection to {machine}. The stdin operation's outcome is unknown."
                ),
                lost: Some(ProcessLostReason::Disconnected),
            })
        }
    };
    clear_pending(&driver, process_id);
    let reply = result?;
    match reply.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        _ => Err(MachineProcessError {
            message: reply
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("stdin write refused")
                .to_string(),
            lost: None,
        }),
    }
}

/// Splits input into ≤64KiB writes (upstream stdin sink chunking).
pub async fn write_stdin_chunked(
    machine: &str,
    process_id: &str,
    data: &[u8],
) -> Result<(), MachineProcessError> {
    for chunk in data.chunks(MAX_STDIN_CHUNK) {
        write_stdin(machine, process_id, Some(chunk)).await?;
    }
    Ok(())
}

/// Kill with optional force escalation (upstream `stop`): sends the
/// signal on the current connection repeatedly until exit or grace.
pub async fn kill_process(
    machine: &str,
    process_id: &str,
    signal: &str,
    force_kill_after: Option<Duration>,
) -> Result<(), MachineProcessError> {
    if !matches!(signal, "SIGTERM" | "SIGKILL" | "SIGINT") {
        return Err(MachineProcessError {
            message: format!("{signal} is not supported on {machine}"),
            lost: None,
        });
    }
    // Upstream `stop`: with no forceKillAfter it never escalates;
    // the 3s RELEASE_FORCE_KILL_AFTER applies on the release path
    // (callers pass it explicitly), not as a default here.
    let deadline = force_kill_after.unwrap_or(Duration::MAX);
    let started = tokio::time::Instant::now();
    loop {
        if process_state(machine, process_id).is_some()
            || !driver_for(machine)
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .processes
                .contains_key(process_id)
        {
            return Ok(());
        }
        send_to_worker(
            machine,
            json!({"type": "kill", "id": process_id, "signal": signal}),
        )?;
        if started.elapsed() >= deadline && signal != "SIGKILL" {
            return Box::pin(kill_process(machine, process_id, "SIGKILL", None)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Upstream `Machine.Version` pattern: major.minor.patch, ASCII
/// digits, no leading zeros.
pub fn valid_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
                && part.parse::<u64>().is_ok_and(|n| n <= i64::MAX as u64)
        })
}

fn parse_version(version: &str) -> Option<(i64, i64, i64)> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

/// Upstream `atLeast` (driver.ts).
pub fn version_at_least(version: &str, minimum: &str) -> bool {
    let (Some(left), Some(right)) = (parse_version(version), parse_version(minimum)) else {
        return false;
    };
    left.0 != right.0 && left.0 > right.0
        || left.0 == right.0 && left.1 != right.1 && left.1 > right.1
        || left.0 == right.0 && left.1 == right.1 && left.2 >= right.2
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateError {
    /// Invalid version string → 400 invalid_version.
    InvalidVersion { version: String },
    /// Worker refused → 409 Conflict.
    Failed {
        reason: String,
        detail: Option<String>,
    },
    /// No answer within 30s → 503.
    Timeout,
    /// Offline → 503 with upstream wording.
    Offline { refused: Option<Value> },
    /// Connection lost mid-update → 503.
    Unknown,
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::InvalidVersion { version } => {
                write!(f, "Invalid worker version: {version}")
            }
            UpdateError::Failed { reason, detail } => match detail {
                Some(detail) => write!(f, "worker update refused ({reason}): {detail}"),
                None => write!(f, "worker update refused ({reason})"),
            },
            UpdateError::Timeout => {
                write!(f, "the worker did not answer the update within 30 seconds")
            }
            UpdateError::Offline { refused } => match refused {
                Some(reason) => write!(f, "offline refusal: {reason}"),
                None => write!(f, "offline"),
            },
            UpdateError::Unknown => write!(f, "update outcome unknown"),
        }
    }
}

/// Asks a machine's worker to update (upstream driver `update`):
/// validates the version, short-circuits when already at/above the
/// recommended version, sends `update` and returns the first answer.
pub async fn update_machine(
    machine: &str,
    version: Option<&str>,
    mode: Option<&str>,
) -> Result<Value, UpdateError> {
    let target = version.unwrap_or(crate::machine_link::WORKER_VERSION);
    if !valid_version(target) {
        return Err(UpdateError::InvalidVersion {
            version: target.to_string(),
        });
    }
    let Some(connection) = crate::machine_link::live_connection(machine) else {
        return Err(UpdateError::Offline { refused: None });
    };
    let Some(hello_version) = connection
        .hello
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Err(UpdateError::Failed {
            reason: "unsupported".to_string(),
            detail: Some(
                "worker predates remote updates; update opencode-worker on that machine manually once"
                    .to_string(),
            ),
        });
    };
    if version.is_none() && version_at_least(&hello_version, crate::machine_link::WORKER_VERSION) {
        return Ok(json!({
            "machine": machine,
            "version": hello_version,
            "state": "up-to-date",
        }));
    }
    let mode = mode.unwrap_or("drain");
    let message = json!({
        "type": "update",
        "version": target,
        "mode": mode,
    });
    let answer = match call_worker(machine, message, Duration::from_secs(30)).await {
        Ok(answer) => answer,
        Err(error) => {
            return Err(if error.lost.is_some() {
                UpdateError::Unknown
            } else {
                UpdateError::Timeout
            });
        }
    };
    if answer.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(UpdateError::Failed {
            reason: answer
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("refused")
                .to_string(),
            detail: answer
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    let mut result = json!({
        "machine": machine,
        "version": target,
        "state": answer.get("state").and_then(Value::as_str).unwrap_or("downloading"),
    });
    if let Some(value) = answer.get("runningProcesses") {
        result["runningProcesses"] = value.clone();
    }
    if let Some(value) = answer.get("activeForwards") {
        result["activeForwards"] = value.clone();
    }
    Ok(result)
}

/// Releases a finished process (upstream sends `release` on exit;
/// safe to repeat). A still-running process is killed first with
/// the release force-kill window (upstream scope-close stop):
/// SIGTERM, escalating to SIGKILL after RELEASE_FORCE_KILL_AFTER.
pub async fn release_process_force(machine: &str, process_id: &str) {
    let running = driver_for(machine)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .processes
        .get(process_id)
        .is_some_and(|process| process.exited.is_none());
    if running {
        let _ = kill_process(
            machine,
            process_id,
            "SIGTERM",
            Some(RELEASE_FORCE_KILL_AFTER),
        )
        .await;
    }
    release_process(machine, process_id);
}

/// Releases a finished process (upstream sends `release` on exit;
/// safe to repeat).
pub fn release_process(machine: &str, process_id: &str) {
    let _ = send_to_worker(machine, json!({"type": "release", "id": process_id}));
    driver_for(machine)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .processes
        .remove(process_id);
}

/// Link end: pending RPCs fail immediately with `Unknown`
/// (upstream `lose` fails pending; started processes are NOT
/// settled — upstream keeps them for reattach; unstarted starts
/// fail once the link has been lost for START_GRACE via
/// `start_process`'s race).
pub fn on_disconnect(machine: &str) {
    let driver = driver_for(machine);
    let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
    guard.link_lost_at = Some(std::time::Instant::now());
    let pending: Vec<_> = guard.pending.drain().collect();
    drop(pending);
    // Started (pid-known) processes keep their state for a reconnect
    // reattach (on_hello); nothing else is failed here.
    guard.pending.clear();
}

/// Executes one `fs` call against a filesystem root — used by tests
/// for the worker-side semantics (upstream worker executes FileCall
/// in `machine/driver.ts` terms): stat/list/read/write/append/
/// remove/mkdir/move. The home never runs these for a worker; the
/// worker answers home-initiated calls with its own executor.
#[allow(dead_code)]
pub async fn execute_fs_call(hello: &Value, call: &Value) -> Value {
    let req = call.get("req").and_then(Value::as_i64).unwrap_or(0);
    let kind = call.get("call").and_then(Value::as_str).unwrap_or("");
    let path_text = call.get("path").and_then(Value::as_str).unwrap_or("");
    let is_windows = hello.get("os").and_then(Value::as_str) == Some("win32");
    let home = hello.get("home").and_then(Value::as_str).unwrap_or("");
    let resolve = |raw: &str| -> PathBuf { resolve_worker_path(raw, home, is_windows) };
    let ok = |result: Value| json!({"type": "fs", "req": req, "ok": true, "result": result});
    let fail = |error: Value| json!({"type": "fs", "req": req, "ok": false, "error": error});
    let not_found =
        || fail(json!({"kind": "not_found", "message": format!("not found: {path_text}")}));
    let failed = |message: String| fail(json!({"kind": "failed", "message": message}));
    let target = resolve(path_text);
    match kind {
        "stat" => match tokio::fs::symlink_metadata(&target).await {
            Ok(metadata) => ok(file_info_json(&metadata, is_windows)),
            Err(error) if is_not_found(&error) => not_found(),
            Err(error) => failed(error.to_string()),
        },
        "list" => {
            match tokio::fs::symlink_metadata(&target).await {
                Ok(metadata) if !metadata.is_dir() => {
                    return fail(json!({
                        "kind": "wrong_kind",
                        "message": format!("not a directory: {path_text}"),
                        "actual": file_type_of(&metadata),
                    }));
                }
                Ok(_) => {}
                Err(error) if is_not_found(&error) => return not_found(),
                Err(error) => return failed(error.to_string()),
            }
            let mut dir = match tokio::fs::read_dir(&target).await {
                Ok(dir) => dir,
                Err(error) if is_not_found(&error) => return not_found(),
                Err(error) => return failed(error.to_string()),
            };
            let mut entries = Vec::new();
            while let Ok(Some(entry)) = dir.next_entry().await {
                let kind = match entry.metadata().await {
                    Ok(metadata) => file_type_of(&metadata),
                    Err(_) => "other",
                };
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "type": kind,
                }));
            }
            ok(Value::Array(entries))
        }
        "read" => {
            let range_pair = match call.get("range") {
                None => None,
                Some(range) => {
                    let offset = range.get("offset").and_then(Value::as_u64);
                    let length = range.get("length").and_then(Value::as_u64);
                    match (offset, length) {
                        (Some(offset), Some(length))
                            if offset <= MAX_SAFE_INTEGER && length <= MAX_SAFE_INTEGER =>
                        {
                            Some((offset, length))
                        }
                        _ => return failed("Invalid read range".to_string()),
                    }
                }
            };
            let metadata = match tokio::fs::metadata(&target).await {
                Ok(metadata) => metadata,
                Err(error) if is_not_found(&error) => return not_found(),
                Err(error) => return failed(error.to_string()),
            };
            if !metadata.is_file() {
                return fail(json!({
                    "kind": "wrong_kind",
                    "message": format!("not a file: {path_text}"),
                    "actual": file_type_of(&metadata),
                }));
            }
            let info = file_info_json(&metadata, is_windows);
            let slice = match range_pair {
                None => match tokio::fs::read(&target).await {
                    Ok(bytes) => bytes,
                    Err(error) => return failed(error.to_string()),
                },
                Some((offset, length)) => {
                    let size = metadata.len();
                    let limit = if size > 0 {
                        length.min(size.saturating_sub(offset))
                    } else {
                        length.min(MAX_SAFE_INTEGER.saturating_sub(offset))
                    };
                    if limit == 0 {
                        Vec::new()
                    } else {
                        use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
                        let mut file = match tokio::fs::File::open(&target).await {
                            Ok(file) => file,
                            Err(error) if is_not_found(&error) => return not_found(),
                            Err(error) => return failed(error.to_string()),
                        };
                        if let Err(error) = file.seek(std::io::SeekFrom::Start(offset)).await {
                            return failed(error.to_string());
                        }
                        let mut out = Vec::new();
                        if let Err(error) = (&mut file).take(limit).read_to_end(&mut out).await {
                            return failed(error.to_string());
                        }
                        out
                    }
                }
            };
            ok(json!({
                "info": info,
                "bytes": b64_encode(&slice),
            }))
        }
        "write" | "append" => {
            let Some(bytes) = call.get("bytes").and_then(Value::as_str).and_then(|text| {
                use base64::Engine as _;
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(text)
                    .ok()
                    .or_else(|| base64::engine::general_purpose::STANDARD.decode(text).ok())
            }) else {
                return failed("invalid bytes".to_string());
            };
            let result = if kind == "write" {
                if let Some(parent) = target.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                tokio::fs::write(&target, &bytes).await
            } else if let Some(parent) = target.parent()
                && !parent.exists()
            {
                return failed(format!("parent directory does not exist: {path_text}"));
            } else {
                use tokio::io::AsyncWriteExt as _;
                async {
                    let mut file = tokio::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&target)
                        .await?;
                    file.write_all(&bytes).await
                }
                .await
            };
            match result {
                Ok(()) => ok(Value::Null),
                Err(error) => failed(error.to_string()),
            }
        }
        // Upstream `remove` is recursive+force: missing is success.
        "remove" => {
            let result = async {
                let metadata = tokio::fs::symlink_metadata(&target).await;
                match metadata {
                    Err(error) if is_not_found(&error) => Ok(()),
                    Err(error) => Err(error),
                    Ok(metadata) if metadata.is_dir() => tokio::fs::remove_dir_all(&target).await,
                    Ok(_) => tokio::fs::remove_file(&target).await,
                }
            }
            .await;
            match result {
                Ok(()) => ok(Value::Null),
                Err(error) if is_not_found(&error) => ok(Value::Null),
                Err(error) => failed(error.to_string()),
            }
        }
        "mkdir" => match tokio::fs::create_dir_all(&target).await {
            Ok(()) => ok(Value::Null),
            Err(error) => failed(error.to_string()),
        },
        "move" => {
            // Wire shape is {from, to} (wire.ts FileCall move).
            let from_raw = call
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or(path_text);
            let source = resolve(from_raw);
            let to_raw = call.get("to").and_then(Value::as_str).unwrap_or("");
            let mut dest = resolve(to_raw);
            // Upstream: a directory destination keeps the basename.
            if tokio::fs::metadata(&dest)
                .await
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false)
                && let Some(base) = source.file_name()
            {
                dest = dest.join(base);
            }
            if let Some(parent) = dest.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match tokio::fs::rename(&source, &dest).await {
                Ok(()) => ok(Value::Null),
                Err(error) if is_not_found(&error) => not_found(),
                Err(error) => failed(error.to_string()),
            }
        }
        other => failed(format!("unknown fs call: {other}")),
    }
}

/// Upstream `FileType` from metadata (lstat semantics; symlinks are
/// their own kind, everything else non-file/dir is `other`).
fn file_type_of(metadata: &std::fs::Metadata) -> &'static str {
    let ft = metadata.file_type();
    if ft.is_symlink() {
        "symlink"
    } else if ft.is_dir() {
        "directory"
    } else if ft.is_file() {
        "file"
    } else {
        "other"
    }
}

fn is_not_found(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

fn file_info_json(metadata: &std::fs::Metadata, _windows: bool) -> Value {
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    json!({
        "type": file_type_of(metadata),
        "size": metadata.len(),
        "mtimeMs": mtime_ms,
    })
}

/// Worker path resolution (upstream driver `resolve`): `~` expands to
/// the hello home; Windows drive/UNC paths pass through; relative
/// paths join the home.
fn resolve_worker_path(raw: &str, home: &str, is_windows: bool) -> PathBuf {
    let text = raw.replace('\\', "/");
    if let Some(rest) = text.strip_prefix("~/") {
        let joined = format!("{}/{}", home.trim_end_matches('/'), rest);
        return PathBuf::from(joined.replace('/', std::path::MAIN_SEPARATOR_STR));
    }
    if text.starts_with('/')
        || (text.len() >= 3
            && text.as_bytes()[1] == b':'
            && text.as_bytes()[0].is_ascii_alphabetic())
        || text.starts_with("//")
    {
        let _ = is_windows;
        return PathBuf::from(text.replace('/', std::path::MAIN_SEPARATOR_STR));
    }
    let joined = format!("{}/{text}", home.trim_end_matches('/'));
    PathBuf::from(joined.replace('/', std::path::MAIN_SEPARATOR_STR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_link::MachineConnection;

    fn fake_connection(
        machine: &str,
        hello: Value,
    ) -> (
        Arc<MachineConnection>,
        tokio::sync::mpsc::UnboundedReceiver<Value>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let abort = tokio::spawn(async {}).abort_handle();
        let connection = Arc::new(MachineConnection {
            id: crate::machine_link::next_connection_id(),
            machine: machine.to_string(),
            hello,
            key_b64: "dGVzdA".to_string(),
            outbox: tx,
            abort,
            mux: None,
            links: Default::default(),
            describe: None,
        });
        (connection, rx)
    }

    #[tokio::test]
    async fn hello_disposition_drains_previous_with_pending() {
        let machine = "gpu-drain";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": "/home/test", "instance": "inst-1", "processes": [],
        });
        let (connection, _rx) = fake_connection(machine, hello.clone());
        crate::machine_link::register_connection(connection.clone());
        let (_messages, disposition) = on_hello(machine, &hello, None);
        assert_eq!(disposition, HelloPreviousDisposition::NoPrevious);
        // A pending RPC sent on the first link.
        let (tx, rx) = tokio::sync::oneshot::channel();
        driver_for(machine).lock().unwrap().pending.insert(
            7,
            PendingEntry {
                tx,
                conn_id: Some(connection.id),
            },
        );
        // Same-instance reconnect: the old link drains, pending survives.
        let (_messages, disposition) = on_hello(machine, &hello, Some(&connection));
        assert_eq!(disposition, HelloPreviousDisposition::Draining);
        // Its reply landing on the draining link settles the waiter.
        handle_worker_message_on(
            machine,
            &json!({"type": "fs", "req": 7, "ok": true}),
            Some(connection.id),
        );
        assert!(rx.await.is_ok());
        assert!(link_drained(machine, connection.id, 0));
        // Nothing left in flight: the next replacement loses it at once.
        let (_messages, disposition) = on_hello(machine, &hello, Some(&connection));
        assert_eq!(disposition, HelloPreviousDisposition::Lost);
    }

    #[tokio::test]
    async fn hello_restarted_loses_previous_and_pending() {
        let machine = "gpu-restart";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": "/home/test", "instance": "inst-1", "processes": [],
        });
        let (connection, _rx) = fake_connection(machine, hello.clone());
        crate::machine_link::register_connection(connection.clone());
        let _ = on_hello(machine, &hello, None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        driver_for(machine).lock().unwrap().pending.insert(
            9,
            PendingEntry {
                tx,
                conn_id: Some(connection.id),
            },
        );
        let restarted = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": "/home/test", "instance": "inst-2", "processes": [],
        });
        let (_messages, disposition) = on_hello(machine, &restarted, Some(&connection));
        assert_eq!(disposition, HelloPreviousDisposition::Restarted);
        // Pending on the lost link fails (sender dropped).
        assert!(rx.await.is_err());
    }

    #[tokio::test]
    async fn draining_link_end_fails_only_its_pending() {
        let machine = "gpu-drain-end";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": "/home/test", "instance": "inst-1", "processes": [],
        });
        let (connection, _rx) = fake_connection(machine, hello.clone());
        crate::machine_link::register_connection(connection.clone());
        let _ = on_hello(machine, &hello, None);
        let (tx_old, rx_old) = tokio::sync::oneshot::channel();
        let (tx_new, rx_new) = tokio::sync::oneshot::channel();
        {
            let driver = driver_for(machine);
            let mut guard = driver.lock().unwrap();
            guard.pending.insert(
                11,
                PendingEntry {
                    tx: tx_old,
                    conn_id: Some(connection.id),
                },
            );
            guard.pending.insert(
                12,
                PendingEntry {
                    tx: tx_new,
                    conn_id: Some(connection.id + 1_000_000),
                },
            );
        }
        on_draining_link_ended(machine, connection.id);
        assert!(rx_old.await.is_err());
        // The other link's pending is untouched and still settles.
        handle_worker_message(machine, &json!({"type": "fs", "req": 12, "ok": true}));
        assert!(rx_new.await.is_ok());
    }

    #[tokio::test]
    async fn draining_link_lifecycle_messages_are_ignored() {
        let machine = "gpu-gate";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": "/home/test", "instance": "inst-1", "processes": [],
        });
        let (connection, _rx) = fake_connection(machine, hello.clone());
        connection.add_link("L1");
        crate::machine_link::register_connection(connection.clone());
        let _ = on_hello(machine, &hello, None);
        // peer-closed from a non-current (draining) link is dropped.
        handle_worker_message_on(
            machine,
            &json!({"type": "peer-closed", "link": "L1"}),
            Some(connection.id + 1_000_000),
        );
        assert!(connection.has_link("L1"));
        // From the active link it applies.
        handle_worker_message_on(
            machine,
            &json!({"type": "peer-closed", "link": "L1"}),
            Some(connection.id),
        );
        assert!(!connection.has_link("L1"));
    }

    #[tokio::test]
    async fn start_output_stdin_exit_lifecycle() {
        let machine = "gpu-lifecycle";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": "/home/test", "instance": "inst-1", "processes": [],
        });
        let (connection, mut worker_rx) = fake_connection(machine, hello.clone());
        crate::machine_link::register_connection(connection);
        let _ = on_hello(machine, &hello, None);

        let start_task = tokio::spawn(async move {
            start_process(
                machine,
                vec!["echo".to_string(), "hi".to_string()],
                "/home/test",
                &BTreeMap::new(),
                true,
                None,
            )
            .await
        });
        // Worker sees `start`.
        let start_msg = tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(start_msg["type"], "start");
        assert_eq!(start_msg["argv"], json!(["echo", "hi"]));
        let process_id = start_msg["id"].as_str().unwrap().to_string();

        handle_worker_message(
            machine,
            &json!({"type": "started", "id": process_id, "pid": 4242}),
        );
        let started = start_task.await.unwrap().unwrap();
        assert_eq!(started.pid, 4242);
        assert_eq!(started.id, process_id);

        // Output chunk, then a gap chunk (dropped), then stdin write.
        handle_worker_message(
            machine,
            &json!({"type": "output", "id": process_id, "offset": 0, "stream": "stdout", "data": b64_encode(b"hello\n")}),
        );
        handle_worker_message(
            machine,
            &json!({"type": "output", "id": process_id, "offset": 100, "stream": "stdout", "data": b64_encode(b"gap")}),
        );
        assert_eq!(process_output(machine, &process_id, "stdout"), b"hello\n");

        let pid_for_write = process_id.clone();
        let write_task =
            tokio::spawn(async move { write_stdin(machine, &pid_for_write, Some(b"input")).await });
        let stdin_msg = tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stdin_msg["type"], "stdin");
        let req = stdin_msg["req"].as_i64().unwrap();
        handle_worker_message(
            machine,
            &json!({"type": "stdin", "id": process_id, "req": req, "ok": true}),
        );
        write_task.await.unwrap().unwrap();

        // Exit within delivered bytes: release sent, state recorded then removed.
        handle_worker_message(
            machine,
            &json!({"type": "exit", "id": process_id, "bytes": 6, "code": 0}),
        );
        let release = tokio::time::timeout(Duration::from_secs(5), worker_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(release["type"], "release");

        crate::machine_link::unregister_connection(machine, "dGVzdA");
    }

    #[test]
    fn version_at_least_matches_upstream() {
        assert!(version_at_least("0.2.0", "0.2.0"));
        assert!(version_at_least("1.0.0", "0.9.9"));
        assert!(!version_at_least("0.1.9", "0.2.0"));
        assert!(!version_at_least("bogus", "0.2.0"));
        assert!(valid_version("10.20.30"));
        assert!(!valid_version("01.2.3"));
        assert!(!valid_version("1.2"));
        assert!(!valid_version("1.2.x"));
    }

    #[test]
    fn output_trim_and_delivered_gap() {
        let mut process = ProcessState {
            started: Some(Ok(1)),
            started_waiters: Vec::new(),
            exited: None,
            delivered: 0,
            output: Some(OutputQueues::default()),
            stdin_pending_req: None,
        };
        process.push_output("stdout", b"hello");
        assert_eq!(process.output.as_ref().unwrap().stdout, b"hello");
        assert_eq!(process.output.as_ref().unwrap().all, b"hello");
    }

    fn mux_cipher_pair() -> (crate::machine_link::Rekeying, crate::machine_link::Rekeying) {
        use crate::machine_link::REKEY_INTERVAL;
        use crate::machine_noise::{Handshake, key_pair};
        let mut initiator = Handshake::new(
            true,
            b"opencode-link-v1",
            key_pair(&[7u8; 32]).unwrap(),
            Some(key_pair(&[11u8; 32]).unwrap()),
        )
        .unwrap();
        let mut responder = Handshake::new(
            false,
            b"opencode-link-v1",
            key_pair(&[9u8; 32]).unwrap(),
            Some(key_pair(&[13u8; 32]).unwrap()),
        )
        .unwrap();
        let m1 = initiator.write(&[]).unwrap();
        responder.read(&m1).unwrap();
        let m2 = responder.write(&[]).unwrap();
        initiator.read(&m2).unwrap();
        let m3 = initiator.write(&[]).unwrap();
        responder.read(&m3).unwrap();
        (
            crate::machine_link::Rekeying::new(initiator.split().unwrap(), REKEY_INTERVAL),
            crate::machine_link::Rekeying::new(responder.split().unwrap(), REKEY_INTERVAL),
        )
    }

    struct MuxTestLink {
        connection: Arc<MachineConnection>,
        home: Arc<mux::MuxSession>,
        worker: Arc<mux::MuxSession>,
        dir: tempfile::TempDir,
        tasks: Vec<tokio::task::AbortHandle>,
        control_calls: Arc<Mutex<Vec<String>>>,
    }

    impl MuxTestLink {
        fn file(&self, name: &str) -> String {
            format!(
                "{}/{}",
                self.dir.path().to_string_lossy().replace('\\', "/"),
                name
            )
        }

        async fn wait_closed(&self) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while self.home.open_channels() != 0 || self.worker.open_channels() != 0 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "channels never closed: home={} worker={}",
                    self.home.open_channels(),
                    self.worker.open_channels()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    impl Drop for MuxTestLink {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
            crate::machine_link::unregister_connection(
                &self.connection.machine,
                &self.connection.key_b64,
            );
        }
    }

    async fn mux_test_link(
        machine: &str,
        home_budgets: mux::Budgets,
        custom_on_open: Option<mux::OnOpenFn>,
    ) -> MuxTestLink {
        let dir = tempfile::tempdir().unwrap();
        let home_dir = dir.path().to_string_lossy().replace('\\', "/");
        let hello = json!({
            "type": "hello", "protocol": 4, "os": "linux", "arch": "x64",
            "home": home_dir, "instance": "inst-mux-driver", "processes": [],
        });
        let (home_ciphers, worker_ciphers) = mux_cipher_pair();
        let (home_tx, worker_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4096);
        let (worker_tx, home_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4096);
        let hello_for_worker = hello.clone();
        let on_open: mux::OnOpenFn = custom_on_open.unwrap_or_else(|| {
            Arc::new(move |incoming: mux::IncomingChannel| {
                let hello = hello_for_worker.clone();
                Box::pin(async move {
                    crate::machine_driver::serve_incoming_channel(&hello, incoming).await;
                })
            })
        });
        let worker = mux::MuxSession::open_session(
            worker_tx,
            Arc::new(tokio::sync::Mutex::new(worker_rx)),
            Arc::new(tokio::sync::Mutex::new(worker_ciphers)),
            mux::MuxOptions {
                on_open: Some(on_open),
                ..mux::MuxOptions::new(mux::Role::Worker)
            },
        )
        .await;
        let home = mux::MuxSession::open_session(
            home_tx,
            Arc::new(tokio::sync::Mutex::new(home_rx)),
            Arc::new(tokio::sync::Mutex::new(home_ciphers)),
            mux::MuxOptions {
                budgets: home_budgets,
                ..mux::MuxOptions::new(mux::Role::Home)
            },
        )
        .await;
        let (outbox_tx, mut outbox_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let abort = tokio::spawn(async {}).abort_handle();
        let connection = Arc::new(MachineConnection {
            id: crate::machine_link::next_connection_id(),
            machine: machine.to_string(),
            hello: hello.clone(),
            key_b64: "bXV4".to_string(),
            outbox: outbox_tx,
            abort,
            mux: Some(home.clone()),
            links: Default::default(),
            describe: None,
        });
        crate::machine_link::register_connection(connection.clone());
        let control_calls = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        let outbox_home = home.clone();
        tasks.push(
            tokio::spawn(async move {
                while let Some(message) = outbox_rx.recv().await {
                    outbox_home.send(message);
                }
            })
            .abort_handle(),
        );
        let home_pump = home.clone();
        let machine_name = machine.to_string();
        tasks.push(
            tokio::spawn(async move {
                while let Some(message) = home_pump.next_message().await {
                    handle_worker_message(&machine_name, &message);
                }
            })
            .abort_handle(),
        );
        let worker_pump = worker.clone();
        let hello_for_pump = hello.clone();
        let calls = control_calls.clone();
        tasks.push(
            tokio::spawn(async move {
                while let Some(message) = worker_pump.next_message().await {
                    if message.get("type").and_then(Value::as_str) == Some("fs")
                        && message.get("call").is_some()
                    {
                        let call = message
                            .get("call")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        calls.lock().unwrap().push(call);
                        let reply = execute_fs_call(&hello_for_pump, &message).await;
                        worker_pump.send(reply);
                    }
                }
            })
            .abort_handle(),
        );
        MuxTestLink {
            connection,
            home,
            worker,
            dir,
            tasks,
            control_calls,
        }
    }

    fn sample_bytes(len: usize, seed: u32) -> Vec<u8> {
        (0..len as u32)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(seed)) & 0xff) as u8)
            .collect()
    }

    #[tokio::test]
    async fn mux_bulk_read_write_and_control_fallback() {
        let link = mux_test_link("mux-bulk-a", mux::Budgets::default(), None).await;
        let payload = sample_bytes(300_000, 7);
        let source = link.file("source.bin");
        tokio::fs::write(&source, &payload).await.unwrap();

        // Full read uses bulk-read on mux (no control fs read).
        link.control_calls.lock().unwrap().clear();
        let result = read_file(&link.connection, &source, None).await.unwrap();
        assert_eq!(result.bytes, payload);
        assert_eq!(result.info["size"], 300_000);
        assert!(
            !link
                .control_calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "read"),
            "full read must use bulk-read"
        );
        link.wait_closed().await;

        // Ranged read over threshold uses bulk-read too.
        let ranged = read_file(&link.connection, &source, Some((1000, 200_000)))
            .await
            .unwrap();
        assert_eq!(ranged.bytes, payload[1000..201_000]);
        link.wait_closed().await;

        // Small ranged read rides the control channel.
        link.control_calls.lock().unwrap().clear();
        let small = read_file(&link.connection, &source, Some((10, 100)))
            .await
            .unwrap();
        assert_eq!(small.bytes, payload[10..110]);
        assert!(
            link.control_calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "read")
        );

        // Missing file -> NotFound via OpenAck fsError.
        let missing = link.file("missing.bin");
        match read_file(&link.connection, &missing, None).await {
            Err(error) => assert_eq!(error.kind, FileOpErrorKind::NotFound),
            other => panic!("expected NotFound, got {other:?}"),
        }
        link.wait_closed().await;

        // Directory -> WrongKind via OpenAck fsError.
        let dir_path = link.dir.path().to_string_lossy().replace('\\', "/");
        match read_file(&link.connection, &dir_path, None).await {
            Err(error) => assert_eq!(
                error.kind,
                FileOpErrorKind::WrongKind {
                    actual: "directory".to_string()
                }
            ),
            other => panic!("expected WrongKind, got {other:?}"),
        }
        link.wait_closed().await;

        // Invalid (unsafe) range is rejected before opening a channel.
        let home_calls = link.control_calls.lock().unwrap().len();
        match read_file(&link.connection, &source, Some((0, MAX_SAFE_INTEGER + 1))).await {
            Err(error) => assert_eq!(error.message, "Invalid read range"),
            other => panic!("expected Invalid read range, got {other:?}"),
        }
        assert_eq!(link.control_calls.lock().unwrap().len(), home_calls);
        assert_eq!(link.home.open_channels(), 0);

        // Large write over bulk-write.
        let written = link.file("written.bin");
        let body = sample_bytes(200_000, 3);
        write_file(&link.connection, &written, &body, false)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&written).await.unwrap(), body);
        link.wait_closed().await;

        // Large append over bulk-write append mode.
        let tail = vec![0xabu8; 100_000];
        write_file(&link.connection, &written, &tail, true)
            .await
            .unwrap();
        let mut expected = body.clone();
        expected.extend_from_slice(&tail);
        assert_eq!(tokio::fs::read(&written).await.unwrap(), expected);
        link.wait_closed().await;

        // Small write rides the control channel.
        link.control_calls.lock().unwrap().clear();
        let small_path = link.file("small.txt");
        write_file(&link.connection, &small_path, b"small write", false)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&small_path).await.unwrap(), b"small write");
        assert!(
            link.control_calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "write")
        );

        // Bulk write outcome failure (missing parent on append).
        let bad = link.file("no-such-dir/child.txt");
        match write_file(&link.connection, &bad, &body, true).await {
            Err(error) => {
                assert!(
                    matches!(error.kind, FileOpErrorKind::Failed { transient: false }),
                    "{error:?}"
                );
                assert!(
                    error.message.contains("parent directory does not exist"),
                    "{}",
                    error.message
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        link.wait_closed().await;

        // Streaming read honours offset/bytesToRead.
        {
            let stream = read_file_stream(&link.connection, &source, Some(10), Some(5000))
                .await
                .unwrap()
                .expect("stream");
            let mut got = Vec::new();
            while let Some(chunk) = stream.next_chunk().await {
                got.extend_from_slice(&chunk.unwrap());
            }
            assert_eq!(got, payload[10..5010]);
        }
        link.wait_closed().await;
        assert!(
            read_file_stream(&link.connection, &source, None, Some(0))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(link.home.open_channels(), 0);

        // Dropping a stream early resets the channel.
        {
            let stream = read_file_stream(&link.connection, &source, None, None)
                .await
                .unwrap()
                .expect("stream");
            let first = stream.next_chunk().await.unwrap().unwrap();
            assert!(!first.is_empty());
        }
        link.wait_closed().await;
    }

    #[tokio::test]
    async fn mux_bulk_read_flow_control_with_small_budget() {
        let budgets = mux::Budgets {
            bulk: 64 * 1024,
            ..mux::Budgets::default()
        };
        let link = mux_test_link("mux-bulk-flow", budgets, None).await;
        let payload = sample_bytes(300_000, 11);
        let source = link.file("flow.bin");
        tokio::fs::write(&source, &payload).await.unwrap();
        let result = read_file(&link.connection, &source, None).await.unwrap();
        assert_eq!(result.bytes, payload);
        link.wait_closed().await;
        // Snapshot is eligible once the transfer and control exchange settle.
        let mut snapshot = None;
        for _ in 0..50 {
            if let Some(state) = link.home.snapshot() {
                snapshot = Some(state);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let snapshot = snapshot.expect("quiescent home snapshot");
        assert_eq!(snapshot.next_channel_id, 5);
    }

    #[tokio::test]
    async fn mux_bulk_read_cap_and_missing_info() {
        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let _ = incoming
                    .accept(
                        0,
                        Some(json!({
                            "type": "file",
                            "size": MAX_BUFFERED_BULK_READ + 1,
                            "mtimeMs": 0,
                        })),
                    )
                    .await;
            })
        });
        let link = mux_test_link("mux-bulk-cap", mux::Budgets::default(), Some(on_open)).await;
        match bulk_read_all(&link.connection, "/big.bin", None).await {
            Err(error) => assert!(
                error.message.contains(&format!(
                    "File read exceeds maximum buffered size ({MAX_BUFFERED_BULK_READ} bytes); use stream"
                )),
                "{}",
                error.message
            ),
            other => panic!("expected cap failure, got {other:?}"),
        }
        link.wait_closed().await;
        drop(link);

        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let _ = incoming.accept(0, None).await;
            })
        });
        let link = mux_test_link("mux-bulk-noinfo", mux::Budgets::default(), Some(on_open)).await;
        match open_bulk_read(&link.connection, "/x.bin", None).await {
            Err(error) => assert_eq!(error.message, "Worker omitted FileInfo on bulk-read"),
            Ok(_) => panic!("expected missing FileInfo failure, got Ok"),
        }
        link.wait_closed().await;
    }

    #[tokio::test]
    async fn mux_bulk_write_aborts_on_worker_error_mid_stream() {
        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let Some(channel) = incoming.accept(64 * 1024, None).await else {
                    return;
                };
                let outcome = mux::encode_bulk_write_outcome(&mux::BulkWriteOutcome::Err(
                    json!({"kind": "failed", "message": "no space left on device"}),
                ))
                .unwrap();
                let _ = channel.send(outcome.as_bytes(), true).await;
                let _ = channel.finish().await;
            })
        });
        let link = mux_test_link("mux-bulk-abort", mux::Budgets::default(), Some(on_open)).await;
        let huge = vec![0x55u8; 2 * 1024 * 1024];
        let target = link.file("full.bin");
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            write_file(&link.connection, &target, &huge, false),
        )
        .await
        .expect("bulk write aborts promptly");
        match result {
            Err(error) => assert!(
                error.message.contains("no space left on device"),
                "{}",
                error.message
            ),
            other => panic!("expected worker error, got {other:?}"),
        }
        link.wait_closed().await;
    }

    #[test]
    fn fs_error_reply_mapping_matches_upstream_refusals() {
        // read/list allow not_found and wrong_kind; write does not.
        let not_found = json!({"ok": false, "error": {"kind": "not_found", "message": "gone"}});
        assert!(matches!(
            file_op_error_from_reply("/a", "read", &not_found).kind,
            FileOpErrorKind::NotFound
        ));
        assert!(matches!(
            file_op_error_from_reply("/a", "write", &not_found).kind,
            FileOpErrorKind::Failed { .. }
        ));
        let wrong = json!({"ok": false, "error": {"kind": "wrong_kind", "message": "dir", "actual": "directory"}});
        assert_eq!(
            file_op_error_from_reply("/a", "read", &wrong).kind,
            FileOpErrorKind::WrongKind {
                actual: "directory".to_string()
            }
        );
        assert!(matches!(
            file_op_error_from_reply("/a", "write", &wrong).kind,
            FileOpErrorKind::Failed { .. }
        ));
        assert!(matches_reply(
            "read",
            &json!({"info": {"type": "file", "size": 1, "mtimeMs": 0}, "bytes": ""})
        ));
        assert!(!matches_reply(
            "read",
            &json!({"info": {"type": "file", "size": -1, "mtimeMs": 0}, "bytes": ""})
        ));
        assert!(!matches_reply("write", &json!({"ok": true})));
        assert!(matches_reply("write", &Value::Null));
    }

    #[tokio::test]
    async fn mux_bulk_write_success_over_credit_window() {
        let link = mux_test_link("mux-bulk-write-ok", mux::Budgets::default(), None).await;
        let payload = sample_bytes(600_000, 5);
        let target = link.file("written.bin");
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            write_file(&link.connection, &target, &payload, false),
        )
        .await
        .expect("large write completes without credit deadlock");
        result.expect("write outcome ok");
        assert_eq!(tokio::fs::read(&target).await.unwrap(), payload);
        link.wait_closed().await;
        let mut snapshot = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while snapshot.is_none() {
            snapshot = link.home.snapshot();
            if let Some(state) = snapshot {
                assert_eq!(state.next_channel_id, 5);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "home never quiescent after bulk write"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn bulk_read_cancel_releases_channel_and_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_open = calls.clone();
        let on_open: mux::OnOpenFn = Arc::new(move |incoming: mux::IncomingChannel| {
            let index = calls_for_open.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if index == 0 {
                    let Some(_channel) = incoming
                        .accept(0, Some(json!({"type": "file", "size": 100, "mtimeMs": 0})))
                        .await
                    else {
                        return;
                    };
                    std::future::pending::<()>().await;
                } else if let Some(channel) = incoming
                    .accept(0, Some(json!({"type": "file", "size": 0, "mtimeMs": 0})))
                    .await
                {
                    let _ = channel.finish().await;
                }
            })
        });
        let budgets = mux::Budgets {
            bulk: 64 * 1024,
            ..mux::Budgets::default()
        };
        let link = mux_test_link("mux-bulk-cancel-read", budgets, Some(on_open)).await;
        let task = {
            let connection = link.connection.clone();
            tokio::spawn(async move { bulk_read_all(&connection, "/hang.bin", None).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while link.home.open_channels() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "channel never opened"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.abort();
        let _ = task.await;
        assert_eq!(
            link.home.open_channels(),
            0,
            "cancellation resets the open channel"
        );
        link.wait_closed().await;
        // The first read reserved the whole 64 KiB bulk budget; the
        // second read blocks forever if cancellation leaked it.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            bulk_read_all(&link.connection, "/ok.bin", None),
        )
        .await
        .expect("second read does not deadlock on leaked budget")
        .expect("second read succeeds");
        assert!(result.bytes.is_empty());
        link.wait_closed().await;
    }

    #[tokio::test]
    async fn bulk_write_cancel_resets_channel() {
        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let Some(_channel) = incoming.accept(64 * 1024, None).await else {
                    return;
                };
                std::future::pending::<()>().await;
            })
        });
        let link = mux_test_link(
            "mux-bulk-cancel-write",
            mux::Budgets::default(),
            Some(on_open),
        )
        .await;
        let target = link.file("partial.bin");
        let payload = vec![7u8; 400_000];
        let task = {
            let connection = link.connection.clone();
            tokio::spawn(async move { write_file(&connection, &target, &payload, false).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while link.home.open_channels() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "write channel never opened"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.abort();
        let _ = task.await;
        assert_eq!(link.home.open_channels(), 0);
        link.wait_closed().await;
    }

    #[tokio::test]
    async fn bulk_read_workerd_cap_selection() {
        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let _ = incoming
                    .accept(
                        0,
                        Some(json!({
                            "type": "file",
                            "size": MAX_WORKERD_BUFFERED_BULK_READ + 1,
                            "mtimeMs": 0,
                        })),
                    )
                    .await;
            })
        });
        let link = mux_test_link("mux-bulk-workerd-cap", mux::WORKERD_BUDGETS, Some(on_open)).await;
        match bulk_read_all(&link.connection, "/big.bin", None).await {
            Err(error) => assert!(
                error.message.contains(&format!(
                    "File read exceeds maximum buffered size ({MAX_WORKERD_BUFFERED_BULK_READ} bytes); use stream"
                )),
                "{}",
                error.message
            ),
            Ok(_) => panic!("expected workerd cap failure"),
        }
        link.wait_closed().await;
    }

    #[tokio::test]
    async fn bulk_write_outcome_chunks_and_unreadable() {
        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let Some(channel) = incoming.accept(64 * 1024, None).await else {
                    return;
                };
                while let Some(chunk) = channel.recv().await {
                    if chunk.is_err() {
                        return;
                    }
                }
                let _ = channel.send(br#"{"ok":"#, false).await;
                let _ = channel.send(br#"true}"#, true).await;
                let _ = channel.finish().await;
            })
        });
        let link =
            mux_test_link("mux-bulk-outcome-a", mux::Budgets::default(), Some(on_open)).await;
        let payload = vec![3u8; 100_000];
        let target = link.file("a.bin");
        tokio::time::timeout(
            Duration::from_secs(5),
            write_file(&link.connection, &target, &payload, false),
        )
        .await
        .expect("write completes")
        .expect("split outcome ok");
        link.wait_closed().await;
        drop(link);

        let on_open: mux::OnOpenFn = Arc::new(|incoming: mux::IncomingChannel| {
            Box::pin(async move {
                let Some(channel) = incoming.accept(64 * 1024, None).await else {
                    return;
                };
                let _ = channel.send(b"not-json", true).await;
                let _ = channel.finish().await;
            })
        });
        let link =
            mux_test_link("mux-bulk-outcome-b", mux::Budgets::default(), Some(on_open)).await;
        let payload = vec![4u8; 100_000];
        let target = link.file("b.bin");
        match write_file(&link.connection, &target, &payload, false).await {
            Err(error) => assert_eq!(
                error.message,
                "Worker returned unreadable bulk-write outcome"
            ),
            Ok(()) => panic!("expected unreadable outcome failure"),
        }
        link.wait_closed().await;
    }

    #[tokio::test]
    async fn control_path_malformed_replies_and_offline_order() {
        let dir = tempfile::tempdir().unwrap();
        let machine = "ctrl-bad-replies";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": dir.path().to_string_lossy().replace('\\', "/"),
            "instance": "i", "processes": [],
        });
        let (connection, mut outbox_rx) = fake_connection(machine, hello);
        crate::machine_link::register_connection(connection.clone());
        let worker = tokio::spawn(async move {
            while let Some(message) = outbox_rx.recv().await {
                let req = message.get("req").cloned().unwrap_or(Value::Null);
                let reply = json!({
                    "type": "fs", "req": req, "ok": true,
                    "result": {
                        "info": {"type": "file", "size": 1, "mtimeMs": 0},
                        "bytes": "!!!not-base64",
                    },
                });
                handle_worker_message(machine, &reply);
            }
        });
        match read_file(&connection, "/a", Some((0, 1))).await {
            Err(error) => assert_eq!(
                error.message,
                "Worker answered read with an unexpected result"
            ),
            Ok(_) => panic!("expected invalid base64 rejection"),
        }
        crate::machine_link::unregister_connection(machine, "dGVzdA");
        worker.abort();
        // Offline is checked before range validation.
        match read_file(&connection, "/a", Some((0, 1))).await {
            Err(error) => {
                assert!(matches!(
                    error.kind,
                    FileOpErrorKind::Failed { transient: true }
                ));
                assert_eq!(
                    error.message,
                    format!("{machine} is offline, command not sent")
                );
            }
            Ok(_) => panic!("expected offline failure"),
        }
        match read_file(&connection, "/a", Some((0, MAX_SAFE_INTEGER + 1))).await {
            Err(error) => assert!(error.message.contains("is offline")),
            Ok(_) => panic!("expected offline failure before range validation"),
        }

        // wrong_kind without a valid actual maps to Failed.
        let dir2 = tempfile::tempdir().unwrap();
        let machine2 = "ctrl-wrong-kind";
        let hello2 = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": dir2.path().to_string_lossy().replace('\\', "/"),
            "instance": "i", "processes": [],
        });
        let (connection2, mut outbox_rx2) = fake_connection(machine2, hello2);
        crate::machine_link::register_connection(connection2.clone());
        let worker2 = tokio::spawn(async move {
            while let Some(message) = outbox_rx2.recv().await {
                let req = message.get("req").cloned().unwrap_or(Value::Null);
                let reply = json!({
                    "type": "fs", "req": req, "ok": false,
                    "error": {"kind": "wrong_kind", "message": "bad kind"},
                });
                handle_worker_message(machine2, &reply);
            }
        });
        match read_file(&connection2, "/a", Some((0, 1))).await {
            Err(error) => {
                assert!(matches!(
                    error.kind,
                    FileOpErrorKind::Failed { transient: false }
                ));
                assert_eq!(error.message, "bad kind");
            }
            Ok(_) => panic!("expected invalid wrong_kind failure"),
        }
        crate::machine_link::unregister_connection(machine2, "dGVzdA");
        worker2.abort();
    }

    #[tokio::test]
    async fn call_fs_cancellation_clears_pending_entry() {
        let dir = tempfile::tempdir().unwrap();
        let machine = "ctrl-cancel-pending";
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": dir.path().to_string_lossy().replace('\\', "/"),
            "instance": "i", "processes": [],
        });
        let (connection, mut outbox_rx) = fake_connection(machine, hello);
        crate::machine_link::register_connection(connection.clone());
        let task = {
            let connection = connection.clone();
            tokio::spawn(async move {
                call_fs(&connection, json!({"call": "stat", "path": "/x"})).await
            })
        };
        let message = tokio::time::timeout(Duration::from_secs(5), outbox_rx.recv())
            .await
            .expect("request sent")
            .expect("request present");
        assert_eq!(message["call"], "stat");
        task.abort();
        let _ = task.await;
        assert!(
            driver_for(machine).lock().unwrap().pending.is_empty(),
            "cancelled fs call clears pending entry"
        );
        crate::machine_link::unregister_connection(machine, "dGVzdA");
    }

    #[tokio::test]
    async fn execute_fs_call_read_validates_ranges_and_zero_length() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.bin");
        std::fs::write(&file, b"0123456789").unwrap();
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
            "home": dir.path().to_string_lossy().replace('\\', "/"),
            "instance": "i", "processes": [],
        });
        let path = file.to_string_lossy().replace('\\', "/");
        let invalid = execute_fs_call(
            &hello,
            &json!({
                "type": "fs", "call": "read", "path": path,
                "range": {"offset": 0, "length": MAX_SAFE_INTEGER + 1},
            }),
        )
        .await;
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["error"]["message"], "Invalid read range");
        let zero = execute_fs_call(
            &hello,
            &json!({
                "type": "fs", "call": "read", "path": path,
                "range": {"offset": 2, "length": 0},
            }),
        )
        .await;
        assert_eq!(zero["ok"], true);
        assert_eq!(zero["result"]["bytes"], "");
        let ranged = execute_fs_call(
            &hello,
            &json!({
                "type": "fs", "call": "read", "path": path,
                "range": {"offset": 5, "length": 100},
            }),
        )
        .await;
        assert_eq!(ranged["ok"], true);
        let decoded = b64_decode(ranged["result"]["bytes"].as_str().unwrap()).unwrap();
        assert_eq!(decoded, b"56789");
    }
}
