//! Browser attachment owner (upstream `plugin-browser`'s
//! `connection.ts` attachment lifecycle + `tunnel.ts` legacy tunnel
//! pool): registers the `experimental.browser` RPC definition,
//! keeps live session attachments with per-attachment egress policy
//! and tunnel pools, mints single-use tunnel WebSocket tickets, and
//! hands upgraded sockets to the StreamMux server.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use crate::browser_machine::{
    AttachmentOutcome, ConnectionEffect, ConnectionState, PERMISSION_SYNC_TIMEOUT_MS,
    REQUEST_TIMEOUT_MS, RequestSettlement, SessionEvent, SettlementError, create_connection_state,
    disconnected_after_dispatch, is_attached_connection, is_connection_disposed, select_attachment,
    select_next_attempt, select_pending_command, timed_out, transition_connection,
};
use crate::browser_stream::{
    CLOSE_ATTACHMENT_CLOSED, CLOSE_ATTACHMENT_REPLACED, MuxSocket, ServerMux, ServerMuxOptions,
    connect_reset_code,
};
use crate::browser_tunnel;

const MAX_TUNNELS: usize = 64;
const TUNNEL_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_CAPABILITY: &str = "tunnel.ws.v1";
const GRANT_PLUGIN_ID: &str = "opencode.browser";
const GRANT_PREFIX: &str = "grant:";
const BROWSER_ACCESS: [(&str, &str); 2] = [("browser", "*"), ("skill", "browser")];

fn is_grant_rule(rule: &Value) -> bool {
    if rule.get("effect").and_then(Value::as_str) != Some("allow") {
        return false;
    }
    let action = rule.get("action").and_then(Value::as_str).unwrap_or("");
    let resource = rule.get("resource").and_then(Value::as_str).unwrap_or("");
    BROWSER_ACCESS
        .iter()
        .any(|(a, r)| *a == action && *r == resource)
}

fn same_rule_fields(left: &Value, right: &Value) -> bool {
    ["action", "resource", "effect"]
        .iter()
        .all(|key| left.get(*key) == right.get(*key))
}

fn reconcile_browser_permissions(current: Option<&Value>, allow: bool) -> Option<Value> {
    let rules: Vec<Value> = current
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let kept: Vec<Value> = rules
        .iter()
        .filter(|rule| !is_grant_rule(rule))
        .cloned()
        .collect();
    let next: Vec<Value> = if allow {
        let mut next = kept;
        for (action, resource) in BROWSER_ACCESS {
            next.push(json!({
                "action": action,
                "resource": resource,
                "effect": "allow",
            }));
        }
        next
    } else {
        kept
    };
    let unchanged = next.len() == rules.len()
        && next
            .iter()
            .zip(rules.iter())
            .all(|(left, right)| same_rule_fields(left, right));
    if unchanged {
        None
    } else {
        Some(Value::Array(next))
    }
}

fn owner_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".to_string())
}

fn owner_running(owner: &Value) -> bool {
    let host = owner.get("host").and_then(Value::as_str).unwrap_or("");
    if host != owner_hostname() {
        return true;
    }
    let Some(pid) = owner.get("pid").and_then(Value::as_i64) else {
        return false;
    };
    #[cfg(unix)]
    {
        let result = unsafe { libc::kill(pid as i32, 0) };
        if result == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        if pid <= 0 || pid > u32::MAX as i64 {
            return false;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handle: i32,
                process_id: u32,
            ) -> *mut std::ffi::c_void;
            fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
            fn GetLastError() -> u32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
        if handle.is_null() {
            // Access denied means the process exists but is protected.
            return unsafe { GetLastError() == 5 };
        }
        unsafe {
            CloseHandle(handle);
        }
        true
    }
}

struct Attachment {
    session_id: String,
    connection_id: String,
    attempt: u64,
    location: browser_tunnel::LocationRef,
    stream_enabled: bool,
    policy: AttachmentPolicy,
    disposed: AtomicBool,
    stream: Mutex<Option<Arc<ServerMux>>>,
    stream_attached: AtomicBool,
    tunnels: Arc<TunnelPool>,
    closed_tx: watch::Sender<Option<AttachmentOutcome>>,
}

impl Attachment {
    fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn set_disposed(&self) {
        self.disposed.store(true, Ordering::SeqCst);
    }
}

struct TunnelEntry {
    read: tokio::sync::Mutex<tokio::net::tcp::OwnedReadHalf>,
    write: tokio::sync::Mutex<tokio::net::tcp::OwnedWriteHalf>,
    reading: std::sync::atomic::AtomicBool,
    writing: std::sync::atomic::AtomicBool,
    read_ended: std::sync::atomic::AtomicBool,
    write_ended: std::sync::atomic::AtomicBool,
    closed: watch::Sender<bool>,
    close_error: Mutex<Option<String>>,
}

impl TunnelEntry {
    fn cancel(&self) {
        self.closed.send_replace(true);
    }

    fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }
}

enum TunnelSlot {
    Connecting,
    Open(Arc<TunnelEntry>),
}

struct TunnelPool {
    tunnels: Mutex<HashMap<String, TunnelSlot>>,
    closed: watch::Sender<bool>,
}

struct SlotReservation {
    pool: Arc<TunnelPool>,
    id: String,
    armed: bool,
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        if self.armed {
            self.pool.remove_slot(&self.id);
        }
    }
}

impl TunnelPool {
    fn new() -> Self {
        let (closed, _) = watch::channel(false);
        Self {
            tunnels: Mutex::new(HashMap::new()),
            closed,
        }
    }

    fn dispose(&self) {
        self.closed.send_replace(true);
        let entries: Vec<TunnelSlot> = self
            .tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in entries {
            if let TunnelSlot::Open(entry) = slot {
                entry.cancel();
            }
        }
    }

    fn remove_slot(&self, id: &str) -> Option<TunnelSlot> {
        self.tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
    }

    fn get(&self, id: &str) -> Option<Arc<TunnelEntry>> {
        match self
            .tunnels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
        {
            Some(TunnelSlot::Open(entry)) => Some(entry.clone()),
            _ => None,
        }
    }

    fn maybe_evict(&self, id: &str, entry: &TunnelEntry) {
        let read_ended = entry.read_ended.load(std::sync::atomic::Ordering::SeqCst);
        let write_ended = entry.write_ended.load(std::sync::atomic::Ordering::SeqCst);
        if read_ended && write_ended {
            self.remove_slot(id);
        }
    }

    async fn open(
        self: &Arc<Self>,
        policy: Option<&AttachmentPolicy>,
        host: &str,
        port: u16,
    ) -> Result<String, String> {
        let id = uuid::Uuid::new_v4().to_string();
        {
            let mut tunnels = self.tunnels.lock().unwrap_or_else(|p| p.into_inner());
            if tunnels.len() >= MAX_TUNNELS {
                return Err(format!(
                    "Browser attachment has reached its {MAX_TUNNELS}-connection limit."
                ));
            }
            tunnels.insert(id.clone(), TunnelSlot::Connecting);
        }
        let mut reservation = SlotReservation {
            pool: self.clone(),
            id: id.clone(),
            armed: true,
        };
        let mut pool_closed = self.closed.subscribe();
        if *pool_closed.borrow() {
            return Err("Browser attachment is closed.".to_string());
        }
        let connect_future = async {
            match policy {
                Some(policy) => policy
                    .resolve_and_connect(host, port, 10_000)
                    .await
                    .map_err(|error| error.message),
                None => {
                    let bare = host.trim().trim_matches('[').trim_end_matches(']');
                    let target = if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
                        std::net::SocketAddr::new(ip, port).to_string()
                    } else {
                        format!("{bare}:{port}")
                    };
                    match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&target))
                        .await
                    {
                        Ok(Ok(stream)) => Ok(stream),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(_) => Err("Browser tunnel target connection timed out.".to_string()),
                    }
                }
            }
        };
        let socket = tokio::select! {
            biased;
            _ = pool_closed.changed() => {
                return Err("Browser attachment is closed.".to_string());
            }
            result = connect_future => match result {
                Ok(socket) => socket,
                Err(error) => return Err(error),
            },
        };
        let _ = socket.set_nodelay(true);
        let (read, write) = socket.into_split();
        let (closed, _) = watch::channel(false);
        let entry = Arc::new(TunnelEntry {
            read: tokio::sync::Mutex::new(read),
            write: tokio::sync::Mutex::new(write),
            reading: std::sync::atomic::AtomicBool::new(false),
            writing: std::sync::atomic::AtomicBool::new(false),
            read_ended: std::sync::atomic::AtomicBool::new(false),
            write_ended: std::sync::atomic::AtomicBool::new(false),
            closed,
            close_error: Mutex::new(None),
        });
        {
            let mut tunnels = self.tunnels.lock().unwrap_or_else(|p| p.into_inner());
            match tunnels.get_mut(&id) {
                Some(slot @ TunnelSlot::Connecting) => {
                    *slot = TunnelSlot::Open(entry);
                }
                _ => {
                    return Err("Browser attachment is closed.".to_string());
                }
            }
        }
        reservation.armed = false;
        Ok(id)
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
        struct ReadGuard {
            entry: Arc<TunnelEntry>,
        }
        impl Drop for ReadGuard {
            fn drop(&mut self) {
                self.entry
                    .reading
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _read_guard = ReadGuard {
            entry: entry.clone(),
        };
        if let Some(error) = entry
            .close_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(error);
        }
        let mut closed = entry.closed.subscribe();
        if entry.is_closed() || *closed.borrow() {
            return Err("Browser tunnel is closed or unknown.".to_string());
        }
        let mut read = entry.read.lock().await;
        if entry.is_closed() || *closed.borrow() {
            return Err("Browser tunnel is closed or unknown.".to_string());
        }
        let mut buffer = vec![0u8; TUNNEL_CHUNK_BYTES];
        let result = tokio::select! {
            biased;
            _ = closed.changed() => Err("Browser tunnel is closed or unknown.".to_string()),
            result = read.read(&mut buffer) => match result {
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
            }
        };
        drop(read);
        if result.is_err() {
            entry.cancel();
            self.remove_slot(id);
        } else {
            self.maybe_evict(id, &entry);
        }
        result
    }

    async fn write(self: &Arc<Self>, id: &str, data: Vec<u8>, end: bool) -> Result<(), String> {
        let entry = self
            .get(id)
            .ok_or_else(|| "Browser tunnel is not writable.".to_string())?;
        if entry.write_ended.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Browser tunnel is not writable.".to_string());
        }
        if entry
            .writing
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err("Only one write may be pending per browser tunnel.".to_string());
        }
        struct WriteGuard {
            entry: Arc<TunnelEntry>,
            pool: Arc<TunnelPool>,
            id: String,
            completed: bool,
        }
        impl WriteGuard {
            fn complete(mut self) {
                self.completed = true;
                self.entry
                    .writing
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        impl Drop for WriteGuard {
            fn drop(&mut self) {
                if !self.completed {
                    self.entry
                        .writing
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    self.entry.cancel();
                    self.pool.remove_slot(&self.id);
                }
            }
        }
        let guard = WriteGuard {
            entry: entry.clone(),
            pool: self.clone(),
            id: id.to_string(),
            completed: false,
        };
        let mut closed = entry.closed.subscribe();
        if entry.is_closed() || *closed.borrow() {
            return Err("Browser tunnel is not writable.".to_string());
        }
        let mut write = entry.write.lock().await;
        if entry.is_closed()
            || *closed.borrow()
            || entry.write_ended.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("Browser tunnel is not writable.".to_string());
        }
        let result = tokio::select! {
            biased;
            _ = closed.changed() => Err("Browser tunnel is not writable.".to_string()),
            result = async {
                if end {
                    write.write_all(&data).await?;
                    write.shutdown().await?;
                    Ok::<(), std::io::Error>(())
                } else {
                    write.write_all(&data).await
                }
            } => result.map_err(|error| error.to_string()),
        };
        drop(write);
        match result {
            Ok(()) => {
                if end {
                    entry
                        .write_ended
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                guard.complete();
                self.maybe_evict(id, &entry);
                Ok(())
            }
            Err(error) => {
                *entry.close_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(error.clone());
                Err(error)
            }
        }
    }

    fn close(&self, id: &str) {
        if let Some(slot) = self.remove_slot(id)
            && let TunnelSlot::Open(entry) = slot
        {
            entry.cancel();
        }
    }
}

pub(crate) struct BrowserRuntime {
    store: stark_store::ChatStore,
    directory: String,
    gateway: Arc<browser_tunnel::BrowserTunnelGateway>,
    pin_store: Arc<PinStore>,
    machine: tokio::sync::Mutex<ConnectionState>,
    attachments: Mutex<HashMap<u64, Arc<Attachment>>>,
    requests: Mutex<HashMap<String, tokio::sync::oneshot::Sender<RequestSettlement>>>,
    reconcile_rx: watch::Receiver<bool>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct BrowserRequestError {
    pub message: String,
    pub code: Option<String>,
}

impl BrowserRuntime {
    async fn live_attachment(
        &self,
        session_id: &str,
        connection_id: &str,
    ) -> Option<Arc<Attachment>> {
        let attempt = {
            let machine = self.machine.lock().await;
            // An attachment is only live once its permission sync settled
            // (same rule as state/command/result); while Attaching the
            // session's permission rules are still being written.
            if !is_attached_connection(&machine, session_id, connection_id) {
                return None;
            }
            select_attachment(&machine, session_id, connection_id)?
        };
        let attachment = self
            .attachments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&attempt)
            .cloned()?;
        if attachment.is_disposed() {
            None
        } else {
            Some(attachment)
        }
    }

    async fn wait_reconciled(&self) {
        let mut rx = self.reconcile_rx.clone();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }

    async fn sync_permissions(&self, session_id: &str, allow: bool) -> Result<(), String> {
        let chat = match self.store.get_chat(session_id).await {
            Ok(Some(chat)) => Some(chat),
            Ok(None) => None,
            Err(error) => {
                if allow {
                    return Err(error.to_string());
                }
                None
            }
        };
        let key = format!("{GRANT_PREFIX}{session_id}");
        if allow {
            let Some(chat) = chat else {
                return Err("Session not found.".to_string());
            };
            let owner = json!({
                "host": owner_hostname(),
                "pid": std::process::id(),
                "location": {"directory": self.directory},
            });
            self.store
                .plugin_kv_set(GRANT_PLUGIN_ID, &key, &owner)
                .await
                .map_err(|error| error.to_string())?;
            if let Some(next) = reconcile_browser_permissions(chat.get("permissions"), true) {
                self.store
                    .set_chat_permissions(session_id, &next)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            return Ok(());
        }
        if let Some(chat) = chat
            && let Some(next) = reconcile_browser_permissions(chat.get("permissions"), false)
        {
            self.store
                .set_chat_permissions(session_id, &next)
                .await
                .map_err(|error| error.to_string())?;
        }
        let _ = self.store.plugin_kv_remove(GRANT_PLUGIN_ID, &key).await;
        Ok(())
    }

    async fn reconcile_stale_grants(self: &Arc<Self>) {
        let Ok(entries) = self
            .store
            .plugin_kv_scan(GRANT_PLUGIN_ID, GRANT_PREFIX)
            .await
        else {
            return;
        };
        for (key, owner) in entries {
            let directory = owner
                .get("location")
                .and_then(|location| location.get("directory"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if directory != self.directory || owner_running(&owner) {
                continue;
            }
            let session_id = key.strip_prefix(GRANT_PREFIX).unwrap_or("").to_string();
            if let Ok(Some(chat)) = self.store.get_chat(&session_id).await
                && let Some(next) = reconcile_browser_permissions(chat.get("permissions"), false)
            {
                let _ = self.store.set_chat_permissions(&session_id, &next).await;
            }
            let _ = self.store.plugin_kv_remove(GRANT_PLUGIN_ID, &key).await;
        }
    }

    fn perform(self: &Arc<Self>, effect: ConnectionEffect) {
        match effect {
            ConnectionEffect::SyncPermissions {
                session_id,
                attempt,
                allow,
            } => {
                let runtime = self.clone();
                tokio::spawn(async move {
                    let event = match tokio::time::timeout(
                        Duration::from_millis(PERMISSION_SYNC_TIMEOUT_MS),
                        runtime.sync_permissions(&session_id, allow),
                    )
                    .await
                    {
                        Ok(Ok(())) => SessionEvent::PermissionsSynced {
                            session_id: session_id.clone(),
                            attempt,
                        },
                        Ok(Err(error)) => SessionEvent::PermissionsFailed {
                            session_id: session_id.clone(),
                            attempt,
                            error: json!(error),
                        },
                        Err(_) => SessionEvent::PermissionsTimedOut {
                            session_id: session_id.clone(),
                            attempt,
                        },
                    };
                    runtime.dispatch(event).await;
                });
            }
            ConnectionEffect::CloseAttachment { attempt, outcome } => {
                self.close_attachment_effect(attempt, outcome);
            }
            ConnectionEffect::EmitControl { mut control } => {
                if control.get("type").and_then(Value::as_str) == Some("attached") {
                    let connection_id = control
                        .get("connectionID")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let live_enabled = self
                        .attachments
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .values()
                        .any(|attachment| {
                            !attachment.is_disposed()
                                && attachment.connection_id == connection_id
                                && attachment.stream_enabled
                        });
                    if live_enabled {
                        control["capabilities"] = json!([STREAM_CAPABILITY]);
                    }
                }
                stark_core::plugins::emit_rpc_event("experimental.browser", "control", control);
            }
            ConnectionEffect::DispatchCommand {
                connection_id,
                request_id,
                ..
            } => {
                stark_core::plugins::emit_rpc_event(
                    "experimental.browser",
                    "control",
                    json!({
                        "type": "command",
                        "connectionID": connection_id,
                        "requestID": request_id,
                    }),
                );
            }
            ConnectionEffect::SettleRequest {
                request_id,
                settlement,
            } => {
                let sender = self
                    .requests
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&request_id);
                if let Some(sender) = sender {
                    let _ = sender.send(settlement);
                }
            }
            ConnectionEffect::Warn { message, error } => {
                tracing::warn!(?error, "{message}");
            }
            ConnectionEffect::NotifyDrained => {}
        }
    }

    async fn dispatch(self: &Arc<Self>, event: SessionEvent) {
        let mut machine = self.machine.lock().await;
        let transition = transition_connection(
            std::mem::replace(&mut *machine, create_connection_state()),
            event,
        );
        *machine = transition.state;
        for effect in transition.effects {
            self.perform(effect);
        }
    }

    async fn attach_start(
        self: &Arc<Self>,
        session_id: &str,
        connection_id: &str,
        location: browser_tunnel::LocationRef,
        stream_enabled: bool,
        policy: AttachmentPolicy,
    ) -> (u64, watch::Receiver<Option<AttachmentOutcome>>) {
        let mut machine = self.machine.lock().await;
        let attempt = select_next_attempt(&machine);
        let (closed_tx, closed_rx) = watch::channel(None);
        let attachment = Arc::new(Attachment {
            session_id: session_id.to_string(),
            connection_id: connection_id.to_string(),
            attempt,
            location,
            stream_enabled,
            policy,
            disposed: AtomicBool::new(false),
            stream: Mutex::new(None),
            stream_attached: AtomicBool::new(false),
            tunnels: Arc::new(TunnelPool::new()),
            closed_tx,
        });
        self.attachments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(attempt, attachment);
        let transition = transition_connection(
            std::mem::replace(&mut *machine, create_connection_state()),
            SessionEvent::AttachStarted {
                session_id: session_id.to_string(),
                attempt,
                connection_id: connection_id.to_string(),
            },
        );
        *machine = transition.state;
        for effect in transition.effects {
            self.perform(effect);
        }
        (attempt, closed_rx)
    }

    fn close_attachment_effect(&self, attempt: u64, outcome: AttachmentOutcome) {
        let attachment = self
            .attachments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&attempt);
        let Some(attachment) = attachment else {
            return;
        };
        attachment.set_disposed();
        self.gateway.revoke_attachment(
            &attachment.session_id,
            &attachment.connection_id,
            attachment.attempt as i64,
        );
        let (code, reason) = if outcome == AttachmentOutcome::Replaced {
            (CLOSE_ATTACHMENT_REPLACED, "replaced")
        } else {
            (CLOSE_ATTACHMENT_CLOSED, "closed")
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
        let _ = attachment.closed_tx.send(Some(outcome));
    }

    async fn attach_dropped(self: &Arc<Self>, session_id: String, attempt: u64) {
        let attachment = self
            .attachments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&attempt)
            .cloned();
        if let Some(attachment) = attachment {
            let has_stream = attachment
                .stream
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some();
            if attachment.stream_attached.load(Ordering::SeqCst)
                && !attachment.is_disposed()
                && has_stream
            {
                return;
            }
        }
        self.dispatch(SessionEvent::AttachClosed {
            session_id,
            attempt,
        })
        .await;
    }

    async fn attach(self: &Arc<Self>, input: Value) -> Result<Value, RpcFailure> {
        let session_id = input_str(&input, "sessionID")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| unavailable("Session not found."))?;
        let connection_id = input_str(&input, "connectionID")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| unavailable("Browser is unavailable."))?;
        if input.get("version").and_then(Value::as_i64) != Some(4) {
            return Err(unavailable("Browser is unavailable."));
        }
        self.wait_reconciled().await;
        {
            let machine = self.machine.lock().await;
            if is_connection_disposed(&machine) {
                return Err(unavailable("Browser is unavailable."));
            }
        }
        let chat = match self.store.get_chat(&session_id).await {
            Ok(Some(chat)) => chat,
            _ => return Err(unavailable("Session not found.")),
        };
        // Sessions carry their location directory; tickets bind to the
        // attachment's location rather than one process-global directory.
        let session_directory = chat
            .get("workspacePath")
            .or_else(|| chat.get("workspace_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.directory.clone());
        let location = browser_tunnel::LocationRef::new(session_directory, None);
        let stream_enabled = stark_config::flags::enabled("browser_stream_tunnel");
        let gateway = self.gateway.clone();
        let policy = make_policy(AttachmentPolicyOptions {
            reserved_local_ports: Some(Arc::new(move || gateway.reserved_local_ports())),
            pin_store: Some(self.pin_store.clone()),
            ..AttachmentPolicyOptions::default()
        });
        let (attempt, mut closed_rx) = self
            .attach_start(
                &session_id,
                &connection_id,
                location,
                stream_enabled,
                policy,
            )
            .await;
        let mut guard = AttachGuard {
            runtime: self.clone(),
            session_id: session_id.clone(),
            attempt,
            armed: true,
        };
        let outcome = loop {
            if let Some(outcome) = *closed_rx.borrow_and_update() {
                break outcome;
            }
            if closed_rx.changed().await.is_err() {
                break AttachmentOutcome::Closed;
            }
        };
        guard.armed = false;
        if outcome != AttachmentOutcome::Replaced {
            // Keep the previous Stark contract: a closed or failed
            // attachment's revoke has settled before `attach` returns.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while self.has_session_entry(&session_id).await
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        match outcome {
            AttachmentOutcome::Closed => Ok(Value::String("closed".to_string())),
            AttachmentOutcome::Replaced => Ok(Value::String("replaced".to_string())),
            AttachmentOutcome::Unavailable => {
                Err(unavailable("Browser permissions could not be granted."))
            }
        }
    }

    async fn state_update(self: &Arc<Self>, input: Value) -> Result<Value, RpcFailure> {
        let session_id = input_str(&input, "sessionID").unwrap_or_default();
        let connection_id = input_str(&input, "connectionID").unwrap_or_default();
        {
            let machine = self.machine.lock().await;
            if !is_attached_connection(&machine, &session_id, &connection_id) {
                return Err(unavailable("Browser is unavailable."));
            }
        }
        self.dispatch(SessionEvent::StateUpdated {
            session_id,
            connection_id,
            browser_state: input.get("state").cloned().unwrap_or(Value::Null),
        })
        .await;
        Ok(Value::Null)
    }

    async fn command(&self, input: Value) -> Result<Value, RpcFailure> {
        let session_id = input_str(&input, "sessionID").unwrap_or_default();
        let connection_id = input_str(&input, "connectionID").unwrap_or_default();
        let request_id = input_str(&input, "requestID").unwrap_or_default();
        let machine = self.machine.lock().await;
        select_pending_command(&machine, &session_id, &connection_id, &request_id)
            .ok_or_else(|| unavailable("Browser request is no longer available."))
    }

    async fn result(self: &Arc<Self>, input: Value) -> Result<Value, RpcFailure> {
        let session_id = input_str(&input, "sessionID").unwrap_or_default();
        let connection_id = input_str(&input, "connectionID").unwrap_or_default();
        let request_id = input_str(&input, "requestID").unwrap_or_default();
        let outcome = input
            .get("outcome")
            .cloned()
            .ok_or_else(|| unavailable("Invalid browser outcome."))?;
        match outcome.get("type").and_then(Value::as_str) {
            Some("success") => {
                let valid = outcome
                    .get("result")
                    .filter(|result| result.is_object())
                    .is_some_and(|result| {
                        result.get("files").is_some_and(Value::is_array)
                            && result.get("value").is_some()
                    });
                if !valid {
                    return Err(unavailable("Invalid browser outcome."));
                }
            }
            Some("failure") => {
                if outcome.get("code").and_then(Value::as_str).is_none()
                    || outcome.get("message").and_then(Value::as_str).is_none()
                {
                    return Err(unavailable("Invalid browser outcome."));
                }
            }
            _ => return Err(unavailable("Invalid browser outcome.")),
        }
        {
            let machine = self.machine.lock().await;
            if !is_attached_connection(&machine, &session_id, &connection_id) {
                return Err(unavailable("Browser is unavailable."));
            }
        }
        self.dispatch(SessionEvent::RequestSettled {
            session_id,
            connection_id,
            request_id,
            outcome,
        })
        .await;
        Ok(Value::Null)
    }

    #[allow(dead_code)]
    pub(crate) async fn request(
        self: &Arc<Self>,
        session_id: &str,
        connection_id: &str,
        command: Value,
    ) -> Result<Value, BrowserRequestError> {
        self.request_with_timeout(
            session_id,
            connection_id,
            command,
            Duration::from_millis(REQUEST_TIMEOUT_MS),
        )
        .await
    }

    async fn request_with_timeout(
        self: &Arc<Self>,
        session_id: &str,
        connection_id: &str,
        command: Value,
        timeout: Duration,
    ) -> Result<Value, BrowserRequestError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let action_type = command
            .get("action")
            .and_then(|action| action.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        self.requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(request_id.clone(), tx);
        let mut guard = RequestCleanup {
            runtime: self.clone(),
            session_id: session_id.to_string(),
            connection_id: connection_id.to_string(),
            request_id: request_id.clone(),
            cancel_on_drop: true,
        };
        self.dispatch(SessionEvent::RequestStarted {
            session_id: session_id.to_string(),
            connection_id: connection_id.to_string(),
            request_id: request_id.clone(),
            command,
        })
        .await;
        let settlement = match tokio::time::timeout(timeout, &mut rx).await {
            Ok(Ok(settlement)) => settlement,
            Ok(Err(_)) => RequestSettlement::Err(disconnected_after_dispatch()),
            Err(_) => {
                self.dispatch(SessionEvent::RequestTimedOut {
                    session_id: session_id.to_string(),
                    connection_id: connection_id.to_string(),
                    request_id: request_id.clone(),
                })
                .await;
                match rx.await {
                    Ok(settlement) => settlement,
                    Err(_) => RequestSettlement::Err(timed_out(&action_type)),
                }
            }
        };
        guard.cancel_on_drop = false;
        match settlement {
            RequestSettlement::Ok(result) => Ok(result),
            RequestSettlement::Err(SettlementError { message, metadata }) => {
                Err(BrowserRequestError {
                    message,
                    code: metadata.and_then(|metadata| {
                        metadata
                            .get("code")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    }),
                })
            }
        }
    }

    async fn attached_connection(&self, session_id: &str) -> Option<String> {
        let machine = self.machine.lock().await;
        match machine.sessions().get(session_id) {
            Some(crate::browser_machine::SessionState::Attached { connection_id, .. }) => {
                Some(connection_id.clone())
            }
            _ => None,
        }
    }

    async fn has_session_entry(&self, session_id: &str) -> bool {
        self.machine
            .lock()
            .await
            .sessions()
            .contains_key(session_id)
    }

    /// A child session inherits its parent's browser rules but not its
    /// attachment. Revoke an inherited grant while the child's prompt is
    /// admitted, unless the child has an attachment of its own (upstream
    /// `session.hook("prompt")`). Serialized with attachment starts by
    /// holding the state lock across the permission write.
    pub(crate) async fn revoke_inherited_grant_for_prompt(&self, session_id: &str) {
        let machine = self.machine.lock().await;
        if machine.sessions().contains_key(session_id) {
            return;
        }
        let Ok(Some(chat)) = self.store.get_chat(session_id).await else {
            return;
        };
        let has_parent = chat
            .get("parentChatId")
            .or_else(|| chat.get("parent_chat_id"))
            .and_then(Value::as_str)
            .is_some_and(|parent| !parent.trim().is_empty());
        if !has_parent {
            return;
        }
        if let Some(next) = reconcile_browser_permissions(chat.get("permissions"), false) {
            let _ = self.store.set_chat_permissions(session_id, &next).await;
        }
    }
}

struct RequestCleanup {
    runtime: Arc<BrowserRuntime>,
    session_id: String,
    connection_id: String,
    request_id: String,
    cancel_on_drop: bool,
}

impl Drop for RequestCleanup {
    fn drop(&mut self) {
        self.runtime
            .requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.request_id);
        if !self.cancel_on_drop {
            return;
        }
        let runtime = self.runtime.clone();
        let session_id = self.session_id.clone();
        let connection_id = self.connection_id.clone();
        let request_id = self.request_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                runtime
                    .dispatch(SessionEvent::RequestCancelled {
                        session_id,
                        connection_id,
                        request_id,
                    })
                    .await;
            });
        }
    }
}

struct ServerBrowserDesktopBridge;

impl stark_tools::BrowserDesktopBridge for ServerBrowserDesktopBridge {
    fn attached<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let Some(runtime) = RUNTIME.get() else {
                return false;
            };
            runtime.attached_connection(session_id).await.is_some()
        })
    }

    fn request<'a>(
        &'a self,
        session_id: &'a str,
        command: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, stark_tools::BrowserDesktopError>> + Send + 'a>>
    {
        Box::pin(async move {
            let Some(runtime) = RUNTIME.get() else {
                return Err(stark_tools::BrowserDesktopError::not_attached());
            };
            let Some(connection_id) = runtime.attached_connection(session_id).await else {
                return Err(stark_tools::BrowserDesktopError::not_attached());
            };
            runtime
                .request(session_id, &connection_id, command)
                .await
                .map_err(|error| {
                    stark_tools::BrowserDesktopError::failed(error.message, error.code)
                })
        })
    }
}

static RUNTIME: OnceLock<Arc<BrowserRuntime>> = OnceLock::new();

fn valid_tunnel_target(input: &Value) -> Option<(String, u16)> {
    let target = input.get("target")?;
    let host = target.get("host")?.as_str()?;
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '%' | '-'))
    {
        return None;
    }
    let port = target.get("port")?.as_u64()?;
    if !(1..=65535).contains(&port) {
        return None;
    }
    Some((host.to_string(), port as u16))
}

struct AttachGuard {
    runtime: Arc<BrowserRuntime>,
    session_id: String,
    attempt: u64,
    armed: bool,
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let runtime = self.runtime.clone();
        let session_id = self.session_id.clone();
        let attempt = self.attempt;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                runtime.attach_dropped(session_id, attempt).await;
            });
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
    buffered: Arc<AtomicUsize>,
}

struct BufferedBytesGuard {
    counter: Arc<AtomicUsize>,
    bytes: usize,
}

impl Drop for BufferedBytesGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

impl MuxSocket for AxumMuxSocket {
    fn send_frame(
        &self,
        data: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        let bytes = data.len();
        let buffered = self.buffered.clone();
        let data = data.into();
        let sink = self.sink.clone();
        Box::pin(async move {
            buffered.fetch_add(bytes, Ordering::SeqCst);
            let _guard = BufferedBytesGuard {
                counter: buffered,
                bytes,
            };
            let mut sink = sink.lock().await;
            sink.send(Message::Binary(data))
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn buffered_amount(&self) -> usize {
        self.buffered.load(Ordering::SeqCst)
    }

    fn ping(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let sink = self.sink.clone();
        Box::pin(async move {
            let mut sink = sink.lock().await;
            let _ = sink.send(Message::Ping(Vec::new().into())).await;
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

    fn terminate(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let sink = self.sink.clone();
        Box::pin(async move {
            let mut sink = sink.lock().await;
            let _ = sink.close().await;
        })
    }
}

/// Session moved (or explicitly closed): close its attachment and
/// revoke its browser grant.
pub(crate) async fn close_session(session_id: &str) {
    let Some(runtime) = RUNTIME.get() else {
        return;
    };
    if runtime.has_session_entry(session_id).await {
        runtime
            .dispatch(SessionEvent::SessionMoved {
                session_id: session_id.to_string(),
            })
            .await;
    } else {
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.sync_permissions(session_id, false),
        )
        .await;
    }
}

/// Prompt admission for a child session: inherited browser grant rules
/// are revoked before the run starts (an existing attachment keeps them).
/// Callers without a registered runtime still reconcile child rules so
/// no run lists browser tools under a copied grant.
pub(crate) async fn revoke_inherited_grant_for_prompt(
    store: &stark_store::ChatStore,
    session_id: &str,
) {
    if let Some(runtime) = RUNTIME.get()
        && runtime.store.harness_root() == store.harness_root()
    {
        runtime.revoke_inherited_grant_for_prompt(session_id).await;
        return;
    }
    let Ok(Some(chat)) = store.get_chat(session_id).await else {
        return;
    };
    let has_parent = chat
        .get("parentChatId")
        .or_else(|| chat.get("parent_chat_id"))
        .and_then(Value::as_str)
        .is_some_and(|parent| !parent.trim().is_empty());
    if !has_parent {
        return;
    }
    if let Some(next) = reconcile_browser_permissions(chat.get("permissions"), false) {
        let _ = store.set_chat_permissions(session_id, &next).await;
    }
}

/// Session deleted: close its attachment without a revoke (the
/// session's permissions go with the row) and forget its grant owner.
pub(crate) async fn session_deleted(session_id: &str) {
    let Some(runtime) = RUNTIME.get() else {
        return;
    };
    runtime
        .dispatch(SessionEvent::SessionDeleted {
            session_id: session_id.to_string(),
        })
        .await;
    let _ = runtime
        .store
        .plugin_kv_remove(GRANT_PLUGIN_ID, &format!("{GRANT_PREFIX}{session_id}"))
        .await;
}

pub(crate) fn register(state: crate::ServerState) -> Arc<BrowserRuntime> {
    if let Some(existing) = RUNTIME.get() {
        return existing.clone();
    }
    let gateway = browser_tunnel::gateway();
    let (reconcile_tx, reconcile_rx) = watch::channel(false);
    let runtime = Arc::new(BrowserRuntime {
        store: state.store.clone(),
        directory: state.harness_root.to_string_lossy().to_string(),
        gateway: gateway.clone(),
        pin_store: default_pin_store(),
        machine: tokio::sync::Mutex::new(create_connection_state()),
        attachments: Mutex::new(HashMap::new()),
        requests: Mutex::new(HashMap::new()),
        reconcile_rx,
    });
    let _ = RUNTIME.set(runtime.clone());
    stark_tools::set_browser_desktop_bridge(Some(Arc::new(ServerBrowserDesktopBridge)));
    {
        let reconcile = runtime.clone();
        tokio::spawn(async move {
            reconcile.reconcile_stale_grants().await;
            let _ = reconcile_tx.send(true);
        });
    }
    let mut methods: std::collections::BTreeMap<String, RpcHandler> =
        std::collections::BTreeMap::new();

    methods.insert("attach".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move { runtime.attach(input).await })
        })
    });

    methods.insert("state".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move { runtime.state_update(input).await })
        })
    });

    methods.insert("command".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move { runtime.command(input).await })
        })
    });

    methods.insert("result".to_string(), {
        let runtime = runtime.clone();
        Arc::new(move |input: Value| {
            let runtime = runtime.clone();
            Box::pin(async move { runtime.result(input).await })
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
                        .await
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
                            location: attachment.location.clone(),
                            session_id: attachment.session_id.clone(),
                            connection_id: attachment.connection_id.clone(),
                            generation: attachment.attempt as i64,
                            protocol: 1,
                            on_upgrade: Arc::new(move |socket: WebSocket| {
                                let weak_runtime = weak_runtime.clone();
                                let attachment = attachment_for_upgrade.clone();
                                let policy = attachment.policy.clone();
                                Box::pin(async move {
                                    let still_current = {
                                        let runtime = weak_runtime.upgrade();
                                        runtime.as_ref().is_some_and(|runtime| {
                                            runtime
                                                .attachments
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .get(&attachment.attempt)
                                                .is_some_and(|current| {
                                                    Arc::ptr_eq(current, &attachment)
                                                })
                                        })
                                    };
                                    if attachment.is_disposed() || !still_current {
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
                                            buffered: Arc::new(AtomicUsize::new(0)),
                                        });
                                    let mux = ServerMux::new(
                                        transport,
                                        policy,
                                        ServerMuxOptions::default(),
                                    );
                                    let previous = {
                                        let mut slot = attachment
                                            .stream
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        if attachment.is_disposed() {
                                            None
                                        } else {
                                            attachment
                                                .stream_attached
                                                .store(true, Ordering::SeqCst);
                                            slot.replace(mux.clone())
                                        }
                                    };
                                    if attachment.is_disposed() {
                                        mux.close(
                                            CLOSE_ATTACHMENT_CLOSED,
                                            "attachment closed",
                                        );
                                        return;
                                    }
                                    if let Some(previous) = previous {
                                        previous.close(
                                            CLOSE_ATTACHMENT_CLOSED,
                                            "superseded",
                                        );
                                    }
                                    let mux_reader = mux.clone();
                                    let reader = tokio::spawn(async move {
                                        let mut close_code = 1000u16;
                                        let mut close_reason =
                                            "Browser tunnel disconnected.".to_string();
                                        loop {
                                            match receiver.next().await {
                                                Some(Ok(Message::Binary(bytes))) => {
                                                    mux_reader.handle_binary(&bytes);
                                                }
                                                Some(Ok(Message::Text(_))) => {
                                                    mux_reader.handle_text();
                                                }
                                                Some(Ok(Message::Pong(_))) => {
                                                    mux_reader.heard();
                                                }
                                                Some(Ok(Message::Ping(_))) => {
                                                    mux_reader.heard();
                                                }
                                                Some(Ok(Message::Close(Some(frame)))) => {
                                                    close_code = frame.code;
                                                    if !frame.reason.is_empty() {
                                                        close_reason = frame.reason.to_string();
                                                    }
                                                    break;
                                                }
                                                Some(Ok(Message::Close(None))) => break,
                                                Some(Err(_)) | None => {
                                                    close_code = 1006;
                                                    break;
                                                }
                                            }
                                        }
                                        mux_reader.ws_closed(close_code, close_reason);
                                    });
                                    let _info = mux.closed().await;
                                    reader.abort();
                                    let is_current = {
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
                                        is_current
                                    };
                                    if !attachment.is_disposed()
                                        && is_current
                                        && let Some(runtime) = weak_runtime.upgrade()
                                    {
                                        runtime
                                            .dispatch(SessionEvent::AttachClosed {
                                                session_id: attachment.session_id.clone(),
                                                attempt: attachment.attempt,
                                            })
                                            .await;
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
                        .await
                        .ok_or_else(|| {
                            unavailable(
                                "Browser attachment is unavailable; its network connections were closed.",
                            )
                        })?;
                    if !attachment.stream_enabled {
                        return Err(unavailable("Browser stream tunnel is disabled."));
                    }
                    let (host, port) = valid_tunnel_target(&input)
                        .ok_or_else(|| unavailable("Invalid tunnel grant."))?;
                    let mut ports = Vec::new();
                    if let Some(extra) = input.get("ports").and_then(Value::as_array) {
                        for value in extra {
                            let port = value
                                .as_u64()
                                .filter(|port| (1..=65535).contains(port))
                                .ok_or_else(|| unavailable("Invalid tunnel grant."))?;
                            ports.push(port as u16);
                        }
                    } else if input.get("ports").is_some_and(|value| !value.is_null()) {
                        return Err(unavailable("Invalid tunnel grant."));
                    }
                    attachment
                        .policy
                        .grant(&host, port, &ports)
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
                        .await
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
                            let (host, port) = valid_tunnel_target(&input)
                                .ok_or_else(|| unavailable("Invalid tunnel target."))?;
                            let id = attachment
                                .tunnels
                                .open(policy.as_ref(), &host, port)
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
                            let Some(text) = input.get("data").and_then(Value::as_str) else {
                                return Err(unavailable("Invalid tunnel data."));
                            };
                            let data = base64::engine::general_purpose::STANDARD
                                .decode(text)
                                .or_else(|_| {
                                    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text)
                                })
                                .map_err(|_| unavailable("Invalid tunnel data."))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn silent_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                sockets.push(stream);
            }
        });
        port
    }

    #[tokio::test]
    async fn tunnel_pool_enforces_limit_before_await_and_close_wakes_reads() {
        let port = silent_server().await;
        let pool = Arc::new(TunnelPool::new());
        let mut tasks = Vec::new();
        for _ in 0..65 {
            let pool = pool.clone();
            tasks.push(tokio::spawn(async move {
                pool.open(None, "127.0.0.1", port).await
            }));
        }
        let mut opened = Vec::new();
        let mut limit_errors = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                Ok(id) => opened.push(id),
                Err(error) => limit_errors.push(error),
            }
        }
        assert_eq!(opened.len(), MAX_TUNNELS);
        assert_eq!(limit_errors.len(), 1);
        assert_eq!(
            limit_errors[0],
            format!("Browser attachment has reached its {MAX_TUNNELS}-connection limit.")
        );
        // Closing a tunnel with a pending read wakes and fails the read.
        let read_pool = pool.clone();
        let id = opened[0].clone();
        let read_task = tokio::spawn(async move { read_pool.read(&id).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        pool.close(&opened[0]);
        let result = tokio::time::timeout(Duration::from_secs(5), read_task)
            .await
            .expect("close wakes pending read")
            .unwrap();
        assert!(result.is_err());
        // Disposal wakes every pending read.
        let mut reads = Vec::new();
        for id in opened.iter().skip(1).take(2) {
            let id = id.clone();
            let read_pool = pool.clone();
            reads.push(tokio::spawn(async move { read_pool.read(&id).await }));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        pool.dispose();
        for read in reads {
            let result = tokio::time::timeout(Duration::from_secs(5), read)
                .await
                .expect("dispose wakes pending reads")
                .unwrap();
            assert!(result.is_err());
        }
    }

    #[test]
    fn reconciles_browser_permission_rules_preserving_other_rules() {
        let current = json!([
            {"action": "bash", "resource": "*", "effect": "deny"},
            {"action": "browser", "resource": "*", "effect": "allow"},
            {"action": "skill", "resource": "browser", "effect": "allow"},
        ]);
        assert!(reconcile_browser_permissions(Some(&current), true).is_none());
        let removed = reconcile_browser_permissions(Some(&current), false).unwrap();
        assert_eq!(
            removed,
            json!([{"action": "bash", "resource": "*", "effect": "deny"}])
        );
        let granted = reconcile_browser_permissions(Some(&removed), true).unwrap();
        let rules = granted.as_array().unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0]["action"], "bash");
        assert_eq!(rules[1]["action"], "browser");
        assert_eq!(rules[2]["resource"], "browser");
        assert!(reconcile_browser_permissions(None, false).is_none());
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    async fn silent_listener() -> (tokio::net::TcpListener, u16) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    #[tokio::test]
    async fn cancelled_read_releases_flag_and_cancelled_open_releases_slot() {
        let (_listener, port) = silent_listener().await;
        let pool = Arc::new(TunnelPool::new());
        let id = pool.open(None, "127.0.0.1", port).await.unwrap();
        let p1 = pool.clone();
        let id1 = id.clone();
        let read1 = tokio::spawn(async move { p1.read(&id1).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        read1.abort();
        let _ = read1.await;

        let p2 = pool.clone();
        let id2 = id.clone();
        let read2 = tokio::spawn(async move { p2.read(&id2).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !read2.is_finished(),
            "read flag stayed set after cancelling a read"
        );
        pool.close(&id);
        let result = tokio::time::timeout(Duration::from_secs(5), read2)
            .await
            .expect("close wakes second read")
            .unwrap();
        let error = result.unwrap_err();
        assert!(
            !error.contains("Only one read"),
            "unexpected error: {error}"
        );

        let pool2 = Arc::new(TunnelPool::new());
        let p3 = pool2.clone();
        let opening = tokio::spawn(async move { p3.open(None, "10.255.255.1", 81).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        opening.abort();
        let _ = opening.await;
        assert!(
            pool2.tunnels.lock().unwrap().is_empty(),
            "cancelled open leaked a connecting slot"
        );
    }

    #[tokio::test]
    async fn tunnel_writes_are_single_and_interrupted_write_evicts() {
        let (listener, port) = silent_listener().await;
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let accepted_clone = accepted.clone();
        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted_clone
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(stream);
            }
        });
        let pool = Arc::new(TunnelPool::new());
        let id = pool.open(None, "127.0.0.1", port).await.unwrap();
        // Hold the socket write lock so a first write stays pending after
        // claiming the single-writer slot.
        let entry = pool.get(&id).unwrap();
        let write_lock = entry.write.lock().await;
        let p1 = pool.clone();
        let id1 = id.clone();
        let write1 = tokio::spawn(async move { p1.write(&id1, vec![1u8; 8], false).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let second = pool.write(&id, vec![1u8; 8], false).await;
        assert_eq!(
            second.unwrap_err(),
            "Only one write may be pending per browser tunnel."
        );
        drop(write_lock);
        write1.abort();
        let _ = write1.await;
        assert!(
            pool.get(&id).is_none(),
            "interrupted write must evict the tunnel"
        );

        // Write after a completed end=true is refused.
        let id2 = pool.open(None, "127.0.0.1", port).await.unwrap();
        pool.write(&id2, b"end".to_vec(), true).await.unwrap();
        let after_end = pool.write(&id2, b"x".to_vec(), false).await;
        assert_eq!(after_end.unwrap_err(), "Browser tunnel is not writable.");
        pool.close(&id2);

        // IPv6 legacy targets connect through a correctly formed address.
        if let Ok(v6) = tokio::net::TcpListener::bind("[::1]:0").await {
            let v6_port = v6.local_addr().unwrap().port();
            let v6_id = pool.open(None, "[::1]", v6_port).await;
            assert!(v6_id.is_ok(), "IPv6 legacy open failed: {v6_id:?}");
            pool.close(&v6_id.unwrap());
        }
        accept_task.abort();
    }
}

#[cfg(test)]
mod command_request_tests {
    use super::*;
    use crate::browser_machine::SessionState;

    async fn local_runtime() -> (tempfile::TempDir, Arc<BrowserRuntime>, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "Browser request test",
                "mock",
            )
            .await
            .unwrap();
        let session_id = chat["id"].as_str().unwrap().to_string();
        let (_tx, reconcile_rx) = watch::channel(true);
        let runtime = Arc::new(BrowserRuntime {
            store,
            directory: dir.path().to_string_lossy().to_string(),
            gateway: browser_tunnel::gateway().clone(),
            pin_store: default_pin_store(),
            machine: tokio::sync::Mutex::new(create_connection_state()),
            attachments: Mutex::new(HashMap::new()),
            requests: Mutex::new(HashMap::new()),
            reconcile_rx,
        });
        (dir, runtime, session_id)
    }

    async fn attach_for_test(
        runtime: &Arc<BrowserRuntime>,
        session_id: &str,
        connection_id: &str,
    ) -> u64 {
        let gateway = runtime.gateway.clone();
        let policy = make_policy(AttachmentPolicyOptions {
            reserved_local_ports: Some(Arc::new(move || gateway.reserved_local_ports())),
            pin_store: Some(runtime.pin_store.clone()),
            ..AttachmentPolicyOptions::default()
        });
        let location = browser_tunnel::LocationRef::new(runtime.directory.clone(), None);
        let (attempt, _closed_rx) = runtime
            .attach_start(session_id, connection_id, location, false, policy)
            .await;
        for _ in 0..500 {
            if is_attached_connection(&*runtime.machine.lock().await, session_id, connection_id) {
                return attempt;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("attachment did not reach attached");
    }

    async fn pending_ids(runtime: &Arc<BrowserRuntime>, session_id: &str) -> Vec<String> {
        match runtime.machine.lock().await.sessions().get(session_id) {
            Some(SessionState::Attached { pending, .. }) => {
                pending.iter().map(|(id, _)| id.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    async fn wait_pending(runtime: &Arc<BrowserRuntime>, session_id: &str) -> String {
        for _ in 0..1000 {
            if let Some(id) = pending_ids(runtime, session_id).await.first() {
                return id.clone();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("request never became pending");
    }

    #[tokio::test]
    async fn command_and_result_rpc_round_trip() {
        let (_dir, runtime, session_id) = local_runtime().await;
        let _attempt = attach_for_test(&runtime, &session_id, "conn-1").await;
        let updated = runtime
            .state_update(json!({
                "sessionID": session_id,
                "connectionID": "conn-1",
                "state": {"tabs": [{"id": "tab_1", "url": "https://example.com/"}], "focusedTabID": "tab_1"},
            }))
            .await;
        assert!(updated.is_ok(), "{updated:?}");
        let wrong = runtime
            .state_update(json!({
                "sessionID": session_id,
                "connectionID": "conn-2",
                "state": {"tabs": [], "focusedTabID": null},
            }))
            .await
            .unwrap_err();
        assert_eq!(wrong.message, "Browser is unavailable.");

        let command = json!({"action": {"type": "tabs.list"}, "files": []});
        let request_runtime = runtime.clone();
        let request_session = session_id.clone();
        let request_command = command.clone();
        let request = tokio::spawn(async move {
            request_runtime
                .request_with_timeout(
                    &request_session,
                    "conn-1",
                    request_command,
                    Duration::from_secs(5),
                )
                .await
        });
        let request_id = wait_pending(&runtime, &session_id).await;
        assert_eq!(
            pending_ids(&runtime, &session_id).await,
            vec![request_id.clone()]
        );
        let fetched = runtime
            .command(json!({
                "sessionID": session_id,
                "connectionID": "conn-1",
                "requestID": request_id,
            }))
            .await
            .expect("command returns pending request");
        assert_eq!(fetched, command);
        let wrong_connection = runtime
            .command(json!({
                "sessionID": session_id,
                "connectionID": "conn-2",
                "requestID": request_id,
            }))
            .await
            .unwrap_err();
        assert_eq!(
            wrong_connection.message,
            "Browser request is no longer available."
        );
        let invalid = runtime
            .result(json!({
                "sessionID": session_id,
                "connectionID": "conn-1",
                "requestID": request_id,
                "outcome": {"type": "success", "result": {"value": {}}},
            }))
            .await
            .unwrap_err();
        assert_eq!(invalid.message, "Invalid browser outcome.");
        let result_payload = json!({"value": {"tabs": []}, "files": []});
        let settled = runtime
            .result(json!({
                "sessionID": session_id,
                "connectionID": "conn-1",
                "requestID": request_id,
                "outcome": {"type": "success", "result": result_payload},
            }))
            .await;
        assert!(settled.is_ok(), "{settled:?}");
        let outcome = request.await.unwrap().expect("request succeeds");
        assert_eq!(outcome, result_payload);
        assert!(pending_ids(&runtime, &session_id).await.is_empty());
        // A late result for a settled request is accepted and ignored.
        let late = runtime
            .result(json!({
                "sessionID": session_id,
                "connectionID": "conn-1",
                "requestID": request_id,
                "outcome": {"type": "success", "result": result_payload},
            }))
            .await;
        assert!(late.is_ok(), "{late:?}");
        // Not attached connection.
        let not_attached = runtime
            .result(json!({
                "sessionID": session_id,
                "connectionID": "conn-2",
                "requestID": request_id,
                "outcome": {"type": "success", "result": result_payload},
            }))
            .await
            .unwrap_err();
        assert_eq!(not_attached.message, "Browser is unavailable.");

        // Failure outcomes settle with `[browser.code] message` and code.
        let request_runtime = runtime.clone();
        let request_session = session_id.clone();
        let request = tokio::spawn(async move {
            request_runtime
                .request_with_timeout(
                    &request_session,
                    "conn-1",
                    json!({"action": {"type": "navigate"}, "files": []}),
                    Duration::from_secs(5),
                )
                .await
        });
        let request_id = wait_pending(&runtime, &session_id).await;
        assert!(
            runtime
                .result(json!({
                    "sessionID": session_id,
                    "connectionID": "conn-1",
                    "requestID": request_id,
                    "outcome": {"type": "failure", "code": "navigation", "message": "Blocked"},
                }))
                .await
                .is_ok()
        );
        let error = request.await.unwrap().unwrap_err();
        assert_eq!(error.message, "[browser.navigation] Blocked");
        assert_eq!(error.code.as_deref(), Some("navigation"));

        // A request for a connection with no attachment is never sent.
        let detached = runtime
            .request_with_timeout(
                &session_id,
                "conn-2",
                json!({"action": {"type": "tabs.list"}, "files": []}),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert!(
            detached.message.contains("no action ran"),
            "{}",
            detached.message
        );
        assert!(pending_ids(&runtime, &session_id).await.is_empty());
    }

    #[tokio::test]
    async fn inherited_browser_grant_is_revoked_for_child_prompts() {
        let (_dir, runtime, parent_id) = local_runtime().await;
        let grant = json!([
            {"action": "bash", "resource": "*", "effect": "deny"},
            {"action": "browser", "resource": "*", "effect": "allow"},
            {"action": "skill", "resource": "browser", "effect": "allow"},
        ]);
        runtime
            .store
            .set_chat_permissions(&parent_id, &grant)
            .await
            .unwrap();
        // Root session rules are left alone.
        runtime.revoke_inherited_grant_for_prompt(&parent_id).await;
        let root_rules =
            runtime.store.get_chat(&parent_id).await.unwrap().unwrap()["permissions"].clone();
        assert_eq!(root_rules.as_array().unwrap().len(), 3);
        let child = runtime
            .store
            .create_child_chat(
                "ws-harness",
                runtime.directory.as_str(),
                "Child",
                "mock",
                &parent_id,
            )
            .await
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        runtime
            .store
            .set_chat_permissions(&child_id, &grant)
            .await
            .unwrap();
        runtime.revoke_inherited_grant_for_prompt(&child_id).await;
        let child_rules =
            runtime.store.get_chat(&child_id).await.unwrap().unwrap()["permissions"].clone();
        assert_eq!(
            child_rules,
            json!([{"action": "bash", "resource": "*", "effect": "deny"}])
        );
        // A child with its own attachment keeps its grant.
        runtime
            .store
            .set_chat_permissions(&child_id, &grant)
            .await
            .unwrap();
        let _ = attach_for_test(&runtime, &child_id, "conn-child").await;
        runtime.revoke_inherited_grant_for_prompt(&child_id).await;
        let attached_rules =
            runtime.store.get_chat(&child_id).await.unwrap().unwrap()["permissions"].clone();
        assert!(attached_rules.as_array().unwrap().iter().any(|rule| {
            rule["action"] == "browser" && rule["resource"] == "*" && rule["effect"] == "allow"
        }));
        runtime
            .dispatch(SessionEvent::SessionDeleted {
                session_id: child_id,
            })
            .await;
    }

    #[tokio::test]
    async fn request_timeout_cancel_and_close_failures() {
        let (_dir, runtime, session_id) = local_runtime().await;
        let attempt = attach_for_test(&runtime, &session_id, "conn-1").await;

        // Timeout settles the request with the browser.timeout message and
        // removes it from the attachment's pending set.
        let error = runtime
            .request_with_timeout(
                &session_id,
                "conn-1",
                json!({"action": {"type": "tabs.list"}, "files": []}),
                Duration::from_millis(20),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("[browser.timeout] browser.tabs.list did not finish within 60 seconds"),
            "{}",
            error.message
        );
        assert!(pending_ids(&runtime, &session_id).await.is_empty());

        // Cancelling the caller drops the pending request and cancels it
        // without a settlement.
        let request_runtime = runtime.clone();
        let request_session = session_id.clone();
        let task = tokio::spawn(async move {
            request_runtime
                .request_with_timeout(
                    &request_session,
                    "conn-1",
                    json!({"action": {"type": "tabs.list"}, "files": []}),
                    Duration::from_secs(30),
                )
                .await
        });
        let _request_id = wait_pending(&runtime, &session_id).await;
        task.abort();
        let _ = task.await;
        for _ in 0..500 {
            if pending_ids(&runtime, &session_id).await.is_empty()
                && runtime.requests.lock().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(pending_ids(&runtime, &session_id).await.is_empty());
        assert!(runtime.requests.lock().unwrap().is_empty());

        // Closing the attachment fails pending requests as possibly run.
        let request_runtime = runtime.clone();
        let request_session = session_id.clone();
        let request = tokio::spawn(async move {
            request_runtime
                .request_with_timeout(
                    &request_session,
                    "conn-1",
                    json!({"action": {"type": "tabs.list"}, "files": []}),
                    Duration::from_secs(30),
                )
                .await
        });
        let _request_id = wait_pending(&runtime, &session_id).await;
        runtime
            .dispatch(SessionEvent::AttachClosed {
                session_id: session_id.clone(),
                attempt,
            })
            .await;
        let error = request.await.unwrap().unwrap_err();
        assert!(
            error.message.contains("the action may already have run"),
            "{}",
            error.message
        );
        assert!(pending_ids(&runtime, &session_id).await.is_empty());
        for _ in 0..1000 {
            if !runtime.has_session_entry(&session_id).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(!runtime.has_session_entry(&session_id).await);

        // Session deletion closes an attached session without revoking
        // its permission rules (the row goes with it).
        let _ = attach_for_test(&runtime, &session_id, "conn-2").await;
        runtime
            .dispatch(SessionEvent::SessionDeleted {
                session_id: session_id.clone(),
            })
            .await;
        let chat = runtime.store.get_chat(&session_id).await.unwrap().unwrap();
        let rules = chat["permissions"].as_array().cloned().unwrap_or_default();
        assert!(rules.iter().any(|rule| {
            rule["action"] == "browser" && rule["resource"] == "*" && rule["effect"] == "allow"
        }));
        assert!(!runtime.has_session_entry(&session_id).await);
    }
}
