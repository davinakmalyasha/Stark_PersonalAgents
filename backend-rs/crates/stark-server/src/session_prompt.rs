//! Canonical session prompt admission — port of upstream
//! `session.prompt` (`packages/server/src/handlers/session.ts` +
//! `packages/core/src/session/prompt.ts` prepare/materialize).
//! (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/session/prompt.ts):
//! - Image attachments are not resized/normalized (bytes pass through;
//!   upstream falls back to passthrough only when its resizer is
//!   unavailable, Stark has no resizer wired here).
//! - Materialized files land in Stark uploads and reach the model via
//!   the existing attachment note + image-part path instead of inline
//!   file parts; prepared skill texts are appended to the prompt body
//!   instead of riding as skill parts. Agent attachments are stored
//!   on the payload without a delivery-time effect.

use super::*;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct MaterializedFile {
    data_b64: String,
    mime: String,
    source: Value,
    name: Option<String>,
    description: Option<Value>,
    mention: Option<Value>,
    bytes: Vec<u8>,
}

/// Upstream `to-llm-message.ts` `canInline`: only text, directories and
/// media (the four inline image types, PDF, audio, video) can ride a
/// one-shot transient generate request.
pub(crate) fn can_inline_mime(mime: &str) -> bool {
    matches!(
        mime,
        "text/plain"
            | "application/x-directory"
            | "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "application/pdf"
    ) || mime.starts_with("audio/")
        || mime.starts_with("video/")
}

impl MaterializedFile {
    pub(crate) fn data_b64(&self) -> &str {
        &self.data_b64
    }

    pub(crate) fn mime(&self) -> &str {
        &self.mime
    }

    pub(crate) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub(crate) fn description(&self) -> Option<&Value> {
        self.description.as_ref()
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn json(&self) -> Value {
        let mut out = json!({
            "data": self.data_b64,
            "mime": self.mime,
            "source": self.source,
        });
        if let Some(name) = &self.name {
            out["name"] = json!(name);
        }
        if let Some(description) = &self.description {
            out["description"] = description.clone();
        }
        if let Some(mention) = &self.mention {
            out["mention"] = mention.clone();
        }
        out
    }
}

fn field_error(message: String, field: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message, "field": field})),
    )
        .into_response()
}

fn sniff_mime(bytes: &[u8]) -> String {
    if let Some(mime) = stark_store::detect_media_type(bytes) {
        return mime.to_string();
    }
    if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
        return "text/plain".to_string();
    }
    "application/octet-stream".to_string()
}

fn is_textual(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
        )
}

fn fallback_mime(declared: Option<&str>, from_name: Option<&str>) -> String {
    for candidate in [declared, from_name] {
        if let Some(mime) = candidate
            && mime != "application/octet-stream"
            && !mime.starts_with("image/")
            && mime != "application/pdf"
            && !is_textual(mime)
        {
            return mime.to_string();
        }
    }
    "application/octet-stream".to_string()
}

fn extension_mime(name: &str) -> Option<&'static str> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "csv" => "text/csv",
        "md" => "text/markdown",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "bin" | "exe" | "dll" | "so" | "dylib" => "application/octet-stream",
        _ => return None,
    })
}

fn percent_decode(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn positive_int(raw: Option<&str>) -> Option<usize> {
    raw.and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
}

pub(crate) async fn materialize_file(
    state: &ServerState,
    input: &Value,
) -> Result<MaterializedFile, String> {
    let uri = input
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let input_name = input
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let label = input_name.clone().unwrap_or_else(|| {
        if uri.starts_with("data:") {
            "inline attachment".to_string()
        } else {
            uri.clone()
        }
    });
    let description = input.get("description").cloned();
    let mention = input.get("mention").cloned();
    let source_in = input.get("source").cloned();

    // media: ref (upstream SessionStored.Ref) re-admits stored bytes.
    if let Some(hash) = uri.strip_prefix("media:")
        && hash.len() == 64
        && hash
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        let blob = state
            .store
            .get_blob(hash)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("Attachment is no longer stored: {uri}"))?;
        return Ok(MaterializedFile {
            data_b64: BASE64.encode(&blob.data),
            mime: blob.mime,
            source: source_in.unwrap_or_else(|| json!({"type": "inline"})),
            name: input_name,
            description,
            mention,
            bytes: blob.data,
        });
    }

    let (mut bytes, declared, resolved_name, source, mut start, mut end) = if uri
        .starts_with("data:")
    {
        let comma = uri
            .find(',')
            .ok_or_else(|| format!("Invalid attachment data URL: {label}"))?;
        let metadata = &uri[5..comma];
        let payload = &uri[comma + 1..];
        let declared = metadata
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let decoded = if metadata
            .split(';')
            .any(|part| part.eq_ignore_ascii_case("base64"))
        {
            let bytes = BASE64
                .decode(payload)
                .map_err(|_| format!("Invalid attachment data URL: {label}"))?;
            if BASE64.encode(&bytes) != payload {
                return Err(format!("Invalid attachment data URL: {label}"));
            }
            bytes
        } else {
            percent_decode(payload)
        };
        (
            decoded,
            Some(declared),
            None,
            source_in
                .clone()
                .unwrap_or_else(|| json!({"type": "inline"})),
            None,
            None,
        )
    } else {
        // file: URL (upstream readFileAttachment).
        let url = url::Url::parse(&uri).map_err(|_| format!("Invalid attachment URI: {uri}"))?;
        if url.scheme() != "file" {
            return Err(format!("Unsupported attachment URI: {uri}"));
        }
        let start = positive_int(
            url.query_pairs()
                .find(|(k, _)| k == "start")
                .map(|(_, v)| v.into_owned())
                .as_deref(),
        );
        let end = positive_int(
            url.query_pairs()
                .find(|(k, _)| k == "end")
                .map(|(_, v)| v.into_owned())
                .as_deref(),
        );
        let target = url
            .to_file_path()
            .map_err(|_| format!("Invalid file URI: {uri}"))?;
        let metadata = tokio::fs::metadata(&target)
            .await
            .map_err(|_| format!("Unable to read attachment: {uri}"))?;
        if metadata.is_dir() {
            let mut entries: Vec<(bool, String)> = Vec::new();
            let mut dir = tokio::fs::read_dir(&target)
                .await
                .map_err(|_| format!("Unable to read attachment: {uri}"))?;
            while let Ok(Some(entry)) = dir.next_entry().await {
                let Ok(ft) = entry.file_type().await else {
                    continue;
                };
                if ft.is_file() || ft.is_dir() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    entries.push((
                        ft.is_dir(),
                        format!(
                            "{}{}",
                            name,
                            if ft.is_dir() {
                                if cfg!(windows) { "\\" } else { "/" }
                            } else {
                                ""
                            }
                        ),
                    ));
                }
            }
            entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let listing = entries
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
                .join("\n");
            let basename = target
                .file_name()
                .map(|name| name.to_string_lossy().to_string());
            (
                listing.into_bytes(),
                Some("application/x-directory".to_string()),
                basename,
                json!({"type": "uri", "uri": uri}),
                None,
                None,
            )
        } else {
            if !metadata.is_file() {
                return Err(format!("Attachment is not a file: {uri}"));
            }
            if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
                return Err(format!(
                    "Attachment exceeds the {MAX_ATTACHMENT_BYTES} byte limit: {uri}"
                ));
            }
            let bytes = tokio::fs::read(&target)
                .await
                .map_err(|_| format!("Unable to read attachment: {uri}"))?;
            let basename = target
                .file_name()
                .map(|name| name.to_string_lossy().to_string());
            (
                bytes,
                None,
                basename,
                json!({"type": "uri", "uri": uri}),
                start,
                end,
            )
        }
    };

    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "Attachment exceeds the {MAX_ATTACHMENT_BYTES} byte limit: {label}"
        ));
    }
    let detected = declared.clone().unwrap_or_else(|| sniff_mime(&bytes));
    let file_name = input_name.clone().or_else(|| resolved_name.clone());
    let mime = if detected == "application/octet-stream" {
        let from_name = file_name.as_deref().and_then(extension_mime);
        fallback_mime(declared.as_deref(), from_name)
    } else {
        detected
    };
    if mime == "text/plain"
        && start.is_some()
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        let sliced = text
            .split('\n')
            .skip(start.unwrap() - 1)
            .take(end.unwrap_or(usize::MAX).saturating_sub(start.unwrap() - 1))
            .collect::<Vec<_>>()
            .join("\n");
        bytes = sliced.into_bytes();
        let _ = (&mut start, &mut end);
    }
    Ok(MaterializedFile {
        data_b64: BASE64.encode(&bytes),
        mime,
        source,
        name: input_name.or(resolved_name),
        description,
        mention,
        bytes,
    })
}

async fn store_upload(
    state: &ServerState,
    session_id: &str,
    workspace_id: &str,
    file: &MaterializedFile,
) -> Value {
    let name = file
        .name
        .clone()
        .unwrap_or_else(|| "attachment".to_string());
    let safe = safe_filename(&name);
    let upload_dir = state
        .harness_root
        .join(".deep_agents")
        .join("uploads")
        .join(safe_component(workspace_id).unwrap_or("workspace"))
        .join(safe_component(session_id).unwrap_or("chat"));
    let stored_name = format!("{}-{}", &Uuid::new_v4().simple().to_string()[..8], safe);
    let target = upload_dir.join(&stored_name);
    if std::fs::create_dir_all(&upload_dir).is_ok() {
        let _ = std::fs::write(&target, &file.bytes);
    }
    json!({
        "id": stored_name,
        "name": name,
        "type": file.mime,
        "size": file.bytes.len(),
        "path": target,
        "isImage": file.mime.starts_with("image/"),
    })
}

fn user_inbox_json(record: &stark_store::InboxRecord) -> Value {
    let prompt = record
        .metadata
        .get("prompt")
        .cloned()
        .unwrap_or(Value::Null);
    let mut payload = json!({"text": prompt.get("text").cloned().unwrap_or_else(|| Value::String(record.body.clone()))});
    for key in ["files", "agents", "skills", "metadata"] {
        if let Some(value) = prompt.get(key)
            && !value.is_null()
        {
            payload[key] = value.clone();
        }
    }
    let created = parse_schedule_time(&record.created_at)
        .map(|time| time.timestamp_millis())
        .unwrap_or(0);
    json!({
        "id": record.id,
        "sessionID": record.chat_id,
        "time": {"created": created},
        "type": "user",
        "payload": payload,
        "delivery": record.delivery,
    })
}

pub(crate) async fn prepare_skills(
    state: &ServerState,
    workspace: &std::path::Path,
    session_id: &str,
    requested: &[Value],
) -> Result<Vec<Value>, String> {
    let ctx = stark_tools::ToolContext::new(
        workspace.to_path_buf(),
        session_id.to_string(),
        state.questions.clone(),
    )
    .with_harness_root(state.harness_root.clone());
    let mut selected = Vec::new();
    for attachment in requested {
        let id = attachment
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if id.is_empty() {
            return Err("skill attachment requires `id`".to_string());
        }
        let outcome = stark_tools::skill(&ctx, &json!({"name": id})).await;
        if outcome.is_error {
            let message = outcome.content.trim().trim_start_matches("Error: ").trim();
            if message.contains("not enabled") || message.contains("changed") {
                return Err(message.to_string());
            }
            return Err(format!("Skill not found: {id}"));
        }
        let mut entry = json!({"id": id, "name": id, "text": outcome.content});
        if let Some(mention) = attachment.get("mention") {
            entry["mention"] = mention.clone();
        }
        selected.push(entry);
    }
    Ok(selected)
}

pub(crate) async fn session_prompt_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    Json(request): Json<Value>,
) -> Response {
    let Some(chat) = state.store.get_chat(&session_id).await.ok().flatten() else {
        return not_found(format!("session not found: {session_id}")).into_response();
    };
    browser_runtime::revoke_inherited_grant_for_prompt(&state.store, &session_id).await;
    let Some(text) = request.get("text").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "error": "text is required", "field": "text"})),
        )
            .into_response();
    };
    let text = text.to_string();
    let delivery = match request.get("delivery").and_then(Value::as_str) {
        None | Some("steer") => Delivery::Steer,
        Some("queue") => Delivery::Queue,
        Some(other) => {
            return field_error(format!("invalid delivery: {other}"), "delivery");
        }
    };
    let resume = match request.get("resume") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return field_error("resume must be a boolean".to_string(), "resume"),
    };
    let metadata_in = match request.get("metadata") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => {
            return field_error("metadata must be an object".to_string(), "metadata");
        }
    };
    let requested_id = request
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if let Some(id) = &requested_id
        && let Ok(Some(existing)) = state.store.input_by_id(id).await
    {
        if existing.chat_id != session_id || existing.kind != "prompt" {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "_tag": "ConflictError",
                    "error": format!("Prompt message ID conflicts with an existing durable record: {id}"),
                })),
            )
                .into_response();
        }
        return Json(json!({"data": user_inbox_json(&existing)})).into_response();
    }

    let workspace = PathBuf::from(
        chat.get("workspacePath")
            .or_else(|| chat.get("workspace_path"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let workspace_id = chat
        .get("workspaceId")
        .or_else(|| chat.get("workspace_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut files_json: Vec<Value> = Vec::new();
    let mut attachments: Vec<Value> = Vec::new();
    if let Some(files) = request.get("files") {
        let Some(files) = files.as_array() else {
            return field_error("files must be an array".to_string(), "files");
        };
        for input in files {
            match materialize_file(&state, input).await {
                Ok(file) => {
                    attachments.push(store_upload(&state, &session_id, &workspace_id, &file).await);
                    files_json.push(file.json());
                }
                Err(message) => return field_error(message, "files"),
            }
        }
    }
    let agents = match request.get("agents") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Array(items)) => {
            for item in items {
                if item
                    .get("id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| id.trim().is_empty())
                {
                    return field_error("agent attachment requires `id`".to_string(), "agents");
                }
            }
            Some(value.clone())
        }
        Some(_) => return field_error("agents must be an array".to_string(), "agents"),
    };
    let skills = match request.get("skills") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            match prepare_skills(&state, &workspace, &session_id, items).await {
                Ok(selected) if !selected.is_empty() => Some(selected),
                Ok(_) => None,
                Err(message) => return field_error(message, "skills"),
            }
        }
        Some(_) => return field_error("skills must be an array".to_string(), "skills"),
    };

    // Prepared skill texts ride the prompt body (documented divergence).
    let mut body = text.clone();
    if let Some(skills) = &skills {
        for skill in skills {
            if let Some(prepared) = skill.get("text").and_then(Value::as_str)
                && !prepared.is_empty()
            {
                body.push_str("\n\n");
                body.push_str(prepared);
            }
        }
    }

    // Staged-revert auto-commit before admission (upstream preparation).
    let staged = !session_busy(&state, &session_id)
        && state
            .store
            .get_revert(&session_id)
            .await
            .ok()
            .flatten()
            .is_some();
    if staged && let Err(error) = revert::commit_revert(&state, &session_id).await {
        tracing::warn!("staged revert auto-commit failed for {session_id}: {error}");
    }

    let id = requested_id.unwrap_or_else(next_input_id);
    let mut prompt_payload = json!({"text": text});
    if !files_json.is_empty() {
        prompt_payload["files"] = json!(files_json.clone());
    }
    if let Some(agents) = &agents {
        prompt_payload["agents"] = agents.clone();
    }
    if let Some(skills) = &skills {
        prompt_payload["skills"] = json!(skills);
    }
    if let Some(metadata) = &metadata_in {
        prompt_payload["metadata"] = metadata.clone();
    }
    let envelope = json!({
        "attachments": attachments,
        "prompt": prompt_payload,
    });
    let inserted = state
        .store
        .admit_input_with_status(
            &session_id,
            &id,
            "prompt",
            delivery.as_str(),
            &body,
            &envelope,
            None,
            if resume { "queued" } else { "parked" },
        )
        .await;
    let inserted = match inserted {
        Ok(inserted) => inserted,
        Err(error) => return bad_request(error.to_string()).into_response(),
    };
    if !inserted {
        // Lost an id race: return the original or conflict.
        match state.store.input_by_id(&id).await {
            Ok(Some(existing)) if existing.chat_id == session_id && existing.kind == "prompt" => {
                return Json(json!({"data": user_inbox_json(&existing)})).into_response();
            }
            _ => {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "_tag": "ConflictError",
                        "error": format!("Prompt message ID conflicts with an existing durable record: {id}"),
                    })),
                )
                    .into_response();
            }
        }
    }
    watches::note_user_prompt(&state, &session_id).await;
    if resume {
        let input = RunInput {
            id: id.clone(),
            text: body.clone(),
            images: files_json
                .iter()
                .filter_map(|file| {
                    let data = file.get("data").and_then(Value::as_str)?;
                    let mime = file
                        .get("mime")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    Some(stark_contract::RunImage {
                        url: format!("data:{mime};base64,{data}"),
                        note: file
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        mime_type: Some(mime.to_string()),
                    })
                })
                .collect(),
        };
        let live = match delivery {
            Delivery::Steer => state.runs.steer(&session_id, input),
            Delivery::Queue => state.runs.follow_up(&session_id, input),
        };
        if live {
            state.runs.emit(
                &session_id,
                ServerEvent::new(
                    "session.inbox.enqueued",
                    json!({
                        "sessionID": session_id,
                        "inboxID": id,
                        "item": {
                            "type": "user",
                            "payload": {"text": text},
                            "delivery": delivery.as_str(),
                        },
                    }),
                ),
            );
        }
    }
    match state.store.input_by_id(&id).await {
        Ok(Some(record)) => Json(json!({"data": user_inbox_json(&record)})).into_response(),
        _ => bad_request("prompt admission failed".to_string()).into_response(),
    }
}

fn inbox_info_json(record: &stark_store::InboxRecord) -> Value {
    if record.kind == "prompt" {
        return user_inbox_json(record);
    }
    let created = stark_store::parse_schedule_time(&record.created_at)
        .map(|time| time.timestamp_millis())
        .unwrap_or(0);
    let (kind, payload) = match record.kind.as_str() {
        "synthetic" => (
            "synthetic",
            json!({
                "text": record.body,
                "description": record.metadata.get("description").cloned().unwrap_or(Value::Null),
                "metadata": record.metadata.get("metadata").cloned().unwrap_or(Value::Null),
            }),
        ),
        "compaction" => ("compaction", json!({})),
        _ => ("user", json!({"text": record.body})),
    };
    let mut payload = payload;
    if let Some(object) = payload.as_object_mut() {
        object.retain(|_, value| !value.is_null());
    }
    json!({
        "id": record.id,
        "sessionID": record.chat_id,
        "time": {"created": created},
        "type": kind,
        "payload": payload,
        "delivery": record.delivery,
    })
}

/// `GET /api/session/:id/inbox` (upstream `session.inbox.list`):
/// undelivered items, oldest first.
pub(crate) async fn session_inbox_list_handler(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
) -> Response {
    if !session_exists(&state, &session_id).await {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    match state.store.list_inputs(&session_id).await {
        Ok(records) => Json(json!({
            "data": records.iter().map(inbox_info_json).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}

/// `DELETE /api/session/:id/inbox/:inboxID` — unavailable items are
/// a no-op (upstream swallows the conflict).
pub(crate) async fn session_inbox_cancel_handler(
    State(state): State<ServerState>,
    Path((session_id, inbox_id)): Path<(String, String)>,
) -> Response {
    if !session_exists(&state, &session_id).await {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    if state.store.cancel_input(&inbox_id).await.unwrap_or(false) {
        state.runs.emit(
            &session_id,
            ServerEvent::new(
                "session.inbox.cancelled",
                json!({"sessionID": session_id, "inboxID": inbox_id}),
            ),
        );
        stark_core::plugins::goal_reconcile(&state.store, &session_id).await;
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `PATCH /api/session/:id/inbox/:inboxID` — change delivery mode of
/// a pending item; non-pending items conflict (upstream text).
pub(crate) async fn session_inbox_update_handler(
    State(state): State<ServerState>,
    Path((session_id, inbox_id)): Path<(String, String)>,
    Json(request): Json<Value>,
) -> Response {
    if !session_exists(&state, &session_id).await {
        return not_found(format!("session not found: {session_id}")).into_response();
    }
    let delivery = match request.get("delivery").and_then(Value::as_str) {
        Some("steer") => "steer",
        Some("queue") => "queue",
        Some(other) => {
            return field_error(format!("invalid delivery: {other}"), "delivery");
        }
        None => return field_error("delivery is required".to_string(), "delivery"),
    };
    match state
        .store
        .update_input_delivery(&session_id, &inbox_id, delivery)
        .await
    {
        Ok(true) => {
            state.runs.emit(
                &session_id,
                ServerEvent::new(
                    "session.inbox.delivery.changed",
                    json!({"sessionID": session_id, "inboxID": inbox_id, "delivery": delivery}),
                ),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (
            StatusCode::CONFLICT,
            Json(json!({
                "_tag": "ConflictError",
                "error": format!("Pending input cannot change to {delivery}: {inbox_id}"),
            })),
        )
            .into_response(),
        Err(error) => bad_request(error.to_string()).into_response(),
    }
}
