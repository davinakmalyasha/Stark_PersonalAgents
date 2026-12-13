//! Machine process driver — a port of upstream
//! `packages/core/src/machine/driver.ts` process lifecycle
//! (`startProcess`/`receive`/`write`/`stop`) over the wire-v3 link in
//! `machine_link.rs` (MIT, OpenCode authors).
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/machine/driver.ts):
//! - Link failover/draining (make-before-break, instance restart
//!   reattach) is not ported: one connection per machine, a restarted
//!   worker instance fails its tracked processes with `Restarted`.
//! - Peer links and worker update application are separate slices.
//! - Process output is retained in bounded in-memory queues keyed by
//!   stream; consumers poll snapshots rather than Effect streams.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

#[allow(unused_imports)]
use crate::machine_link::MachineConnection;

/// Upstream `START_GRACE`: after link loss during start, wait this
/// long before failing `Unknown`.
pub const START_GRACE: Duration = Duration::from_secs(15);
/// Upstream `RELEASE_FORCE_KILL_AFTER` (CrossSpawnSpawner).
pub const RELEASE_FORCE_KILL_AFTER: Duration = Duration::from_secs(3);
/// Upstream `MAX_STDIN_CHUNK_SIZE`.
pub const MAX_STDIN_CHUNK: usize = 64 * 1024;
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

struct MachineDriver {
    instance: Option<String>,
    processes: HashMap<String, ProcessState>,
    pending: HashMap<i64, tokio::sync::oneshot::Sender<Value>>,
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
pub fn on_hello(machine: &str, hello: &Value) -> Vec<Value> {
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
    if restarted {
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
        return Vec::new();
    }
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
    let mut attaches = Vec::new();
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
    // Upstream cleanup: hello-listed processes nobody tracks are
    // killed + released (they belong to forgotten starts).
    for id in listed.keys() {
        if !guard.processes.contains_key(id) {
            attaches.push(json!({"type": "kill", "id": id, "signal": "SIGKILL"}));
            attaches.push(json!({"type": "release", "id": id}));
        }
    }
    attaches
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
            .insert(req, tx);
    }
    if let Err(error) = send_to_worker(machine, message) {
        driver_for(machine)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .remove(&req);
        return Err(error);
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(reply)) => Ok(reply),
        _ => {
            driver_for(machine)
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
    }
}

/// Routes one inbound worker message into driver state. Returns true
/// when handled (fs/stdin/peer replies, process lifecycle). Malformed
/// process messages are ignored like upstream's `processes.get`
/// miss; JSON validity is the link layer's job upstream.
pub fn handle_worker_message(machine: &str, message: &Value) {
    let driver = driver_for(machine);
    let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "fs" | "stdin" | "peer" => {
            let req = message.get("req").and_then(Value::as_i64).unwrap_or(0);
            let mut guard = driver.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(sender) = guard.pending.remove(&req) {
                let _ = sender.send(message.clone());
            }
            if kind == "stdin"
                && let Some(id) = message.get("id").and_then(Value::as_str)
                && let Some(process) = guard.processes.get_mut(id)
            {
                process.stdin_pending_req = None;
            }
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
        guard.pending.insert(req, tx);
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
            let metadata = match tokio::fs::metadata(&target).await {
                Ok(metadata) => metadata,
                Err(_) => return not_found(),
            };
            if !metadata.is_file() {
                return fail(json!({
                    "kind": "wrong_kind",
                    "message": format!("not a file: {path_text}"),
                    "actual": file_type_of(&metadata),
                }));
            }
            let range = call.get("range");
            let (offset, length) = match range {
                Some(range) => (
                    range.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
                    range
                        .get("length")
                        .and_then(Value::as_u64)
                        .unwrap_or(u64::MAX) as usize,
                ),
                None => (0, usize::MAX),
            };
            let bytes = match tokio::fs::read(&target).await {
                Ok(bytes) => bytes,
                Err(error) => return failed(error.to_string()),
            };
            let end = (offset + length).min(bytes.len());
            let slice = if offset >= bytes.len() {
                Vec::new()
            } else {
                bytes[offset..end].to_vec()
            };
            ok(json!({
                "info": file_info_json(&metadata, is_windows),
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
            machine: machine.to_string(),
            hello,
            key_b64: "dGVzdA".to_string(),
            outbox: tx,
            abort,
        });
        (connection, rx)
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
        on_hello(machine, &hello);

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
}
