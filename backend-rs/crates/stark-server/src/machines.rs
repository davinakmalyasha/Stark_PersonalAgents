//! Machines (slice A: registry + file tickets; the worker link WS
//! lands in slice B) — ports of upstream
//! `packages/protocol/src/groups/machine.ts` list/add/remove/update
//! and file ticket/read/list endpoints.
//!
//! DIVERGES FROM vendor/opencode (packages/protocol/src/groups/
//! machine.ts, packages/core/src/machine/):
//! - No worker link yet: machines stay `unpaired`; file reads for
//!   machine paths return 503 (not online) until slice B. Local and
//!   workspace paths serve from this server's filesystem.
//! - Join strings are opaque expiring tokens (upstream encodes the
//!   Noise static key + reach set); the worker handshake validates
//!   them in slice B.
//! - Update targets a worker that cannot be reached: 503.

use super::*;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use sha2::Digest as _;

const FILE_READ_PATH: &str = "/api/experimental/machine/file/read";
const TICKET_TTL_MS: i64 = 60 * 60 * 1000;
const JOIN_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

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
    let status = if record.paired_key.is_some() {
        json!({"type": "offline"})
    } else {
        json!({"type": "unpaired"})
    };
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

fn hash_token(token: &str) -> String {
    let digest = sha2::Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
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
    if let Ok(Some(existing)) = state.store.machine_get(name).await
        && existing.paired_key.is_some()
        && !replace
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": format!("machine '{name}' already exists")})),
        )
            .into_response();
    }
    let token = new_token();
    let now = now_ms();
    let record = stark_store::MachineRecord {
        name: name.to_string(),
        reach_json: serde_json::to_string(&urls).unwrap_or_else(|_| "[]".to_string()),
        join_token_hash: hash_token(&token),
        join_expires_ms: now + JOIN_TTL_MS,
        paired_key: None,
        created_at: now,
        updated_at: now,
    };
    match state.store.machine_put(&record).await {
        Ok(()) => Json(json!({
            "data": {
                "name": name,
                "join": token,
                "expires": record.join_expires_ms,
                "reach": urls.iter().map(|url| json!({"type": "url", "url": url})).collect::<Vec<_>>(),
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
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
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

pub(crate) async fn machine_file_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let raw_path = query.get("path").cloned().unwrap_or_default();
    let parsed = match parse_machine_path(&raw_path) {
        Ok(parsed) => parsed,
        Err(message) => return file_error(400, message),
    };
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
