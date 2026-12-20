//! Durable multi-agent tools: spawn_agent, message_agent, wait_agent,
//! interrupt_agent, close_agent.
//!
//! `message_agent` merges queue-only messaging with follow-up turns:
//! `wake=true` triggers an idle agent, `wake=false` (default) only queues.
//! Stark's durable agent store and mailbox provide the execution substrate.
//! Developer subagents share the parent workspace instead of taking a
//! worktree copy.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stark_store::{AgentRecord, AgentStore};
use stark_tools::ToolOutcome;

use crate::{RunContext, agents_tools};

const MAX_CHILDREN: usize = 6;
const DEFAULT_WAIT_MS: u64 = 120_000;
const MAX_WAIT_MS: u64 = 3_600_000;

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn store(ctx: &RunContext) -> Result<AgentStore, String> {
    AgentStore::open(ctx.store.harness_root())
        .await
        .map_err(|error| error.to_string())
}

async fn current(ctx: &RunContext, store: &AgentStore) -> Result<AgentRecord, String> {
    agents_tools::current_agent(ctx, store).await
}

fn root_id(current: &AgentRecord) -> String {
    if let Some(rest) = current.path.strip_prefix("/root/") {
        return rest
            .split('/')
            .next()
            .filter(|value| !value.is_empty())
            .unwrap_or("root")
            .to_string();
    }
    let cleaned: String = current
        .chat_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .take(10)
        .collect();
    if cleaned.is_empty() {
        "root".to_string()
    } else {
        cleaned
    }
}

fn root_path(current: &AgentRecord) -> String {
    format!("/root/{}", root_id(current))
}

fn canonical_path(current: &AgentRecord, task_name: &str) -> String {
    format!("{}/{}", root_path(current), task_name)
}

fn same_tree(current: &AgentRecord, agent: &AgentRecord) -> bool {
    agent.path.starts_with(&root_path(current))
}

fn task_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
}

async fn children(store: &AgentStore, parent: &AgentRecord) -> Result<Vec<AgentRecord>, String> {
    store
        .list(Some(&parent.id))
        .await
        .map_err(|error| error.to_string())
}

async fn resolve_target(
    store: &AgentStore,
    current: &AgentRecord,
    raw: &str,
) -> Result<AgentRecord, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("target is required".to_string());
    }
    if let Some(agent) = store.get(raw).await.map_err(|error| error.to_string())? {
        if same_tree(current, &agent) {
            return Ok(agent);
        }
        return Err("agent is not in this task tree".to_string());
    }
    let all = store.list(None).await.map_err(|error| error.to_string())?;
    let canonical = if raw.starts_with('/') {
        raw.to_string()
    } else {
        format!("{}/{}", root_path(current), raw)
    };
    let mut found: Option<AgentRecord> = None;
    for agent in all {
        if agent.id == current.id {
            continue;
        }
        if (agent.path == canonical
            || agent.path == raw
            || agent.nickname == raw
            || agent.path.ends_with(&format!("/{raw}")))
            && same_tree(current, &agent)
        {
            found = Some(agent);
            break;
        }
    }
    found.ok_or_else(|| format!("unknown agent '{raw}'"))
}

async fn is_descendant_of(
    store: &AgentStore,
    agent: &AgentRecord,
    ancestor: &AgentRecord,
) -> Result<bool, String> {
    let mut cursor = agent.parent_id.clone();
    while let Some(parent_id) = cursor {
        if parent_id == ancestor.id {
            return Ok(true);
        }
        let Some(parent) = store
            .get(&parent_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        cursor = parent.parent_id;
    }
    Ok(false)
}

/// Upstream `SubagentDepth.reached` limit: `experimental.subagent_depth`
/// from the highest-priority config document, default 2. `current.depth`
/// is the parent-chain length, equivalent to upstream's ancestor walk.
pub(crate) fn subagent_depth_limit(ctx: &RunContext) -> i64 {
    let entries =
        stark_config::document::load_documents(ctx.store.harness_root(), Some(&ctx.workspace));
    stark_config::document::experimental_i64(&entries, "subagent_depth")
        .filter(|depth| *depth >= 0)
        .unwrap_or(2)
}

async fn spawn_agent(ctx: &RunContext, args: &Value) -> Result<String, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let depth_limit = subagent_depth_limit(ctx);
    if current.depth >= depth_limit {
        return Err(format!(
            "agent() cannot start agents this deep (limit {depth_limit}). Increase \"experimental.subagent_depth\" to allow nested agents."
        ));
    }
    let task_name = args
        .get("task_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| "spawn_agent requires task_name".to_string())?;
    if !task_name_ok(task_name) {
        return Err(
            "task_name must use lowercase letters, digits, and underscores (max 64)".to_string(),
        );
    }
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .ok_or_else(|| "spawn_agent requires message".to_string())?;
    let open = children(&store, &current)
        .await?
        .into_iter()
        .filter(|agent| agent.status != "closed")
        .count();
    if open >= MAX_CHILDREN {
        return Err(format!(
            "agent limit reached: {open} open children (max {MAX_CHILDREN})"
        ));
    }
    if args
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Err(
            "reasoning_effort is configured per agent in Agents & providers, not per spawn"
                .to_string(),
        );
    }
    if let Some(config) = &ctx.config
        && !config.can_spawn
    {
        return Err("this agent is not allowed to spawn child agents".to_string());
    }
    let registry = crate::AgentRegistry::open(ctx.store.harness_root());
    let requested_type = args
        .get("agent_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("developer");
    let spec = registry
        .get(requested_type)
        .cloned()
        .or_else(|| {
            registry
                .list()
                .iter()
                .find(|agent| agent.display.eq_ignore_ascii_case(requested_type))
                .cloned()
        })
        .ok_or_else(|| format!("subagent type '{requested_type}' is not configured"))?;
    let path = canonical_path(&current, task_name);
    if store
        .list(None)
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .any(|agent| agent.path == path)
    {
        return Err(format!(
            "task_name '{task_name}' already exists under this agent"
        ));
    }
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(&ctx.model)
        .to_string();
    let fork_turns = args
        .get("fork_turns")
        .and_then(Value::as_str)
        .unwrap_or("all");
    if !matches!(fork_turns, "all" | "none") {
        return Err("fork_turns must be `all` or `none`".to_string());
    }
    let workspace_path = ctx.workspace.to_string_lossy().to_string();
    let chat = ctx
        .store
        .create_child_chat(
            &ctx.workspace_id,
            &workspace_path,
            task_name,
            &model,
            &ctx.chat_id,
        )
        .await
        .map_err(|error| error.to_string())?;
    let chat_id = chat["id"].as_str().unwrap_or("").to_string();
    // Codex parity: the child transcript starts clean. A full-history fork
    // is inline context inside the single spawn message, never 40 persisted
    // parent rows that make every chat look mixed.
    let body = if fork_turns == "all" {
        let history = ctx
            .store
            .history(&ctx.chat_id, 20)
            .await
            .map_err(|error| error.to_string())?;
        let mut context = String::new();
        for message in history {
            if message.role != "user" && message.role != "assistant" {
                continue;
            }
            if context.len() > 6_000 {
                break;
            }
            context.push_str(&format!("{}: {}\n", message.role, message.content));
        }
        if context.trim().is_empty() {
            message.to_string()
        } else {
            format!(
                "Parent context (fork_turns=all, not a new task):\n{}\n---\nTask:\n{}",
                context.trim(),
                message
            )
        }
    } else {
        message.to_string()
    };
    let agent = store
        .create_agent(
            "subagent",
            &path,
            Some(&current.id),
            &chat_id,
            &ctx.workspace_id,
            &spec.key,
            &spec.display,
            task_name,
            &model,
            current.depth + 1,
        )
        .await
        .map_err(|error| error.to_string())?;
    // `spawn_agent` children run in the parent's workspace, not a fresh
    // worktree. Use the target's root access, capped by the parent's access so
    // a read-only parent can never create a writing child.
    let mut access = crate::agent_access_for(&spec, 0, false);
    if ctx.file_access.is_read_only() {
        access = crate::FileAccess::Read;
    }
    let _ = store.set_access(&agent.id, access.as_str()).await;
    store
        .enqueue(
            Some(&current.id),
            &agent.id,
            "spawn",
            &body,
            "trigger",
            json!({
                "task_name": task_name,
                "task_path": path,
                "fork_turns": fork_turns,
                "created_at": now(),
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    store
        .wake(&agent.id)
        .await
        .map_err(|error| error.to_string())?;
    // Mirror into the generic job registry as a subagent job (upstream
    // durable subagent jobs). Code Mode children (cmagent_*) are not
    // jobs upstream — their waits are durable calls, not job rows.
    if !task_name.starts_with("cmagent_") {
        let mut info = stark_tools::job_registry::JobInfo::new(
            agent.id.clone(),
            stark_tools::job_registry::JobKind::Subagent,
            ctx.chat_id.clone(),
        );
        info.child_session_id = Some(agent.chat_id.clone());
        info.agent = Some(spec.key.clone());
        let line = message.trim().split('\n').next().unwrap_or("");
        info.description = Some(if line.chars().count() > 60 {
            format!("{}…", line.chars().take(59).collect::<String>())
        } else {
            line.to_string()
        });
        stark_tools::job_registry::JobRegistry::for_root(ctx.store.harness_root()).register(info);
    }
    Ok(json!({"task_name": task_name, "nickname": task_name}).to_string())
}

async fn message_agent(ctx: &RunContext, args: &Value) -> Result<String, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| "message_agent requires target".to_string())?;
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .ok_or_else(|| "message_agent requires message".to_string())?;
    let wake = args.get("wake").and_then(Value::as_bool).unwrap_or(false);
    let target = resolve_target(&store, &current, target).await?;
    if matches!(target.status.as_str(), "closed") {
        return Err(format!("agent {} is closed", target.path));
    }
    let id = store
        .enqueue(
            Some(&current.id),
            &target.id,
            if wake { "followup" } else { "message" },
            message,
            if wake { "trigger" } else { "queue" },
            json!({"task_path": target.path}),
        )
        .await
        .map_err(|error| error.to_string())?;
    if wake {
        store
            .wake(&target.id)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(json!({"submission_id": id}).to_string())
}

async fn wait_agent(ctx: &RunContext, args: &Value) -> Result<String, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let timeout_ms = args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_WAIT_MS)
        .clamp(10_000, MAX_WAIT_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let all = store.list(None).await.map_err(|error| error.to_string())?;
        let agents: Vec<AgentRecord> = all
            .into_iter()
            .filter(|agent| agent.id != current.id && same_tree(&current, agent))
            .collect();
        let completed: Vec<&AgentRecord> = agents
            .iter()
            .filter(|agent| {
                matches!(
                    agent.status.as_str(),
                    "completed" | "failed" | "cancelled" | "interrupted" | "closed"
                )
            })
            .collect();
        let mailbox = store
            .messages(&current.id)
            .await
            .map_err(|error| error.to_string())?;
        if !completed.is_empty() || !mailbox.is_empty() {
            let summary = if !mailbox.is_empty() {
                format!(
                    "{} mailbox update(s); {} child agent(s) in a final status",
                    mailbox.len(),
                    completed.len()
                )
            } else {
                completed
                    .iter()
                    .map(|agent| format!("{}: {}", agent.path, agent.status))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return Ok(json!({"message": summary, "timed_out": false}).to_string());
        }
        if Instant::now() >= deadline {
            return Ok(json!({
                "message": format!("No mailbox update within {timeout_ms}ms"),
                "timed_out": true
            })
            .to_string());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn interrupt_agent(ctx: &RunContext, args: &Value) -> Result<String, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| "interrupt_agent requires target".to_string())?;
    let target = resolve_target(&store, &current, target).await?;
    if !is_descendant_of(&store, &target, &current).await? {
        return Err("can only interrupt a child agent".to_string());
    }
    let previous = target.status.clone();
    crate::cancel_agent_run(&target.id);
    let _ = store.set_status(&target.id, "interrupted", false).await;
    Ok(json!({"previous_status": previous}).to_string())
}

async fn close_tree(
    ctx: &RunContext,
    store: &AgentStore,
    agent: &AgentRecord,
) -> Result<(), String> {
    for child in store
        .list(Some(&agent.id))
        .await
        .map_err(|error| error.to_string())?
    {
        Box::pin(close_tree(ctx, store, &child)).await?;
    }
    crate::cancel_agent_run(&agent.id);
    stop_chat_work(ctx, &agent.chat_id).await;
    store
        .set_status(&agent.id, "closed", false)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn close_agent(ctx: &RunContext, args: &Value) -> Result<String, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| "close_agent requires target".to_string())?;
    let target = resolve_target(&store, &current, target).await?;
    if !is_descendant_of(&store, &target, &current).await? {
        return Err("can only close a child agent".to_string());
    }
    let previous = target.status.clone();
    close_tree(ctx, &store, &target).await?;
    Ok(json!({"previous_status": previous}).to_string())
}

/// Code Mode agents host implementation (`agent()`/`agent.start()`/`llm()`),
/// wired as the `codemode_agents_hook` on the run's tool context. Upstream
/// `CodeModeAgents.Implementation` runs screened subagent sessions and
/// single model calls; here they ride the same spawn/message/wait machinery
/// as the multi-agent tools. A `LIMIT:` error prefix marks a usage/rate
/// limit for the worker-side gate.
///
/// The durable `agent()` flow mirrors upstream `codemode-agents.ts`: the
/// child carries a `codemodeAgent` marker (sidecar file keyed by chat,
/// since Stark agent chats have no session-metadata column), schema
/// children return through the `structured_output` tool, and the worker's
/// wait loop re-reads recorded outputs from the child rollout.
///
/// DIVERGES FROM vendor/opencode (packages/core/src/tool/plugin/codemode-agents.ts):
/// - Spawn depth honors `experimental.subagent_depth` (default 2,
///   upstream `SubagentDepth.reached` ancestor walk ≡ Stark
///   `AgentRecord.depth`). Upstream's `mode: "primary"` rejection and
///   per-agent `subagent` permission assert are not ported: Stark
///   agents are tier-based (all eight built-ins may be delegated to)
///   and the parent agent's `can_spawn` gate applies instead.
/// - `model` overrides are parsed but the run's configured provider/model
///   serves the call (Stark has one active provider per run context).
/// - `agent.start()` workers get one acknowledgement turn at spawn (Stark
///   spawn always prompts); the worker treats that ack as no-turn via
///   `agent_history.onlyAck`.
/// - A resumed `agent()` wait's background rounds are trimmed to waiting
///   for the child to settle with no Code Mode jobs of its own running;
///   upstream additionally polls synthetic codemode notices and resumes
///   the child through them.
/// - `structured_output` executes are early-validated here with a JSON
///   Schema subset checker (issue wording differs from upstream's Effect
///   formatter; `patternProperties` unenforced). The authoritative check
///   is upstream's Effect codec in the worker's wait scan.
/// - The child marker is a sidecar file keyed by chat id, not session
///   metadata (Stark agent chats have no metadata column).
pub(crate) async fn codemode_agents_call(
    ctx: &RunContext,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    let input = args
        .as_array()
        .and_then(|items| items.first())
        .cloned()
        .unwrap_or(Value::Null);
    match name {
        "agent_start" => {
            let child = spawn_codemode_child(ctx, &input, None).await?;
            Ok(json!({"childSessionID": child.chat_id}))
        }
        "agent_resume" => agent_resume(ctx, &input).await,
        "agent_history" => agent_history(ctx, &input).await,
        "agent_recorded" => Ok(recorded_outputs(ctx, &input)),
        "agent_prompt" => {
            let chat_id = child_chat_id(&input);
            let text = args
                .as_array()
                .and_then(|items| items.get(1))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            agent_prompt_text(ctx, &chat_id, &text).await?;
            Ok(Value::Null)
        }
        "agent_close" | "agent_cancel" => {
            let chat_id = child_chat_id(&input);
            close_by_chat(ctx, &chat_id).await;
            Ok(Value::Null)
        }
        "agent_worker_start" => {
            let child = spawn_codemode_child(ctx, &input, Some("worker")).await?;
            Ok(json!({"id": child.chat_id}))
        }
        "agent_worker_set_output" => {
            let chat_id = args
                .as_array()
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let output = args.as_array().and_then(|items| items.get(1)).cloned();
            set_worker_output(ctx, &chat_id, output.as_ref());
            Ok(Value::Null)
        }
        "agent_worker_ask" => {
            // Legacy combined ask (prompt + drain): kept for ad-hoc peers;
            // the worker's ask loop uses prompt/drain primitives instead.
            let chat_id = args
                .as_array()
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let message = args
                .as_array()
                .and_then(|items| items.get(1))
                .and_then(|body| body.get("message"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let text = ask_agent_text(ctx, &chat_id, &message).await?;
            Ok(Value::String(text))
        }
        "agent_worker_jobs" => {
            let chat_id = args
                .as_array()
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Ok(codemode_worker_jobs(ctx, &chat_id).await)
        }
        "agent_worker_stop" => {
            let chat_id = args
                .as_array()
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let store = store(ctx).await?;
            if let Some(agent) = store.by_chat(&chat_id).await.map_err(|e| e.to_string())? {
                let _ = interrupt_agent(ctx, &json!({"target": agent.id})).await;
            }
            Ok(Value::Null)
        }
        "agent_worker_close" => {
            let chat_id = args
                .as_array()
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            mark_worker_closed(ctx, &chat_id);
            close_by_chat(ctx, &chat_id).await;
            Ok(Value::Null)
        }
        "llm_call" => llm_call(ctx, &input).await,
        other => Err(format!("unknown Code Mode agents host function: {other}")),
    }
}

fn schema_suffix(schema: Option<&Value>) -> String {
    match schema {
        Some(schema) => format!(
            "\n\nReturn ONLY a JSON value matching this JSON Schema:\n{}\nNo prose, no code fence, nothing else.",
            serde_json::to_string(schema).unwrap_or_default()
        ),
        None => String::new(),
    }
}

/// The spawn acknowledgement a worker child gets before its first ask
/// (Stark spawn always prompts; upstream workers start silent).
const WORKER_ACK_MESSAGE: &str = "You are a Code Mode worker session. Acknowledge briefly in one short message, then wait for instructions.";

/// Upstream `frame()` (codemode-agents.ts): the task prompt a script's
/// `agent()` child wakes with. The worker recomputes the same text to
/// count attempts in the child's history.
fn frame_prompt(prompt: &str, structured: bool, join: bool) -> String {
    let tail = if structured {
        "- When you are done, call the `structured_output` tool once with your result. Its input schema is the shape the script needs; your turn ends as soon as it is accepted. Do not put the result in a text reply."
    } else {
        "- End with the result itself as your final message: no greetings, confirmations or summary of what you did. If asked for JSON, reply with only the JSON, with no code fence."
    };
    let background = if join {
        ""
    } else {
        "\n- If a background script or shell command is running and your answer depends on it, wait for it before finishing instead of ending your turn early. Anything still running when the worker closes is stopped."
    };
    format!(
        "You are a subagent started by a Code Mode script. The script reads your response as data as soon as you stop; no person reads it.\n- Do the task below, and only that task.{background}\n{tail}\n\nTask:\n{prompt}"
    )
}

fn marker_path(harness_root: &std::path::Path, chat_id: &str) -> std::path::PathBuf {
    let safe: String = chat_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    harness_root
        .join(".deep_agents")
        .join("codemode")
        .join("markers")
        .join(format!("{safe}.json"))
}

/// Upstream `sessionMarker`: the marker is only valid for its own child
/// and when `structured` is a boolean. Stark keeps markers in sidecar
/// files keyed by chat id instead of session metadata.
/// Whether a chat carries a valid Code Mode agent marker
/// (upstream `CodeModeAgents.sessionMarker` presence). The boot
/// restart sweep leaves such sessions to the Code Mode restart
/// path, mirroring upstream's dead-worker classification.
pub fn has_codemode_marker(harness_root: &std::path::Path, chat_id: &str) -> bool {
    read_marker(harness_root, chat_id).is_some()
}

fn read_marker(harness_root: &std::path::Path, chat_id: &str) -> Option<Value> {
    let raw = std::fs::read_to_string(marker_path(harness_root, chat_id)).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let object = value.as_object()?;
    if object.get("childID").and_then(Value::as_str) != Some(chat_id)
        || !object.get("structured").is_some_and(Value::is_boolean)
    {
        return None;
    }
    Some(value)
}

fn write_marker(harness_root: &std::path::Path, chat_id: &str, marker: &Value) {
    let path = marker_path(harness_root, chat_id);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, serde_json::to_string(marker).unwrap_or_default());
}

fn update_marker(
    harness_root: &std::path::Path,
    chat_id: &str,
    f: impl FnOnce(&mut serde_json::Map<String, Value>),
) {
    let mut value = read_marker(harness_root, chat_id)
        .unwrap_or_else(|| json!({"childID": chat_id, "structured": false, "kind": "worker"}));
    if let Some(object) = value.as_object_mut() {
        f(object);
    }
    write_marker(harness_root, chat_id, &value);
}

fn mark_worker_closed(ctx: &RunContext, chat_id: &str) {
    update_marker(ctx.store.harness_root(), chat_id, |object| {
        object.insert("closed".to_string(), Value::Bool(true));
    });
}

fn set_worker_output(ctx: &RunContext, chat_id: &str, output: Option<&Value>) {
    update_marker(ctx.store.harness_root(), chat_id, |object| match output {
        Some(output) if output.is_object() => {
            object.insert("structured".to_string(), Value::Bool(true));
            if let Some(schema) = output.get("json") {
                object.insert("schema".to_string(), schema.clone());
            }
            object.insert(
                "wrapped".to_string(),
                Value::Bool(
                    output
                        .get("wrapped")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
            );
        }
        _ => {
            object.insert("structured".to_string(), Value::Bool(false));
            object.remove("schema");
            object.remove("wrapped");
        }
    });
}

/// The `structured_output` tool spec for a run whose session is a
/// structured Code Mode child (upstream context hook: the tool exists
/// only there, shaped by the child's own schema). `None` otherwise.
pub fn structured_output_spec(harness_root: &std::path::Path, chat_id: &str) -> Option<Value> {
    let marker = read_marker(harness_root, chat_id)?;
    if marker.get("structured").and_then(Value::as_bool) != Some(true)
        || marker.get("closed").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let schema = marker.get("schema")?.clone();
    Some(json!({
        "type": "function",
        "function": {
            "name": "structured_output",
            "description": "Return your final result to the script that started you. Call it once when your work is done; your turn ends immediately once the result is accepted.",
            "parameters": schema,
        }
    }))
}

fn child_chat_id(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    value
        .get("childSessionID")
        .or_else(|| value.get("id"))
        .or_else(|| value.get("childID"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

async fn close_by_chat(ctx: &RunContext, chat_id: &str) {
    if let Ok(store) = store(ctx).await
        && let Ok(Some(agent)) = store.by_chat(chat_id).await
    {
        let _ = close_agent(ctx, &json!({"target": agent.id})).await;
    }
}

async fn agent_prompt_text(ctx: &RunContext, chat_id: &str, text: &str) -> Result<(), String> {
    let store = store(ctx).await?;
    let agent = store
        .by_chat(chat_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("unknown Code Mode child session {chat_id}"))?;
    message_agent(
        ctx,
        &json!({"target": agent.id, "message": text, "wake": true}),
    )
    .await
    .map(|_| ())
}

/// Upstream `sessions.resume` + last-assistant read: waits for the
/// child's current turn to settle (and its own Code Mode jobs to drain),
/// then reports the final text or the turn's error.
async fn agent_resume(ctx: &RunContext, input: &Value) -> Result<Value, String> {
    let chat_id = child_chat_id(input);
    let store = store(ctx).await?;
    let agent = store
        .by_chat(&chat_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("unknown Code Mode child session {chat_id}"))?;
    let join = crate::subagent_join_enabled();
    let fresh = loop {
        let Some(current) = store
            .get(&agent.id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Err(format!("unknown agent {}", agent.id));
        };
        let mut settled = is_terminal(&current.status);
        if settled {
            if join {
                settled = !crate::child_run_active(&chat_id)
                    && !subtree_has_join_work(ctx, &store, &chat_id).await;
            } else {
                let jobs = codemode_worker_jobs(ctx, &chat_id).await;
                settled = jobs.as_array().is_none_or(|jobs| jobs.is_empty());
            }
        }
        if settled {
            break current;
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err("cancelled by the user".to_string()),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    };
    let text = agent_final_text(ctx, &fresh).await?;
    if fresh.status == "failed" {
        let message = if !fresh.result.trim().is_empty() {
            fresh.result.clone()
        } else if !text.trim().is_empty() {
            text.clone()
        } else {
            "agent failed".to_string()
        };
        return Ok(json!({
            "text": text,
            "error": {"message": message, "type": "failed"},
        }));
    }
    Ok(json!({"text": text}))
}

async fn agent_history(ctx: &RunContext, input: &Value) -> Result<Value, String> {
    let chat_id = child_chat_id(input);
    let history = ctx
        .store
        .history(&chat_id, 100_000)
        .await
        .map_err(|error| error.to_string())?;
    let user_texts: Vec<String> = history
        .iter()
        .filter(|message| message.role == "user")
        .map(|message| message.content.clone())
        .collect();
    let only_ack =
        !user_texts.is_empty() && user_texts.iter().all(|text| text == WORKER_ACK_MESSAGE);
    Ok(json!({
        "userTexts": user_texts,
        "onlyAck": only_ack,
        "join": crate::subagent_join_enabled(),
    }))
}

/// Upstream `recordedOutput`: completed `structured_output` call inputs,
/// newest first. Completion is a non-error `function_call_output` for the
/// same call id in the child's rollout.
fn recorded_outputs(ctx: &RunContext, input: &Value) -> Value {
    use stark_store::rollout::{ResponseItemPayload, RolloutItem, find_rollout, read_rollout};
    let chat_id = child_chat_id(input);
    let Some(path) = find_rollout(ctx.store.harness_root(), &chat_id) else {
        return json!([]);
    };
    let lines = read_rollout(&path);
    let mut completed = std::collections::HashSet::new();
    for line in &lines {
        if let RolloutItem::ResponseItem {
            payload:
                ResponseItemPayload::FunctionCallOutput {
                    call_id, is_error, ..
                },
            ..
        } = &line.item
            && !*is_error
        {
            completed.insert(call_id.clone());
        }
    }
    let mut inputs: Vec<Value> = Vec::new();
    for line in &lines {
        if let RolloutItem::ResponseItem {
            payload:
                ResponseItemPayload::FunctionCall {
                    call_id,
                    name,
                    arguments,
                    ..
                },
            ..
        } = &line.item
            && name == "structured_output"
            && completed.contains(call_id)
            && let Ok(value) = serde_json::from_str::<Value>(arguments)
        {
            inputs.push(value);
        }
    }
    inputs.reverse();
    Value::Array(inputs)
}

/// The `structured_output` tool (upstream codemode-agents plugin
/// registration): only a structured Code Mode child of this session may
/// call it, and the input is checked against the child's schema before
/// the turn ends.
pub async fn structured_output(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let marker = read_marker(ctx.store.harness_root(), &ctx.chat_id)
        .filter(|marker| marker.get("structured").and_then(Value::as_bool) == Some(true))
        .filter(|marker| marker.get("closed").and_then(Value::as_bool) != Some(true));
    let Some(schema) = marker.and_then(|marker| marker.get("schema").cloned()) else {
        return ToolOutcome::err(
            "structured_output only works in an agent started by a Code Mode script with a schema.",
        );
    };
    let mut issues = Vec::new();
    validate_schema(&schema, args, &schema, "", &mut issues, 0);
    if issues.is_empty() {
        return ToolOutcome::ok("Result recorded and returned to the script.");
    }
    let mut lines: Vec<String> = issues
        .iter()
        .take(8)
        .map(|(path, message)| {
            format!(
                "- {}: {}",
                if path.is_empty() { "root" } else { path },
                message
            )
        })
        .collect();
    if issues.len() > 8 {
        lines.push(format!("- ...and {} more", issues.len() - 8));
    }
    ToolOutcome::err(format!(
        "The result does not match the required schema:\n{}\n\nCall structured_output again with a corrected result.",
        lines.join("\n")
    ))
}

fn schema_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn resolve_ref(root: &Value, reference: &str) -> Option<Value> {
    let mut current = root.clone();
    for part in reference.strip_prefix("#/")?.split('/') {
        let key = part.replace("~1", "/").replace("~0", "~");
        current = match &current {
            Value::Object(object) => object.get(&key)?.clone(),
            Value::Array(items) => items.get(key.parse::<usize>().ok()?)?.clone(),
            _ => return None,
        };
    }
    Some(current)
}

fn join_path(path: &str, key: &str) -> String {
    if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("{path}[{key}]")
    } else if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// Early schema validation for `structured_output` (see the divergence
/// note on `codemode_agents_call`): JSON Schema subset — types, const/
/// enum, string/number/array bounds, object required/properties/
/// additionalProperties, combinators, `$ref`. `patternProperties` and
/// format assertions are not enforced; the worker's upstream codec
/// check at wait time is authoritative.
fn validate_schema(
    schema: &Value,
    value: &Value,
    root: &Value,
    path: &str,
    issues: &mut Vec<(String, String)>,
    depth: usize,
) {
    if depth > 64 {
        return;
    }
    let Some(schema) = schema.as_object() else {
        return;
    };
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_ref(root, reference)
    {
        validate_schema(&target, value, root, path, issues, depth + 1);
        return;
    }
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty() {
        let matches = |kind: &str| match kind {
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "number" => value.is_number(),
            other => schema_type_name(value) == other,
        };
        if !types.iter().any(|kind| matches(kind)) {
            issues.push((
                path.to_string(),
                format!(
                    "expected {}, got {}",
                    types.join(" or "),
                    schema_type_name(value)
                ),
            ));
            return;
        }
    }
    if let Some(constant) = schema.get("const")
        && value != constant
    {
        issues.push((path.to_string(), format!("expected {constant}")));
    }
    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.iter().any(|item| item == value)
    {
        issues.push((
            path.to_string(),
            "value is not one of the allowed values".to_string(),
        ));
    }
    if let Value::String(text) = value {
        let length = text.chars().count() as i64;
        if let Some(minimum) = schema.get("minLength").and_then(Value::as_i64)
            && length < minimum
        {
            issues.push((
                path.to_string(),
                format!("string is shorter than {minimum} characters"),
            ));
        }
        if let Some(maximum) = schema.get("maxLength").and_then(Value::as_i64)
            && length > maximum
        {
            issues.push((
                path.to_string(),
                format!("string is longer than {maximum} characters"),
            ));
        }
    }
    if let Some(number) = value.as_f64() {
        let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
        if let Some(minimum) = bound("minimum") {
            let exclusive = schema.get("exclusiveMinimum").and_then(Value::as_bool) == Some(true);
            if (exclusive && number <= minimum) || (!exclusive && number < minimum) {
                issues.push((path.to_string(), format!("number is less than {minimum}")));
            }
        }
        if let Some(maximum) = bound("maximum") {
            let exclusive = schema.get("exclusiveMaximum").and_then(Value::as_bool) == Some(true);
            if (exclusive && number >= maximum) || (!exclusive && number > maximum) {
                issues.push((
                    path.to_string(),
                    format!("number is greater than {maximum}"),
                ));
            }
        }
        if let Some(minimum) = bound("exclusiveMinimum")
            && schema.get("exclusiveMinimum").is_some_and(Value::is_number)
            && number <= minimum
        {
            issues.push((
                path.to_string(),
                format!("number is not greater than {minimum}"),
            ));
        }
        if let Some(maximum) = bound("exclusiveMaximum")
            && schema.get("exclusiveMaximum").is_some_and(Value::is_number)
            && number >= maximum
        {
            issues.push((
                path.to_string(),
                format!("number is not less than {maximum}"),
            ));
        }
    }
    if let Value::Array(items) = value {
        if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64)
            && (items.len() as u64) < minimum
        {
            issues.push((
                path.to_string(),
                format!("array has fewer than {minimum} items"),
            ));
        }
        if let Some(maximum) = schema.get("maxItems").and_then(Value::as_u64)
            && (items.len() as u64) > maximum
        {
            issues.push((
                path.to_string(),
                format!("array has more than {maximum} items"),
            ));
        }
        if let Some(item_schema) = schema.get("items")
            && item_schema.as_bool() != Some(false)
        {
            for (index, item) in items.iter().enumerate() {
                let item_path = format!("{path}[{index}]");
                validate_schema(item_schema, item, root, &item_path, issues, depth + 1);
            }
        }
    }
    if let Value::Object(object) = value {
        let properties = schema.get("properties").and_then(Value::as_object);
        if let Some(Value::Array(required)) = schema.get("required") {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    issues.push((
                        join_path(path, key),
                        "missing required property".to_string(),
                    ));
                }
            }
        }
        if let Some(properties) = properties {
            for (key, subschema) in properties {
                if let Some(entry) = object.get(key) {
                    validate_schema(
                        subschema,
                        entry,
                        root,
                        &join_path(path, key),
                        issues,
                        depth + 1,
                    );
                }
            }
        }
        match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => {
                for key in object.keys() {
                    if properties.is_none_or(|properties| !properties.contains_key(key)) {
                        issues.push((join_path(path, key), "unexpected property".to_string()));
                    }
                }
            }
            Some(additional @ Value::Object(_)) => {
                for (key, entry) in object {
                    if properties.is_none_or(|properties| !properties.contains_key(key)) {
                        validate_schema(
                            additional,
                            entry,
                            root,
                            &join_path(path, key),
                            issues,
                            depth + 1,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(Value::Array(subs)) = schema.get("allOf") {
        for sub in subs {
            validate_schema(sub, value, root, path, issues, depth + 1);
        }
    }
    if let Some(Value::Array(subs)) = schema.get("anyOf")
        && !subs.iter().any(|sub| {
            let mut probe_issues = Vec::new();
            validate_schema(sub, value, root, path, &mut probe_issues, depth + 1);
            probe_issues.is_empty()
        })
    {
        issues.push((
            path.to_string(),
            "does not match any of the allowed schemas".to_string(),
        ));
    }
    if let Some(Value::Array(subs)) = schema.get("oneOf") {
        let count = subs
            .iter()
            .filter(|sub| {
                let mut probe_issues = Vec::new();
                validate_schema(sub, value, root, path, &mut probe_issues, depth + 1);
                probe_issues.is_empty()
            })
            .count();
        if count != 1 {
            issues.push((
                path.to_string(),
                "does not match exactly one schema".to_string(),
            ));
        }
    }
    if let Some(sub) = schema.get("not") {
        let mut probe_issues = Vec::new();
        validate_schema(sub, value, root, path, &mut probe_issues, depth + 1);
        if probe_issues.is_empty() {
            issues.push((path.to_string(), "matches a forbidden schema".to_string()));
        }
    }
}

async fn spawn_codemode_child(
    ctx: &RunContext,
    input: &Value,
    worker: Option<&str>,
) -> Result<AgentRecord, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let task_name = format!(
        "cmagent_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    );
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // Upstream `Output` travels as {json, wrapped}; a bare `schema` is the
    // script's schema (unwrapped) from older peers.
    let (schema_json, wrapped, structured) = match (input.get("output"), input.get("schema")) {
        (Some(output), _) if output.is_object() => (
            output.get("json").cloned(),
            output
                .get("wrapped")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            true,
        ),
        (_, Some(schema)) => (Some(schema.clone()), false, true),
        _ => (None, false, false),
    };
    let message = if worker.is_some() {
        WORKER_ACK_MESSAGE.to_string()
    } else {
        frame_prompt(&prompt, structured, crate::subagent_join_enabled())
    };
    let agent_type = input
        .get("agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("general");
    let mut args = json!({
        "task_name": task_name,
        "message": message,
        "agent_type": agent_type,
        "fork_turns": "none",
    });
    if let Some(model) = input.get("model").and_then(Value::as_str)
        && !model.is_empty()
    {
        args["model"] = Value::String(split_model(model).0);
    }
    spawn_agent(ctx, &args).await?;
    let agents = store.list(None).await.map_err(|error| error.to_string())?;
    let child = agents
        .into_iter()
        .filter(|agent| agent.parent_id.as_deref() == Some(current.id.as_str()))
        .filter(|agent| agent.nickname == task_name || agent.path.ends_with(&task_name))
        .max_by_key(|agent| agent.created_at.clone())
        .ok_or_else(|| "Code Mode child session was not created".to_string())?;
    let mut marker = json!({
        "childID": child.chat_id,
        "structured": if worker.is_some() { false } else { structured },
    });
    if worker.is_some() {
        marker["kind"] = json!("worker");
    } else {
        marker["kind"] = json!("agent");
        if let Some(run_id) = input.get("runID").and_then(Value::as_str) {
            marker["runID"] = json!(run_id);
        }
        if structured {
            if let Some(schema) = &schema_json {
                marker["schema"] = schema.clone();
            }
            marker["wrapped"] = json!(wrapped);
        }
    }
    write_marker(ctx.store.harness_root(), &child.chat_id, &marker);
    Ok(child)
}

/// Stark model refs are `provider/model#variant` upstream-style; the run's
/// provider serves every llm() call, so only the bare model id survives
/// (used for spawn_agent's model arg, which resolves against the registry).
fn split_model(model: &str) -> (String, Option<String>) {
    let (head, variant) = match model.split_once('#') {
        Some((head, variant)) => (head, Some(variant.to_string())),
        None => (model, None),
    };
    let bare = head.rsplit('/').next().unwrap_or(head);
    (bare.to_string(), variant)
}

fn is_terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "closed"
    )
}

async fn agent_final_text(ctx: &RunContext, agent: &AgentRecord) -> Result<String, String> {
    if !agent.result.trim().is_empty() {
        return Ok(agent.result.clone());
    }
    let history = ctx
        .store
        .history(&agent.chat_id, 20)
        .await
        .map_err(|error| error.to_string())?;
    for message in history.iter().rev() {
        if message.role == "assistant" && !message.content.trim().is_empty() {
            return Ok(message.content.clone());
        }
    }
    Ok(String::new())
}

async fn ask_agent_text(ctx: &RunContext, chat_id: &str, message: &str) -> Result<String, String> {
    let store = store(ctx).await?;
    let agent = store
        .by_chat(chat_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("unknown Code Mode worker session {chat_id}"))?;
    let before = (agent.result.clone(), agent.updated_at.clone());
    message_agent(
        ctx,
        &json!({"target": agent.id, "message": message, "wake": true}),
    )
    .await?;
    loop {
        let Some(fresh) = store
            .get(&agent.id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Err(format!("unknown agent {}", agent.id));
        };
        let changed = fresh.result != before.0 || fresh.updated_at != before.1;
        if is_terminal(&fresh.status)
            && changed
            && (!crate::subagent_join_enabled()
                || (!crate::child_run_active(chat_id)
                    && !subtree_has_join_work(ctx, &store, chat_id).await))
        {
            return agent_final_text(ctx, &fresh).await;
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err("cancelled by the user".to_string()),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

async fn chat_subtree(ctx: &RunContext, root_chat: &str) -> Vec<String> {
    use std::collections::{HashSet, VecDeque};
    let rows = ctx.store.all_chats().await;
    let mut queue = VecDeque::from([root_chat.to_string()]);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    while let Some(current) = queue.pop_front() {
        if !seen.insert(current.clone()) {
            continue;
        }
        out.push(current.clone());
        for row in &rows {
            let id = row.get("id").and_then(Value::as_str).unwrap_or("");
            let parent = row
                .get("parentChatId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if parent == current && !id.is_empty() && !seen.contains(id) {
                queue.push_back(id.to_string());
            }
        }
        if seen.len() > 10_000 {
            break;
        }
    }
    out
}

fn shell_record_persistent(record: &stark_store::ShellRecord) -> bool {
    record
        .metadata
        .get("persistent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Non-persistent background work owned by a session or its descendants:
/// running shells (skipping persistent shells), running Code Mode scripts,
/// active descendant agents and pending promotable inbox prompts.
pub async fn session_join_pending(store: &stark_store::ChatStore, root_chat: &str) -> bool {
    use std::collections::HashSet;
    let chats = chat_subtree_store(store, root_chat).await;
    let chat_set: HashSet<&str> = chats.iter().map(String::as_str).collect();

    // Non-persistent shell work owned by any session in the subtree.
    if let Ok(shells) = stark_store::ShellStore::open(store.harness_root()).await
        && let Ok(records) = shells.list_running().await
    {
        for record in records {
            let owner = record.session_id.as_deref().unwrap_or("");
            if chat_set.contains(owner) && !shell_record_persistent(&record) {
                return true;
            }
        }
    }

    // Non-persistent Code Mode scripts still running for the subtree.
    let dir = store.harness_root().join(".deep_agents").join("codemode");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(stored) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let owner = stored.get("chat_id").and_then(Value::as_str).unwrap_or("");
            if stored.get("status").and_then(Value::as_str) == Some("running")
                && chat_set.contains(owner)
                && stored.get("persistent").and_then(Value::as_bool) != Some(true)
            {
                return true;
            }
        }
    }

    // Active descendant agents in the subtree (the root's own status is
    // checked by the caller).
    if let Ok(agents_store) = stark_store::AgentStore::open(store.harness_root()).await
        && let Ok(agents) = agents_store.list(None).await
    {
        for agent in agents {
            if agent.chat_id == root_chat {
                continue;
            }
            if chat_set.contains(agent.chat_id.as_str())
                && !is_terminal(&agent.status)
                && agent.status != "closed"
            {
                return true;
            }
        }
    }

    // Pending promotable inbox prompts in the subtree.
    for chat in &chats {
        if let Ok(rows) = store.list_inputs(chat).await
            && rows.iter().any(|row| {
                matches!(row.kind.as_str(), "prompt" | "user" | "synthetic")
                    && matches!(row.delivery.as_str(), "steer" | "queue")
            })
        {
            return true;
        }
    }
    false
}

async fn subtree_has_join_work(ctx: &RunContext, _store: &AgentStore, root_chat: &str) -> bool {
    session_join_pending(&ctx.store, root_chat).await
}

async fn chat_subtree_store(store: &stark_store::ChatStore, root_chat: &str) -> Vec<String> {
    use std::collections::{HashSet, VecDeque};
    let rows = store.all_chats().await;
    let mut queue = VecDeque::from([root_chat.to_string()]);
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    while let Some(current) = queue.pop_front() {
        if !seen.insert(current.clone()) {
            continue;
        }
        out.push(current.clone());
        for row in &rows {
            let id = row.get("id").and_then(Value::as_str).unwrap_or("");
            let parent = row
                .get("parentChatId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if parent == current && !id.is_empty() && !seen.contains(id) {
                queue.push_back(id.to_string());
            }
        }
        if seen.len() > 10_000 {
            break;
        }
    }
    out
}

async fn stop_chat_work(ctx: &RunContext, root_chat: &str) {
    let chats = chat_subtree(ctx, root_chat).await;
    let root = ctx.store.harness_root();
    let shells = stark_store::ShellStore::open(root).await.ok();
    let shell_manager = stark_tools::shell::ShellManager::for_harness(root).await;
    let jobs = stark_tools::CodeModeJobManager::for_root(root);
    let registry = stark_tools::job_registry::JobRegistry::for_root(root.to_path_buf());
    for chat in &chats {
        if let Ok(rows) = ctx.store.list_inputs(chat).await {
            for row in rows {
                let _ = ctx.store.cancel_input(&row.id).await;
            }
        }
        if let Some(shells) = &shells
            && let Ok(records) = shells.list_by_session(chat, 1_000).await
        {
            for record in records {
                if record.status == "running" {
                    let _ = shell_manager.stop(&record.id, "killed").await;
                }
            }
        }
        let dir = root.join(".deep_agents").join("codemode");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let manager = stark_tools::WorkerManager::for_chat(root, chat);
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Ok(raw) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(stored) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                if stored.get("chat_id").and_then(Value::as_str) == Some(chat.as_str())
                    && stored.get("status").and_then(Value::as_str) == Some("running")
                {
                    if !manager.cancel(id).await {
                        jobs.finish(id, stark_tools::CodeModeJobStatus::Cancelled, None, None);
                    }
                    registry.update(
                        id,
                        stark_tools::job_registry::JobStatus::Cancelled,
                        None,
                        None,
                    );
                }
            }
        }
    }
}

async fn codemode_worker_jobs(ctx: &RunContext, chat_id: &str) -> Value {
    let chats = chat_subtree(ctx, chat_id).await;
    let chat_set: std::collections::HashSet<&str> = chats.iter().map(String::as_str).collect();
    let mut jobs: Vec<Value> = Vec::new();
    if let Ok(store) = stark_store::ShellStore::open(ctx.store.harness_root()).await
        && let Ok(records) = store.list_running().await
    {
        for record in records {
            let owner = record.session_id.as_deref().unwrap_or("");
            if !chat_set.contains(owner) {
                continue;
            }
            if record.status != "running" {
                continue;
            }
            let mut item = json!({
                "id": record.id,
                "kind": "shell",
                "title": record.command.chars().take(80).collect::<String>(),
                "command": record.command,
                "status": "running",
                "startedAt": record.started_ms,
            });
            if shell_record_persistent(&record) {
                item["persistent"] = json!(true);
            }
            jobs.push(item);
        }
    }
    let dir = ctx
        .store
        .harness_root()
        .join(".deep_agents")
        .join("codemode");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(stored) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let owner = stored.get("chat_id").and_then(Value::as_str).unwrap_or("");
            if !chat_set.contains(owner)
                || stored.get("status").and_then(Value::as_str) != Some("running")
            {
                continue;
            }
            jobs.push(json!({
                "id": path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default(),
                "kind": "codemode",
                "title": "Script",
                "status": "running",
                "startedAt": stored.get("started_at_ms").and_then(Value::as_u64).unwrap_or(0),
            }));
        }
    }
    Value::Array(jobs)
}

async fn llm_call(ctx: &RunContext, input: &Value) -> Result<Value, String> {
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if prompt.trim().is_empty() {
        return Err("llm() needs a non-empty prompt string.".to_string());
    }
    let system = input
        .get("system")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            "You are a fast, precise assistant. Answer directly and concisely.".to_string()
        });
    let user = format!("{}{}", prompt, schema_suffix(input.get("schema")));
    let affinity = ctx.affinity().await;
    let model_info = crate::plugins::resolve_model_info_for(
        ctx.store.harness_root(),
        &ctx.model,
        &ctx.provider.config().mode,
    );
    let session = stark_providers::ProviderSession {
        session_id: &ctx.chat_id,
        affinity: &affinity,
        reasoning_effort: None,
        max_tokens: None,
        text_verbosity: None,
        native: model_info.native_options.as_ref(),
        cache_ttl: model_info.cache_ttl.as_deref(),
    };
    let messages = vec![
        stark_providers::ChatMessage::system(system),
        stark_providers::ChatMessage::user(user),
    ];
    let call = ctx
        .provider
        .complete_text_for_session(&messages, 0.0, session);
    let completion = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err("cancelled by the user".to_string()),
        result = call => result,
    };
    match completion {
        Ok(done) => Ok(Value::String(done.text)),
        Err(error) => {
            let message = error.to_string();
            let lowered = message.to_ascii_lowercase();
            if lowered.contains("429")
                || lowered.contains("quota")
                || lowered.contains("rate limit")
                || lowered.contains("rate_limit")
                || lowered.contains("usage limit")
            {
                Err(format!("LIMIT:{message}"))
            } else {
                Err(message)
            }
        }
    }
}

/// AgentRecord kind used by the upstream `subagent` tool. The server's
/// completion path turns these children into `<background-result
/// kind="subagent">` synthetic notices instead of the legacy
/// `[AGENT RESULT]` mailbox row.
pub const SUBAGENT_TOOL_KIND: &str = "subagent_tool";

const SUBAGENT_PROMPT_PREFIX: &str = "You are a subagent spawned by another session.\n";

/// Whether a `spawn_agent` call carries the upstream `subagent` tool's
/// argument shape (kept for direct internal callers/tests; providers see
/// the effective `subagent` name).
pub(crate) fn is_subagent_tool_args(args: &Value) -> bool {
    args.get("prompt").is_some()
        || args.get("description").is_some()
        || args.get("sessionID").is_some()
        || (args.get("agent").is_some() && args.get("task_name").is_none())
}

/// Canonical `providerID/modelID` reference for an effective agent.
fn canonical_agent_model(agent: &stark_config::EffectiveAgent) -> String {
    let model = agent.model.trim();
    if model.is_empty() {
        return String::new();
    }
    if model.contains('/') {
        return model.to_string();
    }
    if agent.provider.trim().is_empty() {
        model.to_string()
    } else {
        format!("{}/{}", agent.provider.trim(), model)
    }
}

/// Upstream `agent.model`: only an explicitly configured model counts as the
/// agent's own. Stark always resolves a provider default onto EffectiveAgent,
/// so agents without an explicit model fall back to the parent's model.
fn configured_agent_model(
    ctx: &RunContext,
    agent: &stark_config::EffectiveAgent,
) -> Option<String> {
    stark_config::ConfigStore::open(ctx.store.harness_root())
        .agent(&agent.key)?
        .model
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())?;
    let canonical = canonical_agent_model(agent);
    (!canonical.is_empty()).then_some(canonical)
}

/// The parent session's model, with the OpenAI persistent variant stripped
/// (upstream subagent inheritance rule).
fn parent_subagent_model(ctx: &RunContext) -> String {
    let raw = ctx.model.trim();
    if raw.is_empty() {
        return String::new();
    }
    let parts = crate::plugins::parse_model_ref(raw);
    let provider = if !parts.provider_id.is_empty() {
        parts.provider_id.clone()
    } else if let Some(provider) = ctx
        .config
        .as_ref()
        .map(|config| config.provider.trim().to_string())
        .filter(|provider| !provider.is_empty())
    {
        provider
    } else {
        ctx.provider.config().mode.clone()
    };
    let mut model = if provider.is_empty() {
        parts.id
    } else {
        format!("{provider}/{}", parts.id)
    };
    if let Some(variant) = parts.variant
        && !(provider == "openai" && variant == "persistent")
    {
        model.push('#');
        model.push_str(&variant);
    }
    model
}

/// Stark built-ins are tier-based and lack upstream's `mode` field. Treat
/// delegatable agents plus the read-only `explore` specialist as subagent
/// targets; non-delegatable primary agents (orchestrator/devops) refuse.
pub(crate) fn subagent_primary(agent: &stark_config::EffectiveAgent) -> bool {
    !agent.delegatable && !agent.key.eq_ignore_ascii_case("explore")
}

fn resolve_subagent_agent(
    ctx: &RunContext,
    requested: &str,
) -> Result<stark_config::EffectiveAgent, String> {
    if requested.trim().is_empty() {
        return Err("agent is required".to_string());
    }
    let registry = crate::AgentRegistry::open(ctx.store.harness_root());
    let agent = registry
        .get(requested.trim())
        .cloned()
        .or_else(|| {
            registry
                .list()
                .iter()
                .find(|agent| agent.display.eq_ignore_ascii_case(requested.trim()))
                .cloned()
        })
        .ok_or_else(|| format!("Unknown agent: {requested}"))?;
    if subagent_primary(&agent) {
        return Err(format!("Agent {requested} cannot run as a subagent"));
    }
    Ok(agent)
}

async fn assert_subagent_permission(
    ctx: &RunContext,
    agent: &stark_config::EffectiveAgent,
) -> Result<(), String> {
    let Some(asker) = &ctx.permission_asker else {
        return Ok(());
    };
    let input = stark_tools::PermissionAskInput {
        id: None,
        session_id: ctx.chat_id.clone(),
        agent: Some(ctx.scope.clone()),
        action: "subagent".to_string(),
        resources: vec![agent.key.clone()],
        save: Some(vec![agent.key.clone()]),
        metadata: None,
        source: match (&ctx.message_id, &ctx.tool_call_id) {
            (Some(message_id), Some(tool_call_id)) => Some(json!({
                "type": "tool",
                "messageID": message_id,
                "id": tool_call_id,
            })),
            _ => None,
        },
        unattended: None,
    };
    let result = if stark_policy::auto_approve(ctx.store.harness_root()) {
        asker.assert_not_denied(input).await
    } else {
        asker.assert_permission(input, ctx.cancel.clone()).await
    };
    result.map_err(|error| match error {
        stark_tools::PermissionAskError::Corrected(feedback) => feedback,
        _ => format!("Subagent denied: {}", agent.key),
    })
}

async fn subagent_access(
    ctx: &RunContext,
    agent: &stark_config::EffectiveAgent,
) -> crate::FileAccess {
    let mut access = crate::agent_access_for(agent, ctx.depth + 1, false);
    if ctx.file_access.is_read_only() {
        access = crate::FileAccess::Read;
    }
    access
}

fn subagent_path(current: &AgentRecord, agent_key: &str, description: &str) -> String {
    let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let label = if description.trim().is_empty() {
        crate::safe_agent_name(agent_key)
    } else {
        crate::safe_agent_name(description)
    };
    format!("{}/sub:{}-{}", current.path, label, short)
}

#[allow(clippy::too_many_arguments)]
async fn ensure_child_record(
    ctx: &RunContext,
    store: &AgentStore,
    current: &AgentRecord,
    chat: &Value,
    session_id: &str,
    agent: &stark_config::EffectiveAgent,
    description: &str,
    model: &str,
) -> Result<AgentRecord, String> {
    if let Some(record) = store
        .by_chat(session_id)
        .await
        .map_err(|error| error.to_string())?
    {
        store
            .set_identity(
                &record.id,
                SUBAGENT_TOOL_KIND,
                &agent.key,
                &agent.display,
                description,
                model,
            )
            .await
            .map_err(|error| error.to_string())?;
        return store
            .get(&record.id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("unknown subagent {}", record.id));
    }
    let path = subagent_path(current, &agent.key, description);
    let workspace_id = chat
        .get("workspaceId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&ctx.workspace_id);
    let record = store
        .create_agent(
            SUBAGENT_TOOL_KIND,
            &path,
            Some(&current.id),
            session_id,
            workspace_id,
            &agent.key,
            &agent.display,
            description,
            model,
            current.depth + 1,
        )
        .await
        .map_err(|error| error.to_string())?;
    let access = subagent_access(ctx, agent).await;
    let _ = store.set_access(&record.id, access.as_str()).await;
    Ok(record)
}

/// Upstream `subagent` tool (`tool/plugin/subagent.ts`): spawns or continues
/// a child session represented by a durable Stark agent record and returns
/// the background handle immediately.
pub(crate) async fn subagent_tool(ctx: &RunContext, args: &Value) -> ToolOutcome {
    match subagent_tool_inner(ctx, args).await {
        Ok((child_chat_id, body)) => {
            if let (Some(message_id), Some(tool_call_id)) = (&ctx.message_id, &ctx.tool_call_id) {
                ctx.emit(
                    "session.tool.progress",
                    json!({
                        "sessionID": ctx.chat_id,
                        "assistantMessageID": message_id,
                        "id": tool_call_id,
                        "name": "subagent",
                        "metadata": {"sessionID": &child_chat_id, "status": "running"},
                    }),
                );
            }
            ToolOutcome::ok(body).with_metadata(json!({
                "sessionID": child_chat_id,
                "status": "running",
            }))
        }
        Err(error) => ToolOutcome::err(error),
    }
}

async fn subagent_tool_inner(ctx: &RunContext, args: &Value) -> Result<(String, String), String> {
    let agent_input = args
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if agent_input.trim().is_empty() {
        return Err("agent is required".to_string());
    }
    if args.get("description").and_then(Value::as_str).is_none() {
        return Err("description is required".to_string());
    }
    if args.get("prompt").and_then(Value::as_str).is_none() {
        return Err("prompt is required".to_string());
    }
    let depth_limit = subagent_depth_limit(ctx);
    if ctx.depth as i64 >= depth_limit {
        return Err(format!(
            "Subagent depth limit reached ({depth_limit}). Increase \"experimental.subagent_depth\" to allow nested subagents."
        ));
    }
    let agent = resolve_subagent_agent(ctx, agent_input)?;
    assert_subagent_permission(ctx, &agent).await?;
    let session_id = args
        .get("sessionID")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);

    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    let existing = match session_id.as_deref() {
        Some(session_id) => {
            let chat = ctx
                .store
                .get_chat(session_id)
                .await
                .ok()
                .flatten()
                .ok_or_else(|| format!("Subagent session not found: {session_id}"))?;
            let parent = chat
                .get("parentChatId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if parent != ctx.chat_id {
                return Err(format!(
                    "Session {session_id} is not a child of the current session"
                ));
            }
            Some(chat)
        }
        None => None,
    };
    let override_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(|model| {
            stark_config::ConfigStore::open(ctx.store.harness_root())
                .providers()
                .resolve_model_ref(model)
        })
        .transpose()?;

    let job_description = description.clone();
    let child_chat_id = if let Some(chat) = existing {
        let session_id = session_id.as_deref().unwrap_or_default().to_string();
        let existing_record = store
            .by_chat(&session_id)
            .await
            .map_err(|error| error.to_string())?;
        let existing_scope = existing_record
            .as_ref()
            .map(|record| record.scope.clone())
            .or_else(|| {
                chat.get("agentKey")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let switched = !existing_scope.eq_ignore_ascii_case(&agent.key);
        let switch_model = override_model.clone().or_else(|| {
            switched
                .then(|| configured_agent_model(ctx, &agent))
                .flatten()
        });
        let existing_model = chat
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| existing_record.as_ref().map(|record| record.model.clone()))
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| {
                if switched {
                    canonical_agent_model(&agent)
                } else {
                    parent_subagent_model(ctx)
                }
            });
        let model = switch_model.clone().unwrap_or(existing_model);
        if switched {
            let hash =
                (!agent.definition_hash.is_empty()).then_some(agent.definition_hash.as_str());
            ctx.store
                .set_chat_agent_with_hash(&session_id, &agent.key, hash)
                .await
                .map_err(|error| error.to_string())?;
        }
        if switch_model.is_some() {
            ctx.store
                .set_chat_model(&session_id, &model)
                .await
                .map_err(|error| error.to_string())?;
        }
        let record = ensure_child_record(
            ctx,
            &store,
            &current,
            &chat,
            &session_id,
            &agent,
            &description,
            &model,
        )
        .await?;
        let live = crate::child_run_handle(&session_id);
        if let Some(handle) = live {
            let input_id = format!("sub-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let inserted = ctx
                .store
                .admit_input(
                    &session_id,
                    &input_id,
                    "prompt",
                    "steer",
                    prompt,
                    &json!({}),
                    None,
                )
                .await
                .map_err(|error| error.to_string())?;
            let input = stark_contract::RunInput {
                id: input_id.clone(),
                text: prompt.to_string(),
                images: Vec::new(),
            };
            handle.steering.lock().unwrap().push_back(input);
            if inserted {
                let _ = handle.tx.send(stark_contract::ServerEvent::new(
                    "session.inbox.enqueued",
                    json!({
                        "sessionID": session_id,
                        "inboxID": input_id,
                        "item": {
                            "type": "user",
                            "payload": {"text": prompt},
                            "delivery": "steer",
                        },
                    }),
                ));
            }
            session_id
        } else {
            register_subagent_job(ctx, &session_id, &agent.display, &job_description);
            let _ = store.reopen(&record.id).await;
            store
                .enqueue(
                    Some(&current.id),
                    &record.id,
                    "followup",
                    prompt,
                    "trigger",
                    json!({"description": &description, "agent": &agent.display}),
                )
                .await
                .map_err(|error| error.to_string())?;
            store
                .wake(&record.id)
                .await
                .map_err(|error| error.to_string())?;
            session_id
        }
    } else {
        let model = override_model
            .clone()
            .or_else(|| configured_agent_model(ctx, &agent))
            .unwrap_or_else(|| parent_subagent_model(ctx));
        let workspace_path = ctx.workspace.to_string_lossy().to_string();
        let chat = ctx
            .store
            .create_child_chat(
                &ctx.workspace_id,
                &workspace_path,
                &description,
                &model,
                &ctx.chat_id,
            )
            .await
            .map_err(|error| error.to_string())?;
        let child_chat_id = chat
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let hash = (!agent.definition_hash.is_empty()).then_some(agent.definition_hash.as_str());
        ctx.store
            .set_chat_agent_with_hash(&child_chat_id, &agent.key, hash)
            .await
            .map_err(|error| error.to_string())?;
        let record = ensure_child_record(
            ctx,
            &store,
            &current,
            &chat,
            &child_chat_id,
            &agent,
            &description,
            &model,
        )
        .await?;
        register_subagent_job(ctx, &child_chat_id, &agent.display, &job_description);
        let body = format!("{SUBAGENT_PROMPT_PREFIX}{prompt}");
        store
            .enqueue(
                Some(&current.id),
                &record.id,
                "spawn",
                &body,
                "trigger",
                json!({"description": &description, "agent": &agent.display}),
            )
            .await
            .map_err(|error| error.to_string())?;
        store
            .wake(&record.id)
            .await
            .map_err(|error| error.to_string())?;
        child_chat_id
    };
    let options = stark_contract::model_tool::SurfaceOptions::current();
    let body = stark_contract::model_tool::subagent_background_result(
        &child_chat_id,
        options.wait_offered,
        crate::subagent_join_enabled(),
    );
    Ok((child_chat_id, body))
}

fn register_subagent_job(
    ctx: &RunContext,
    child_chat_id: &str,
    agent_name: &str,
    description: &str,
) {
    let registry = stark_tools::job_registry::JobRegistry::for_root(ctx.store.harness_root());
    let mut info = stark_tools::job_registry::JobInfo::new(
        child_chat_id.to_string(),
        stark_tools::job_registry::JobKind::Subagent,
        ctx.chat_id.clone(),
    );
    info.title = Some(description.to_string());
    info.child_session_id = Some(child_chat_id.to_string());
    info.agent = Some(agent_name.to_string());
    info.description = Some(description.to_string());
    registry.register(info);
}

pub async fn handle(ctx: &RunContext, name: &str, args: &Value) -> ToolOutcome {
    if name == "subagent" || (name == "spawn_agent" && is_subagent_tool_args(args)) {
        return subagent_tool(ctx, args).await;
    }
    let result = match name {
        "spawn_agent" => spawn_agent(ctx, args).await,
        "message_agent" => message_agent(ctx, args).await,
        "wait_agent" => wait_agent(ctx, args).await,
        "interrupt_agent" => interrupt_agent(ctx, args).await,
        "close_agent" => close_agent(ctx, args).await,
        other => Err(format!("unknown multi-agent tool '{other}'")),
    };
    match result {
        Ok(content) => ToolOutcome::ok(content),
        Err(error) => ToolOutcome::err(format!("Error: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use stark_providers::{Provider, ProviderConfig};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    async fn context(dir: &std::path::Path) -> RunContext {
        let store = stark_store::ChatStore::open(dir).await.unwrap();
        let provider = Provider::new(ProviderConfig {
            mode: "deepseek".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();
        let (tx, _) = broadcast::channel(16);
        RunContext {
            group: None,
            chat_id: "parent-chat".to_string(),
            workspace_id: "ws-harness".to_string(),
            workspace: dir.to_path_buf(),
            role: Some("Developer".to_string()),
            scope: "developer".to_string(),
            depth: 0,
            file_access: crate::FileAccess::Write,
            model: "mock".to_string(),
            temperature: 0.2,
            images: Vec::new(),
            provider,
            store,
            questions: Arc::new(stark_tools::QuestionBroker::new()),
            tx,
            latest: Arc::new(Mutex::new(None)),
            steering: Arc::new(Mutex::new(VecDeque::new())),
            follow_up: Arc::new(Mutex::new(VecDeque::new())),
            checkpoint: None,
            cancel: CancellationToken::new(),
            config: None,
            on_job_done: None,
            permission_asker: None,
            message_id: None,
            tool_call_id: None,
        }
    }

    #[tokio::test]
    async fn spawns_lists_messages_and_closes_a_task_path_child() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).await;
        let spawned = handle(
            &ctx,
            "spawn_agent",
            &json!({"task_name": "task_1", "message": "do the thing", "fork_turns": "none"}),
        )
        .await;
        assert!(!spawned.is_error, "{}", spawned.content);

        let store = AgentStore::open(dir.path()).await.unwrap();
        let agents = store.list(None).await.unwrap();
        let child = agents
            .iter()
            .find(|agent| agent.path.ends_with("/task_1"))
            .expect("child exists");
        assert_eq!(child.access, "write");
        assert_eq!(child.status, "queued");
        assert_eq!(child.depth, 1);

        let message = handle(
            &ctx,
            "message_agent",
            &json!({"target": "task_1", "message": "status?"}),
        )
        .await;
        assert!(!message.is_error, "{}", message.content);

        let followup = handle(
            &ctx,
            "message_agent",
            &json!({"target": "task_1", "message": "continue", "wake": true}),
        )
        .await;
        assert!(!followup.is_error, "{}", followup.content);

        let closed = handle(&ctx, "close_agent", &json!({"target": "task_1"})).await;
        assert!(!closed.is_error, "{}", closed.content);
        let child = store.get(&child.id).await.unwrap().unwrap();
        assert_eq!(child.status, "closed");
    }

    #[tokio::test]
    async fn codemode_agents_start_wait_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).await;
        let started = codemode_agents_call(
            &ctx,
            "agent_start",
            &json!([{"prompt": "do it", "runID": "run-1"}]),
        )
        .await
        .expect("agent_start");
        let child_session = started["childSessionID"].as_str().unwrap().to_string();
        assert!(!child_session.is_empty());
        assert!(started.get("childAgentID").is_none());

        let store = AgentStore::open(dir.path()).await.unwrap();
        let child = store.by_chat(&child_session).await.unwrap().unwrap();
        let child_id = child.id.clone();
        // The durable marker records kind/run for the wait reconnect.
        let marker = read_marker(dir.path(), &child_session).expect("marker");
        assert_eq!(marker["kind"], json!("agent"));
        assert_eq!(marker["runID"], json!("run-1"));
        assert_eq!(marker["structured"], json!(false));

        store
            .finish(&child_id, "completed", "child done", json!({}))
            .await
            .unwrap();
        // finish_with_ack flips back to queued while the spawn message is
        // unacked; force the terminal state a real runner would leave.
        store
            .set_status(&child_id, "completed", false)
            .await
            .unwrap();

        let resumed = codemode_agents_call(&ctx, "agent_resume", &json!([child_session.clone()]))
            .await
            .expect("agent_resume");
        assert_eq!(resumed, json!({"text": "child done"}));
        codemode_agents_call(&ctx, "agent_close", &json!([child_session]))
            .await
            .expect("agent_close");
        // agent() stops anything the child left running: closed after wait.
        let closed = store.get(&child_id).await.unwrap().unwrap();
        assert_eq!(closed.status, "closed");
    }

    #[tokio::test]
    async fn structured_output_validates_against_the_marker_schema() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).await;
        // No marker: the tool does not work in this session.
        let unmarked = structured_output(&ctx, &json!({"spam": true})).await;
        assert!(unmarked.is_error);
        assert!(
            unmarked
                .content
                .contains("only works in an agent started by a Code Mode script")
        );

        let schema = json!({
            "type": "object",
            "properties": {"spam": {"type": "boolean"}},
            "required": ["spam"],
            "additionalProperties": false,
        });
        write_marker(
            dir.path(),
            &ctx.chat_id,
            &json!({
                "childID": ctx.chat_id,
                "structured": true,
                "kind": "agent",
                "schema": schema,
                "wrapped": false,
            }),
        );
        let spec = structured_output_spec(dir.path(), &ctx.chat_id).expect("spec");
        assert_eq!(spec["function"]["name"], json!("structured_output"));
        assert_eq!(spec["function"]["parameters"]["required"], json!(["spam"]));

        let ok = structured_output(&ctx, &json!({"spam": true})).await;
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(ok.content, "Result recorded and returned to the script.");

        let bad = structured_output(&ctx, &json!({"spam": "yes", "extra": 1})).await;
        assert!(bad.is_error);
        assert!(
            bad.content.contains("does not match the required schema"),
            "{}",
            bad.content
        );
        assert!(bad.content.contains("expected boolean"), "{}", bad.content);
        assert!(
            bad.content.contains("unexpected property"),
            "{}",
            bad.content
        );
        assert!(
            bad.content.contains("Call structured_output again"),
            "{}",
            bad.content
        );

        // A closed marker stops working (upstream expectedOutput).
        update_marker(dir.path(), &ctx.chat_id, |object| {
            object.insert("closed".to_string(), Value::Bool(true));
        });
        assert!(structured_output_spec(dir.path(), &ctx.chat_id).is_none());
        let closed = structured_output(&ctx, &json!({"spam": true})).await;
        assert!(closed.is_error);
    }

    #[tokio::test]
    async fn codemode_llm_call_uses_the_run_provider() {
        use axum::{Router, routing::post};
        async fn mock_sse() -> axum::response::Response {
            use axum::body::Body;
            use axum::http::header;
            use axum::response::Response;
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route("/chat/completions", post(mock_sse)),
            )
            .await
            .unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path()).await;
        ctx.provider = Provider::new(ProviderConfig {
            mode: "deepseek".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();

        let out = codemode_agents_call(&ctx, "llm_call", &json!([{"prompt": "ping"}]))
            .await
            .expect("llm_call");
        assert_eq!(out, Value::String("pong".to_string()));

        // No hook installed on a bare context still answers through the
        // unavailable text at the extension layer; here the hook itself
        // rejects empty prompts.
        let empty = codemode_agents_call(&ctx, "llm_call", &json!([{"prompt": "  "}])).await;
        assert!(empty.unwrap_err().contains("non-empty prompt"));
    }

    #[tokio::test]
    async fn codemode_llm_call_forwards_model_native_options() {
        use axum::body::Body;
        use axum::http::header;
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};
        use stark_providers::ProviderProtocol;

        async fn handler(
            axum::extract::State(seen): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push(body);
            let frames = [
                json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5","stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"pong"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ];
            let mut payload = String::new();
            for frame in frames {
                payload.push_str(&format!(
                    "event: {}\ndata: {}\n\n",
                    frame["type"].as_str().unwrap(),
                    frame
                ));
            }
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(payload))
                .unwrap()
        }

        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = seen.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/messages", post(handler))
                    .with_state(captured),
            )
            .await
            .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("providers.json"),
            json!({
                "version": 1,
                "active": "claude",
                "providers": {
                    "claude": {
                        "kind": "anthropic",
                        "base_url": format!("http://{address}"),
                        "models": {
                            "claude-opus-5": {
                                "id": "claude-opus-5",
                                "settings": {"thinking": {"type": "adaptive", "display": "summarized"}},
                                "variants": [{
                                    "id": "fast",
                                    "settings": {"thinking": {"type": "disabled"}}
                                }]
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let mut ctx = context(dir.path()).await;
        ctx.model = "claude/claude-opus-5#fast".to_string();
        ctx.provider = Provider::new(ProviderConfig {
            mode: "claude".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test".to_string(),
            model: "claude-opus-5".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::AnthropicMessages);
        let out = codemode_agents_call(&ctx, "llm_call", &json!([{"prompt": "ping"}]))
            .await
            .expect("llm_call");
        assert_eq!(out, Value::String("pong".to_string()));
        ctx.model = "claude/claude-opus-5".to_string();
        let out = codemode_agents_call(&ctx, "llm_call", &json!([{"prompt": "ping"}]))
            .await
            .expect("llm_call");
        assert_eq!(out, Value::String("pong".to_string()));
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0]["thinking"], json!({"type": "disabled"}));
        assert_eq!(
            requests[1]["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
    }

    #[tokio::test]
    async fn depth_limit_blocks_nested_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path()).await;
        // Upstream default limit is now 2: depth 2 may not spawn.
        ctx.depth = 2;
        let out = handle(
            &ctx,
            "spawn_agent",
            &json!({"task_name": "nested", "message": "no"}),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("experimental.subagent_depth"),
            "{}",
            out.content
        );
        assert!(out.content.contains("(limit 2)"), "{}", out.content);
    }

    #[tokio::test]
    async fn depth_limit_reads_configured_subagent_depth() {
        let dir = tempfile::tempdir().unwrap();
        // Raise the limit via config: depth 1 may now spawn.
        let config_dir = dir.path().join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("opencode.jsonc"),
            r#"{"experimental": {"subagent_depth": 2}}"#,
        )
        .unwrap();
        let mut ctx = context(dir.path()).await;
        ctx.depth = 1;
        let out = handle(
            &ctx,
            "spawn_agent",
            &json!({"task_name": "nested", "message": "go"}),
        )
        .await;
        assert!(
            !out.content.contains("cannot start agents this deep"),
            "{}",
            out.content
        );
    }
    #[test]
    fn subagent_join_frame_drops_background_wait_instruction() {
        let off = frame_prompt("Do it", true, false);
        assert!(off.contains("wait for it before finishing"), "{off}");
        let on = frame_prompt("Do it", true, true);
        assert!(!on.contains("wait for it before finishing"), "{on}");
        assert!(on.contains("structured_output"), "{on}");
    }

    #[tokio::test]
    async fn codemode_join_waits_for_owned_work_and_skips_persistent_shells() {
        let _flags = crate::set_subagent_join_flag_for_test(true);
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).await;
        let started = codemode_agents_call(
            &ctx,
            "agent_start",
            &json!([{"prompt": "do it", "runID": "run-join"}]),
        )
        .await
        .expect("agent_start");
        let child_chat = started["childSessionID"].as_str().unwrap().to_string();
        let agents = AgentStore::open(dir.path()).await.unwrap();
        let child = agents.by_chat(&child_chat).await.unwrap().unwrap();
        agents
            .finish(&child.id, "completed", "child done", json!({}))
            .await
            .unwrap();
        agents
            .set_status(&child.id, "completed", false)
            .await
            .unwrap();

        let shells = stark_store::ShellStore::open(dir.path()).await.unwrap();
        let record = |id: &str, persistent: bool| stark_store::ShellRecord {
            id: id.to_string(),
            command: "serve".to_string(),
            cwd: dir.path().to_string_lossy().to_string(),
            shell: "sh".to_string(),
            file: dir
                .path()
                .join(format!("{id}.out"))
                .to_string_lossy()
                .to_string(),
            pid: None,
            status: "running".to_string(),
            exit: None,
            signal: None,
            killed: None,
            metadata: if persistent {
                json!({"persistent": true})
            } else {
                json!({})
            },
            tool_call: None,
            session_id: Some(child_chat.clone()),
            call_id: None,
            timeout_deadline_ms: None,
            stop_reason: None,
            retain: false,
            started_ms: 1,
            completed_ms: None,
            read_cursor: 0,
        };

        // A non-persistent shell holds the join until it exits.
        shells
            .create(&record("sh_join_owned", false))
            .await
            .unwrap();
        let waiting = {
            let ctx = context(dir.path()).await;
            let child_chat = child_chat.clone();
            tokio::spawn(async move {
                codemode_agents_call(&ctx, "agent_resume", &json!([child_chat])).await
            })
        };
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !waiting.is_finished(),
            "non-persistent shell must be joined"
        );
        shells
            .finish("sh_join_owned", "exited", Some(0), None, None, 2)
            .await
            .unwrap();
        let resumed = tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("join settles")
            .unwrap()
            .expect("agent_resume");
        assert_eq!(resumed["text"], json!("child done"));

        // A persistent shell does not hold the join.
        shells
            .create(&record("sh_join_persistent", true))
            .await
            .unwrap();
        let resumed = tokio::time::timeout(
            Duration::from_secs(1),
            codemode_agents_call(&ctx, "agent_resume", &json!([child_chat.clone()])),
        )
        .await
        .expect("persistent shell does not block")
        .expect("agent_resume");
        assert_eq!(resumed["text"], json!("child done"));

        // A pending promotable inbox row holds it too.
        ctx.store
            .admit_input(
                &child_chat,
                "msg-join-pending",
                "synthetic",
                "queue",
                "later",
                &json!({}),
                None,
            )
            .await
            .unwrap();
        let waiting = {
            let ctx = context(dir.path()).await;
            let child_chat = child_chat.clone();
            tokio::spawn(async move {
                codemode_agents_call(&ctx, "agent_resume", &json!([child_chat])).await
            })
        };
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!waiting.is_finished(), "pending inbox must be joined");
        ctx.store.cancel_input("msg-join-pending").await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .expect("pending inbox release settles")
            .unwrap()
            .expect("agent_resume");

        let _ = shells
            .finish("sh_join_persistent", "killed", None, None, None, 3)
            .await;
    }

    fn write_subagent_providers(dir: &std::path::Path) {
        let config_dir = dir.join(".deep_agents").join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("providers.json"),
            json!({
                "version": 1,
                "active": "test",
                "providers": {
                    "test": {
                        "kind": "openai-compatible",
                        "label": "Test",
                        "base_url": "http://127.0.0.1:9/v1",
                        "key_env": "STARK_TEST_SUBAGENT_KEY",
                        "default_model": "parent",
                        "models": {
                            "parent": {"id": "parent", "label": "Parent"},
                            "child": {"id": "child", "label": "Child"},
                            "override": {
                                "id": "override",
                                "label": "Override",
                                "variants": [{"id": "fast"}]
                            },
                            "plain": {"id": "plain", "label": "Plain"},
                            "painter": {"id": "painter", "label": "Painter", "type": "image"},
                            "classifier": {"id": "classifier", "label": "Classifier", "type": "decision"}
                        }
                    }
                },
                "matrix": {
                    "test": {
                        "orchestrator": {"model": "parent", "thinking": "none"},
                        "workspace": {"model": "parent", "thinking": "none"},
                        "specialist": {"model": "parent", "thinking": "none"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    async fn subagent_context(dir: &std::path::Path) -> RunContext {
        write_subagent_providers(dir);
        let mut ctx = context(dir).await;
        ctx.model = "test/parent".to_string();
        ctx.config = Some(Arc::new(
            crate::AgentRegistry::open(dir)
                .get("developer")
                .cloned()
                .expect("developer builtin"),
        ));
        ctx
    }

    #[tokio::test]
    async fn subagent_tool_spawns_child_and_returns_background_handle() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = subagent_context(dir.path()).await;
        let out = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "review",
                "prompt": "review this",
                "model": "",
                "sessionID": ""
            }),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        let child_id = out.metadata.as_ref().unwrap()["sessionID"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            out.metadata,
            Some(json!({"sessionID": child_id, "status": "running"}))
        );
        assert!(
            out.content.contains(&format!(
                "The subagent is working in the background (sessionID: {child_id})."
            )),
            "{}",
            out.content
        );
        assert!(
            out.content
                .contains("call subagent again with this sessionID")
        );

        let chat = ctx.store.get_chat(&child_id).await.unwrap().unwrap();
        assert_eq!(chat["parentChatId"], json!("parent-chat"));
        assert_eq!(chat["title"], json!("review"));
        assert_eq!(chat["agentKey"], json!("general"));
        assert_eq!(chat["model"], json!("test/parent"));

        let store = AgentStore::open(dir.path()).await.unwrap();
        let record = store.by_chat(&child_id).await.unwrap().unwrap();
        assert_eq!(record.kind, SUBAGENT_TOOL_KIND);
        assert_eq!(record.scope, "general");
        assert_eq!(record.role, "General");
        assert_eq!(record.nickname, "review");
        assert_eq!(record.model, "test/parent");
        assert_eq!(record.depth, 1);
        assert_eq!(record.status, "queued");
        let messages = store.messages(&record.id).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["kind"], json!("spawn"));
        assert_eq!(
            messages[0]["body"],
            json!("You are a subagent spawned by another session.\nreview this")
        );
        let job = stark_tools::job_registry::JobRegistry::for_root(dir.path())
            .get(&child_id)
            .expect("subagent job row");
        assert_eq!(job.kind, stark_tools::job_registry::JobKind::Subagent);
        assert_eq!(job.child_session_id.as_deref(), Some(child_id.as_str()));
        assert_eq!(job.description.as_deref(), Some("review"));
        assert_eq!(job.agent.as_deref(), Some("General"));

        // The explore specialist remains a valid subagent target.
        let explored = subagent_tool(
            &ctx,
            &json!({
                "agent": "explore",
                "description": "map repo",
                "prompt": "look around"
            }),
        )
        .await;
        assert!(!explored.is_error, "{}", explored.content);
        let explored_id = explored.metadata.as_ref().unwrap()["sessionID"]
            .as_str()
            .unwrap();
        let explored_record = store.by_chat(explored_id).await.unwrap().unwrap();
        assert_eq!(explored_record.scope, "explore");
        assert_eq!(explored_record.access, "read");
    }

    #[tokio::test]
    async fn subagent_tool_continues_switches_and_validates_existing_child() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = subagent_context(dir.path()).await;
        let first = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "review",
                "prompt": "review this"
            }),
        )
        .await;
        assert!(!first.is_error, "{}", first.content);
        let child_id = first.metadata.as_ref().unwrap()["sessionID"]
            .as_str()
            .unwrap()
            .to_string();

        // Follow-up with an agent switch keeps the child model (the switched
        // agent has no explicit model) and updates the report identity.
        let second = subagent_tool(
            &ctx,
            &json!({
                "agent": "explore",
                "description": "follow up",
                "prompt": "continue this",
                "sessionID": child_id
            }),
        )
        .await;
        assert!(!second.is_error, "{}", second.content);
        assert_eq!(
            second.metadata.as_ref().unwrap()["sessionID"],
            json!(child_id)
        );
        let store = AgentStore::open(dir.path()).await.unwrap();
        let record = store.by_chat(&child_id).await.unwrap().unwrap();
        assert_eq!(record.scope, "explore");
        assert_eq!(record.role, "Explore");
        assert_eq!(record.nickname, "follow up");
        assert_eq!(record.model, "test/parent");
        let chat = ctx.store.get_chat(&child_id).await.unwrap().unwrap();
        assert_eq!(chat["agentKey"], json!("explore"));
        assert_eq!(chat["model"], json!("test/parent"));
        assert_eq!(chat["title"], json!("review"));
        let bodies: Vec<String> = store
            .messages(&record.id)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|message| message["body"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            bodies,
            vec![
                "You are a subagent spawned by another session.\nreview this",
                "continue this"
            ]
        );

        // Explicit model override switches model on the existing child.
        let third = subagent_tool(
            &ctx,
            &json!({
                "agent": "explore",
                "description": "follow up",
                "prompt": "again",
                "sessionID": child_id,
                "model": "test/override#fast"
            }),
        )
        .await;
        assert!(!third.is_error, "{}", third.content);
        let record = store.by_chat(&child_id).await.unwrap().unwrap();
        assert_eq!(record.model, "test/override#fast");
        let chat = ctx.store.get_chat(&child_id).await.unwrap().unwrap();
        assert_eq!(chat["model"], json!("test/override#fast"));

        // New child with explicit override and configured agent model.
        let explicit = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "explicit",
                "prompt": "work",
                "model": "test/override#fast"
            }),
        )
        .await;
        assert!(!explicit.is_error, "{}", explicit.content);
        let explicit_id = explicit.metadata.as_ref().unwrap()["sessionID"]
            .as_str()
            .unwrap();
        let explicit_chat = ctx.store.get_chat(explicit_id).await.unwrap().unwrap();
        assert_eq!(explicit_chat["model"], json!("test/override#fast"));

        let missing = stark_store::ChatStore::open(dir.path())
            .await
            .unwrap()
            .get_chat("del-missing")
            .await
            .unwrap();
        assert!(missing.is_none());
        let not_found = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "x",
                "prompt": "y",
                "sessionID": "del-missing"
            }),
        )
        .await;
        assert!(not_found.is_error);
        assert_eq!(not_found.content, "Subagent session not found: del-missing");

        let unrelated_chat = ctx
            .store
            .create_child_chat(
                "ws-other",
                &dir.path().to_string_lossy(),
                "other",
                "test/parent",
                "other-parent",
            )
            .await
            .unwrap();
        let unrelated_id = unrelated_chat["id"].as_str().unwrap();
        let unrelated = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "x",
                "prompt": "y",
                "sessionID": unrelated_id
            }),
        )
        .await;
        assert!(unrelated.is_error);
        assert_eq!(
            unrelated.content,
            format!("Session {unrelated_id} is not a child of the current session")
        );
    }

    #[tokio::test]
    async fn subagent_tool_steers_a_running_child_and_keeps_inbox_row() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = subagent_context(dir.path()).await;
        let first = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "review",
                "prompt": "review this"
            }),
        )
        .await;
        assert!(!first.is_error, "{}", first.content);
        let child_id = first.metadata.as_ref().unwrap()["sessionID"]
            .as_str()
            .unwrap()
            .to_string();

        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let mut child_ctx = context(dir.path()).await;
        child_ctx.chat_id = child_id.clone();
        child_ctx.steering = steering.clone();
        child_ctx.depth = 1;
        crate::register_child_run(&child_ctx);

        let follow = subagent_tool(
            &ctx,
            &json!({
                "agent": "general",
                "description": "follow up",
                "prompt": "continue while running",
                "sessionID": child_id
            }),
        )
        .await;
        crate::unregister_child_run(&child_id);
        assert!(!follow.is_error, "{}", follow.content);
        assert_eq!(
            follow.metadata.as_ref().unwrap()["sessionID"],
            json!(child_id)
        );
        let queued: Vec<String> = steering
            .lock()
            .unwrap()
            .iter()
            .map(|input| input.text.clone())
            .collect();
        assert_eq!(queued, vec!["continue while running"]);
        let inputs = ctx.store.list_inputs(&child_id).await.unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].kind, "prompt");
        assert_eq!(inputs[0].delivery, "steer");
        assert_eq!(inputs[0].body, "continue while running");
        let store = AgentStore::open(dir.path()).await.unwrap();
        let record = store.by_chat(&child_id).await.unwrap().unwrap();
        let bodies: Vec<String> = store
            .messages(&record.id)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|message| message["body"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            bodies,
            vec!["You are a subagent spawned by another session.\nreview this"],
            "a live follow-up steers the run instead of queueing a mailbox row"
        );
    }

    #[tokio::test]
    async fn subagent_tool_rejects_depths_agents_and_models_like_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = subagent_context(dir.path()).await;

        let primary = subagent_tool(
            &ctx,
            &json!({
                "agent": "orchestrator",
                "description": "x",
                "prompt": "y"
            }),
        )
        .await;
        assert!(primary.is_error);
        assert_eq!(
            primary.content,
            "Agent orchestrator cannot run as a subagent"
        );

        let unknown = subagent_tool(
            &ctx,
            &json!({
                "agent": "nope",
                "description": "x",
                "prompt": "y"
            }),
        )
        .await;
        assert!(unknown.is_error);
        assert_eq!(unknown.content, "Unknown agent: nope");

        let failures = [
            (
                "not-a-ref",
                "Invalid model \"not-a-ref\". Use \"providerID/modelID\" or \"providerID/modelID#variant\".",
            ),
            (
                "test/missing",
                "Model \"test/missing\" is not available. Use the models tool to see what is available.",
            ),
            (
                "test/override#slow",
                "Variant \"slow\" is not available for \"test/override\". Available: fast.",
            ),
            (
                "test/plain#high",
                "Model \"test/plain\" has no variants. Omit the variant.",
            ),
            (
                "test/painter",
                "Model \"test/painter\" is an image model; subagents need a chat model. Use the models tool to find one.",
            ),
            (
                "test/classifier",
                "Model \"test/classifier\" is a decision model; subagents need a chat model. Use the models tool to find one.",
            ),
        ];
        for (model, expected) in failures {
            let out = subagent_tool(
                &ctx,
                &json!({
                    "agent": "general",
                    "description": "x",
                    "prompt": "y",
                    "model": model
                }),
            )
            .await;
            assert!(out.is_error, "{model} should fail");
            assert_eq!(out.content, expected, "{model}");
        }

        let mut deep = ctx;
        deep.depth = 2;
        let limited = subagent_tool(
            &deep,
            &json!({
                "agent": "general",
                "description": "x",
                "prompt": "y"
            }),
        )
        .await;
        assert!(limited.is_error);
        assert_eq!(
            limited.content,
            "Subagent depth limit reached (2). Increase \"experimental.subagent_depth\" to allow nested subagents."
        );
    }
}
