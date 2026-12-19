//! Canonical filesystem routes + file watching — ports of upstream
//! `packages/server/src/handlers/fs.ts` (serveFile semantics),
//! `packages/core/src/filesystem.ts`, and
//! `packages/core/src/filesystem/file-watch.ts`. (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/filesystem.ts):
//! Stark locations are always local, so remote-environment reads and
//! the unavailable-plane 503s don't apply; fs.find ranks with a
//! subsequence scorer instead of fuzzysort over a maintained index.

use super::*;

use notify::Watcher as _;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const WATCH_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const WATCH_SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);
const WATCH_MAX_PER_LOCATION: usize = 256;
const FIND_DEFAULT_LIMIT: usize = 50;

fn service_unavailable(message: String) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(
            json!({"_tag": "ServiceUnavailableError", "message": message, "service": "filesystem"}),
        ),
    )
        .into_response()
}

fn file_not_found(path: &str, message: String) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"_tag": "FileNotFoundError", "path": path, "message": message})),
    )
        .into_response()
}

fn location_dir(state: &ServerState, query: &std::collections::HashMap<String, String>) -> PathBuf {
    PathBuf::from(crate::aliases::query_directory(state, query))
}

/// Lexical + symlink containment under the canonical location root
/// (upstream `FSUtil.contains` + realpath check for local roots).
fn confined_target(root: &std::path::Path, relative: &str) -> Option<PathBuf> {
    if relative.contains('\0') {
        return None;
    }
    let root_any: &std::path::Path = root;
    let joined = root_any.join(relative);
    let root_canon = std::fs::canonicalize(root_any).ok()?;
    let target_canon = std::fs::canonicalize(&joined).ok()?;
    target_canon
        .starts_with(&root_canon)
        .then_some(target_canon)
}

fn mime_for(path: &std::path::Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "ts" => "text/typescript",
        "tsx" => "text/typescript",
        "jsx" => "text/javascript",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "md" => "text/markdown",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
    .to_string()
}

const CSP: &str = "default-src 'none'; img-src 'self'; media-src 'self'; sandbox";

fn disposition(name: &str) -> String {
    if name.is_empty() {
        return "attachment".to_string();
    }
    let fallback: String = name
        .chars()
        .map(|c| {
            if (' '..='~').contains(&c) && !matches!(c, '"' | '\\' | '%') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn download_headers(path: &std::path::Path, mime: &str) -> Vec<(axum::http::HeaderName, String)> {
    let content_type = if is_htmlish(mime) {
        "text/plain; charset=utf-8".to_string()
    } else {
        mime.to_string()
    };
    vec![
        (axum::http::header::CONTENT_TYPE, content_type),
        (
            axum::http::header::CONTENT_DISPOSITION,
            disposition(
                path.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .as_deref()
                    .unwrap_or(""),
            ),
        ),
        (axum::http::header::CONTENT_SECURITY_POLICY, CSP.to_string()),
        (
            axum::http::header::REFERRER_POLICY,
            "no-referrer".to_string(),
        ),
        (
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            "nosniff".to_string(),
        ),
    ]
}

fn is_htmlish(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/html")
        || lower.starts_with("text/javascript")
        || lower.starts_with("application/javascript")
        || lower.starts_with("application/x-javascript")
        || lower.contains("/xml")
        || lower.contains("+xml")
}

fn etag_for(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("W/\"{:x}-{:x}\"", metadata.len(), modified)
}

fn strip_weak(tag: &str) -> &str {
    tag.trim().strip_prefix("W/").unwrap_or(tag.trim())
}

fn http_date(millis: u128) -> String {
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|t| t.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_default()
}

enum ByteRange {
    Full,
    Range(u64, u64),
    Unsatisfiable,
}

fn parse_byte_range(value: &str, size: u64) -> ByteRange {
    // Upstream ByteRange.parse: malformed/multi-range falls back to
    // a full-body 200; a well-formed but unsatisfiable range is 416.
    let Some(spec) = value.strip_prefix("bytes=") else {
        return ByteRange::Full;
    };
    if spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((start_text, end_text)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    if start_text.is_empty() {
        let Ok(suffix) = end_text.parse::<u64>() else {
            return ByteRange::Full;
        };
        if suffix == 0 || size == 0 {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Range(size.saturating_sub(suffix), size - 1);
    }
    let Ok(start) = start_text.parse::<u64>() else {
        return ByteRange::Full;
    };
    if end_text.is_empty() {
        if start >= size {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Range(start, size - 1);
    }
    let Ok(end) = end_text.parse::<u64>() else {
        return ByteRange::Full;
    };
    if start > end || start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Range(start, end.min(size - 1))
}

/// `GET /api/fs/read/{*path}` (upstream `fs.read` + `serveFile`).
pub(crate) async fn fs_read_handler(
    State(state): State<ServerState>,
    Path(raw_path): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let root = location_dir(&state, &query);
    let decoded = percent_decode_path(&raw_path);
    let Some(relative) = decoded else {
        return file_not_found(&raw_path, format!("File not found: {raw_path}"));
    };
    let Some(target) = confined_target(&root, &relative) else {
        return file_not_found(&relative, format!("File not found: {relative}"));
    };
    let metadata = match tokio::fs::metadata(&target).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => {
            return file_not_found(&relative, format!("File not found: {relative}"));
        }
    };
    let size = metadata.len();
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let etag = etag_for(&metadata);
    let last_modified = (modified_ms > 0).then(|| http_date(modified_ms));
    let mut validator_headers: Vec<(axum::http::HeaderName, String)> = vec![
        (
            axum::http::header::CACHE_CONTROL,
            "private, no-cache, no-transform".to_string(),
        ),
        (axum::http::header::ETAG, etag.clone()),
    ];
    if let Some(last_modified) = &last_modified {
        validator_headers.push((axum::http::header::LAST_MODIFIED, last_modified.clone()));
    }
    // Conditional requests (upstream isNotModified).
    let if_none_match = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    let if_modified_since = headers
        .get(axum::http::header::IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok());
    let not_modified = if let Some(header) = if_none_match {
        header
            .split(',')
            .any(|tag| tag.trim() == "*" || strip_weak(tag) == strip_weak(&etag))
    } else if let (Some(header), Some(last_modified)) = (if_modified_since, &last_modified) {
        chrono::DateTime::parse_from_rfc2822(last_modified)
            .ok()
            .zip(chrono::DateTime::parse_from_rfc2822(header.trim()).ok())
            .is_some_and(|(ours, theirs)| ours.timestamp_millis() <= theirs.timestamp_millis())
    } else {
        false
    };
    let mut all_headers = download_headers(&target, &mime_for(&target));
    if not_modified {
        all_headers.extend(validator_headers);
        let mut response = axum::body::Body::empty().into_response();
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        for (name, value) in all_headers {
            response.headers_mut().insert(
                name,
                value
                    .parse()
                    .unwrap_or_else(|_| axum::http::HeaderValue::from_static("")),
            );
        }
        return response;
    }
    // Range (GET only semantics upstream; this route is GET).
    let range_header = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let if_range_ok = match headers.get("if-range").and_then(|v| v.to_str().ok()) {
        None => true,
        Some(value) => {
            let value = value.trim();
            if value.starts_with('"') || value.starts_with("W/") {
                strip_weak(value) == strip_weak(&etag)
            } else {
                match (&last_modified, chrono::DateTime::parse_from_rfc2822(value)) {
                    (Some(ours), Ok(theirs)) => chrono::DateTime::parse_from_rfc2822(ours)
                        .is_ok_and(|ours| ours.timestamp_millis() == theirs.timestamp_millis()),
                    _ => false,
                }
            }
        }
    };
    let range = match &range_header {
        Some(value) if if_range_ok => parse_byte_range(value, size),
        _ => ByteRange::Full,
    };
    if matches!(range, ByteRange::Unsatisfiable) {
        return (
            StatusCode::RANGE_NOT_SATISFIABLE,
            [
                (axum::http::header::ACCEPT_RANGES, "bytes".to_string()),
                (
                    axum::http::header::CACHE_CONTROL,
                    "private, no-store".to_string(),
                ),
                (axum::http::header::CONTENT_RANGE, format!("bytes */{size}")),
            ],
        )
            .into_response();
    }
    let (offset, length, status) = match range {
        ByteRange::Range(start, end) => (start, end + 1 - start, StatusCode::PARTIAL_CONTENT),
        _ => (0, size, StatusCode::OK),
    };
    let bytes = match read_slice(&target, offset, length).await {
        Ok(bytes) => bytes,
        Err(error) => return service_unavailable(error.to_string()),
    };
    all_headers.extend(validator_headers);
    all_headers.push((axum::http::header::ACCEPT_RANGES, "bytes".to_string()));
    if status == StatusCode::PARTIAL_CONTENT {
        all_headers.push((
            axum::http::header::CONTENT_RANGE,
            format!("bytes {}-{}/{size}", offset, offset + length - 1),
        ));
    }
    let mut response = bytes.into_response();
    *response.status_mut() = status;
    for (name, value) in all_headers {
        response.headers_mut().insert(
            name,
            value
                .parse()
                .unwrap_or_else(|_| axum::http::HeaderValue::from_static("")),
        );
    }
    response
}

async fn read_slice(path: &std::path::Path, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset)).await?;
    }
    let mut buf = Vec::with_capacity(length.min(64 * 1024 * 1024) as usize);
    file.take(length).read_to_end(&mut buf).await?;
    Ok(buf)
}

fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn relative_to(root: &std::path::Path, target: &std::path::Path) -> String {
    pathdiff(root, target)
}

fn pathdiff(root: &std::path::Path, target: &std::path::Path) -> String {
    use std::path::Component;
    let root_parts: Vec<String> = root
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    let target_parts: Vec<String> = target
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    let mut common = 0;
    while common < root_parts.len()
        && common < target_parts.len()
        && root_parts[common] == target_parts[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..root_parts.len() {
        parts.push("..".to_string());
    }
    parts.extend(target_parts[common..].iter().cloned());
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// `GET /api/fs/list` (upstream `fs.list`): direct children, dirs
/// first, paths relative to the location.
pub(crate) async fn fs_list_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let root = location_dir(&state, &query);
    let path_param = query
        .get("path")
        .cloned()
        .unwrap_or_else(|| ".".to_string());
    let directory = if std::path::Path::new(&path_param).is_absolute() {
        PathBuf::from(&path_param)
    } else {
        root.join(&path_param)
    };
    let read_dir = match tokio::fs::read_dir(&directory).await {
        Ok(dir) => dir,
        Err(_) => {
            return file_not_found(&path_param, format!("Directory not found: {path_param}"));
        }
    };
    let mut entries: Vec<(bool, String)> = Vec::new();
    let mut dir = read_dir;
    while let Ok(Some(entry)) = dir.next_entry().await {
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        let (is_dir, kind) = if ft.is_dir() {
            (true, "directory")
        } else if ft.is_file() {
            (false, "file")
        } else {
            continue;
        };
        let absolute = entry.path();
        let mut rel = relative_to(&root, &absolute);
        if is_dir {
            rel.push('/');
        }
        entries.push((is_dir, rel));
        let _ = kind;
    }
    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });
    let entries: Vec<Value> = entries
        .into_iter()
        .map(|(is_dir, path)| {
            json!({
                "path": path,
                "type": if is_dir { "directory" } else { "file" },
            })
        })
        .collect();
    crate::aliases::location_json(&state, &query, Value::Array(entries))
}

const FIND_SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    ".deep_agents",
];

fn fuzzy_score(query: &str, target: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let query_lower = query.to_ascii_lowercase();
    let target_lower = target.to_ascii_lowercase();
    let mut score: i64 = 0;
    let mut ti = 0usize;
    let mut consecutive = 0i64;
    let bytes = target_lower.as_bytes();
    for qc in query_lower.chars() {
        let mut found = false;
        while ti < bytes.len() {
            let c = bytes[ti] as char;
            ti += 1;
            if c == qc {
                found = true;
                consecutive += 1;
                score += 10 + consecutive * 4;
                if c == '/' || qc == '/' {
                    score += 6;
                }
                break;
            } else {
                consecutive = 0;
                score -= 1;
            }
        }
        if !found {
            return None;
        }
    }
    score -= (target.len() as i64) / 16;
    Some(score)
}

/// `GET /api/fs/find` (upstream `fs.find`): ranked recursive entries.
pub(crate) async fn fs_find_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let root = location_dir(&state, &query);
    let needle = query.get("query").cloned().unwrap_or_default();
    let wanted_type = query.get("type").cloned();
    let limit: usize = query
        .get("limit")
        .and_then(|raw| raw.parse().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(FIND_DEFAULT_LIMIT);
    let mut scored: Vec<(i64, String, bool)> = Vec::new();
    collect_find_entries(&root, &root, 0, &needle, &mut scored);
    if let Some(wanted) = &wanted_type {
        scored.retain(|(_, _, is_dir)| {
            (wanted == "directory" && *is_dir) || (wanted == "file" && !*is_dir)
        });
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(limit);
    let entries: Vec<Value> = scored
        .into_iter()
        .map(|(_, path, is_dir)| {
            json!({
                "path": if is_dir { format!("{path}/") } else { path },
                "type": if is_dir { "directory" } else { "file" },
            })
        })
        .collect();
    crate::aliases::location_json(&state, &query, Value::Array(entries))
}

fn collect_find_entries(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    needle: &str,
    out: &mut Vec<(i64, String, bool)>,
) {
    if depth > 32 {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir();
        if is_dir && FIND_SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        if !is_dir && !ft.is_file() {
            continue;
        }
        let rel = relative_to(root, &entry.path());
        if let Some(score) = fuzzy_score(needle, &rel) {
            out.push((score, rel, is_dir));
        }
        if is_dir {
            collect_find_entries(root, &entry.path(), depth + 1, needle, out);
        }
    }
}

/// `POST /api/experimental/fs/write` (upstream `fs.write`).
pub(crate) async fn fs_write_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    let root = location_dir(&state, &query);
    let Some(path_param) = query.get("path").filter(|p| !p.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": "path is required", "field": "path"})),
        )
            .into_response();
    };
    let target = if std::path::Path::new(path_param).is_absolute() {
        PathBuf::from(path_param)
    } else {
        root.join(path_param)
    };
    if let Some(parent) = target.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return service_unavailable(error.to_string());
    }
    if let Err(error) = std::fs::write(&target, &body) {
        return service_unavailable(error.to_string());
    }
    crate::aliases::location_json(
        &state,
        &query,
        json!({"path": target.to_string_lossy().replace('\\', "/")}),
    )
}

// ---------------------------------------------------------------------------
// FileWatch (upstream filesystem/file-watch.ts)

struct WatchEntry {
    expires_ms: i64,
}

pub struct FileWatchService {
    watches: Mutex<HashMap<(String, String), WatchEntry>>,
}

static FILE_WATCH: OnceLock<FileWatchService> = OnceLock::new();
static FEED_CELL: OnceLock<std::sync::Arc<crate::event_feed::EventFeed>> = OnceLock::new();
static NOTIFY_WATCHER: OnceLock<Mutex<notify::RecommendedWatcher>> = OnceLock::new();

pub(crate) fn file_watch() -> &'static FileWatchService {
    FILE_WATCH.get_or_init(|| FileWatchService {
        watches: Mutex::new(HashMap::new()),
    })
}

/// Wires the global event feed as the `filesystem.changed` sink
/// (called once at server startup).
pub(crate) fn init_file_watch(feed: std::sync::Arc<crate::event_feed::EventFeed>) {
    let _ = FEED_CELL.set(feed);
    file_watch().ensure_sweeper();
}

impl FileWatchService {
    fn publish_changed(&self, file: &std::path::Path) {
        let Some(feed) = FEED_CELL.get() else {
            return;
        };
        let exists = file.exists();
        feed.publish(&ServerEvent::new(
            "filesystem.changed",
            json!({
                "file": file.to_string_lossy().replace('\\', "/"),
                "event": if exists { "change" } else { "unlink" },
            }),
        ));
    }

    pub fn watch(&self, location_directory: &str, file: &std::path::Path) {
        let key = (
            location_directory.to_string(),
            file.to_string_lossy().to_string(),
        );
        let expires = chrono::Utc::now().timestamp_millis() + WATCH_TTL_MS;
        let mut watches = self.watches.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = watches.get_mut(&key) {
            entry.expires_ms = expires;
            return;
        }
        // Evict soonest-expiring at capacity (upstream).
        let same_location: Vec<(String, i64)> = watches
            .iter()
            .filter(|(existing, _)| existing.0 == key.0)
            .map(|(existing, entry)| (existing.1.clone(), entry.expires_ms))
            .collect();
        if same_location.len() >= WATCH_MAX_PER_LOCATION
            && let Some((soonest, _)) = same_location.into_iter().min_by_key(|(_, expiry)| *expiry)
        {
            watches.remove(&(key.0.clone(), soonest));
        }
        watches.insert(
            key.clone(),
            WatchEntry {
                expires_ms: expires,
            },
        );
        drop(watches);
        self.register_parent(file);
        self.ensure_sweeper();
    }

    pub fn unwatch(&self, location_directory: &str, file: &std::path::Path) {
        let key = (
            location_directory.to_string(),
            file.to_string_lossy().to_string(),
        );
        self.watches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
    }

    fn notify_watcher(&self) -> Option<&'static Mutex<notify::RecommendedWatcher>> {
        if let Some(watcher) = NOTIFY_WATCHER.get() {
            return Some(watcher);
        }
        // Created once; the event loop drains the channel forever.
        // Creation happens on first watch so the blocking receiver
        // task only spawns inside a runtime.
        static STARTED: OnceLock<bool> = OnceLock::new();
        let started = *STARTED.get_or_init(|| {
            if tokio::runtime::Handle::try_current().is_err() {
                return false;
            }
            let (tx, rx) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
            let watcher = notify::recommended_watcher(move |event| {
                let _ = tx.send(event);
            });
            let Ok(watcher) = watcher else {
                return false;
            };
            tokio::task::spawn_blocking(move || {
                let service = file_watch();
                let rx = rx;
                loop {
                    match rx.recv() {
                        Ok(Ok(event)) => {
                            let watched: std::collections::HashSet<String> = service
                                .watches
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .keys()
                                .map(|(_, file)| file.clone())
                                .collect();
                            let mut seen = std::collections::HashSet::new();
                            for path in &event.paths {
                                let key = path.to_string_lossy().to_string();
                                if watched.contains(&key) && seen.insert(key) {
                                    service.publish_changed(path);
                                }
                            }
                        }
                        Ok(Err(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            let _ = NOTIFY_WATCHER.set(Mutex::new(watcher));
            true
        });
        let _ = started;
        NOTIFY_WATCHER.get()
    }

    fn register_parent(&self, file: &std::path::Path) {
        let Some(parent) = file.parent() else {
            return;
        };
        let Some(watcher) = self.notify_watcher() else {
            return;
        };
        let mut guard = watcher.lock().unwrap_or_else(|p| p.into_inner());
        let _ = guard.watch(parent, notify::RecursiveMode::NonRecursive);
    }

    fn ensure_sweeper(&self) {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return;
            };
            handle.spawn(async {
                loop {
                    tokio::time::sleep(WATCH_SWEEP_INTERVAL).await;
                    let service = file_watch();
                    let now = chrono::Utc::now().timestamp_millis();
                    let mut watches = service.watches.lock().unwrap_or_else(|p| p.into_inner());
                    watches.retain(|_, entry| entry.expires_ms > now);
                }
            });
        });
    }
}

/// `POST /api/experimental/fs/watch` (upstream `fs.watch`).
pub(crate) async fn fs_watch_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let root = location_dir(&state, &query);
    let Some(rel) = request.get("path").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": "path is required", "field": "path"})),
        )
            .into_response();
    };
    let Some(target) = confined_target(&root, rel) else {
        return file_not_found(rel, format!("File not found: {rel}"));
    };
    file_watch().watch(&root.to_string_lossy(), &target);
    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /api/experimental/fs/watch` (upstream `fs.unwatch`).
pub(crate) async fn fs_unwatch_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(request): Json<Value>,
) -> Response {
    let root = location_dir(&state, &query);
    if let Some(rel) = request.get("path").and_then(Value::as_str) {
        let target = root.join(rel);
        file_watch().unwatch(&root.to_string_lossy(), &target);
    }
    StatusCode::NO_CONTENT.into_response()
}
