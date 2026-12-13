//! Detached persistent-PTY daemon (`stark-server pty-daemon`), protocol v9.
//!
//! A Rust port of upstream `packages/process-daemon` trimmed to Stark's
//! stack: tokio named pipes on Windows (`\\.\pipe\stark-pty-<instance>`),
//! tokio Unix sockets on Unix (short hashed path under a private
//! `/tmp/stark-pty-<uid>` directory), 4-byte big-endian length-prefixed JSON
//! frames (8 MiB max) plus tagged binary output frames
//! (`0x00` + start u64BE + end u64BE + payload), and a
//! `<runtime-dir>/<name>/service.json` registration
//! `{instance_id, pid, protocol: 9, socket, token, features}` guarded by an
//! exclusive `service.lock` file lock. Wire types, framing, and error
//!strings live in `stark_tools::persistent_pty`, which this daemon speaks
//! exactly.
//!
//! Implemented ops: `ping`, `own`, `prepare_handoff`, `create_pty`,
//! `create_pipe`, `list`, `get`, `wait`, `signal`, `set_metadata`, `write`,
//! `resize`, `control`, `input`, `snapshot`, `read_rows`, `rename`,
//! `replay`, `subscribe`, `terminate`, `shutdown` — including the upstream
//! distinction between one-shot connections, the long-lived owner
//! connection (prepare_handoff / shutdown only, ticket fencing, 5 s
//! acquire deadline, 120 s handoff expiry), held `wait` connections, and
//! streaming `subscribe` connections with replay-then-live events.
//!
//! DIVERGES FROM vendor/opencode (packages/process-daemon/src/protocol.rs
//! + packages/core/src/persistent-pty):
//! - No libghostty: there is no VT parser. `snapshot` text and `read_rows`
//!   lines are rendered by a small plain-text renderer over the retained
//!   raw output (ANSI stripped, CR/LF/cursor-motion approximated), cursor
//!   positions are rough estimates from that render, and
//!   `checkpoint_base64` is Stark's own JSON term-state
//!   `{v, cols, rows, cursor_x, cursor_y, text, output_head, output_tail}` —
//!   **not** a ghostty VT checkpoint. Resize broadcasts that same Stark
//!   checkpoint bytes. Terminal-generated replies to queries (e.g. CPR)
//!   are not synthesized, and OSC 0/2 titles are scraped from the raw
//!   stream instead of parsed authoritatively.
//! - `foreground_process` is always `null` (upstream only fills it on
//!   non-Windows, via /proc); no `foreground_process_changed` events.
//! - No per-terminal actor thread: a mutex-guarded session state plus a
//!   reader thread and a waiter thread per process. Subscriber delivery
//!   uses `try_send` for every role (upstream blocks the actor for the
//!   controller); a full subscriber queue drops that subscriber, and a
//!   dropped controller promotes the latest remaining subscriber.
//! - Output coalescing (8 KiB / 1 ms batching) is not done; each reader
//!   chunk is broadcast as its own output frame.
//! - Exit publication: upstream publishes when child exit and reader EOF
//!   are both known (closing the Windows master on child exit). Here the
//!   same condition is used, plus a 1 s grace after child exit for pipes
//!   whose holder keeps stdout open (and for PTY EOF that never arrives);
//!   bytes arriving after publication are dropped.
//! - Pipe stdout/stderr are two pipes pumped by two reader threads under
//!   one sink lock (upstream merges them into one OS pipe), so chunk
//!   interleaving between the streams is approximate. File writes happen
//!   under the same lock as offset/line accounting, preserving the
//!   "lines pair with bytes up to output_tail" invariant per chunk.
//! - Windows: no private ACL/owner verification of the registration file,
//!   no stale sibling runtime-dir sweep, and the pipe name is released
//!   when the accept loop exits slightly before registration cleanup
//!   (upstream holds the name until cleanup completes). The token check
//!   plus ping identity (instance/pid/protocol) are the client guard.
//! - Handoff adoption is the client's job, exactly like upstream: the
//!   replacement *server* claims this still-running daemon via
//!   `own {ticket}` (see `stark_tools::persistent_pty`). `--handoff-ticket`
//!   / `STARK_PTY_HANDOFF_TICKET` are accepted here for spawn compatibility
//!   but do not adopt anything — sessions live in this daemon's memory, so
//!   a freshly spawned daemon cannot adopt them. Legacy protocol-8 daemon
//!   shutdown on upgrade is not implemented.
//! - PTY child environment is Stark's sandbox allowlist
//!   (`stark_sandbox::secrets::env_pairs`) plus the request env, then
//!   `TERM`/`COLORTERM` (upstream inherits the daemon env; Stark scrubs
//!   provider secrets). Pipe children get exactly the request env.
//!   Both spawn paths use `stark_sandbox::process_tree` containment
//!   (Windows Job Object / Unix process group), matching the rest of Stark.

// Wired into `main` by the integrating slice (`pty-daemon` subcommand
// dispatch); until then most of this module is intentionally unreachable
// from the binary root. Remove once dispatch lands.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use portable_pty::{Child as PtyChild, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::Map;
use stark_sandbox::process_tree::ProcessTree;
use stark_tools::persistent_pty::{
    AttachmentRole, MAX_METADATA_BYTES, PROTOCOL_VERSION, ParsedEnvelope, PipeMetadata,
    ProcessInfo, ProcessMode, ProcessSignal, PtyInfo, REPLAY_CAPACITY, RawReplay, Registration,
    Request, Response, StreamEvent, TerminalLifecycle, base64_decode, read_envelope, unix_now_ms,
    valid_runtime_name, write_frame, write_output_frame, write_registration,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Notify, mpsc, oneshot};

const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(120);
const SUBSCRIBER_QUEUE_CAPACITY: usize = 1024;
const EXIT_GRACE: Duration = Duration::from_secs(1);
const LOCK_FILE: &str = "service.lock";
const REGISTRATION_SOCKET_PREFIX: &str = r"\\.\pipe\stark-pty-";

#[cfg(windows)]
type ServerStream = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(unix)]
type ServerStream = tokio::net::UnixStream;

fn features() -> Vec<String> {
    Vec::new()
}

fn random_hex_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

// ---------------------------------------------------------------------------
// Ownership (upstream ownership.rs semantics)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct HandoffTicket {
    ticket: String,
    expires_at: u64,
    deadline: Instant,
}

enum OwnershipState {
    Starting(Instant),
    Owned(Option<HandoffTicket>),
    Waiting(HandoffTicket),
    Stopped,
}

struct Ownership {
    state: OwnershipState,
    generation: u64,
    handoff_timeout: Duration,
}

impl Ownership {
    fn new(acquire: Duration, handoff: Duration, now: Instant) -> Self {
        Self {
            state: OwnershipState::Starting(now + acquire),
            generation: 0,
            handoff_timeout: handoff,
        }
    }

    /// Returns true when the daemon must stop.
    fn tick(&mut self, now: Instant) -> bool {
        match &self.state {
            OwnershipState::Starting(deadline) if now >= *deadline => {
                self.state = OwnershipState::Stopped;
            }
            OwnershipState::Waiting(handoff) if now >= handoff.deadline => {
                self.state = OwnershipState::Stopped;
            }
            OwnershipState::Owned(Some(handoff)) if now >= handoff.deadline => {
                self.state = OwnershipState::Owned(None);
            }
            _ => {}
        }
        matches!(self.state, OwnershipState::Stopped)
    }

    fn claim(&mut self, ticket: Option<&str>, now: Instant) -> Result<u64, String> {
        self.tick(now);
        match &self.state {
            OwnershipState::Starting(_) if ticket.is_none() => {}
            OwnershipState::Owned(Some(handoff)) | OwnershipState::Waiting(handoff)
                if ticket == Some(handoff.ticket.as_str()) => {}
            OwnershipState::Owned(_) => return Err("daemon already has a live owner".to_string()),
            OwnershipState::Stopped => {
                return Err("daemon ownership deadline expired or daemon is stopping".to_string());
            }
            _ => return Err("invalid handoff ticket".to_string()),
        }
        self.generation += 1;
        self.state = OwnershipState::Owned(None);
        Ok(self.generation)
    }

    fn is_owner(&self, generation: u64) -> bool {
        self.generation == generation && matches!(self.state, OwnershipState::Owned(_))
    }

    fn prepare(
        &mut self,
        generation: u64,
        now: Instant,
        unix_ms: u64,
    ) -> Result<HandoffTicket, String> {
        self.tick(now);
        if self.generation != generation {
            return Err("handoff requires the owner connection".to_string());
        }
        let OwnershipState::Owned(handoff) = &mut self.state else {
            return Err("handoff requires the owner connection".to_string());
        };
        Ok(handoff
            .get_or_insert_with(|| HandoffTicket {
                ticket: random_hex_id(),
                expires_at: unix_ms + self.handoff_timeout.as_millis() as u64,
                deadline: now + self.handoff_timeout,
            })
            .clone())
    }

    fn disconnect(&mut self, generation: u64, now: Instant) {
        if !self.is_owner(generation) {
            return;
        }
        self.tick(now);
        self.state = match &self.state {
            OwnershipState::Owned(Some(handoff)) => OwnershipState::Waiting(handoff.clone()),
            _ => OwnershipState::Stopped,
        };
    }
}

struct Control {
    stopping: AtomicBool,
    notify: Notify,
    ownership: Mutex<Ownership>,
}

impl Control {
    fn new(acquire: Duration, handoff: Duration) -> Self {
        Self {
            stopping: AtomicBool::new(false),
            notify: Notify::new(),
            ownership: Mutex::new(Ownership::new(acquire, handoff, Instant::now())),
        }
    }

    fn request_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Advances ownership deadlines; true when the daemon must stop.
    fn tick(&self) -> bool {
        if self.stopping() {
            return true;
        }
        self.ownership
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .tick(Instant::now())
    }

    fn claim(&self, ticket: Option<&str>) -> Result<u64, String> {
        if self.stopping() {
            return Err("daemon is stopping".to_string());
        }
        self.ownership
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .claim(ticket, Instant::now())
    }

    fn is_owner(&self, generation: u64) -> Result<bool, String> {
        self.ownership
            .lock()
            .map(|ownership| ownership.is_owner(generation))
            .map_err(|_| "ownership lock poisoned".to_string())
    }

    fn prepare(&self, generation: u64) -> Result<HandoffTicket, String> {
        self.ownership
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .prepare(generation, Instant::now(), unix_now_ms())
    }

    fn disconnect(&self, generation: u64) {
        self.ownership
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .disconnect(generation, Instant::now());
        self.notify.notify_waiters();
    }
}

// ---------------------------------------------------------------------------
// Replay buffer (upstream ReplayBuffer semantics)
// ---------------------------------------------------------------------------

struct ReplayBuffer {
    bytes: std::collections::VecDeque<u8>,
    capacity: usize,
    head: u64,
    tail: u64,
}

impl ReplayBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: std::collections::VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity,
            head: 0,
            tail: 0,
        }
    }

    fn append(&mut self, bytes: &[u8]) -> (u64, u64) {
        let start = self.tail;
        self.tail = self.tail.saturating_add(bytes.len() as u64);
        if self.capacity == 0 {
            self.bytes.clear();
            self.head = self.tail;
            return (start, self.tail);
        }
        self.bytes.extend(bytes.iter().copied());
        let excess = self.bytes.len().saturating_sub(self.capacity);
        self.bytes.drain(..excess);
        self.head = self.tail.saturating_sub(self.bytes.len() as u64);
        (start, self.tail)
    }

    fn read_from(&self, requested_offset: u64) -> Result<RawReplay, String> {
        if requested_offset > self.tail {
            return Err(format!(
                "requested offset {requested_offset} is beyond tail {}",
                self.tail
            ));
        }
        let available_offset = requested_offset.max(self.head);
        let skip = (available_offset - self.head) as usize;
        Ok(RawReplay {
            requested_offset,
            available_offset,
            end_offset: self.tail,
            truncated: requested_offset < self.head,
            bytes: self.bytes.iter().skip(skip).copied().collect(),
        })
    }
}

// ---------------------------------------------------------------------------
// Plain-text rendering for snapshot / read_rows (no VT parser; see header)
// ---------------------------------------------------------------------------

fn render_lines(bytes: &[u8], cols: u16) -> (Vec<String>, u16, u16) {
    let cols = usize::from(cols.max(1));
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<Vec<char>> = vec![Vec::new()];
    let mut x: usize = 0;
    let mut y: usize = 0;
    let chars = text.chars();
    let ensure = |lines: &mut Vec<Vec<char>>, y: usize| {
        while lines.len() <= y {
            lines.push(Vec::new());
        }
    };
    #[derive(PartialEq)]
    enum Mode {
        Normal,
        Esc,
        Csi(String),
        Osc,
        OscEsc,
        SkipOne,
    }
    let mut mode = Mode::Normal;
    for c in chars {
        match &mut mode {
            Mode::Normal => match c {
                '\x1b' => mode = Mode::Esc,
                '\n' => {
                    y += 1;
                    x = 0;
                    ensure(&mut lines, y);
                }
                '\r' => x = 0,
                '\x08' => x = x.saturating_sub(1),
                '\t' => x = (x / 8 + 1) * 8,
                c if c < ' ' || c == '\x7f' => {}
                c => {
                    if x >= cols {
                        y += 1;
                        x = 0;
                    }
                    ensure(&mut lines, y);
                    let line = &mut lines[y];
                    while line.len() < x {
                        line.push(' ');
                    }
                    if line.len() == x {
                        line.push(c);
                    } else {
                        line[x] = c;
                    }
                    x += 1;
                }
            },
            Mode::Esc => match c {
                '[' => mode = Mode::Csi(String::new()),
                ']' => mode = Mode::Osc,
                '(' | ')' | '#' => mode = Mode::SkipOne,
                _ => mode = Mode::Normal,
            },
            Mode::SkipOne => mode = Mode::Normal,
            Mode::Osc => match c {
                '\x07' => mode = Mode::Normal,
                '\x1b' => mode = Mode::OscEsc,
                _ => {}
            },
            Mode::OscEsc => {
                mode = if c == '\\' {
                    Mode::Normal
                } else if c == '[' {
                    Mode::Csi(String::new())
                } else if c == ']' {
                    Mode::Osc
                } else {
                    Mode::Normal
                };
            }
            Mode::Csi(params) => {
                if ('\x40'..='\x7e').contains(&c) {
                    let p: Vec<i64> = params
                        .split(';')
                        .map(|part| part.parse::<i64>().unwrap_or(0))
                        .collect();
                    let arg = |index: usize, default: i64| -> i64 {
                        p.get(index).copied().filter(|v| *v > 0).unwrap_or(default)
                    };
                    match c {
                        'A' => y = y.saturating_sub(arg(0, 1) as usize),
                        'B' => {
                            y += arg(0, 1) as usize;
                            ensure(&mut lines, y);
                        }
                        'C' => x += arg(0, 1) as usize,
                        'D' => x = x.saturating_sub(arg(0, 1) as usize),
                        'G' => x = (arg(0, 1) - 1).max(0) as usize,
                        'H' | 'f' => {
                            y = (arg(0, 1) - 1).max(0) as usize;
                            x = (arg(1, 1) - 1).max(0) as usize;
                            ensure(&mut lines, y);
                        }
                        'K' => {
                            if let Some(line) = lines.get_mut(y) {
                                match p.first().copied().unwrap_or(0) {
                                    0 => line.truncate(x.min(line.len())),
                                    2 => line.clear(),
                                    _ => {}
                                }
                            }
                        }
                        'J' if p.first().copied().unwrap_or(0) == 2 => {
                            lines = vec![Vec::new()];
                            x = 0;
                            y = 0;
                        }
                        _ => {}
                    }
                    mode = Mode::Normal;
                } else {
                    params.push(c);
                    if params.len() > 64 {
                        mode = Mode::Normal;
                    }
                }
            }
        }
    }
    let rendered: Vec<String> = lines
        .into_iter()
        .map(|line| line.into_iter().collect::<String>().trim_end().to_string())
        .collect();
    (rendered, x.min(cols.saturating_sub(1)) as u16, y as u16)
}

fn visible_cursor(total_lines: usize, rows: u16, cursor_x: u16, cursor_y: u16) -> (u16, u16) {
    let rows = usize::from(rows.max(1));
    let start = total_lines.saturating_sub(rows);
    let y = (usize::from(cursor_y).saturating_sub(start)).min(rows - 1);
    (cursor_x, y as u16)
}

/// Scans raw output for OSC 0/2 titles, keeping an incomplete tail in
/// `pending` between chunks.
fn scan_osc_titles(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<String> {
    pending.extend_from_slice(chunk);
    let mut titles = Vec::new();
    loop {
        let Some(start) = pending.windows(2).position(|w| w == b"\x1b]") else {
            // Keep a trailing lone ESC, which may start an OSC next chunk.
            if pending.last() == Some(&0x1b) {
                let last = *pending.last().unwrap();
                pending.clear();
                pending.push(last);
            } else {
                pending.clear();
            }
            break;
        };
        pending.drain(..start);
        // Find BEL or ESC '\' terminator after ESC ].
        let mut end: Option<usize> = None;
        let mut terminator_len = 1usize;
        let mut i = 2usize;
        while i < pending.len() {
            if pending[i] == 0x07 {
                end = Some(i);
                break;
            }
            if pending[i] == 0x1b && pending.get(i + 1) == Some(&b'\\') {
                end = Some(i);
                terminator_len = 2;
                break;
            }
            i += 1;
        }
        let Some(end) = end else {
            if pending.len() > 4096 {
                pending.clear();
            }
            break;
        };
        let body: Vec<u8> = pending[2..end].to_vec();
        pending.drain(..end + terminator_len);
        if let Some(sep) = body.iter().position(|b| *b == b';') {
            let kind = std::str::from_utf8(&body[..sep]).unwrap_or("");
            if kind == "0" || kind == "2" {
                titles.push(String::from_utf8_lossy(&body[sep + 1..]).into_owned());
            }
        }
    }
    titles
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

struct State {
    lifecycle: TerminalLifecycle,
    exited_at: Option<u64>,
    cols: u16,
    rows: u16,
    create_title: String,
    user_title: Option<String>,
    osc_title: Option<String>,
    pipe_output_lines: u64,
    pipe_output_error: Option<String>,
    pipe_metadata: PipeMetadata,
    pipe_output_path: Option<PathBuf>,
}

struct Subscriber {
    role: AttachmentRole,
    last_control: u64,
    token: u64,
    tx: mpsc::Sender<StreamEvent>,
}

struct SubsState {
    subscribers: HashMap<String, Subscriber>,
    controller: Option<String>,
    generation: u64,
}

#[derive(Clone)]
struct ChildExitInfo {
    exit_code: Option<u32>,
    signal: Option<String>,
    failed: Option<String>,
}

struct Session {
    id: u64,
    order: u64,
    mode: ProcessMode,
    pid: Option<u32>,
    command: Vec<String>,
    cwd: PathBuf,
    group_id: String,
    started_at: u64,
    state: Mutex<State>,
    buffer: Mutex<ReplayBuffer>,
    subs: Mutex<SubsState>,
    final_exit: Mutex<Option<stark_tools::persistent_pty::ProcessExit>>,
    child_exit: Mutex<Option<ChildExitInfo>>,
    child_exit_at: Mutex<Option<Instant>>,
    reader_eof: AtomicBool,
    waiters: Mutex<Vec<oneshot::Sender<Option<stark_tools::persistent_pty::ProcessExit>>>>,
    pending_signal: Mutex<Option<String>>,
    osc_pending: Mutex<Vec<u8>>,
    next_sub_token: AtomicU64,
    terminated: AtomicBool,
    // PTY handles
    pty_child: Mutex<Option<Box<dyn PtyChild + Send>>>,
    pty_writer: Mutex<Option<Box<dyn std::io::Write + Send>>>,
    pty_master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    // Pipe handles
    pipe_child: Mutex<Option<std::process::Child>>,
    tree: Option<ProcessTree>,
    #[allow(dead_code)]
    join_handles: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

struct AttachedParts {
    generation: u64,
    replay: RawReplay,
    events: mpsc::Receiver<StreamEvent>,
    token: u64,
}

impl Session {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn lock_subs(&self) -> std::sync::MutexGuard<'_, SubsState> {
        self.subs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn effective_title(state: &State) -> String {
        if let Some(title) = state.user_title.as_deref().filter(|t| !t.is_empty()) {
            return title.to_string();
        }
        if let Some(title) = state.osc_title.as_deref().filter(|t| !t.is_empty()) {
            return title.to_string();
        }
        state.create_title.clone()
    }

    fn info(&self) -> ProcessInfo {
        let state = self.lock_state();
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let pty = if self.mode.is_pty() {
            Some(PtyInfo {
                title: Self::effective_title(&state),
                user_title: state.user_title.clone(),
                foreground_process: None,
                cols: state.cols,
                rows: state.rows,
            })
        } else {
            None
        };
        let pipe = if self.mode == ProcessMode::Pipe {
            Some(stark_tools::persistent_pty::PipeInfo {
                output_path: state.pipe_output_path.clone().unwrap_or_default(),
                output_lines: state.pipe_output_lines,
                output_error: state.pipe_output_error.clone(),
                metadata: state.pipe_metadata.clone(),
            })
        } else {
            None
        };
        ProcessInfo {
            id: self.id,
            mode: self.mode,
            pid: self.pid,
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            group_id: self.group_id.clone(),
            lifecycle: state.lifecycle.clone(),
            output_head: buffer.head,
            output_tail: buffer.tail,
            started_at: self.started_at,
            exited_at: state.exited_at,
            pty,
            pipe,
        }
    }

    fn broadcast(&self, event: StreamEvent) {
        let mut dropped: Vec<String> = Vec::new();
        let mut promoted: Option<(Option<String>, u64)> = None;
        {
            let mut subs = self.lock_subs();
            for (id, subscriber) in subs.subscribers.iter() {
                if subscriber.tx.try_send(event.clone()).is_err() {
                    dropped.push(id.clone());
                }
            }
            let controller_dropped = dropped
                .iter()
                .any(|id| subs.controller.as_ref() == Some(id));
            for id in &dropped {
                subs.subscribers.remove(id);
            }
            if controller_dropped {
                subs.generation = subs.generation.saturating_add(1);
                let generation = subs.generation;
                let next = promote_latest(&mut subs, generation);
                promoted = Some((subs.controller.clone(), generation));
                let _ = next;
            }
        }
        if let Some((attachment_id, generation)) = promoted {
            self.broadcast(StreamEvent::ControllerChanged {
                attachment_id,
                generation,
            });
        }
    }

    fn detach(&self, attachment_id: &str, token: u64) {
        let promoted_event;
        {
            let mut subs = self.lock_subs();
            let ours = subs
                .subscribers
                .get(attachment_id)
                .is_some_and(|sub| sub.token == token);
            if !ours {
                return;
            }
            subs.subscribers.remove(attachment_id);
            if subs.controller.as_deref() == Some(attachment_id) {
                subs.generation = subs.generation.saturating_add(1);
                let generation = subs.generation;
                promote_latest(&mut subs, generation);
                promoted_event = Some(StreamEvent::ControllerChanged {
                    attachment_id: subs.controller.clone(),
                    generation,
                });
            } else {
                promoted_event = None;
            }
        }
        if let Some(event) = promoted_event {
            self.broadcast(event);
        }
    }

    fn append_output(&self, bytes: &[u8], newlines: u64) {
        if self
            .final_exit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            return;
        }
        let (start, end) = {
            let mut buffer = self
                .buffer
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let offsets = buffer.append(bytes);
            if self.mode == ProcessMode::Pipe {
                self.lock_state().pipe_output_lines += newlines;
            }
            offsets
        };
        self.broadcast(StreamEvent::Output {
            start,
            end,
            data: bytes.to_vec(),
        });
        if self.mode.is_pty() {
            let titles = {
                let mut pending = self
                    .osc_pending
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                scan_osc_titles(&mut pending, bytes)
            };
            for title in titles {
                let changed = {
                    let mut state = self.lock_state();
                    let before = Self::effective_title(&state);
                    state.osc_title = Some(title).filter(|t| !t.is_empty());
                    let after = Self::effective_title(&state);
                    (before != after).then_some(after)
                };
                if let Some(title) = changed {
                    self.broadcast(StreamEvent::TitleChanged { title });
                }
            }
        }
    }

    fn set_pipe_output_error(&self, message: String) {
        let mut state = self.lock_state();
        if state.pipe_output_error.is_none() {
            state.pipe_output_error = Some(message);
        }
    }

    fn mark_reader_eof(&self) {
        self.reader_eof.store(true, Ordering::Release);
        self.maybe_publish_exit();
    }

    fn mark_reader_failed(&self, message: String) {
        if self.mode == ProcessMode::Pipe {
            self.set_pipe_output_error(format!("failed to read process output: {message}"));
        } else {
            let mut state = self.lock_state();
            if matches!(state.lifecycle, TerminalLifecycle::Running) {
                state.lifecycle = TerminalLifecycle::Failed { message };
            }
        }
        self.mark_reader_eof();
    }

    fn record_child_exit(&self, info: ChildExitInfo) {
        *self.child_exit.lock().unwrap_or_else(|p| p.into_inner()) = Some(info);
        *self.child_exit_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        self.maybe_publish_exit();
    }

    fn maybe_publish_exit(&self) {
        if self
            .final_exit
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_some()
        {
            return;
        }
        if !self.reader_eof.load(Ordering::Acquire) {
            let Some(at) = *self
                .child_exit_at
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
            else {
                return;
            };
            if at.elapsed() < EXIT_GRACE {
                return;
            }
        }
        let Some(child) = self
            .child_exit
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
        else {
            return;
        };
        let pending_signal = self
            .pending_signal
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let (exit_code, signal) = if let Some(signal) = pending_signal {
            (None, Some(signal))
        } else {
            (child.exit_code, child.signal.clone())
        };
        let exited_at = unix_now_ms().max(self.started_at);
        let (output_lines, output_error) = {
            let state = self.lock_state();
            (
                (self.mode == ProcessMode::Pipe).then_some(state.pipe_output_lines),
                state.pipe_output_error.clone(),
            )
        };
        let tail = self
            .buffer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .tail;
        let exit = stark_tools::persistent_pty::ProcessExit {
            exit_code,
            signal: signal.clone(),
            final_offset: tail,
            output_lines,
            output_error,
            exited_at,
        };
        {
            let mut state = self.lock_state();
            state.lifecycle = match &child.failed {
                Some(message) => TerminalLifecycle::Failed {
                    message: message.clone(),
                },
                None => TerminalLifecycle::Exited {
                    exit_code,
                    signal: signal.clone(),
                },
            };
            state.exited_at = Some(exited_at);
        }
        *self
            .final_exit
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(exit.clone());
        let waiters: Vec<_> = std::mem::take(
            &mut *self
                .waiters
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        for waiter in waiters {
            let _ = waiter.send(Some(exit.clone()));
        }
        self.broadcast(StreamEvent::Exited(exit));
    }

    fn final_exit(&self) -> Option<stark_tools::persistent_pty::ProcessExit> {
        self.final_exit
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Renders the visible screen (last `rows` lines, trailing blanks
    /// dropped) plus the rough visible cursor.
    fn rendered_view(&self) -> (String, u16, u16, u16, u16, u64, u64) {
        let state = self.lock_state();
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let bytes: Vec<u8> = buffer.bytes.iter().copied().collect();
        let (mut lines, raw_x, raw_y) = render_lines(&bytes, state.cols);
        let total = lines.len();
        while lines.last().is_some_and(|line| line.is_empty()) && lines.len() > 1 {
            lines.pop();
        }
        let rows = usize::from(state.rows.max(1));
        let visible: Vec<String> = lines
            .iter()
            .skip(lines.len().saturating_sub(rows))
            .cloned()
            .collect();
        let (cursor_x, cursor_y) = visible_cursor(total, state.rows, raw_x, raw_y);
        (
            visible.join("\n"),
            cursor_x,
            cursor_y,
            state.cols,
            state.rows,
            buffer.head,
            buffer.tail,
        )
    }

    fn checkpoint_bytes(&self) -> Vec<u8> {
        let (text, cursor_x, cursor_y, cols, rows, head, tail) = self.rendered_view();
        serde_json::to_vec(&serde_json::json!({
            "v": 1,
            "cols": cols,
            "rows": rows,
            "cursor_x": cursor_x,
            "cursor_y": cursor_y,
            "text": text,
            "output_head": head,
            "output_tail": tail,
        }))
        .unwrap_or_default()
    }

    fn snapshot(&self) -> Result<(String, Vec<u8>, u16, u16), String> {
        let (text, cursor_x, cursor_y, ..) = self.rendered_view();
        Ok((text, self.checkpoint_bytes(), cursor_x, cursor_y))
    }

    fn read_rows(&self, rows: Option<u16>) -> Result<(Vec<String>, u16, u16), String> {
        let state = self.lock_state();
        let wanted = usize::from(rows.unwrap_or(state.rows));
        if wanted == 0 {
            return Err("row count must be positive".to_string());
        }
        let bytes: Vec<u8> = self
            .buffer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .bytes
            .iter()
            .copied()
            .collect();
        let (lines, raw_x, raw_y) = render_lines(&bytes, state.cols);
        let total = lines.len();
        let (cursor_x, cursor_y) = visible_cursor(total, state.rows, raw_x, raw_y);
        let mut selected: Vec<String> = lines
            .iter()
            .skip(total.saturating_sub(wanted))
            .cloned()
            .collect();
        // Pad the front with blank rows so short outputs still report the
        // requested physical row count (blank rows are preserved upstream).
        while selected.len() < wanted {
            selected.insert(0, String::new());
        }
        Ok((selected, cursor_x, cursor_y))
    }

    fn attach(
        &self,
        offset: u64,
        attachment_id: &str,
        role: AttachmentRole,
        takeover: bool,
    ) -> Result<AttachedParts, String> {
        let (tx, rx) = mpsc::channel::<StreamEvent>(SUBSCRIBER_QUEUE_CAPACITY);
        let token = self.next_sub_token.fetch_add(1, Ordering::SeqCst);
        let (generation, replay) = {
            let mut subs = self.lock_subs();
            if role == AttachmentRole::Controller {
                if let Some(current) = subs.controller.clone() {
                    if current != attachment_id && !takeover {
                        return Err(format!("terminal already has controller {current}"));
                    }
                    if current != attachment_id
                        && let Some(subscriber) = subs.subscribers.get_mut(&current)
                    {
                        subscriber.role = AttachmentRole::Observer;
                    }
                }
                if subs.controller.as_deref() != Some(attachment_id) {
                    subs.generation = subs.generation.saturating_add(1);
                    subs.controller = Some(attachment_id.to_string());
                }
            }
            let replay = self
                .buffer
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .read_from(offset)?;
            let generation = subs.generation;
            subs.subscribers.insert(
                attachment_id.to_string(),
                Subscriber {
                    role,
                    last_control: if role == AttachmentRole::Controller {
                        generation
                    } else {
                        0
                    },
                    token,
                    tx: tx.clone(),
                },
            );
            (generation, replay)
        };
        if role == AttachmentRole::Controller {
            self.broadcast(StreamEvent::ControllerChanged {
                attachment_id: Some(attachment_id.to_string()),
                generation,
            });
        }
        if let Some(exit) = self.final_exit() {
            let _ = tx.try_send(StreamEvent::Exited(exit));
        }
        Ok(AttachedParts {
            generation,
            replay,
            events: rx,
            token,
        })
    }

    fn authorize(&self, attachment_id: Option<&str>) -> Result<(), String> {
        let subs = self.lock_subs();
        authorize_controller(subs.controller.as_deref(), attachment_id)
    }

    fn write_pty(&self, bytes: &[u8]) -> Result<(), String> {
        if self.final_exit().is_some() {
            return Err("terminal child has exited".to_string());
        }
        let mut writer = self
            .pty_writer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(writer) = writer.as_mut() else {
            return Err("process PTY is closed".to_string());
        };
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|error| format!("failed to write PTY input: {error}"))
    }

    fn resize_pty(&self, cols: u16, rows: u16) -> Result<(), String> {
        let master = self
            .pty_master
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(master) = master.as_deref() else {
            return Err("terminal child has exited".to_string());
        };
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("failed to resize PTY: {error}"))?;
        {
            let mut state = self.lock_state();
            state.cols = cols;
            state.rows = rows;
        }
        Ok(())
    }

    fn terminate_process(&self) {
        self.terminated.store(true, Ordering::Release);
        // Pending waiters learn the record is gone, not an exit.
        let waiters: Vec<_> = std::mem::take(
            &mut *self
                .waiters
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        for waiter in waiters {
            let _ = waiter.send(None);
        }
        // Dropping subscriber senders closes subscription streams without
        // an Exited event, mirroring upstream teardown.
        self.lock_subs().subscribers.clear();
        if let Some(tree) = &self.tree {
            let _ = tree.terminate();
        }
        match self.mode {
            ProcessMode::Pty => {
                let mut child = self
                    .pty_child
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Some(child) = child.as_mut() {
                    let _ = child.kill();
                }
            }
            ProcessMode::Pipe => {
                let mut child = self
                    .pipe_child
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Some(child) = child.as_mut() {
                    let _ = child.kill();
                }
            }
        }
    }

    fn signal_pipe_process(&self, signal: ProcessSignal) -> Result<(), String> {
        if self.final_exit().is_some() {
            return Ok(());
        }
        #[cfg(windows)]
        {
            // No console: every signal is a hard kill of the job, reported
            // as the signal that was sent.
            *self
                .pending_signal
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(signal.as_str().to_string());
            if let Some(tree) = &self.tree {
                tree.terminate()
                    .map_err(|error| format!("failed to signal process tree: {error}"))?;
                return Ok(());
            }
            let mut child = self
                .pipe_child
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(child) = child.as_mut() {
                let _ = child.kill();
            }
            Ok(())
        }
        #[cfg(unix)]
        {
            let Some(pid) = self.pid else {
                return Err(format!("process {} cannot be signalled", self.id));
            };
            let raw = match signal {
                ProcessSignal::Term => libc::SIGTERM,
                ProcessSignal::Int => libc::SIGINT,
                ProcessSignal::Kill => libc::SIGKILL,
            };
            // SAFETY: pid/signal are plain values; kill only signals.
            let group = unsafe { libc::kill(-(pid as i32), raw) };
            if group != 0 {
                let rc = unsafe { libc::kill(pid as i32, raw) };
                if rc != 0 {
                    return Err(format!(
                        "failed to signal process {pid}: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(())
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = signal;
            let mut child = self
                .pipe_child
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(child) = child.as_mut() {
                let _ = child.kill();
            }
            Ok(())
        }
    }
}

fn promote_latest(subs: &mut SubsState, generation: u64) -> Option<String> {
    let attachment_id = subs
        .subscribers
        .iter()
        .max_by_key(|(_, subscriber)| subscriber.last_control)
        .map(|(id, _)| id.clone())?;
    if let Some(subscriber) = subs.subscribers.get_mut(&attachment_id) {
        subscriber.role = AttachmentRole::Controller;
        subscriber.last_control = generation;
    }
    subs.controller = Some(attachment_id.clone());
    Some(attachment_id)
}

fn authorize_controller(
    controller: Option<&str>,
    attachment_id: Option<&str>,
) -> Result<(), String> {
    let Some(attachment_id) = attachment_id else {
        if controller.is_none() {
            return Ok(());
        }
        return Err("terminal input requires the active controller attachment".to_string());
    };
    if controller != Some(attachment_id) {
        return Err(format!(
            "attachment {attachment_id} is not the terminal controller"
        ));
    }
    Ok(())
}

fn validate_program(program: &str) -> Result<(), String> {
    if program.trim().is_empty() {
        return Err("program cannot be empty".to_string());
    }
    Ok(())
}

fn validate_size(cols: u16, rows: u16) -> Result<(), String> {
    if cols == 0 || rows == 0 {
        return Err("terminal dimensions must be positive".to_string());
    }
    Ok(())
}

fn validate_metadata(metadata: &PipeMetadata) -> Result<(), String> {
    let len = serde_json::to_vec(metadata)
        .map_err(|error| error.to_string())?
        .len();
    if len > MAX_METADATA_BYTES {
        return Err(format!("metadata exceeds {MAX_METADATA_BYTES} byte limit"));
    }
    Ok(())
}

fn signal_name(number: i32) -> String {
    match number {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        3 => "SIGQUIT".to_string(),
        6 => "SIGABRT".to_string(),
        9 => "SIGKILL".to_string(),
        15 => "SIGTERM".to_string(),
        other => format!("SIG{other}"),
    }
}

#[cfg(windows)]
fn assign_tree(tree: &ProcessTree, process: std::os::windows::io::RawHandle) -> Result<(), String> {
    tree.assign(process)
        .map_err(|error| format!("process-tree containment unavailable: {error}"))
}

struct TerminalService {
    sessions: Mutex<HashMap<u64, Arc<Session>>>,
    created: AtomicU64,
}

impl TerminalService {
    fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            created: AtomicU64::new(0),
        }
    }

    fn allocate_id(&self) -> u64 {
        loop {
            let id = (uuid::Uuid::new_v4().as_u128() as u64) & ((1_u64 << 53) - 1);
            if id != 0
                && !self
                    .sessions
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .contains_key(&id)
            {
                return id;
            }
        }
    }

    fn handle(&self, id: u64) -> Result<Arc<Session>, String> {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("process {id} not found"))
    }

    fn pty(&self, id: u64) -> Result<Arc<Session>, String> {
        let session = self.handle(id)?;
        if !session.mode.is_pty() {
            return Err(format!(
                "process {id} is a pipe process, which has no terminal"
            ));
        }
        Ok(session)
    }

    fn pipe(&self, id: u64) -> Result<Arc<Session>, String> {
        let session = self.handle(id)?;
        if session.mode != ProcessMode::Pipe {
            return Err(format!("process {id} is a terminal, not a pipe process"));
        }
        Ok(session)
    }

    fn insert(&self, session: Arc<Session>) -> ProcessInfo {
        let info = session.info();
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(session.id, session);
        info
    }

    #[allow(clippy::too_many_arguments)]
    fn create_pty(
        &self,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        env: HashMap<String, String>,
        group_id: String,
        title: String,
        cols: u16,
        rows: u16,
    ) -> Result<ProcessInfo, String> {
        validate_size(cols, rows)?;
        validate_program(&program)?;
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| format!("failed to open PTY: {error}"))?;
        let mut builder = CommandBuilder::new(&program);
        builder.args(&args);
        builder.cwd(&cwd);
        builder.env_clear();
        for (key, value) in stark_sandbox::secrets::env_pairs() {
            builder.env(key, value);
        }
        for (key, value) in &env {
            builder.env(key, value);
        }
        builder.env("TERM", "xterm-256color");
        builder.env("COLORTERM", "truecolor");

        let child = pair
            .slave
            .spawn_command(builder)
            .map_err(|error| format!("failed to spawn {program}: {error}"))?;
        let pid = child.process_id();
        #[cfg(windows)]
        let mut tree = stark_sandbox::process_tree::create().ok();
        #[cfg(unix)]
        let tree = pid.and_then(|pid| ProcessTree::for_pid(pid).ok());
        #[cfg(not(any(windows, unix)))]
        let tree: Option<ProcessTree> = None;
        #[cfg(windows)]
        if let Some(job) = tree.as_ref()
            && let Some(handle) = child.as_raw_handle()
            && let Err(error) = assign_tree(job, handle)
        {
            eprintln!(
                "stark-pty PTY process-tree containment unavailable for pid {pid:?}: {error}"
            );
            tree = None;
        }
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| format!("failed to clone PTY reader: {error}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| format!("failed to take PTY writer: {error}"))?;
        let master = pair.master;
        drop(pair.slave);

        let id = self.allocate_id();
        let order = self.created.fetch_add(1, Ordering::Relaxed);
        let mut command_vec = vec![program.clone()];
        command_vec.extend(args.iter().cloned());
        let session = Arc::new(Session {
            id,
            order,
            mode: ProcessMode::Pty,
            pid,
            command: command_vec,
            cwd: cwd.clone(),
            group_id,
            started_at: unix_now_ms(),
            state: Mutex::new(State {
                lifecycle: TerminalLifecycle::Running,
                exited_at: None,
                cols,
                rows,
                create_title: title,
                user_title: None,
                osc_title: None,
                pipe_output_lines: 0,
                pipe_output_error: None,
                pipe_metadata: Map::new(),
                pipe_output_path: None,
            }),
            buffer: Mutex::new(ReplayBuffer::new(REPLAY_CAPACITY)),
            subs: Mutex::new(SubsState {
                subscribers: HashMap::new(),
                controller: None,
                generation: 0,
            }),
            final_exit: Mutex::new(None),
            child_exit: Mutex::new(None),
            child_exit_at: Mutex::new(None),
            reader_eof: AtomicBool::new(false),
            waiters: Mutex::new(Vec::new()),
            pending_signal: Mutex::new(None),
            osc_pending: Mutex::new(Vec::new()),
            next_sub_token: AtomicU64::new(1),
            terminated: AtomicBool::new(false),
            pty_child: Mutex::new(Some(child)),
            pty_writer: Mutex::new(Some(writer)),
            pty_master: Mutex::new(Some(master)),
            pipe_child: Mutex::new(None),
            tree,
            join_handles: Mutex::new(Vec::new()),
        });

        // Reader thread (blocking; exactly one per PTY).
        {
            let reader_session = Arc::clone(&session);
            let handle = std::thread::Builder::new()
                .name(format!("stark-pty-reader-{id}"))
                .spawn(move || {
                    let mut reader = reader;
                    let mut buffer = [0_u8; 8192];
                    loop {
                        match reader.read(&mut buffer) {
                            Ok(0) => {
                                reader_session.mark_reader_eof();
                                break;
                            }
                            Ok(length) => {
                                reader_session.append_output(&buffer[..length], 0);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                            #[cfg(unix)]
                            Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                                reader_session.mark_reader_eof();
                                break;
                            }
                            Err(error) => {
                                reader_session.mark_reader_failed(error.to_string());
                                break;
                            }
                        }
                    }
                })
                .map_err(|error| format!("failed to spawn terminal reader: {error}"))?;
            session
                .join_handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }
        // Waiter thread: polls the child, records exit, publishes when the
        // reader is also known finished (or the grace period elapses).
        {
            let wait_session = Arc::clone(&session);
            let handle = std::thread::Builder::new()
                .name(format!("stark-pty-wait-{id}"))
                .spawn(move || {
                    loop {
                        let result = {
                            let mut child = wait_session
                                .pty_child
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner());
                            match child.as_mut() {
                                Some(child) => child.try_wait(),
                                None => Ok(None),
                            }
                        };
                        match result {
                            Ok(Some(status)) => {
                                let signal = status.signal().map(str::to_string);
                                wait_session.record_child_exit(ChildExitInfo {
                                    exit_code: if signal.is_some() {
                                        None
                                    } else {
                                        Some(status.exit_code())
                                    },
                                    signal,
                                    failed: None,
                                });
                                break;
                            }
                            Ok(None) => {
                                wait_session.maybe_publish_exit();
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(error) => {
                                wait_session.record_child_exit(ChildExitInfo {
                                    exit_code: None,
                                    signal: None,
                                    failed: Some(error.to_string()),
                                });
                                break;
                            }
                        }
                    }
                })
                .map_err(|error| format!("failed to spawn terminal waiter: {error}"))?;
            session
                .join_handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }

        Ok(self.insert(session))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_pipe(
        &self,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        env: HashMap<String, String>,
        group_id: String,
        output_path: PathBuf,
        metadata: PipeMetadata,
    ) -> Result<ProcessInfo, String> {
        validate_program(&program)?;
        if !cwd.is_absolute() {
            return Err("cwd must be absolute".to_string());
        }
        if !output_path.is_absolute() {
            return Err("output_path must be absolute".to_string());
        }
        validate_metadata(&metadata)?;
        if std::fs::symlink_metadata(&output_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(format!(
                "output_path must not be a symlink: {}",
                output_path.display()
            ));
        }
        // Opened (truncated) before spawning, and only after validation.
        let mut file_options = std::fs::OpenOptions::new();
        file_options
            .read(true)
            .write(true)
            .create(true)
            .truncate(true);
        let file = file_options.open(&output_path).map_err(|error| {
            format!(
                "failed to open output file {}: {error}",
                output_path.display()
            )
        })?;

        let mut command = std::process::Command::new(&program);
        command
            .args(&args)
            .current_dir(&cwd)
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (key, value) in &env {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: no console for pipe children.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to spawn {program}: {error}"))?;
        let pid = child.id();
        #[cfg(windows)]
        let mut tree = stark_sandbox::process_tree::create().ok();
        #[cfg(unix)]
        let tree = ProcessTree::for_pid(pid).ok();
        #[cfg(not(any(windows, unix)))]
        let tree: Option<ProcessTree> = None;
        #[cfg(windows)]
        if let Some(job) = tree.as_ref() {
            use std::os::windows::io::AsRawHandle;
            let handle = AsRawHandle::as_raw_handle(&child);
            if let Err(error) = assign_tree(job, handle) {
                eprintln!(
                    "stark-pty pipe process-tree containment unavailable for pid {pid}: {error}"
                );
                tree = None;
            }
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let id = self.allocate_id();
        let order = self.created.fetch_add(1, Ordering::Relaxed);
        let mut command_vec = vec![program.clone()];
        command_vec.extend(args.iter().cloned());
        let session = Arc::new(Session {
            id,
            order,
            mode: ProcessMode::Pipe,
            pid: Some(pid),
            command: command_vec,
            cwd: cwd.clone(),
            group_id,
            started_at: unix_now_ms(),
            state: Mutex::new(State {
                lifecycle: TerminalLifecycle::Running,
                exited_at: None,
                cols: 0,
                rows: 0,
                create_title: String::new(),
                user_title: None,
                osc_title: None,
                pipe_output_lines: 0,
                pipe_output_error: None,
                pipe_metadata: metadata,
                pipe_output_path: Some(output_path.clone()),
            }),
            buffer: Mutex::new(ReplayBuffer::new(0)),
            subs: Mutex::new(SubsState {
                subscribers: HashMap::new(),
                controller: None,
                generation: 0,
            }),
            final_exit: Mutex::new(None),
            child_exit: Mutex::new(None),
            child_exit_at: Mutex::new(None),
            reader_eof: AtomicBool::new(false),
            waiters: Mutex::new(Vec::new()),
            pending_signal: Mutex::new(None),
            osc_pending: Mutex::new(Vec::new()),
            next_sub_token: AtomicU64::new(1),
            terminated: AtomicBool::new(false),
            pty_child: Mutex::new(None),
            pty_writer: Mutex::new(None),
            pty_master: Mutex::new(None),
            pipe_child: Mutex::new(Some(child)),
            tree,
            join_handles: Mutex::new(Vec::new()),
        });

        // Two reader threads (stdout/stderr) feeding one sink: file first,
        // then offset/line accounting under the sink lock.
        struct Sink {
            file: Option<std::fs::File>,
        }
        let sink = Arc::new(Mutex::new(Sink { file: Some(file) }));
        let streams_remaining = Arc::new(AtomicU64::new(2));
        let streams: Vec<Option<Box<dyn Read + Send>>> = vec![
            stdout.map(|stream| Box::new(stream) as Box<dyn Read + Send>),
            stderr.map(|stream| Box::new(stream) as Box<dyn Read + Send>),
        ];
        for stream in streams {
            let Some(mut stream) = stream else {
                // A missing stream counts as an immediately-finished reader.
                if streams_remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                    if let Ok(mut sink) = sink.lock() {
                        sink.file = None;
                    }
                    session.mark_reader_eof();
                }
                continue;
            };
            let reader_session = Arc::clone(&session);
            let reader_sink = Arc::clone(&sink);
            let remaining = Arc::clone(&streams_remaining);
            let first_sink = Arc::clone(&sink);
            let handle = std::thread::Builder::new()
                .name(format!("stark-pty-pipe-reader-{id}"))
                .spawn(move || {
                    let mut buffer = [0_u8; 8192];
                    loop {
                        match stream.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(length) => {
                                let chunk = &buffer[..length];
                                let mut guard = reader_sink
                                    .lock()
                                    .unwrap_or_else(|poison| poison.into_inner());
                                let mut lines = 0_u64;
                                if let Some(file) = guard.file.as_mut() {
                                    match file.write_all(chunk).and_then(|()| file.flush()) {
                                        Ok(()) => {
                                            lines = chunk.iter().filter(|b| **b == b'\n').count()
                                                as u64;
                                        }
                                        Err(error) => {
                                            guard.file = None;
                                            reader_session.set_pipe_output_error(format!(
                                                "failed to write output file: {error}"
                                            ));
                                        }
                                    }
                                }
                                reader_session.append_output(chunk, lines);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(error) => {
                                reader_session.mark_reader_failed(error.to_string());
                                break;
                            }
                        }
                    }
                    if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                        if let Ok(mut sink) = first_sink.lock() {
                            // Close the file before exit is published.
                            sink.file = None;
                        }
                        reader_session.mark_reader_eof();
                    }
                })
                .map_err(|error| format!("failed to spawn pipe reader: {error}"))?;
            session
                .join_handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }

        // Waiter thread for the pipe child.
        {
            let wait_session = Arc::clone(&session);
            let handle = std::thread::Builder::new()
                .name(format!("stark-pty-pipe-wait-{id}"))
                .spawn(move || {
                    loop {
                        let result = {
                            let mut child = wait_session
                                .pipe_child
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner());
                            match child.as_mut() {
                                Some(child) => child.try_wait(),
                                None => Ok(None),
                            }
                        };
                        match result {
                            Ok(Some(status)) => {
                                #[cfg(unix)]
                                let signal = {
                                    use std::os::unix::process::ExitStatusExt;
                                    status.signal().map(signal_name)
                                };
                                #[cfg(not(unix))]
                                let signal: Option<String> = None;
                                wait_session.record_child_exit(ChildExitInfo {
                                    exit_code: if signal.is_some() {
                                        None
                                    } else {
                                        status.code().map(|code| code as u32)
                                    },
                                    signal,
                                    failed: None,
                                });
                                break;
                            }
                            Ok(None) => {
                                wait_session.maybe_publish_exit();
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(error) => {
                                wait_session.record_child_exit(ChildExitInfo {
                                    exit_code: None,
                                    signal: None,
                                    failed: Some(error.to_string()),
                                });
                                break;
                            }
                        }
                    }
                })
                .map_err(|error| format!("failed to spawn pipe waiter: {error}"))?;
            session
                .join_handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }

        Ok(self.insert(session))
    }

    fn list(&self, mode: ProcessMode) -> Vec<ProcessInfo> {
        let mut sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .filter(|session| session.mode == mode)
            .cloned()
            .collect();
        sessions.sort_by_key(|session| session.order);
        sessions.iter().map(|session| session.info()).collect()
    }

    fn wait(
        &self,
        id: u64,
    ) -> Result<oneshot::Receiver<Option<stark_tools::persistent_pty::ProcessExit>>, String> {
        let session = self.pipe(id)?;
        let (tx, rx) = oneshot::channel();
        if let Some(exit) = session.final_exit() {
            let _ = tx.send(Some(exit));
            return Ok(rx);
        }
        session
            .waiters
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(tx);
        // Re-check after registering so an exit racing registration is not lost.
        if let Some(exit) = session.final_exit() {
            let mut waiters = session
                .waiters
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(tx) = waiters.pop() {
                let _ = tx.send(Some(exit));
            }
        }
        Ok(rx)
    }

    fn terminate(&self, id: u64) -> Result<(), String> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&id)
            .ok_or_else(|| format!("process {id} not found"))?;
        session.terminate_process();
        Ok(())
    }

    fn shutdown_all(&self) {
        let sessions: Vec<Arc<Session>> = {
            let mut map = self
                .sessions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            map.drain().map(|(_, session)| session).collect()
        };
        for session in sessions {
            session.terminate_process();
        }
    }
}

// ---------------------------------------------------------------------------
// Listener / registration binding
// ---------------------------------------------------------------------------

struct Runtime {
    registration: Registration,
    directory: PathBuf,
    socket_path: PathBuf,
    lock_file: std::fs::File,
}

impl Runtime {
    fn bind(directory: &Path) -> Result<(Self, Listener), String> {
        if !directory.is_absolute() {
            return Err("PTY runtime directory must be an absolute path".to_string());
        }
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("failed to create PTY runtime directory: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
        }
        let lock_path = directory.join(LOCK_FILE);
        let mut lock_options = std::fs::OpenOptions::new();
        lock_options.read(true).write(true).create(true);
        let lock_file = lock_options
            .open(&lock_path)
            .map_err(|error| format!("failed to open PTY service lock: {error}"))?;
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("another stark-pty process already owns the service lock".to_string());
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("failed to lock PTY service: {error}"));
            }
        }

        let instance_id = random_hex_id();
        let socket_path = socket_path_for(directory, &instance_id)?;
        #[cfg(unix)]
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = Listener::bind(&socket_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        }
        let registration = Registration {
            instance_id: instance_id.clone(),
            pid: std::process::id(),
            protocol: PROTOCOL_VERSION,
            socket: socket_path.clone(),
            token: random_hex_id(),
            features: features(),
        };
        write_registration(directory, &registration)
            .map_err(|error| format!("failed to write PTY registration: {error}"))?;
        Ok((
            Self {
                registration,
                directory: directory.to_path_buf(),
                socket_path,
                lock_file,
            },
            listener,
        ))
    }

    fn cleanup_registration(&self) {
        if read_registration_if_ours(&self.directory, &self.registration.instance_id) {
            let _ = std::fs::remove_file(self.directory.join("service.json"));
        }
    }

    fn finish_files(self) {
        // Release the lock handle before removing the lock file/dir.
        drop(self.lock_file);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_file(self.directory.join(LOCK_FILE));
        let _ = std::fs::remove_dir(&self.directory);
    }
}

fn read_registration_if_ours(directory: &Path, instance_id: &str) -> bool {
    // Client-side helper reads with DaemonError kinds; here a plain parse is
    // enough for identity comparison.
    std::fs::read(directory.join("service.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<Registration>(&data).ok())
        .is_some_and(|current| current.instance_id == instance_id)
}

fn socket_path_for(directory: &Path, instance_id: &str) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let _ = directory;
        Ok(PathBuf::from(format!(
            "{REGISTRATION_SOCKET_PREFIX}{instance_id}"
        )))
    }
    #[cfg(unix)]
    {
        use sha2::{Digest, Sha256};
        let canonical = std::fs::canonicalize(directory)
            .map_err(|error| format!("failed to resolve PTY runtime directory: {error}"))?;
        let base = match std::env::var_os("STARK_PTY_SOCKET_DIR") {
            Some(value) if Path::new(&value).is_absolute() => PathBuf::from(value),
            Some(_) => return Err("STARK_PTY_SOCKET_DIR must be an absolute path".to_string()),
            None => PathBuf::from("/tmp"),
        };
        // SAFETY: getuid is a plain query.
        let uid = unsafe { libc::getuid() };
        let root = base.join(format!("stark-pty-{uid}"));
        std::fs::create_dir_all(&root)
            .map_err(|error| format!("failed to create PTY socket directory: {error}"))?;
        let metadata = std::fs::symlink_metadata(&root)
            .map_err(|error| format!("failed to stat PTY socket directory: {error}"))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(format!(
                "PTY socket directory is not a real directory: {}",
                root.display()
            ));
        }
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if metadata.uid() != uid {
                return Err(format!(
                    "PTY socket directory {} is owned by uid {}, expected {uid}",
                    root.display(),
                    metadata.uid()
                ));
            }
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
        let name: String = digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(root.join(format!("{name}.sock")))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (directory, instance_id);
        Err("persistent PTY transport is not implemented on this platform".to_string())
    }
}

enum Listener {
    #[cfg(windows)]
    Windows(PathBuf),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    #[cfg(not(any(windows, unix)))]
    Unsupported,
}

impl Listener {
    fn bind(socket: &Path) -> Result<Self, String> {
        #[cfg(windows)]
        {
            // Validate by creating the first instance now (fail closed on a
            // name someone else owns); the accept loop creates a fresh
            // instance per connection.
            let _probe = tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                .create(socket)
                .map_err(|error| format!("failed to bind named pipe: {error}"))?;
            Ok(Self::Windows(socket.to_path_buf()))
        }
        #[cfg(unix)]
        {
            tokio::net::UnixListener::bind(socket)
                .map(Self::Unix)
                .map_err(|error| format!("failed to bind PTY socket: {error}"))
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = socket;
            Err("persistent PTY transport is not implemented on this platform".to_string())
        }
    }

    /// Waits for the next connection, polling ownership deadlines every
    /// 250 ms. `Ok(None)` means the daemon should stop.
    async fn next_connection(&mut self, control: &Control) -> Result<Option<ServerStream>, String> {
        #[cfg(windows)]
        {
            let Self::Windows(socket) = self;
            let server = tokio::net::windows::named_pipe::ServerOptions::new()
                .create(socket)
                .map_err(|error| format!("failed to create named pipe instance: {error}"))?;
            loop {
                if control.tick() {
                    return Ok(None);
                }
                match tokio::time::timeout(Duration::from_millis(250), server.connect()).await {
                    Ok(Ok(())) => return Ok(Some(server)),
                    Ok(Err(error)) => return Err(format!("named pipe connect failed: {error}")),
                    Err(_) => {}
                }
            }
        }
        #[cfg(unix)]
        {
            let Self::Unix(listener) = self else {
                return Ok(None);
            };
            loop {
                if control.tick() {
                    return Ok(None);
                }
                match tokio::time::timeout(Duration::from_millis(250), listener.accept()).await {
                    Ok(Ok((stream, _))) => return Ok(Some(stream)),
                    Ok(Err(error)) => {
                        return Err(format!("failed to accept PTY connection: {error}"));
                    }
                    Err(_) => {}
                }
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = control;
            Ok(None)
        }
    }
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

struct DaemonConfig {
    acquire_timeout: Duration,
    handoff_timeout: Duration,
    handoff_ticket_hint: Option<String>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            acquire_timeout: ACQUIRE_TIMEOUT,
            handoff_timeout: HANDOFF_TIMEOUT,
            handoff_ticket_hint: None,
        }
    }
}

async fn serve(
    runtime: Runtime,
    mut listener: Listener,
    control: Arc<Control>,
    config: DaemonConfig,
) -> Result<(), String> {
    if config.handoff_ticket_hint.is_some() {
        eprintln!(
            "stark-pty: handoff ticket supplied at spawn is ignored by the daemon; \
             adoption happens when the replacement server claims this daemon via `own`"
        );
    }
    let registration = runtime.registration.clone();
    let service = Arc::new(TerminalService::new());
    let mut handlers = tokio::task::JoinSet::<()>::new();

    let accept_result = loop {
        if control.tick() {
            break Ok(());
        }
        match listener.next_connection(&control).await {
            Ok(Some(stream)) => {
                let service = Arc::clone(&service);
                let control = Arc::clone(&control);
                let registration = registration.clone();
                handlers.spawn(async move {
                    if let Err(error) =
                        handle_connection(stream, &service, &registration, &control).await
                    {
                        eprintln!("stark-pty request failed: {error}");
                    }
                });
            }
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };

    // Stop accepting, cancel remaining handlers, terminate children, then
    // remove registration while the listener (Windows pipe namespace) is
    // still held, and only then release lock/files.
    handlers.abort_all();
    while handlers.join_next().await.is_some() {}
    service.shutdown_all();
    runtime.cleanup_registration();
    drop(listener);
    runtime.finish_files();
    accept_result
}

async fn send_response<S>(stream: &mut S, response: &Response) -> Result<(), String>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    write_frame(stream, response)
        .await
        .map_err(|error| error.to_string())
}

async fn handle_connection(
    mut stream: ServerStream,
    service: &TerminalService,
    registration: &Registration,
    control: &Control,
) -> Result<(), String> {
    let parsed: ParsedEnvelope = match read_envelope(&mut stream).await {
        Ok(parsed) => parsed,
        Err(_) => return Ok(()),
    };
    if parsed.token != registration.token {
        let _ = send_response(
            &mut stream,
            &Response::Error {
                message: "authentication failed".to_string(),
            },
        )
        .await;
        return Ok(());
    }
    let request = match parsed.request {
        Ok(request) => request,
        Err(message) => {
            let _ = send_response(&mut stream, &Response::Error { message }).await;
            return Ok(());
        }
    };
    match request {
        Request::Own {
            instance_id,
            ticket,
        } => {
            let claim = if instance_id != registration.instance_id {
                Err("daemon instance_id mismatch".to_string())
            } else if control.stopping() {
                Err("daemon is stopping".to_string())
            } else {
                control.claim(ticket.as_deref())
            };
            let generation = match claim {
                Ok(generation) => generation,
                Err(message) => {
                    let _ = send_response(&mut stream, &Response::Error { message }).await;
                    return Ok(());
                }
            };
            let result = owner_connection(&mut stream, registration, control, generation).await;
            control.disconnect(generation);
            result
        }
        Request::Wait { id } => wait_for_exit(stream, service, control, id).await,
        Request::Subscribe {
            id,
            offset,
            attachment_id,
            role,
            takeover,
        } => {
            stream_subscription(
                stream,
                service,
                control,
                id,
                offset,
                &attachment_id,
                role,
                takeover,
            )
            .await
        }
        other => {
            let stopping = matches!(other, Request::Shutdown);
            let response = dispatch(other, service, registration);
            let result = send_response(&mut stream, &response).await;
            if stopping {
                control.request_stop();
            }
            result
        }
    }
}

async fn owner_connection<S>(
    stream: &mut S,
    registration: &Registration,
    control: &Control,
    generation: u64,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    send_response(stream, &Response::Owned).await?;
    loop {
        if control.stopping() {
            return Ok(());
        }
        let parsed: ParsedEnvelope = match read_envelope(stream).await {
            Ok(parsed) => parsed,
            Err(_) => return Ok(()),
        };
        if !control.is_owner(generation)? {
            let _ = send_response(
                stream,
                &Response::Error {
                    message: "owner connection has been superseded".to_string(),
                },
            )
            .await;
            return Ok(());
        }
        let stopping =
            parsed.token == registration.token && matches!(parsed.request, Ok(Request::Shutdown));
        let response = if parsed.token != registration.token {
            Response::Error {
                message: "authentication failed".to_string(),
            }
        } else {
            match parsed.request {
                Err(message) => Response::Error { message },
                Ok(Request::PrepareHandoff) => match control.prepare(generation) {
                    Ok(handoff) => Response::Handoff {
                        ticket: handoff.ticket,
                        expires_at: handoff.expires_at,
                    },
                    Err(message) => Response::Error { message },
                },
                Ok(Request::Shutdown) => Response::Ok,
                Ok(_) => Response::Error {
                    message: "owner connection only accepts prepare_handoff or shutdown"
                        .to_string(),
                },
            }
        };
        let result = send_response(stream, &response).await;
        if stopping && control.is_owner(generation).unwrap_or(false) {
            control.request_stop();
        }
        result?;
        if stopping {
            return Ok(());
        }
    }
}

fn split_stream<S>(stream: S) -> (tokio::io::ReadHalf<S>, tokio::io::WriteHalf<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::io::split(stream)
}

async fn wait_for_exit(
    stream: ServerStream,
    service: &TerminalService,
    control: &Control,
    id: u64,
) -> Result<(), String> {
    let mut exit_rx = match service.wait(id) {
        Ok(rx) => rx,
        Err(message) => {
            let (mut reader, mut writer) = split_stream(stream);
            let _ = send_response(&mut writer, &Response::Error { message }).await;
            let _ = reader.read(&mut [0_u8; 1]).await;
            return Ok(());
        }
    };
    let (mut reader, mut writer) = split_stream(stream);
    // Disconnect monitor: any read activity/EOF on the otherwise idle
    // subscription direction means the client went away.
    let (disconnect_tx, mut disconnect_rx) = oneshot::channel::<()>();
    let monitor = tokio::spawn(async move {
        let mut byte = [0_u8; 1];
        let _ = reader.read(&mut byte).await;
        let _ = disconnect_tx.send(());
    });
    let mut response: Option<Response> = None;
    loop {
        tokio::select! {
            biased;
            result = &mut exit_rx => {
                response = Some(match result {
                    Ok(Some(exit)) => Response::Exited {
                        exit_code: exit.exit_code,
                        signal: exit.signal,
                        final_offset: exit.final_offset,
                        output_lines: exit.output_lines,
                        output_error: exit.output_error,
                        exited_at: exit.exited_at,
                    },
                    _ if control.stopping() => break,
                    _ => Response::Error { message: "terminated".to_string() },
                });
                break;
            }
            _ = &mut disconnect_rx => break,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                if control.stopping() {
                    break;
                }
            }
        }
    }
    if let Some(response) = &response {
        let _ = send_response(&mut writer, response).await;
    }
    monitor.abort();
    let _ = writer.flush().await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_subscription(
    stream: ServerStream,
    service: &TerminalService,
    control: &Control,
    id: u64,
    offset: u64,
    attachment_id: &str,
    role: AttachmentRole,
    takeover: bool,
) -> Result<(), String> {
    let session = match service.handle(id) {
        Ok(session) => session,
        Err(message) => {
            let mut stream = stream;
            let _ = send_response(&mut stream, &Response::Error { message }).await;
            return Ok(());
        }
    };
    let attached = match session.attach(offset, attachment_id, role, takeover) {
        Ok(attached) => attached,
        Err(message) => {
            let mut stream = stream;
            let _ = send_response(&mut stream, &Response::Error { message }).await;
            return Ok(());
        }
    };
    let (mut reader, mut writer) = split_stream(stream);
    let attached_frame = Response::Attached {
        process: session.info(),
        role,
        generation: attached.generation,
        requested_offset: attached.replay.requested_offset,
        available_offset: attached.replay.available_offset,
        end_offset: attached.replay.end_offset,
        truncated: attached.replay.truncated,
        replay_base64: base64::engine::general_purpose::STANDARD.encode(&attached.replay.bytes),
    };
    if send_response(&mut writer, &attached_frame).await.is_err() {
        session.detach(attachment_id, attached.token);
        return Ok(());
    }
    let (disconnect_tx, mut disconnect_rx) = oneshot::channel::<()>();
    let monitor = tokio::spawn(async move {
        let mut byte = [0_u8; 1];
        let _ = reader.read(&mut byte).await;
        let _ = disconnect_tx.send(());
    });
    let mut events = attached.events;
    loop {
        if control.stopping() {
            break;
        }
        tokio::select! {
            biased;
            _ = &mut disconnect_rx => break,
            event = events.recv() => {
                let Some(event) = event else { break };
                let done = matches!(event, StreamEvent::Exited(_));
                let write_result = match event {
                    StreamEvent::Output { start, end, data } => {
                        write_output_frame(&mut writer, start, end, &data)
                            .await
                            .map_err(|error| error.to_string())
                    }
                    StreamEvent::Resized { cols, rows, generation, checkpoint } => {
                        send_response(&mut writer, &Response::Resized {
                            cols,
                            rows,
                            generation,
                            checkpoint_base64: base64::engine::general_purpose::STANDARD.encode(checkpoint),
                        }).await
                    }
                    StreamEvent::Exited(exit) => {
                        send_response(&mut writer, &Response::Exited {
                            exit_code: exit.exit_code,
                            signal: exit.signal,
                            final_offset: exit.final_offset,
                            output_lines: exit.output_lines,
                            output_error: exit.output_error,
                            exited_at: exit.exited_at,
                        }).await
                    }
                    StreamEvent::ControllerChanged { attachment_id, generation } => {
                        send_response(&mut writer, &Response::ControllerChanged { attachment_id, generation }).await
                    }
                    StreamEvent::TitleChanged { title } => {
                        send_response(&mut writer, &Response::TitleChanged { title }).await
                    }
                    StreamEvent::ForegroundProcessChanged { process } => {
                        send_response(&mut writer, &Response::ForegroundProcessChanged { process }).await
                    }
                };
                if write_result.is_err() || done {
                    break;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
    monitor.abort();
    let _ = writer.flush().await;
    session.detach(attachment_id, attached.token);
    Ok(())
}

fn dispatch(request: Request, service: &TerminalService, registration: &Registration) -> Response {
    fn err(message: String) -> Response {
        Response::Error { message }
    }
    match request {
        Request::Ping => Response::Pong {
            instance_id: registration.instance_id.clone(),
            pid: registration.pid,
            protocol: registration.protocol,
            features: registration.features.clone(),
        },
        Request::CreatePty {
            program,
            args,
            cwd,
            env,
            group_id,
            title,
            cols,
            rows,
        } => match service.create_pty(program, args, cwd, env, group_id, title, cols, rows) {
            Ok(process) => Response::Created { process },
            Err(message) => err(message),
        },
        Request::CreatePipe {
            program,
            args,
            cwd,
            env,
            group_id,
            output_path,
            metadata,
        } => match service.create_pipe(program, args, cwd, env, group_id, output_path, metadata) {
            Ok(process) => Response::Created { process },
            Err(message) => err(message),
        },
        Request::List { mode } => Response::Processes {
            processes: service.list(mode),
        },
        Request::Get { id } => match service.handle(id) {
            Ok(session) => Response::Process {
                process: session.info(),
            },
            Err(message) => err(message),
        },
        Request::Signal { id, signal } => match service.pipe(id) {
            Ok(session) => match session.signal_pipe_process(signal) {
                Ok(()) => Response::Ok,
                Err(message) => err(message),
            },
            Err(message) => err(message),
        },
        Request::SetMetadata { id, metadata } => match service.pipe(id) {
            Ok(session) => match validate_metadata(&metadata) {
                Ok(()) => {
                    session.lock_state().pipe_metadata = metadata;
                    Response::Ok
                }
                Err(message) => err(message),
            },
            Err(message) => err(message),
        },
        Request::Write {
            id,
            attachment_id,
            data_base64,
        } => {
            let bytes = match base64_decode(&data_base64) {
                Ok(bytes) => bytes,
                Err(error) => return err(format!("invalid input base64: {error}")),
            };
            if bytes.len() > stark_tools::persistent_pty::MAX_INPUT_BYTES {
                return err(format!(
                    "input exceeds {} byte limit",
                    stark_tools::persistent_pty::MAX_INPUT_BYTES
                ));
            }
            match service.pty(id).and_then(|session| {
                session
                    .authorize(attachment_id.as_deref())
                    .and_then(|()| session.write_pty(&bytes))
            }) {
                Ok(()) => Response::Ok,
                Err(message) => err(message),
            }
        }
        Request::Resize {
            id,
            attachment_id,
            cols,
            rows,
        } => match service.pty(id).and_then(|session| {
            validate_size(cols, rows)
                .and_then(|()| session.authorize(attachment_id.as_deref()))
                .and_then(|()| session.resize_pty(cols, rows))
                .map(|()| {
                    let generation = session.lock_subs().generation;
                    let checkpoint = session.checkpoint_bytes();
                    session.broadcast(StreamEvent::Resized {
                        cols,
                        rows,
                        generation,
                        checkpoint,
                    });
                })
        }) {
            Ok(()) => Response::Ok,
            Err(message) => err(message),
        },
        Request::Control {
            id,
            attachment_id,
            cols,
            rows,
        } => match control_session(service, id, &attachment_id, cols, rows, None) {
            Ok(()) => Response::Ok,
            Err(message) => err(message),
        },
        Request::Input {
            id,
            attachment_id,
            cols,
            rows,
            data_base64,
        } => {
            let bytes = match base64_decode(&data_base64) {
                Ok(bytes) => bytes,
                Err(error) => return err(format!("invalid input base64: {error}")),
            };
            if bytes.len() > stark_tools::persistent_pty::MAX_INPUT_BYTES {
                return err(format!(
                    "input exceeds {} byte limit",
                    stark_tools::persistent_pty::MAX_INPUT_BYTES
                ));
            }
            match control_session(service, id, &attachment_id, cols, rows, Some(bytes)) {
                Ok(()) => Response::Ok,
                Err(message) => err(message),
            }
        }
        Request::Snapshot { id } => match service.pty(id).and_then(|session| {
            session.snapshot().map(
                |(text, checkpoint, cursor_x, cursor_y)| Response::Snapshot {
                    process: session.info(),
                    text,
                    checkpoint_base64: base64::engine::general_purpose::STANDARD.encode(checkpoint),
                    cursor_x,
                    cursor_y,
                },
            )
        }) {
            Ok(response) => response,
            Err(message) => err(message),
        },
        Request::ReadRows { id, rows } => match service.pty(id).and_then(|session| {
            session
                .read_rows(rows)
                .map(|(lines, cursor_x, cursor_y)| Response::Rows {
                    process: session.info(),
                    lines,
                    cursor_x,
                    cursor_y,
                })
        }) {
            Ok(response) => response,
            Err(message) => err(message),
        },
        Request::Rename { id, title } => match service.pty(id) {
            Ok(session) => {
                let changed = {
                    let mut state = session.lock_state();
                    let before = Session::effective_title(&state);
                    state.user_title = title.filter(|t| !t.is_empty());
                    let after = Session::effective_title(&state);
                    (before != after).then_some(after)
                };
                if let Some(title) = changed {
                    session.broadcast(StreamEvent::TitleChanged { title });
                }
                Response::Ok
            }
            Err(message) => err(message),
        },
        Request::Replay { id, offset } => match service.handle(id) {
            Ok(session) => {
                let replay = session
                    .buffer
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .read_from(offset);
                match replay {
                    Ok(replay) => Response::Replay {
                        requested_offset: replay.requested_offset,
                        available_offset: replay.available_offset,
                        end_offset: replay.end_offset,
                        truncated: replay.truncated,
                        data_base64: base64::engine::general_purpose::STANDARD.encode(replay.bytes),
                    },
                    Err(message) => err(message),
                }
            }
            Err(message) => err(message),
        },
        Request::Subscribe { .. } | Request::Wait { .. } => {
            err("streaming requests are handled before dispatch".to_string())
        }
        Request::Terminate { id } => match service.terminate(id) {
            Ok(()) => Response::Ok,
            Err(message) => err(message),
        },
        Request::Shutdown => Response::Ok,
        Request::Own { .. } => err("ownership is handled before dispatch".to_string()),
        Request::PrepareHandoff => err("handoff requires the owner connection".to_string()),
    }
}

fn control_session(
    service: &TerminalService,
    id: u64,
    attachment_id: &str,
    cols: u16,
    rows: u16,
    bytes: Option<Vec<u8>>,
) -> Result<(), String> {
    validate_size(cols, rows)?;
    let session = service.pty(id)?;
    let mut controller_changed: Option<u64> = None;
    {
        let mut subs = session.lock_subs();
        if !subs.subscribers.contains_key(attachment_id) {
            return Err(format!("attachment {attachment_id} is not subscribed"));
        }
        if subs.controller.as_deref() != Some(attachment_id) {
            if let Some(current) = subs.controller.clone()
                && let Some(subscriber) = subs.subscribers.get_mut(&current)
            {
                subscriber.role = AttachmentRole::Observer;
            }
            subs.generation = subs.generation.saturating_add(1);
            subs.controller = Some(attachment_id.to_string());
            let generation = subs.generation;
            if let Some(subscriber) = subs.subscribers.get_mut(attachment_id) {
                subscriber.role = AttachmentRole::Controller;
                subscriber.last_control = generation;
            }
            controller_changed = Some(subs.generation);
        }
    }
    if let Some(generation) = controller_changed {
        session.broadcast(StreamEvent::ControllerChanged {
            attachment_id: Some(attachment_id.to_string()),
            generation,
        });
    }
    let changed = {
        let state = session.lock_state();
        state.cols != cols || state.rows != rows
    };
    if changed {
        session.resize_pty(cols, rows)?;
        let generation = session.lock_subs().generation;
        let checkpoint = session.checkpoint_bytes();
        session.broadcast(StreamEvent::Resized {
            cols,
            rows,
            generation,
            checkpoint,
        });
    }
    if let Some(bytes) = bytes {
        session.write_pty(&bytes)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point (`stark-server pty-daemon ...`)
// ---------------------------------------------------------------------------

struct DaemonArgs {
    runtime_root: PathBuf,
    name: String,
    handoff_ticket: Option<String>,
}

fn default_runtime_root() -> PathBuf {
    if let Ok(value) = std::env::var("STARK_PTY_RUNTIME_DIR")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value.trim());
    }
    if let Ok(value) = std::env::var("STARK_HARNESS_ROOT")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value.trim()).join(".deep_agents").join("pty");
    }
    std::env::temp_dir().join("stark-pty")
}

fn parse_daemon_args(args: &[String]) -> Result<DaemonArgs, String> {
    let mut runtime_root: Option<PathBuf> = None;
    let mut name: Option<String> = None;
    let mut handoff_ticket: Option<String> = None;
    // Accept `--flag value`, `--flag=value`, the `pty-daemon` subcommand
    // token, and a leading program-name token if the caller passes the
    // whole argv.
    let mut expanded: Vec<String> = Vec::with_capacity(args.len());
    for arg in args {
        if let Some((flag, value)) = arg.split_once('=')
            && flag.starts_with("--")
        {
            expanded.push(flag.to_string());
            expanded.push(value.to_string());
        } else {
            expanded.push(arg.clone());
        }
    }
    let mut iter = expanded.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "pty-daemon" | "daemon" => {}
            "--runtime-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--runtime-dir needs a value".to_string())?;
                runtime_root = Some(PathBuf::from(value));
            }
            "--name" => {
                name = Some(
                    iter.next()
                        .ok_or_else(|| "--name needs a value".to_string())?
                        .clone(),
                );
            }
            "--handoff-ticket" => {
                handoff_ticket = Some(
                    iter.next()
                        .ok_or_else(|| "--handoff-ticket needs a value".to_string())?
                        .clone(),
                );
            }
            "--help" | "-h" => {
                return Err(
                    "usage: stark-server pty-daemon --runtime-dir DIR --name NAME [--handoff-ticket TICKET]"
                        .to_string(),
                );
            }
            other if !other.starts_with('-') => {
                // Program name / subcommand token.
            }
            other => return Err(format!("unknown pty-daemon argument {other:?}")),
        }
    }
    let name = name.ok_or_else(|| "--name is required".to_string())?;
    if !valid_runtime_name(&name) {
        return Err(format!(
            "invalid runtime name {name:?}; use letters, digits, '.', '_', or '-'"
        ));
    }
    let root = runtime_root.unwrap_or_else(default_runtime_root);
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()
            .map_err(|error| error.to_string())?
            .join(root)
    };
    if handoff_ticket.is_none()
        && let Ok(value) = std::env::var("STARK_PTY_HANDOFF_TICKET")
        && !value.trim().is_empty()
    {
        handoff_ticket = Some(value.trim().to_string());
    }
    Ok(DaemonArgs {
        runtime_root: root,
        name,
        handoff_ticket,
    })
}

/// Runs the detached daemon. `args` are the process arguments after (or
/// including) the `pty-daemon` subcommand token; `--runtime-dir DIR` and
/// `--name NAME` mirror upstream's spawn shape. Returns a process exit code.
pub fn daemon_main(args: &[String]) -> i32 {
    let parsed = match parse_daemon_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("stark-pty: {message}");
            return 2;
        }
    };
    let directory = parsed.runtime_root.join(&parsed.name);
    let config = DaemonConfig {
        handoff_ticket_hint: parsed.handoff_ticket.clone(),
        ..DaemonConfig::default()
    };
    // Run the serve loop on a dedicated thread with its own runtime:
    // callers may invoke `daemon_main` from inside an existing async
    // (`#[tokio::main]`) entry point, where `block_on` on the calling
    // thread would panic ("Cannot start a runtime from within a runtime").
    let worker = std::thread::Builder::new()
        .name("stark-pty-daemon".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("stark-pty: failed to build runtime: {error}");
                    return 1;
                }
            };
            match runtime.block_on(run_daemon_at(directory, config)) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("stark-pty: {error}");
                    1
                }
            }
        });
    match worker {
        Ok(worker) => match worker.join() {
            Ok(code) => code,
            Err(_) => {
                eprintln!("stark-pty: daemon thread panicked");
                1
            }
        },
        Err(error) => {
            eprintln!("stark-pty: failed to spawn daemon thread: {error}");
            1
        }
    }
}

async fn run_daemon_at(directory: PathBuf, config: DaemonConfig) -> Result<(), String> {
    let (runtime, listener) = Runtime::bind(&directory)?;
    let control = Arc::new(Control::new(config.acquire_timeout, config.handoff_timeout));
    serve(runtime, listener, control, config).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use stark_tools::persistent_pty::{
        ClientAttachment, CreatePipeInput, Envelope, PersistentOptions, PersistentPtyService,
        connect_stream, encode_framed_input, parse_pty_id, read_frame, write_frame,
    };

    fn test_config() -> DaemonConfig {
        DaemonConfig {
            acquire_timeout: Duration::from_secs(30),
            handoff_timeout: Duration::from_secs(120),
            handoff_ticket_hint: None,
        }
    }

    /// Spawns an in-process daemon task on a fresh instance dir. Returns
    /// `None` (skip) when the local socket/pipe transport is unavailable,
    /// per the task's graceful-skip requirement.
    async fn spawn_test_daemon(
        root: &Path,
        name: &str,
    ) -> Option<(tokio::task::JoinHandle<Result<(), String>>, PathBuf)> {
        let directory = root.join(name);
        let config = test_config();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let daemon_directory = directory.clone();
        let handle = tokio::spawn(async move {
            let result = run_daemon_at(daemon_directory, config).await;
            flag.store(true, Ordering::Release);
            result
        });
        let service_json = directory.join("service.json");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if service_json.exists() {
                return Some((handle, directory));
            }
            if finished.load(Ordering::Acquire) {
                eprintln!("stark-pty test daemon exited during bind; skipping");
                return None;
            }
            if Instant::now() >= deadline {
                eprintln!("stark-pty test daemon did not register; skipping");
                handle.abort();
                return None;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn test_service(root: &Path, name: &str) -> PersistentPtyService {
        PersistentPtyService::with_options(PersistentOptions {
            root: root.to_path_buf(),
            binary: None,
            instance_id: Some(name.to_string()),
            handoff: None,
        })
    }

    #[cfg(windows)]
    fn shell_program() -> (String, Vec<String>, Vec<u8>) {
        (
            "cmd.exe".to_string(),
            Vec::new(),
            b"echo persistent-hello-stark\r\n".to_vec(),
        )
    }

    #[cfg(unix)]
    fn shell_program() -> (String, Vec<String>, Vec<u8>) {
        (
            "/bin/sh".to_string(),
            Vec::new(),
            b"echo persistent-hello-stark\n".to_vec(),
        )
    }

    #[tokio::test]
    async fn daemon_args_parse_upstream_spawn_shape() {
        let runtime = std::env::temp_dir().join("stark-pty-test-runtime");
        let parsed = parse_daemon_args(&[
            "pty-daemon".into(),
            "--runtime-dir".into(),
            runtime.to_string_lossy().into_owned(),
            "--name".into(),
            "instance-1".into(),
        ])
        .unwrap();
        assert_eq!(parsed.name, "instance-1");
        assert_eq!(parsed.runtime_root, runtime);
        assert!(parse_daemon_args(&["--runtime-dir".into(), "/tmp/r".into()]).is_err());
        assert!(
            parse_daemon_args(&[
                "--name".into(),
                "../escape".into(),
                "--runtime-dir".into(),
                "/tmp/r".into()
            ])
            .is_err()
        );
    }

    #[test]
    fn ownership_handoff_lifecycle() {
        let now = Instant::now();
        let mut ownership = Ownership::new(Duration::from_secs(5), Duration::from_secs(120), now);
        let generation = ownership.claim(None, now).unwrap();
        assert!(ownership.claim(None, now).is_err());
        let handoff = ownership.prepare(generation, now, 1000).unwrap();
        assert_eq!(handoff.expires_at, 121_000);
        ownership.disconnect(generation, now);
        assert!(ownership.claim(Some("wrong"), now).is_err());
        let successor = ownership.claim(Some(&handoff.ticket), now).unwrap();
        assert!(!ownership.is_owner(generation));
        assert!(ownership.is_owner(successor));
        ownership.disconnect(successor, now);
        assert!(ownership.tick(now));
    }

    #[tokio::test]
    async fn daemon_pty_lifecycle_over_local_socket() {
        if std::env::var("STARK_SKIP_PTY_DAEMON_TEST").is_ok() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = format!("test-{}", random_hex_id());
        let Some((daemon, _directory)) = spawn_test_daemon(root.path(), &name).await else {
            return;
        };
        let service = test_service(root.path(), &name);
        // Discovery + ownership claim against the pre-spawned daemon.
        let registration = match service.ping().await {
            Ok(registration) => registration,
            Err(error) => {
                eprintln!("discovery unavailable, skipping: {error}");
                daemon.abort();
                return;
            }
        };
        assert_eq!(registration.protocol, PROTOCOL_VERSION);

        // Authentication: a wrong token is answered before any dispatch.
        {
            let mut stream = connect_stream(&registration.socket).await.unwrap();
            write_frame(
                &mut stream,
                &Envelope {
                    token: "wrong".into(),
                    request: Request::Ping,
                },
            )
            .await
            .unwrap();
            let response: Response = read_frame(&mut stream).await.unwrap();
            assert_eq!(
                response,
                Response::Error {
                    message: "authentication failed".to_string()
                }
            );
        }

        let (program, args, input_bytes) = shell_program();
        let created = service
            .create(
                "test-session",
                stark_tools::persistent_pty::CreatePtyInput {
                    command: Some(program),
                    args,
                    cwd: Some(root.path().to_path_buf()),
                    title: "Test Terminal".to_string(),
                    env: HashMap::new(),
                    cols: Some(80),
                    rows: Some(24),
                },
            )
            .await
            .expect("create pty");
        assert!(created.id.starts_with("pty_persistent_"), "{}", created.id);
        assert_eq!(created.session_id, "test-session");
        assert_eq!(created.status, "running");

        // Attach as controller, then drive input through framed input.
        let attachment_id = format!("test-attach-{}", random_hex_id());
        let mut attachment: ClientAttachment = service
            .attach(
                &created.id,
                stark_tools::persistent_pty::AttachInput {
                    cursor: 0,
                    attachment_id: attachment_id.clone(),
                    role: AttachmentRole::Controller,
                    takeover: false,
                },
            )
            .await
            .expect("attach controller");
        assert_eq!(attachment.role, AttachmentRole::Controller);

        let framed = encode_framed_input(1, 80, 24, &input_bytes);
        let (kind, cols, rows, data) =
            stark_tools::persistent_pty::parse_framed_input(&framed).expect("framed input parses");
        assert_eq!(kind, 1);
        service
            .input(&created.id, &attachment_id, cols, rows, data)
            .await
            .expect("framed input");

        // Poll the snapshot until the shell echoes the marker, and observe
        // the live event stream delivering output too.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_live_output = false;
        loop {
            let snapshot = service.snapshot(&created.id).await.expect("snapshot");
            if snapshot.text.contains("persistent-hello-stark")
                || String::from_utf8_lossy(&snapshot.checkpoint).contains("persistent-hello-stark")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PTY output; last snapshot: {}",
                snapshot.text
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(200), attachment.events.recv()).await
        {
            if let StreamEvent::Output { data, .. } = event
                && String::from_utf8_lossy(&data).contains("persistent-hello-stark")
            {
                saw_live_output = true;
            }
        }
        assert!(
            saw_live_output,
            "expected live output event containing the marker"
        );

        // Subscribe replay from offset 0 replays retained output.
        let mut replay_attachment: ClientAttachment = service
            .attach(
                &created.id,
                stark_tools::persistent_pty::AttachInput {
                    cursor: 0,
                    attachment_id: format!("test-observer-{}", random_hex_id()),
                    role: AttachmentRole::Observer,
                    takeover: false,
                },
            )
            .await
            .expect("attach observer");
        assert!(
            String::from_utf8_lossy(&replay_attachment.replay.bytes)
                .contains("persistent-hello-stark"),
            "replay missing marker: {:?}",
            String::from_utf8_lossy(&replay_attachment.replay.bytes)
        );
        replay_attachment.detach();

        // read_rows via the session's current terminal.
        let read = service
            .read("test-session", Some(24))
            .await
            .expect("read rows")
            .expect("current terminal set by controller attach");
        assert!(
            read.text.contains("persistent-hello-stark"),
            "read text: {}",
            read.text
        );

        // Rename round-trips through user_title.
        let renamed = service
            .rename(&created.id, Some("Renamed Terminal"))
            .await
            .expect("rename");
        assert_eq!(renamed.title, "Renamed Terminal");
        assert_eq!(renamed.user_title.as_deref(), Some("Renamed Terminal"));

        attachment.detach();

        service.remove(&created.id).await.expect("remove");
        assert!(
            service.get(&created.id).await.is_err(),
            "removed terminal must be gone"
        );
        assert!(parse_pty_id(&created.id).is_some());

        service.shutdown().await.expect("shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    }

    #[tokio::test]
    async fn daemon_main_entry_point_serves_and_stops() {
        // Exercises the exact `daemon_main` the `pty-daemon` subcommand will
        // dispatch to, on its own runtime in a blocking thread.
        if std::env::var("STARK_SKIP_PTY_DAEMON_TEST").is_ok() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = format!("main-{}", random_hex_id());
        let args = vec![
            "pty-daemon".to_string(),
            "--runtime-dir".to_string(),
            root.path().to_string_lossy().into_owned(),
            "--name".to_string(),
            name.clone(),
        ];
        let thread = std::thread::spawn(move || daemon_main(&args));
        let service_json = root.path().join(&name).join("service.json");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !service_json.exists() {
            assert!(Instant::now() < deadline, "daemon_main did not register");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let service = test_service(root.path(), &name);
        service.ping().await.expect("daemon_main discovery");
        service.shutdown().await.expect("daemon_main shutdown");
        let code = tokio::task::spawn_blocking(move || thread.join().expect("join daemon_main"))
            .await
            .expect("join task");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn service_spawns_detached_binary_daemon() {
        // Production path: the client service spawns the real
        // `stark-server pty-daemon` binary detached and claims it.
        if std::env::var("STARK_SKIP_PTY_DAEMON_TEST").is_ok() {
            return;
        }
        let exe_name = if cfg!(windows) {
            "stark-server.exe"
        } else {
            "stark-server"
        };
        let Some(server_exe) = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.parent()
                    .and_then(|deps| deps.parent())
                    .map(|dir| dir.join(exe_name))
            })
            .filter(|exe| exe.is_file())
        else {
            eprintln!("stark-server binary not built next to the test harness; skipping");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let service = PersistentPtyService::with_options(PersistentOptions {
            root: root.path().to_path_buf(),
            binary: Some(server_exe),
            instance_id: None,
            handoff: None,
        });
        let output_path = root.path().join("spawn.out");
        let (program, args) = pipe_echo_program();
        let record = service
            .create_pipe(CreatePipeInput {
                program,
                args,
                cwd: root.path().to_path_buf(),
                env: [(
                    "PATH".to_string(),
                    std::env::var("PATH").unwrap_or_default(),
                )]
                .into_iter()
                .collect(),
                group_id: "spawn-test".to_string(),
                output_path: output_path.clone(),
                metadata: serde_json::json!({}).as_object().unwrap().clone(),
            })
            .await
            .expect("create pipe via spawned daemon");
        let exit = service.wait_pipe(record.id).await.expect("wait pipe");
        assert_eq!(exit.exit_code, Some(0));
        assert!(
            std::fs::read_to_string(&output_path)
                .unwrap_or_default()
                .contains("pipe-hello-stark")
        );
        service.shutdown().await.expect("shutdown spawned daemon");
    }

    #[tokio::test]
    async fn daemon_pipe_lifecycle() {
        if std::env::var("STARK_SKIP_PTY_DAEMON_TEST").is_ok() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = format!("test-{}", random_hex_id());
        let Some((daemon, _directory)) = spawn_test_daemon(root.path(), &name).await else {
            return;
        };
        let service = test_service(root.path(), &name);
        if service.ping().await.is_err() {
            daemon.abort();
            return;
        }
        let output_path = root.path().join("pipe.out");
        let (program, args) = pipe_echo_program();
        let record = service
            .create_pipe(CreatePipeInput {
                program,
                args,
                cwd: root.path().to_path_buf(),
                env: [(
                    "PATH".to_string(),
                    std::env::var("PATH").unwrap_or_default(),
                )]
                .into_iter()
                .collect(),
                group_id: "test-group".to_string(),
                output_path: output_path.clone(),
                metadata: serde_json::json!({"id": "pipe-1"})
                    .as_object()
                    .unwrap()
                    .clone(),
            })
            .await
            .expect("create pipe");
        assert_eq!(record.group_id, "test-group");
        let exit = service.wait_pipe(record.id).await.expect("wait pipe");
        assert_eq!(exit.exit_code, Some(0));
        assert_eq!(exit.output_lines, 1);
        let contents = std::fs::read_to_string(&output_path).expect("output file");
        assert!(
            contents.contains("pipe-hello-stark"),
            "output file: {contents}"
        );
        service
            .terminate_pipe(record.id)
            .await
            .expect("terminate pipe");
        assert!(
            service
                .list_pipes()
                .await
                .expect("list pipes")
                .iter()
                .all(|p| p.id != record.id)
        );
        service.shutdown().await.expect("shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    }

    #[cfg(windows)]
    fn pipe_echo_program() -> (String, Vec<String>) {
        (
            "cmd.exe".to_string(),
            vec!["/C".into(), "echo pipe-hello-stark".into()],
        )
    }

    #[cfg(unix)]
    fn pipe_echo_program() -> (String, Vec<String>) {
        (
            "/bin/sh".to_string(),
            vec!["-c".into(), "printf 'pipe-hello-stark\\n'".into()],
        )
    }

    #[tokio::test]
    async fn handoff_ticket_transfers_ownership_and_fences_old_owner() {
        if std::env::var("STARK_SKIP_PTY_DAEMON_TEST").is_ok() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = format!("test-{}", random_hex_id());
        let Some((daemon, _directory)) = spawn_test_daemon(root.path(), &name).await else {
            return;
        };
        let first = test_service(root.path(), &name);
        if first.ping().await.is_err() {
            daemon.abort();
            return;
        }
        let handoff = first
            .handoff()
            .await
            .expect("prepare handoff")
            .expect("handoff present");
        assert!(!handoff.ticket.is_empty());
        assert!(first.handoff_prepared());

        // A replacement service adopts the same daemon by ticket.
        let second = PersistentPtyService::with_options(PersistentOptions {
            root: root.path().to_path_buf(),
            binary: None,
            instance_id: Some(name.clone()),
            handoff: Some(handoff),
        });
        second.ping().await.expect("adopt via handoff ticket");

        // The superseded owner can no longer prepare handoffs.
        let fenced = first.handoff().await;
        assert!(
            fenced.is_err(),
            "superseded owner must be fenced, got {fenced:?}"
        );

        // The new owner drives and stops the daemon.
        let listed = second.list_pipes().await.expect("list pipes via new owner");
        assert!(listed.is_empty());
        second.shutdown().await.expect("shutdown via new owner");
        let _ = tokio::time::timeout(Duration::from_secs(5), daemon).await;
    }
}
