//! Browser tunnel gateway (upstream `BrowserTunnelGateway`,
//! `packages/core/src/experimental/browser-tunnel.ts`): single-use,
//! attachment-bound upgrade tickets with TTL, plus the reserved
//! local-port registry the egress policy reads.
//!
//! The gateway is process-global (one ticket table for the whole
//! server). A ticket binding carries the attachment's `on_upgrade`
//! callback: the upgrade handler hands the live WebSocket to it
//! after consumption. The attachment owner (desktop browser
//! plugin connection, StreamMux endpoint) is produced by the
//! desktop/browser plugin slice; this module is the complete
//! server-side ticket/binding registry it will register into
//! (producer API: `issue_ticket` / `revoke_attachment`).
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::ws::WebSocket;
use base64::Engine;

pub const BROWSER_TUNNEL_PATH: &str = "/api/experimental/browser/tunnel";
/// Upstream `StreamWire.MAX_WS_FRAME_BYTES` (64 KiB frame payload +
/// 10-byte header + 1024 overhead): the upgrade's hard frame cap.
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024 + 10 + 1024;
pub const BROWSER_TUNNEL_PROTOCOL_VERSION: i64 = 1;
const DEFAULT_TTL_MS: i64 = 30_000;
const MIN_TTL_MS: i64 = 1_000;
const MAX_PENDING_TICKETS: usize = 2_048;

/// Upstream attachment close codes (`BrowserTunnelHost`).
pub const CLOSE_ATTACHMENT_CLOSED: u16 = 4001;
pub const CLOSE_ATTACHMENT_REPLACED: u16 = 4002;

pub type BrowserUpgradeFn =
    Arc<dyn Fn(WebSocket) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Location reference carried by ticket bindings (upstream
/// `Location.Ref`: canonical directory plus optional workspace id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationRef {
    pub directory: String,
    pub workspace_id: Option<String>,
}

impl LocationRef {
    pub fn new(directory: impl Into<String>, workspace_id: Option<String>) -> Self {
        let workspace_id = workspace_id.filter(|value| !value.is_empty());
        Self {
            directory: normalize_directory(&directory.into()),
            workspace_id,
        }
    }
}

/// One minted ticket's binding: the attachment identity plus the
/// upgrade callback that takes over the socket.
pub struct TicketBinding {
    pub location: LocationRef,
    pub session_id: String,
    pub connection_id: String,
    pub generation: i64,
    pub protocol: i64,
    pub on_upgrade: BrowserUpgradeFn,
}

#[derive(Clone, Debug)]
pub struct IssuedTicket {
    pub ticket: String,
    pub expires_in: i64,
    pub protocol: i64,
    pub path: String,
}

#[derive(Clone)]
pub struct ConsumeInput {
    pub ticket: String,
    pub location: LocationRef,
    pub session_id: String,
    pub connection_id: String,
    pub protocol: i64,
}

struct TicketEntry {
    binding: Arc<TicketBinding>,
    attachment_key: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct GatewayInner {
    tickets: HashMap<String, TicketEntry>,
    by_attachment: HashMap<String, HashSet<String>>,
    reserved_ports: HashSet<u16>,
}

pub struct BrowserTunnelGateway {
    inner: Mutex<GatewayInner>,
    ttl_ms: i64,
}

/// Lexical directory normalization for location comparison
/// (upstream `canonical()`: normalize separators/dot segments and
/// strip the trailing separator; no realpath or case folding).
pub fn normalize_directory(directory: &str) -> String {
    let unified = directory.replace('\\', "/");
    let absolute = unified.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                // Keep a leading drive letter / root anchor.
                if parts.len() > 1 || (parts.len() == 1 && !parts[0].ends_with(':')) {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        if joined.is_empty() {
            "/".to_string()
        } else {
            format!("/{joined}")
        }
    } else {
        joined
    }
}

fn attachment_key(session_id: &str, connection_id: &str, generation: i64) -> String {
    format!("{session_id}\0{connection_id}\0{generation}")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl BrowserTunnelGateway {
    pub fn new() -> Self {
        Self::with_ttl_ms(DEFAULT_TTL_MS)
    }

    pub fn with_ttl_ms(ttl_ms: i64) -> Self {
        Self {
            inner: Mutex::new(GatewayInner::default()),
            ttl_ms: ttl_ms.max(MIN_TTL_MS),
        }
    }

    fn remove_ticket(inner: &mut GatewayInner, ticket: &str) -> Option<TicketEntry> {
        let entry = inner.tickets.remove(ticket)?;
        if let Some(set) = inner.by_attachment.get_mut(&entry.attachment_key) {
            set.remove(ticket);
            if set.is_empty() {
                let key = entry.attachment_key.clone();
                inner.by_attachment.remove(&key);
            }
        }
        Some(entry)
    }

    fn sweep(inner: &mut GatewayInner, now: i64) {
        let expired: Vec<String> = inner
            .tickets
            .iter()
            .filter(|(_, entry)| entry.expires_at_ms <= now)
            .map(|(ticket, _)| ticket.clone())
            .collect();
        for ticket in expired {
            Self::remove_ticket(inner, &ticket);
        }
    }

    pub fn issue_ticket(&self, binding: TicketBinding) -> Result<IssuedTicket, String> {
        let mut binding = binding;
        binding.location = LocationRef::new(
            binding.location.directory.clone(),
            binding.location.workspace_id.clone(),
        );
        let now = now_ms();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::sweep(&mut inner, now);
        if inner.tickets.len() >= MAX_PENDING_TICKETS {
            return Err("Too many pending browser tunnel upgrade tickets.".to_string());
        }
        let mut material = Vec::with_capacity(32);
        material.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        material.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(material);
        let key = attachment_key(
            &binding.session_id,
            &binding.connection_id,
            binding.generation,
        );
        let protocol = binding.protocol;
        inner
            .by_attachment
            .entry(key.clone())
            .or_default()
            .insert(ticket.clone());
        inner.tickets.insert(
            ticket.clone(),
            TicketEntry {
                binding: Arc::new(binding),
                attachment_key: key,
                expires_at_ms: now + self.ttl_ms,
            },
        );
        Ok(IssuedTicket {
            ticket,
            // Upstream Math.round(ttlMs / 1000), min 1.
            expires_in: ((self.ttl_ms as f64 / 1000.0).round() as i64).max(1),
            protocol,
            path: BROWSER_TUNNEL_PATH.to_string(),
        })
    }

    /// Atomic single-use consumption: mismatched or expired tickets
    /// never bind (expired entries are removed).
    pub fn consume_ticket(&self, input: ConsumeInput) -> Option<Arc<TicketBinding>> {
        let now = now_ms();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = inner.tickets.get(&input.ticket)?;
        if entry.expires_at_ms <= now {
            Self::remove_ticket(&mut inner, &input.ticket);
            return None;
        }
        let binding = entry.binding.clone();
        let input_location = LocationRef::new(
            input.location.directory.clone(),
            input.location.workspace_id.clone(),
        );
        if binding.session_id != input.session_id
            || binding.connection_id != input.connection_id
            || binding.protocol != input.protocol
            || binding.location != input_location
        {
            return None;
        }
        Self::remove_ticket(&mut inner, &input.ticket);
        Some(binding)
    }

    pub fn revoke_attachment(&self, session_id: &str, connection_id: &str, generation: i64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = attachment_key(session_id, connection_id, generation);
        let Some(set) = inner.by_attachment.remove(&key) else {
            return;
        };
        for ticket in set {
            Self::remove_ticket(&mut inner, &ticket);
        }
    }

    pub fn add_reserved_local_port(&self, port: u16) {
        if port >= 1 {
            self.inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .reserved_ports
                .insert(port);
        }
    }

    pub fn remove_reserved_local_port(&self, port: u16) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reserved_ports
            .remove(&port);
    }

    pub fn reserved_local_ports(&self) -> HashSet<u16> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reserved_ports
            .clone()
    }
}

/// The process-global gateway (upstream services one per server
/// process; bindings are location-compared at consume time).
pub fn gateway() -> &'static Arc<BrowserTunnelGateway> {
    static GATEWAY: OnceLock<Arc<BrowserTunnelGateway>> = OnceLock::new();
    GATEWAY.get_or_init(|| Arc::new(BrowserTunnelGateway::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location() -> LocationRef {
        LocationRef::new("/tmp/ws", None)
    }

    fn binding(session: &str, generation: i64) -> TicketBinding {
        TicketBinding {
            location: location(),
            session_id: session.to_string(),
            connection_id: "conn-1".to_string(),
            generation,
            protocol: BROWSER_TUNNEL_PROTOCOL_VERSION,
            on_upgrade: Arc::new(|_socket| Box::pin(async {})),
        }
    }

    fn consume_input(ticket: &str, session: &str) -> ConsumeInput {
        ConsumeInput {
            ticket: ticket.to_string(),
            location: location(),
            session_id: session.to_string(),
            connection_id: "conn-1".to_string(),
            protocol: BROWSER_TUNNEL_PROTOCOL_VERSION,
        }
    }

    #[test]
    fn issue_consume_single_use() {
        let gateway = BrowserTunnelGateway::new();
        let issued = gateway.issue_ticket(binding("ses_1", 1)).unwrap();
        assert_eq!(issued.expires_in, 30);
        assert_eq!(issued.protocol, 1);
        assert_eq!(issued.path, BROWSER_TUNNEL_PATH);
        assert!(!issued.ticket.is_empty());
        let consumed = gateway.consume_ticket(consume_input(&issued.ticket, "ses_1"));
        assert!(consumed.is_some());
        // Single-use: replay never binds again.
        assert!(
            gateway
                .consume_ticket(consume_input(&issued.ticket, "ses_1"))
                .is_none()
        );
    }

    #[test]
    fn consume_mismatch_does_not_burn_ticket() {
        let gateway = BrowserTunnelGateway::new();
        let issued = gateway.issue_ticket(binding("ses_1", 1)).unwrap();
        assert!(
            gateway
                .consume_ticket(consume_input(&issued.ticket, "ses_other"))
                .is_none()
        );
        let mut wrong_dir = consume_input(&issued.ticket, "ses_1");
        wrong_dir.location.directory = "/elsewhere".to_string();
        assert!(gateway.consume_ticket(wrong_dir).is_none());
        // Workspace-scoped location mismatch is not burned either.
        let mut wrong_workspace = consume_input(&issued.ticket, "ses_1");
        wrong_workspace.location.workspace_id = Some("wrk_other".to_string());
        assert!(gateway.consume_ticket(wrong_workspace).is_none());
        // Untouched by mismatches: the rightful consume still works.
        assert!(
            gateway
                .consume_ticket(consume_input(&issued.ticket, "ses_1"))
                .is_some()
        );
        // A workspace-scoped binding only matches the same workspace id.
        let mut scoped = binding("ses_ws", 1);
        scoped.location = LocationRef::new("/tmp/ws", Some("wrk_abc".to_string()));
        let issued = gateway.issue_ticket(scoped).unwrap();
        let mut wrong = consume_input(&issued.ticket, "ses_ws");
        assert!(gateway.consume_ticket(wrong.clone()).is_none());
        wrong.location.workspace_id = Some("wrk_abc".to_string());
        assert!(gateway.consume_ticket(wrong).is_some());
    }

    #[test]
    fn revoke_attachment_drops_pending_tickets() {
        let gateway = BrowserTunnelGateway::new();
        let issued = gateway.issue_ticket(binding("ses_1", 3)).unwrap();
        gateway.revoke_attachment("ses_1", "conn-1", 3);
        assert!(
            gateway
                .consume_ticket(consume_input(&issued.ticket, "ses_1"))
                .is_none()
        );
        // A different generation revokes nothing.
        let issued = gateway.issue_ticket(binding("ses_1", 4)).unwrap();
        gateway.revoke_attachment("ses_1", "conn-1", 3);
        assert!(
            gateway
                .consume_ticket(consume_input(&issued.ticket, "ses_1"))
                .is_some()
        );
    }

    #[test]
    fn expired_tickets_do_not_bind() {
        let gateway = BrowserTunnelGateway::with_ttl_ms(1_000);
        let issued = gateway.issue_ticket(binding("ses_1", 1)).unwrap();
        // Backdate by consuming after the TTL window via a fresh
        // gateway entry manipulation is not available; instead make
        // a 1ms-minimum gateway and sleep past it.
        std::thread::sleep(std::time::Duration::from_millis(1_050));
        assert!(
            gateway
                .consume_ticket(consume_input(&issued.ticket, "ses_1"))
                .is_none()
        );
    }

    #[test]
    fn reserved_ports_round_trip() {
        let gateway = BrowserTunnelGateway::new();
        gateway.add_reserved_local_port(8080);
        gateway.add_reserved_local_port(0);
        assert_eq!(gateway.reserved_local_ports(), HashSet::from([8080]));
        gateway.remove_reserved_local_port(8080);
        assert!(gateway.reserved_local_ports().is_empty());
    }
}
