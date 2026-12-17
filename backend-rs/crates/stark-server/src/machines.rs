//! Machines (slice A registry/tickets + slice B worker link) — ports
//! of upstream `packages/protocol/src/groups/machine.ts`
//! list/add/remove/update, file ticket/read/list endpoints, and the
//! Noise-XX worker link (`packages/core/src/machine/{link,frames,
//! identity,join,mux}.ts`, protocols 3 and 4 with mux-v1 channels).
//!
//! DIVERGES FROM vendor/opencode (packages/protocol/src/groups/
//! machine.ts, packages/core/src/machine/):
//! - Peer links are brokered home-side (`machine_peer`); native Iroh
//!   reach lives in `machine_iroh` and appends the `{type:"iroh"}`
//!   join reach entry when the endpoint binds.
//! - Local and workspace paths serve from this server's filesystem.

use super::*;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sha2::Digest as _;

const FILE_READ_PATH: &str = "/api/experimental/machine/file/read";
pub const MACHINE_LINK_PATH: &str = "/api/experimental/machine/link";
const TICKET_TTL_MS: i64 = 60 * 60 * 1000;
/// Upstream `INVITE_TTL`: a printed join string stays good 5 minutes.
const JOIN_TTL_MS: i64 = 5 * 60 * 1000;

pub fn machine_router() -> Router<ServerState> {
    Router::new()
        .route(
            "/api/experimental/machine",
            get(machine_list_handler).post(machine_add_handler),
        )
        .route(
            "/api/experimental/machine/{name}",
            axum::routing::delete(machine_remove_handler),
        )
        .route(
            "/api/experimental/machine/{name}/update",
            post(machine_update_handler),
        )
        .route(
            "/api/experimental/machine/file/ticket",
            post(machine_file_ticket_handler),
        )
        .route(FILE_READ_PATH, get(machine_file_read_handler))
        .route(MACHINE_LINK_PATH, get(machine_link_handler))
        .route(
            "/api/experimental/machine/file/list",
            get(machine_file_list_handler),
        )
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn valid_machine_name(name: &str) -> bool {
    stark_core::machine_path::valid_machine_name(name)
}

pub use stark_core::machine_path::{MachinePath, parse_machine_path};

fn machine_info(record: &stark_store::MachineRecord) -> Value {
    let incompatible = record
        .incompatible_json
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok());
    let paired = !record.paired_keys().is_empty() || record.paired_key.is_some();
    let status = stark_core::machine_link::machine_status(&record.name, paired, incompatible);
    json!({"id": record.name, "status": status})
}

pub(crate) async fn machine_list_handler(State(state): State<ServerState>) -> Response {
    match state.store.machine_list().await {
        Ok(records) => Json(json!({
            "data": records.iter().map(machine_info).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

#[allow(dead_code)]
fn hash_token(token: &str) -> String {
    let digest = sha2::Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Upstream invite digest: sha256(secret bytes) base64url
/// (`Machines.digest`). Stored as the pending-invite hash.
fn invite_digest(secret: &[u8]) -> String {
    let digest = sha2::Sha256::digest(secret);
    b64url_encode(&digest)
}

fn new_token() -> String {
    let mut buf = [0u8; 32];
    // Randomness via uuid bytes (already a dependency).
    let bytes = uuid::Uuid::new_v4().into_bytes();
    buf[..16].copy_from_slice(&bytes);
    let bytes2 = uuid::Uuid::new_v4().into_bytes();
    buf[16..].copy_from_slice(&bytes2);
    let _ = &mut buf;
    hex_encode(&buf)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) async fn machine_add_handler(
    State(state): State<ServerState>,
    Json(request): Json<Value>,
) -> Response {
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_machine_name(name) {
        return bad_request(format!("invalid machine name: {name}")).into_response();
    }
    let reach = request
        .get("reach")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut urls: Vec<String> = Vec::new();
    for entry in &reach {
        if entry.get("type").and_then(Value::as_str) != Some("url") {
            return bad_request("reach entries must be {type:\"url\", url}".to_string())
                .into_response();
        }
        let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
        if reqwest::Url::parse(url).is_err()
            || !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return bad_request(format!("invalid reach URL: {url}")).into_response();
        }
        urls.push(url.to_string());
    }
    let replace = request
        .get("replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let existing = state.store.machine_get(name).await.ok().flatten();
    if let Some(existing) = &existing
        && (!existing.paired_keys().is_empty() || existing.paired_key.is_some())
        && !replace
    {
        // Upstream `Machines.AlreadyPaired` mapped to ConflictError.
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "_tag": "ConflictError",
                "message": format!("\"{name}\" is already paired. Use replace to pair it again."),
                "resource": name,
            })),
        )
            .into_response();
    }
    // Upstream invite: join string over {v, home key, secret, expires,
    // reach}; the store keeps only digest(secret) for compare.
    let Ok(home) = stark_core::machine_link::home_identity(&state.harness_root) else {
        return bad_request("home identity unavailable".to_string()).into_response();
    };
    let mut secret = [0u8; 32];
    secret[..16].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
    secret[16..].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
    let now = now_ms();
    let expires = now + JOIN_TTL_MS;
    let mut reach_values: Vec<Value> = urls
        .iter()
        .map(|url| json!({"type": "url", "url": url}))
        .collect();
    // Upstream refuses over-long join strings (4096 cap) before the
    // Iroh binding is imported, and again after appending the Iroh reach.
    let initial_join =
        stark_core::machine_link::encode_join(&stark_core::machine_link::JoinValue {
            home: home.public_key(),
            secret,
            expires,
            reach: reach_values.clone(),
        });
    if initial_join.len() > stark_core::machine_link::JOIN_MAX_LENGTH {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "join string too long"})),
        )
            .into_response();
    }
    // Upstream appends the home's Iroh reach when the endpoint binds
    // (binding missing falls back to URLs only). Explicit URLs come
    // first; custom relays ride the reach entry so workers use them.
    if let Some(bound) = super::machine_iroh::ensure_listener(&state).await {
        let mut entry = serde_json::Map::new();
        entry.insert("type".to_string(), json!("iroh"));
        if let Some(relays) = bound.relays {
            entry.insert("relays".to_string(), json!(relays));
        }
        reach_values.push(Value::Object(entry));
    }
    let join = stark_core::machine_link::encode_join(&stark_core::machine_link::JoinValue {
        home: home.public_key(),
        secret,
        expires,
        reach: reach_values.clone(),
    });
    if join.len() > stark_core::machine_link::JOIN_MAX_LENGTH {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "join string too long"})),
        )
            .into_response();
    }
    let preserved_keys = existing
        .as_ref()
        .map(|record| record.paired_keys_json.clone())
        .unwrap_or_else(|| "[]".to_string());
    let preserved_key = existing
        .as_ref()
        .and_then(|record| record.paired_key.clone());
    // Reach sidecar carries the pending invite's replace flag
    // (upstream KV invitation); stripped again before responding.
    let mut reach_sidecar = reach_values.clone();
    reach_sidecar.push(json!({"__invite_replace": replace}));
    let record = stark_store::MachineRecord {
        name: name.to_string(),
        reach_json: serde_json::to_string(&reach_sidecar).unwrap_or_else(|_| "[]".to_string()),
        join_token_hash: invite_digest(&secret),
        join_expires_ms: expires,
        paired_key: preserved_key,
        paired_keys_json: preserved_keys,
        incompatible_json: existing.as_ref().and_then(|r| r.incompatible_json.clone()),
        invite_replace: replace,
        has_key: false,
        created_at: existing.map(|record| record.created_at).unwrap_or(now),
        updated_at: now,
    };
    match state.store.machine_put(&record).await {
        Ok(()) => {
            stark_core::machine_peer::note_machine_added(name);
            Json(json!({
                "data": {
                    "name": name,
                    "join": join,
                    "expires": expires,
                    "reach": reach_values,
                }
            }))
            .into_response()
        }
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

pub(crate) async fn machine_remove_handler(
    State(state): State<ServerState>,
    Path(name): Path<String>,
) -> Response {
    match state.store.machine_delete(&name).await {
        Ok(true) => {
            // Upstream removal disconnects the worker's link (its key
            // no longer identifies anything).
            if let Some(connection) = stark_core::machine_link::live_connection(&name) {
                connection.abort.abort();
                stark_core::machine_link::unregister_connection_for(&connection);
                stark_core::machine_driver::on_disconnect(&name);
                for stale in stark_core::machine_link::take_draining_connections(&name) {
                    stark_core::machine_driver::on_draining_link_ended(&name, stale.id);
                    stale.abort.abort();
                }
            }
            stark_core::machine_peer::machine_removed(&name).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => not_found(format!("machine not found: {name}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

pub(crate) async fn machine_update_handler(
    State(state): State<ServerState>,
    Path(name): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let record = match state.store.machine_get(&name).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "_tag": "MachineNotFoundError",
                    "machine": name,
                    "message": format!("No machine named \"{name}\"."),
                })),
            )
                .into_response();
        }
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    let version = request.get("version").and_then(Value::as_str);
    let mode = request.get("mode").and_then(Value::as_str);
    let _ = &record;
    match stark_core::machine_driver::update_machine(&name, version, mode).await {
        Ok(result) => Json(json!({"data": result})).into_response(),
        Err(stark_core::machine_driver::UpdateError::InvalidVersion { version }) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("Invalid worker version: {version}"),
                "kind": "invalid_version",
                "field": "version",
            })),
        )
            .into_response(),
        Err(stark_core::machine_driver::UpdateError::Failed { reason, detail }) => {
            let message = match &detail {
                Some(detail) => {
                    format!("{name}'s worker refused the update ({reason}): {detail}")
                }
                None => format!("{name}'s worker refused the update ({reason})"),
            };
            (
                StatusCode::CONFLICT,
                Json(json!({"_tag": "ConflictError", "message": message, "resource": name})),
            )
                .into_response()
        }
        Err(stark_core::machine_driver::UpdateError::Timeout) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "_tag": "ServiceUnavailableError",
                "message": format!("{name}'s worker did not answer the update within 30 seconds."),
                "service": name,
            })),
        )
            .into_response(),
        Err(stark_core::machine_driver::UpdateError::Offline { refused }) => {
            let message = match &refused {
                Some(reason) => format!("{name} is offline: {reason}"),
                None => format!(
                    "{name} is offline; its worker updates once it reconnects and is asked again."
                ),
            };
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "_tag": "ServiceUnavailableError",
                    "message": message,
                    "service": name,
                })),
            )
                .into_response()
        }
        Err(stark_core::machine_driver::UpdateError::Unknown) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "_tag": "ServiceUnavailableError",
                "message": format!("Lost connection to {name}; the update may or may not have started."),
                "service": name,
            })),
        )
            .into_response(),
    }
}

async fn resolve_local(state: &ServerState, path: &MachinePath) -> Result<PathBuf, (u16, String)> {
    match path {
        MachinePath::Local(path) => Ok(path.clone()),
        MachinePath::Workspace { id, rel } => {
            let workspace = state.registry.get(id);
            match workspace {
                Some(workspace) => Ok(PathBuf::from(workspace.path)
                    .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))),
                None => Err((404, format!("workspace not found: {id}"))),
            }
        }
        MachinePath::Machine { name, .. } => match state.store.machine_get(name).await {
            // Online machines are served by the file read/list handlers
            // over the link before resolve_local is reached; here it
            // means paired-but-offline.
            Ok(Some(_)) => Err((503, format!("machine '{name}' is not online"))),
            Ok(None) => Err((404, format!("machine not found: {name}"))),
            Err(error) => Err((400, error.to_string())),
        },
    }
}

fn file_error(status: u16, message: String) -> Response {
    let tag = match status {
        400 => "InvalidRequestError",
        401 => "UnauthorizedError",
        403 => "ForbiddenError",
        404 => "FileNotFoundError",
        409 => "ConflictError",
        _ => "ServiceUnavailableError",
    };
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"_tag": tag, "message": message})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// File tickets (in-memory; single process)

fn tickets() -> &'static Mutex<HashMap<String, (String, i64)>> {
    static TICKETS: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();
    TICKETS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn issue_ticket(path: &str) -> (String, i64) {
    let ticket = new_token();
    let expires = now_ms() + TICKET_TTL_MS;
    tickets()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(ticket.clone(), (path.to_string(), expires));
    (ticket, expires)
}

pub fn ticket_valid(path: &str, ticket: &str) -> bool {
    let Some((stored_path, expires)) = tickets()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(ticket)
        .cloned()
    else {
        return false;
    };
    stored_path == path && expires > now_ms()
}

pub(crate) async fn machine_file_ticket_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let raw = request
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| query.get("path").map(|s| s.as_str()))
        .unwrap_or("")
        .to_string();
    let parsed = match parse_machine_path(&raw) {
        Ok(parsed) => parsed,
        Err(message) => return file_error(400, message),
    };
    // Machine must exist (need not be online); local/workspace resolve.
    if let MachinePath::Machine { name, .. } = &parsed {
        match state.store.machine_get(name).await {
            Ok(Some(_)) => {}
            Ok(None) => return file_error(404, format!("machine not found: {name}")),
            Err(error) => return file_error(400, error.to_string()),
        }
    }
    let (ticket, expires) = issue_ticket(&raw);
    let encoded_path = percent_encode(&raw);
    Json(json!({
        "data": {
            "url": format!("{FILE_READ_PATH}?path={encoded_path}&ticket={ticket}"),
            "expires": expires,
        }
    }))
    .into_response()
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn etag_for(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("\"{:x}-{:x}\"", metadata.len(), modified)
}

fn http_date(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|t| t.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_default()
}

pub(crate) async fn machine_file_read_handler(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let raw_path = query.get("path").cloned().unwrap_or_default();
    // Ticket auth (also accepted by the auth middleware exemption):
    // a present ticket must match this exact path and be unexpired.
    if let Some(ticket) = query.get("ticket")
        && !ticket_valid(&raw_path, ticket)
    {
        return file_error(401, "invalid or expired ticket".to_string());
    }
    let parsed = match parse_machine_path(&raw_path) {
        Ok(parsed) => parsed,
        Err(message) => return file_error(400, message),
    };
    // Online machine: read over the worker link (fs stat + read RPCs).
    if let MachinePath::Machine { name, inner } = &parsed
        && let Some(connection) = stark_core::machine_link::live_connection(name)
    {
        return machine_remote_read(&connection, &raw_path, inner, &headers).await;
    }
    let target = match resolve_local(&state, &parsed).await {
        Ok(path) => path,
        Err((status, message)) => return file_error(status, message),
    };
    let metadata = match tokio::fs::metadata(&target).await {
        Ok(metadata) => metadata,
        Err(_) => return file_error(404, format!("file not found: {raw_path}")),
    };
    if !metadata.is_file() {
        return file_error(400, format!("not a file: {raw_path}"));
    }
    let etag = etag_for(&metadata);
    if headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| value == etag)
    {
        return (StatusCode::NOT_MODIFIED, [(axum::http::header::ETAG, etag)]).into_response();
    }
    let size = metadata.len();
    let range = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|value| parse_range(value, size))
        .unwrap_or(RangeOutcome::Full);
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut response_headers = vec![
        (axum::http::header::ETAG, etag),
        (axum::http::header::LAST_MODIFIED, http_date(modified_ms)),
        (axum::http::header::ACCEPT_RANGES, "bytes".to_string()),
    ];
    let (start, end_inclusive, status) = match range {
        RangeOutcome::Full => (0, size.saturating_sub(1), StatusCode::OK),
        RangeOutcome::Range(start, end) => (start, end, StatusCode::PARTIAL_CONTENT),
        RangeOutcome::Unsatisfiable => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(axum::http::header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response();
        }
    };
    let length = if size == 0 {
        0
    } else {
        end_inclusive + 1 - start
    };
    let bytes = match tokio::fs::read(&target).await {
        Ok(bytes) => bytes,
        Err(error) => return file_error(400, error.to_string()),
    };
    let slice = if length == 0 {
        Vec::new()
    } else {
        bytes[(start as usize)..=(end_inclusive as usize).min(bytes.len().saturating_sub(1))]
            .to_vec()
    };
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.push((
            axum::http::header::CONTENT_RANGE,
            format!("bytes {start}-{end_inclusive}/{size}"),
        ));
    }
    let mime = mime_for(&target, &bytes);
    response_headers.push((axum::http::header::CONTENT_TYPE, mime));
    let mut response = slice.into_response();
    *response.status_mut() = status;
    for (name, value) in response_headers {
        response.headers_mut().insert(
            name,
            value
                .parse()
                .unwrap_or_else(|_| axum::http::HeaderValue::from_static("")),
        );
    }
    response
}

enum RangeOutcome {
    Full,
    Range(u64, u64),
    Unsatisfiable,
}

fn parse_range(value: &str, size: u64) -> RangeOutcome {
    let Some(spec) = value.strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    if spec.contains(',') {
        return RangeOutcome::Unsatisfiable;
    }
    let Some((start_text, end_text)) = spec.split_once('-') else {
        return RangeOutcome::Full;
    };
    if start_text.is_empty() {
        let Some(suffix) = end_text.parse::<u64>().ok().filter(|n| *n > 0) else {
            return RangeOutcome::Unsatisfiable;
        };
        if size == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return RangeOutcome::Range(start, size - 1);
    }
    let Ok(start) = start_text.parse::<u64>() else {
        return RangeOutcome::Unsatisfiable;
    };
    if size == 0 || start >= size {
        return RangeOutcome::Unsatisfiable;
    }
    let end = if end_text.is_empty() {
        size - 1
    } else {
        match end_text.parse::<u64>() {
            Ok(end) => end.min(size - 1),
            Err(_) => return RangeOutcome::Unsatisfiable,
        }
    };
    if end < start {
        return RangeOutcome::Unsatisfiable;
    }
    RangeOutcome::Range(start, end)
}

fn mime_for(path: &std::path::Path, bytes: &[u8]) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "svg" => "image/svg+xml",
        "md" => "text/markdown",
        "txt" => "text/plain",
        _ => {
            if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
                "image/png"
            } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
                "image/jpeg"
            } else if bytes.starts_with(b"%PDF-") {
                "application/pdf"
            } else {
                "application/octet-stream"
            }
        }
    };
    if mime.starts_with("text/") || mime == "application/javascript" || mime == "application/json" {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_string()
    }
}

/// Sends one fs call to a live worker and awaits its reply by `req`
/// via the machine driver's pending map (replies land on the link's
/// inbound loop and are routed by `handle_worker_message`).
async fn call_worker_fs(
    connection: &Arc<stark_core::machine_link::MachineConnection>,
    call: Value,
) -> Result<Value, stark_core::machine_driver::FileOpError> {
    stark_core::machine_driver::call_fs(connection, call).await
}

fn is_permission_message(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("eacces")
        || lower.contains("eperm")
        || lower.contains("permission denied")
        || lower.contains("access is denied")
}

fn file_op_error_response(
    machine: &str,
    kind_label: &str,
    raw_path: &str,
    error: &stark_core::machine_driver::FileOpError,
) -> Response {
    use stark_core::machine_driver::FileOpErrorKind;
    match &error.kind {
        FileOpErrorKind::NotFound | FileOpErrorKind::WrongKind { .. } => {
            file_error(404, format!("{kind_label} not found: {raw_path}"))
        }
        FileOpErrorKind::Failed { transient } => {
            if *transient {
                file_error(503, format!("machine {machine} is offline"))
            } else {
                let message = format!("{machine} could not serve {raw_path}: {}", error.message);
                if is_permission_message(&error.message) {
                    file_error(403, message)
                } else {
                    file_error(409, message)
                }
            }
        }
    }
}

const REMOTE_FIRST_CHUNK_BYTES: u64 = 256 * 1024;
const REMOTE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const REMOTE_RESUME_WINDOW: Duration = Duration::from_secs(15);

struct RemoteReadState {
    connection: Arc<stark_core::machine_link::MachineConnection>,
    inner: String,
    raw_path: String,
    offset: u64,
    remaining: u64,
    next_chunk: u64,
    probe_size: u64,
    probe_mtime: i64,
}

fn remote_read_stream(
    state: RemoteReadState,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send {
    futures_util::stream::unfold(Some(state), |state| async move {
        let mut state = state?;
        if state.remaining == 0 {
            return None;
        }
        let mut requested = state.next_chunk.min(state.remaining);
        if state.probe_size > 0 {
            let available = state.probe_size.saturating_sub(state.offset);
            if available == 0 {
                return None;
            }
            requested = requested.min(available);
        }
        if requested == 0 {
            return None;
        }
        let deadline = tokio::time::Instant::now() + REMOTE_RESUME_WINDOW;
        let result = loop {
            match stark_core::machine_driver::read_file(
                &state.connection,
                &state.inner,
                Some((state.offset, requested)),
            )
            .await
            {
                Ok(result) => break result,
                Err(error)
                    if matches!(
                        error.kind,
                        stark_core::machine_driver::FileOpErrorKind::Failed { transient: true }
                    ) && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(error) => {
                    return Some((Err(std::io::Error::other(error.message)), None));
                }
            }
        };
        let info_size = result.info.get("size").and_then(Value::as_u64).unwrap_or(0);
        let info_mtime = result
            .info
            .get("mtimeMs")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if info_size != state.probe_size || info_mtime != state.probe_mtime {
            return Some((
                Err(std::io::Error::other(format!(
                    "{} changed while it was read",
                    state.raw_path
                ))),
                None,
            ));
        }
        let bytes = result.bytes;
        let short = (bytes.len() as u64) < requested;
        state.offset = state.offset.saturating_add(bytes.len() as u64);
        state.remaining = state.remaining.saturating_sub(bytes.len() as u64);
        state.next_chunk = state.next_chunk.saturating_mul(2).min(REMOTE_CHUNK_BYTES);
        if bytes.is_empty() || short || state.remaining == 0 {
            if bytes.is_empty() {
                return None;
            }
            return Some((Ok(bytes), None));
        }
        Some((Ok(bytes), Some(state)))
    })
}

async fn machine_remote_read(
    connection: &Arc<stark_core::machine_link::MachineConnection>,
    raw_path: &str,
    inner: &str,
    headers: &axum::http::HeaderMap,
) -> Response {
    // One-byte read follows symlinks, checks the kind, size and
    // mtime, and opens the file (upstream handler probe).
    let probe = match stark_core::machine_driver::read_file(connection, inner, Some((0, 1))).await {
        Ok(probe) => probe,
        Err(error) => {
            return file_op_error_response(&connection.machine, "File", raw_path, &error);
        }
    };
    let info = &probe.info;
    if info.get("type").and_then(Value::as_str) != Some("file") {
        return file_error(404, format!("File not found: {raw_path}"));
    }
    let size = info.get("size").and_then(Value::as_u64).unwrap_or(0);
    let mtime_ms = info.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0);
    let etag = format!("\"{:x}-{:x}\"", size, mtime_ms);
    if headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| value == etag)
    {
        return (StatusCode::NOT_MODIFIED, [(axum::http::header::ETAG, etag)]).into_response();
    }
    let range = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|value| parse_range(value, size))
        .unwrap_or(RangeOutcome::Full);
    let (start, end_inclusive, status) = match range {
        RangeOutcome::Full => (0, size.saturating_sub(1), StatusCode::OK),
        RangeOutcome::Range(start, end) => (start, end, StatusCode::PARTIAL_CONTENT),
        RangeOutcome::Unsatisfiable => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(axum::http::header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response();
        }
    };
    let length = if size == 0 {
        0
    } else {
        end_inclusive + 1 - start
    };
    let mut response_headers = vec![
        (axum::http::header::ETAG, etag),
        (axum::http::header::LAST_MODIFIED, http_date(mtime_ms)),
        (axum::http::header::ACCEPT_RANGES, "bytes".to_string()),
        (axum::http::header::CONTENT_LENGTH, length.to_string()),
    ];
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.push((
            axum::http::header::CONTENT_RANGE,
            format!("bytes {start}-{end_inclusive}/{size}"),
        ));
    }
    let mime = mime_for(std::path::Path::new(inner), &probe.bytes);
    response_headers.push((axum::http::header::CONTENT_TYPE, mime));
    let body = if length == 0 {
        axum::body::Body::empty()
    } else {
        axum::body::Body::from_stream(remote_read_stream(RemoteReadState {
            connection: connection.clone(),
            inner: inner.to_string(),
            raw_path: raw_path.to_string(),
            offset: start,
            remaining: length,
            next_chunk: REMOTE_FIRST_CHUNK_BYTES,
            probe_size: size,
            probe_mtime: mtime_ms,
        }))
    };
    let mut response = body.into_response();
    *response.status_mut() = status;
    for (name, value) in response_headers {
        response.headers_mut().insert(
            name,
            value
                .parse()
                .unwrap_or_else(|_| axum::http::HeaderValue::from_static("")),
        );
    }
    response
}

async fn machine_remote_list(
    connection: &Arc<stark_core::machine_link::MachineConnection>,
    raw_path: &str,
    inner: &str,
) -> Response {
    let reply = match call_worker_fs(
        connection,
        json!({"type": "fs", "call": "list", "path": inner}),
    )
    .await
    {
        Ok(reply) => reply,
        Err(error) => {
            return file_op_error_response(&connection.machine, "Directory", raw_path, &error);
        }
    };
    if let Some(error) = stark_core::machine_driver::reply_error(inner, "list", &reply) {
        return file_op_error_response(&connection.machine, "Directory", raw_path, &error);
    }
    let entries = reply
        .get("result")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut rows: Vec<(bool, String, String)> = entries
        .iter()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str()?.to_string();
            let is_dir = entry.get("type").and_then(Value::as_str) == Some("directory");
            let display = format!("{}/{}", raw_path.trim_end_matches('/'), name);
            Some((is_dir, name, display))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let data: Vec<Value> = rows
        .into_iter()
        .map(|(is_dir, _name, display)| {
            json!({
                "path": display,
                "type": if is_dir { "directory" } else { "file" },
            })
        })
        .collect();
    Json(json!({"data": data})).into_response()
}

pub(crate) async fn machine_file_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let raw_path = query.get("path").cloned().unwrap_or_default();
    let parsed = match parse_machine_path(&raw_path) {
        Ok(parsed) => parsed,
        Err(message) => return file_error(400, message),
    };
    // Online machine: list over the worker link.
    if let MachinePath::Machine { name, inner } = &parsed
        && let Some(connection) = stark_core::machine_link::live_connection(name)
    {
        return machine_remote_list(&connection, &raw_path, inner).await;
    }
    let target = match resolve_local(&state, &parsed).await {
        Ok(path) => path,
        Err((status, message)) => return file_error(status, message),
    };
    let mut entries: Vec<(bool, String, String)> = Vec::new();
    let read_dir = tokio::fs::read_dir(&target).await;
    let mut dir = match read_dir {
        Ok(dir) => dir,
        Err(_) => return file_error(404, format!("directory not found: {raw_path}")),
    };
    while let Ok(Some(entry)) = dir.next_entry().await {
        let path = entry.path();
        let Ok(metadata) = tokio::fs::metadata(&path).await else {
            continue;
        };
        let is_dir = metadata.is_dir();
        let name = entry.file_name().to_string_lossy().to_string();
        let child_raw = format!("{}/{name}", raw_path.trim_end_matches('/'));
        let display = match &parsed {
            MachinePath::Local(_) => child_raw,
            MachinePath::Machine { .. } => child_raw,
            MachinePath::Workspace { id, rel } => {
                format!("{id}:/{rel}/{name}")
            }
        };
        entries.push((is_dir, name, display));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let data: Vec<Value> = entries
        .into_iter()
        .map(|(is_dir, _name, display)| {
            json!({
                "path": display,
                "type": if is_dir { "directory" } else { "file" },
            })
        })
        .collect();
    Json(json!({"data": data})).into_response()
}

/// Whether a request is the machine link WebSocket upgrade
/// (upstream `isMachineLinkUpgrade`): exact path, GET, websocket
/// upgrade headers. The auth middleware exempts it — the Noise
/// handshake is the only way in.
pub fn is_link_upgrade(
    path: &str,
    headers: &axum::http::HeaderMap,
    method: &axum::http::Method,
) -> bool {
    path == MACHINE_LINK_PATH
        && *method == axum::http::Method::GET
        && headers
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && headers
            .get("connection")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
            })
}

/// Whether a request is the ticket-authorized machine file read
/// (used by the auth middleware exemption).
pub fn is_ticket_file_read(path: &str, query: Option<&str>) -> bool {
    path == FILE_READ_PATH
        && query.is_some_and(|q| {
            q.split('&').any(|pair| {
                pair.split_once('=')
                    .is_some_and(|(k, v)| k.ends_with("ticket") && !v.is_empty())
            })
        })
}

#[allow(dead_code)]
fn _duration_hint() {
    let _ = Duration::from_secs(1);
}

// ---------------------------------------------------------------------------
// Worker link (slice B): Noise XX handshake over binary WebSocket,
// hello classification, live connection registry, machine file RPC.

fn b64url_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[allow(dead_code)]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Test hook: worker-side fs executor (now lives in the driver
/// module as the reference worker implementation).
#[cfg(test)]
pub(crate) async fn machine_fs_call(hello: &Value, call: &Value) -> Value {
    stark_core::machine_driver::execute_fs_call(hello, call).await
}

/// Handshakes in progress at once on the WebSocket carrier; live
/// links are not counted (upstream `MAX_HANDSHAKES`, shared by the
/// server's link endpoints). Over the limit the upgrade is answered
/// 503 instead of being admitted.
const MAX_HANDSHAKES: usize = 32;
/// Upstream `PING`: idle keepalive interval; a link that hears
/// nothing (message, ping or pong) for a whole interval is dropped.
const LINK_PING: Duration = Duration::from_secs(30);

fn ws_handshake_permits() -> Arc<tokio::sync::Semaphore> {
    static PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    PERMITS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_HANDSHAKES)))
        .clone()
}

pub(crate) async fn machine_link_handler(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    ws: Result<
        axum::extract::ws::WebSocketUpgrade,
        axum::extract::ws::rejection::WebSocketUpgradeRejection,
    >,
) -> Response {
    // Upstream: without the machines flag, or for anything but the
    // upgrade, this is the answer an unknown route gets (404 empty).
    if !stark_config::flags::enabled("machines") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(ws) = ws else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_link_upgrade(MACHINE_LINK_PATH, &headers, &axum::http::Method::GET) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // A place is taken before the upgrade and held until the
    // handshake has ended, so no more strangers than there are
    // places are ever WebSockets; without a free place the request
    // is answered 503 (upstream `withPermitsIfAvailable`).
    let Ok(permit) = ws_handshake_permits().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // Upstream link contract: binary messages only, each at most
    // 65,535 bytes (Noise's largest message).
    let ws = ws
        .max_message_size(65_535)
        .max_frame_size(65_535)
        .max_write_buffer_size(65_535 * 4);
    ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures_util::{SinkExt, StreamExt};
        let (mut sender, mut receiver) = socket.split();
        let (in_tx, in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let (ping_tx, mut ping_rx) = tokio::sync::mpsc::channel::<()>(4);
        let (cut_tx, cut_rx) = tokio::sync::watch::channel(false);
        let last_heard = Arc::new(AtomicU64::new(now_ms().max(0) as u64));
        let paused = Arc::new(AtomicBool::new(false));
        let reader_heard = last_heard.clone();
        let reader_paused = paused.clone();
        let mut reader_cut = cut_rx.clone();
        let reader = tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    _ = reader_cut.changed() => break,
                    next = receiver.next() => next,
                };
                let Some(Ok(message)) = next else { break };
                reader_heard.store(now_ms().max(0) as u64, Ordering::Relaxed);
                match message {
                    Message::Binary(bytes) => {
                        reader_paused.store(true, Ordering::Relaxed);
                        let sent = in_tx.send(bytes.to_vec()).await;
                        reader_paused.store(false, Ordering::Relaxed);
                        if sent.is_err() {
                            break;
                        }
                    }
                    // Axum answers pings itself; a ping or pong still
                    // counts as hearing the peer (upstream keepalive).
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Text(_) | Message::Close(_) => break,
                }
            }
        });
        let mut writer_cut = cut_rx.clone();
        let writer = tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = writer_cut.changed() => break,
                    ping = ping_rx.recv() => {
                        if ping.is_none() { continue; }
                        Message::Ping(Default::default())
                    }
                    frame = out_rx.recv() => match frame {
                        Some(frame) => Message::Binary(frame.into()),
                        None => break,
                    },
                };
                if sender.send(frame).await.is_err() {
                    break;
                }
            }
        });
        // Upstream `keepalive`: ping every LINK_PING and drop the
        // connection once a whole interval passes with nothing heard
        // (a message, ping or pong). An interval during which reading
        // was paused is not held against the peer.
        let keepalive = tokio::spawn(async move {
            let mut before = last_heard.load(Ordering::Relaxed);
            let mut paused_before = paused.load(Ordering::Relaxed);
            loop {
                if ping_tx.send(()).await.is_err() {
                    break;
                }
                tokio::time::sleep(LINK_PING).await;
                let now_heard = last_heard.load(Ordering::Relaxed) != before;
                let paused_now = paused.load(Ordering::Relaxed);
                if !(now_heard || paused_before || paused_now) {
                    let _ = cut_tx.send(true);
                    break;
                }
                before = last_heard.load(Ordering::Relaxed);
                paused_before = paused_now;
            }
        });
        serve_machine_link_with(state, in_rx, out_tx, None, Some(permit)).await;
        keepalive.abort();
        reader.abort();
        writer.abort();
    })
    .into_response()
}

#[cfg(test)]
pub(crate) async fn serve_machine_link_for_test(
    state: ServerState,
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
) {
    let _ = serve_machine_link(state, rx, tx).await;
}

#[cfg(test)]
async fn serve_machine_link(
    state: ServerState,
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
) -> bool {
    serve_machine_link_with(state, rx, tx, None, None).await
}

/// Serves one worker link over any carrier. `describe` supplies the
/// connection description for `machine.list` (Iroh route); the permit is
/// released once the handshake/hello finishes like upstream's handshake
/// semaphore. Returns `true` when the protocol-mismatch hint was queued
/// (the Iroh carrier flushes its send stream before closing).
pub(crate) async fn serve_machine_link_with(
    state: ServerState,
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    describe: Option<stark_core::machine_link::ConnectionDescribe>,
    handshake_permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> bool {
    use stark_core::machine_link as link;
    let Ok(home) = link::home_identity(&state.harness_root) else {
        return false;
    };
    // Fresh Noise static per connection (upstream `Fixed` default);
    // long-term identity is the Ed25519 home key used for signing.
    let static_pair = stark_core::machine_noise::generate_key_pair();
    let store = state.store.clone();
    let authenticate = move |key: [u8; 32], has_secret: bool, secret: [u8; 32]| {
        let store = store.clone();
        async move {
            let key_b64 = b64url_encode(&key);
            join_machine_for_auth(&store, &key_b64, has_secret, &secret).await
        }
    };
    // Upstream `Link.serveWith`: the Noise handshake and the worker
    // hello read share ONE 10s deadline (a single
    // `Effect.timeout(DEADLINE)` around both).
    let handshake_deadline = tokio::time::Instant::now() + link::DEADLINE;
    let Ok((machine, key_b64, mut ciphers)) = link::accept_handshake_until(
        static_pair,
        &home,
        &mut rx,
        &tx,
        &authenticate,
        handshake_deadline,
    )
    .await
    else {
        return false;
    };
    // First framed message must be the worker hello within the
    // same handshake budget.
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    let recv_frame = {
        let rx = rx.clone();
        move || {
            let rx = rx.clone();
            async move { rx.lock().await.recv().await }
        }
    };
    let first = match tokio::time::timeout_at(
        handshake_deadline,
        link::read_message(&mut ciphers, recv_frame.clone()),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        _ => return false,
    };
    let hello = match link::parse_hello(&first) {
        link::HelloVerdict::Accepted(hello) => hello,
        link::HelloVerdict::RejectedProtocolMismatch { worker } => {
            // Upstream best-effort hello-refused hint, then close.
            let mut hint = json!({
                "type": "hello-refused",
                "reason": "protocol-mismatch",
                "minProtocol": link::PROTOCOL_MIN,
                "maxProtocol": link::PROTOCOL_MAX,
            });
            if worker < link::PROTOCOL_MIN {
                hint["recommendedVersion"] = json!(link::WORKER_VERSION);
            }
            if let Ok(frames) = link::frame_message(hint.to_string().as_bytes(), &mut ciphers) {
                for frame in frames {
                    let _ = tx.send(frame).await;
                }
            }
            let _ = state
                .store
                .machine_set_incompatible(
                    &machine,
                    Some(&json!({
                        "type": "protocol-mismatch",
                        "worker": worker,
                        "server": link::PROTOCOL_MAX,
                    })),
                )
                .await;
            return true;
        }
        link::HelloVerdict::RejectedUnreadable => {
            let _ = state
                .store
                .machine_set_incompatible(&machine, Some(&json!({"type": "protocol-error"})))
                .await;
            return false;
        }
    };
    let _ = state.store.machine_set_incompatible(&machine, None).await;
    stark_core::machine_peer::note_machine_connected(&machine);
    let close_links = stark_core::machine_peer::pending_ended_links(&machine);
    let hello_links = stark_core::machine_peer::connection_links_from_hello(&hello, &close_links);
    // Resume bookkeeping now; attach/kill/release messages are sent
    // through the outbox AFTER registration below (the connection
    // must be live for `send_to_worker` to reach it). The superseded
    // link's fate follows upstream driver `connect`: a restarted
    // instance loses it (and every draining link) at once; a
    // same-instance link with replies in flight drains
    // make-before-break under GOAWAY Superseded for DRAIN_GRACE.
    let previous = link::live_connection(&machine);
    let (resume_messages, disposition) =
        stark_core::machine_driver::on_hello(&machine, &hello, previous.as_deref());
    match disposition {
        stark_core::machine_driver::HelloPreviousDisposition::Restarted => {
            if let Some(previous) = &previous {
                previous.abort.abort();
            }
            for stale in link::take_draining_connections(&machine) {
                stale.abort.abort();
            }
        }
        stark_core::machine_driver::HelloPreviousDisposition::Lost => {
            if let Some(previous) = &previous {
                // Upstream `lose`: pending on the old link fails now,
                // not when its carrier eventually ends.
                stark_core::machine_driver::on_draining_link_ended(&machine, previous.id);
                previous.abort.abort();
            }
        }
        stark_core::machine_driver::HelloPreviousDisposition::Draining => {
            if let Some(previous) = &previous {
                link::mark_draining(previous.clone());
                if let Some(mux) = &previous.mux {
                    mux.go_away(
                        stark_core::machine_mux::reset_code::SUPERSEDED,
                        Some("link superseded"),
                    );
                }
                let watcher = previous.clone();
                let watcher_machine = machine.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(stark_core::machine_driver::DRAIN_GRACE).await;
                    if link::is_draining_connection(&watcher) {
                        stark_core::machine_driver::on_draining_link_ended(
                            &watcher_machine,
                            watcher.id,
                        );
                        link::finish_draining_connection(&watcher);
                    }
                });
            }
        }
        stark_core::machine_driver::HelloPreviousDisposition::NoPrevious => {}
    }
    drop(handshake_permit);
    let relayed = describe.as_ref().is_some_and(|describe| {
        let desc = describe();
        desc.get("type").and_then(Value::as_str) == Some("iroh")
            && desc.pointer("/route/path").and_then(Value::as_str) == Some("relayed")
    });
    let protocol = hello.get("protocol").and_then(Value::as_i64).unwrap_or(3);
    if protocol >= 4 {
        // Protocol 4 (mux-v1): the hello arrived over v3 frames;
        // the rest of the link runs over the mux session (control
        // channel JSON parity with v3 messages).
        let ciphers = Arc::new(tokio::sync::Mutex::new(ciphers));
        let mut mux_options =
            stark_core::machine_mux::MuxOptions::new(stark_core::machine_mux::Role::Home);
        mux_options.relayed = relayed;
        let session = stark_core::machine_mux::MuxSession::open_session(
            tx.clone(),
            rx.clone(),
            ciphers,
            mux_options,
        )
        .await;
        let (outbox_tx, mut outbox_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let writer_session = session.clone();
        let abort = tokio::spawn(async move {
            while let Some(message) = outbox_rx.recv().await {
                writer_session.send(message);
            }
        })
        .abort_handle();
        let connection = Arc::new(link::MachineConnection {
            id: link::next_connection_id(),
            machine: machine.clone(),
            hello: hello.clone(),
            key_b64: key_b64.clone(),
            outbox: outbox_tx,
            abort,
            mux: Some(session.clone()),
            links: std::sync::Mutex::new(hello_links.clone()),
            describe: describe.clone(),
        });
        let _ = link::swap_connection(connection.clone());
        for message in resume_messages {
            let _ = connection.outbox.send(message);
        }
        stark_core::machine_peer::replay_ended_links(&machine, close_links.clone());
        loop {
            if !link::is_current_connection(&connection)
                && !link::is_draining_connection(&connection)
            {
                break;
            }
            let Some(value) = session.next_message().await else {
                break;
            };
            if value.get("type").and_then(Value::as_str) == Some("fs")
                && value.get("call").is_none()
            {
                stark_core::machine_driver::handle_worker_message_on(
                    &machine,
                    &value,
                    Some(connection.id),
                );
                continue;
            }
            if value.get("type").and_then(Value::as_str) == Some("hello") {
                // A second hello ends the link (upstream workerCodec).
                break;
            }
            stark_core::machine_driver::handle_worker_message_on(
                &machine,
                &value,
                Some(connection.id),
            );
            if link::is_draining_connection(&connection)
                && stark_core::machine_driver::link_drained(
                    &machine,
                    connection.id,
                    connection
                        .mux
                        .as_ref()
                        .map(|mux| mux.open_channels())
                        .unwrap_or(0),
                )
            {
                break;
            }
        }
        if link::is_current_connection(&connection) {
            stark_core::machine_driver::on_disconnect(&machine);
            link::unregister_connection_for(&connection);
        } else {
            // A superseded link ending changes nothing on the
            // active link (upstream `lose` is idempotent).
            stark_core::machine_driver::on_draining_link_ended(&machine, connection.id);
            link::finish_draining_connection(&connection);
        }
        return false;
    }
    // Outbound pump: one writer encrypts order-preserved driver
    // messages through the shared ciphers (upstream Frames.open lane
    // discipline). The inbound loop below owns receive ciphers via
    // the same Mutex guard only during encrypts.
    let ciphers = Arc::new(tokio::sync::Mutex::new(ciphers));
    let (outbox_tx, mut outbox_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writer_ciphers = ciphers.clone();
    let writer_tx = tx.clone();
    let abort = tokio::spawn(async move {
        while let Some(message) = outbox_rx.recv().await {
            let frames = {
                let mut guard = writer_ciphers.lock().await;
                link::frame_message(message.to_string().as_bytes(), &mut guard)
            };
            match frames {
                Ok(frames) => {
                    let mut failed = false;
                    for frame in frames {
                        if writer_tx.send(frame).await.is_err() {
                            failed = true;
                            break;
                        }
                    }
                    if failed {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
    .abort_handle();
    let connection = Arc::new(link::MachineConnection {
        id: link::next_connection_id(),
        machine: machine.clone(),
        hello: hello.clone(),
        key_b64: key_b64.clone(),
        outbox: outbox_tx,
        abort,
        mux: None,
        links: std::sync::Mutex::new(hello_links.clone()),
        describe: describe.clone(),
    });
    let _ = link::swap_connection(connection.clone());
    for message in resume_messages {
        let _ = connection.outbox.send(message);
    }
    stark_core::machine_peer::replay_ended_links(&machine, close_links);
    // Inbound loop: fs replies are handed to home-initiated waiters;
    // everything else (process output/exit, peer answers) is surfaced
    // by the driver slice. Any decode failure ends the link
    // (upstream frames semantics).
    loop {
        let message = {
            let mut guard = ciphers.lock().await;
            link::read_message(&mut guard, recv_frame.clone()).await
        };
        let message = match message {
            Ok(bytes) => bytes,
            Err(_) => break,
        };
        let Ok(text) = std::str::from_utf8(&message) else {
            break;
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            break;
        };
        if value.get("type").and_then(Value::as_str) == Some("fs") && value.get("call").is_none() {
            // Reply to a home-initiated fs call (driver pending map).
            stark_core::machine_driver::handle_worker_message_on(
                &machine,
                &value,
                Some(connection.id),
            );
            continue;
        }
        if value.get("type").and_then(Value::as_str) == Some("hello") {
            // A second hello ends the link (upstream workerCodec).
            break;
        }
        stark_core::machine_driver::handle_worker_message_on(&machine, &value, Some(connection.id));
        if link::is_draining_connection(&connection)
            && stark_core::machine_driver::link_drained(&machine, connection.id, 0)
        {
            break;
        }
    }
    if link::is_current_connection(&connection) {
        stark_core::machine_driver::on_disconnect(&machine);
        link::unregister_connection_for(&connection);
    } else {
        stark_core::machine_driver::on_draining_link_ended(&machine, connection.id);
        link::finish_draining_connection(&connection);
    }
    false
}

async fn join_machine_for_auth(
    store: &stark_store::ChatStore,
    key_b64: &str,
    has_secret: bool,
    secret: &[u8; 32],
) -> Result<String, stark_core::machine_link::Refused> {
    let records = store
        .machine_list()
        .await
        .map_err(|_| stark_core::machine_link::Refused)?;
    for record in &records {
        if record.is_paired_with(key_b64) {
            return Ok(record.name.clone());
        }
    }
    if !has_secret {
        return Err(stark_core::machine_link::Refused);
    }
    // Upstream `join` + `findInvitation`: scanning drops invitations
    // that already expired, then the matching invitation is spent on
    // the try (before the expiry / replace / key-conflict checks).
    let sweep_now = now_ms();
    for record in &records {
        if record.join_token_hash.is_empty() {
            continue;
        }
        if record.join_expires_ms <= sweep_now {
            let _ = store.machine_clear_invite(&record.name).await;
            continue;
        }
    }
    let presented = invite_digest(secret);
    for record in &records {
        if record.join_token_hash.is_empty() {
            continue;
        }
        let Some(spent) = store
            .machine_spend_invite(&record.name, &presented)
            .await
            .map_err(|_| stark_core::machine_link::Refused)?
        else {
            continue;
        };
        // Invite spent (regardless of the checks below, like upstream).
        let now = now_ms();
        if now >= spent.join_expires_ms {
            return Err(stark_core::machine_link::Refused);
        }
        if spent.has_key && !spent.invite_replace {
            return Err(stark_core::machine_link::Refused);
        }
        if records
            .iter()
            .any(|other| other.name != spent.name && other.is_paired_with(key_b64))
        {
            return Err(stark_core::machine_link::Refused);
        }
        let previous_key = spent
            .paired_key
            .clone()
            .or_else(|| spent.paired_keys().into_iter().last());
        store
            .machine_pair_key(&spent.name, key_b64)
            .await
            .map_err(|_| stark_core::machine_link::Refused)?;
        if previous_key.as_deref() != Some(key_b64) {
            if let Some(old) = stark_core::machine_link::live_connection(&spent.name)
                && old.key_b64 != key_b64
            {
                stark_core::machine_link::unregister_connection(&spent.name, &old.key_b64);
                old.abort.abort();
                stark_core::machine_driver::on_disconnect(&spent.name);
            }
            stark_core::machine_peer::key_replaced(&spent.name).await;
        }
        return Ok(spent.name.clone());
    }
    Err(stark_core::machine_link::Refused)
}
