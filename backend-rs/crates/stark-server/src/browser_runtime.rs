//! Browser attachment owner (upstream `plugin-browser`'s
//! `connection.ts` attachment lifecycle + `tunnel.ts` legacy tunnel
//! pool): registers the `experimental.browser` RPC definition,
//! keeps live session attachments with per-attachment egress policy
//! and tunnel pools, mints single-use tunnel WebSocket tickets, and
//! hands upgraded sockets to the StreamMux server.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

use stark_core::plugins::{RpcFailure, RpcHandler, rpc_register};

use crate::browser_egress::{
    AttachmentPolicy, AttachmentPolicyOptions, PinStore, default_pin_store, make_policy,
};
use crate::browser_stream::{
    CLOSE_ATTACHMENT_CLOSED, CLOSE_ATTACHMENT_REPLACED, MuxSocket, ServerMux, ServerMuxOptions,
    connect_reset_code,
};
use crate::browser_tunnel;

const MAX_TUNNELS: usize = 64;
const TUNNEL_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_CAPABILITY: &str = "tunnel.ws.v1";

struct Attachment {
    session_id: String,
    connection_id: String,
    attempt: u64,
    stream_enabled: bool,
    policy: AttachmentPolicy,
    disposed: Mutex<bool>,
    stream: Mutex<Option<Arc<ServerMux>>>,
    tunnels: TunnelPool,
    closed_tx: watch::Sender<Option<String>>,
    state: Mutex<Value>,
}

impl Attachment {
    fn is_disposed(&self) -> bool {
        *self.disposed.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct TunnelEntry {
    read: tokio::sync::Mutex<tokio::net::tcp::OwnedReadHalf>,
    write: tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>,
    reading: std::sync::atomic::AtomicBool,
    read_ended: std::sync::atomic::AtomicBool,
    write_ended: std::sync::atomic::AtomicBool,
    close_error: Mutex<Option<String>>,
}

struct TunnelPool {
    tunnels: Mutex<HashMap<String, Arc<TunnelEntry>>>,
}

impl TunnelPool {
    fn new() -> Self {
        Self {
            tunnels: Mutex::new(HashMap::new()),
        }
    }

    fn dispose(&self) {
        self.tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    fn remove(&self, id: &str) -> Option<Arc<TunnelEntry>> {
        self.tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
    }

    fn maybe_evict(&self, id: &str, entry: &TunnelEntry) {
        let read_ended = entry.read_ended.load(std::sync::atomic::Ordering::SeqCst);
        let write_ended = entry.write_ended.load(std::sync::atomic::Ordering::SeqCst);
        if read_ended && write_ended {
            self.remove(id);
        }
    }

    async fn open(
        &self,
        policy: Option<&AttachmentPolicy>,
        host: &str,
        port: u16,
    ) -> Result<String, String> {
        {
            let tunnels = self.tunnels.lock().unwrap_or_else(|p| p.into_inner());
            if tunnels.len() >= MAX_TUNNELS {
                return Err(format!(
                    "Browser attachment has reached its {MAX_TUNNELS}-connection limit."
                ));
            }
        }
        let socket = match policy {
            Some(policy) => policy
                .resolve_and_connect(host, port, 10_000)
                .await
                .map_err(|error| error.message)?,
            None => {
                let host = host.trim().trim_matches('[').trim_end_matches(']');
                let target = format!("{host}:{port}");
                tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&target))
                    .await
                    .map_err(|_| "Browser tunnel target connection timed out.".to_string())?
                    .map_err(|error| error.to_string())?
            }
        };
        let _ = socket.set_nodelay(true);
        let (read, write) = socket.into_split();
        let id = uuid::Uuid::new_v4().to_string();
        let entry = Arc::new(TunnelEntry {
            read: tokio::sync::Mutex::new(read),
            write: tokio::sync::Mutex::new(write),
            reading: std::sync::atomic::AtomicBool::new(false),
            read_ended: std::sync::atomic::AtomicBool::new(false),
            write_ended: std::sync::atomic::AtomicBool::new(false),
            close_error: Mutex::new(None),
        });
        self.tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.clone(), entry);
        Ok(id)
    }

    fn get(&self, id: &str) -> Option<Arc<TunnelEntry>> {
        self.tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .cloned()
    }

    async fn read(&self, id: &str) -> Result<(Vec<u8>, bool), String> {
        let entry = self
            .get(id)
            .ok_or_else(|| "Browser tunnel is closed or unknown.".to_string())?;
        if entry
            .reading
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err("Only one read may be pending per browser tunnel.".to_string());
        }
        if let Some(error) = entry
            .close_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            entry
                .reading
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return Err(error);
        }
        let mut read = entry.read.lock().await;
        let mut buffer = vec![0u8; TUNNEL_CHUNK_BYTES];
        let result = match read.read(&mut buffer).await {
            Ok(0) => {
                entry
                    .read_ended
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok((Vec::new(), true))
            }
            Ok(n) => {
                buffer.truncate(n);
                Ok((buffer, false))
            }
            Err(error) => {
                let message = format!("Browser tunnel read failed: {error}");
                *entry.close_error.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(message.clone());
                Err(message)
            }
        };
        drop(read);
        entry
            .reading
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if result.is_err() {
            self.remove(id);
        } else {
            self.maybe_evict(id, &entry);
        }
        result
    }

    async fn write(&self, id: &str, data: Vec<u8>, end: bool) -> Result<(), String> {
        let entry = self
            .get(id)
            .ok_or_else(|| "Browser tunnel is not writable.".to_string())?;
        if entry.write_ended.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Browser tunnel is not writable.".to_string());
        }
        let mut write = entry.write.lock().await;
        let result = if end {
            let result = write.write_all(&data).await;
            match result {
                Ok(()) => write.shutdown().await.map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            }
        } else {
            write
                .write_all(&data)
                .await
                .map_err(|error| error.to_string())
        };
        drop(write);
        match result {
            Ok(()) => {
                if end {
                    entry
                        .write_ended
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                self.maybe_evict(id, &entry);
                Ok(())
            }
            Err(error) => {
                *entry.close_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(error.clone());
                self.remove(id);
                Err(error)
            }
        }
    }

    fn close(&self, id: &str) {
        self.remove(id);
    }
}

pub(crate) struct BrowserRuntime {
    store: stark_store::ChatStore,
    directory: String,
    gateway: Arc<browser_tunnel::BrowserTunnelGateway>,
    pin_store: Arc<PinStore>,
    sessions: Mutex<HashMap<String, Arc<Attachment>>>,
    attempts: AtomicU64,
}

impl BrowserRuntime {
    fn live_attachment(&self, session_id: &str, connection_id: &str) -> Option<Arc<Attachment>> {
        let attachment = self
            .sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(session_id)
            .cloned()?;
        if attachment.connection_id == connection_id && !attachment.is_disposed() {
            Some(attachment)
        } else {
            None
        }
    }

    fn close_attachment(self: &Arc<Self>, attachment: &Arc<Attachment>, outcome: &str) {
        {
            let mut disposed = attachment
                .disposed
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if *disposed {
                return;
            }
            *disposed = true;
        }
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
            if sessions
                .get(&attachment.session_id)
                .is_some_and(|current| current.attempt == attachment.attempt)
            {
                sessions.remove(&attachment.session_id);
            }
        }
        self.gateway.revoke_attachment(
            &attachment.session_id,
            &attachment.connection_id,
            attachment.attempt as i64,
        );
        let code = if outcome == "replaced" {
            CLOSE_ATTACHMENT_REPLACED
        } else {
            CLOSE_ATTACHMENT_CLOSED
        };
        let reason = if outcome == "replaced" {
            "replaced"
        } else {
            "closed"
        };
        let stream = attachment
            .stream
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(stream) = stream {
            stream.close(code, reason);
        }
        attachment.tunnels.dispose();
        let _ = attachment.closed_tx.send(Some(outcome.to_string()));
    }

    fn dropped_attach(self: &Arc<Self>, attachment: &Arc<Attachment>) {
        if attachment.is_disposed() {
            return;
        }
        let has_stream = attachment
            .stream
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        if has_stream {
            return;
        }
        self.close_attachment(attachment, "closed");
    }
}

struct AttachGuard {
    runtime: Arc<BrowserRuntime>,
    attachment: Arc<Attachment>,
    completed: bool,
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.runtime.dropped_attach(&self.attachment);
        }
    }
}

fn unavailable(message: impl Into<String>) -> RpcFailure {
    RpcFailure::new("unavailable", message)
}

fn input_str(input: &Value, key: &str) -> Option<String> {
    input.get(key).and_then(Value::as_str).map(str::to_string)
}

struct AxumMuxSocket {
    sink: Arc<tokio::sync::Mutex<futures_util::stream::SplitSink<WebSocket, Message>>>,
}

impl MuxSocket for AxumMuxSocket {
    fn send_frame(
        &self,
        data: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let data = data.into();
        let sink = self.sink.clone();
        Box::pin(async move {
            let mut sink = sink.lock().await;
            sink.send(Message::Binary(data))
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn close(&self, code: u16, reason: String) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let sink = self.sink.clone();
        Box::pin(async move {
            let mut sink = sink.lock().await;
            let _ = sink
                .send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await;
            let _ = sink.close().await;
        })
    }
}

/// Registers the `experimental.browser` RPC definition and returns
/// the process-global attachment runtime.
pub(crate) fn register(state: crate::ServerState) -> Arc<BrowserRuntime> {
    static RUNTIME: OnceLock<Arc<BrowserRuntime>> = OnceLock::new();
    if let Some(existing) = RUNTIME.get() {
        return existing.clone();
    }
    let gateway = browser_tunnel::gateway();
    let runtime = Arc::new(BrowserRuntime {
        store: state.store.clone(),
        directory: state.harness_root.to_string_lossy().to_string(),
        gateway: gateway.clone(),
        pin_store: default_pin_store(),
        sessions: Mutex::new(HashMap::new()),
        attempts: AtomicU64::new(0),
    });
    let _ = RUNTIME.set(runtime.clone());
    let mut methods: std::collections::BTreeMap<String, RpcHandler> =
        std::collections::BTreeMap::new();

    methods.insert("attach".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move {
                let session_id = input_str(&input, "sessionID")
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| unavailable("Session not found."))?;
                let connection_id = input_str(&input, "connectionID")
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| unavailable("Browser is unavailable."))?;
                if input.get("version").and_then(Value::as_i64) != Some(4) {
                    return Err(unavailable("Browser is unavailable."));
                }
                match runtime.store.get_chat(&session_id).await {
                    Ok(Some(_)) => {}
                    _ => return Err(unavailable("Session not found.")),
                }
                let stream_enabled = stark_config::flags::enabled("browser_stream_tunnel");
                let attempt = runtime.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                let gateway = runtime.gateway.clone();
                let policy = make_policy(AttachmentPolicyOptions {
                    reserved_local_ports: Some(Arc::new(move || gateway.reserved_local_ports())),
                    pin_store: Some(runtime.pin_store.clone()),
                    ..AttachmentPolicyOptions::default()
                });
                let (closed_tx, mut closed_rx) = watch::channel(None);
                let attachment = Arc::new(Attachment {
                    session_id: session_id.clone(),
                    connection_id: connection_id.clone(),
                    attempt,
                    stream_enabled,
                    policy,
                    disposed: Mutex::new(false),
                    stream: Mutex::new(None),
                    tunnels: TunnelPool::new(),
                    closed_tx,
                    state: Mutex::new(Value::Null),
                });
                let previous = runtime
                    .sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(session_id.clone(), attachment.clone());
                if let Some(previous) = previous
                    && previous.attempt != attempt
                {
                    runtime.close_attachment(&previous, "replaced");
                }
                let mut guard = AttachGuard {
                    runtime: runtime.clone(),
                    attachment: attachment.clone(),
                    completed: false,
                };
                let mut control = json!({
                    "type": "attached",
                    "connectionID": connection_id,
                    "version": 4,
                });
                if stream_enabled {
                    control["capabilities"] = json!([STREAM_CAPABILITY]);
                }
                stark_core::plugins::emit_rpc_event("experimental.browser", "control", control);
                let outcome = loop {
                    if let Some(outcome) = closed_rx.borrow_and_update().clone() {
                        break outcome;
                    }
                    if closed_rx.changed().await.is_err() {
                        break "closed".to_string();
                    }
                };
                guard.completed = true;
                Ok(Value::String(outcome))
            })
        })
    });

    methods.insert("state".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move {
                let session_id = input_str(&input, "sessionID").unwrap_or_default();
                let connection_id = input_str(&input, "connectionID").unwrap_or_default();
                let Some(attachment) = runtime.live_attachment(&session_id, &connection_id) else {
                    return Err(unavailable("Browser is unavailable."));
                };
                *attachment.state.lock().unwrap_or_else(|p| p.into_inner()) =
                    input.get("state").cloned().unwrap_or(Value::Null);
                Ok(Value::Null)
            })
        })
    });

    methods.insert(
        "command".to_string(),
        Arc::new(|_input: Value| {
            Box::pin(async move { Err(unavailable("Browser request is no longer available.")) })
        }),
    );

    methods.insert("result".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move {
                let session_id = input_str(&input, "sessionID").unwrap_or_default();
                let connection_id = input_str(&input, "connectionID").unwrap_or_default();
                if runtime
                    .live_attachment(&session_id, &connection_id)
                    .is_none()
                {
                    return Err(unavailable("Browser is unavailable."));
                }
                Ok(Value::Null)
            })
        })
    });

    methods.insert(
        "tunnel.ticket".to_string(),
        {
            let runtime = runtime.clone();
            Arc::new(move |input: Value| {
                let runtime = runtime.clone();
                Box::pin(async move {
                    let session_id = input_str(&input, "sessionID").unwrap_or_default();
                    let connection_id = input_str(&input, "connectionID").unwrap_or_default();
                    let attachment = runtime
                        .live_attachment(&session_id, &connection_id)
                        .ok_or_else(|| {
                            unavailable(
                                "Browser attachment is unavailable; its network connections were closed.",
                            )
                        })?;
                    if !attachment.stream_enabled {
                        return Err(unavailable("Browser stream tunnel is disabled."));
                    }
                    if input.get("protocol").and_then(Value::as_i64) != Some(1) {
                        return Err(unavailable("Browser stream tunnel is disabled."));
                    }
                    let weak_runtime = Arc::downgrade(&runtime);
                    let attachment_for_upgrade = attachment.clone();
                    let gateway = runtime.gateway.clone();
                    let issued = gateway
                        .issue_ticket(browser_tunnel::TicketBinding {
                            directory: runtime.directory.clone(),
                            session_id: attachment.session_id.clone(),
                            connection_id: attachment.connection_id.clone(),
                            generation: attachment.attempt as i64,
                            protocol: 1,
                            on_upgrade: Arc::new(move |socket: WebSocket| {
                                let weak_runtime = weak_runtime.clone();
                                let attachment = attachment_for_upgrade.clone();
                                let policy = attachment.policy.clone();
                                Box::pin(async move {
                                    if attachment.is_disposed() {
                                        let mut socket = socket;
                                        let _ = socket
                                            .send(Message::Close(Some(CloseFrame {
                                                code: CLOSE_ATTACHMENT_CLOSED,
                                                reason: "attachment closed".into(),
                                            })))
                                            .await;
                                        return;
                                    }
                                    let (sink, mut receiver) = socket.split();
                                    let transport: Arc<dyn MuxSocket> =
                                        Arc::new(AxumMuxSocket {
                                            sink: Arc::new(tokio::sync::Mutex::new(sink)),
                                        });
                                    let mux = ServerMux::new(
                                        transport,
                                        policy,
                                        ServerMuxOptions::default(),
                                    );
                                    let previous = attachment
                                        .stream
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .replace(mux.clone());
                                    if let Some(previous) = previous {
                                        previous.close(
                                            CLOSE_ATTACHMENT_CLOSED,
                                            "superseded",
                                        );
                                    }
                                    let mux_reader = mux.clone();
                                    let reader = tokio::spawn(async move {
                                        while let Some(Ok(message)) = receiver.next().await {
                                            match message {
                                                Message::Binary(bytes) => {
                                                    mux_reader.handle_binary(&bytes);
                                                }
                                                Message::Text(_) => {
                                                    mux_reader.handle_text();
                                                }
                                                Message::Pong(_) => {
                                                    mux_reader.heard();
                                                }
                                                Message::Close(_) => break,
                                                _ => {}
                                            }
                                        }
                                        mux_reader.peer_disconnected();
                                    });
                                    let info = mux.closed().await;
                                    reader.abort();
                                    let mut slot = attachment
                                        .stream
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner());
                                    let is_current = slot
                                        .as_ref()
                                        .is_some_and(|current| Arc::ptr_eq(current, &mux));
                                    if is_current {
                                        *slot = None;
                                    }
                                    drop(slot);
                                    if !attachment.is_disposed()
                                        && is_current
                                        && let Some(runtime) = weak_runtime.upgrade()
                                    {
                                        runtime.close_attachment(
                                            &attachment,
                                            if info.replaced {
                                                "replaced"
                                            } else {
                                                "closed"
                                            },
                                        );
                                    }
                                })
                            }),
                        })
                        .map_err(unavailable)?;
                    Ok(json!({
                        "ticket": issued.ticket,
                        "expiresIn": issued.expires_in,
                        "protocol": 1,
                        "path": issued.path,
                    }))
                })
            })
        },
    );

    methods.insert(
        "tunnel.grant".to_string(),
        {
            let runtime = runtime.clone();
            Arc::new(move |input: Value| {
                let runtime = runtime.clone();
                Box::pin(async move {
                    let session_id = input_str(&input, "sessionID").unwrap_or_default();
                    let connection_id = input_str(&input, "connectionID").unwrap_or_default();
                    let attachment = runtime
                        .live_attachment(&session_id, &connection_id)
                        .ok_or_else(|| {
                            unavailable(
                                "Browser attachment is unavailable; its network connections were closed.",
                            )
                        })?;
                    if !attachment.stream_enabled {
                        return Err(unavailable("Browser stream tunnel is disabled."));
                    }
                    let target = input
                        .get("target")
                        .cloned()
                        .ok_or_else(|| unavailable("Invalid tunnel grant."))?;
                    let host = target
                        .get("host")
                        .and_then(Value::as_str)
                        .ok_or_else(|| unavailable("Invalid tunnel grant."))?;
                    let port = target
                        .get("port")
                        .and_then(Value::as_u64)
                        .and_then(|value| u16::try_from(value).ok())
                        .filter(|value| *value > 0)
                        .ok_or_else(|| unavailable("Invalid tunnel grant."))?;
                    let mut ports = Vec::new();
                    if let Some(extra) = input.get("ports").and_then(Value::as_array) {
                        for value in extra {
                            if let Some(port) = value
                                .as_u64()
                                .and_then(|port| u16::try_from(port).ok())
                            {
                                ports.push(port);
                            }
                        }
                    }
                    attachment
                        .policy
                        .grant(host, port, &ports)
                        .map_err(unavailable)?;
                    Ok(Value::Null)
                })
            })
        },
    );

    for method in ["tunnel.open", "tunnel.read", "tunnel.write", "tunnel.close"] {
        let runtime = runtime.clone();
        let method = method.to_string();
        methods.insert(
            method.clone(),
            Arc::new(move |input: Value| {
                let runtime = runtime.clone();
                let method = method.clone();
                Box::pin(async move {
                    let session_id = input_str(&input, "sessionID").unwrap_or_default();
                    let connection_id = input_str(&input, "connectionID").unwrap_or_default();
                    let attachment = runtime
                        .live_attachment(&session_id, &connection_id)
                        .ok_or_else(|| {
                            unavailable(
                                "Browser attachment is unavailable; its network connections were closed.",
                            )
                        })?;
                    let policy = if attachment.stream_enabled {
                        Some(attachment.policy.clone())
                    } else {
                        None
                    };
                    match method.as_str() {
                        "tunnel.open" => {
                            let target = input
                                .get("target")
                                .cloned()
                                .ok_or_else(|| unavailable("Invalid tunnel target."))?;
                            let host = target
                                .get("host")
                                .and_then(Value::as_str)
                                .ok_or_else(|| unavailable("Invalid tunnel target."))?;
                            let port = target
                                .get("port")
                                .and_then(Value::as_u64)
                                .and_then(|value| u16::try_from(value).ok())
                                .filter(|value| *value > 0)
                                .ok_or_else(|| unavailable("Invalid tunnel target."))?;
                            let id = attachment
                                .tunnels
                                .open(policy.as_ref(), host, port)
                                .await
                                .map_err(unavailable)?;
                            Ok(Value::String(id))
                        }
                        "tunnel.read" => {
                            let id = input_str(&input, "tunnelID")
                                .ok_or_else(|| unavailable("Browser tunnel is closed or unknown."))?;
                            let (data, eof) = attachment
                                .tunnels
                                .read(&id)
                                .await
                                .map_err(unavailable)?;
                            Ok(json!({
                                "data": base64::engine::general_purpose::STANDARD.encode(data),
                                "eof": eof,
                            }))
                        }
                        "tunnel.write" => {
                            let id = input_str(&input, "tunnelID")
                                .ok_or_else(|| unavailable("Browser tunnel is not writable."))?;
                            let data = match input.get("data") {
                                Some(Value::String(text)) => base64::engine::general_purpose::STANDARD
                                    .decode(text)
                                    .or_else(|_| {
                                        base64::engine::general_purpose::URL_SAFE_NO_PAD
                                            .decode(text)
                                    })
                                    .map_err(|_| unavailable("Invalid tunnel data."))?,
                                Some(Value::Array(items)) => items
                                    .iter()
                                    .filter_map(Value::as_u64)
                                    .map(|value| value as u8)
                                    .collect(),
                                _ => Vec::new(),
                            };
                            if data.len() > TUNNEL_CHUNK_BYTES {
                                return Err(unavailable("Invalid tunnel data."));
                            }
                            let end = input
                                .get("end")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            attachment
                                .tunnels
                                .write(&id, data, end)
                                .await
                                .map_err(unavailable)?;
                            Ok(Value::Null)
                        }
                        "tunnel.close" => {
                            let id = input_str(&input, "tunnelID")
                                .unwrap_or_default();
                            attachment.tunnels.close(&id);
                            Ok(Value::Null)
                        }
                        _ => Err(unavailable("Unknown tunnel method.")),
                    }
                })
            }),
        );
    }

    let _registration = rpc_register("experimental.browser", methods, &["control"]);
    std::mem::forget(_registration);
    runtime
}

#[allow(dead_code)]
fn _keep_err(error: &crate::browser_egress::EgressError) -> u16 {
    connect_reset_code(error)
}
