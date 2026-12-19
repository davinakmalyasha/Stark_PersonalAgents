//! Browser stream tunnel wire codec and server multiplexer (upstream
//! `plugin-browser`'s `stream-wire.ts` and `createServerMux` in
//! `stream-mux.ts`): 10-byte framed binary protocol over the
//! ticket-authenticated browser tunnel WebSocket with per-stream
//! credit windows, half-close, resets, heartbeats, limits, and
//! policy-checked TCP target connections.
#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Notify, mpsc, watch};

use crate::browser_egress::{AttachmentPolicy, EgressError};

pub const STREAM_PROTOCOL_VERSION: u8 = 1;
pub const FRAME_HEADER_BYTES: usize = 10;
pub const FRAME_DATA_CHUNK_BYTES: usize = 16 * 1024;
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_WS_FRAME_BYTES: usize = MAX_FRAME_PAYLOAD_BYTES + FRAME_HEADER_BYTES + 1024;
pub const DEFAULT_STREAM_WINDOW_BYTES: u32 = 1536 * 1024;
pub const DEFAULT_CLIENT_STREAM_WINDOW_BYTES: u32 = 512 * 1024;
pub const MAX_STREAM_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
pub const MAX_WS_BUFFERED_BYTES: usize = 256 * 1024;
pub const MAX_ATTACHMENT_BUFFERED_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_STREAMS_PER_ATTACHMENT: usize = 128;
pub const MAX_PENDING_CONNECTS_PER_ATTACHMENT: usize = 32;
pub const MAX_HOST_BYTES: usize = 253;
pub const MAX_REASON_BYTES: usize = 256;
pub const CLOSE_ATTACHMENT_CLOSED: u16 = 4001;
pub const CLOSE_ATTACHMENT_REPLACED: u16 = 4002;

pub const FRAME_OPEN: u8 = 0x01;
pub const FRAME_OPENED: u8 = 0x02;
pub const FRAME_DATA: u8 = 0x03;
pub const FRAME_WINDOW_UPDATE: u8 = 0x04;
pub const FRAME_FIN: u8 = 0x05;
pub const FRAME_RESET: u8 = 0x06;
pub const FRAME_PING: u8 = 0x07;
pub const FRAME_PONG: u8 = 0x08;
pub const FRAME_GOAWAY: u8 = 0x09;

pub const RESET_CANCELLED: u16 = 0x0000;
pub const RESET_CONNECT_FAILED: u16 = 0x0001;
pub const RESET_POLICY_DENIED: u16 = 0x0002;
pub const RESET_LIMIT_EXCEEDED: u16 = 0x0003;
pub const RESET_PROTOCOL_ERROR: u16 = 0x0004;
pub const RESET_ATTACHMENT_CLOSED: u16 = 0x0005;
pub const RESET_INTERNAL_ERROR: u16 = 0x0006;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireProtocolError(pub String);

impl std::fmt::Display for WireProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for WireProtocolError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Open {
        stream_id: u32,
        host: String,
        port: u16,
        initial_window: u32,
    },
    Opened {
        stream_id: u32,
        initial_window: u32,
    },
    Data {
        stream_id: u32,
        data: Vec<u8>,
    },
    WindowUpdate {
        stream_id: u32,
        delta: u32,
    },
    Fin {
        stream_id: u32,
    },
    Reset {
        stream_id: u32,
        code: u16,
        reason: String,
    },
    Ping {
        token: [u8; 8],
    },
    Pong {
        token: [u8; 8],
    },
    GoAway {
        code: u16,
        reason: String,
    },
}

fn assert_stream_id(stream_id: u32) -> Result<(), WireProtocolError> {
    if stream_id == 0 {
        return Err(WireProtocolError(format!("Invalid streamID: {stream_id}.")));
    }
    Ok(())
}

fn assert_port(port: u16) -> Result<(), WireProtocolError> {
    if port == 0 {
        return Err(WireProtocolError(format!("Invalid port: {port}.")));
    }
    Ok(())
}

fn assert_window(bytes: u32) -> Result<(), WireProtocolError> {
    if bytes == 0 || bytes > MAX_STREAM_WINDOW_BYTES {
        return Err(WireProtocolError(format!(
            "Invalid window/credit size: {bytes}."
        )));
    }
    Ok(())
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_HOST_BYTES
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '%' | '-'))
}

fn alloc_header(frame_type: u8, stream_id: u32, payload_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_BYTES + payload_len);
    out.push(STREAM_PROTOCOL_VERSION);
    out.push(frame_type);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&(payload_len as u32).to_be_bytes());
    out
}

fn reason_bytes(reason: &str) -> Vec<u8> {
    let bytes = reason.as_bytes();
    bytes[..bytes.len().min(MAX_REASON_BYTES)].to_vec()
}

fn normalize_reset_code(code: u16) -> u16 {
    match code {
        RESET_CANCELLED
        | RESET_CONNECT_FAILED
        | RESET_POLICY_DENIED
        | RESET_LIMIT_EXCEEDED
        | RESET_PROTOCOL_ERROR
        | RESET_ATTACHMENT_CLOSED
        | RESET_INTERNAL_ERROR => code,
        _ => RESET_INTERNAL_ERROR,
    }
}

pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, WireProtocolError> {
    match frame {
        Frame::Open {
            stream_id,
            host,
            port,
            initial_window,
        } => {
            assert_stream_id(*stream_id)?;
            assert_port(*port)?;
            assert_window(*initial_window)?;
            if !valid_host(host) {
                return Err(WireProtocolError(format!("Invalid OPEN host: {host}")));
            }
            if host.len() > MAX_HOST_BYTES {
                return Err(WireProtocolError(format!("Invalid OPEN host: {host}")));
            }
            let mut out = alloc_header(FRAME_OPEN, *stream_id, 6 + host.len());
            out.extend_from_slice(&port.to_be_bytes());
            out.extend_from_slice(&initial_window.to_be_bytes());
            out.extend_from_slice(host.as_bytes());
            Ok(out)
        }
        Frame::Opened {
            stream_id,
            initial_window,
        } => {
            assert_stream_id(*stream_id)?;
            assert_window(*initial_window)?;
            let mut out = alloc_header(FRAME_OPENED, *stream_id, 4);
            out.extend_from_slice(&initial_window.to_be_bytes());
            Ok(out)
        }
        Frame::Data { stream_id, data } => {
            assert_stream_id(*stream_id)?;
            if data.is_empty() || data.len() > MAX_FRAME_PAYLOAD_BYTES {
                return Err(WireProtocolError(format!(
                    "Invalid DATA length: {}",
                    data.len()
                )));
            }
            let mut out = alloc_header(FRAME_DATA, *stream_id, data.len());
            out.extend_from_slice(data);
            Ok(out)
        }
        Frame::WindowUpdate { stream_id, delta } => {
            assert_stream_id(*stream_id)?;
            assert_window(*delta)?;
            let mut out = alloc_header(FRAME_WINDOW_UPDATE, *stream_id, 4);
            out.extend_from_slice(&delta.to_be_bytes());
            Ok(out)
        }
        Frame::Fin { stream_id } => {
            assert_stream_id(*stream_id)?;
            Ok(alloc_header(FRAME_FIN, *stream_id, 0))
        }
        Frame::Reset {
            stream_id,
            code,
            reason,
        } => {
            assert_stream_id(*stream_id)?;
            let reason = reason_bytes(reason);
            let mut out = alloc_header(FRAME_RESET, *stream_id, 2 + reason.len());
            out.extend_from_slice(&code.to_be_bytes());
            out.extend_from_slice(&reason);
            Ok(out)
        }
        Frame::Ping { token } | Frame::Pong { token } => {
            let frame_type = if matches!(frame, Frame::Ping { .. }) {
                FRAME_PING
            } else {
                FRAME_PONG
            };
            let mut out = alloc_header(frame_type, 0, 8);
            out.extend_from_slice(token);
            Ok(out)
        }
        Frame::GoAway { code, reason } => {
            let reason = reason_bytes(reason);
            let mut out = alloc_header(FRAME_GOAWAY, 0, 2 + reason.len());
            out.extend_from_slice(&code.to_be_bytes());
            out.extend_from_slice(&reason);
            Ok(out)
        }
    }
}

fn decode_utf8(bytes: &[u8]) -> Result<String, WireProtocolError> {
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|_| WireProtocolError("Frame contains invalid UTF-8.".to_string()))
}

pub fn decode_frame(raw: &[u8]) -> Result<Frame, WireProtocolError> {
    if raw.len() < FRAME_HEADER_BYTES {
        return Err(WireProtocolError(format!(
            "Frame too short: {} bytes.",
            raw.len()
        )));
    }
    let version = raw[0];
    if version != STREAM_PROTOCOL_VERSION {
        return Err(WireProtocolError(format!(
            "Unsupported stream protocol version: {version}."
        )));
    }
    let frame_type = raw[1];
    let stream_id = u32::from_be_bytes(raw[2..6].try_into().expect("id slice"));
    let length = u32::from_be_bytes(raw[6..10].try_into().expect("len slice")) as usize;
    if length > MAX_FRAME_PAYLOAD_BYTES {
        return Err(WireProtocolError(format!(
            "Frame payload exceeds limit: {length} bytes."
        )));
    }
    if raw.len() != FRAME_HEADER_BYTES + length {
        return Err(WireProtocolError(format!(
            "Frame length mismatch: header declares {length}, actual {}.",
            raw.len() - FRAME_HEADER_BYTES
        )));
    }
    let payload = &raw[FRAME_HEADER_BYTES..];
    match frame_type {
        FRAME_OPEN => {
            assert_stream_id(stream_id)?;
            if !(7..=6 + MAX_HOST_BYTES).contains(&length) {
                return Err(WireProtocolError(format!(
                    "Invalid OPEN payload length: {length}."
                )));
            }
            let port = u16::from_be_bytes(payload[0..2].try_into().expect("port slice"));
            assert_port(port)?;
            let initial_window =
                u32::from_be_bytes(payload[2..6].try_into().expect("window slice"));
            assert_window(initial_window)?;
            let host = decode_utf8(&payload[6..])?;
            if !valid_host(&host) {
                return Err(WireProtocolError("Invalid OPEN target host.".to_string()));
            }
            Ok(Frame::Open {
                stream_id,
                host,
                port,
                initial_window,
            })
        }
        FRAME_OPENED => {
            assert_stream_id(stream_id)?;
            if length != 4 {
                return Err(WireProtocolError(format!(
                    "Invalid OPENED payload length: {length}."
                )));
            }
            let initial_window =
                u32::from_be_bytes(payload[0..4].try_into().expect("window slice"));
            assert_window(initial_window)?;
            Ok(Frame::Opened {
                stream_id,
                initial_window,
            })
        }
        FRAME_DATA => {
            assert_stream_id(stream_id)?;
            if length < 1 {
                return Err(WireProtocolError(
                    "DATA frame must carry at least 1 byte.".to_string(),
                ));
            }
            Ok(Frame::Data {
                stream_id,
                data: payload.to_vec(),
            })
        }
        FRAME_WINDOW_UPDATE => {
            assert_stream_id(stream_id)?;
            if length != 4 {
                return Err(WireProtocolError(format!(
                    "Invalid WINDOW_UPDATE payload length: {length}."
                )));
            }
            let delta = u32::from_be_bytes(payload[0..4].try_into().expect("delta slice"));
            assert_window(delta)?;
            Ok(Frame::WindowUpdate { stream_id, delta })
        }
        FRAME_FIN => {
            assert_stream_id(stream_id)?;
            if length != 0 {
                return Err(WireProtocolError(format!(
                    "Invalid FIN payload length: {length}."
                )));
            }
            Ok(Frame::Fin { stream_id })
        }
        FRAME_RESET => {
            assert_stream_id(stream_id)?;
            if !(2..=2 + MAX_REASON_BYTES).contains(&length) {
                return Err(WireProtocolError(format!(
                    "Invalid RESET payload length: {length}."
                )));
            }
            let code = normalize_reset_code(u16::from_be_bytes(
                payload[0..2].try_into().expect("code slice"),
            ));
            let reason = if length > 2 {
                decode_utf8(&payload[2..])?
            } else {
                String::new()
            };
            Ok(Frame::Reset {
                stream_id,
                code,
                reason,
            })
        }
        FRAME_PING | FRAME_PONG => {
            if stream_id != 0 {
                return Err(WireProtocolError(
                    "PING/PONG must use streamID 0.".to_string(),
                ));
            }
            if length != 8 {
                return Err(WireProtocolError(format!(
                    "Invalid PING/PONG payload length: {length}."
                )));
            }
            let mut token = [0u8; 8];
            token.copy_from_slice(payload);
            if frame_type == FRAME_PING {
                Ok(Frame::Ping { token })
            } else {
                Ok(Frame::Pong { token })
            }
        }
        FRAME_GOAWAY => {
            if stream_id != 0 {
                return Err(WireProtocolError("GOAWAY must use streamID 0.".to_string()));
            }
            if !(2..=2 + MAX_REASON_BYTES).contains(&length) {
                return Err(WireProtocolError(format!(
                    "Invalid GOAWAY payload length: {length}."
                )));
            }
            let code = normalize_reset_code(u16::from_be_bytes(
                payload[0..2].try_into().expect("code slice"),
            ));
            let reason = if length > 2 {
                decode_utf8(&payload[2..])?
            } else {
                String::new()
            };
            Ok(Frame::GoAway { code, reason })
        }
        other => Err(WireProtocolError(format!(
            "Unknown stream frame type: {other}."
        ))),
    }
}

// ---------------------------------------------------------------------------
// Server mux

pub trait MuxSocket: Send + Sync + 'static {
    fn send_frame(&self, data: Vec<u8>)
    -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
    fn close(&self, code: u16, reason: String) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    fn terminate(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    /// Bytes queued in the WebSocket send buffer, used to pause DATA
    /// frames while control frames stay deliverable (upstream
    /// `socket.bufferedAmount`). Transports that await each send report 0.
    fn buffered_amount(&self) -> usize {
        0
    }
    /// Sends a WebSocket-level ping for keepalive (upstream `socket.ping?.()`).
    fn ping(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

pub struct GlobalLimits {
    max_streams: usize,
    max_pending_connects: usize,
    max_buffered_bytes: usize,
    inner: Mutex<(usize, usize, usize)>,
}

impl GlobalLimits {
    pub fn new(max_streams: usize, max_pending_connects: usize, max_buffered_bytes: usize) -> Self {
        Self {
            max_streams,
            max_pending_connects,
            max_buffered_bytes,
            inner: Mutex::new((0, 0, 0)),
        }
    }
    fn try_acquire_stream(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.0 >= self.max_streams {
            return false;
        }
        guard.0 += 1;
        true
    }
    fn release_stream(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.0 = guard.0.saturating_sub(1);
    }
    fn try_acquire_pending(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.1 >= self.max_pending_connects {
            return false;
        }
        guard.1 += 1;
        true
    }
    fn release_pending(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.1 = guard.1.saturating_sub(1);
    }
    fn try_reserve_bytes(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.2 + bytes > self.max_buffered_bytes {
            return false;
        }
        guard.2 += bytes;
        true
    }
    fn release_bytes(&self, bytes: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.2 = guard.2.saturating_sub(bytes);
    }
}

pub fn default_global_limits() -> Arc<GlobalLimits> {
    static LIMITS: std::sync::OnceLock<Arc<GlobalLimits>> = std::sync::OnceLock::new();
    LIMITS
        .get_or_init(|| Arc::new(GlobalLimits::new(512, 128, 64 * 1024 * 1024)))
        .clone()
}

#[derive(Clone)]
pub struct ServerMuxOptions {
    pub stream_window_bytes: u32,
    pub credit_batch_bytes: u32,
    pub frame_chunk_bytes: usize,
    pub max_streams: usize,
    pub max_pending_connects: usize,
    pub max_attachment_buffered_bytes: usize,
    pub stream_outbound_high_water_bytes: usize,
    pub stream_outbound_low_water_bytes: usize,
    /// WebSocket send-buffer cap before DATA frames pause (control
    /// frames still transmit). Upstream `MAX_WS_BUFFERED_BYTES`.
    pub max_ws_buffered_bytes: usize,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_timeout_ms: u64,
    pub connect_timeout_ms: u64,
    pub global_limits: Arc<GlobalLimits>,
}

impl Default for ServerMuxOptions {
    fn default() -> Self {
        Self::from_window(DEFAULT_STREAM_WINDOW_BYTES, None)
    }
}

impl ServerMuxOptions {
    pub fn from_window(stream_window_bytes: u32, options: Option<ServerMuxOptions>) -> Self {
        let window = stream_window_bytes.clamp(4096, MAX_STREAM_WINDOW_BYTES);
        let cfg = options.unwrap_or(ServerMuxOptions {
            stream_window_bytes: window,
            credit_batch_bytes: (256 * 1024).min(window / 4).max(1),
            frame_chunk_bytes: FRAME_DATA_CHUNK_BYTES,
            max_streams: MAX_STREAMS_PER_ATTACHMENT,
            max_pending_connects: MAX_PENDING_CONNECTS_PER_ATTACHMENT,
            max_attachment_buffered_bytes: MAX_ATTACHMENT_BUFFERED_BYTES,
            stream_outbound_high_water_bytes: (256 * 1024).min(window as usize),
            stream_outbound_low_water_bytes: 0,
            max_ws_buffered_bytes: MAX_WS_BUFFERED_BYTES,
            heartbeat_interval_ms: 25_000,
            heartbeat_timeout_ms: 60_000,
            connect_timeout_ms: 10_000,
            global_limits: default_global_limits(),
        });
        let default_credit = (256 * 1024u32).clamp(1, DEFAULT_STREAM_WINDOW_BYTES / 4);
        let default_high = (256 * 1024usize).min(DEFAULT_STREAM_WINDOW_BYTES as usize);
        let mut cfg = cfg;
        if cfg.stream_window_bytes != DEFAULT_STREAM_WINDOW_BYTES {
            let window = cfg.stream_window_bytes.clamp(4096, MAX_STREAM_WINDOW_BYTES);
            if cfg.credit_batch_bytes == default_credit {
                cfg.credit_batch_bytes = (256 * 1024u32).min(window / 4).max(1);
            }
            if cfg.stream_outbound_high_water_bytes == default_high {
                cfg.stream_outbound_high_water_bytes = (256 * 1024usize).min(window as usize);
            }
        }
        let window = cfg.stream_window_bytes.clamp(4096, MAX_STREAM_WINDOW_BYTES);
        let frame_chunk = cfg.frame_chunk_bytes.clamp(1024, MAX_FRAME_PAYLOAD_BYTES);
        let credit = cfg.credit_batch_bytes.max(1).min(window);
        let high = cfg.stream_outbound_high_water_bytes.max(frame_chunk);
        let low = (high / 2).max(frame_chunk);
        ServerMuxOptions {
            stream_window_bytes: window,
            credit_batch_bytes: credit,
            frame_chunk_bytes: frame_chunk,
            max_streams: cfg.max_streams.max(1),
            max_pending_connects: cfg.max_pending_connects.max(1),
            max_attachment_buffered_bytes: cfg.max_attachment_buffered_bytes.max(window as usize),
            stream_outbound_high_water_bytes: high,
            stream_outbound_low_water_bytes: low,
            max_ws_buffered_bytes: cfg.max_ws_buffered_bytes.max(frame_chunk),
            heartbeat_interval_ms: cfg.heartbeat_interval_ms,
            heartbeat_timeout_ms: cfg.heartbeat_timeout_ms,
            connect_timeout_ms: cfg.connect_timeout_ms,
            global_limits: cfg.global_limits,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MuxCloseInfo {
    pub code: u16,
    pub reason: String,
    pub replaced: bool,
}

enum WriteCmd {
    Data(Vec<u8>),
    Fin,
}

struct StreamState {
    status: StreamStatus,
    send_window: u32,
    recv_window: u32,
    consumed_since_credit: u32,
    outbound: VecDeque<Vec<u8>>,
    outbound_offset: usize,
    outbound_bytes: usize,
    outbound_fin_pending: bool,
    outbound_fin_sent: bool,
    inbound_fin_received: bool,
    inbound_pending_bytes: usize,
    in_round_robin: bool,
    writer_tx: Option<mpsc::UnboundedSender<WriteCmd>>,
    connect_abort: Option<tokio::task::AbortHandle>,
    read_abort: Option<tokio::task::AbortHandle>,
    write_abort: Option<tokio::task::AbortHandle>,
    capacity: Arc<Notify>,
    paused: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamStatus {
    Connecting,
    Open,
    Closed,
}

struct MuxInner {
    streams: HashMap<u32, StreamState>,
    round_robin: VecDeque<u32>,
    control: VecDeque<Vec<u8>>,
    attachment_bytes: usize,
    pending_connects: usize,
    closed: bool,
    ping_counter: u64,
}

struct MuxShared {
    cfg: ServerMuxOptions,
    policy: AttachmentPolicy,
    socket: Arc<dyn MuxSocket>,
    send_lock: tokio::sync::Mutex<()>,
    inner: Mutex<MuxInner>,
    writer_notify: Notify,
    closed_tx: watch::Sender<Option<MuxCloseInfo>>,
    last_heard_ms: AtomicU64,
    heartbeat_enabled: AtomicBool,
}

impl MuxShared {
    fn reserve_bytes(&self, inner: &mut MuxInner, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        if inner.attachment_bytes + bytes > self.cfg.max_attachment_buffered_bytes {
            return false;
        }
        if !self.cfg.global_limits.try_reserve_bytes(bytes) {
            return false;
        }
        inner.attachment_bytes += bytes;
        true
    }

    fn release_bytes(&self, inner: &mut MuxInner, bytes: usize) {
        if bytes == 0 {
            return;
        }
        inner.attachment_bytes = inner.attachment_bytes.saturating_sub(bytes);
        self.cfg.global_limits.release_bytes(bytes);
    }

    fn enqueue_control(&self, inner: &mut MuxInner, frame: &Frame) {
        if inner.closed {
            return;
        }
        if let Ok(encoded) = encode_frame(frame) {
            inner.control.push_back(encoded);
            self.writer_notify.notify_one();
        }
    }

    fn mark_writable(&self, inner: &mut MuxInner, id: u32) {
        if inner.closed {
            return;
        }
        if let Some(stream) = inner.streams.get_mut(&id)
            && stream.status == StreamStatus::Open
            && !stream.in_round_robin
            && has_writable_output(stream)
        {
            stream.in_round_robin = true;
            inner.round_robin.push_back(id);
            self.writer_notify.notify_one();
        }
    }

    fn cleanup_stream(&self, inner: &mut MuxInner, id: u32, send_reset: Option<(u16, String)>) {
        let Some(mut stream) = inner.streams.remove(&id) else {
            return;
        };
        if stream.status == StreamStatus::Closed {
            return;
        }
        let was_connecting = stream.status == StreamStatus::Connecting;
        stream.status = StreamStatus::Closed;
        inner.round_robin.retain(|existing| *existing != id);
        self.cfg.global_limits.release_stream();
        if was_connecting {
            inner.pending_connects = inner.pending_connects.saturating_sub(1);
            self.cfg.global_limits.release_pending();
        }
        let inbound = stream.inbound_pending_bytes;
        stream.inbound_pending_bytes = 0;
        self.release_bytes(inner, inbound);
        let outbound = stream.outbound_bytes;
        stream.outbound_bytes = 0;
        stream.outbound.clear();
        self.release_bytes(inner, outbound);
        if let Some(handle) = stream.connect_abort.take() {
            handle.abort();
        }
        if let Some(handle) = stream.read_abort.take() {
            handle.abort();
        }
        if let Some(handle) = stream.write_abort.take() {
            handle.abort();
        }
        stream.writer_tx = None;
        stream.capacity.notify_waiters();
        if let Some((code, reason)) = send_reset
            && !inner.closed
        {
            self.enqueue_control(
                inner,
                &Frame::Reset {
                    stream_id: id,
                    code,
                    reason,
                },
            );
        }
    }

    fn maybe_finish(&self, inner: &mut MuxInner, id: u32) {
        let done = inner.streams.get(&id).is_some_and(|stream| {
            stream.status == StreamStatus::Open
                && stream.inbound_fin_received
                && stream.outbound_fin_sent
        });
        if done {
            self.cleanup_stream(inner, id, None);
        }
    }

    fn protocol_fail(self: &Arc<Self>, reason: &str) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.closed {
                return;
            }
            self.enqueue_control(
                &mut inner,
                &Frame::GoAway {
                    code: RESET_PROTOCOL_ERROR,
                    reason: reason.to_string(),
                },
            );
        }
        self.shutdown(1002, reason.to_string(), false);
    }

    fn shutdown(self: &Arc<Self>, code: u16, reason: String, terminate: bool) {
        let pending_control: Vec<Vec<u8>>;
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.closed {
                return;
            }
            inner.closed = true;
            let ids: Vec<u32> = inner.streams.keys().copied().collect();
            for id in ids {
                self.cleanup_stream(&mut inner, id, None);
            }
            pending_control = inner.control.drain(..).collect();
            inner.round_robin.clear();
        }
        self.heartbeat_enabled.store(false, Ordering::SeqCst);
        self.writer_notify.notify_waiters();
        let info = MuxCloseInfo {
            code,
            reason: reason.clone(),
            replaced: code == CLOSE_ATTACHMENT_REPLACED,
        };
        let _ = self.closed_tx.send(Some(info));
        let shared = self.clone();
        let close_reason = reason.chars().take(120).collect::<String>();
        tokio::spawn(async move {
            let _guard = shared.send_lock.lock().await;
            if terminate {
                (shared.socket.terminate()).await;
                return;
            }
            for frame in pending_control {
                if shared.socket.send_frame(frame).await.is_err() {
                    break;
                }
            }
            (shared.socket.close(code, close_reason)).await;
        });
    }

    fn next_outbound_frame(&self, inner: &mut MuxInner, allow_data: bool) -> Option<Vec<u8>> {
        if let Some(frame) = inner.control.pop_front() {
            return Some(frame);
        }
        if !allow_data {
            return None;
        }
        let count = inner.round_robin.len();
        for _ in 0..count {
            let id = inner.round_robin.pop_front()?;
            let Some(stream) = inner.streams.get(&id) else {
                continue;
            };
            let status = stream.status;
            let send_window = stream.send_window;
            let outbound_bytes = stream.outbound_bytes;
            if status != StreamStatus::Open {
                continue;
            }
            if outbound_bytes > 0 && send_window > 0 {
                let data;
                let take;
                let mut notify_capacity = false;
                {
                    let Some(stream) = inner.streams.get_mut(&id) else {
                        continue;
                    };
                    stream.in_round_robin = false;
                    let max_take = self.cfg.frame_chunk_bytes.min(stream.send_window as usize);
                    let available = stream.outbound.front()?.len() - stream.outbound_offset;
                    let slice_take = available.min(max_take);
                    {
                        let head = stream.outbound.front()?;
                        data = head[stream.outbound_offset..stream.outbound_offset + slice_take]
                            .to_vec();
                    }
                    if slice_take >= available {
                        stream.outbound.pop_front();
                        stream.outbound_offset = 0;
                    } else {
                        stream.outbound_offset += slice_take;
                    }
                    take = slice_take;
                    stream.outbound_bytes -= take;
                    stream.send_window -= take as u32;
                    if stream.paused
                        && stream.outbound_bytes <= self.cfg.stream_outbound_low_water_bytes
                        && stream.send_window > 0
                    {
                        stream.paused = false;
                        notify_capacity = true;
                    }
                    let more = has_writable_output(stream);
                    if more && !stream.in_round_robin {
                        stream.in_round_robin = true;
                        inner.round_robin.push_back(id);
                        self.writer_notify.notify_one();
                    }
                }
                self.release_bytes(inner, take);
                if notify_capacity && let Some(stream) = inner.streams.get(&id) {
                    stream.capacity.notify_waiters();
                }
                return encode_frame(&Frame::Data {
                    stream_id: id,
                    data,
                })
                .ok();
            }
            if outbound_bytes == 0 {
                let mut send_fin = false;
                if let Some(stream) = inner.streams.get_mut(&id) {
                    stream.in_round_robin = false;
                    if stream.outbound_bytes == 0
                        && stream.outbound_fin_pending
                        && !stream.outbound_fin_sent
                    {
                        stream.outbound_fin_sent = true;
                        send_fin = true;
                    }
                }
                if send_fin {
                    let encoded = encode_frame(&Frame::Fin { stream_id: id }).ok();
                    self.maybe_finish(inner, id);
                    return encoded;
                }
            }
        }
        None
    }

    fn handle_open(self: &Arc<Self>, frame: Frame) {
        let Frame::Open {
            stream_id,
            host,
            port,
            initial_window,
        } = frame
        else {
            return;
        };
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.closed {
            return;
        }
        if inner.streams.contains_key(&stream_id) {
            drop(inner);
            self.protocol_fail(&format!("Duplicate streamID {stream_id}."));
            return;
        }
        if inner.streams.len() >= self.cfg.max_streams
            || inner.pending_connects >= self.cfg.max_pending_connects
        {
            self.enqueue_control(
                &mut inner,
                &Frame::Reset {
                    stream_id,
                    code: RESET_LIMIT_EXCEEDED,
                    reason: "Browser attachment stream limit exceeded.".to_string(),
                },
            );
            return;
        }
        if !self.cfg.global_limits.try_acquire_stream() {
            self.enqueue_control(
                &mut inner,
                &Frame::Reset {
                    stream_id,
                    code: RESET_LIMIT_EXCEEDED,
                    reason: "Server browser stream capacity reached.".to_string(),
                },
            );
            return;
        }
        if !self.cfg.global_limits.try_acquire_pending() {
            self.cfg.global_limits.release_stream();
            self.enqueue_control(
                &mut inner,
                &Frame::Reset {
                    stream_id,
                    code: RESET_LIMIT_EXCEEDED,
                    reason: "Server pending connect capacity reached.".to_string(),
                },
            );
            return;
        }
        inner.pending_connects += 1;
        inner.streams.insert(
            stream_id,
            StreamState {
                status: StreamStatus::Connecting,
                send_window: initial_window,
                recv_window: self.cfg.stream_window_bytes,
                consumed_since_credit: 0,
                outbound: VecDeque::new(),
                outbound_offset: 0,
                outbound_bytes: 0,
                outbound_fin_pending: false,
                outbound_fin_sent: false,
                inbound_fin_received: false,
                inbound_pending_bytes: 0,
                in_round_robin: false,
                writer_tx: None,
                connect_abort: None,
                read_abort: None,
                write_abort: None,
                capacity: Arc::new(Notify::new()),
                paused: false,
            },
        );
        drop(inner);
        let shared = self.clone();
        let connect_task = tokio::spawn(async move {
            let result = shared
                .policy
                .resolve_and_connect(&host, port, shared.cfg.connect_timeout_ms)
                .await;
            let mut inner = shared.inner.lock().unwrap_or_else(|p| p.into_inner());
            let Some(state) = inner.streams.get(&stream_id) else {
                return;
            };
            if inner.closed || state.status != StreamStatus::Connecting {
                return;
            }
            match result {
                Ok(stream) => {
                    inner.pending_connects = inner.pending_connects.saturating_sub(1);
                    shared.cfg.global_limits.release_pending();
                    let recv_window = shared.cfg.stream_window_bytes;
                    if let Some(state) = inner.streams.get_mut(&stream_id) {
                        state.status = StreamStatus::Open;
                        state.recv_window = recv_window;
                    }
                    shared.enqueue_control(
                        &mut inner,
                        &Frame::Opened {
                            stream_id,
                            initial_window: recv_window,
                        },
                    );
                    let (read_half, write_half) = stream.into_split();
                    shared.start_stream_tasks(&mut inner, stream_id, read_half, write_half);
                }
                Err(error) => {
                    let code = if error.denied {
                        RESET_POLICY_DENIED
                    } else {
                        RESET_CONNECT_FAILED
                    };
                    let reason: String = error.message.chars().take(200).collect();
                    shared.cleanup_stream(&mut inner, stream_id, Some((code, reason)));
                }
            }
        });
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let store = inner
            .streams
            .get_mut(&stream_id)
            .filter(|state| state.status == StreamStatus::Connecting)
            .is_some();
        if store {
            if let Some(state) = inner.streams.get_mut(&stream_id) {
                state.connect_abort = Some(connect_task.abort_handle());
            }
        } else {
            connect_task.abort();
        }
    }

    fn start_stream_tasks(
        self: &Arc<Self>,
        inner: &mut MuxInner,
        stream_id: u32,
        mut read_half: OwnedReadHalf,
        mut write_half: OwnedWriteHalf,
    ) {
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<WriteCmd>();
        let Some(state) = inner.streams.get_mut(&stream_id) else {
            return;
        };
        let capacity = state.capacity.clone();
        let read_capacity = capacity.clone();
        state.writer_tx = Some(writer_tx);
        let shared_read = self.clone();
        let read_task = tokio::spawn(async move {
            let capacity = read_capacity;
            let mut buffer = vec![0u8; FRAME_DATA_CHUNK_BYTES * 2];
            loop {
                let n = match read_half.read(&mut buffer).await {
                    Ok(0) => {
                        let mut inner = shared_read.inner.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(state) = inner.streams.get_mut(&stream_id)
                            && state.status == StreamStatus::Open
                        {
                            state.outbound_fin_pending = true;
                            shared_read.mark_writable(&mut inner, stream_id);
                        }
                        return;
                    }
                    Ok(n) => n,
                    Err(error) => {
                        let mut inner = shared_read.inner.lock().unwrap_or_else(|p| p.into_inner());
                        if !inner.closed {
                            let reason: String = error.to_string().chars().take(200).collect();
                            shared_read.cleanup_stream(
                                &mut inner,
                                stream_id,
                                Some((RESET_INTERNAL_ERROR, reason)),
                            );
                        }
                        return;
                    }
                };
                let chunk = buffer[..n].to_vec();
                {
                    let mut inner = shared_read.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let Some(state) = inner.streams.get(&stream_id) else {
                        return;
                    };
                    if state.status != StreamStatus::Open {
                        return;
                    }
                    if !shared_read.reserve_bytes(&mut inner, n) {
                        let reason = "Attachment buffer limit exceeded.".to_string();
                        shared_read.cleanup_stream(
                            &mut inner,
                            stream_id,
                            Some((RESET_LIMIT_EXCEEDED, reason)),
                        );
                        return;
                    }
                    if let Some(state) = inner.streams.get_mut(&stream_id) {
                        state.outbound.push_back(chunk);
                        state.outbound_bytes += n;
                        let should_pause = state.outbound_bytes
                            >= shared_read.cfg.stream_outbound_high_water_bytes
                            || state.send_window == 0;
                        if should_pause {
                            state.paused = true;
                        }
                    }
                    shared_read.mark_writable(&mut inner, stream_id);
                }
                loop {
                    let notified = capacity.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    {
                        let inner = shared_read.inner.lock().unwrap_or_else(|p| p.into_inner());
                        let Some(state) = inner.streams.get(&stream_id) else {
                            return;
                        };
                        if state.status != StreamStatus::Open {
                            return;
                        }
                        if !state.paused
                            || (state.outbound_bytes
                                <= shared_read.cfg.stream_outbound_low_water_bytes
                                && state.send_window > 0)
                        {
                            if let Some(state) = inner.streams.get(&stream_id) {
                                let _ = state;
                            }
                            break;
                        }
                    }
                    notified.await;
                }
            }
        });
        let shared_write = self.clone();
        let write_capacity = capacity.clone();
        let write_task = tokio::spawn(async move {
            while let Some(command) = writer_rx.recv().await {
                match command {
                    WriteCmd::Data(data) => {
                        let len = data.len();
                        let write_result = write_half.write_all(&data).await;
                        let mut inner =
                            shared_write.inner.lock().unwrap_or_else(|p| p.into_inner());
                        let Some(state) = inner.streams.get_mut(&stream_id) else {
                            return;
                        };
                        if state.inbound_pending_bytes >= len {
                            state.inbound_pending_bytes -= len;
                        }
                        shared_write.release_bytes(&mut inner, len);
                        if let Err(error) = write_result {
                            if !inner.closed {
                                let reason: String = error.to_string().chars().take(200).collect();
                                shared_write.cleanup_stream(
                                    &mut inner,
                                    stream_id,
                                    Some((RESET_INTERNAL_ERROR, reason)),
                                );
                            }
                            return;
                        }
                        if let Some(state) = inner.streams.get_mut(&stream_id)
                            && state.status == StreamStatus::Open
                        {
                            state.consumed_since_credit =
                                state.consumed_since_credit.saturating_add(len as u32);
                            if !state.inbound_fin_received
                                && state.consumed_since_credit
                                    >= shared_write.cfg.credit_batch_bytes
                            {
                                let delta = state.consumed_since_credit;
                                state.consumed_since_credit = 0;
                                state.recv_window = state.recv_window.saturating_add(delta);
                                shared_write.enqueue_control(
                                    &mut inner,
                                    &Frame::WindowUpdate { stream_id, delta },
                                );
                            }
                        }
                    }
                    WriteCmd::Fin => {
                        let _ = write_half.shutdown().await;
                    }
                }
            }
            drop(write_half);
            drop(write_capacity);
        });
        if let Some(state) = inner.streams.get_mut(&stream_id) {
            state.read_abort = Some(read_task.abort_handle());
            state.write_abort = Some(write_task.abort_handle());
        }
    }

    fn handle_frame(self: &Arc<Self>, frame: Frame) {
        match frame {
            Frame::Open { .. } => self.handle_open(frame),
            Frame::Data { stream_id, data } => {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                let Some(state) = inner.streams.get(&stream_id) else {
                    return;
                };
                if state.status != StreamStatus::Open || state.inbound_fin_received {
                    self.cleanup_stream(
                        &mut inner,
                        stream_id,
                        Some((
                            RESET_PROTOCOL_ERROR,
                            "DATA on non-writable stream.".to_string(),
                        )),
                    );
                    return;
                }
                let len = data.len();
                if len > state.recv_window as usize {
                    self.cleanup_stream(
                        &mut inner,
                        stream_id,
                        Some((
                            RESET_PROTOCOL_ERROR,
                            "Stream receive window exceeded.".to_string(),
                        )),
                    );
                    return;
                }
                if !self.reserve_bytes(&mut inner, len) {
                    self.cleanup_stream(
                        &mut inner,
                        stream_id,
                        Some((
                            RESET_LIMIT_EXCEEDED,
                            "Attachment inbound buffer limit exceeded.".to_string(),
                        )),
                    );
                    return;
                }
                if let Some(state) = inner.streams.get_mut(&stream_id) {
                    state.recv_window -= len as u32;
                    state.inbound_pending_bytes += len;
                    if let Some(tx) = &state.writer_tx {
                        let _ = tx.send(WriteCmd::Data(data));
                    }
                }
            }
            Frame::WindowUpdate { stream_id, delta } => {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                let Some(state) = inner.streams.get_mut(&stream_id) else {
                    return;
                };
                if state.status == StreamStatus::Closed {
                    return;
                }
                if state.send_window as u64 + delta as u64 > MAX_STREAM_WINDOW_BYTES as u64 {
                    self.cleanup_stream(
                        &mut inner,
                        stream_id,
                        Some((RESET_PROTOCOL_ERROR, "Send window overflow.".to_string())),
                    );
                    return;
                }
                state.send_window += delta;
                let notify = state.capacity.clone();
                let unpause = state.paused
                    && state.outbound_bytes <= self.cfg.stream_outbound_low_water_bytes
                    && state.send_window > 0;
                if unpause {
                    state.paused = false;
                }
                let open = state.status == StreamStatus::Open;
                if open {
                    self.mark_writable(&mut inner, stream_id);
                }
                drop(inner);
                if unpause {
                    notify.notify_waiters();
                }
            }
            Frame::Fin { stream_id } => {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                let Some(state) = inner.streams.get_mut(&stream_id) else {
                    return;
                };
                if state.status != StreamStatus::Open || state.inbound_fin_received {
                    return;
                }
                state.inbound_fin_received = true;
                if let Some(tx) = &state.writer_tx {
                    let _ = tx.send(WriteCmd::Fin);
                }
                self.maybe_finish(&mut inner, stream_id);
            }
            Frame::Reset { stream_id, .. } => {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                self.cleanup_stream(&mut inner, stream_id, None);
            }
            Frame::Ping { token } => {
                let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                self.enqueue_control(&mut inner, &Frame::Pong { token });
            }
            Frame::Pong { .. } => {}
            Frame::GoAway { reason, .. } => {
                let reason = if reason.is_empty() {
                    "peer goaway".to_string()
                } else {
                    reason
                };
                self.shutdown(1000, reason, false);
            }
            Frame::Opened { .. } => {
                self.protocol_fail("Client may not send OPENED frames.");
            }
        }
    }
}

fn has_writable_output(stream: &StreamState) -> bool {
    if stream.status != StreamStatus::Open {
        return false;
    }
    if stream.outbound_bytes > 0 && stream.send_window > 0 {
        return true;
    }
    stream.outbound_bytes == 0 && stream.outbound_fin_pending && !stream.outbound_fin_sent
}

pub struct ServerMux {
    shared: Arc<MuxShared>,
    closed_rx: watch::Receiver<Option<MuxCloseInfo>>,
}

impl ServerMux {
    pub fn new(
        socket: Arc<dyn MuxSocket>,
        policy: AttachmentPolicy,
        options: ServerMuxOptions,
    ) -> Arc<Self> {
        let (closed_tx, closed_rx) = watch::channel(None);
        let heartbeat_interval = options.heartbeat_interval_ms;
        let heartbeat_timeout = options.heartbeat_timeout_ms;
        let shared = Arc::new(MuxShared {
            cfg: options,
            policy,
            socket: socket.clone(),
            send_lock: tokio::sync::Mutex::new(()),
            inner: Mutex::new(MuxInner {
                streams: HashMap::new(),
                round_robin: VecDeque::new(),
                control: VecDeque::new(),
                attachment_bytes: 0,
                pending_connects: 0,
                closed: false,
                ping_counter: 0,
            }),
            writer_notify: Notify::new(),
            closed_tx,
            last_heard_ms: AtomicU64::new(now_millis()),
            heartbeat_enabled: AtomicBool::new(true),
        });
        let writer_shared = shared.clone();
        tokio::spawn(async move {
            loop {
                let next_notified = writer_shared.writer_notify.notified();
                tokio::pin!(next_notified);
                next_notified.as_mut().enable();
                let (frame, waiting_for_drain) = {
                    let mut inner = writer_shared
                        .inner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if inner.closed {
                        return;
                    }
                    let buffered = writer_shared.socket.buffered_amount();
                    let allow_data = buffered < writer_shared.cfg.max_ws_buffered_bytes;
                    let frame = writer_shared.next_outbound_frame(&mut inner, allow_data);
                    let waiting = frame.is_none() && !allow_data && !inner.round_robin.is_empty();
                    (frame, waiting)
                };
                if let Some(frame) = frame {
                    let result = {
                        let _lock = writer_shared.send_lock.lock().await;
                        writer_shared.socket.send_frame(frame).await
                    };
                    if result.is_err() {
                        writer_shared.shutdown(1006, "write failed".to_string(), true);
                        return;
                    }
                    continue;
                }
                if waiting_for_drain {
                    // Upstream re-checks the WebSocket buffer every 4ms
                    // while DATA is paused.
                    let _ = tokio::time::timeout(Duration::from_millis(4), next_notified).await;
                } else {
                    next_notified.await;
                }
            }
        });
        if heartbeat_interval > 0 {
            let heartbeat_shared = shared.clone();
            let interval = heartbeat_interval;
            let timeout = heartbeat_timeout;
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(interval));
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    if !heartbeat_shared.heartbeat_enabled.load(Ordering::SeqCst) {
                        return;
                    }
                    let now = now_millis();
                    let last = heartbeat_shared.last_heard_ms.load(Ordering::SeqCst);
                    if now.saturating_sub(last) > timeout {
                        heartbeat_shared.shutdown(1001, "heartbeat timeout".to_string(), true);
                        return;
                    }
                    let socket = heartbeat_shared.socket.clone();
                    tokio::spawn(async move {
                        socket.ping().await;
                    });
                    let token: [u8; 8] = uuid::Uuid::new_v4().as_bytes()[..8]
                        .try_into()
                        .expect("8-byte token");
                    {
                        let mut inner = heartbeat_shared
                            .inner
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        inner.ping_counter += 1;
                        heartbeat_shared.enqueue_control(&mut inner, &Frame::Ping { token });
                    }
                }
            });
        }
        Arc::new(Self { shared, closed_rx })
    }

    pub fn handle_binary(&self, raw: &[u8]) {
        self.shared
            .last_heard_ms
            .store(now_millis(), Ordering::SeqCst);
        let frame = match decode_frame(raw) {
            Ok(frame) => frame,
            Err(error) => {
                self.shared.protocol_fail(&error.0);
                return;
            }
        };
        self.shared.handle_frame(frame);
    }

    pub fn handle_text(&self) {
        self.shared
            .protocol_fail("Text WebSocket frames are not permitted on browser stream tunnel.");
    }

    pub fn heard(&self) {
        self.shared
            .last_heard_ms
            .store(now_millis(), Ordering::SeqCst);
    }

    pub fn close(&self, code: u16, reason: &str) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.closed {
            return;
        }
        self.shared.enqueue_control(
            &mut inner,
            &Frame::GoAway {
                code: RESET_ATTACHMENT_CLOSED,
                reason: reason.to_string(),
            },
        );
        drop(inner);
        self.shared.shutdown(code, reason.to_string(), false);
    }

    pub async fn closed(&self) -> MuxCloseInfo {
        let mut rx = self.closed_rx.clone();
        loop {
            if let Some(info) = rx.borrow_and_update().clone() {
                return info;
            }
            if rx.changed().await.is_err() {
                return MuxCloseInfo {
                    code: 1006,
                    reason: "Browser tunnel closed.".to_string(),
                    replaced: false,
                };
            }
        }
    }

    pub fn peer_disconnected(&self) {
        self.shared
            .shutdown(1000, "Browser tunnel disconnected.".to_string(), false);
    }

    pub fn ws_closed(&self, code: u16, reason: String) {
        let terminate = code == 1006;
        self.shared.shutdown(code, reason, terminate);
    }

    pub fn is_closed(&self) -> bool {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .closed
    }

    pub fn active_streams(&self) -> usize {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .streams
            .len()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .attachment_bytes
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The reset-code default error messages (upstream `resetCodeMessage`).
pub fn reset_code_message(code: u16) -> &'static str {
    match code {
        RESET_CANCELLED => "Browser tunnel stream was cancelled.",
        RESET_CONNECT_FAILED => "Browser tunnel could not connect to the target.",
        RESET_POLICY_DENIED => "Target address is blocked by browser egress policy.",
        RESET_LIMIT_EXCEEDED => "Browser tunnel resource limit exceeded.",
        RESET_PROTOCOL_ERROR => "Browser tunnel protocol error.",
        RESET_ATTACHMENT_CLOSED => "Browser attachment was closed.",
        RESET_INTERNAL_ERROR => "Browser tunnel target socket error.",
        _ => "Browser tunnel target socket error.",
    }
}

/// Helper used by attachment owners mapping connect errors.
pub fn connect_reset_code(error: &EgressError) -> u16 {
    if error.denied {
        RESET_POLICY_DENIED
    } else {
        RESET_CONNECT_FAILED
    }
}

#[allow(dead_code)]
fn _keep_tcp_import(_: TcpStream) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_egress::{AttachmentPolicyOptions, make_policy};
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(super) struct MockSocket {
        frames: StdMutex<Vec<Vec<u8>>>,
        close: StdMutex<Option<(u16, String)>>,
        notify: Notify,
        buffered: std::sync::atomic::AtomicUsize,
        pings: std::sync::atomic::AtomicUsize,
    }

    impl MockSocket {
        pub(super) fn new() -> Arc<Self> {
            Arc::new(Self {
                frames: StdMutex::new(Vec::new()),
                close: StdMutex::new(None),
                notify: Notify::new(),
                buffered: std::sync::atomic::AtomicUsize::new(0),
                pings: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        pub(super) fn set_buffered(&self, bytes: usize) {
            self.buffered
                .store(bytes, std::sync::atomic::Ordering::SeqCst);
        }

        pub(super) fn ping_count(&self) -> usize {
            self.pings.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(super) async fn next_frame(&self) -> Frame {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let mut frames = self.frames.lock().unwrap();
                    if !frames.is_empty() {
                        let raw = frames.remove(0);
                        return decode_frame(&raw).expect("valid server frame");
                    }
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    panic!("timed out waiting for server frame");
                }
                let _ = tokio::time::timeout(remaining, notified).await;
            }
        }

        pub(super) async fn wait_close(&self) -> (u16, String) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(close) = self.close.lock().unwrap().clone() {
                    return close;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for close"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    impl MuxSocket for MockSocket {
        fn send_frame(
            &self,
            data: Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
            let result = {
                self.frames.lock().unwrap().push(data);
                self.notify.notify_waiters();
                Ok(())
            };
            Box::pin(async move { result })
        }

        fn close(&self, code: u16, reason: String) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            let mut slot = self.close.lock().unwrap();
            if slot.is_none() {
                *slot = Some((code, reason));
            }
            drop(slot);
            self.notify.notify_waiters();
            Box::pin(async {})
        }

        fn terminate(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            let mut slot = self.close.lock().unwrap();
            if slot.is_none() {
                *slot = Some((1006, "terminated".to_string()));
            }
            drop(slot);
            self.notify.notify_waiters();
            Box::pin(async {})
        }

        fn buffered_amount(&self) -> usize {
            self.buffered.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn ping(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            self.pings.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    pub(super) fn test_policy() -> AttachmentPolicy {
        make_policy(AttachmentPolicyOptions {
            allow_private_lan: Some(false),
            ..Default::default()
        })
    }

    fn mux_with(socket: Arc<MockSocket>, options: ServerMuxOptions) -> Arc<ServerMux> {
        ServerMux::new(socket, test_policy(), options)
    }

    pub(super) async fn echo_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (mut reader, mut writer) = stream.split();
                    let mut buffer = [0u8; 4096];
                    loop {
                        match reader.read(&mut buffer).await {
                            Ok(0) => break,
                            Ok(n) => {
                                if writer.write_all(&buffer[..n]).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = writer.shutdown().await;
                });
            }
        });
        port
    }

    pub(super) fn send(mux: &ServerMux, frame: Frame) {
        mux.handle_binary(&encode_frame(&frame).unwrap());
    }

    #[test]
    fn codec_round_trips_every_frame_and_rejects_malformed() {
        let frames = vec![
            Frame::Open {
                stream_id: 1,
                host: "localhost".into(),
                port: 8080,
                initial_window: 4096,
            },
            Frame::Opened {
                stream_id: 1,
                initial_window: 8192,
            },
            Frame::Data {
                stream_id: 2,
                data: vec![1, 2, 3],
            },
            Frame::WindowUpdate {
                stream_id: 2,
                delta: 1024,
            },
            Frame::Fin { stream_id: 2 },
            Frame::Reset {
                stream_id: 3,
                code: RESET_CANCELLED,
                reason: "bye".into(),
            },
            Frame::Ping { token: [7; 8] },
            Frame::Pong { token: [9; 8] },
            Frame::GoAway {
                code: RESET_PROTOCOL_ERROR,
                reason: "bad".into(),
            },
        ];
        for frame in frames {
            let raw = encode_frame(&frame).unwrap();
            assert_eq!(decode_frame(&raw).unwrap(), frame);
        }
        assert!(
            encode_frame(&Frame::Open {
                stream_id: 0,
                host: "localhost".into(),
                port: 80,
                initial_window: 4096,
            })
            .is_err()
        );
        assert!(
            encode_frame(&Frame::Open {
                stream_id: 1,
                host: "evil host".into(),
                port: 80,
                initial_window: 4096,
            })
            .is_err()
        );
        assert!(
            encode_frame(&Frame::Data {
                stream_id: 1,
                data: vec![],
            })
            .is_err()
        );
        assert!(decode_frame(&[1, 2, 3]).is_err());
        let mut bad_version = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
        bad_version[0] = 2;
        assert!(decode_frame(&bad_version).is_err());
        let mut unknown = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
        unknown[1] = 0x0a;
        assert!(decode_frame(&unknown).is_err());
        let mut mismatch = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
        mismatch.push(0);
        assert!(decode_frame(&mismatch).is_err());
        // Truncated reason UTF-8 is rejected on decode.
        let mut raw = encode_frame(&Frame::Reset {
            stream_id: 1,
            code: RESET_CANCELLED,
            reason: "é".into(),
        })
        .unwrap();
        raw.truncate(13);
        raw[6..10].copy_from_slice(&3u32.to_be_bytes());
        assert!(decode_frame(&raw).is_err());
    }

    #[tokio::test]
    async fn server_mux_opens_echoes_finishes_and_closes() {
        let port = echo_server().await;
        let socket = MockSocket::new();
        let mux = mux_with(
            socket.clone(),
            ServerMuxOptions {
                heartbeat_interval_ms: 0,
                ..Default::default()
            },
        );
        send(
            &mux,
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".into(),
                port,
                initial_window: 64 * 1024,
            },
        );
        match socket.next_frame().await {
            Frame::Opened {
                stream_id,
                initial_window,
            } => {
                assert_eq!(stream_id, 1);
                assert_eq!(initial_window, DEFAULT_STREAM_WINDOW_BYTES);
            }
            other => panic!("expected OPENED, got {other:?}"),
        }
        send(
            &mux,
            Frame::Data {
                stream_id: 1,
                data: b"hello".to_vec(),
            },
        );
        let mut echoed = Vec::new();
        while echoed.len() < 5 {
            match socket.next_frame().await {
                Frame::Data { stream_id, data } => {
                    assert_eq!(stream_id, 1);
                    echoed.extend_from_slice(&data);
                }
                other => panic!("expected DATA, got {other:?}"),
            }
        }
        assert_eq!(echoed, b"hello");
        send(&mux, Frame::Fin { stream_id: 1 });
        match socket.next_frame().await {
            Frame::Fin { stream_id } => assert_eq!(stream_id, 1),
            other => panic!("expected FIN, got {other:?}"),
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while mux.active_streams() != 0 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        mux.close(CLOSE_ATTACHMENT_CLOSED, "attachment closed");
        let info = tokio::time::timeout(Duration::from_secs(5), mux.closed())
            .await
            .unwrap();
        assert_eq!(info.code, CLOSE_ATTACHMENT_CLOSED);
        assert_eq!(info.reason, "attachment closed");
    }

    #[tokio::test]
    async fn server_mux_enforces_policy_limits_window_and_control() {
        let socket = MockSocket::new();
        let options = ServerMuxOptions::from_window(
            4096,
            Some(ServerMuxOptions {
                stream_window_bytes: 4096,
                credit_batch_bytes: 1024,
                max_streams: 1,
                heartbeat_interval_ms: 0,
                ..Default::default()
            }),
        );
        let mux = mux_with(socket.clone(), options);
        // Policy-denied metadata target.
        send(
            &mux,
            Frame::Open {
                stream_id: 1,
                host: "169.254.169.254".into(),
                port: 80,
                initial_window: 4096,
            },
        );
        match socket.next_frame().await {
            Frame::Reset {
                stream_id,
                code,
                reason,
            } => {
                assert_eq!(stream_id, 1);
                assert_eq!(code, RESET_POLICY_DENIED);
                assert_eq!(
                    reason,
                    "Target blocked by egress policy: reserved target address."
                );
            }
            other => panic!("expected policy RESET, got {other:?}"),
        }
        // Ping -> pong.
        send(&mux, Frame::Ping { token: [3; 8] });
        assert_eq!(socket.next_frame().await, Frame::Pong { token: [3; 8] });
        // Window cap enforced on inbound DATA for an open stream.
        let port = echo_server().await;
        send(
            &mux,
            Frame::Open {
                stream_id: 2,
                host: "127.0.0.1".into(),
                port,
                initial_window: 4096,
            },
        );
        let opened = socket.next_frame().await;
        assert!(matches!(opened, Frame::Opened { stream_id: 2, .. }));
        // Second stream denied by max_streams limit.
        send(
            &mux,
            Frame::Open {
                stream_id: 3,
                host: "127.0.0.1".into(),
                port,
                initial_window: 4096,
            },
        );
        match socket.next_frame().await {
            Frame::Reset {
                stream_id,
                code,
                reason,
            } => {
                assert_eq!(stream_id, 3);
                assert_eq!(code, RESET_LIMIT_EXCEEDED);
                assert_eq!(reason, "Browser attachment stream limit exceeded.");
            }
            other => panic!("expected limit RESET, got {other:?}"),
        }
        // DATA larger than the server receive window exceeds credit.
        // (4096 window; frame DATA up to 64 KiB would trigger RESET.)
        send(
            &mux,
            Frame::Data {
                stream_id: 2,
                data: vec![0u8; 5000],
            },
        );
        match socket.next_frame().await {
            Frame::Reset {
                stream_id,
                code,
                reason,
            } => {
                assert_eq!(stream_id, 2);
                assert_eq!(code, RESET_PROTOCOL_ERROR);
                assert_eq!(reason, "Stream receive window exceeded.");
            }
            other => panic!("expected window RESET, got {other:?}"),
        }
        // Text frames are a protocol failure.
        mux.handle_text();
        let _ = socket.next_frame().await;
        let (code, _) = socket.wait_close().await;
        assert_eq!(code, 1002);
    }

    #[tokio::test]
    async fn server_mux_emits_window_updates_and_duplicate_open_fails() {
        let port = echo_server().await;
        let socket = MockSocket::new();
        let options = ServerMuxOptions::from_window(
            4096,
            Some(ServerMuxOptions {
                stream_window_bytes: 4096,
                credit_batch_bytes: 1024,
                heartbeat_interval_ms: 0,
                ..Default::default()
            }),
        );
        let mux = mux_with(socket.clone(), options);
        send(
            &mux,
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".into(),
                port,
                initial_window: 64 * 1024,
            },
        );
        assert!(matches!(
            socket.next_frame().await,
            Frame::Opened { stream_id: 1, .. }
        ));
        send(
            &mux,
            Frame::Data {
                stream_id: 1,
                data: vec![0xab; 2000],
            },
        );
        let mut saw_update = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut echoed = 0usize;
        while (!saw_update || echoed < 2000) && tokio::time::Instant::now() < deadline {
            match socket.next_frame().await {
                Frame::Data { stream_id, data } => {
                    assert_eq!(stream_id, 1);
                    echoed += data.len();
                }
                Frame::WindowUpdate { stream_id, delta } => {
                    assert_eq!(stream_id, 1);
                    assert!(delta >= 1024);
                    saw_update = true;
                }
                _ => {}
            }
        }
        assert!(saw_update, "WINDOW_UPDATE was not emitted");
        assert_eq!(echoed, 2000);
        // Duplicate stream id is a protocol failure (GOAWAY + close 1002).
        send(
            &mux,
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".into(),
                port,
                initial_window: 4096,
            },
        );
        let mut saw_goaway = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_goaway && tokio::time::Instant::now() < deadline {
            if let Frame::GoAway { code, reason } = socket.next_frame().await {
                saw_goaway = true;
                assert_eq!(code, RESET_PROTOCOL_ERROR);
                assert_eq!(reason, "Duplicate streamID 1.");
            }
        }
        assert!(saw_goaway);
        let (close_code, _) = socket.wait_close().await;
        assert_eq!(close_code, 1002);
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    #[test]
    fn from_window_rederives_defaults_for_small_windows() {
        let cfg = ServerMuxOptions::from_window(
            4096,
            Some(ServerMuxOptions {
                stream_window_bytes: 4096,
                ..Default::default()
            }),
        );
        assert_eq!(cfg.stream_window_bytes, 4096);
        assert_eq!(cfg.credit_batch_bytes, 1024);
        assert_eq!(cfg.stream_outbound_high_water_bytes, 16 * 1024);
        assert_eq!(cfg.stream_outbound_low_water_bytes, 16 * 1024);
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::tests::{MockSocket, send, test_policy};
    use super::*;

    #[tokio::test]
    async fn heartbeat_pings_and_timeout_terminates() {
        let socket = MockSocket::new();
        let mux = ServerMux::new(
            socket.clone(),
            test_policy(),
            ServerMuxOptions {
                // Wide enough margins for heavily loaded CI so the first
                // ping is observed before the heartbeat timeout fires.
                heartbeat_interval_ms: 100,
                heartbeat_timeout_ms: 400,
                ..Default::default()
            },
        );
        let frame = tokio::time::timeout(Duration::from_secs(2), socket.next_frame())
            .await
            .expect("ping within deadline");
        assert!(matches!(frame, Frame::Ping { .. }), "{frame:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(socket.ping_count() >= 1, "heartbeat sends a WebSocket ping");
        let (code, reason) = tokio::time::timeout(Duration::from_secs(2), socket.wait_close())
            .await
            .expect("heartbeat timeout closes");
        assert_eq!(code, 1006);
        assert_eq!(reason, "terminated");
        let info = tokio::time::timeout(Duration::from_secs(2), mux.closed())
            .await
            .unwrap();
        assert_eq!(info.code, 1001);
        assert_eq!(info.reason, "heartbeat timeout");
    }

    #[tokio::test]
    async fn slow_websocket_buffer_pauses_data_while_control_flows() {
        use super::tests::echo_server;
        let port = echo_server().await;
        let socket = MockSocket::new();
        socket.set_buffered(MAX_WS_BUFFERED_BYTES);
        let mux = ServerMux::new(
            socket.clone(),
            test_policy(),
            ServerMuxOptions {
                heartbeat_interval_ms: 0,
                ..Default::default()
            },
        );
        // Control frames still flow while the WebSocket buffer is at/over cap.
        send(
            &mux,
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".into(),
                port,
                initial_window: 64 * 1024,
            },
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), socket.next_frame())
                .await
                .expect("OPENED control frame"),
            Frame::Opened { stream_id: 1, .. }
        ));
        send(&mux, Frame::Ping { token: [3; 8] });
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), socket.next_frame())
                .await
                .expect("PONG control frame"),
            Frame::Pong { .. }
        ));
        // DATA is paused while buffered >= cap even when outbound data exists.
        send(
            &mux,
            Frame::Data {
                stream_id: 1,
                data: vec![0xcd; 2000],
            },
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !matches!(
                tokio::time::timeout(Duration::from_millis(60), socket.next_frame()).await,
                Ok(Frame::Data { .. })
            ),
            "DATA must pause while socket buffer is over the cap"
        );
        // Once the peer drains the buffer, DATA resumes on the drain retry.
        socket.set_buffered(0);
        let mut echoed = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while echoed < 2000 && tokio::time::Instant::now() < deadline {
            if let Frame::Data { stream_id: 1, data } = socket.next_frame().await {
                echoed += data.len();
            }
        }
        assert_eq!(echoed, 2000);
    }

    #[tokio::test]
    async fn reserved_local_port_is_policy_denied() {
        use crate::browser_egress::{AttachmentPolicyOptions, make_policy};
        use std::collections::HashSet;
        let socket = MockSocket::new();
        let policy = make_policy(AttachmentPolicyOptions {
            reserved_local_ports: Some(Arc::new(|| HashSet::from([4242u16]))),
            ..Default::default()
        });
        let mux = ServerMux::new(
            socket.clone(),
            policy,
            ServerMuxOptions {
                heartbeat_interval_ms: 0,
                ..Default::default()
            },
        );
        send(
            &mux,
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".into(),
                port: 4242,
                initial_window: 4096,
            },
        );
        match socket.next_frame().await {
            Frame::Reset { code, reason, .. } => {
                assert_eq!(code, RESET_POLICY_DENIED);
                assert_eq!(
                    reason,
                    "Target blocked by egress policy: protected local port."
                );
            }
            other => panic!("expected policy RESET, got {other:?}"),
        }
    }
}
