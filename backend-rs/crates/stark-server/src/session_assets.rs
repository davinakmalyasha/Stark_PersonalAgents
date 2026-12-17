//! Session media asset index (experimental `GET
//! /api/experimental/session/:sessionID/asset`, upstream
//! `packages/core/src/session/asset.ts` + `packages/util/src/media.ts`).
//!
//! DIVERGES FROM vendor/opencode:
//! - Stark derives the index per request from the session's canonical rollout
//!   messages instead of a `session_asset` SQLite table; there is no durable
//!   indexer, no `session.asset.*` event stream, and `time.updated` equals
//!   `time.created`.
//! - Blob ids are Stark's content hashes (no separate blob-id table), and
//!   width/height/duration metadata is omitted (Stark's blob rows carry no
//!   media dimensions).
//! - Non-image user attachments that never reach the rollout text are limited
//!   to what the canonical user-file/attachment records carry.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::*;

const SLOTS: i64 = 1_000_000;
const DEFAULT_LIMIT: usize = 100;

const ASSET_EXTENSIONS: &[(&str, &str)] = &[
    (".avif", "image/avif"),
    (".bmp", "image/bmp"),
    (".gif", "image/gif"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".ico", "image/x-icon"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
    (".webp", "image/webp"),
    (".avi", "video/x-msvideo"),
    (".m4v", "video/mp4"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp4", "video/mp4"),
    (".ogv", "video/ogg"),
    (".webm", "video/webm"),
    (".aac", "audio/aac"),
    (".aif", "audio/aiff"),
    (".aiff", "audio/aiff"),
    (".caf", "audio/x-caf"),
    (".flac", "audio/flac"),
    (".m4a", "audio/mp4"),
    (".mp3", "audio/mpeg"),
    (".oga", "audio/ogg"),
    (".ogg", "audio/ogg"),
    (".opus", "audio/ogg"),
    (".wav", "audio/wav"),
    (".weba", "audio/webm"),
    (".doc", "application/msword"),
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (".epub", "application/epub+zip"),
    (".key", "application/vnd.apple.keynote"),
    (".numbers", "application/vnd.apple.numbers"),
    (".odp", "application/vnd.oasis.opendocument.presentation"),
    (".ods", "application/vnd.oasis.opendocument.spreadsheet"),
    (".odt", "application/vnd.oasis.opendocument.text"),
    (".pages", "application/vnd.apple.pages"),
    (".pdf", "application/pdf"),
    (".ppt", "application/vnd.ms-powerpoint"),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (".rtf", "application/rtf"),
    (".xls", "application/vnd.ms-excel"),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (".zip", "application/zip"),
];

const DOCUMENT_MIMES: &[&str] = &[
    "application/msword",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/epub+zip",
    "application/vnd.apple.keynote",
    "application/vnd.apple.numbers",
    "application/vnd.apple.pages",
    "application/pdf",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/rtf",
    "application/vnd.ms-excel",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/zip",
    "application/vnd.oasis.opendocument.presentation",
    "application/vnd.oasis.opendocument.spreadsheet",
    "application/vnd.oasis.opendocument.text",
    "application/x-iwork-pages-sffpages",
    "application/x-iwork-numbers-sffnumbers",
    "application/x-iwork-keynote-sffkey",
    "application/x-iwork-keynote-sffkeynote",
    "application/x-zip-compressed",
    "text/rtf",
];

fn asset_mime(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    let extension = Path::new(&lower).extension()?.to_str()?;
    let extension = format!(".{extension}");
    ASSET_EXTENSIONS
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, mime)| *mime)
}

fn asset_type(mime: &str, name: Option<&str>) -> Option<&'static str> {
    let kind = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if kind.starts_with("image/") {
        return Some("image");
    }
    if kind.starts_with("video/") {
        return Some("video");
    }
    if kind.starts_with("audio/") {
        return Some("audio");
    }
    if DOCUMENT_MIMES.contains(&kind.as_str()) {
        return Some("document");
    }
    if !kind.is_empty() && kind != "application/octet-stream" {
        return None;
    }
    let sniffed = name.and_then(asset_mime)?;
    asset_type(sniffed, None)
}

#[derive(Default)]
pub(crate) struct AssetQuery {
    types: Vec<String>,
    order: String,
    counts: bool,
    source: Option<String>,
    message_id: Option<String>,
    distinct: bool,
    limit: usize,
    cursor: Option<(i64, i64)>,
}

fn invalid_field(message: &str, field: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "InvalidRequestError", "message": message, "field": field})),
    )
        .into_response()
}

#[allow(clippy::result_large_err)]
fn parse_bool_field(value: &str, field: &str) -> Result<bool, Response> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(invalid_field(
            &format!("{field} must be \"true\" or \"false\""),
            field,
        )),
    }
}

#[allow(clippy::result_large_err)]
pub(crate) fn parse_query(raw: Option<&str>) -> Result<AssetQuery, Response> {
    let mut query = AssetQuery {
        order: "asc".to_string(),
        limit: DEFAULT_LIMIT,
        ..Default::default()
    };
    let Some(raw) = raw else {
        return Ok(query);
    };
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        match key.as_ref() {
            "type" => {
                if !matches!(value.as_ref(), "image" | "video" | "audio" | "document") {
                    return Err(invalid_field(
                        "type must be image, video, audio or document",
                        "type",
                    ));
                }
                query.types.push(value.into_owned());
            }
            "order" => {
                if !matches!(value.as_ref(), "asc" | "desc") {
                    return Err(invalid_field("order must be asc or desc", "order"));
                }
                query.order = value.into_owned();
            }
            "counts" => query.counts = parse_bool_field(&value, "counts")?,
            "source" => {
                if !matches!(
                    value.as_ref(),
                    "user" | "tool" | "generated" | "reply" | "written"
                ) {
                    return Err(invalid_field(
                        "source must be user, tool, generated, reply or written",
                        "source",
                    ));
                }
                query.source = Some(value.into_owned());
            }
            "messageID" => query.message_id = Some(value.into_owned()),
            "distinct" => query.distinct = parse_bool_field(&value, "distinct")?,
            "limit" => {
                let Ok(limit) = value.parse::<usize>() else {
                    return Err(invalid_field("limit must be a positive integer", "limit"));
                };
                if limit == 0 {
                    return Err(invalid_field("limit must be a positive integer", "limit"));
                }
                query.limit = limit;
            }
            "cursor" => {
                let Some((seq, position)) = value.split_once('.') else {
                    return Err(invalid_field("invalid cursor", "cursor"));
                };
                let (Ok(seq), Ok(position)) = (seq.parse::<i64>(), position.parse::<i64>()) else {
                    return Err(invalid_field("invalid cursor", "cursor"));
                };
                query.cursor = Some((seq, position));
            }
            _ => {}
        }
    }
    Ok(query)
}

#[derive(Debug, Clone)]
struct Draft {
    slot: String,
    position: i64,
    source: &'static str,
    mime: String,
    name: Option<String>,
    call_id: Option<String>,
    hash: Option<String>,
    bytes: Option<i64>,
    candidates: Vec<PathBuf>,
    text: Option<String>,
}

struct Row {
    seq: i64,
    position: i64,
    key: String,
    asset_type: String,
    value: Value,
}

const GENERATORS: &[&str] = &[
    "generate_image",
    "experimental_image_generate",
    "generate_video",
    "experimental_video_generate",
];

fn resolve_path(directory: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|_| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        directory.join(expanded)
    }
}

fn decode_file_url(text: &str) -> Option<String> {
    let rest = text
        .strip_prefix("file://")
        .or_else(|| text.strip_prefix("file:"))?;
    let decoded = url::form_urlencoded::parse(rest.as_bytes())
        .map(|(key, value)| {
            if value.is_empty() {
                key.into_owned()
            } else {
                format!("{key}={value}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    // `form_urlencoded` turns '+' into space; file URLs keep it literal.
    let decoded = if decoded.contains(' ') && !rest.contains(' ') {
        decoded.replace(' ', "+")
    } else {
        decoded
    };
    let path = decoded.trim_start_matches('/');
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        Some(path.to_string())
    } else if cfg!(windows) {
        Some(format!("/{decoded}"))
    } else {
        Some(format!("/{}", decoded.trim_start_matches('/')))
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn decode_data_url(uri: &str) -> Option<Vec<u8>> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    if meta
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        base64::engine::general_purpose::STANDARD.decode(data).ok()
    } else {
        None
    }
}

fn parse_named_path(input: &Value) -> Option<String> {
    ["path", "filePath", "file_path"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

fn generated_drafts(text: &str, directory: &Path) -> Vec<(String, PathBuf, String, &'static str)> {
    let mut out = Vec::new();
    let absolute = |file: &str| {
        let bytes = file.as_bytes();
        file.starts_with('/')
            || (bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes[2] == b'\\' || bytes[2] == b'/'))
    };
    for line in text.lines() {
        // `Saved image: <path> (<model>).`, `Saved 2 images: <p1>, <p2> (<model>).`,
        // `Saved 1 of 2 images: <path> (<model>); stopped at ...`.
        let mut from_images = false;
        if let Some(rest) = line.strip_prefix("Saved ") {
            let colon = rest.find(": ");
            let label = colon.map(|at| &rest[..at]).unwrap_or("");
            if (label == "image" || label.ends_with(" images") || label.ends_with(" image"))
                && let Some(at) = colon
            {
                let tail = &rest[at + 2..];
                if let Some(close) = tail.rfind(") (") {
                    let list = &tail[..close];
                    for file in list.split(", ") {
                        if absolute(file) {
                            let mime = asset_mime(file).unwrap_or("image/png");
                            out.push((
                                format!("generated:{}", out.len()),
                                resolve_path(directory, file),
                                mime.to_string(),
                                if mime.starts_with("video/") {
                                    "video"
                                } else {
                                    "image"
                                },
                            ));
                        }
                    }
                    from_images = true;
                }
            }
        }
        if from_images {
            continue;
        }
        // `Saved video: <path>.`, `Saved 2 videos: <p1>, <p2>.`
        if let Some(rest) = line.strip_prefix("Saved ") {
            let colon = rest.find(": ");
            let label = colon.map(|at| &rest[..at]).unwrap_or("");
            if (label == "video" || label.ends_with(" videos") || label.ends_with(" video"))
                && let Some(at) = colon
            {
                let list = rest[at + 2..].trim_end_matches('.');
                for file in list.split(", ") {
                    if absolute(file) {
                        let mime = asset_mime(file).unwrap_or("video/mp4");
                        out.push((
                            format!("generated:{}", out.len()),
                            resolve_path(directory, file),
                            mime.to_string(),
                            if mime.starts_with("image/") {
                                "image"
                            } else {
                                "video"
                            },
                        ));
                    }
                }
            }
        }
    }
    out
}

fn mention_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"`([^`\n]+)`|"([^"\n]+)"|'([^'\n]+)'|\[[^\]\n]*\]\(([^)\n]+)\)|([^\s`"'()\[\]<>]+)"#,
        )
        .expect("mention regex")
    })
}

fn fenced_code_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)(?:```|~~~).*?(?:```|~~~)").expect("fence regex"))
}

fn clean_mention(text: &str) -> Option<String> {
    let mut text = text.trim();
    if text.starts_with('@') || text.starts_with('-') {
        return None;
    }
    if text.contains('*') || text.contains('?') {
        return None;
    }
    text = text.trim_end_matches(|character: char| {
        matches!(
            character,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '。'
                | '、'
                | '，'
                | '．'
                | '；'
                | '：'
                | '！'
                | '？'
                | '…'
        )
    });
    if let Some(equals) = text.find('=') {
        let prefix = &text[..equals];
        if !prefix.is_empty()
            && prefix.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
            })
        {
            text = &text[equals + 1..];
        }
    }
    let text = text.trim_matches('*');
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn mentioned_assets(text: &str, directory: &Path) -> Vec<(String, String, String, Vec<PathBuf>)> {
    let stripped = fenced_code_regex().replace_all(text, "");
    let mut found: Vec<(String, String, String, Vec<PathBuf>)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut folder: Option<PathBuf> = None;
    for line in stripped.split('\n') {
        for captures in mention_regex().captures_iter(line) {
            let is_link = captures.get(4).is_some();
            let raw = captures
                .get(1)
                .or_else(|| captures.get(2))
                .or_else(|| captures.get(3))
                .or_else(|| captures.get(4))
                .or_else(|| captures.get(5))
                .map(|m| m.as_str())
                .unwrap_or("");
            let (candidates_text, link_target) = if is_link {
                (
                    vec![raw.trim().to_string()],
                    Some(clean_mention(raw).unwrap_or_else(|| raw.to_string())),
                )
            } else {
                let cleaned = clean_mention(raw);
                let parts: Vec<String> = if raw.contains(' ') {
                    raw.split_whitespace().filter_map(clean_mention).collect()
                } else {
                    cleaned.into_iter().collect()
                };
                (parts, None)
            };
            for mention in candidates_text {
                let target = if let Some(link) = &link_target {
                    url::form_urlencoded::parse(link.as_bytes())
                        .map(|(key, value)| {
                            if value.is_empty() {
                                key.into_owned()
                            } else {
                                format!("{key}={value}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("&")
                } else if mention.starts_with("file:") {
                    match decode_file_url(&mention) {
                        Some(path) => path,
                        None => continue,
                    }
                } else {
                    mention.clone()
                };
                if target.contains("://") && !target.starts_with("file:") {
                    continue;
                }
                if target.starts_with("//") || target.starts_with("\\\\") {
                    continue;
                }
                if target.ends_with('/') || target.ends_with('\\') {
                    if Path::new(&target).is_absolute() {
                        folder = Some(PathBuf::from(&target));
                    }
                    continue;
                }
                let resolved = resolve_path(directory, &target);
                let mime = asset_mime(&target).or_else(|| resolved.to_str().and_then(asset_mime));
                let Some(mime) = mime else {
                    continue;
                };
                let key = resolved.to_string_lossy().to_string();
                if !seen.insert(key) {
                    continue;
                }
                let mut candidates = Vec::new();
                if let Some(folder) = &folder
                    && !Path::new(&target).is_absolute()
                {
                    candidates.push(folder.join(&target));
                }
                candidates.push(resolved);
                found.push((mention, mime.to_string(), target, candidates));
            }
        }
    }
    found
}

#[allow(clippy::too_many_arguments)]
fn drafts_for_message(message: &Value, directory: &Path) -> Vec<Draft> {
    let mut drafts: Vec<Draft> = Vec::new();
    match message.get("type").and_then(Value::as_str).unwrap_or("") {
        "user" => {
            if let Some(files) = message.get("files").and_then(Value::as_array) {
                for (index, file) in files.iter().enumerate() {
                    let mime = file
                        .get("mime")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream")
                        .to_string();
                    let name = file.get("name").and_then(Value::as_str).map(str::to_string);
                    if asset_type(&mime, name.as_deref()).is_none() {
                        continue;
                    }
                    let mut hash = None;
                    let mut bytes = None;
                    let mut candidates = Vec::new();
                    let uri = file.get("uri").and_then(Value::as_str);
                    if let Some(data) = file.get("data").and_then(Value::as_str)
                        && let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(data)
                    {
                        bytes = Some(decoded.len() as i64);
                        hash = Some(sha256_hex(&decoded));
                    } else if let Some(uri) = uri {
                        if let Some(decoded) = decode_data_url(uri) {
                            bytes = Some(decoded.len() as i64);
                            hash = Some(sha256_hex(&decoded));
                        } else if let Some(rest) = uri.strip_prefix("media:") {
                            if rest.len() == 64 {
                                hash = Some(rest.to_string());
                            }
                        } else if uri.starts_with("file:") {
                            if let Some(path) = decode_file_url(uri) {
                                candidates.push(resolve_path(directory, &path));
                            }
                        } else if uri.starts_with('/') || uri.as_bytes().get(1) == Some(&b':') {
                            candidates.push(resolve_path(directory, uri));
                        }
                    }
                    if hash.is_none() && candidates.is_empty() {
                        continue;
                    }
                    drafts.push(Draft {
                        slot: format!("file:{index}"),
                        position: index as i64,
                        source: "user",
                        mime,
                        name,
                        call_id: None,
                        hash,
                        bytes,
                        candidates,
                        text: None,
                    });
                }
            }
            if let Some(attachments) = message
                .get("metadata")
                .and_then(|metadata| metadata.get("attachments"))
                .and_then(Value::as_array)
            {
                for (index, attachment) in attachments.iter().enumerate() {
                    let Some(path) = attachment.get("path").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(name) = attachment.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let declared = attachment
                        .get("mime")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    let mime = if declared == "text/plain" {
                        asset_mime(name).unwrap_or(declared).to_string()
                    } else {
                        declared.to_string()
                    };
                    if asset_type(&mime, Some(name)).is_none() {
                        continue;
                    }
                    drafts.push(Draft {
                        slot: format!("attachment:{index}"),
                        position: SLOTS + index as i64,
                        source: "user",
                        mime,
                        name: Some(name.to_string()),
                        call_id: None,
                        hash: None,
                        bytes: None,
                        candidates: vec![resolve_path(directory, path)],
                        text: None,
                    });
                }
            }
        }
        "synthetic" => {
            let source = message
                .get("metadata")
                .and_then(|metadata| metadata.get("source"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let state = message
                .get("metadata")
                .and_then(|metadata| metadata.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if GENERATORS.contains(&source) && state == "completed" {
                let text = message.get("text").and_then(Value::as_str).unwrap_or("");
                for (slot, path, mime, kind) in generated_drafts(text, directory) {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string());
                    drafts.push(Draft {
                        slot,
                        position: drafts.len() as i64,
                        source: "generated",
                        mime,
                        name,
                        call_id: None,
                        hash: None,
                        bytes: None,
                        candidates: vec![path],
                        text: None,
                    });
                    let _ = kind;
                }
            }
        }
        "assistant" => {
            let parts = message
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut texts: Vec<(usize, String)> = Vec::new();
            for (part_index, part) in parts.iter().enumerate() {
                match part.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            texts.push((part_index, text.to_string()));
                        }
                    }
                    "tool" => {
                        let state = part.get("state");
                        if state.and_then(|s| s.get("status")).and_then(Value::as_str)
                            != Some("completed")
                        {
                            continue;
                        }
                        let name = part.get("name").and_then(Value::as_str).unwrap_or("");
                        let call_id = part.get("id").and_then(Value::as_str).map(str::to_string);
                        let input = state
                            .and_then(|s| s.get("input"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let output = state
                            .and_then(|s| s.get("output"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let base = part_index as i64 * SLOTS;
                        if name == "write"
                            && let Some(path) = parse_named_path(&input)
                            && let Some(mime) = asset_mime(&path)
                            && asset_type(mime, Some(&path)) == Some("document")
                        {
                            drafts.push(Draft {
                                slot: format!("written:{}", call_id.as_deref().unwrap_or("")),
                                position: base + 1,
                                source: "written",
                                mime: mime.to_string(),
                                name: None,
                                call_id: call_id.clone(),
                                hash: None,
                                bytes: None,
                                candidates: vec![resolve_path(directory, &path)],
                                text: None,
                            });
                        }
                        if name == "read"
                            && let Some(path) = parse_named_path(&input)
                            && let Some(mime) = asset_mime(&path)
                            && asset_type(mime, Some(&path)) == Some("document")
                        {
                            drafts.push(Draft {
                                slot: format!("read:{}", call_id.as_deref().unwrap_or("")),
                                position: base + 2,
                                source: "tool",
                                mime: mime.to_string(),
                                name: None,
                                call_id: call_id.clone(),
                                hash: None,
                                bytes: None,
                                candidates: vec![resolve_path(directory, &path)],
                                text: None,
                            });
                        }
                        if GENERATORS.contains(&name)
                            || output.contains("Saved image")
                            || output.contains("Saved video")
                        {
                            for (offset, (slot, path, mime, _)) in
                                generated_drafts(output, directory).into_iter().enumerate()
                            {
                                let name = path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().to_string());
                                drafts.push(Draft {
                                    slot,
                                    position: base + 3 + offset as i64,
                                    source: "generated",
                                    mime,
                                    name,
                                    call_id: call_id.clone(),
                                    hash: None,
                                    bytes: None,
                                    candidates: vec![path],
                                    text: None,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            for (part_index, text) in texts {
                let mentions = mentioned_assets(&text, directory);
                let _ = part_index;
                for (mention_index, (mention, mime, _target, candidates)) in
                    mentions.into_iter().enumerate()
                {
                    if asset_type(&mime, None).is_none() {
                        continue;
                    }
                    drafts.push(Draft {
                        slot: format!("text:{part_index}:{mention_index}"),
                        position: part_index as i64 * SLOTS + SLOTS / 2 + mention_index as i64,
                        source: "reply",
                        mime,
                        name: None,
                        call_id: None,
                        hash: None,
                        bytes: None,
                        candidates,
                        text: Some(mention),
                    });
                }
            }
        }
        _ => {}
    }
    drafts
}

fn ordinal_slot(slot: &str) -> i64 {
    // Keep drafts in their declaration order within a message; the slot's
    // final index component is consulted only when positions tie.
    slot.rsplit(':')
        .next()
        .and_then(|part| part.parse::<i64>().ok())
        .unwrap_or(0)
}

pub(crate) async fn list_assets(
    state: &ServerState,
    session_id: &str,
    directory: &Path,
    messages: &[Value],
    query: &AssetQuery,
) -> Value {
    let mut rows: Vec<Row> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if message_id.is_empty() {
            continue;
        }
        let seq = message_id
            .strip_prefix('m')
            .and_then(|rest| rest.parse::<i64>().ok())
            .unwrap_or(index as i64 + 1);
        let created = message
            .get("time")
            .and_then(|time| time.get("created"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut drafts = drafts_for_message(message, directory);
        drafts.sort_by_key(|draft| (draft.position, ordinal_slot(&draft.slot)));
        let mut keys: HashSet<String> = HashSet::new();
        for draft in drafts {
            let mut found: Option<(PathBuf, i64)> = None;
            for candidate in &draft.candidates {
                if let Ok(metadata) = tokio::fs::metadata(candidate).await
                    && metadata.is_file()
                {
                    found = Some((candidate.clone(), metadata.len() as i64));
                    break;
                }
            }
            let blob = match &draft.hash {
                Some(hash) => state.store.blob_info(hash).await.ok().flatten(),
                None => None,
            };
            let blob = blob.filter(|_| draft.hash.as_deref().is_some_and(|hash| hash.len() == 64));
            let (key, path, environment_id, bytes) = match (&found, &draft.hash) {
                (Some((path, size)), _) => {
                    let display = path.to_string_lossy().replace('\\', "/");
                    (
                        format!("file:local:{display}"),
                        Some(path.to_string_lossy().to_string()),
                        Some("local".to_string()),
                        Some(blob.as_ref().map(|b| b.size).unwrap_or(*size)),
                    )
                }
                (None, Some(hash)) if blob.is_some() || draft.candidates.is_empty() => {
                    (format!("sha256:{hash}"), None, None, draft.bytes)
                }
                _ => continue,
            };
            if !keys.insert(key.clone()) {
                continue;
            }
            let mut asset = serde_json::Map::new();
            asset.insert(
                "id".to_string(),
                json!(format!("{message_id}:{}", draft.slot)),
            );
            asset.insert("sessionID".to_string(), json!(session_id));
            asset.insert("messageID".to_string(), json!(message_id));
            if let Some(call_id) = &draft.call_id {
                asset.insert("callID".to_string(), json!(call_id));
            }
            asset.insert("source".to_string(), json!(draft.source));
            let kind = asset_type(&draft.mime, draft.name.as_deref()).unwrap_or("document");
            asset.insert("type".to_string(), json!(kind));
            asset.insert("mime".to_string(), json!(draft.mime));
            if let Some(name) = &draft.name {
                asset.insert("name".to_string(), json!(name));
            }
            asset.insert("key".to_string(), json!(key));
            if let Some(blob) = &blob {
                asset.insert("blobID".to_string(), json!(blob.hash));
            }
            if let Some(path) = &path {
                asset.insert("path".to_string(), json!(path));
            }
            if let Some(environment) = &environment_id {
                asset.insert("environmentID".to_string(), json!(environment));
            }
            if let Some(bytes) = bytes {
                asset.insert("bytes".to_string(), json!(bytes));
            }
            if let Some(text) = &draft.text {
                asset.insert("text".to_string(), json!(text));
            }
            asset.insert(
                "time".to_string(),
                json!({"created": created, "updated": created}),
            );
            rows.push(Row {
                seq,
                position: draft.position,
                key,
                asset_type: kind.to_string(),
                value: Value::Object(asset),
            });
        }
    }
    rows.sort_by_key(|row| (row.seq, row.position));

    // Staged revert hides the boundary message and everything after it.
    if let Ok(Some(chat)) = state.store.get_chat(session_id).await
        && let Some(revert_message) = chat
            .get("revert")
            .and_then(|revert| revert.get("messageID"))
            .and_then(Value::as_str)
        && let Some(boundary) = messages
            .iter()
            .position(|message| message.get("id").and_then(Value::as_str) == Some(revert_message))
    {
        let boundary_seq = messages[boundary]
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.strip_prefix('m'))
            .and_then(|rest| rest.parse::<i64>().ok())
            .unwrap_or(boundary as i64 + 1);
        rows.retain(|row| row.seq < boundary_seq);
    }

    if let Some(source) = &query.source {
        rows.retain(|row| row.value.get("source").and_then(Value::as_str) == Some(source.as_str()));
    }
    if let Some(message_id) = &query.message_id {
        rows.retain(|row| {
            row.value.get("messageID").and_then(Value::as_str) == Some(message_id.as_str())
        });
    }
    if query.distinct {
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.key.clone()));
    }
    let counts = query.counts.then(|| {
        let mut counts = serde_json::Map::new();
        for kind in ["image", "video", "audio", "document"] {
            counts.insert(
                kind.to_string(),
                json!(rows.iter().filter(|row| row.asset_type == kind).count()),
            );
        }
        Value::Object(counts)
    });
    if !query.types.is_empty() {
        rows.retain(|row| query.types.iter().any(|kind| kind == &row.asset_type));
    }
    if query.order == "desc" {
        rows.reverse();
    }
    let start = query.cursor.map_or(0, |(seq, position)| {
        rows.iter()
            .position(|row| {
                if query.order == "desc" {
                    row.seq < seq || (row.seq == seq && row.position < position)
                } else {
                    row.seq > seq || (row.seq == seq && row.position > position)
                }
            })
            .unwrap_or(rows.len())
    });
    let page: Vec<&Row> = rows.iter().skip(start).take(query.limit).collect();
    let more = start + page.len() < rows.len();
    let cursor = if more {
        page.last()
            .map(|row| json!({"next": format!("{}.{}", row.seq, row.position)}))
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    let mut response = serde_json::Map::new();
    response.insert(
        "data".to_string(),
        Value::Array(page.iter().map(|row| row.value.clone()).collect()),
    );
    response.insert("cursor".to_string(), cursor);
    if let Some(counts) = counts {
        response.insert("counts".to_string(), counts);
    }
    Value::Object(response)
}

pub(crate) async fn session_asset_handler(
    State(state): State<ServerState>,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    if !stark_config::flags::enabled("session_asset") {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "_tag": "ServiceUnavailableError",
                "message": "Session assets are off. Turn on the session_asset flag.",
                "service": "session_asset",
            })),
        )
            .into_response();
    }
    let row = match tagged_session_row(&state, &session_id).await {
        Ok(row) => row,
        Err(response) => return *response,
    };
    let query = match parse_query(raw.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let directory = row
        .get("workspacePath")
        .or_else(|| row.get("workspace_path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.harness_root.clone());
    let messages = map_rollout_messages(&state.harness_root, &session_id);
    Json(list_assets(&state, &session_id, &directory, &messages, &query).await).into_response()
}
