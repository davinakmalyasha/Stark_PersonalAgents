//! Client-hosted MCP attach — ports of upstream
//! `mcp.clientToken` + `mcp.client` handlers
//! (`packages/server/src/handlers/mcp.ts`): a browser-held MCP server
//! attaches over WebSocket; tools remain available while the socket
//! is open. Tickets are single-use (60s), minted only with the
//! `x-opencode-ticket: 1` header (forces a CORS preflight upstream).
//! The WS handler always checks the origin; a presented ticket is
//! consumed and validated, while a missing ticket passes on origin
//! alone — the same consume-when-present semantics as upstream's
//! persistent-PTY connect, with the auth middleware still gating
//! non-loopback deployments.

use super::*;

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const TICKET_TTL: Duration = Duration::from_secs(60);

fn tickets() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static TICKETS: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    TICKETS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn issue_ticket(name: &str) -> String {
    let ticket = format!("mcpt_{}", uuid::Uuid::new_v4().simple());
    let mut map = tickets().lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    map.retain(|_, (_, expiry)| *expiry > now);
    map.insert(ticket.clone(), (name.to_string(), now + TICKET_TTL));
    ticket
}

fn consume_ticket(ticket: &str, name: &str) -> bool {
    let mut map = tickets().lock().unwrap_or_else(|p| p.into_inner());
    match map.remove(ticket) {
        Some((target, expiry)) => target == name && expiry > Instant::now(),
        None => false,
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub async fn client_mcp_token_handler(
    State(state): State<ServerState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if headers
        .get("x-opencode-ticket")
        .and_then(|v| v.to_str().ok())
        != Some("1")
        || !pty_origin_allowed(&headers)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Invalid client MCP connect token request"})),
        )
            .into_response();
    }
    let name = params.get("name").map(|s| s.as_str()).unwrap_or("");
    if !valid_name(name) {
        return bad_request("name must match ^[a-zA-Z0-9_-]+$".to_string()).into_response();
    }
    let ticket = issue_ticket(name);
    crate::aliases::location_json(
        &state,
        &params,
        json!({"ticket": ticket, "expires_in": TICKET_TTL.as_secs()}),
    )
}

pub async fn client_mcp_ws_handler(
    State(_state): State<ServerState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    if !pty_origin_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let name = params.get("name").map(|s| s.as_str()).unwrap_or("");
    if !valid_name(name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(ticket) = params.get("ticket")
        && !consume_ticket(ticket, name)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let name = name.to_string();
    ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures_util::{SinkExt, StreamExt};
        let (mut sender, mut receiver) = socket.split();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (in_tx, in_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let transport = stark_tools::WsClientTransport::new(out_tx, in_rx);
        let Some(manager) = stark_tools::McpManager::global() else {
            return;
        };
        let attach_manager = manager.clone();
        let attach_name = name.clone();
        tokio::spawn(async move {
            if let Err(error) = attach_manager
                .attach_client_mcp(attach_name, transport)
                .await
            {
                tracing::warn!("client MCP attach failed: {error}");
            }
        });
        let send_task = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sender.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });
        while let Some(Ok(message)) = receiver.next().await {
            let text = match message {
                Message::Text(text) => text.to_string(),
                Message::Binary(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Message::Close(_) => break,
                _ => continue,
            };
            if in_tx.send(text).is_err() {
                break;
            }
        }
        drop(in_tx);
        let _ = send_task.await;
        let _ = &name;
    })
}
