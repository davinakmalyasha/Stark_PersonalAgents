//! Client-side persistent-PTY service, ported from
//! `vendor/opencode/packages/core/src/persistent-pty` (`index.ts` +
//! `daemon.ts`) and the wire protocol in
//! `vendor/opencode/packages/process-daemon/src/protocol.rs` (v9).
//!
//! The daemon is a detached `stark-server pty-daemon` process. Terminal and
//! pipe processes live in the daemon, not in this server, so they survive a
//! server restart: the next server constructs this service with the same
//! runtime root (or with a prepared [`Handoff`]) and re-discovers the daemon
//! through `<root>/<instance-dir>/service.json`. In-process state here is
//! only the owner connection, the cached registration, and the per-session
//! "current terminal" selection; all of it is rebuilt from the daemon on
//! first use. Nothing about a terminal's metadata is stored by Stark
//! itself — the daemon's `ProcessInfo` list is the registry.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/persistent-pty):
//! - No Effect/Bus layer: `added`/`removed`/`updated` bus events are not
//!   published here; callers (HTTP handlers) publish their own events from
//!   the returned [`TerminalInfo`] values.
//! - Attach events are delivered on a tokio mpsc channel instead of the
//!   upstream callback/`activate()` pump. Events are buffered by the pump,
//!   so replay-then-live ordering is preserved without an activate step.
//! - The daemon spawn binary is the current executable's `pty-daemon`
//!   subcommand (upstream spawns a separate `opencode-pty` binary);
//!   `STARK_PTY_BIN` (or an explicit option) overrides it. This matters in
//!   tests, where `current_exe` is the test binary.
//! - Handoff adoption is lazy: a [`Handoff`] given at construction is
//!   claimed on first connect instead of during construction (upstream
//!   claims during layer creation). Adoption failures abandon the old
//!   daemon and fall back to a fresh instance, exactly like upstream.
//! - No owner-close watcher thread: a stale cached registration is dropped
//!   when the daemon answers `authentication failed` (kind `registration`),
//!   which is the same signal upstream uses to forget a registration.
//! - Windows registration ACL/ownership verification and stale-runtime-dir
//!   sweeping are not implemented (daemon-side); clients verify identity by
//!   pinging and comparing instance id / pid / protocol.
//! - The daemon's `checkpoint_base64` is Stark's own term-state JSON
//!   (buffer-derived text, size, cursor, offsets), not a libghostty VT
//!   checkpoint. See `stark-server`'s `pty_daemon` module header.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{Mutex, mpsc};

pub const PROTOCOL_VERSION: u32 = 9;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const REPLAY_CAPACITY: usize = 2 * 1024 * 1024;
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_METADATA_BYTES: usize = 1024 * 1024;
const OUTPUT_FRAME_TAG: u8 = 0;
const START_TIMEOUT_SECS: u64 = 5;

// ---------------------------------------------------------------------------
// Wire types (protocol v9, field-for-field with upstream protocol.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRole {
    Controller,
    Observer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessMode {
    Pty,
    Pipe,
}

impl ProcessMode {
    pub fn is_pty(&self) -> bool {
        *self == Self::Pty
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProcessSignal {
    #[serde(rename = "SIGTERM")]
    Term,
    #[serde(rename = "SIGINT")]
    Int,
    #[serde(rename = "SIGKILL")]
    Kill,
}

impl ProcessSignal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Term => "SIGTERM",
            Self::Int => "SIGINT",
            Self::Kill => "SIGKILL",
        }
    }
}

/// Opaque JSON object a client stores with a pipe process.
pub type PipeMetadata = Map<String, Value>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum TerminalLifecycle {
    Running,
    Exited {
        exit_code: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
    },
    Failed {
        message: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtyInfo {
    pub title: String,
    pub user_title: Option<String>,
    pub foreground_process: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PipeInfo {
    pub output_path: PathBuf,
    pub output_lines: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_error: Option<String>,
    pub metadata: PipeMetadata,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub id: u64,
    pub mode: ProcessMode,
    pub pid: Option<u32>,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub group_id: String,
    pub lifecycle: TerminalLifecycle,
    pub output_head: u64,
    pub output_tail: u64,
    pub started_at: u64,
    pub exited_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty: Option<PtyInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipe: Option<PipeInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Registration {
    pub instance_id: String,
    pub pid: u32,
    pub protocol: u32,
    pub socket: PathBuf,
    pub token: String,
    pub features: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Handoff {
    pub directory: String,
    #[serde(rename = "instanceID")]
    pub instance_id: String,
    pub ticket: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub token: String,
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum Request {
    Ping,
    Own {
        instance_id: String,
        ticket: Option<String>,
    },
    PrepareHandoff,
    CreatePty {
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        env: HashMap<String, String>,
        group_id: String,
        title: String,
        cols: u16,
        rows: u16,
    },
    CreatePipe {
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        env: HashMap<String, String>,
        group_id: String,
        output_path: PathBuf,
        metadata: PipeMetadata,
    },
    List {
        mode: ProcessMode,
    },
    Get {
        id: u64,
    },
    Wait {
        id: u64,
    },
    Signal {
        id: u64,
        signal: ProcessSignal,
    },
    SetMetadata {
        id: u64,
        metadata: PipeMetadata,
    },
    Write {
        id: u64,
        attachment_id: Option<String>,
        data_base64: String,
    },
    Resize {
        id: u64,
        attachment_id: Option<String>,
        cols: u16,
        rows: u16,
    },
    Control {
        id: u64,
        attachment_id: String,
        cols: u16,
        rows: u16,
    },
    Input {
        id: u64,
        attachment_id: String,
        cols: u16,
        rows: u16,
        data_base64: String,
    },
    Snapshot {
        id: u64,
    },
    ReadRows {
        id: u64,
        rows: Option<u16>,
    },
    Rename {
        id: u64,
        title: Option<String>,
    },
    Replay {
        id: u64,
        offset: u64,
    },
    Subscribe {
        id: u64,
        offset: u64,
        attachment_id: String,
        role: AttachmentRole,
        takeover: bool,
    },
    Terminate {
        id: u64,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Response {
    Owned,
    Handoff {
        ticket: String,
        expires_at: u64,
    },
    Pong {
        instance_id: String,
        pid: u32,
        protocol: u32,
        features: Vec<String>,
    },
    Created {
        process: ProcessInfo,
    },
    Process {
        process: ProcessInfo,
    },
    Processes {
        processes: Vec<ProcessInfo>,
    },
    Ok,
    Snapshot {
        process: ProcessInfo,
        text: String,
        checkpoint_base64: String,
        cursor_x: u16,
        cursor_y: u16,
    },
    Rows {
        process: ProcessInfo,
        lines: Vec<String>,
        cursor_x: u16,
        cursor_y: u16,
    },
    Replay {
        requested_offset: u64,
        available_offset: u64,
        end_offset: u64,
        truncated: bool,
        data_base64: String,
    },
    Attached {
        process: ProcessInfo,
        role: AttachmentRole,
        generation: u64,
        requested_offset: u64,
        available_offset: u64,
        end_offset: u64,
        truncated: bool,
        replay_base64: String,
    },
    Resized {
        cols: u16,
        rows: u16,
        generation: u64,
        checkpoint_base64: String,
    },
    Exited {
        exit_code: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<String>,
        final_offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_lines: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_error: Option<String>,
        exited_at: u64,
    },
    ControllerChanged {
        attachment_id: Option<String>,
        generation: u64,
    },
    TitleChanged {
        title: String,
    },
    ForegroundProcessChanged {
        process: Option<String>,
    },
    Error {
        message: String,
    },
}

impl Response {
    pub fn type_name(&self) -> &'static str {
        match self {
            Response::Owned => "owned",
            Response::Handoff { .. } => "handoff",
            Response::Pong { .. } => "pong",
            Response::Created { .. } => "created",
            Response::Process { .. } => "process",
            Response::Processes { .. } => "processes",
            Response::Ok => "ok",
            Response::Snapshot { .. } => "snapshot",
            Response::Rows { .. } => "rows",
            Response::Replay { .. } => "replay",
            Response::Attached { .. } => "attached",
            Response::Resized { .. } => "resized",
            Response::Exited { .. } => "exited",
            Response::ControllerChanged { .. } => "controller_changed",
            Response::TitleChanged { .. } => "title_changed",
            Response::ForegroundProcessChanged { .. } => "foreground_process_changed",
            Response::Error { .. } => "error",
        }
    }
}

/// The final state of a process, as reported to `wait` callers.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessExit {
    pub exit_code: Option<u32>,
    pub signal: Option<String>,
    pub final_offset: u64,
    pub output_lines: Option<u64>,
    pub output_error: Option<String>,
    pub exited_at: u64,
}

impl From<&Response> for ProcessExit {
    fn from(response: &Response) -> Self {
        match response {
            Response::Exited {
                exit_code,
                signal,
                final_offset,
                output_lines,
                output_error,
                exited_at,
            } => ProcessExit {
                exit_code: *exit_code,
                signal: signal.clone(),
                final_offset: *final_offset,
                output_lines: *output_lines,
                output_error: output_error.clone(),
                exited_at: *exited_at,
            },
            _ => ProcessExit {
                exit_code: None,
                signal: None,
                final_offset: 0,
                output_lines: None,
                output_error: None,
                exited_at: 0,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RawReplay {
    pub requested_offset: u64,
    pub available_offset: u64,
    pub end_offset: u64,
    pub truncated: bool,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    Output {
        start: u64,
        end: u64,
        data: Vec<u8>,
    },
    Resized {
        cols: u16,
        rows: u16,
        generation: u64,
        checkpoint: Vec<u8>,
    },
    Exited(ProcessExit),
    ControllerChanged {
        attachment_id: Option<String>,
        generation: u64,
    },
    TitleChanged {
        title: String,
    },
    ForegroundProcessChanged {
        process: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SubscriptionEvent {
    Output {
        start: u64,
        end: u64,
        bytes: Vec<u8>,
    },
    Response(Box<Response>),
}

// ---------------------------------------------------------------------------
// Errors (upstream DaemonError kind taxonomy)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DaemonErrorKind {
    Connect,
    Spawn,
    Registration,
    Protocol,
    Response,
    Request,
}

impl DaemonErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Spawn => "spawn",
            Self::Registration => "registration",
            Self::Protocol => "protocol",
            Self::Response => "response",
            Self::Request => "request",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonError {
    pub kind: DaemonErrorKind,
    pub message: String,
    pub pid: Option<u32>,
}

impl DaemonError {
    pub fn new(kind: DaemonErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            pid: None,
        }
    }

    fn with_pid(kind: DaemonErrorKind, message: impl Into<String>, pid: u32) -> Self {
        Self {
            kind,
            message: message.into(),
            pid: Some(pid),
        }
    }
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}
impl std::error::Error for DaemonError {}

fn failure(kind: DaemonErrorKind, cause: impl std::fmt::Display) -> DaemonError {
    DaemonError::new(kind, cause.to_string())
}

/// The daemon's `error` reply: `authentication failed` means the cached
/// registration is stale (`registration`); anything else is a `request`
/// rejection by the daemon itself.
fn response_error(message: String) -> DaemonError {
    let kind = if message == "authentication failed" {
        DaemonErrorKind::Registration
    } else {
        DaemonErrorKind::Request
    };
    DaemonError::new(kind, message)
}

#[derive(Debug)]
pub enum PtyServiceError {
    NotFound(String),
    InvalidCwd(PathBuf, String),
    Unavailable(String),
    Request(String),
}

impl std::fmt::Display for PtyServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "PTY session not found: {id}"),
            Self::InvalidCwd(cwd, message) => {
                write!(f, "{message} (cwd: {})", cwd.display())
            }
            Self::Unavailable(message) => write!(f, "{message}"),
            Self::Request(message) => write!(f, "{message}"),
        }
    }
}
impl std::error::Error for PtyServiceError {}

pub type PtyServiceResult<T> = Result<T, PtyServiceError>;

fn unavailable(error: DaemonError) -> PtyServiceError {
    PtyServiceError::Unavailable(error.message)
}

/// Only a failure before the request was sent is safe to retry somewhere
/// else; `request`/`response` pipe failures are request errors.
fn pipe_error(error: DaemonError) -> PtyServiceError {
    match error.kind {
        DaemonErrorKind::Request | DaemonErrorKind::Response => {
            PtyServiceError::Request(error.message)
        }
        _ => PtyServiceError::Unavailable(error.message),
    }
}

// ---------------------------------------------------------------------------
// Framing: 4-byte big-endian length + JSON; binary output frames are
// [0x00][start u64BE][end u64BE][payload].
// ---------------------------------------------------------------------------

pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let payload = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(format!("frame exceeds {MAX_FRAME_BYTES} byte limit"));
    }
    let length =
        u32::try_from(payload.len()).map_err(|_| "frame length exceeds u32".to_string())?;
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
) -> std::io::Result<()> {
    let frame = encode_frame(value)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    writer.write_all(&frame).await?;
    writer.flush().await
}

pub async fn read_payload<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut length = [0_u8; 4];
    reader.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame claims {length} bytes, limit is {MAX_FRAME_BYTES}"),
        ));
    }
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

pub async fn read_frame<R: AsyncRead + Unpin, T: serde::de::DeserializeOwned>(
    reader: &mut R,
) -> std::io::Result<T> {
    let payload = read_payload(reader).await?;
    serde_json::from_slice(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))
}

pub fn encode_output_frame(start: u64, end: u64, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let payload_len = bytes
        .len()
        .checked_add(17)
        .ok_or_else(|| "output frame length overflow".to_string())?;
    if payload_len > MAX_FRAME_BYTES {
        return Err(format!("frame exceeds {MAX_FRAME_BYTES} byte limit"));
    }
    let length = u32::try_from(payload_len).map_err(|_| "frame length exceeds u32".to_string())?;
    let mut out = Vec::with_capacity(payload_len + 4);
    out.extend_from_slice(&length.to_be_bytes());
    out.push(OUTPUT_FRAME_TAG);
    out.extend_from_slice(&start.to_be_bytes());
    out.extend_from_slice(&end.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(out)
}

pub async fn write_output_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    start: u64,
    end: u64,
    bytes: &[u8],
) -> std::io::Result<()> {
    let frame = encode_output_frame(start, end, bytes)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    writer.write_all(&frame).await?;
    writer.flush().await
}

/// Parses one subscription payload (already length-unframed).
pub fn parse_subscription_payload(payload: &[u8]) -> Result<SubscriptionEvent, String> {
    if payload.first() != Some(&OUTPUT_FRAME_TAG) {
        let response: Response =
            serde_json::from_slice(payload).map_err(|error| error.to_string())?;
        return Ok(SubscriptionEvent::Response(Box::new(response)));
    }
    if payload.len() < 17 {
        return Err("invalid output frame".to_string());
    }
    let start = u64::from_be_bytes(payload[1..9].try_into().expect("fixed start offset"));
    let end = u64::from_be_bytes(payload[9..17].try_into().expect("fixed end offset"));
    Ok(SubscriptionEvent::Output {
        start,
        end,
        bytes: payload[17..].to_vec(),
    })
}

pub async fn read_subscription_event<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<SubscriptionEvent> {
    let payload = read_payload(reader).await?;
    parse_subscription_payload(&payload)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))
}

/// A parsed request envelope. `Err` only when the envelope shape itself is
/// invalid (upstream drops such connections); an unknown `op` or bad fields
/// become an `Err` message to answer with, after the token check.
pub struct ParsedEnvelope {
    pub token: String,
    pub request: Result<Request, String>,
}

pub fn parse_envelope(payload: &[u8]) -> Result<ParsedEnvelope, String> {
    #[derive(Deserialize)]
    struct RawEnvelope {
        token: String,
        request: Value,
    }
    let raw: RawEnvelope = serde_json::from_slice(payload).map_err(|error| error.to_string())?;
    let Some(op) = raw.request.get("op").and_then(Value::as_str) else {
        return Ok(ParsedEnvelope {
            token: raw.token,
            request: Err("invalid request: missing field `op`".into()),
        });
    };
    let op = op.to_string();
    let known = serde_json::from_value::<Request>(serde_json::json!({ "op": op })).map_or_else(
        |error| !error.to_string().starts_with("unknown variant"),
        |_| true,
    );
    let request = if known {
        serde_json::from_value::<Request>(raw.request)
            .map_err(|error| format!("invalid {op} request: {error}"))
    } else {
        Err(format!("unsupported request: {op}"))
    };
    Ok(ParsedEnvelope {
        token: raw.token,
        request,
    })
}

pub async fn read_envelope<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<ParsedEnvelope> {
    let payload = read_payload(reader).await?;
    parse_envelope(&payload)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidData, message))
}

pub fn base64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Framed client input (upstream HTTP connect `input_protocol=1`):
// [type u8][cols u16BE][rows u16BE][payload]; type 0 = control, 1 = input.
// ---------------------------------------------------------------------------

pub const FRAMED_CONTROL: u8 = 0;
pub const FRAMED_INPUT: u8 = 1;

pub fn encode_framed_input(kind: u8, cols: u16, rows: u16, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + data.len());
    out.push(kind);
    out.extend_from_slice(&cols.to_be_bytes());
    out.extend_from_slice(&rows.to_be_bytes());
    out.extend_from_slice(data);
    out
}

pub fn parse_framed_input(frame: &[u8]) -> Option<(u8, u16, u16, &[u8])> {
    if frame.len() < 5 {
        return None;
    }
    let kind = frame[0];
    if kind != FRAMED_CONTROL && kind != FRAMED_INPUT {
        return None;
    }
    let cols = u16::from_be_bytes([frame[1], frame[2]]);
    let rows = u16::from_be_bytes([frame[3], frame[4]]);
    if cols == 0 || rows == 0 {
        return None;
    }
    Some((kind, cols, rows, &frame[5..]))
}

// ---------------------------------------------------------------------------
// Registration file helpers
// ---------------------------------------------------------------------------

pub fn registration_path(directory: &Path) -> PathBuf {
    directory.join("service.json")
}

pub fn read_registration(directory: &Path) -> Result<Registration, DaemonError> {
    let data = std::fs::read(registration_path(directory))
        .map_err(|error| failure(DaemonErrorKind::Connect, error))?;
    if data.len() > 16 * 1024 {
        return Err(DaemonError::new(
            DaemonErrorKind::Protocol,
            "stark-pty registration is too large",
        ));
    }
    serde_json::from_slice(&data).map_err(|error| failure(DaemonErrorKind::Protocol, error))
}

/// Atomically publishes `service.json` (temp file + rename), mode 0600 on Unix.
pub fn write_registration(directory: &Path, registration: &Registration) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let temporary = directory.join(format!("service.{}.tmp", registration.instance_id));
    let data = serde_json::to_vec_pretty(registration)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        use std::io::Write as _;
        file.write_all(&data)?;
        file.sync_all()?;
        std::fs::rename(&temporary, registration_path(directory))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

pub fn new_instance_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Directory/instance names are a single path component of letters, digits,
/// `.`, `_` or `-` (upstream `runtime_dir` validation).
pub fn valid_runtime_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn to_pty_id(id: u64) -> String {
    format!("pty_persistent_{id}")
}

pub fn parse_pty_id(id: &str) -> Option<u64> {
    let parsed = id.strip_prefix("pty_persistent_")?.parse::<u64>().ok()?;
    (parsed >= 1).then_some(parsed)
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub type PlatformStream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(unix)]
pub type PlatformStream = tokio::net::UnixStream;
#[cfg(not(any(windows, unix)))]
pub type PlatformStream = tokio::net::TcpStream;

pub async fn connect_stream(socket: &Path) -> Result<PlatformStream, DaemonError> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        // ERROR_PIPE_BUSY (231): the server instance exists but is momentarily
        // between connections; retry briefly like upstream's pipe client.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match ClientOptions::new().open(socket) {
                Ok(client) => return Ok(client),
                Err(error)
                    if error.raw_os_error() == Some(231)
                        && std::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(error) => return Err(failure(DaemonErrorKind::Connect, error)),
            }
        }
    }
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(socket)
            .await
            .map_err(|error| failure(DaemonErrorKind::Connect, error))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = socket;
        Err(DaemonError::new(
            DaemonErrorKind::Connect,
            "persistent PTY transport is not implemented on this platform",
        ))
    }
}

type ReadHalfOf<S> = ReadHalf<S>;
type WriteHalfOf<S> = WriteHalf<S>;

struct Owner {
    token: String,
    writer: Mutex<WriteHalfOf<PlatformStream>>,
    reader: Mutex<ReadHalfOf<PlatformStream>>,
}

impl Owner {
    async fn exchange(&self, request: &Request) -> Result<Response, DaemonError> {
        let envelope = Envelope {
            token: self.token.clone(),
            request: request.clone(),
        };
        let exchange = async {
            let mut writer = self.writer.lock().await;
            write_frame(&mut *writer, &envelope)
                .await
                .map_err(|error| failure(DaemonErrorKind::Response, error))?;
            drop(writer);
            let mut reader = self.reader.lock().await;
            read_frame::<_, Response>(&mut *reader)
                .await
                .map_err(|error| failure(DaemonErrorKind::Response, error))
        };
        match tokio::time::timeout(std::time::Duration::from_secs(START_TIMEOUT_SECS), exchange)
            .await
        {
            Ok(result) => result,
            Err(_) => Err(DaemonError::new(
                DaemonErrorKind::Response,
                "PTY ownership request timed out",
            )),
        }
    }
}

/// A live daemon subscription. The pump task owns both stream halves;
/// [`DaemonAttachment::detach`] aborts it, which drops the halves and
/// closes the subscription connection (the daemon sees the disconnect).
pub struct DaemonAttachment {
    pub terminal: ProcessInfo,
    pub role: AttachmentRole,
    pub generation: u64,
    pub replay: RawReplay,
    events: Option<mpsc::Receiver<StreamEvent>>,
    pump: Option<tokio::task::AbortHandle>,
}

impl DaemonAttachment {
    pub fn take_events(&mut self) -> Option<mpsc::Receiver<StreamEvent>> {
        self.events.take()
    }

    pub fn detach(&mut self) {
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }
}

impl Drop for DaemonAttachment {
    fn drop(&mut self) {
        self.detach();
    }
}

pub struct PersistentOptions {
    pub root: PathBuf,
    pub binary: Option<PathBuf>,
    pub instance_id: Option<String>,
    pub handoff: Option<Handoff>,
}

struct Transport {
    root: PathBuf,
    binary: Option<PathBuf>,
    id: Mutex<String>,
    registration: Mutex<Option<Registration>>,
    owner: Mutex<Option<Owner>>,
    startup: Mutex<()>,
    incompatible: Mutex<Option<DaemonError>>,
    pending_handoff: Mutex<Option<Handoff>>,
    closed: AtomicBool,
}

impl Transport {
    fn new(options: PersistentOptions) -> Self {
        Self {
            root: options.root,
            binary: options.binary,
            id: Mutex::new(
                options
                    .instance_id
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
            registration: Mutex::new(None),
            owner: Mutex::new(None),
            startup: Mutex::new(()),
            incompatible: Mutex::new(None),
            pending_handoff: Mutex::new(options.handoff),
            closed: AtomicBool::new(false),
        }
    }

    fn instance_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    async fn current_id(&self) -> String {
        self.id.lock().await.clone()
    }

    async fn discover_in(&self, directory: &Path) -> Result<Registration, DaemonError> {
        let decoded = read_registration(directory)?;
        if decoded.protocol != PROTOCOL_VERSION {
            return Err(DaemonError::with_pid(
                DaemonErrorKind::Protocol,
                format!(
                    "stark-pty protocol mismatch: daemon={}, client={PROTOCOL_VERSION}",
                    decoded.protocol
                ),
                decoded.pid,
            ));
        }
        let response = self.one_shot(&decoded, &Request::Ping).await?;
        match response {
            Response::Pong {
                instance_id,
                pid,
                protocol,
                ..
            } if instance_id == decoded.instance_id
                && pid == decoded.pid
                && protocol == PROTOCOL_VERSION =>
            {
                Ok(decoded)
            }
            _ => Err(DaemonError::new(
                DaemonErrorKind::Protocol,
                "stark-pty registration mismatch",
            )),
        }
    }

    async fn one_shot(
        &self,
        registration: &Registration,
        request: &Request,
    ) -> Result<Response, DaemonError> {
        let mut stream = connect_stream(&registration.socket).await?;
        let envelope = Envelope {
            token: registration.token.clone(),
            request: request.clone(),
        };
        let dispatched = AtomicBool::new(false);
        let exchange = async {
            dispatched.store(true, Ordering::SeqCst);
            write_frame(&mut stream, &envelope)
                .await
                .map_err(|error| failure(DaemonErrorKind::Response, error))?;
            read_frame::<_, Response>(&mut stream)
                .await
                .map_err(|error| failure(DaemonErrorKind::Response, error))
        };
        let response = match tokio::time::timeout(
            std::time::Duration::from_secs(START_TIMEOUT_SECS),
            exchange,
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                return Err(DaemonError::new(
                    if dispatched.load(Ordering::SeqCst) {
                        DaemonErrorKind::Response
                    } else {
                        DaemonErrorKind::Connect
                    },
                    "stark-pty request timed out",
                ));
            }
        };
        match response {
            Response::Error { message } => Err(response_error(message)),
            other => Ok(other),
        }
    }

    async fn open_owner(
        &self,
        registration: &Registration,
        ticket: Option<&str>,
    ) -> Result<Owner, DaemonError> {
        let stream = connect_stream(&registration.socket).await?;
        let (reader, writer) = tokio::io::split(stream);
        let owner = Owner {
            token: registration.token.clone(),
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(START_TIMEOUT_SECS),
            owner.exchange(&Request::Own {
                instance_id: registration.instance_id.clone(),
                ticket: ticket.map(str::to_string),
            }),
        )
        .await
        .map_err(|_| {
            DaemonError::new(DaemonErrorKind::Connect, "PTY ownership claim timed out")
        })??;
        match response {
            Response::Owned => Ok(owner),
            Response::Error { message } => Err(failure(DaemonErrorKind::Connect, message)),
            _ => Err(DaemonError::new(
                DaemonErrorKind::Connect,
                "PTY daemon does not support server ownership",
            )),
        }
    }

    async fn claim(&self, current: Registration, ticket: Option<&str>) -> Result<(), DaemonError> {
        let connection = tokio::time::timeout(
            std::time::Duration::from_secs(START_TIMEOUT_SECS),
            self.open_owner(&current, ticket),
        )
        .await
        .map_err(|_| {
            DaemonError::new(DaemonErrorKind::Connect, "PTY ownership claim timed out")
        })??;
        if self.closed.load(Ordering::SeqCst) {
            return Err(DaemonError::new(
                DaemonErrorKind::Connect,
                "PTY owner scope is closed",
            ));
        }
        *self.owner.lock().await = Some(connection);
        *self.registration.lock().await = Some(current);
        Ok(())
    }

    async fn abandon(&self) {
        let _ = self.owner.lock().await.take();
        *self.registration.lock().await = None;
        *self.id.lock().await = uuid::Uuid::new_v4().to_string();
    }

    fn resolve_binary(&self) -> Result<PathBuf, DaemonError> {
        if let Some(binary) = &self.binary {
            return Ok(binary.clone());
        }
        for var in ["STARK_PTY_BIN", "OPENCODE_PTY_BIN"] {
            if let Ok(value) = std::env::var(var)
                && !value.trim().is_empty()
            {
                return Ok(PathBuf::from(value.trim()));
            }
        }
        std::env::current_exe().map_err(|error| failure(DaemonErrorKind::Spawn, error))
    }

    async fn spawn_daemon(&self) -> Result<Registration, DaemonError> {
        let executable = self.resolve_binary()?;
        let id = self.current_id().await;
        let mut command = std::process::Command::new(&executable);
        command
            .arg("pty-daemon")
            .arg("--runtime-dir")
            .arg(&self.root)
            .arg("--name")
            .arg(&id)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // DETACHED_PROCESS so the daemon outlives the server console.
            command.creation_flags(0x0000_0008);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid has no memory-safety preconditions.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        let mut child = command.spawn().map_err(|error| {
            failure(
                DaemonErrorKind::Spawn,
                format!(
                    "failed to spawn stark-pty daemon {}: {error}",
                    executable.display()
                ),
            )
        })?;
        let child_pid = child.id();
        let directory = self.instance_dir(&id);
        let run = async {
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_secs(START_TIMEOUT_SECS);
            let mut last: Option<DaemonError> = None;
            while std::time::Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {}
                    Err(_) => break,
                }
                match self.discover_in(&directory).await {
                    Ok(found) => {
                        self.claim(found.clone(), None).await?;
                        return Ok(found);
                    }
                    Err(error) => {
                        // The binary we just started speaks another protocol:
                        // waiting longer cannot help.
                        if error.kind == DaemonErrorKind::Protocol && error.pid == Some(child_pid) {
                            *self.incompatible.lock().await = Some(error.clone());
                            return Err(error);
                        }
                        last = Some(error);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(last.unwrap_or_else(|| {
                DaemonError::new(DaemonErrorKind::Connect, "stark-pty did not become ready")
            }))
        };
        match run.await {
            Ok(found) => Ok(found),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    async fn start(&self) -> Result<Registration, DaemonError> {
        match self.spawn_daemon().await {
            Ok(found) => Ok(found),
            Err(error) => {
                if error.kind == DaemonErrorKind::Spawn {
                    return Err(error);
                }
                let incompatible = self.incompatible.lock().await.clone();
                if incompatible.as_ref() == Some(&error) {
                    return Err(error);
                }
                // An unreachable daemon, or one left by another release,
                // can still hold this directory's lock, so retry once in a
                // fresh directory.
                self.abandon().await;
                self.spawn_daemon().await
            }
        }
    }

    /// Claims a prepared restart handoff against the still-running old
    /// daemon. On any failure the old daemon is shut down best-effort and
    /// the instance is abandoned, mirroring upstream construction.
    async fn adopt_pending_handoff(&self) -> Result<Option<Registration>, DaemonError> {
        let Some(handoff) = self.pending_handoff.lock().await.take() else {
            return Ok(None);
        };
        if handoff.expires_at <= unix_now_ms() {
            self.abandon().await;
            return Err(DaemonError::new(
                DaemonErrorKind::Registration,
                "PTY restart handoff expired",
            ));
        }
        let directory = PathBuf::from(&handoff.directory);
        let base = directory
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        *self.id.lock().await = base;
        let attempt = async {
            let found = self.discover_in(&directory).await?;
            if found.instance_id != handoff.instance_id {
                return Err(DaemonError::new(
                    DaemonErrorKind::Registration,
                    "PTY restart daemon changed",
                ));
            }
            self.claim(found.clone(), Some(&handoff.ticket)).await?;
            Ok(found)
        };
        match attempt.await {
            Ok(found) => Ok(Some(found)),
            Err(error) => {
                if let Ok(found) = read_registration(&directory) {
                    let _ = self.one_shot(&found, &Request::Shutdown).await;
                }
                self.abandon().await;
                Err(error)
            }
        }
    }

    async fn connect_registration(&self, should_start: bool) -> Result<Registration, DaemonError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DaemonError::new(
                DaemonErrorKind::Connect,
                "PTY owner scope is closed",
            ));
        }
        if let Some(current) = self.registration.lock().await.clone() {
            return Ok(current);
        }
        let _permit = self.startup.lock().await;
        if let Some(current) = self.registration.lock().await.clone() {
            return Ok(current);
        }
        if self.pending_handoff.lock().await.is_some() {
            let _ = self.adopt_pending_handoff().await;
            if let Some(current) = self.registration.lock().await.clone() {
                return Ok(current);
            }
        }
        let id = self.current_id().await;
        let directory = self.instance_dir(&id);
        let found = match self.discover_in(&directory).await {
            Ok(found) => found,
            Err(error) => {
                if should_start && error.kind == DaemonErrorKind::Connect {
                    let incompatible = self.incompatible.lock().await.clone();
                    if let Some(incompatible) = incompatible {
                        return Err(incompatible);
                    }
                    match self.start().await {
                        Ok(found) => return Ok(found),
                        Err(error) => return Err(error),
                    }
                }
                return Err(error);
            }
        };
        if self.owner.lock().await.is_none() {
            self.claim(found.clone(), None).await?;
        }
        *self.registration.lock().await = Some(found.clone());
        Ok(found)
    }

    async fn clear_registration(&self, current: &Registration) {
        let mut slot = self.registration.lock().await;
        if slot.as_ref() == Some(current) {
            *slot = None;
        }
    }

    async fn attempt(
        &self,
        registration: &Registration,
        request: &Request,
    ) -> Result<Response, DaemonError> {
        match self.one_shot(registration, request).await {
            Err(error) if error.kind == DaemonErrorKind::Registration => {
                self.clear_registration(registration).await;
                Err(error)
            }
            other => other,
        }
    }

    async fn request(
        &self,
        request: &Request,
        should_start: bool,
    ) -> Result<Response, DaemonError> {
        let first = {
            let current = self.connect_registration(should_start).await?;
            self.attempt(&current, request).await
        };
        match first {
            Err(error) if error.kind == DaemonErrorKind::Registration => {
                let current = self.connect_registration(should_start).await?;
                self.attempt(&current, request).await
            }
            Err(error) if error.kind == DaemonErrorKind::Connect => {
                *self.registration.lock().await = None;
                if !should_start {
                    return Err(error);
                }
                let current = self.connect_registration(true).await?;
                self.attempt(&current, request).await
            }
            other => other,
        }
    }

    async fn request_if_running(&self, request: &Request) -> Result<Option<Response>, DaemonError> {
        match self.request(request, false).await {
            Ok(response) => Ok(Some(response)),
            Err(error) if error.kind == DaemonErrorKind::Connect => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn wait_once(&self, id: u64) -> Result<Response, DaemonError> {
        let current = self.connect_registration(false).await?;
        let mut stream = connect_stream(&current.socket).await?;
        let envelope = Envelope {
            token: current.token.clone(),
            request: Request::Wait { id },
        };
        write_frame(&mut stream, &envelope)
            .await
            .map_err(|error| failure(DaemonErrorKind::Connect, error))?;
        let response: Response = read_frame(&mut stream).await.map_err(|error| {
            failure(
                DaemonErrorKind::Connect,
                format!("stark-pty closed before the process exited: {error}"),
            )
        })?;
        match response {
            Response::Error { message } => {
                let error = response_error(message);
                if error.kind == DaemonErrorKind::Registration {
                    self.clear_registration(&current).await;
                }
                Err(error)
            }
            other => Ok(other),
        }
    }

    async fn wait(&self, id: u64) -> Result<Response, DaemonError> {
        match self.wait_once(id).await {
            Err(error) if error.kind == DaemonErrorKind::Registration => self.wait_once(id).await,
            other => other,
        }
    }

    async fn subscribe(
        &self,
        id: u64,
        cursor: u64,
        attachment_id: &str,
        role: AttachmentRole,
        takeover: bool,
    ) -> Result<DaemonAttachment, DaemonError> {
        match self
            .subscribe_once(id, cursor, attachment_id, role, takeover)
            .await
        {
            Err(error) if error.kind == DaemonErrorKind::Registration => {
                self.subscribe_once(id, cursor, attachment_id, role, takeover)
                    .await
            }
            other => other,
        }
    }

    async fn subscribe_once(
        &self,
        id: u64,
        cursor: u64,
        attachment_id: &str,
        role: AttachmentRole,
        takeover: bool,
    ) -> Result<DaemonAttachment, DaemonError> {
        let current = self.connect_registration(false).await?;
        let mut stream = connect_stream(&current.socket).await?;
        let envelope = Envelope {
            token: current.token.clone(),
            request: Request::Subscribe {
                id,
                offset: cursor,
                attachment_id: attachment_id.to_string(),
                role,
                takeover,
            },
        };
        write_frame(&mut stream, &envelope)
            .await
            .map_err(|error| failure(DaemonErrorKind::Connect, error))?;
        let payload = read_payload(&mut stream)
            .await
            .map_err(|error| failure(DaemonErrorKind::Connect, error))?;
        let response: Response = serde_json::from_slice(&payload)
            .map_err(|error| failure(DaemonErrorKind::Connect, error))?;
        let (process, attached_role, generation, replay) = match response {
            Response::Attached {
                process,
                role,
                generation,
                requested_offset,
                available_offset,
                end_offset,
                truncated,
                replay_base64,
            } => (
                process,
                role,
                generation,
                RawReplay {
                    requested_offset,
                    available_offset,
                    end_offset,
                    truncated,
                    bytes: base64_decode(&replay_base64)
                        .map_err(|error| failure(DaemonErrorKind::Connect, error))?,
                },
            ),
            Response::Error { message } => {
                let error = response_error(message);
                if error.kind == DaemonErrorKind::Registration {
                    self.clear_registration(&current).await;
                }
                return Err(error);
            }
            other => {
                return Err(DaemonError::new(
                    DaemonErrorKind::Connect,
                    format!("unexpected stark-pty response: {}", other.type_name()),
                ));
            }
        };
        let (mut reader, writer) = tokio::io::split(stream);
        let (events_tx, events_rx) = mpsc::channel::<StreamEvent>(1024);
        // Pump task: owns both halves (writer held open, never written to on
        // a subscription) and forwards parsed events. `Attached` replay was
        // already consumed above, so live output follows it in order.
        let pump = tokio::spawn(async move {
            let _writer = writer;
            loop {
                let payload = match read_payload(&mut reader).await {
                    Ok(payload) => payload,
                    Err(_) => break,
                };
                let event = match parse_subscription_payload(&payload) {
                    Ok(SubscriptionEvent::Output { start, end, bytes }) => StreamEvent::Output {
                        start,
                        end,
                        data: bytes,
                    },
                    Ok(SubscriptionEvent::Response(response)) => {
                        let exited = if matches!(*response, Response::Exited { .. }) {
                            Some(ProcessExit::from(response.as_ref()))
                        } else {
                            None
                        };
                        match *response {
                            Response::Resized {
                                cols,
                                rows,
                                generation,
                                checkpoint_base64,
                            } => match base64_decode(&checkpoint_base64) {
                                Ok(checkpoint) => StreamEvent::Resized {
                                    cols,
                                    rows,
                                    generation,
                                    checkpoint,
                                },
                                Err(_) => break,
                            },
                            Response::Exited { .. } => StreamEvent::Exited(
                                exited.expect("exited computed from the same response"),
                            ),
                            Response::ControllerChanged {
                                attachment_id,
                                generation,
                            } => StreamEvent::ControllerChanged {
                                attachment_id,
                                generation,
                            },
                            Response::TitleChanged { title } => StreamEvent::TitleChanged { title },
                            Response::ForegroundProcessChanged { process } => {
                                StreamEvent::ForegroundProcessChanged { process }
                            }
                            _ => break,
                        }
                    }
                    Err(_) => break,
                };
                let done = matches!(event, StreamEvent::Exited(_));
                if events_tx.send(event).await.is_err() || done {
                    break;
                }
            }
        });
        Ok(DaemonAttachment {
            terminal: process,
            role: attached_role,
            generation,
            replay,
            events: Some(events_rx),
            pump: Some(pump.abort_handle()),
        })
    }

    async fn shutdown_transport(&self) -> Result<Option<Response>, DaemonError> {
        let response = self.request_if_running(&Request::Shutdown).await?;
        *self.registration.lock().await = None;
        let Some(response) = response else {
            return Ok(None);
        };
        let id = self.current_id().await;
        let directory = self.instance_dir(&id);
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(START_TIMEOUT_SECS);
        while std::time::Instant::now() < deadline {
            if self.discover_in(&directory).await.is_err() {
                return Ok(Some(response));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Err(DaemonError::new(
            DaemonErrorKind::Connect,
            "stark-pty did not stop",
        ))
    }

    async fn handoff(&self) -> Result<Option<Handoff>, DaemonError> {
        let _permit = self.startup.lock().await;
        let registered = self.registration.lock().await.clone();
        let owner = self.owner.lock().await;
        let (Some(owner), Some(registered)) = (owner.as_ref(), registered.as_ref()) else {
            return Ok(None);
        };
        let response = owner.exchange(&Request::PrepareHandoff).await?;
        match response {
            Response::Handoff { ticket, expires_at } => {
                let id = self.current_id().await;
                Ok(Some(Handoff {
                    directory: self.instance_dir(&id).to_string_lossy().to_string(),
                    instance_id: registered.instance_id.clone(),
                    ticket,
                    expires_at,
                }))
            }
            Response::Error { message } => Err(failure(DaemonErrorKind::Response, message)),
            other => Err(DaemonError::new(
                DaemonErrorKind::Protocol,
                format!("expected PTY handoff ticket, got {}", other.type_name()),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Service-level types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TerminalInfo {
    pub id: String,
    pub title: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub status: String,
    pub pid: u32,
    pub exit_code: Option<i64>,
    pub session_id: String,
    pub user_title: Option<String>,
    pub foreground_process: Option<String>,
    pub size_cols: u16,
    pub size_rows: u16,
    pub output_head: u64,
    pub output_tail: u64,
}

impl TerminalInfo {
    pub fn to_json(&self) -> Value {
        let mut info = serde_json::json!({
            "id": self.id,
            "title": self.title,
            "command": self.command,
            "args": self.args,
            "cwd": self.cwd,
            "status": self.status,
            "pid": self.pid,
            "sessionID": self.session_id,
            "userTitle": self.user_title,
            "foregroundProcess": self.foreground_process,
            "size": {"cols": self.size_cols, "rows": self.size_rows},
            "output": {"head": self.output_head, "tail": self.output_tail},
        });
        if let Some(exit) = self.exit_code {
            info["exitCode"] = serde_json::json!(exit);
        }
        info
    }
}

fn to_info(value: &ProcessInfo) -> Result<TerminalInfo, PtyServiceError> {
    let Some(pty) = &value.pty else {
        return Err(PtyServiceError::Unavailable(format!(
            "stark-pty process {} is not a terminal",
            value.id
        )));
    };
    let (status, exit_code) = match &value.lifecycle {
        TerminalLifecycle::Running => ("running".to_string(), None),
        TerminalLifecycle::Exited {
            exit_code: code, ..
        } => ("exited".to_string(), code.map(|value| value as i64)),
        TerminalLifecycle::Failed { .. } => ("exited".to_string(), None),
    };
    Ok(TerminalInfo {
        id: to_pty_id(value.id),
        title: pty.title.clone(),
        command: value.command.first().cloned().unwrap_or_default(),
        args: value.command.iter().skip(1).cloned().collect(),
        cwd: value.cwd.to_string_lossy().to_string(),
        status,
        pid: value.pid.unwrap_or(0),
        exit_code,
        session_id: value.group_id.clone(),
        user_title: pty.user_title.clone(),
        foreground_process: pty.foreground_process.clone(),
        size_cols: pty.cols,
        size_rows: pty.rows,
        output_head: value.output_head,
        output_tail: value.output_tail,
    })
}

#[derive(Clone, Debug)]
pub struct CreatePtyInput {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub title: String,
    pub env: HashMap<String, String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct TerminalSnapshot {
    pub info: TerminalInfo,
    pub text: String,
    pub checkpoint: Vec<u8>,
    pub cursor_x: u16,
    pub cursor_y: u16,
}

#[derive(Clone, Debug)]
pub struct ReadResult {
    pub pty_id: String,
    pub title: String,
    pub cwd: String,
    pub foreground_process: Option<String>,
    pub text: String,
    pub cols: u16,
    pub rows: u16,
    pub cursor_x: u16,
    pub cursor_y: u16,
}

#[derive(Clone, Debug, Default)]
pub struct CreatePipeInput {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub group_id: String,
    pub output_path: PathBuf,
    pub metadata: PipeMetadata,
}

#[derive(Clone, Debug)]
pub struct PipeRecord {
    pub id: u64,
    pub pid: Option<u32>,
    pub command: Vec<String>,
    pub cwd: String,
    pub group_id: String,
    pub lifecycle: TerminalLifecycle,
    pub output_tail: u64,
    pub output_lines: u64,
    pub output_path: PathBuf,
    pub output_error: Option<String>,
    pub metadata: PipeMetadata,
    pub started_at: u64,
    pub exited_at: Option<u64>,
}

fn to_pipe_record(value: &ProcessInfo) -> Result<PipeRecord, PtyServiceError> {
    let Some(pipe) = &value.pipe else {
        return Err(PtyServiceError::Unavailable(format!(
            "stark-pty process {} is not a pipe process",
            value.id
        )));
    };
    Ok(PipeRecord {
        id: value.id,
        pid: value.pid,
        command: value.command.clone(),
        cwd: value.cwd.to_string_lossy().to_string(),
        group_id: value.group_id.clone(),
        lifecycle: value.lifecycle.clone(),
        output_tail: value.output_tail,
        output_lines: pipe.output_lines,
        output_path: pipe.output_path.clone(),
        output_error: pipe.output_error.clone(),
        metadata: pipe.metadata.clone(),
        started_at: value.started_at,
        exited_at: value.exited_at,
    })
}

#[derive(Clone, Debug)]
pub struct PipeExit {
    pub exit_code: Option<u32>,
    pub signal: Option<String>,
    pub final_offset: u64,
    pub output_lines: u64,
    pub output_error: Option<String>,
    pub exited_at: u64,
}

#[derive(Clone, Debug)]
pub struct AttachInput {
    pub cursor: u64,
    pub attachment_id: String,
    pub role: AttachmentRole,
    pub takeover: bool,
}

pub struct ClientAttachment {
    pub info: TerminalInfo,
    pub role: AttachmentRole,
    pub generation: u64,
    pub replay: RawReplay,
    pub events: mpsc::Receiver<StreamEvent>,
    detach: Option<DaemonAttachment>,
}

impl ClientAttachment {
    pub fn detach(&mut self) {
        if let Some(mut attachment) = self.detach.take() {
            attachment.detach();
        }
    }
}

impl Drop for ClientAttachment {
    fn drop(&mut self) {
        self.detach();
    }
}

#[derive(Clone, Debug, Default)]
pub struct UpdateTerminalInput {
    pub title: Option<Option<String>>,
    pub size: Option<(u16, u16)>,
    pub attachment_id: Option<String>,
}

// ---------------------------------------------------------------------------
// PersistentPtyService
// ---------------------------------------------------------------------------

pub struct PersistentPtyService {
    transport: Arc<Transport>,
    current: Arc<Mutex<HashMap<String, String>>>,
    handoff_expires_at: AtomicU64,
}

impl PersistentPtyService {
    pub fn new(root: PathBuf) -> Self {
        Self::with_options(PersistentOptions {
            root,
            binary: None,
            instance_id: None,
            handoff: None,
        })
    }

    pub fn with_options(options: PersistentOptions) -> Self {
        Self {
            transport: Arc::new(Transport::new(options)),
            current: Arc::new(Mutex::new(HashMap::new())),
            handoff_expires_at: AtomicU64::new(0),
        }
    }

    /// Points the service at an already-running daemon instance directory
    /// `<root>/<instance_id>` without spawning (discovery only).
    pub fn for_existing_instance(root: PathBuf, instance_id: impl Into<String>) -> Self {
        Self::with_options(PersistentOptions {
            root,
            binary: None,
            instance_id: Some(instance_id.into()),
            handoff: None,
        })
    }

    /// Constructs a service that will claim `handoff` on first connect.
    pub fn with_handoff(root: PathBuf, handoff: Handoff) -> Self {
        Self::with_options(PersistentOptions {
            root,
            binary: None,
            instance_id: None,
            handoff: Some(handoff),
        })
    }

    /// Discovers (and claims ownership of) the daemon. With `should_start`
    /// semantics of the upstream transport this never spawns.
    pub async fn ping(&self) -> Result<Registration, DaemonError> {
        self.transport.connect_registration(false).await
    }

    fn unexpected(response: &Response) -> PtyServiceError {
        PtyServiceError::Unavailable(format!(
            "unexpected stark-pty response: {}",
            response.type_name()
        ))
    }

    fn unexpected_pipe(response: &Response) -> PtyServiceError {
        PtyServiceError::Request(format!(
            "unexpected stark-pty response: {}",
            response.type_name()
        ))
    }

    async fn lookup(&self, id: u64) -> Result<Option<ProcessInfo>, PtyServiceError> {
        let response = match self
            .transport
            .request_if_running(&Request::Get { id })
            .await
        {
            Ok(response) => response,
            // The transport turns daemon error responses into errors;
            // a not-found error response means the process is absent
            // (upstream `lookup` yields undefined in that case).
            Err(error) if error.kind == DaemonErrorKind::Request => {
                return Ok(None);
            }
            Err(error) => return Err(unavailable(error)),
        };
        match response {
            None => Ok(None),
            Some(Response::Process { process }) => Ok(Some(process)),
            Some(Response::Error { .. }) => Ok(None),
            Some(other) => Err(Self::unexpected(&other)),
        }
    }

    pub async fn list(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<TerminalInfo>, PtyServiceError> {
        let response = self
            .transport
            .request_if_running(&Request::List {
                mode: ProcessMode::Pty,
            })
            .await
            .map_err(unavailable)?;
        let Some(response) = response else {
            return Ok(Vec::new());
        };
        match response {
            Response::Processes { processes } => {
                let mut out = Vec::new();
                for process in &processes {
                    let info = to_info(process)?;
                    if session_id.is_none_or(|session| info.session_id == session) {
                        out.push(info);
                    }
                }
                Ok(out)
            }
            other => Err(Self::unexpected(&other)),
        }
    }

    pub async fn get(&self, id: &str) -> Result<TerminalInfo, PtyServiceError> {
        let Some(numeric) = parse_pty_id(id) else {
            return Err(PtyServiceError::NotFound(id.to_string()));
        };
        let Some(found) = self.lookup(numeric).await? else {
            return Err(PtyServiceError::NotFound(id.to_string()));
        };
        if found.mode != ProcessMode::Pty {
            return Err(PtyServiceError::NotFound(id.to_string()));
        }
        to_info(&found)
    }

    pub async fn create(
        &self,
        session_id: &str,
        input: CreatePtyInput,
    ) -> Result<TerminalInfo, PtyServiceError> {
        let cwd = input
            .cwd
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let cwd = if cwd.is_absolute() {
            cwd
        } else {
            std::env::current_dir().unwrap_or_default().join(cwd)
        };
        if !cwd.is_dir() {
            return Err(PtyServiceError::InvalidCwd(
                cwd.clone(),
                format!("cwd is not a directory: {}", cwd.display()),
            ));
        }
        let program = input.command.clone().unwrap_or_else(|| {
            crate::shell_select::resolve(crate::shell_select::ShellPriority::Config)
        });
        let response = self
            .transport
            .request(
                &Request::CreatePty {
                    program,
                    args: input.args,
                    cwd,
                    env: input.env,
                    group_id: session_id.to_string(),
                    title: input.title,
                    cols: input.cols.unwrap_or(80),
                    rows: input.rows.unwrap_or(24),
                },
                true,
            )
            .await
            .map_err(unavailable)?;
        match response {
            Response::Created { process } => to_info(&process),
            other => Err(Self::unexpected(&other)),
        }
    }

    async fn command(&self, id: &str, request: Request) -> Result<TerminalInfo, PtyServiceError> {
        let terminal = self.get(id).await?;
        let response = self
            .transport
            .request(&request, false)
            .await
            .map_err(unavailable)?;
        match response {
            Response::Ok => {
                self.current
                    .lock()
                    .await
                    .insert(terminal.session_id.clone(), id.to_string());
                Ok(terminal)
            }
            other => Err(Self::unexpected(&other)),
        }
    }

    fn numeric_id(id: &str) -> Result<u64, PtyServiceError> {
        parse_pty_id(id).ok_or_else(|| PtyServiceError::NotFound(id.to_string()))
    }

    pub async fn resize(
        &self,
        id: &str,
        cols: u16,
        rows: u16,
        attachment_id: Option<&str>,
    ) -> Result<(), PtyServiceError> {
        let numeric = Self::numeric_id(id)?;
        self.command(
            id,
            Request::Resize {
                id: numeric,
                attachment_id: attachment_id.map(str::to_string),
                cols,
                rows,
            },
        )
        .await?;
        Ok(())
    }

    pub async fn control(
        &self,
        id: &str,
        attachment_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), PtyServiceError> {
        let numeric = Self::numeric_id(id)?;
        self.command(
            id,
            Request::Control {
                id: numeric,
                attachment_id: attachment_id.to_string(),
                cols,
                rows,
            },
        )
        .await?;
        Ok(())
    }

    pub async fn input(
        &self,
        id: &str,
        attachment_id: &str,
        cols: u16,
        rows: u16,
        data: &[u8],
    ) -> Result<(), PtyServiceError> {
        let numeric = Self::numeric_id(id)?;
        self.command(
            id,
            Request::Input {
                id: numeric,
                attachment_id: attachment_id.to_string(),
                cols,
                rows,
                data_base64: base64_encode(data),
            },
        )
        .await?;
        Ok(())
    }

    /// Unattributed write (protocol `write`): the daemon only accepts it
    /// when no controller is attached, or from the controller attachment.
    pub async fn write(
        &self,
        id: &str,
        attachment_id: Option<&str>,
        data: &[u8],
    ) -> Result<(), PtyServiceError> {
        let numeric = Self::numeric_id(id)?;
        self.get(id).await?;
        let response = self
            .transport
            .request(
                &Request::Write {
                    id: numeric,
                    attachment_id: attachment_id.map(str::to_string),
                    data_base64: base64_encode(data),
                },
                false,
            )
            .await
            .map_err(unavailable)?;
        match response {
            Response::Ok => Ok(()),
            other => Err(Self::unexpected(&other)),
        }
    }

    pub async fn rename(
        &self,
        id: &str,
        title: Option<&str>,
    ) -> Result<TerminalInfo, PtyServiceError> {
        let terminal = self.get(id).await?;
        let numeric = Self::numeric_id(id)?;
        let response = self
            .transport
            .request(
                &Request::Rename {
                    id: numeric,
                    title: title.map(str::to_string),
                },
                false,
            )
            .await
            .map_err(unavailable)?;
        match response {
            Response::Ok => {
                let _ = terminal;
                self.get(id).await
            }
            other => Err(Self::unexpected(&other)),
        }
    }

    /// Combined title/size update mirroring the upstream HTTP update handler.
    pub async fn update(
        &self,
        id: &str,
        input: UpdateTerminalInput,
    ) -> Result<TerminalInfo, PtyServiceError> {
        if let Some((cols, rows)) = input.size {
            self.resize(id, cols, rows, input.attachment_id.as_deref())
                .await?;
        }
        match &input.title {
            None => self.get(id).await,
            Some(title) => self.rename(id, title.as_deref()).await,
        }
    }

    pub async fn snapshot(&self, id: &str) -> Result<TerminalSnapshot, PtyServiceError> {
        self.get(id).await?;
        let numeric = Self::numeric_id(id)?;
        let response = self
            .transport
            .request(&Request::Snapshot { id: numeric }, false)
            .await
            .map_err(unavailable)?;
        match response {
            Response::Snapshot {
                process,
                text,
                checkpoint_base64,
                cursor_x,
                cursor_y,
            } => Ok(TerminalSnapshot {
                info: to_info(&process)?,
                text,
                checkpoint: base64_decode(&checkpoint_base64).map_err(|message| {
                    PtyServiceError::Unavailable(format!("invalid checkpoint base64: {message}"))
                })?,
                cursor_x,
                cursor_y,
            }),
            other => Err(Self::unexpected(&other)),
        }
    }

    pub async fn read(
        &self,
        session_id: &str,
        lines: Option<u16>,
    ) -> Result<Option<ReadResult>, PtyServiceError> {
        if let Some(lines) = lines
            && lines == 0
        {
            return Err(PtyServiceError::Unavailable(
                "lines must be an integer between 1 and 65535".to_string(),
            ));
        }
        let Some(id) = self.current.lock().await.get(session_id).cloned() else {
            return Ok(None);
        };
        let terminal = match self.get(&id).await {
            Ok(terminal) => terminal,
            Err(PtyServiceError::NotFound(_)) => {
                let mut current = self.current.lock().await;
                if current.get(session_id) == Some(&id) {
                    current.remove(session_id);
                }
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if terminal.session_id != session_id {
            let mut current = self.current.lock().await;
            if current.get(session_id) == Some(&id) {
                current.remove(session_id);
            }
            return Ok(None);
        }
        let numeric = Self::numeric_id(&id)?;
        let response = self
            .transport
            .request(
                &Request::ReadRows {
                    id: numeric,
                    rows: lines,
                },
                false,
            )
            .await
            .map_err(unavailable)?;
        match response {
            Response::Rows {
                process,
                lines,
                cursor_x,
                cursor_y,
            } => {
                let info = to_info(&process)?;
                Ok(Some(ReadResult {
                    pty_id: info.id,
                    title: info.title,
                    cwd: info.cwd,
                    foreground_process: info.foreground_process,
                    text: lines.join("\n"),
                    cols: info.size_cols,
                    rows: info.size_rows,
                    cursor_x,
                    cursor_y,
                }))
            }
            other => Err(Self::unexpected(&other)),
        }
    }

    pub async fn remove(&self, id: &str) -> Result<(), PtyServiceError> {
        let terminal = self.get(id).await?;
        let numeric = Self::numeric_id(id)?;
        let response = self
            .transport
            .request(&Request::Terminate { id: numeric }, false)
            .await
            .map_err(unavailable)?;
        match response {
            Response::Ok => {
                let mut current = self.current.lock().await;
                if current.get(&terminal.session_id) == Some(&id.to_string()) {
                    current.remove(&terminal.session_id);
                }
                Ok(())
            }
            other => Err(Self::unexpected(&other)),
        }
    }

    pub async fn attach(
        &self,
        id: &str,
        input: AttachInput,
    ) -> Result<ClientAttachment, PtyServiceError> {
        self.get(id).await?;
        let numeric = Self::numeric_id(id)?;
        let mut attachment = self
            .transport
            .subscribe(
                numeric,
                input.cursor,
                &input.attachment_id,
                input.role,
                input.takeover,
            )
            .await
            .map_err(unavailable)?;
        let info = to_info(&attachment.terminal)?;
        if attachment.role == AttachmentRole::Controller {
            self.current
                .lock()
                .await
                .insert(info.session_id.clone(), id.to_string());
        }
        // Forward transport events to the caller; on exit, remove the
        // visibly exited terminal like upstream's `removeVisibleExit`.
        let (caller_tx, caller_rx) = mpsc::channel::<StreamEvent>(1024);
        let mut events = attachment
            .take_events()
            .expect("subscribe always installs an events receiver");
        let transport = Arc::clone(&self.transport);
        let current = Arc::clone(&self.current);
        let remove_id = id.to_string();
        let session_for_remove = info.session_id.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let exited = matches!(event, StreamEvent::Exited(_));
                if caller_tx.send(event).await.is_err() {
                    break;
                }
                if exited {
                    let _ = transport
                        .request(&Request::Terminate { id: numeric }, false)
                        .await;
                    let mut map = current.lock().await;
                    if map.get(&session_for_remove) == Some(&remove_id) {
                        map.remove(&session_for_remove);
                    }
                    break;
                }
            }
        });
        Ok(ClientAttachment {
            info,
            role: attachment.role,
            generation: attachment.generation,
            replay: attachment.replay.clone(),
            events: caller_rx,
            detach: Some(attachment),
        })
    }

    pub async fn shutdown(&self) -> Result<(), PtyServiceError> {
        self.handoff_expires_at.store(0, Ordering::SeqCst);
        let response = self
            .transport
            .shutdown_transport()
            .await
            .map_err(unavailable)?;
        self.current.lock().await.clear();
        match response {
            None => Ok(()),
            Some(Response::Ok) => Ok(()),
            Some(other) => Err(Self::unexpected(&other)),
        }
    }

    pub async fn handoff(&self) -> Result<Option<Handoff>, PtyServiceError> {
        let prepared = self.transport.handoff().await.map_err(unavailable)?;
        if let Some(handoff) = &prepared {
            self.handoff_expires_at
                .store(handoff.expires_at, Ordering::SeqCst);
        }
        Ok(prepared)
    }

    pub fn handoff_prepared(&self) -> bool {
        unix_now_ms() < self.handoff_expires_at.load(Ordering::SeqCst)
    }

    // -- Pipe processes (shell migration surface) --------------------------

    pub async fn create_pipe(&self, input: CreatePipeInput) -> Result<PipeRecord, PtyServiceError> {
        let response = self
            .transport
            .request(
                &Request::CreatePipe {
                    program: input.program,
                    args: input.args,
                    cwd: input.cwd,
                    env: input.env,
                    group_id: input.group_id,
                    output_path: input.output_path,
                    metadata: input.metadata,
                },
                true,
            )
            .await
            .map_err(pipe_error)?;
        match response {
            Response::Created { process } => to_pipe_record(&process),
            other => Err(Self::unexpected_pipe(&other)),
        }
    }

    pub async fn wait_pipe(&self, id: u64) -> Result<PipeExit, PtyServiceError> {
        let response = self.transport.wait(id).await.map_err(pipe_error)?;
        match response {
            Response::Exited { .. } => {
                let exit = ProcessExit::from(&response);
                Ok(PipeExit {
                    exit_code: exit.exit_code,
                    signal: exit.signal,
                    final_offset: exit.final_offset,
                    output_lines: exit.output_lines.unwrap_or(0),
                    output_error: exit.output_error,
                    exited_at: exit.exited_at,
                })
            }
            other => Err(Self::unexpected_pipe(&other)),
        }
    }

    async fn pipe_command(&self, request: Request) -> Result<(), PtyServiceError> {
        let response = self
            .transport
            .request(&request, false)
            .await
            .map_err(pipe_error)?;
        match response {
            Response::Ok => Ok(()),
            other => Err(Self::unexpected_pipe(&other)),
        }
    }

    pub async fn signal_pipe(&self, id: u64, signal: ProcessSignal) -> Result<(), PtyServiceError> {
        self.pipe_command(Request::Signal { id, signal }).await
    }

    pub async fn set_pipe_metadata(
        &self,
        id: u64,
        metadata: PipeMetadata,
    ) -> Result<(), PtyServiceError> {
        self.pipe_command(Request::SetMetadata { id, metadata })
            .await
    }

    pub async fn terminate_pipe(&self, id: u64) -> Result<(), PtyServiceError> {
        self.pipe_command(Request::Terminate { id }).await
    }

    pub async fn list_pipes(&self) -> Result<Vec<PipeRecord>, PtyServiceError> {
        let response = self
            .transport
            .request_if_running(&Request::List {
                mode: ProcessMode::Pipe,
            })
            .await
            .map_err(pipe_error)?;
        let Some(response) = response else {
            return Ok(Vec::new());
        };
        match response {
            Response::Processes { processes } => {
                let mut out = Vec::new();
                for process in &processes {
                    out.push(to_pipe_record(process)?);
                }
                Ok(out)
            }
            other => Err(Self::unexpected_pipe(&other)),
        }
    }

    /// Raw replay read (protocol `replay`), for poll-style transports.
    pub async fn replay(&self, id: &str, offset: u64) -> Result<RawReplay, PtyServiceError> {
        self.get(id).await?;
        let numeric = Self::numeric_id(id)?;
        let response = self
            .transport
            .request(
                &Request::Replay {
                    id: numeric,
                    offset,
                },
                false,
            )
            .await
            .map_err(unavailable)?;
        match response {
            Response::Replay {
                requested_offset,
                available_offset,
                end_offset,
                truncated,
                data_base64,
            } => Ok(RawReplay {
                requested_offset,
                available_offset,
                end_offset,
                truncated,
                bytes: base64_decode(&data_base64).map_err(|message| {
                    PtyServiceError::Unavailable(format!("invalid replay base64: {message}"))
                })?,
            }),
            other => Err(Self::unexpected(&other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::duplex;

    #[tokio::test]
    async fn frame_round_trip_and_length_prefix() {
        let (mut client, mut server) = duplex(64 * 1024);
        let envelope = Envelope {
            token: "t".into(),
            request: Request::Ping,
        };
        write_frame(&mut client, &envelope).await.unwrap();
        let parsed: Envelope = read_frame(&mut server).await.unwrap();
        assert_eq!(parsed.token, "t");
        assert_eq!(parsed.request, Request::Ping);

        let bytes = encode_frame(&json!({"op": "ping"})).unwrap();
        assert_eq!(u32::from_be_bytes(bytes[..4].try_into().unwrap()), 13);
        assert_eq!(&bytes[4..], br#"{"op":"ping"}"#);
    }

    #[tokio::test]
    async fn output_frame_layout_and_round_trip() {
        let frame = encode_output_frame(5, 9, b"data").unwrap();
        // 4-byte length, tag 0, start u64BE, end u64BE, payload.
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            21
        );
        assert_eq!(frame[4], 0);
        assert_eq!(u64::from_be_bytes(frame[5..13].try_into().unwrap()), 5);
        assert_eq!(u64::from_be_bytes(frame[13..21].try_into().unwrap()), 9);
        assert_eq!(&frame[21..], b"data");

        let (mut client, mut server) = duplex(64 * 1024);
        write_output_frame(&mut client, 5, 9, b"data")
            .await
            .unwrap();
        match read_subscription_event(&mut server).await.unwrap() {
            SubscriptionEvent::Output { start, end, bytes } => {
                assert_eq!((start, end), (5, 9));
                assert_eq!(bytes, b"data");
            }
            other => panic!("unexpected {other:?}"),
        }
        write_frame(&mut client, &Response::Ok).await.unwrap();
        match read_subscription_event(&mut server).await.unwrap() {
            SubscriptionEvent::Response(response) => assert_eq!(*response, Response::Ok),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_response_json_shapes() {
        let create = json!({
            "op": "create_pty", "program": "sh", "args": ["-l"], "cwd": "/",
            "env": {"A": "1"}, "group_id": "g", "title": "t", "cols": 80, "rows": 24,
        });
        let parsed: Request = serde_json::from_value(create.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), create);

        // `features` is required on pong (protocol 9).
        assert!(
            serde_json::from_value::<Response>(
                json!({"type": "pong", "instance_id": "a", "pid": 1, "protocol": 9})
            )
            .is_err()
        );
        let pong =
            json!({"type": "pong", "instance_id": "a", "pid": 1, "protocol": 9, "features": []});
        let parsed: Response = serde_json::from_value(pong.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), pong);

        let exited = json!({"type": "exited", "exit_code": 0, "final_offset": 3, "exited_at": 9});
        let parsed: Response = serde_json::from_value(exited.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), exited);
        assert!(
            serde_json::from_value::<Response>(
                json!({"type": "exited", "exit_code": 0, "final_offset": 3})
            )
            .is_err()
        );
    }

    #[test]
    fn envelope_unknown_and_bad_requests_are_reported() {
        let parse = |request: Value| {
            let payload = serde_json::to_vec(&json!({"token": "t", "request": request})).unwrap();
            parse_envelope(&payload).unwrap()
        };
        let parsed = parse(json!({"op": "teleport", "id": 1}));
        assert_eq!(parsed.token, "t");
        assert_eq!(parsed.request.unwrap_err(), "unsupported request: teleport");
        let parsed = parse(json!({"op": "get"}));
        assert!(
            parsed
                .request
                .unwrap_err()
                .starts_with("invalid get request")
        );
        let parsed = parse(json!({"id": 1}));
        assert_eq!(
            parsed.request.unwrap_err(),
            "invalid request: missing field `op`"
        );
    }

    #[test]
    fn framed_input_round_trip() {
        let frame = encode_framed_input(FRAMED_INPUT, 80, 24, b"ls\r");
        assert_eq!(frame[0], 1);
        assert_eq!(u16::from_be_bytes([frame[1], frame[2]]), 80);
        assert_eq!(u16::from_be_bytes([frame[3], frame[4]]), 24);
        let (kind, cols, rows, data) = parse_framed_input(&frame).unwrap();
        assert_eq!((kind, cols, rows), (FRAMED_INPUT, 80, 24));
        assert_eq!(data, b"ls\r");
        assert!(parse_framed_input(&[1, 0]).is_none());
        assert!(parse_framed_input(&[9, 0, 80, 0, 24]).is_none());
    }

    #[test]
    fn ids_and_registration_round_trip() {
        assert_eq!(to_pty_id(7), "pty_persistent_7");
        assert_eq!(parse_pty_id("pty_persistent_7"), Some(7));
        assert_eq!(parse_pty_id("pty_7"), None);
        assert_eq!(parse_pty_id("pty_persistent_0"), None);
        assert!(valid_runtime_name("ee7511b8-7db0.x_1"));
        assert!(!valid_runtime_name("../x"));
        assert!(!valid_runtime_name("with space"));

        let dir = tempfile::tempdir().unwrap();
        let registration = Registration {
            instance_id: "inst".into(),
            pid: 42,
            protocol: PROTOCOL_VERSION,
            socket: PathBuf::from(r"\\.\pipe\stark-pty-inst"),
            token: "tok".into(),
            features: vec![],
        };
        write_registration(dir.path(), &registration).unwrap();
        let read_back = read_registration(dir.path()).unwrap();
        assert_eq!(read_back, registration);
    }

    #[tokio::test]
    async fn discovery_rejects_another_protocol_version() {
        let dir = tempfile::tempdir().unwrap();
        let instance = dir.path().join("old-instance");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(
            instance.join("service.json"),
            serde_json::to_vec(&json!({
                "instance_id": "old", "pid": 1, "protocol": 7,
                "socket": instance.join("missing.sock"), "token": "t", "features": [],
            }))
            .unwrap(),
        )
        .unwrap();
        let service =
            PersistentPtyService::for_existing_instance(dir.path().to_path_buf(), "old-instance");
        let error = service.ping().await.unwrap_err();
        assert_eq!(error.kind, DaemonErrorKind::Protocol);
        assert!(
            error.message.contains("protocol mismatch"),
            "{}",
            error.message
        );
        assert_eq!(error.pid, Some(1));
    }
}
