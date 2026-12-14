//! OpenCode-native Code Mode tools (`tools.opencode.*`) — ports of
//! upstream `tool/plugin/opencode.ts` (models, session rename/move) and
//! `tool/plugin/session-search.ts` (session search/read), MIT OpenCode
//! authors. Worktree tools and cross-session create/prompt from the
//! same upstream files are not ported yet (they need the worktree
//! service and server-side prompt delivery from the tool layer).
//!
//! Divergences from upstream:
//! - `opencode.models` reads Stark's providers.json catalog: no
//!   release dates, variants, families, or pricing (all zeroed).
//!   Model `type` is honored from the catalog's per-model `type`
//!   field (default `chat`). Results are returned as a JSON string
//!   (every Stark tool's program value is its text content;
//!   metadata carries the same object structured).
//! - `opencode.session.move` does not refuse workspace-confined
//!   sessions (every Stark chat carries a workspace_id; refusing would
//!   make the tool unusable) — the directory/workspace update applies
//!   from the next run, matching upstream's steer delivery boundary.
//! - Session search matches carry no per-message IDs (Stark's FTS
//!   index is one row per session, not per message source) and body
//!   match types are approximated as `assistant`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::{Value, json};
use stark_store::rollout::{ResponseItemPayload, RolloutItem};

use crate::{ToolContext, ToolOutcome};

async fn store(ctx: &ToolContext) -> Result<stark_store::ChatStore, String> {
    stark_store::ChatStore::open(&ctx.harness_root)
        .await
        .map_err(|error| error.to_string())
}

fn format_time_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn parse_ms(value: &Value) -> i64 {
    value
        .as_str()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|parsed| parsed.timestamp_millis())
        .unwrap_or(0)
}

fn session_summary(row: &Value) -> Value {
    let field = |camel: &str, snake: &str| row.get(camel).or_else(|| row.get(snake));
    let mut summary = json!({
        "sessionID": row.get("id").cloned().unwrap_or(Value::Null),
        "title": row
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "(untitled)".to_string()),
        "directory": field("workspacePath", "workspace_path")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "created": format_time_ms(parse_ms(field("createdAt", "created_at").unwrap_or(&Value::Null))),
        "updated": format_time_ms(parse_ms(field("updatedAt", "updated_at").unwrap_or(&Value::Null))),
    });
    if let Some(parent) = field("parentChatId", "parent_chat_id")
        .and_then(Value::as_str)
        .filter(|parent| !parent.is_empty())
    {
        summary["parentID"] = json!(parent);
    }
    summary
}

// ---------------------------------------------------------------------------
// opencode.models

pub async fn models(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let query = args.get("query").and_then(Value::as_str).unwrap_or("");
    let provider_filter = args
        .get("provider")
        .and_then(Value::as_str)
        .map(|value| value.to_ascii_lowercase());
    let model_type = args.get("type").and_then(Value::as_str).unwrap_or("chat");
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;

    if !matches!(
        model_type,
        "chat" | "image" | "video" | "decision" | "transcription"
    ) {
        let output = json!({"total": 0, "next": Value::Null, "providers": []});
        return ToolOutcome::ok(output.to_string()).with_metadata(output);
    }

    let config = stark_config::ConfigStore::open(&ctx.harness_root);
    let providers_file = config.providers();
    // Own provider = the provider of this session's configured model.
    let own = {
        let store = store(ctx).await;
        let model = match store {
            Ok(store) => store
                .get_chat(&ctx.chat_id)
                .await
                .ok()
                .flatten()
                .and_then(|row| row.get("model").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
        match model.split_once('/') {
            Some((provider, _)) => provider.to_string(),
            None => providers_file.active_id(),
        }
    };

    let terms: Vec<String> = query
        .to_ascii_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let mut matching: Vec<(String, String, Value)> = Vec::new();
    for (provider_id, spec) in &providers_file.providers {
        let provider_name = spec.label().to_string();
        if let Some(filter) = &provider_filter
            && provider_id.to_ascii_lowercase() != *filter
            && provider_name.to_ascii_lowercase() != *filter
        {
            continue;
        }
        for model in spec.models.values() {
            if model.model_kind() != model_type {
                continue;
            }
            let text = format!("{provider_id}/{} {}", model.id, model.label).to_ascii_lowercase();
            if !terms.iter().all(|term| text.contains(term.as_str())) {
                continue;
            }
            matching.push((
                provider_id.clone(),
                model.id.clone(),
                json!({
                    "id": format!("{provider_id}/{}", model.id),
                    "name": if model.label.is_empty() { model.id.clone() } else { model.label.clone() },
                    "released": 0,
                    "type": model.model_kind(),
                    "variants": [],
                    "cost": {"input": 0, "output": 0, "cache": {"read": 0, "write": 0}},
                    "status": "active",
                }),
            ));
        }
    }
    matching.sort_by(|a, b| {
        let own_rank = |provider: &str| if provider == own { 0 } else { 1 };
        own_rank(&a.0)
            .cmp(&own_rank(&b.0))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    let total = matching.len();
    let page: Vec<(String, String, Value)> =
        matching.into_iter().skip(offset).take(limit).collect();
    let mut grouped: Vec<Value> = Vec::new();
    let mut order: Vec<String> = Vec::new();
    let mut by_provider: HashMap<String, Vec<Value>> = HashMap::new();
    for (provider_id, _model_id, entry) in &page {
        if !by_provider.contains_key(provider_id) {
            order.push(provider_id.clone());
        }
        by_provider
            .entry(provider_id.clone())
            .or_default()
            .push(entry.clone());
    }
    for provider_id in order {
        let name = providers_file
            .providers
            .get(&provider_id)
            .map(|spec| spec.label().to_string())
            .unwrap_or_else(|| provider_id.clone());
        grouped.push(json!({
            "id": provider_id,
            "name": name,
            "models": by_provider.remove(&provider_id).unwrap_or_default(),
        }));
    }
    let next = if offset + limit < total {
        json!(offset + limit)
    } else {
        Value::Null
    };
    let output = json!({"total": total, "next": next, "providers": grouped});
    ToolOutcome::ok(output.to_string()).with_metadata(output)
}

// ---------------------------------------------------------------------------
// opencode.session.rename / .move

pub async fn session_rename(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let session_id = args
        .get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or(&ctx.chat_id)
        .to_string();
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return ToolOutcome::err("Session title must not be empty");
    }
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(error) => {
            return ToolOutcome::err(format!("Unable to rename session {session_id}: {error}"));
        }
    };
    match store.update_chat_title(&session_id, &title).await {
        Ok(true) => {
            let _ = store.rename_session_search(&session_id, &title).await;
            ToolOutcome::ok(format!("Renamed session {session_id} to {title}."))
                .with_metadata(json!({"sessionID": session_id, "title": title}))
        }
        Ok(false) => ToolOutcome::err(format!("Unable to rename session {session_id}")),
        Err(error) => ToolOutcome::err(format!("Unable to rename session {session_id}: {error}")),
    }
}

pub async fn session_move(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let session_id = args
        .get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or(&ctx.chat_id)
        .to_string();
    let input_directory = args
        .get("directory")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if input_directory.is_empty() {
        return ToolOutcome::err("Unable to move session: directory must not be empty");
    }
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(error) => {
            return ToolOutcome::err(format!(
                "Unable to move session to {input_directory}: {error}"
            ));
        }
    };
    let row = match store.get_chat(&session_id).await {
        Ok(Some(row)) => row,
        _ => {
            return ToolOutcome::err(format!(
                "Unable to move session to {input_directory}: session not found: {session_id}"
            ));
        }
    };
    let current_dir = row
        .get("workspacePath")
        .or_else(|| row.get("workspace_path"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // Upstream FileAccess.resolvePath expands `~`, `~/` and (on
    // Windows) `~\` against the home directory.
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let expanded = if input_directory == "~" {
        home.as_ref()
            .map(|home| PathBuf::from(home).to_string_lossy().into_owned())
            .unwrap_or_else(|| input_directory.clone())
    } else if let Some(rest) = input_directory.strip_prefix("~/").or_else(|| {
        cfg!(windows)
            .then(|| input_directory.strip_prefix("~\\"))
            .flatten()
    }) {
        home.as_ref()
            .map(|home| {
                PathBuf::from(home)
                    .join(rest)
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|| input_directory.clone())
    } else {
        input_directory.clone()
    };
    let base_dir = if current_dir.is_empty() {
        ctx.workspace.to_string_lossy().into_owned()
    } else {
        current_dir.clone()
    };
    let directory = crate::paths::resolve_lexical(std::path::Path::new(&base_dir), &expanded);
    // Upstream DestinationNotFound/NotDirectory errors, verbatim.
    let directory_display = directory.to_string_lossy().replace('\\', "/");
    if !directory.exists() {
        return ToolOutcome::err(format!("Directory does not exist: {directory_display}"));
    }
    if !directory.is_dir() {
        return ToolOutcome::err(format!("Not a directory: {directory_display}"));
    }
    let inside = directory.starts_with(&ctx.workspace)
        || (!current_dir.is_empty() && directory.starts_with(&current_dir));
    if !inside
        && let Some(blocked) = crate::permissions::gate(
            ctx,
            "external_directory",
            &[directory.to_string_lossy().to_string()],
            &directory.to_string_lossy(),
        )
        .await
    {
        let _ = blocked;
        return ToolOutcome::err(format!("Unable to move session to {input_directory}"));
    }
    let registry = stark_store::WorkspaceRegistry::new(&ctx.harness_root);
    let (workspace_id, workspace_path) = match registry.find_by_path(&directory.to_string_lossy()) {
        Some(record) => (record.id, PathBuf::from(record.path)),
        None => match registry.add(&directory.to_string_lossy(), "") {
            Ok(record) => (record.id, PathBuf::from(record.path)),
            Err(error) => {
                return ToolOutcome::err(format!(
                    "Unable to move session to {input_directory}: {error}"
                ));
            }
        },
    };
    match store
        .set_chat_workspace(
            &session_id,
            &workspace_id,
            &workspace_path.to_string_lossy(),
        )
        .await
    {
        Ok(true) => ToolOutcome::ok(format!(
            "Moved session {session_id} to {}.",
            workspace_path.display()
        ))
        .with_metadata(json!({
            "sessionID": session_id,
            "directory": workspace_path.to_string_lossy(),
            "workspaceID": workspace_id,
        })),
        _ => ToolOutcome::err(format!("Unable to move session to {input_directory}")),
    }
}

// ---------------------------------------------------------------------------
// opencode.session.search / .read (sqlite_fts flag gates registration)

fn snippet_around(text: &str, terms: &[String]) -> String {
    // Port of upstream makeSnippet (context window 120, whitespace
    // collapsed, ellipses) with a lowercase-only fold (no diacritic
    // folding; documented approximation).
    const CONTEXT: usize = 120;
    let lowered = text.to_ascii_lowercase();
    let mut origin: Option<usize> = None;
    for term in terms {
        if let Some(at) = lowered.find(term.as_str()) {
            origin = Some(at);
            break;
        }
    }
    if origin.is_none() {
        for term in terms {
            let stem = stem_prefix(term);
            if let Some(at) = lowered.find(&stem) {
                origin = Some(at);
                break;
            }
        }
    }
    let origin = origin.unwrap_or(0);
    let start = origin.saturating_sub(CONTEXT);
    let end = (origin + CONTEXT).min(text.len());
    let slice = &text[start..end];
    let collapsed: Vec<&str> = slice.split_whitespace().collect();
    let body = collapsed.join(" ");
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&body);
    if end < text.len() {
        out.push('…');
    }
    out
}

fn stem_prefix(term: &str) -> String {
    let mut base = term;
    for suffix in [
        "ies", "ing", "ed", "es", "s", "ly", "er", "est", "tion", "ment", "ness",
    ] {
        if let Some(stripped) = base.strip_suffix(suffix)
            && base.len() - suffix.len() >= 3
        {
            base = stripped;
            break;
        }
    }
    let chars: Vec<char> = base.chars().collect();
    let trimmed = if chars.len() >= 4
        && chars[chars.len() - 1] == chars[chars.len() - 2]
        && !"aeiou".contains(chars[chars.len() - 1])
    {
        &base[..base.len() - 1]
    } else {
        base
    };
    trimmed
        .chars()
        .take(trimmed.len().max(3).min(trimmed.len()))
        .collect()
}

fn dir_matches(directory: &str, filter: &str) -> bool {
    let normalize = |value: &str| {
        value
            .trim()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string()
    };
    let directory = normalize(directory);
    let filter = normalize(filter);
    directory == filter || directory.starts_with(&format!("{filter}/"))
}

pub async fn session_search(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    if !stark_config::flags::enabled("sqlite_fts") {
        return ToolOutcome::err("Unable to search sessions: index unavailable");
    }
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(error) => return ToolOutcome::err(error),
    };
    let query_text = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let only_session = args.get("sessionID").and_then(Value::as_str);
    let directory_filter = args.get("directory").and_then(Value::as_str);
    let project_scope =
        args.get("scope").and_then(Value::as_str) != Some("all") && only_session.is_none();
    let chats = store.all_chats().await;
    let by_id: HashMap<String, Value> = chats
        .iter()
        .filter_map(|row| {
            row.get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), row.clone()))
        })
        .collect();
    let keep = |row: &Value, subagents: bool| -> bool {
        if let Some(only) = only_session {
            return row.get("id").and_then(Value::as_str) == Some(only);
        }
        if project_scope
            && row
                .get("workspaceId")
                .or_else(|| row.get("workspace_id"))
                .and_then(Value::as_str)
                != Some(ctx.workspace_id.as_str())
        {
            return false;
        }
        if let Some(directory) = directory_filter {
            let path = row
                .get("workspacePath")
                .or_else(|| row.get("workspace_path"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !dir_matches(path, directory) {
                return false;
            }
        }
        if !subagents {
            let parent = row
                .get("parentChatId")
                .or_else(|| row.get("parent_chat_id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !parent.is_empty() {
                return false;
            }
        }
        true
    };

    if query_text.is_empty() {
        let subagents = only_session.is_some()
            || args
                .get("subagents")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let mut rows: Vec<&Value> = chats.iter().filter(|row| keep(row, subagents)).collect();
        rows.sort_by(|a, b| {
            let updated = |row: &&Value| {
                row.get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            updated(b).cmp(&updated(a)).then_with(|| {
                b.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .cmp(a.get("id").and_then(Value::as_str).unwrap_or_default())
            })
        });
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, 100) as usize;
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let page: Vec<Value> = rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|row| session_summary(row))
            .collect();
        let next = if offset + limit < rows.len() {
            json!(offset + limit)
        } else {
            Value::Null
        };
        let output = json!({"sessions": page, "next": next});
        return ToolOutcome::ok(output.to_string()).with_metadata(output);
    }

    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 20) as usize;
    let terms: Vec<String> = query_text
        .to_ascii_lowercase()
        .split_whitespace()
        .filter(|term| !term.is_empty())
        .map(str::to_string)
        .collect();
    let hit_limit = (limit * 20).clamp(100, 400);
    let hits = match store.search_sessions(query_text, hit_limit).await {
        Ok(hits) => hits,
        Err(error) => return ToolOutcome::err(format!("Unable to search sessions: {error}")),
    };
    let subagents_default = only_session.is_some()
        || args
            .get("subagents")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    let mut results: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for hit in &hits {
        if results.len() >= limit {
            break;
        }
        if !seen.insert(hit.session_id.clone()) {
            continue;
        }
        let Some(row) = by_id.get(&hit.session_id) else {
            continue;
        };
        if !keep(row, subagents_default) {
            continue;
        }
        let mut summary = session_summary(row);
        let mut matches: Vec<Value> = Vec::new();
        let title = row.get("title").and_then(Value::as_str).unwrap_or_default();
        if !title.is_empty()
            && terms
                .iter()
                .any(|term| title.to_ascii_lowercase().contains(term.as_str()))
        {
            if let Some(obj) = summary.as_object_mut() {
                obj.insert("matches".to_string(), json!([]));
            }
            matches.push(json!({
                "type": "title",
                "time": format_time_ms(parse_ms(row.get("created_at").unwrap_or(&Value::Null))),
                "snippet": snippet_around(title, &terms),
            }));
        }
        if !hit.snippet.is_empty() {
            matches.push(json!({
                "type": "assistant",
                "time": format_time_ms(parse_ms(row.get("updated_at").unwrap_or(&Value::Null))),
                "snippet": hit.snippet.clone(),
            }));
        }
        if matches.is_empty() {
            continue;
        }
        summary["matches"] = json!(matches);
        results.push(summary);
    }
    let output = json!({"results": results});
    ToolOutcome::ok(output.to_string()).with_metadata(output)
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn cap_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}… [{} more chars]", text.chars().count() - max)
}

struct ReadMessageRow {
    id: String,
    message_type: String,
    time_ms: i64,
    text: Option<String>,
    calls: Vec<Value>,
}

fn read_messages_from_rollout(
    harness_root: &std::path::Path,
    chat_id: &str,
    full: bool,
) -> Vec<ReadMessageRow> {
    let Some(path) = stark_store::rollout::find_rollout(harness_root, chat_id) else {
        return Vec::new();
    };
    let lines = stark_store::rollout::read_rollout(&path);
    let mut outputs: HashMap<String, (bool, String)> = HashMap::new();
    for line in &lines {
        if let RolloutItem::ResponseItem {
            payload:
                ResponseItemPayload::FunctionCallOutput {
                    call_id,
                    output,
                    is_error,
                    ..
                },
            ..
        } = &line.item
        {
            outputs.insert(call_id.clone(), (*is_error, output.clone()));
        }
    }
    let mut rows: Vec<ReadMessageRow> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let created = chrono::DateTime::parse_from_rfc3339(&line.timestamp)
            .map(|parsed| parsed.timestamp_millis())
            .unwrap_or(0);
        let ordinal = line.ordinal.unwrap_or(index as u64 + 1);
        match &line.item {
            RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::Message {
                        id, role, content, ..
                    },
                ..
            } => {
                let text = content_text(content);
                let (message_type, visible) = match role.as_str() {
                    "user" => ("user", true),
                    "assistant" => ("assistant", true),
                    "system" => ("system", full),
                    _ => continue,
                };
                if !visible {
                    continue;
                }
                rows.push(ReadMessageRow {
                    id: id.clone().unwrap_or_else(|| format!("m{ordinal}")),
                    message_type: message_type.to_string(),
                    time_ms: created,
                    text: (!text.is_empty()).then_some(text),
                    calls: Vec::new(),
                });
            }
            RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Reasoning { summary, .. },
                ..
            } => {
                let text = summary
                    .iter()
                    .map(|part| part.text.as_str())
                    .collect::<Vec<_>>()
                    .join("");
                if let Some(last) = rows.last_mut()
                    && last.message_type == "assistant"
                {
                    let joined = match (&last.text, text.is_empty()) {
                        (Some(existing), false) => Some(format!("{existing}\n\n{text}")),
                        (None, false) => Some(text),
                        (existing, _) => existing.clone(),
                    };
                    last.text = joined;
                }
            }
            RolloutItem::ResponseItem {
                payload:
                    ResponseItemPayload::FunctionCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    },
                ..
            } => {
                let Some(last) = rows.last_mut() else {
                    continue;
                };
                if last.message_type != "assistant" {
                    continue;
                }
                let call = match outputs.get(call_id) {
                    Some((false, output)) if full => json!({
                        "name": name,
                        "status": "completed",
                        "input": arguments,
                        "output": output,
                    }),
                    Some((true, output)) if full => json!({
                        "name": name,
                        "status": "error",
                        "input": arguments,
                        "error": output,
                    }),
                    Some((_, _)) => {
                        let suffix = if outputs.get(call_id).is_some_and(|(is_error, _)| *is_error)
                        {
                            " → error"
                        } else {
                            ""
                        };
                        json!(format!("{}({}){suffix}", name, cap_text(arguments, 120)))
                    }
                    None if full => json!({
                        "name": name,
                        "status": "running",
                        "input": arguments,
                    }),
                    None => json!(format!("{}({})", name, cap_text(arguments, 120))),
                };
                last.calls.push(call);
            }
            RolloutItem::Compacted { payload } => {
                let text = match payload.status.as_str() {
                    "completed" => payload.summary.clone(),
                    "failed" => payload
                        .error
                        .as_ref()
                        .map(|error| error.message.clone())
                        .unwrap_or_default(),
                    _ => "(compaction running)".to_string(),
                };
                rows.push(ReadMessageRow {
                    id: format!("m{ordinal}"),
                    message_type: "compaction".to_string(),
                    time_ms: created,
                    text: (!text.is_empty()).then_some(text),
                    calls: Vec::new(),
                });
            }
            RolloutItem::EventMsg {
                payload: stark_store::rollout::EventMsgPayload::Error { message, .. },
            } if full => {
                rows.push(ReadMessageRow {
                    id: format!("m{ordinal}"),
                    message_type: "system".to_string(),
                    time_ms: created,
                    text: Some(message.clone()),
                    calls: Vec::new(),
                });
            }
            _ => {}
        }
    }
    rows
}

pub async fn session_read(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(error) => return ToolOutcome::err(error),
    };
    let Some(session_id) = args.get("sessionID").and_then(Value::as_str) else {
        return ToolOutcome::err("opencode.session.read requires sessionID");
    };
    let row = match store.get_chat(session_id).await {
        Ok(Some(row)) => row,
        _ => {
            return ToolOutcome::err(format!(
                "Unable to read session {session_id}: session not found: {session_id}"
            ));
        }
    };
    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(7)
        .clamp(1, 50) as usize;
    let direction = args
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("around");
    let rows = read_messages_from_rollout(&ctx.harness_root, session_id, full);
    let anchor_id = args.get("messageID").and_then(Value::as_str);
    let anchor_index = match anchor_id {
        Some(id) => match rows.iter().position(|row| row.id == id) {
            Some(index) => Some(index),
            None => {
                return ToolOutcome::err(format!(
                    "Unable to read session {session_id}: message not found: {id}"
                ));
            }
        },
        None => None,
    };

    let (page, older, newer): (Vec<&ReadMessageRow>, Option<String>, Option<String>) =
        match (anchor_index, direction) {
            (Some(index), "around") => {
                let before_count = (limit - 1) / 2;
                let after_count = limit - 1 - before_count;
                let start = index.saturating_sub(before_count);
                let end = (index + 1 + after_count).min(rows.len());
                let older = (start > 0).then(|| rows[start].id.clone());
                let newer = (end < rows.len()).then(|| rows[end - 1].id.clone());
                (rows[start..end].iter().collect(), older, newer)
            }
            (Some(index), "after") => {
                let start = index + 1;
                let end = (start + limit).min(rows.len());
                let older = Some(rows[index].id.clone());
                let newer = (end < rows.len()).then(|| rows[end - 1].id.clone());
                (rows[start..end].iter().collect(), older, newer)
            }
            (Some(index), _) => {
                // before
                let end = index;
                let start = end.saturating_sub(limit);
                let older = (start > 0).then(|| rows[start].id.clone());
                let newer = (end > start).then(|| rows[end - 1].id.clone());
                (rows[start..end].iter().collect(), older, newer)
            }
            (None, "after") => {
                let end = limit.min(rows.len());
                let newer = (end < rows.len()).then(|| rows[end - 1].id.clone());
                (rows[..end].iter().collect(), None, newer)
            }
            _ => {
                // around/before without anchor: newest page.
                let start = rows.len().saturating_sub(limit);
                let older = (start > 0).then(|| rows[start].id.clone());
                let newer = (start > 0).then(|| rows[rows.len() - 1].id.clone());
                let _ = newer.clone();
                (rows[start..].iter().collect(), older, None)
            }
        };

    let mut output = json!({
        "session": session_summary(&row),
        "messages": page
            .iter()
            .map(|row| {
                let mut message = json!({
                    "messageID": row.id,
                    "type": row.message_type,
                    "time": format_time_ms(row.time_ms),
                });
                if let Some(text) = &row.text {
                    message["text"] = json!(text);
                }
                if !row.calls.is_empty() {
                    message["calls"] = json!(row.calls);
                }
                message
            })
            .collect::<Vec<_>>(),
    });
    if let Some(older) = older {
        output["older"] = json!(older);
    }
    if let Some(newer) = newer {
        output["newer"] = json!(newer);
    }
    ToolOutcome::ok(output.to_string()).with_metadata(output)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn context(dir: &std::path::Path) -> ToolContext {
        ToolContext::new(dir, "chat-1", Arc::new(crate::QuestionBroker::new()))
    }

    #[tokio::test]
    async fn models_lists_filters_and_pages() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let out = models(&ctx, &json!({})).await;
        assert!(!out.is_error, "{}", out.content);
        let parsed: Value = serde_json::from_str(&out.content).unwrap();
        assert!(parsed["total"].as_u64().unwrap_or(0) >= 1, "{parsed}");
        assert!(!parsed["providers"].as_array().unwrap().is_empty());

        let filtered = models(&ctx, &json!({"provider": "definitely-not-a-provider"})).await;
        let parsed: Value = serde_json::from_str(&filtered.content).unwrap();
        assert_eq!(parsed["total"], 0);
        assert_eq!(parsed["next"], Value::Null);

        let image = models(&ctx, &json!({"type": "image"})).await;
        let parsed: Value = serde_json::from_str(&image.content).unwrap();
        assert_eq!(parsed["total"], 0);
    }

    #[tokio::test]
    async fn rename_and_move_update_the_chat_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat("_general", &dir.path().to_string_lossy(), "before", "model")
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        let ctx = context(dir.path());

        let renamed = session_rename(
            &ctx,
            &json!({"sessionID": chat_id, "title": "after rename"}),
        )
        .await;
        assert!(!renamed.is_error, "{}", renamed.content);
        assert_eq!(
            renamed.content,
            format!("Renamed session {chat_id} to after rename.")
        );
        assert_eq!(
            store.get_chat(&chat_id).await.unwrap().unwrap()["title"],
            "after rename"
        );

        let empty = session_rename(&ctx, &json!({"sessionID": chat_id, "title": "  "})).await;
        assert!(empty.is_error);
        assert!(
            empty.content.contains("must not be empty"),
            "{}",
            empty.content
        );

        let dest = dir.path().join("moved-here");
        std::fs::create_dir_all(&dest).unwrap();
        let moved = session_move(
            &ctx,
            &json!({"sessionID": chat_id, "directory": dest.to_string_lossy()}),
        )
        .await;
        assert!(!moved.is_error, "{}", moved.content);
        let after = store.get_chat(&chat_id).await.unwrap().unwrap();
        assert_eq!(
            after["workspacePath"]
                .as_str()
                .unwrap_or_default()
                .replace('\\', "/"),
            dest.to_string_lossy().replace('\\', "/")
        );
    }

    #[tokio::test]
    async fn search_and_read_round_trip() {
        use stark_store::rollout::{ResponseItemPayload, RolloutItem};

        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(
                "_general",
                &dir.path().to_string_lossy(),
                "Quixotic tales",
                "model",
            )
            .await
            .unwrap();
        let chat_id = chat["id"].as_str().unwrap().to_string();
        store
            .append_message(&chat_id, "user", "tell me about the quixotic knight", false)
            .await
            .unwrap();
        store
            .append_message(&chat_id, "assistant", "the quixotic knight charged", false)
            .await
            .unwrap();
        store.index_session(&chat_id).await.unwrap();

        let mut writer = stark_store::rollout::RolloutWriter::open(
            dir.path(),
            &chat_id,
            "ws-harness",
            dir.path(),
            "model",
        )
        .await
        .unwrap();
        writer
            .append(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Message {
                    id: Some("m-user".to_string()),
                    role: "user".to_string(),
                    content: json!("tell me about the quixotic knight"),
                    provider: None,
                    model: None,
                    stop_reason: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
        writer
            .append(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Message {
                    id: Some("m-asst".to_string()),
                    role: "assistant".to_string(),
                    content: json!("the quixotic knight charged"),
                    provider: Some("mock".to_string()),
                    model: Some("mock-1".to_string()),
                    stop_reason: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
        drop(writer);

        let ctx = context(dir.path()).with_workspace_id("ws-harness");
        let found = session_search(&ctx, &json!({"query": "quixotic"})).await;
        assert!(!found.is_error, "{}", found.content);
        let parsed: Value = serde_json::from_str(&found.content).unwrap();
        let results = parsed["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{parsed}");
        assert_eq!(results[0]["sessionID"], chat_id);
        assert!(!results[0]["matches"].as_array().unwrap().is_empty());

        let listed = session_search(&ctx, &json!({"scope": "all"})).await;
        let listed_parsed: Value = serde_json::from_str(&listed.content).unwrap();
        assert!(
            listed_parsed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["sessionID"] == chat_id),
            "{listed_parsed}"
        );

        let read = session_read(&ctx, &json!({"sessionID": chat_id})).await;
        assert!(!read.is_error, "{}", read.content);
        let read_parsed: Value = serde_json::from_str(&read.content).unwrap();
        let messages = read_parsed["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "{read_parsed}");
        assert_eq!(messages[1]["text"], "the quixotic knight charged");

        let missing = session_read(&ctx, &json!({"sessionID": "no-such-chat"})).await;
        assert!(missing.is_error);
        assert!(
            missing.content.contains("session not found"),
            "{}",
            missing.content
        );
    }
}
