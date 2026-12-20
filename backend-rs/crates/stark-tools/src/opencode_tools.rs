//! OpenCode-native Code Mode tools (`tools.opencode.*`) — ports of
//! upstream `tool/plugin/opencode.ts` (models, session rename/move,
//! worktree create/list/remove), `tool/plugin/session-search.ts`
//! (session search/read), and `tool/plugin/cross-session.ts` (session
//! create/prompt), MIT OpenCode authors.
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
//! - Cross-session create/prompt are available to local sessions
//!   unconditionally (upstream removed the `session_tools` flag):
//!   catalog and dispatch no longer gate on a flag (Stark is always a
//!   local environment, so upstream's `environment.local` check is
//!   always true). Agent
//!   resolution, model validation, session creation, and inbox delivery
//!   run through the server-installed `CrossSessionHook` (upstream
//!   `Session.Service`, `Agent.Service`, `Model.Service`). Stark agents
//!   have no `mode: "subagent"`; hidden (`ui_visible == false`) agents
//!   are refused as unable to run a session.
//! - Worktree tools operate directly on the session's git repository via
//!   the git CLI (upstream project worktree strategies). Named worktrees
//!   live under `<harness_root>/.deep_agents/worktree/<first 6 chars of
//!   workspace_id>` (upstream global data dir `worktree/<project prefix>`),
//!   are detached at HEAD (same git command as upstream), and list/remove
//!   derive membership from `git worktree list` instead of the project's
//!   persisted worktree table. The permission assert rides Stark's
//!   `permissions::gate` (`edit` action over the forward-slash absolute
//!   directory).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use stark_store::rollout::{ResponseItemPayload, RolloutItem};

use crate::{CrossSessionError, CrossSessionHook, ToolContext, ToolOutcome};

/// Upstream `originKey` from `tool/plugin/cross-session.ts`.
pub const SESSION_ORIGIN_KEY: &str = "sessionOrigin";

/// Upstream `metadata(sessionID)` (`{ sessionOrigin: { sessionID } }`).
pub fn session_origin_metadata(session_id: &str) -> Value {
    let mut origin = serde_json::Map::new();
    origin.insert("sessionID".to_string(), json!(session_id));
    let mut root = serde_json::Map::new();
    root.insert(SESSION_ORIGIN_KEY.to_string(), Value::Object(origin));
    Value::Object(root)
}

/// Decodes `{ sessionOrigin: { sessionID } }` from message metadata
/// (upstream `Schema.decodeUnknownOption(Origin)`).
pub fn session_origin(metadata: &Value) -> Option<String> {
    metadata
        .get(SESSION_ORIGIN_KEY)?
        .get("sessionID")?
        .as_str()
        .filter(|session_id| !session_id.is_empty())
        .map(str::to_string)
}

/// Upstream cross-session `notice` text.
pub fn session_origin_notice(session_id: &str) -> String {
    format!("[From session {session_id} — respond normally here, do not reply back unless asked]")
}

fn arg_error(tool: &str, field: &str, expected: &str) -> String {
    format!("Invalid arguments for {tool}: {field} must be {expected}")
}

fn optional_non_empty_string(
    args: &Value,
    tool: &str,
    field: &str,
) -> Result<Option<String>, String> {
    match args.get(field) {
        None => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(arg_error(tool, field, "a non-empty string")),
    }
}

fn required_non_empty_string(args: &Value, tool: &str, field: &str) -> Result<String, String> {
    match args.get(field) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(arg_error(tool, field, "a non-empty string")),
    }
}

fn optional_bool(args: &Value, tool: &str, field: &str) -> Result<Option<bool>, String> {
    match args.get(field) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(arg_error(tool, field, "a boolean")),
    }
}

struct CreateArgs {
    title: Option<String>,
    directory: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    prompt: Option<String>,
}

fn validate_create_args(args: &Value) -> Result<CreateArgs, String> {
    let tool = "opencode.session.create";
    Ok(CreateArgs {
        title: optional_non_empty_string(args, tool, "title")?,
        directory: optional_non_empty_string(args, tool, "directory")?,
        agent: optional_non_empty_string(args, tool, "agent")?,
        model: optional_non_empty_string(args, tool, "model")?,
        prompt: optional_non_empty_string(args, tool, "prompt")?,
    })
}

struct PromptArgs {
    session_id: String,
    text: String,
    queue: bool,
}

fn validate_prompt_args(args: &Value) -> Result<PromptArgs, String> {
    let tool = "opencode.session.prompt";
    Ok(PromptArgs {
        session_id: required_non_empty_string(args, tool, "sessionID")?,
        text: required_non_empty_string(args, tool, "text")?,
        queue: optional_bool(args, tool, "queue")?.unwrap_or(false),
    })
}

fn expand_tilde(raw: &str) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if raw == "~" {
        home.as_ref()
            .map(|home| PathBuf::from(home).to_string_lossy().into_owned())
            .unwrap_or_else(|| raw.to_string())
    } else if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| cfg!(windows).then(|| raw.strip_prefix("~\\")).flatten())
    {
        home.as_ref()
            .map(|home| {
                PathBuf::from(home)
                    .join(rest)
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|| raw.to_string())
    } else {
        raw.to_string()
    }
}

async fn caller_location_directory(ctx: &ToolContext, store: &stark_store::ChatStore) -> PathBuf {
    let current = store
        .get_chat(&ctx.chat_id)
        .await
        .ok()
        .flatten()
        .and_then(|row| {
            row.get("workspacePath")
                .or_else(|| row.get("workspace_path"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    if current.trim().is_empty() {
        ctx.workspace.clone()
    } else {
        PathBuf::from(current)
    }
}

fn chat_parent_id(row: &Value) -> String {
    row.get("parentChatId")
        .or_else(|| row.get("parent_chat_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Upstream `SubagentDepth.reached(session, sessions, config)`: the limit
/// when the caller's parent chain is at least `subagent_depth` links deep
/// (configuration from the caller's workspace documents, default 2; a
/// missing ancestor returns `None`, matching upstream).
async fn subagent_depth_reached(ctx: &ToolContext, store: &stark_store::ChatStore) -> Option<i64> {
    let directory = caller_location_directory(ctx, store).await;
    let entries = stark_config::document::load_documents(&ctx.harness_root, Some(&directory));
    let limit = stark_config::document::experimental_i64(&entries, "subagent_depth")
        .filter(|depth| *depth >= 0)
        .unwrap_or(2);
    if limit == 0 {
        return Some(0);
    }
    let mut current = store.get_chat(&ctx.chat_id).await.ok().flatten()?;
    for _ in 0..limit {
        let parent = chat_parent_id(&current);
        if parent.is_empty() {
            return None;
        }
        let next = store.get_chat(&parent).await.ok().flatten()?;
        current = next;
    }
    Some(limit)
}

fn depth_limit_outcome(limit: i64) -> ToolOutcome {
    ToolOutcome::err(format!(
        "Subagent depth limit reached ({limit}), so this session can't reach other sessions. Put the result in your final response instead."
    ))
}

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
    let expanded = expand_tilde(&input_directory);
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

// ---------------------------------------------------------------------------
// opencode.session.create / .prompt (cross-session, local default)

pub async fn session_create(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    session_create_with_hook(ctx, args, crate::cross_session_hook()).await
}

async fn session_create_with_hook(
    ctx: &ToolContext,
    args: &Value,
    hook: Option<CrossSessionHook>,
) -> ToolOutcome {
    let CreateArgs {
        title,
        directory: directory_input,
        agent,
        model,
        prompt,
    } = match validate_create_args(args) {
        Ok(values) => values,
        Err(message) => return ToolOutcome::err_class(crate::ToolErrorClass::Args, message),
    };
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(_) => return ToolOutcome::err("Unable to create session"),
    };
    if let Some(limit) = subagent_depth_reached(ctx, &store).await {
        return depth_limit_outcome(limit);
    }
    let base_dir = caller_location_directory(ctx, &store).await;
    let raw_directory = directory_input
        .as_deref()
        .map(str::trim)
        .filter(|directory| !directory.is_empty())
        .unwrap_or(".");
    let expanded = expand_tilde(raw_directory);
    let directory = crate::paths::resolve_lexical(&base_dir, &expanded);
    let display_directory = directory.to_string_lossy().replace('\\', "/");
    if !directory.is_dir() {
        return ToolOutcome::err(format!("Directory does not exist: {display_directory}"));
    }
    let Some(hook) = hook else {
        return ToolOutcome::err("Unable to create session");
    };
    let mut request = json!({
        "callerSessionID": ctx.chat_id,
        "directory": directory.to_string_lossy(),
        "callerModel": ctx.model,
    });
    if let Some(object) = request.as_object_mut() {
        if let Some(title) = title {
            object.insert("title".to_string(), json!(title));
        }
        if let Some(agent) = agent {
            object.insert("agent".to_string(), json!(agent));
        }
        if let Some(model) = model {
            object.insert("model".to_string(), json!(model));
        }
        if let Some(prompt) = &prompt {
            object.insert("prompt".to_string(), json!(prompt));
        }
    }
    match hook("create".to_string(), request).await {
        Ok(value) => {
            let Some(session_id) = value.get("sessionID").and_then(Value::as_str) else {
                return ToolOutcome::err("Unable to create session");
            };
            let directory_out = value
                .get("directory")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| display_directory.clone());
            let output = json!({"sessionID": session_id, "directory": directory_out});
            let mut content = format!("Created session {session_id} in {directory_out}.");
            if prompt.is_some() {
                content.push_str(" Initial prompt delivered.");
            }
            ToolOutcome::ok(content).with_metadata(output)
        }
        Err(CrossSessionError::Message(message)) => ToolOutcome::err(message),
        Err(CrossSessionError::Wrapped(_)) => ToolOutcome::err("Unable to create session"),
    }
}

pub async fn session_prompt(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    session_prompt_with_hook(ctx, args, crate::cross_session_hook()).await
}

async fn session_prompt_with_hook(
    ctx: &ToolContext,
    args: &Value,
    hook: Option<CrossSessionHook>,
) -> ToolOutcome {
    let PromptArgs {
        session_id,
        text,
        queue,
    } = match validate_prompt_args(args) {
        Ok(values) => values,
        Err(message) => return ToolOutcome::err_class(crate::ToolErrorClass::Args, message),
    };
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(_) => return ToolOutcome::err(format!("Unable to prompt session {session_id}")),
    };
    if let Some(limit) = subagent_depth_reached(ctx, &store).await {
        return depth_limit_outcome(limit);
    }
    if !matches!(store.get_chat(&session_id).await, Ok(Some(_))) {
        return ToolOutcome::err(format!("Unable to prompt session {session_id}"));
    }
    let Some(hook) = hook else {
        return ToolOutcome::err(format!("Unable to prompt session {session_id}"));
    };
    let delivery = if queue { "queue" } else { "steer" };
    let request = json!({
        "callerSessionID": ctx.chat_id,
        "sessionID": session_id,
        "text": text,
        "delivery": delivery,
        "metadata": session_origin_metadata(&ctx.chat_id),
    });
    match hook("prompt".to_string(), request).await {
        Ok(_) => {
            let output = json!({"delivered": true});
            ToolOutcome::ok(format!("Prompt delivered to session {session_id}."))
                .with_metadata(output)
        }
        Err(CrossSessionError::Message(message)) => ToolOutcome::err(message),
        Err(CrossSessionError::Wrapped(_)) => {
            ToolOutcome::err(format!("Unable to prompt session {session_id}"))
        }
    }
}

/// `opencode.session.interrupt` (upstream `tool/plugin/session-interrupt.ts`):
/// interrupts a session and stops its background commands and subagents.
/// The server-installed cross-session hook performs the stop tree; this
/// layer validates arguments and maps failures like the upstream plugin.
pub async fn session_interrupt(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let session_id =
        match required_non_empty_string(args, "opencode.session.interrupt", "sessionID") {
            Ok(id) => id,
            Err(message) => return ToolOutcome::err_class(crate::ToolErrorClass::Args, message),
        };
    let Some(hook) = crate::cross_session_hook() else {
        return ToolOutcome::err(format!("Unable to interrupt session {session_id}"));
    };
    let request = json!({
        "callerSessionID": ctx.chat_id,
        "sessionID": session_id,
    });
    match hook("interrupt".to_string(), request).await {
        Ok(_) => ToolOutcome::ok(format!("Interrupted session {session_id}.")),
        Err(CrossSessionError::Message(message)) => ToolOutcome::err(message),
        Err(CrossSessionError::Wrapped(_)) => {
            ToolOutcome::err(format!("Unable to interrupt session {session_id}"))
        }
    }
}

/// `cancel` (upstream `tool/plugin/cancel.ts`): cancels caller-owned
/// background jobs or stops child subagent sessions. The server hook owns
/// the job registry and stop tree.
pub async fn cancel_tool(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(items) = args.get("ids").and_then(Value::as_array) else {
        return ToolOutcome::err_class(
            crate::ToolErrorClass::Args,
            "Invalid arguments for cancel: ids must be a non-empty array of strings",
        );
    };
    if items.is_empty() {
        return ToolOutcome::err_class(
            crate::ToolErrorClass::Args,
            "Invalid arguments for cancel: ids must be a non-empty array of strings",
        );
    }
    let mut ids: Vec<String> = Vec::new();
    for item in items {
        let Some(id) = item.as_str().filter(|id| !id.is_empty()) else {
            return ToolOutcome::err_class(
                crate::ToolErrorClass::Args,
                "Invalid arguments for cancel: ids must be a non-empty array of strings",
            );
        };
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
    }
    let Some(hook) = crate::cross_session_hook() else {
        return ToolOutcome::err("Unable to cancel background work");
    };
    let request = json!({"callerSessionID": ctx.chat_id, "ids": ids});
    match hook("cancel".to_string(), request).await {
        Ok(value) => {
            let lines: Vec<String> = value
                .get("lines")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            ToolOutcome::ok(lines.join("\n"))
        }
        Err(CrossSessionError::Message(message)) => ToolOutcome::err(message),
        Err(CrossSessionError::Wrapped(_)) => ToolOutcome::err("Unable to cancel background work"),
    }
}

/// Upstream `formatElapsed`: `Ns`, `Nm`, or `Nm Ns`.
fn format_elapsed(ms: i64) -> String {
    let seconds = (ms.max(0) as f64 / 1000.0).round() as i64;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    let rest = seconds % 60;
    if rest == 0 {
        format!("{minutes}m")
    } else {
        format!("{minutes}m {rest}s")
    }
}

fn wait_job_label(info: &crate::job_registry::JobInfo) -> String {
    use crate::job_registry::JobKind;
    match info.kind {
        JobKind::Codemode => "Code Mode script".to_string(),
        JobKind::Shell => format!(
            "shell: {}",
            info.command
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect::<String>()
        ),
        JobKind::Subagent => format!(
            "subagent ({}): {}",
            info.agent.as_deref().unwrap_or(""),
            info.description
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect::<String>()
        ),
        JobKind::Image => format!("image: {}", info.path.as_deref().unwrap_or("")),
        JobKind::Video => format!("video: {}", info.path.as_deref().unwrap_or("")),
    }
}

fn extract_background_body(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("<background-result")
        && let Some(open) = rest.find('>')
    {
        let body = rest[open + 1..].trim_start_matches('\n');
        if let Some(end) = body.rfind("</background-result>") {
            return body[..end].trim_end_matches('\n').to_string();
        }
    }
    trimmed.to_string()
}

struct WaitInboxState {
    interrupt: Option<&'static str>,
    claimed: Vec<(String, String, String)>, // id, status, body
}

async fn wait_read_inbox(
    store: &Option<stark_store::ChatStore>,
    session_id: &str,
    claim: bool,
) -> WaitInboxState {
    let mut state = WaitInboxState {
        interrupt: None,
        claimed: Vec::new(),
    };
    let Some(store) = store else {
        return state;
    };
    let Ok(items) = store.list_inputs(session_id).await else {
        return state;
    };
    for item in &items {
        if item.delivery == "steer" {
            if item.kind == "prompt" || item.kind == "user" {
                state.interrupt.get_or_insert("user_message");
            } else if item.kind == "synthetic"
                && (item.metadata.get("source").and_then(Value::as_str) == Some("automation")
                    || item
                        .metadata
                        .get("metadata")
                        .and_then(|metadata| metadata.get("source"))
                        .and_then(Value::as_str)
                        == Some("automation"))
            {
                state.interrupt.get_or_insert("automation");
            }
            continue;
        }
        // A queued background result for this session is returned inline and
        // its inbox copy cancelled so it is not delivered a second time.
        let job_id = item
            .metadata
            .get("jobID")
            .or_else(|| item.metadata.get("childID"))
            .or_else(|| item.metadata.get("job_id"))
            .or_else(|| item.metadata.get("shell_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(job_id) = job_id else {
            continue;
        };
        if !claim {
            continue;
        }
        if store.cancel_input(&item.id).await.unwrap_or(false) {
            let status = item
                .metadata
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string();
            state
                .claimed
                .push((job_id, status, extract_background_body(&item.body)));
        }
    }
    state
}

/// `wait` (upstream `tool/plugin/wait.ts`): waits for running background
/// jobs (up to 4.5 minutes) or a steering user/automation message. Finished
/// background-result notices are claimed inline instead of redelivering.
pub async fn wait_tool(ctx: &ToolContext, _args: &Value) -> ToolOutcome {
    use crate::job_registry::{JobFilter, JobRegistry, JobStatus};

    let registry = JobRegistry::for_root(ctx.harness_root.clone());
    let store = stark_store::ChatStore::open(&ctx.harness_root).await.ok();
    let session_running = || -> Vec<crate::job_registry::JobInfo> {
        registry.list(
            &JobFilter {
                session_id: Some(ctx.chat_id.clone()),
                status: Some(JobStatus::Running),
                ..Default::default()
            },
            &|_| None,
        )
    };
    let render = |woke_by: &str,
                  finished: &[(String, String, Option<String>)],
                  running: &[crate::job_registry::JobInfo]|
     -> String {
        let mut sections: Vec<String> = Vec::new();
        let now = chrono::Utc::now().timestamp_millis();
        match woke_by {
            "user_message" => {
                sections.push("Wait ended early because a user message arrived.".to_string())
            }
            "automation" => {
                sections.push("Wait ended early because an automation arrived.".to_string())
            }
            "timeout" if finished.is_empty() => sections.push(format!(
                "Wait timed out after {} with no jobs finished.",
                format_elapsed(900_000)
            )),
            _ => {}
        }
        for (id, status, body) in finished {
            let body = body
                .as_deref()
                .map(str::trim)
                .filter(|body| !body.is_empty())
                .unwrap_or("(no output)");
            sections.push(format!("Job {id} ({status}):\n{body}"));
        }
        if !running.is_empty() {
            let lines: Vec<String> = running
                .iter()
                .map(|info| {
                    format!(
                        "- {} ({}, running for {})",
                        info.id,
                        wait_job_label(info),
                        format_elapsed(now - info.time.started)
                    )
                })
                .collect();
            sections.push(format!("Still running:\n{}", lines.join("\n")));
        }
        if sections.is_empty() {
            "No background jobs are currently running.".to_string()
        } else {
            sections.join("\n\n")
        }
    };

    let inbox = wait_read_inbox(&store, &ctx.chat_id, true).await;
    if let Some(reason) = inbox.interrupt {
        if !inbox.claimed.is_empty() {
            let finished: Vec<(String, String, Option<String>)> = inbox
                .claimed
                .iter()
                .map(|(id, status, body)| (id.clone(), status.clone(), Some(body.clone())))
                .collect();
            return ToolOutcome::ok(format!(
                "{}\n\n{}",
                if reason == "automation" {
                    "Wait ended early because an automation arrived."
                } else {
                    "Wait ended early because a user message arrived."
                },
                render("none", &finished, &session_running())
            ));
        }
        return ToolOutcome::ok(render(reason, &[], &session_running()));
    }
    if !inbox.claimed.is_empty() {
        let finished: Vec<(String, String, Option<String>)> = inbox
            .claimed
            .iter()
            .map(|(id, status, body)| (id.clone(), status.clone(), Some(body.clone())))
            .collect();
        return ToolOutcome::ok(render("job", &finished, &session_running()));
    }
    let initial = session_running();
    if initial.is_empty() {
        return ToolOutcome::ok("No background jobs are currently running.");
    }
    let cap_ms = std::env::var("STARK_WAIT_MAX_MS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0)
        .unwrap_or(270_000);
    let started = std::time::Instant::now();
    loop {
        let inbox = wait_read_inbox(&store, &ctx.chat_id, true).await;
        if let Some(reason) = inbox.interrupt {
            return ToolOutcome::ok(render(reason, &[], &session_running()));
        }
        if !inbox.claimed.is_empty() {
            let finished: Vec<(String, String, Option<String>)> = inbox
                .claimed
                .iter()
                .map(|(id, status, body)| (id.clone(), status.clone(), Some(body.clone())))
                .collect();
            return ToolOutcome::ok(render("job", &finished, &session_running()));
        }
        let running = session_running();
        let finished: Vec<(String, String, Option<String>)> = initial
            .iter()
            .filter(|job| !running.iter().any(|now| now.id == job.id))
            .map(|job| {
                let result = registry.result(&job.id);
                let status = result
                    .as_ref()
                    .map(|result| result.info.status.as_str().to_string())
                    .unwrap_or_else(|| "completed".to_string());
                let body = result.and_then(|result| result.output.or(result.error));
                (job.id.clone(), status, body)
            })
            .collect();
        if !finished.is_empty() {
            return ToolOutcome::ok(render("job", &finished, &running));
        }
        if started.elapsed().as_millis() as i64 >= cap_ms {
            let mut text = format!(
                "Wait timed out after {} with no jobs finished.",
                format_elapsed(cap_ms)
            );
            if !running.is_empty() {
                let now = chrono::Utc::now().timestamp_millis();
                let lines: Vec<String> = running
                    .iter()
                    .map(|info| {
                        format!(
                            "- {} ({}, running for {})",
                            info.id,
                            wait_job_label(info),
                            format_elapsed(now - info.time.started)
                        )
                    })
                    .collect();
                text.push_str(&format!("\n\nStill running:\n{}", lines.join("\n")));
            }
            return ToolOutcome::ok(text);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

// ---------------------------------------------------------------------------
// opencode.worktree_create / .worktree_list / .worktree_remove

fn run_git(directory: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    stark_sandbox::secrets::scrub_command(&mut command);
    let output = command
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|error| format!("git failed: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let message = if stderr.is_empty() { stdout } else { stderr };
        return Err(if message.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            message
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Canonical absolute path with the Windows verbatim prefix stripped, so
/// tool output and git's porcelain paths agree.
fn canonical_display_path(path: &Path) -> PathBuf {
    let resolved =
        std::fs::canonicalize(path).unwrap_or_else(|_| crate::paths::resolve_lexical(path, "."));
    if cfg!(windows) {
        let text = resolved.to_string_lossy();
        if let Some(stripped) = text.strip_prefix("\\\\?\\") {
            return PathBuf::from(stripped);
        }
    }
    resolved
}

fn git_repository_root(directory: &Path) -> Result<PathBuf, String> {
    let root = run_git(directory, &["rev-parse", "--show-toplevel"])?;
    let root = root.trim();
    if root.is_empty() {
        return Err("not a git repository".to_string());
    }
    Ok(canonical_display_path(Path::new(root)))
}

fn worktree_base_dir(ctx: &ToolContext) -> PathBuf {
    let short: String = ctx
        .workspace_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .take(6)
        .collect();
    let short = if short.is_empty() {
        "default".to_string()
    } else {
        short
    };
    ctx.harness_root
        .join(".deep_agents")
        .join("worktree")
        .join(short)
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

pub async fn worktree_create(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let name = match args.get("name") {
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().to_string(),
        _ => {
            return ToolOutcome::err_class(
                crate::ToolErrorClass::Args,
                "Invalid arguments for opencode.worktree_create: name must be a non-empty string",
            );
        }
    };
    match worktree_create_inner(ctx, &name) {
        Ok(outcome) => outcome,
        Err(_) => ToolOutcome::err(format!("Unable to create worktree {name}")),
    }
}

fn worktree_create_inner(ctx: &ToolContext, name: &str) -> Result<ToolOutcome, String> {
    let repo_root = git_repository_root(&ctx.workspace)?;
    let base = worktree_base_dir(ctx);
    std::fs::create_dir_all(&base)
        .map_err(|error| format!("cannot create worktree base directory: {error}"))?;
    let mut suffix = 1;
    let mut candidate = base.join(name);
    while candidate.exists() {
        suffix += 1;
        if suffix > 10 {
            return Err("destination exists".to_string());
        }
        candidate = base.join(format!("{name}-{suffix}"));
    }
    let candidate_arg = candidate.to_string_lossy().to_string();
    run_git(
        &repo_root,
        &["worktree", "add", "--detach", "--", &candidate_arg, "HEAD"],
    )?;
    let directory = canonical_display_path(&candidate);
    let directory_text = directory.to_string_lossy().to_string();
    let output = json!({"directory": directory_text});
    Ok(ToolOutcome::ok(format!("Created worktree in {directory_text}.")).with_metadata(output))
}

pub async fn worktree_list(ctx: &ToolContext, _args: &Value) -> ToolOutcome {
    match worktree_list_inner(ctx) {
        Ok(outcome) => outcome,
        Err(_) => ToolOutcome::err("Unable to list worktrees"),
    }
}

fn worktree_list_inner(ctx: &ToolContext) -> Result<ToolOutcome, String> {
    let repo_root = git_repository_root(&ctx.workspace)?;
    let porcelain = run_git(&repo_root, &["worktree", "list", "--porcelain"])?;
    let mut entries: Vec<Value> = Vec::new();
    for (index, path) in porcelain
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .enumerate()
    {
        let directory = canonical_display_path(Path::new(path.trim()));
        let mut entry = json!({"directory": directory.to_string_lossy()});
        if index > 0 {
            entry["strategy"] = json!("git");
        }
        entries.push(entry);
    }
    let output = json!({"worktrees": entries});
    Ok(ToolOutcome::ok(output.to_string()).with_metadata(output))
}

pub async fn worktree_remove(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let input_directory = match args.get("directory") {
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        _ => {
            return ToolOutcome::err_class(
                crate::ToolErrorClass::Args,
                "Invalid arguments for opencode.worktree_remove: directory must be a non-empty string",
            );
        }
    };
    let force = match args.get("force") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return ToolOutcome::err_class(
                crate::ToolErrorClass::Args,
                "Invalid arguments for opencode.worktree_remove: force must be a boolean",
            );
        }
    };
    worktree_remove_inner(ctx, &input_directory, force).await
}

async fn worktree_remove_inner(
    ctx: &ToolContext,
    input_directory: &str,
    force: bool,
) -> ToolOutcome {
    let store = match store(ctx).await {
        Ok(store) => store,
        Err(_) => return ToolOutcome::err(format!("Unable to remove worktree {input_directory}")),
    };
    let base_dir = caller_location_directory(ctx, &store).await;
    let expanded = expand_tilde(input_directory.trim());
    let resolved = crate::paths::resolve_lexical(&base_dir, &expanded);
    let target = if resolved.exists() {
        canonical_display_path(&resolved)
    } else {
        resolved
    };
    let target_text = target.to_string_lossy().to_string();
    if !target.is_dir() {
        return ToolOutcome::err(format!(
            "Unable to remove worktree {target_text}: the directory does not exist or is not a directory."
        ));
    }
    // Upstream permission.assert({ action: "edit", resources: [target.resource] }).
    let resource = target_text.replace('\\', "/");
    if let Some(blocked) =
        crate::permissions::gate(ctx, "edit", std::slice::from_ref(&resource), &resource).await
    {
        return blocked;
    }
    let repo_root = match git_repository_root(&ctx.workspace) {
        Ok(root) => root,
        Err(_) => return ToolOutcome::err(format!("Unable to remove worktree {input_directory}")),
    };
    let listed = match run_git(&repo_root, &["worktree", "list", "--porcelain"]) {
        Ok(text) => text,
        Err(_) => return ToolOutcome::err(format!("Unable to remove worktree {input_directory}")),
    };
    let mut is_root = false;
    let mut linked = false;
    for (index, path) in listed
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .enumerate()
    {
        let listed_path = canonical_display_path(Path::new(path.trim()));
        if paths_equal(&listed_path, &target) {
            if index == 0 {
                is_root = true;
            } else {
                linked = true;
            }
        }
    }
    if is_root || !linked {
        return ToolOutcome::err(format!(
            "Unable to remove {target_text}: it is not a worktree of this project. Use worktree_list to see the project's worktrees."
        ));
    }
    if !force
        && let Ok(status) = run_git(&target, &["status", "--porcelain"])
        && !status.trim().is_empty()
    {
        return ToolOutcome::err(format!(
            "Unable to remove worktree {target_text}: it has modified or untracked files."
        ));
    }
    let target_arg = target.to_string_lossy().to_string();
    let mut git_args = vec!["worktree", "remove"];
    if force {
        git_args.push("--force");
    }
    git_args.push(target_arg.as_str());
    match run_git(&repo_root, &git_args) {
        Ok(_) => {
            let output = json!({"directory": target_text, "removed": true});
            ToolOutcome::ok(format!("Removed worktree {target_text}.")).with_metadata(output)
        }
        Err(error) => {
            if !force
                && (error.contains("contains modified or untracked files")
                    || error.contains("is dirty"))
            {
                ToolOutcome::err(format!(
                    "Unable to remove worktree {target_text}: it has modified or untracked files."
                ))
            } else {
                ToolOutcome::err(format!("Unable to remove worktree {target_text}."))
            }
        }
    }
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

                    native: None,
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

                    native: None,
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

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("README.md"), "hi").unwrap();
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
    }

    type SeenPermissions = Arc<std::sync::Mutex<Vec<(String, Vec<String>, Option<Vec<String>>)>>>;

    struct RecordingAsker {
        seen: SeenPermissions,
    }

    impl crate::PermissionAsker for RecordingAsker {
        fn assert_permission<'a>(
            &'a self,
            input: crate::PermissionAskInput,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), crate::PermissionAskError>> + Send + 'a,
            >,
        > {
            self.seen
                .lock()
                .unwrap()
                .push((input.action, input.resources, input.save));
            Box::pin(async { Ok(()) })
        }

        fn assert_not_denied<'a>(
            &'a self,
            _input: crate::PermissionAskInput,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<(), crate::PermissionAskError>> + Send + 'a,
            >,
        > {
            Box::pin(async { Ok(()) })
        }

        fn is_action_denied<'a>(
            &'a self,
            _session_id: &'a str,
            _agent: Option<String>,
            _action: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<bool, crate::PermissionAskError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(false) })
        }
    }

    fn recording_hook(
        seen: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        response: impl Fn(&str, &Value) -> Result<Value, CrossSessionError> + Send + Sync + 'static,
    ) -> CrossSessionHook {
        Arc::new(move |operation, args| {
            let seen = seen.clone();
            let result = response(&operation, &args);
            Box::pin(async move {
                seen.lock().unwrap().push((operation, args));
                result
            })
        })
    }

    #[tokio::test]
    async fn worktree_create_list_remove_lifecycle() {
        if !git_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let ctx = context(dir.path()).with_workspace_id("ws-test");
        let root = canonical_display_path(dir.path());
        let root_text = root.to_string_lossy().to_string();

        let created = worktree_create(&ctx, &json!({"name": " task "})).await;
        assert!(!created.is_error, "{}", created.content);
        let meta = created.metadata.clone().expect("metadata");
        let worktree_dir = PathBuf::from(meta["directory"].as_str().unwrap());
        assert_eq!(
            created.content,
            format!("Created worktree in {}.", worktree_dir.display())
        );
        assert!(worktree_dir.is_dir());
        let worktree_text = worktree_dir.to_string_lossy().to_string();

        let listed = worktree_list(&ctx, &json!({})).await;
        assert!(!listed.is_error, "{}", listed.content);
        let parsed: Value = serde_json::from_str(&listed.content).unwrap();
        let worktrees = parsed["worktrees"].as_array().unwrap();
        assert!(
            worktrees
                .iter()
                .any(|entry| { entry["directory"] == worktree_text && entry["strategy"] == "git" }),
            "{parsed}"
        );
        assert!(
            worktrees
                .iter()
                .any(|entry| entry["directory"] == root_text && entry.get("strategy").is_none()),
            "{parsed}"
        );

        // Project checkout is not a removable worktree.
        let root_remove = worktree_remove(&ctx, &json!({"directory": root_text})).await;
        assert!(root_remove.is_error);
        assert_eq!(
            root_remove.content,
            format!(
                "Unable to remove {root_text}: it is not a worktree of this project. Use worktree_list to see the project's worktrees."
            )
        );

        // Dirty worktree is kept unless forced.
        std::fs::write(worktree_dir.join("draft.txt"), "draft").unwrap();
        let dirty = worktree_remove(&ctx, &json!({"directory": worktree_text})).await;
        assert!(dirty.is_error);
        assert_eq!(
            dirty.content,
            format!(
                "Unable to remove worktree {worktree_text}: it has modified or untracked files."
            )
        );
        assert!(worktree_dir.join("draft.txt").exists());

        // Removal asks for edit approval over the forward-slash directory.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let asker = Arc::new(RecordingAsker { seen: seen.clone() });
        let ctx = ctx.with_permission_asker(Some(asker));
        let removed =
            worktree_remove(&ctx, &json!({"directory": worktree_text, "force": true})).await;
        assert!(!removed.is_error, "{}", removed.content);
        assert_eq!(
            removed.content,
            format!("Removed worktree {worktree_text}.")
        );
        let removed_meta = removed.metadata.clone().unwrap();
        assert_eq!(removed_meta["directory"], worktree_text);
        assert_eq!(removed_meta["removed"], true);
        assert!(!worktree_dir.exists());
        let expected_resource = worktree_text.replace('\\', "/");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(
                "edit".to_string(),
                vec![expected_resource],
                Some(vec![worktree_text.replace('\\', "/")])
            )]
        );

        let listed_after = worktree_list(&ctx, &json!({})).await;
        let parsed: Value = serde_json::from_str(&listed_after.content).unwrap();
        assert!(
            !parsed["worktrees"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["directory"] == worktree_text),
            "{parsed}"
        );

        // Missing directory message.
        let missing_path = canonical_display_path(&dir.path().join("missing"));
        let missing =
            worktree_remove(&ctx, &json!({"directory": missing_path.to_string_lossy()})).await;
        assert!(missing.is_error);
        assert_eq!(
            missing.content,
            format!(
                "Unable to remove worktree {}: the directory does not exist or is not a directory.",
                missing_path.to_string_lossy()
            )
        );

        // Non-repository list wrapper.
        let outside = tempfile::tempdir().unwrap();
        let outside_ctx = context(outside.path());
        let not_repo = worktree_list(&outside_ctx, &json!({})).await;
        assert!(not_repo.is_error);
        assert_eq!(not_repo.content, "Unable to list worktrees");
    }

    #[tokio::test]
    async fn session_create_validates_and_forwards_hook_request() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "caller",
                "opencode/mock",
            )
            .await
            .unwrap();
        let caller_id = chat["id"].as_str().unwrap().to_string();
        let ctx = context(dir.path()).with_workspace_id("ws-harness");
        let ctx = ToolContext {
            chat_id: caller_id.clone(),
            ..ctx
        };

        for args in [
            json!({"title": ""}),
            json!({"directory": ""}),
            json!({"agent": 3}),
            json!({"model": ""}),
            json!({"prompt": null}),
        ] {
            let out = session_create(&ctx, &args).await;
            assert!(out.is_error, "{args}: {}", out.content);
            assert!(out.content.contains("Invalid arguments"), "{}", out.content);
        }

        let missing = session_create(&ctx, &json!({"directory": "no-such-dir"})).await;
        assert!(missing.is_error);
        let expected = crate::paths::resolve_lexical(dir.path(), "no-such-dir");
        assert_eq!(
            missing.content,
            format!(
                "Directory does not exist: {}",
                expected.to_string_lossy().replace('\\', "/")
            )
        );

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let new_dir = dir.path().join("new");
        std::fs::create_dir_all(&new_dir).unwrap();
        let hook = recording_hook(seen.clone(), move |_, _| {
            Ok(json!({"sessionID": "chat-new", "directory": "/out/dir"}))
        });
        let created = session_create_with_hook(
            &ctx,
            &json!({
                "title": "T",
                "agent": "developer",
                "model": "opencode/mock",
                "prompt": "hi",
            }),
            Some(hook),
        )
        .await;
        assert!(!created.is_error, "{}", created.content);
        assert_eq!(
            created.content,
            "Created session chat-new in /out/dir. Initial prompt delivered."
        );
        assert_eq!(
            created.metadata.clone().unwrap(),
            json!({"sessionID": "chat-new", "directory": "/out/dir"})
        );
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "create");
        let request = &calls[0].1;
        assert_eq!(request["callerSessionID"], caller_id);
        assert_eq!(
            request["directory"],
            crate::paths::resolve_lexical(dir.path(), ".")
                .to_string_lossy()
                .to_string()
        );
        assert_eq!(request["title"], "T");
        assert_eq!(request["agent"], "developer");
        assert_eq!(request["model"], "opencode/mock");
        assert_eq!(request["prompt"], "hi");

        let without_prompt = session_create_with_hook(
            &ctx,
            &json!({"directory": new_dir.to_string_lossy()}),
            Some(Arc::new(|_, _| {
                Box::pin(async { Ok(json!({"sessionID": "chat-2", "directory": "/d2"})) })
            })),
        )
        .await;
        assert!(!without_prompt.is_error, "{}", without_prompt.content);
        assert_eq!(without_prompt.content, "Created session chat-2 in /d2.");

        let explicit = session_create_with_hook(
            &ctx,
            &json!({}),
            Some(Arc::new(|_, _| {
                Box::pin(async {
                    Err::<Value, CrossSessionError>(CrossSessionError::Message(
                        "Agent nope can't run a session.".to_string(),
                    ))
                })
            })),
        )
        .await;
        assert!(explicit.is_error);
        assert_eq!(explicit.content, "Agent nope can't run a session.");

        let wrapped = session_create_with_hook(
            &ctx,
            &json!({}),
            Some(Arc::new(|_, _| {
                Box::pin(async {
                    Err::<Value, CrossSessionError>(CrossSessionError::Wrapped(
                        "store offline".to_string(),
                    ))
                })
            })),
        )
        .await;
        assert!(wrapped.is_error);
        assert_eq!(wrapped.content, "Unable to create session");
    }

    #[tokio::test]
    async fn session_prompt_maps_delivery_and_allows_subagent_targets() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let caller = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "caller",
                "model",
            )
            .await
            .unwrap();
        let caller_id = caller["id"].as_str().unwrap().to_string();
        let target = store
            .create_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "target",
                "model",
            )
            .await
            .unwrap();
        let target_id = target["id"].as_str().unwrap().to_string();
        let child = store
            .create_child_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "child",
                "model",
                &target_id,
            )
            .await
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        let ctx = context(dir.path()).with_workspace_id("ws-harness");
        let ctx = ToolContext {
            chat_id: caller_id.clone(),
            ..ctx
        };

        for args in [
            json!({"sessionID": "", "text": "hi"}),
            json!({"sessionID": target_id, "text": ""}),
            json!({"sessionID": target_id, "text": "hi", "queue": "yes"}),
        ] {
            let out = session_prompt(&ctx, &args).await;
            assert!(out.is_error, "{args}: {}", out.content);
            assert!(out.content.contains("Invalid arguments"), "{}", out.content);
        }

        let missing = session_prompt(&ctx, &json!({"sessionID": "nope", "text": "hi"})).await;
        assert!(missing.is_error);
        assert_eq!(missing.content, "Unable to prompt session nope");

        // No hook: local fallback error.
        let no_hook =
            session_prompt_with_hook(&ctx, &json!({"sessionID": child_id, "text": "hi"}), None)
                .await;
        assert!(no_hook.is_error);
        assert_eq!(
            no_hook.content,
            format!("Unable to prompt session {child_id}")
        );

        // Upstream removed the target-refusal checks: a subagent (or a
        // session above the caller) can be prompted.
        let seen_child = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook_child = recording_hook(seen_child.clone(), |_, _| Ok(json!({"delivered": true})));
        let subagent = session_prompt_with_hook(
            &ctx,
            &json!({"sessionID": child_id, "text": "hi"}),
            Some(hook_child),
        )
        .await;
        assert!(!subagent.is_error, "{}", subagent.content);
        assert_eq!(
            subagent.content,
            format!("Prompt delivered to session {child_id}.")
        );
        assert_eq!(seen_child.lock().unwrap()[0].1["sessionID"], child_id);

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook = recording_hook(seen.clone(), |_, _| Ok(json!({"delivered": true})));
        let steer = session_prompt_with_hook(
            &ctx,
            &json!({"sessionID": target_id, "text": "hello"}),
            Some(hook.clone()),
        )
        .await;
        assert!(!steer.is_error, "{}", steer.content);
        assert_eq!(
            steer.content,
            format!("Prompt delivered to session {target_id}.")
        );
        assert_eq!(steer.metadata.clone().unwrap(), json!({"delivered": true}));

        let queued = session_prompt_with_hook(
            &ctx,
            &json!({"sessionID": target_id, "text": "later", "queue": true}),
            Some(hook),
        )
        .await;
        assert!(!queued.is_error, "{}", queued.content);

        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "prompt");
        assert_eq!(calls[0].1["callerSessionID"], caller_id);
        assert_eq!(calls[0].1["sessionID"], target_id);
        assert_eq!(calls[0].1["text"], "hello");
        assert_eq!(calls[0].1["delivery"], "steer");
        assert_eq!(calls[0].1["metadata"], session_origin_metadata(&caller_id));
        assert_eq!(
            calls[0].1["metadata"]["sessionOrigin"]["sessionID"],
            caller_id
        );
        assert_eq!(calls[1].1["delivery"], "queue");

        let passthrough = session_prompt_with_hook(
            &ctx,
            &json!({"sessionID": target_id, "text": "hello"}),
            Some(Arc::new(|_, _| {
                Box::pin(async {
                    Err::<Value, CrossSessionError>(CrossSessionError::Message(
                        "blocked by policy".to_string(),
                    ))
                })
            })),
        )
        .await;
        assert_eq!(passthrough.content, "blocked by policy");

        let wrapped = session_prompt_with_hook(
            &ctx,
            &json!({"sessionID": target_id, "text": "hello"}),
            Some(Arc::new(|_, _| {
                Box::pin(async {
                    Err::<Value, CrossSessionError>(CrossSessionError::Wrapped(
                        "admission failed".to_string(),
                    ))
                })
            })),
        )
        .await;
        assert_eq!(
            wrapped.content,
            format!("Unable to prompt session {target_id}")
        );
    }

    #[tokio::test]
    async fn session_tools_refuse_subagent_depth_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let root = store
            .create_chat("ws-harness", &workspace, "root", "model")
            .await
            .unwrap();
        let root_id = root["id"].as_str().unwrap().to_string();
        let child = store
            .create_child_chat("ws-harness", &workspace, "child", "model", &root_id)
            .await
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        let nested = store
            .create_child_chat("ws-harness", &workspace, "nested", "model", &child_id)
            .await
            .unwrap();
        let nested_id = nested["id"].as_str().unwrap().to_string();
        let ctx = context(dir.path()).with_workspace_id("ws-harness");

        let nested_ctx = ToolContext {
            chat_id: nested_id.clone(),
            ..ctx.clone()
        };
        let refused = session_create(&nested_ctx, &json!({})).await;
        assert!(refused.is_error);
        assert_eq!(
            refused.content,
            "Subagent depth limit reached (2), so this session can't reach other sessions. Put the result in your final response instead."
        );
        let refused_prompt =
            session_prompt(&nested_ctx, &json!({"sessionID": root_id, "text": "hi"})).await;
        assert_eq!(
            refused_prompt.content,
            "Subagent depth limit reached (2), so this session can't reach other sessions. Put the result in your final response instead."
        );

        // Child at depth 1 may reach other sessions at the default limit...
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let allowed = session_create_with_hook(
            &ToolContext {
                chat_id: child_id.clone(),
                ..ctx.clone()
            },
            &json!({}),
            Some(recording_hook(seen, move |_, _| {
                Ok(json!({"sessionID": "s", "directory": workspace.clone()}))
            })),
        )
        .await;
        assert!(!allowed.is_error, "{}", allowed.content);

        // ...but the configured limit lowers the boundary.
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("opencode.jsonc"),
            r#"{"experimental": {"subagent_depth": 1}}"#,
        )
        .unwrap();
        let child_ctx = ToolContext {
            chat_id: child_id,
            ..ctx
        };
        let limited = session_create(&child_ctx, &json!({})).await;
        assert!(limited.is_error);
        assert_eq!(
            limited.content,
            "Subagent depth limit reached (1), so this session can't reach other sessions. Put the result in your final response instead."
        );
    }
}
