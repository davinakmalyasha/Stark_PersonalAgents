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
const MAX_DEPTH: i64 = 1;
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

async fn spawn_agent(ctx: &RunContext, args: &Value) -> Result<String, String> {
    let store = store(ctx).await?;
    let current = current(ctx, &store).await?;
    if current.depth >= MAX_DEPTH {
        return Err("Agent depth limit reached. Solve the task yourself.".to_string());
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

async fn close_tree(store: &AgentStore, agent: &AgentRecord) -> Result<(), String> {
    for child in store
        .list(Some(&agent.id))
        .await
        .map_err(|error| error.to_string())?
    {
        Box::pin(close_tree(store, &child)).await?;
    }
    crate::cancel_agent_run(&agent.id);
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
    close_tree(&store, &target).await?;
    Ok(json!({"previous_status": previous}).to_string())
}

/// Code Mode agents host implementation (`agent()`/`agent.start()`/`llm()`),
/// wired as the `codemode_agents_hook` on the run's tool context. Upstream
/// `CodeModeAgents.Implementation` runs screened subagent sessions and
/// single model calls; here they ride the same spawn/message/wait machinery
/// as the multi-agent tools. A `LIMIT:` error prefix marks a usage/rate
/// limit for the worker-side gate.
///
/// DIVERGES FROM vendor/opencode (packages/core/src/codemode-agents.ts):
/// the child is a plain Stark subagent session (no `structured_output`
/// tool): a schema answer is its final text parsed as JSON by the worker.
/// `model` overrides are parsed but the run's configured provider/model
/// serves the call (Stark has one active provider per run context).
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
            Ok(json!({
                "childSessionID": child.chat_id,
                "childAgentID": child.id,
            }))
        }
        "agent_wait" => {
            let data = &input;
            let agent_id = data
                .get("childAgentID")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let text = wait_agent_text(ctx, &agent_id).await?;
            // Upstream agent() stops anything the child left running.
            let _ = close_agent(ctx, &json!({"target": agent_id})).await;
            Ok(Value::String(text))
        }
        "agent_cancel" => {
            let agent_id = input
                .get("childAgentID")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let _ = close_agent(ctx, &json!({"target": agent_id})).await;
            Ok(Value::Null)
        }
        "agent_worker_start" => {
            let child = spawn_codemode_child(ctx, &input, Some("worker")).await?;
            Ok(json!({"id": child.chat_id, "childAgentID": child.id}))
        }
        "agent_worker_ask" => {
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
            let store = store(ctx).await?;
            if let Some(agent) = store.by_chat(&chat_id).await.map_err(|e| e.to_string())? {
                let _ = close_agent(ctx, &json!({"target": agent.id})).await;
            }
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
    let message = if worker.is_some() {
        "You are a Code Mode worker session. Acknowledge briefly in one short message, then wait for instructions."
            .to_string()
    } else {
        format!("{}{}", prompt, schema_suffix(input.get("schema")))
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
    agents
        .into_iter()
        .filter(|agent| agent.parent_id.as_deref() == Some(current.id.as_str()))
        .filter(|agent| agent.nickname == task_name || agent.path.ends_with(&task_name))
        .max_by_key(|agent| agent.created_at.clone())
        .ok_or_else(|| "Code Mode child session was not created".to_string())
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

async fn wait_agent_text(ctx: &RunContext, agent_id: &str) -> Result<String, String> {
    let store = store(ctx).await?;
    loop {
        let Some(agent) = store
            .get(agent_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Err(format!("unknown agent {agent_id}"));
        };
        if is_terminal(&agent.status) {
            return agent_final_text(ctx, &agent).await;
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err("cancelled by the user".to_string()),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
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
        if is_terminal(&fresh.status) && changed {
            return agent_final_text(ctx, &fresh).await;
        }
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err("cancelled by the user".to_string()),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

async fn codemode_worker_jobs(ctx: &RunContext, chat_id: &str) -> Value {
    let mut jobs: Vec<Value> = Vec::new();
    if let Ok(store) = stark_store::ShellStore::open(ctx.store.harness_root()).await
        && let Ok(records) = store.list_by_session(chat_id, 1_000).await
    {
        for record in records {
            if record.status != "running" {
                continue;
            }
            jobs.push(json!({
                "id": record.id,
                "kind": "shell",
                "title": record.command.chars().take(80).collect::<String>(),
                "command": record.command,
                "status": "running",
                "startedAt": record.started_ms,
            }));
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
            if stored.get("chat_id").and_then(Value::as_str) != Some(chat_id)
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
    let session = stark_providers::ProviderSession {
        session_id: &ctx.chat_id,
        affinity: &affinity,
        reasoning_effort: None,
        max_tokens: None,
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

pub async fn handle(ctx: &RunContext, name: &str, args: &Value) -> ToolOutcome {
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
        let started = codemode_agents_call(&ctx, "agent_start", &json!([{"prompt": "do it"}]))
            .await
            .expect("agent_start");
        let child_id = started["childAgentID"].as_str().unwrap().to_string();
        assert!(!started["childSessionID"].as_str().unwrap().is_empty());

        let store = AgentStore::open(dir.path()).await.unwrap();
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

        let waited =
            codemode_agents_call(&ctx, "agent_wait", &json!([started, {"prompt": "do it"}]))
                .await
                .expect("agent_wait");
        assert_eq!(waited, Value::String("child done".to_string()));
        // agent() stops anything the child left running: closed after wait.
        let closed = store.get(&child_id).await.unwrap().unwrap();
        assert_eq!(closed.status, "closed");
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
    async fn depth_limit_blocks_nested_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path()).await;
        ctx.depth = 1;
        let out = handle(
            &ctx,
            "spawn_agent",
            &json!({"task_name": "nested", "message": "no"}),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("depth limit"), "{}", out.content);
    }
}
