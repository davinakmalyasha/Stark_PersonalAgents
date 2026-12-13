//! Machines (slice A registry/tickets + slice B worker link) — ports
//! of upstream `packages/protocol/src/groups/machine.ts`
//! list/add/remove/update, file ticket/read/list endpoints, and the
//! Noise-XX worker link (`packages/core/src/machine/{link,frames,
//! identity,join}.ts`, protocol 3).
//!
//! DIVERGES FROM vendor/opencode (packages/protocol/src/groups/
//! machine.ts, packages/core/src/machine/):
//! - Protocol 4 (mux-v1) links are refused with the upstream
//!   hello-refused hint until mux lands (see machine_link.rs).
//! - Update still reports 503 for offline machines; online update
//!   application (ToWorker `update`) lands with the worker-driver
//!   slice. Machine process tools (`cd`, `gpu:` shell routing) are
//!   the next slice; file read/list over the link are live.
//! - Local and workspace paths serve from this server's filesystem.

use super::*;

use std::collections::HashMap;
use std::path::PathBuf;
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
    // ^[a-z][a-z0-9-]{1,62}$ and not "local" (upstream Machine.Name).
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    name.len() >= 2
        && name.len() <= 63
        && name != "local"
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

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
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": format!("machine '{name}' already exists")})),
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
    let reach_values: Vec<Value> = urls
        .iter()
        .map(|url| json!({"type": "url", "url": url}))
        .collect();
    let join = stark_core::machine_link::encode_join(&stark_core::machine_link::JoinValue {
        home: home.public_key(),
        secret,
        expires,
        reach: reach_values.clone(),
    });
    // Upstream refuses over-long join strings (4096 cap).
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
        paired_key: if replace { None } else { preserved_key },
        paired_keys_json: if replace {
            "[]".to_string()
        } else {
            preserved_keys
        },
        incompatible_json: existing.as_ref().and_then(|r| r.incompatible_json.clone()),
        invite_replace: replace,
        has_key: false,
        created_at: existing.map(|record| record.created_at).unwrap_or(now),
        updated_at: now,
    };
    match state.store.machine_put(&record).await {
        Ok(()) => Json(json!({
            "data": {
                "name": name,
                "join": join,
                "expires": expires,
                "reach": reach_values,
            }
        }))
        .into_response(),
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
                stark_core::machine_link::unregister_connection(&name, &connection.key_b64);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => not_found(format!("machine not found: {name}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

pub(crate) async fn machine_update_handler(
    State(state): State<ServerState>,
    Path(name): Path<String>,
    Json(_request): Json<Value>,
) -> Response {
    match state.store.machine_get(&name).await {
        Ok(Some(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": format!("machine '{name}' is not online")})),
        )
            .into_response(),
        Ok(None) => not_found(format!("machine not found: {name}")).into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Machine paths

#[derive(Debug, Clone, PartialEq)]
pub enum MachinePath {
    /// Server-local absolute path (incl. Windows drive forms).
    Local(PathBuf),
    /// `{machine}:/abs` or `{machine}:~/...` on a paired machine.
    Machine { name: String, inner: String },
    /// `wrk_<id>:/rel` inside a Stark workspace.
    Workspace { id: String, rel: String },
}

pub fn parse_machine_path(raw: &str) -> Result<MachinePath, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("path is empty".to_string());
    }
    // Windows drive: C:/... or C:\...
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
    {
        return Ok(MachinePath::Local(PathBuf::from(raw.replace('\\', "/"))));
    }
    if let Some((prefix, rest)) = raw.split_once(':') {
        if valid_machine_name(prefix) && prefix != "local" {
            if let Some(id) = prefix.strip_prefix("wrk_") {
                let _ = id;
                return Ok(MachinePath::Workspace {
                    id: prefix.to_string(),
                    rel: rest.trim_start_matches('/').to_string(),
                });
            }
            return Ok(MachinePath::Machine {
                name: prefix.to_string(),
                inner: rest.to_string(),
            });
        }
        if prefix == "local" {
            return Ok(MachinePath::Local(
                rest.strip_prefix("~/")
                    .map(|rel| home_dir().join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)))
                    .unwrap_or_else(|| PathBuf::from(rest)),
            ));
        }
    }
    if let Some(rel) = raw.strip_prefix("~/") {
        return Ok(MachinePath::Local(
            home_dir().join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)),
        ));
    }
    if raw.starts_with('/') || raw.starts_with('\\') || std::path::Path::new(raw).is_absolute() {
        return Ok(MachinePath::Local(PathBuf::from(raw)));
    }
    Err(format!(
        "path must be an absolute machine or workspace path: {raw}"
    ))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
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

/// Sends one fs call to a live worker and awaits its reply by `req`.
/// The connection's inbound loop answers fs calls addressed TO the
/// home; worker-originated calls are answered there. Home-originated
/// calls ride the same outbox; replies arrive as `fs` messages on the
/// inbound loop and are matched by the pending map below.
type FsPending = HashMap<(String, i64), tokio::sync::oneshot::Sender<Value>>;

fn fs_pending() -> &'static Mutex<FsPending> {
    static PENDING: OnceLock<Mutex<FsPending>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_fs_req() -> i64 {
    static COUNTER: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Delivers an inbound `fs` reply to its waiter (called from the
/// link's inbound loop). Returns false when nobody waits (stale).
pub fn deliver_fs_reply(machine: &str, reply: &Value) -> bool {
    let req = reply.get("req").and_then(Value::as_i64).unwrap_or(0);
    let Some(sender) = fs_pending()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&(machine.to_string(), req))
    else {
        return false;
    };
    let _ = sender.send(reply.clone());
    true
}

async fn call_worker_fs(
    connection: &Arc<stark_core::machine_link::MachineConnection>,
    call: Value,
) -> Option<Value> {
    let req = next_fs_req();
    let mut call = call;
    call["req"] = json!(req);
    let (tx, rx) = tokio::sync::oneshot::channel();
    fs_pending()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((connection.machine.clone(), req), tx);
    if connection.outbox.send(call).is_err() {
        fs_pending()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(connection.machine.clone(), req));
        return None;
    }
    tokio::time::timeout(Duration::from_secs(30), rx)
        .await
        .ok()
        .and_then(|result| result.ok())
}

fn remote_fs_error(reply: &Value, raw_path: &str) -> Option<Response> {
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let error = reply.get("error").cloned().unwrap_or(Value::Null);
    let kind = error
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("machine file operation failed: {raw_path}"));
    Some(match kind {
        "not_found" => file_error(404, message),
        "wrong_kind" => file_error(400, message),
        _ => file_error(400, message),
    })
}

async fn machine_remote_read(
    connection: &Arc<stark_core::machine_link::MachineConnection>,
    raw_path: &str,
    inner: &str,
    headers: &axum::http::HeaderMap,
) -> Response {
    let Some(stat) = call_worker_fs(
        connection,
        json!({"type": "fs", "call": "stat", "path": inner}),
    )
    .await
    else {
        return file_error(
            503,
            format!("machine '{}' is not online", connection.machine),
        );
    };
    if let Some(response) = remote_fs_error(&stat, raw_path) {
        return response;
    }
    let info = stat.get("result").cloned().unwrap_or(Value::Null);
    if info.get("type").and_then(Value::as_str) != Some("file") {
        return file_error(400, format!("not a file: {raw_path}"));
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
        (end_inclusive + 1 - start) as usize
    };
    let read_call = if status == StatusCode::PARTIAL_CONTENT {
        json!({
            "type": "fs", "call": "read", "path": inner,
            "range": {"offset": start, "length": length},
        })
    } else {
        json!({"type": "fs", "call": "read", "path": inner})
    };
    let Some(read) = call_worker_fs(connection, read_call).await else {
        return file_error(
            503,
            format!("machine '{}' is not online", connection.machine),
        );
    };
    if let Some(response) = remote_fs_error(&read, raw_path) {
        return response;
    }
    use base64::Engine as _;
    let bytes = read
        .get("result")
        .and_then(|result| result.get("bytes"))
        .and_then(Value::as_str)
        .and_then(|text| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(text)
                .ok()
                .or_else(|| base64::engine::general_purpose::STANDARD.decode(text).ok())
        })
        .unwrap_or_default();
    let mut response_headers = vec![
        (axum::http::header::ETAG, etag),
        (axum::http::header::LAST_MODIFIED, http_date(mtime_ms)),
        (axum::http::header::ACCEPT_RANGES, "bytes".to_string()),
    ];
    if status == StatusCode::PARTIAL_CONTENT {
        response_headers.push((
            axum::http::header::CONTENT_RANGE,
            format!("bytes {start}-{end_inclusive}/{size}"),
        ));
    }
    let mime = mime_for(std::path::Path::new(inner), &bytes);
    response_headers.push((axum::http::header::CONTENT_TYPE, mime));
    let mut response = bytes.into_response();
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
    let Some(reply) = call_worker_fs(
        connection,
        json!({"type": "fs", "call": "list", "path": inner}),
    )
    .await
    else {
        return file_error(
            503,
            format!("machine '{}' is not online", connection.machine),
        );
    };
    if let Some(response) = remote_fs_error(&reply, raw_path) {
        return response;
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

/// Executes one `fs` call against a filesystem root — used by tests
/// for the worker-side semantics (upstream worker executes FileCall
/// in `machine/driver.ts` terms): stat/list/read/write/append/
/// remove/mkdir/move. The home never runs these for a worker; the
/// worker answers home-initiated calls with its own executor.
#[allow(dead_code)]
pub(crate) async fn machine_fs_call(hello: &Value, call: &Value) -> Value {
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
        "stat" => match tokio::fs::metadata(&target).await {
            Ok(metadata) => ok(file_info_json(&metadata, is_windows)),
            Err(_) => not_found(),
        },
        "list" => {
            let mut dir = match tokio::fs::read_dir(&target).await {
                Ok(dir) => dir,
                Err(_) => return not_found(),
            };
            let mut entries = Vec::new();
            while let Ok(Some(entry)) = dir.next_entry().await {
                let is_dir = entry
                    .metadata()
                    .await
                    .map(|metadata| metadata.is_dir())
                    .unwrap_or(false);
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "type": if is_dir { "directory" } else { "file" },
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
                    "actual": "directory",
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
                "bytes": b64url_encode(&slice),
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
        "remove" => match tokio::fs::remove_file(&target).await {
            Ok(()) => ok(Value::Null),
            Err(_) => match tokio::fs::remove_dir(&target).await {
                Ok(()) => ok(Value::Null),
                Err(_) => not_found(),
            },
        },
        "mkdir" => match tokio::fs::create_dir(&target).await {
            Ok(()) => ok(Value::Null),
            Err(error) => failed(error.to_string()),
        },
        "move" => {
            let to_raw = call.get("to").and_then(Value::as_str).unwrap_or("");
            let dest = resolve(to_raw);
            if let Some(parent) = dest.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match tokio::fs::rename(&target, &dest).await {
                Ok(()) => ok(Value::Null),
                Err(error) => failed(error.to_string()),
            }
        }
        other => failed(format!("unknown fs call: {other}")),
    }
}

fn file_info_json(metadata: &std::fs::Metadata, _windows: bool) -> Value {
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    json!({
        "type": if metadata.is_dir() { "directory" } else { "file" },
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

pub(crate) async fn machine_link_handler(
    State(state): State<ServerState>,
    headers: axum::http::HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    if !is_link_upgrade(MACHINE_LINK_PATH, &headers, &axum::http::Method::GET) {
        return StatusCode::BAD_REQUEST.into_response();
    }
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
        let reader = tokio::spawn(async move {
            while let Some(Ok(message)) = receiver.next().await {
                match message {
                    Message::Binary(bytes) => {
                        if in_tx.send(bytes.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Message::Text(_) | Message::Ping(_) | Message::Pong(_) => {
                        // Binary only (upstream link contract).
                        break;
                    }
                    Message::Close(_) => break,
                }
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if sender.send(Message::Binary(frame.into())).await.is_err() {
                    break;
                }
            }
        });
        serve_machine_link(state, in_rx, out_tx).await;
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
    serve_machine_link(state, rx, tx).await
}

async fn serve_machine_link(
    state: ServerState,
    mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
) {
    use stark_core::machine_link as link;
    let Ok(home) = link::home_identity(&state.harness_root) else {
        return;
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
    let Ok((machine, key_b64, mut ciphers)) =
        link::accept_handshake(static_pair, &home, &mut rx, &tx, &authenticate).await
    else {
        return;
    };
    // First framed message must be the worker hello (10s deadline
    // inside accept covers handshake+hello upstream).
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    let recv_frame = {
        let rx = rx.clone();
        move || {
            let rx = rx.clone();
            async move { rx.lock().await.recv().await }
        }
    };
    let first = match tokio::time::timeout(
        Duration::from_secs(10),
        link::read_message(&mut ciphers, recv_frame.clone()),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        _ => return,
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
            return;
        }
        link::HelloVerdict::RejectedUnreadable => {
            let _ = state
                .store
                .machine_set_incompatible(&machine, Some(&json!({"type": "protocol-error"})))
                .await;
            return;
        }
    };
    let _ = state.store.machine_set_incompatible(&machine, None).await;
    let protocol = hello.get("protocol").and_then(Value::as_i64).unwrap_or(3);
    if protocol >= 4 {
        // Protocol 4 (mux-v1) is not served yet — same refusal hint.
        let hint = json!({
            "type": "hello-refused",
            "reason": "protocol-mismatch",
            "minProtocol": link::PROTOCOL_MIN,
            "maxProtocol": link::PROTOCOL_MAX,
        });
        if let Ok(frames) = link::frame_message(hint.to_string().as_bytes(), &mut ciphers) {
            for frame in frames {
                let _ = tx.send(frame).await;
            }
        }
        return;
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
        machine: machine.clone(),
        hello: hello.clone(),
        key_b64: key_b64.clone(),
        outbox: outbox_tx,
        abort,
    });
    link::register_connection(connection);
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
            // Reply to a home-initiated fs call (worker is the fs
            // executor; it never asks the home to run calls).
            let _ = deliver_fs_reply(&machine, &value);
            continue;
        }
        if value.get("type").and_then(Value::as_str) == Some("hello") {
            // A second hello ends the link (upstream workerCodec).
            break;
        }
    }
    link::unregister_connection(&machine, &key_b64);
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
    // Upstream `join`: find the invitation by digest(secret), spend it
    // on the try, then expiry / replace / key-conflict checks, then
    // overwrite the machine's single key.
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
        store
            .machine_pair_key(&spent.name, key_b64)
            .await
            .map_err(|_| stark_core::machine_link::Refused)?;
        return Ok(spent.name.clone());
    }
    Err(stark_core::machine_link::Refused)
}
