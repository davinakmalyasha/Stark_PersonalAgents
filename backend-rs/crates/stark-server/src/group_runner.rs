//! Group project runner.
//!
//! Owns the due-project loop, planning claims, worker claims and the item
//! lifecycle. Persistence and per-project transactions stay in `stark-store`.

use super::*;
use stark_core::groups::{GroupRunContext, GroupRunKind};

fn extract_json_object(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let candidate = if let Some(start) = trimmed.find("```json") {
        let rest = &trimmed[start + 7..];
        rest.split("```").next().unwrap_or(rest).trim()
    } else if let Some(start) = trimmed.find("```") {
        let rest = &trimmed[start + 3..];
        rest.split("```").next().unwrap_or(rest).trim()
    } else {
        trimmed
    };
    if let Ok(value) = serde_json::from_str::<Value>(candidate) {
        return Some(value);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    serde_json::from_str::<Value>(trimmed.get(start..=end)?).ok()
}

fn group_plan_prompt(detail: &Value) -> String {
    let members = detail["members"]
        .as_array()
        .map(|members| {
            members
                .iter()
                .map(|member| {
                    format!(
                        "- {} (agent {}, {} items assigned)",
                        member["display"].as_str().unwrap_or("Agent"),
                        member["agent_key"].as_str().unwrap_or("developer"),
                        member["assigned"].as_i64().unwrap_or(0)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let workspace = detail["workspace_path"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| detail["project"]["workspace_path"].as_str())
        .unwrap_or("");
    format!(
        r#"You are the planning lead for a group project. You do not do the work; you produce a precise, executable plan.

Project title: {title}
Goal:
{goal}

Work folder: {workspace}

Team:
{members}

Return ONE JSON object only, with no prose outside the code fence:
```json
{{
  "summary": "one short sentence",
  "milestones": [
    {{
      "title": "phase title",
      "detail": "what this phase delivers",
      "depends_on": ["id of an earlier milestone"],
      "items": [
        {{
          "title": "one concrete deliverable",
          "detail": "exactly what to do and where",
          "acceptance": ["a machine-checkable condition or a clearly manual check"],
          "owner": "exact team member display name or null",
          "priority": 0,
          "requires_approval": false
        }}
      ]
    }}
  ]
}}
```

Rules:
- 2-8 milestones, 1-8 items per milestone, ordered by dependency.
- Every item needs at least one acceptance criterion. Prefer concrete, verifiable checks.
- Assign each item to one member display name from the team. Balance the work.
- Coding items should name the files or directories they touch. If two items would edit the same files, put them in different milestones or sequence them with depends_on.
- Do not create a separate "make a plan" item. The plan is the output.
- Do not invent credentials, external access, or files that are not in the work folder.
- Mark `requires_approval: true` for anything destructive, external, paid, or publish/send-related.
- If the goal is ambiguous, make the smallest safe plan that produces a reviewable result."#,
        title = detail["project"]["title"].as_str().unwrap_or("Project"),
        goal = detail["project"]["goal"].as_str().unwrap_or(""),
        members = members,
        workspace = workspace,
    )
}

pub(crate) async fn run_group_planner(state: ServerState, groups: GroupStore, project_id: String) {
    let detail = match groups.detail(&project_id, 0).await {
        Ok(detail) => detail,
        Err(error) => {
            tracing::warn!("group {project_id} planner detail failed: {error}");
            let _ = groups.plan_failed(&project_id, &error).await;
            return;
        }
    };
    let cycle = detail["current_cycle"].as_i64().unwrap_or(1);
    let planner_key = detail["project"]["planner_agent"]
        .as_str()
        .unwrap_or("orchestrator");
    let registry = agent_registry(&state);
    let agent = registry
        .get(planner_key)
        .cloned()
        .or_else(|| registry.get("orchestrator").cloned());
    let Some(agent) = agent else {
        let _ = groups
            .plan_failed(&project_id, "no planner agent is configured")
            .await;
        return;
    };
    let provider = state.provider_for(&agent);
    let run_id = match groups
        .start_run(
            &project_id,
            cycle,
            None,
            None,
            &agent.key,
            None,
            None,
            "planning",
        )
        .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!("group {project_id} planner run row failed: {error}");
            let _ = groups.plan_failed(&project_id, &error).await;
            return;
        }
    };
    let prompt = group_plan_prompt(&detail);
    let session_key = format!("group-plan-{}", project_id.replace([':', '/', '\\'], "-"));
    let native_options = stark_core::plugins::resolve_native_options_for(
        &state.harness_root,
        &agent.provider,
        &agent.model,
        None,
    );
    let cache_ttl = stark_core::plugins::resolve_cache_ttl(
        &state.harness_root,
        &agent.provider,
        &agent.model,
        None,
    );
    let session = ProviderSession {
        session_id: &session_key,
        affinity: &session_key,
        reasoning_effort: agent.thinking.as_deref(),
        max_tokens: None,
        text_verbosity: None,
        native: native_options.as_ref(),
        cache_ttl: cache_ttl.as_deref(),
    };
    let messages = vec![
        ChatMessage::system(
            "You are a meticulous project planner. Return only the requested JSON. Never claim work was performed.",
        ),
        ChatMessage::user(prompt),
    ];
    let result = tokio::time::timeout(
        Duration::from_secs(180),
        provider.complete_text_for_session(&messages, 0.2, session),
    )
    .await;
    match result {
        Ok(Ok(completion)) => {
            let usage = completion.usage;
            let costs = stark_core::session_usage::resolve_model_costs_for(
                &state.harness_root,
                &agent.provider,
                &agent.model,
                None,
            );
            let recorded = stark_core::session_usage::record(&usage, &costs);
            let tokens = recorded.tokens;
            let input_tokens = tokens.prompt() as i64;
            let output_tokens = tokens.output.saturating_add(tokens.reasoning) as i64;
            let cost_usd = recorded.cost;
            let parsed = extract_json_object(&completion.text);
            let applied = match parsed {
                Some(plan) => groups.apply_plan(&project_id, &plan).await,
                None => Err("planner did not return valid JSON".to_string()),
            };
            match applied {
                Ok(()) => {
                    let _ = groups
                        .finish_run(
                            &project_id,
                            &run_id,
                            "complete",
                            input_tokens,
                            output_tokens,
                            cost_usd,
                            Some(&completion.text),
                            None,
                        )
                        .await;
                }
                Err(error) => {
                    let _ = groups
                        .finish_run(
                            &project_id,
                            &run_id,
                            "failed",
                            input_tokens,
                            output_tokens,
                            cost_usd,
                            Some(&completion.text),
                            Some(&error),
                        )
                        .await;
                    let _ = groups.plan_failed(&project_id, &error).await;
                }
            }
        }
        Ok(Err(error)) => {
            let message = format!("planner provider failed: {error}");
            let _ = groups
                .finish_run(
                    &project_id,
                    &run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&message),
                )
                .await;
            let _ = groups.plan_failed(&project_id, &message).await;
        }
        Err(_) => {
            let message = "planner timed out after 180 seconds".to_string();
            let _ = groups
                .finish_run(
                    &project_id,
                    &run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&message),
                )
                .await;
            let _ = groups.plan_failed(&project_id, &message).await;
        }
    }
}

async fn group_workspace(
    state: &ServerState,
    groups: &GroupStore,
    detail: &Value,
) -> Result<PathBuf, String> {
    let stored = detail["workspace_path"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            detail["project"]["workspace_path"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
        });
    if let Some(path) = stored.filter(|path| path.is_dir()) {
        return Ok(path);
    }
    let origin = detail["project"]["origin_workspace_id"]
        .as_str()
        .filter(|value| !value.is_empty());
    if let Some(origin) = origin
        && stark_store::canonical_workspace_id(origin) != stark_store::HARNESS_WORKSPACE_ID
        && let Some(record) = state.registry.get(origin)
        && FsPath::new(&record.path).is_dir()
    {
        let _ = groups
            .set_workspace_path(detail["id"].as_str().unwrap_or(""), &record.path)
            .await;
        return Ok(PathBuf::from(record.path));
    }
    // Legacy projects created before workspace_path existed have no origin
    // folder to resolve. They may run in their state folder until the owner
    // relinks them; new projects always need a real workspace.
    if let Some(path) = detail["path"]
        .as_str()
        .filter(|path| FsPath::new(path).is_dir())
    {
        return Ok(PathBuf::from(path));
    }
    Err("project workspace is missing; relink the work folder in settings".to_string())
}

#[allow(clippy::too_many_arguments)]
async fn ensure_member_chat(
    state: &ServerState,
    groups: &GroupStore,
    detail: &Value,
    project_id: &str,
    member_id: &str,
    display: &str,
    agent: &EffectiveAgent,
    workspace_id: &str,
    workspace: &FsPath,
) -> Result<String, String> {
    if let Some(chat_id) = groups.member_chat_id(project_id, member_id).await
        && state
            .store
            .get_chat(&chat_id)
            .await
            .ok()
            .flatten()
            .is_some()
    {
        return Ok(chat_id);
    }
    let title = format!(
        "Group: {} · {}",
        detail["project"]["title"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or("Project"),
        display
    );
    let chat = state
        .store
        .create_chat(
            workspace_id,
            workspace.to_string_lossy().as_ref(),
            &title,
            &agent.model,
        )
        .await
        .map_err(|error| error.to_string())?;
    let chat_id = chat["id"].as_str().unwrap_or_default().to_string();
    let _ = state
        .store
        .set_chat_agent_with_hash(&chat_id, &agent.key, Some(&agent.definition_hash))
        .await;
    let _ = groups
        .set_member_chat_id(project_id, member_id, &chat_id)
        .await;
    Ok(chat_id)
}

#[allow(clippy::too_many_arguments)]
async fn ensure_supervisor_chat(
    state: &ServerState,
    groups: &GroupStore,
    detail: &Value,
    project_id: &str,
    agent: &EffectiveAgent,
    workspace_id: &str,
    workspace: &FsPath,
) -> Result<String, String> {
    if let Some(chat_id) = groups.supervisor_chat_id(project_id).await
        && state
            .store
            .get_chat(&chat_id)
            .await
            .ok()
            .flatten()
            .is_some()
    {
        return Ok(chat_id);
    }
    let title = format!(
        "Group: {} · Orchestrator",
        detail["project"]["title"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or("Project")
    );
    let chat = state
        .store
        .create_chat(
            workspace_id,
            workspace.to_string_lossy().as_ref(),
            &title,
            &agent.model,
        )
        .await
        .map_err(|error| error.to_string())?;
    let chat_id = chat["id"].as_str().unwrap_or_default().to_string();
    let _ = state
        .store
        .set_chat_agent_with_hash(&chat_id, &agent.key, Some(&agent.definition_hash))
        .await;
    let _ = groups.set_supervisor_chat_id(project_id, &chat_id).await;
    Ok(chat_id)
}

fn board_digest(detail: &Value) -> String {
    let mut lines = vec![format!(
        "Project: {} — status {} / plan {}",
        detail["project"]["title"].as_str().unwrap_or("Project"),
        detail["project"]["status"].as_str().unwrap_or("unknown"),
        detail["project"]["plan_status"].as_str().unwrap_or("none")
    )];
    lines.push("Milestones:".to_string());
    for milestone in detail["milestones"].as_array().into_iter().flatten() {
        lines.push(format!(
            "- [{}] {} ({}, v{})",
            milestone["status"].as_str().unwrap_or(""),
            milestone["title"].as_str().unwrap_or(""),
            milestone["id"].as_str().unwrap_or(""),
            milestone["version"].as_i64().unwrap_or(0)
        ));
    }
    lines.push("Items:".to_string());
    for item in detail["items"].as_array().into_iter().flatten() {
        lines.push(format!(
            "- [{}] {} ({}) owner={}",
            item["status"].as_str().unwrap_or(""),
            item["title"].as_str().unwrap_or(""),
            item["id"].as_str().unwrap_or(""),
            item["owner_member"].as_str().unwrap_or("unassigned")
        ));
    }
    lines.join("\n")
}

fn message_lines(messages: &[Value], limit: usize) -> String {
    if messages.is_empty() {
        return "No new messages.".to_string();
    }
    messages
        .iter()
        .rev()
        .take(limit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|message| {
            format!(
                "- #{} {} → {} [{} / {}]: {}",
                message["seq"].as_i64().unwrap_or(0),
                message["from"].as_str().unwrap_or("unknown"),
                message["to"].as_str().unwrap_or("all"),
                message["kind"].as_str().unwrap_or("note"),
                message["intent"].as_str().unwrap_or("note"),
                message["body"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(1_500)
                    .collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn group_chat_prompt(
    detail: &Value,
    display: &str,
    unread: &[Value],
    recent: &[Value],
    kind: &str,
) -> String {
    let role = if kind == "standup" {
        "You are running the team standup. Review the board and the inbox, accept or reject milestone proposals, unblock stalled work, and message the people who need to act. Do not do item work and do not edit files."
    } else if kind == "supervisor" {
        "You are the Orchestrator in the group chat. Answer the owner or a member, inspect the board when useful, accept or reject milestone proposals, and message the people who need to act. Do not do item work and do not edit files."
    } else {
        "You are in the group chat, not working a board item. Answer the sender, ask a precise question if you need one, and use group_send when you need to reach another teammate. Do not do item work and do not edit files."
    };
    format!(
        "You are {display}, a participant in the group project \"{project}\".\n\n{role}\n\n{board}\n\nRecent group room (oldest first):\n{recent}\n\nMessages addressed to you since your last turn:\n{unread}\n\nRules:\n- Reply briefly and concretely. Do not claim work you did not do.\n- If the project status is plan_ready, the plan is parked until the owner starts it. Never say work is underway, never promise \"final polish\", and never invent another plan. Tell the owner to press Start team (or type start).\n- Your final message is posted to the group chat automatically unless you already sent with group_send.\n- Use group_send(to=[...], intent=ask|handoff|inform) to message a teammate or the owner.\n- If this is FYI and no reply is needed, answer exactly [SILENT].\n- Never message yourself. Keep the conversation moving; do not repeat the same status.",
        project = detail["project"]["title"].as_str().unwrap_or("Project"),
        board = board_digest(detail),
        recent = message_lines(recent, 12),
        unread = message_lines(unread, 20),
    )
}

fn group_member_runtime(
    registry: &AgentRegistry,
    owner: &str,
    detail: &Value,
) -> Option<EffectiveAgent> {
    let owner = owner.trim();
    if owner.is_empty() {
        return None;
    }
    // Agent names and aliases live in one registry, so custom agents resolve
    // here exactly like built-ins.
    if let Some(agent) = registry.get(owner) {
        return Some(agent.clone());
    }
    let members = detail.get("members").and_then(Value::as_array)?;
    for member in members {
        let matches = ["name", "display", "kind", "derived_from"]
            .iter()
            .filter_map(|key| member.get(*key).and_then(Value::as_str))
            .any(|value| value.eq_ignore_ascii_case(owner));
        if !matches {
            continue;
        }
        for key in ["kind", "derived_from", "name", "display"] {
            if let Some(candidate) = member.get(key).and_then(Value::as_str)
                && let Some(agent) = registry.get(candidate)
            {
                return Some(agent.clone());
            }
        }
    }
    None
}

pub(crate) fn group_item_runtime(
    registry: &AgentRegistry,
    item: &Value,
    detail: &Value,
) -> Result<EffectiveAgent, String> {
    if let Some(member) = item.get("member") {
        for key in ["agent_key", "id", "display", "name"] {
            if let Some(candidate) = member.get(key).and_then(Value::as_str)
                && let Some(agent) = registry.get(candidate)
            {
                return Ok(agent.clone());
            }
        }
    }
    let owner_member_id = item
        .get("owner_member_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !owner_member_id.is_empty()
        && let Some(members) = detail.get("members").and_then(Value::as_array)
    {
        for member in members {
            if member.get("id").and_then(Value::as_str) == Some(owner_member_id) {
                for key in ["agent_key", "display", "id"] {
                    if let Some(candidate) = member.get(key).and_then(Value::as_str)
                        && let Some(agent) = registry.get(candidate)
                    {
                        return Ok(agent.clone());
                    }
                }
            }
        }
    }
    let owner = item
        .get("owner_member")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if owner.is_empty() {
        return registry
            .get("developer")
            .cloned()
            .ok_or_else(|| "the developer agent is unavailable".to_string());
    }
    group_member_runtime(registry, owner, detail)
        .ok_or_else(|| format!("owner_member '{owner}' does not match an agent"))
}

pub(crate) async fn run_group_item(
    state: ServerState,
    groups: GroupStore,
    project_id: String,
    item: Value,
) {
    let item_id = item["id"].as_str().unwrap_or("").to_string();
    // The claim is a lease. If the item was released or reassigned after the
    // loop spawned this task, the stale worker must not run it.
    if let Ok(current) = groups.item(&project_id, &item_id).await {
        let claimed_owner = item["lease_owner"].as_str().unwrap_or("");
        let live_owner = current["lease_owner"].as_str().unwrap_or("");
        if current["status"] != "doing"
            || (!claimed_owner.is_empty() && claimed_owner != live_owner)
        {
            tracing::debug!(
                "group {project_id} item {item_id} lease changed; skipping stale worker"
            );
            return;
        }
    }
    // Pre-run approval gate: a flagged item parks for the owner instead of
    // executing. Approval returns it to todo, so the loop picks it up again.
    let wants_approval = item
        .get("requires_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || item
            .get("tags")
            .and_then(Value::as_array)
            .is_some_and(|tags| {
                tags.iter().any(|tag| {
                    tag.as_str().is_some_and(|tag| {
                        tag.eq_ignore_ascii_case("needs-approval")
                            || tag.eq_ignore_ascii_case("needs_approval")
                    })
                })
            });
    if wants_approval {
        if let Err(error) = groups
            .park_for_approval(
                &project_id,
                &item_id,
                "owner approval required before work starts",
            )
            .await
        {
            tracing::warn!("group {project_id} item {item_id} park failed: {error}");
        }
        return;
    }
    let detail = match groups.detail(&project_id, 0).await {
        Ok(detail) => detail,
        Err(error) => {
            tracing::warn!("group {project_id} item lookup failed: {error}");
            return;
        }
    };
    let origin_workspace_id = detail["project"]["origin_workspace_id"]
        .as_str()
        .unwrap_or("");
    let workspace_id = if origin_workspace_id.is_empty() {
        stark_store::HARNESS_WORKSPACE_ID.to_string()
    } else {
        origin_workspace_id.to_string()
    };
    let workspace = match group_workspace(&state, &groups, &detail).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = groups
                .finish_item_with_usage(&project_id, &item_id, false, &error, 0, 0, 0.0, None)
                .await;
            if notify_group_origin(
                &state,
                &groups,
                &project_id,
                &item_id,
                item["title"].as_str().unwrap_or("item"),
                false,
                &error,
            )
            .await
            {
                let _ = groups.mark_notified(&project_id, &item_id).await;
            }
            return;
        }
    };
    let registry = agent_registry(&state);
    let agent = match group_item_runtime(&registry, &item, &detail) {
        Ok(agent) => agent,
        Err(error) => {
            let _ = groups
                .finish_item_with_usage(&project_id, &item_id, false, &error, 0, 0, 0.0, None)
                .await;
            return;
        }
    };
    let member = item.get("member").cloned().unwrap_or_else(|| json!({}));
    let member_id = member
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| item.get("owner_member_id").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let member_display = member
        .get("display")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&agent.display)
        .to_string();
    let cycle = item["cycle"].as_i64().unwrap_or(1);
    let effective = Arc::new(agent.clone());
    let model = effective.model.clone();
    let provider = state.provider_for(&effective);
    let chat_id = match ensure_member_chat(
        &state,
        &groups,
        &detail,
        &project_id,
        &member_id,
        &member_display,
        &agent,
        &workspace_id,
        &workspace,
    )
    .await
    {
        Ok(chat_id) => chat_id,
        Err(error) => {
            let message = format!("Could not create the worker chat: {error}");
            let _ = groups
                .finish_item_with_usage(&project_id, &item_id, false, &message, 0, 0, 0.0, None)
                .await;
            return;
        }
    };
    let (tx, _) = broadcast::channel(RUN_EVENT_CAPACITY);
    let cancel = CancellationToken::new();
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    let follow_up = Arc::new(Mutex::new(VecDeque::new()));
    let agent_run_id = Checkpoint::next_run_id();
    let latest = Arc::new(Mutex::new(None));
    if let Err(error) = state.runs.claim(
        &chat_id,
        RunClaim {
            run_id: agent_run_id.clone(),
            latest: latest.clone(),
            cancel: cancel.clone(),
            tx: tx.clone(),
            steering: steering.clone(),
            follow_up: follow_up.clone(),
            workspace_path: workspace.to_string_lossy().to_string(),
            command: None,
        },
    ) {
        if error == ClaimError::ShuttingDown {
            let _ = groups
                .release_item(&project_id, &item_id, "server shutting down")
                .await;
            return;
        }
        let message = error.message();
        let _ = groups.release_item(&project_id, &item_id, &message).await;
        return;
    }

    let group_run_id = match groups
        .start_run(
            &project_id,
            cycle,
            Some(&item_id),
            Some(&member_id),
            &agent.key,
            Some(&chat_id),
            Some(&agent_run_id),
            "item",
        )
        .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!("group {project_id} run row failed: {error}");
            state.runs.finish(&chat_id, None);
            let _ = groups.release_item(&project_id, &item_id, &error).await;
            return;
        }
    };

    let checkpoint = Checkpoint::begin_with_run_id(&chat_id, &workspace, agent_run_id.clone());
    if workspace != state.harness_root {
        let snapshot = checkpoint.clone();
        let _ = tokio::task::spawn_blocking(move || snapshot.snapshot_all()).await;
    }
    let ctx = RunContext {
        group: Some(GroupRunContext {
            store_root: groups.root().to_path_buf(),
            project_id: project_id.clone(),
            member_id: Some(member_id.clone()),
            display: member_display.clone(),
            agent_key: agent.key.to_string(),
            item_id: Some(item_id.clone()),
            run_id: Some(agent_run_id.clone()),
            trigger_seq: None,
            depth: 0,
            kind: GroupRunKind::Item,
        }),
        chat_id: chat_id.clone(),
        workspace_id,
        workspace: workspace.clone(),
        role: Some(member_display.clone()),
        scope: agent.key.to_string(),
        depth: 0,
        file_access: agent_access_for(&agent, 0, false),
        model,
        temperature: 0.2,
        images: Vec::new(),
        provider,
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx,
        latest: latest.clone(),
        steering,
        follow_up,
        checkpoint: Some(checkpoint.clone()),
        cancel,
        config: Some(effective.clone()),
        on_job_done: None,
        permission_asker: Some(state.permissions.clone()),
        message_id: None,
        tool_call_id: None,
    };
    // Read the member's unread mail for this attempt. The cursor advances only
    // on a terminal write, so a crash replays the message for the retry.
    let pending = groups
        .unread_for_member(&project_id, &member_id, 20)
        .await
        .unwrap_or_default();
    let message_block = message_lines(&pending, 20);
    let delivered = pending
        .iter()
        .filter_map(|message| message["seq"].as_i64())
        .collect::<Vec<_>>();
    let acceptance =
        serde_json::to_string_pretty(&item["acceptance"]).unwrap_or_else(|_| "[]".to_string());
    let team = detail["members"]
        .as_array()
        .map(|members| {
            members
                .iter()
                .map(|member| {
                    format!(
                        "- {} ({})",
                        member["display"].as_str().unwrap_or("Agent"),
                        member["agent_key"].as_str().unwrap_or("developer")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let prompt = format!(
        r#"You are {display}, one member of a group project. Work only on this item.

Project: {project}
Goal:
{goal}

Cycle: {cycle}
Milestone: {milestone}
Item: {item}
Details:
{detail}

Acceptance criteria (all must be met):
{acceptance}

Team:
{team}

Shared board:
{board}

Messages from the owner/team since your last turn:
{messages}

Rules:
- Work inside the project workspace: {workspace}
- Do not edit or read the project's metadata folder (.deep_agents/groups).
- Inspect before editing. Report the exact files changed and evidence for each acceptance criterion.
- If you cannot complete the item, say exactly what blocked you; do not claim success.
- Work only on this item. Do not start other team members' items.
- You can message a teammate or the owner with group_send; asked/handoff messages wake them. Use it for a real dependency, not chatter.
- Use group_board to see milestones another agent added, and group_milestone to propose a missing milestone."#,
        display = member_display,
        project = item["title_project"]
            .as_str()
            .or_else(|| detail["project"]["title"].as_str())
            .unwrap_or("Project"),
        goal = detail["project"]["goal"].as_str().unwrap_or(""),
        cycle = cycle,
        milestone = item["milestone_title"].as_str().unwrap_or(""),
        item = item["title"].as_str().unwrap_or(""),
        detail = item["detail"].as_str().unwrap_or(""),
        acceptance = acceptance,
        team = team,
        board = board_digest(&detail),
        messages = message_block,
        workspace = workspace.display(),
    );
    let result = run_agent(ctx, prompt).await;
    checkpoint.finalize();
    let state_snapshot = latest.lock().ok().and_then(|guard| guard.clone());
    let aborted = state_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.active_node == "aborted");
    let usage = state_snapshot
        .as_ref()
        .map(|snapshot| snapshot.token_usage.clone())
        .unwrap_or_default();
    let input_tokens = usage.total_input_tokens as i64;
    let output_tokens = usage.total_output_tokens as i64;
    let cost_usd = usage.total_cost;
    let transcript_report = state
        .store
        .history(&chat_id, 12)
        .await
        .ok()
        .and_then(|history| {
            history
                .iter()
                .rev()
                .find(|message| message.role == "assistant" && !message.content.trim().is_empty())
                .map(|message| message.content.chars().take(12_000).collect::<String>())
        });
    let report = transcript_report
        .or_else(|| {
            state_snapshot
                .as_ref()
                .map(|snapshot| {
                    let output = snapshot.outputs.to_string();
                    if output == "null" || output == "{}" {
                        snapshot.live_terminal_log.clone()
                    } else {
                        output
                    }
                })
                .filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if result.is_ok() {
                "Agent completed the item.".to_string()
            } else {
                String::new()
            }
        });
    let success = result.is_ok() && !aborted;
    let output = match result {
        Ok(()) if success => format!("Worker chat: {chat_id}\n\n{report}"),
        Ok(()) => "Agent run was aborted.".to_string(),
        Err(error) => error.to_string(),
    };
    if aborted {
        state.runs.finish(&chat_id, state_snapshot);
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                input_tokens,
                output_tokens,
                cost_usd,
                Some(&report),
                Some("cancelled by owner"),
            )
            .await;
        let _ = groups
            .release_item(&project_id, &item_id, "agent run cancelled")
            .await;
        // The worker was cancelled before completing; keep the owner's
        // messages available for the next attempt.
        let _ = groups
            .release_message_leases(&project_id, &agent_run_id)
            .await;
        return;
    }
    // Post-run acceptance verification: machine-checkable criteria must hold
    // before the item counts as done; `manual` criteria park it for the owner.
    let (success, output) = if success {
        let verdict = evaluate_acceptance(&workspace, &item["acceptance"]);
        if !verdict.failed.is_empty() {
            (
                false,
                format!(
                    "Acceptance verification failed: {}\n\nAgent report:\n{output}",
                    verdict.summary()
                ),
            )
        } else if !verdict.needs_human.is_empty() {
            let reason = format!("manual acceptance check needed: {}", verdict.summary());
            state.runs.finish(&chat_id, state_snapshot);
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "complete",
                    input_tokens,
                    output_tokens,
                    cost_usd,
                    Some(&report),
                    None,
                )
                .await;
            if let Err(error) = groups
                .park_for_approval(&project_id, &item_id, &reason)
                .await
            {
                tracing::warn!("group {project_id} item {item_id} park failed: {error}");
            }
            let _ = groups.consume_messages(&project_id, &delivered).await;
            if let Some(seq) = delivered.iter().max() {
                let _ = groups.mark_member_read(&project_id, &member_id, *seq).await;
            }
            return;
        } else {
            (
                true,
                format!("{output}\n\nVerification: {}", verdict.summary()),
            )
        }
    } else {
        (success, output)
    };
    state.runs.finish(&chat_id, state_snapshot);
    let _ = groups
        .finish_run(
            &project_id,
            &group_run_id,
            if success { "complete" } else { "failed" },
            input_tokens,
            output_tokens,
            cost_usd,
            Some(&report),
            if success { None } else { Some(&output) },
        )
        .await;
    let canvas_report = output.clone();
    let canvas_status = if success { "complete" } else { "failed" };
    spawn_canvas_notification(
        state.clone(),
        format!("group:{project_id}"),
        canvas_report,
        canvas_status,
    );
    if let Err(error) = groups
        .finish_item_with_ack(
            &project_id,
            &item_id,
            success,
            &output,
            input_tokens,
            output_tokens,
            cost_usd,
            Some(&agent_run_id),
            &delivered,
        )
        .await
    {
        tracing::warn!("group {project_id} item finish failed: {error}");
    }
    if notify_group_origin(
        &state,
        &groups,
        &project_id,
        item["id"].as_str().unwrap_or(""),
        item["title"].as_str().unwrap_or("item"),
        success,
        &output,
    )
    .await
    {
        let _ = groups
            .mark_notified(&project_id, item["id"].as_str().unwrap_or(""))
            .await;
    }
}

pub(crate) async fn run_group_chat(
    state: ServerState,
    groups: GroupStore,
    project_id: String,
    member_id: String,
    group_run_id: String,
    trigger_seq: i64,
    depth: i64,
) {
    let detail = match groups.detail(&project_id, 60).await {
        Ok(detail) => detail,
        Err(error) => {
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&error),
                )
                .await;
            return;
        }
    };
    let Some(profile) = groups
        .member_profile(&project_id, &member_id)
        .await
        .ok()
        .flatten()
    else {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "failed",
                0,
                0,
                0.0,
                None,
                Some("member is no longer active"),
            )
            .await;
        return;
    };
    let display = profile["display"].as_str().unwrap_or("Member").to_string();
    let agent_key = profile["agent_key"]
        .as_str()
        .unwrap_or("developer")
        .to_string();
    let registry = agent_registry(&state);
    let Some(agent) = registry.get(&agent_key).cloned() else {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "failed",
                0,
                0,
                0.0,
                None,
                Some(&format!("agent '{agent_key}' is unavailable")),
            )
            .await;
        return;
    };
    let workspace = match group_workspace(&state, &groups, &detail).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&error),
                )
                .await;
            return;
        }
    };
    let workspace_id = detail["project"]["origin_workspace_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(stark_store::HARNESS_WORKSPACE_ID)
        .to_string();
    let chat_id = match ensure_member_chat(
        &state,
        &groups,
        &detail,
        &project_id,
        &member_id,
        &display,
        &agent,
        &workspace_id,
        &workspace,
    )
    .await
    {
        Ok(chat_id) => chat_id,
        Err(error) => {
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&error),
                )
                .await;
            return;
        }
    };
    let _ = groups
        .set_run_chat(&project_id, &group_run_id, &chat_id)
        .await;
    let unread = groups
        .unread_for_member(&project_id, &member_id, 20)
        .await
        .unwrap_or_default();
    if unread.is_empty() {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                0,
                0,
                0.0,
                None,
                Some("no unread messages"),
            )
            .await;
        return;
    }
    let recent = detail["messages"]
        .as_array()
        .map(|messages| {
            let start = messages.len().saturating_sub(12);
            messages[start..].to_vec()
        })
        .unwrap_or_default();
    let prompt = group_chat_prompt(&detail, &display, &unread, &recent, "member");
    let effective = Arc::new(agent.clone());
    let provider = state.provider_for(&effective);
    let model = effective.model.clone();
    let (tx, _) = broadcast::channel(RUN_EVENT_CAPACITY);
    let cancel = CancellationToken::new();
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    let follow_up = Arc::new(Mutex::new(VecDeque::new()));
    let agent_run_id = Checkpoint::next_run_id();
    let latest = Arc::new(Mutex::new(None));
    let _ = groups
        .set_run_agent_run_id(&project_id, &group_run_id, &agent_run_id)
        .await;
    if let Err(error) = state.runs.claim(
        &chat_id,
        RunClaim {
            run_id: agent_run_id.clone(),
            latest: latest.clone(),
            cancel: cancel.clone(),
            tx: tx.clone(),
            steering: steering.clone(),
            follow_up: follow_up.clone(),
            workspace_path: workspace.to_string_lossy().to_string(),
            command: None,
        },
    ) {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                0,
                0,
                0.0,
                None,
                Some(&error.message()),
            )
            .await;
        return;
    }
    let ctx = RunContext {
        group: Some(GroupRunContext {
            store_root: groups.root().to_path_buf(),
            project_id: project_id.clone(),
            member_id: Some(member_id.clone()),
            display: display.clone(),
            agent_key: agent.key.to_string(),
            item_id: None,
            run_id: Some(agent_run_id.clone()),
            trigger_seq: Some(trigger_seq),
            depth,
            kind: GroupRunKind::Chat,
        }),
        chat_id: chat_id.clone(),
        workspace_id,
        workspace: workspace.clone(),
        role: Some(display.clone()),
        scope: agent.key.to_string(),
        depth: 0,
        file_access: stark_core::FileAccess::Read,
        model,
        temperature: 0.4,
        images: Vec::new(),
        provider,
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx,
        latest: latest.clone(),
        steering,
        follow_up,
        checkpoint: None,
        cancel,
        config: Some(effective.clone()),
        on_job_done: None,
        permission_asker: Some(state.permissions.clone()),
        message_id: None,
        tool_call_id: None,
    };
    let result = run_agent(ctx, prompt).await;
    let state_snapshot = latest.lock().ok().and_then(|guard| guard.clone());
    let aborted = state_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.active_node == "aborted");
    let usage = state_snapshot
        .as_ref()
        .map(|snapshot| snapshot.token_usage.clone())
        .unwrap_or_default();
    let input_tokens = usage.total_input_tokens as i64;
    let output_tokens = usage.total_output_tokens as i64;
    let cost_usd = usage.total_cost;
    let report = state
        .store
        .history(&chat_id, 8)
        .await
        .ok()
        .and_then(|history| {
            history
                .iter()
                .rev()
                .find(|message| message.role == "assistant" && !message.content.trim().is_empty())
                .map(|message| message.content.chars().take(8_000).collect::<String>())
        })
        .unwrap_or_default();
    state.runs.finish(&chat_id, state_snapshot);
    if aborted {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                input_tokens,
                output_tokens,
                cost_usd,
                Some(&report),
                Some("cancelled by owner"),
            )
            .await;
        return;
    }
    let status = if result.is_ok() { "complete" } else { "failed" };
    if result.is_ok()
        && groups
            .messages_sent_by_run(&project_id, &agent_run_id)
            .await
            == 0
    {
        post_group_auto_reply(
            &groups,
            &project_id,
            Some(&member_id),
            &display,
            "member",
            &unread,
            &report,
            depth,
            &agent_run_id,
        )
        .await;
    }
    if let Some(seq) = unread
        .iter()
        .filter_map(|message| message["seq"].as_i64())
        .max()
    {
        let _ = groups.mark_member_read(&project_id, &member_id, seq).await;
    }
    let _ = groups
        .finish_run(
            &project_id,
            &group_run_id,
            status,
            input_tokens,
            output_tokens,
            cost_usd,
            Some(&report),
            if result.is_ok() { None } else { Some(&report) },
        )
        .await;
}

pub(crate) async fn run_group_supervisor(
    state: ServerState,
    groups: GroupStore,
    project_id: String,
    group_run_id: String,
    kind: &str,
    trigger_seq: i64,
) {
    let detail = match groups.detail(&project_id, 60).await {
        Ok(detail) => detail,
        Err(error) => {
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&error),
                )
                .await;
            return;
        }
    };
    let planner_key = detail["project"]["planner_agent"]
        .as_str()
        .unwrap_or("orchestrator");
    let registry = agent_registry(&state);
    let Some(agent) = registry
        .get(planner_key)
        .cloned()
        .or_else(|| registry.get("orchestrator").cloned())
    else {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "failed",
                0,
                0,
                0.0,
                None,
                Some("no supervisor agent is configured"),
            )
            .await;
        return;
    };
    let workspace = match group_workspace(&state, &groups, &detail).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&error),
                )
                .await;
            return;
        }
    };
    let workspace_id = detail["project"]["origin_workspace_id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(stark_store::HARNESS_WORKSPACE_ID)
        .to_string();
    let chat_id = match ensure_supervisor_chat(
        &state,
        &groups,
        &detail,
        &project_id,
        &agent,
        &workspace_id,
        &workspace,
    )
    .await
    {
        Ok(chat_id) => chat_id,
        Err(error) => {
            let _ = groups
                .finish_run(
                    &project_id,
                    &group_run_id,
                    "failed",
                    0,
                    0,
                    0.0,
                    None,
                    Some(&error),
                )
                .await;
            return;
        }
    };
    let _ = groups
        .set_run_chat(&project_id, &group_run_id, &chat_id)
        .await;
    let unread = groups
        .unread_for_supervisor(&project_id, 20)
        .await
        .unwrap_or_default();
    if kind != "standup" && unread.is_empty() {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                0,
                0,
                0.0,
                None,
                Some("no unread messages"),
            )
            .await;
        return;
    }
    let recent = detail["messages"]
        .as_array()
        .map(|messages| {
            let start = messages.len().saturating_sub(16);
            messages[start..].to_vec()
        })
        .unwrap_or_default();
    let prompt = group_chat_prompt(&detail, "Orchestrator", &unread, &recent, kind);
    let effective = Arc::new(agent.clone());
    let provider = state.provider_for(&effective);
    let model = effective.model.clone();
    let (tx, _) = broadcast::channel(RUN_EVENT_CAPACITY);
    let cancel = CancellationToken::new();
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    let follow_up = Arc::new(Mutex::new(VecDeque::new()));
    let agent_run_id = Checkpoint::next_run_id();
    let latest = Arc::new(Mutex::new(None));
    let _ = groups
        .set_run_agent_run_id(&project_id, &group_run_id, &agent_run_id)
        .await;
    if let Err(error) = state.runs.claim(
        &chat_id,
        RunClaim {
            run_id: agent_run_id.clone(),
            latest: latest.clone(),
            cancel: cancel.clone(),
            tx: tx.clone(),
            steering: steering.clone(),
            follow_up: follow_up.clone(),
            workspace_path: workspace.to_string_lossy().to_string(),
            command: None,
        },
    ) {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                0,
                0,
                0.0,
                None,
                Some(&error.message()),
            )
            .await;
        return;
    }
    let ctx = RunContext {
        group: Some(GroupRunContext {
            store_root: groups.root().to_path_buf(),
            project_id: project_id.clone(),
            member_id: None,
            display: "Orchestrator".to_string(),
            agent_key: agent.key.to_string(),
            item_id: None,
            run_id: Some(agent_run_id.clone()),
            trigger_seq: Some(trigger_seq),
            depth: 0,
            kind: if kind == "standup" {
                GroupRunKind::Standup
            } else {
                GroupRunKind::Supervisor
            },
        }),
        chat_id: chat_id.clone(),
        workspace_id,
        workspace: workspace.clone(),
        role: Some("Orchestrator".to_string()),
        scope: agent.key.to_string(),
        depth: 0,
        file_access: stark_core::FileAccess::Read,
        model,
        temperature: 0.3,
        images: Vec::new(),
        provider,
        store: state.store.clone(),
        questions: state.questions.clone(),
        tx,
        latest: latest.clone(),
        steering,
        follow_up,
        checkpoint: None,
        cancel,
        config: Some(effective.clone()),
        on_job_done: None,
        permission_asker: Some(state.permissions.clone()),
        message_id: None,
        tool_call_id: None,
    };
    let result = run_agent(ctx, prompt).await;
    let state_snapshot = latest.lock().ok().and_then(|guard| guard.clone());
    let aborted = state_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.active_node == "aborted");
    let usage = state_snapshot
        .as_ref()
        .map(|snapshot| snapshot.token_usage.clone())
        .unwrap_or_default();
    let input_tokens = usage.total_input_tokens as i64;
    let output_tokens = usage.total_output_tokens as i64;
    let cost_usd = usage.total_cost;
    let report = state
        .store
        .history(&chat_id, 8)
        .await
        .ok()
        .and_then(|history| {
            history
                .iter()
                .rev()
                .find(|message| message.role == "assistant" && !message.content.trim().is_empty())
                .map(|message| message.content.chars().take(8_000).collect::<String>())
        })
        .unwrap_or_default();
    state.runs.finish(&chat_id, state_snapshot);
    if aborted {
        let _ = groups
            .finish_run(
                &project_id,
                &group_run_id,
                "cancelled",
                input_tokens,
                output_tokens,
                cost_usd,
                Some(&report),
                Some("cancelled by owner"),
            )
            .await;
        return;
    }
    let status = if result.is_ok() { "complete" } else { "failed" };
    if result.is_ok()
        && groups
            .messages_sent_by_run(&project_id, &agent_run_id)
            .await
            == 0
    {
        post_group_auto_reply(
            &groups,
            &project_id,
            None,
            "Orchestrator",
            "supervisor",
            &unread,
            &report,
            0,
            &agent_run_id,
        )
        .await;
    }
    if let Some(seq) = unread
        .iter()
        .filter_map(|message| message["seq"].as_i64())
        .max()
    {
        let _ = groups.mark_supervisor_read(&project_id, seq).await;
    }
    let _ = groups
        .finish_run(
            &project_id,
            &group_run_id,
            status,
            input_tokens,
            output_tokens,
            cost_usd,
            Some(&report),
            if result.is_ok() { None } else { Some(&report) },
        )
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn post_group_auto_reply(
    groups: &GroupStore,
    project_id: &str,
    from_member_id: Option<&str>,
    from_label: &str,
    from_kind: &str,
    unread: &[Value],
    report: &str,
    depth: i64,
    run_id: &str,
) {
    let body = report.trim();
    if body.is_empty() || body.starts_with("[SILENT]") {
        return;
    }
    let latest = unread.last();
    let target = latest
        .and_then(|message| message["from"].as_str())
        .unwrap_or("owner")
        .to_string();
    if target.eq_ignore_ascii_case(from_label) {
        return;
    }
    let trigger_intent = latest
        .and_then(|message| message["intent"].as_str())
        .unwrap_or("note");
    let intent = if matches!(trigger_intent, "ask" | "handoff") && depth < 2 {
        "ask"
    } else {
        "inform"
    };
    let to = vec![target];
    let body: String = body.chars().take(4_000).collect();
    let _ = groups
        .send_addressed(stark_store::NewGroupMessage {
            project_id,
            body: &body,
            to: &to,
            kind: "reply",
            intent,
            from_kind,
            from_member_id,
            from_label,
            item_id: None,
            run_id: Some(run_id),
            reply_to: latest.and_then(|message| message["seq"].as_i64()),
            reply_all: false,
            deliver: true,
        })
        .await;
}

async fn notify_group_origin(
    state: &ServerState,
    groups: &GroupStore,
    project_id: &str,
    item_id: &str,
    title: &str,
    success: bool,
    report: &str,
) -> bool {
    let Some(chat_id) = groups.origin_chat(project_id).await else {
        return true;
    };
    let status = if success { "completed" } else { "failed" };
    let report: String = report.chars().take(4_000).collect();
    let message = format!(
        "[GROUP RESULT] project={project_id} item={item_id} ({title}) status={status}\n\n{report}"
    );
    let Ok(Some(chat)) = state.store.get_chat(&chat_id).await else {
        return true;
    };
    let target = match canvas_target(state, &chat) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!("group result target invalid: {error}");
            return true;
        }
    };
    // One notice per item outcome. The deterministic id makes a repeated
    // finish a no-op, and the inbox row outlives a busy origin chat or a crash.
    let input = RunInput {
        id: format!("group:{project_id}:{item_id}:{status}"),
        text: message,
        images: Vec::new(),
    };
    let outcome = enqueue_follow_up(
        state,
        &target,
        input,
        "notice",
        Delivery::Queue,
        json!({"project_id": project_id, "item_id": item_id, "status": status, "title": title}),
    )
    .await;
    if matches!(outcome, FollowUpOutcome::Rejected) {
        tracing::warn!("group {project_id} item {item_id} result could not be admitted");
        return false;
    }
    true
}

/// Sweep finished items whose origin notice never reached the chat inbox.
/// This is the crash/failure recovery for the gap between the item result and
/// the notice row; `notified_at` is the durable marker.
async fn deliver_pending_notices(state: &ServerState, groups: &GroupStore) {
    let rows = match groups.unnotified_items(20).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!("group notice sweep failed: {error}");
            return;
        }
    };
    for row in rows {
        let Some(project_id) = row["project_id"].as_str() else {
            continue;
        };
        let Some(item_id) = row["item_id"].as_str() else {
            continue;
        };
        let title = row["title"].as_str().unwrap_or("item");
        let success = row["success"].as_bool().unwrap_or(false);
        let report = row["report"].as_str().unwrap_or("");
        if notify_group_origin(state, groups, project_id, item_id, title, success, report).await
            && let Err(error) = groups.mark_notified(project_id, item_id).await
        {
            tracing::warn!("group {project_id} item {item_id} notice marker failed: {error}");
        }
    }
}

/// Turn unread mail and due standups into bounded runs. The scheduler owns
/// this; agents never start each other directly.
pub(crate) fn member_can_answer_chat(candidate: &Value) -> bool {
    let agent_key = candidate["agent_key"].as_str().unwrap_or("");
    !agent_key.eq_ignore_ascii_case("orchestrator")
}

pub(crate) async fn dispatch_group_chat(state: &ServerState, groups: &GroupStore, project: &Value) {
    let Some(project_id) = project["id"].as_str().map(str::to_string) else {
        return;
    };
    let status = project["status"].as_str().unwrap_or("");
    if !matches!(status, "running" | "paused" | "plan_ready") {
        return;
    }
    if !groups.chat_turn_budget(&project_id).await {
        return;
    }
    if status == "running" && groups.standup_due(&project_id).await {
        let context = json!({"kind": "standup"});
        if let Ok(Some(run_id)) = groups
            .claim_supervisor_run(&project_id, "orchestrator", "", "standup", None, &context)
            .await
        {
            let state = state.clone();
            let groups = groups.clone();
            tokio::spawn(async move {
                run_group_supervisor(state, groups, project_id, run_id, "standup", 0).await;
            });
            return;
        }
    }
    if let Ok(unread) = groups.unread_for_supervisor(&project_id, 5).await
        && unread.iter().any(|message| {
            matches!(
                message["intent"].as_str().unwrap_or("note"),
                "ask" | "handoff"
            ) || message["kind"] == "proposal"
        })
        && let Some(latest) = unread.last()
    {
        let trigger = latest["seq"].as_i64().unwrap_or(0);
        let context = json!({"messages": [trigger]});
        if let Ok(Some(run_id)) = groups
            .claim_supervisor_run(
                &project_id,
                "orchestrator",
                "",
                "supervisor",
                Some(trigger),
                &context,
            )
            .await
        {
            let state = state.clone();
            let groups = groups.clone();
            let project_id = project_id.clone();
            tokio::spawn(async move {
                run_group_supervisor(state, groups, project_id, run_id, "supervisor", trigger)
                    .await;
            });
        }
    }
    let Ok(candidates) = groups.members_with_unread(&project_id).await else {
        return;
    };
    for candidate in candidates
        .into_iter()
        .filter(|candidate| candidate["wake"].as_bool().unwrap_or(false))
        .filter(|candidate| {
            // The supervisor is the Orchestrator. A legacy orchestrator
            // member woke too and produced a second "Orchestrator" reply for
            // the same owner message.
            member_can_answer_chat(candidate)
        })
        .take(4)
    {
        let Some(member_id) = candidate["member_id"].as_str().map(str::to_string) else {
            continue;
        };
        let trigger = candidate["last_seq"].as_i64().unwrap_or(0);
        let depth = groups.message_depth(&project_id, trigger).await;
        let context = json!({"depth": depth, "messages": candidate["messages"]});
        match groups
            .claim_chat_run(
                &project_id,
                &member_id,
                candidate["agent_key"].as_str().unwrap_or("developer"),
                "",
                trigger,
                &context,
            )
            .await
        {
            Ok(Some(run_id)) => {
                let state = state.clone();
                let groups = groups.clone();
                let project_id = project_id.clone();
                tokio::spawn(async move {
                    run_group_chat(state, groups, project_id, member_id, run_id, trigger, depth)
                        .await;
                });
            }
            Ok(None) => {}
            Err(error) => tracing::warn!("group {project_id} chat claim failed: {error}"),
        }
    }
}

pub(crate) async fn group_loop(state: ServerState, shutdown: CancellationToken) {
    let groups = state.groups.clone();
    let removed = groups.deactivate_duplicate_planner_members().await;
    if removed > 0 {
        tracing::info!(
            "deactivated {removed} redundant planner member(s) in legacy group projects"
        );
    }
    match groups.recover_doing_items().await {
        Ok(count) if count > 0 => tracing::info!("recovered {count} interrupted group item(s)"),
        Ok(_) => {}
        Err(error) => tracing::warn!("group runner recovery failed: {error}"),
    }
    deliver_pending_notices(&state, &groups).await;
    let mut tick = 0u64;
    loop {
        if !sleep_or_shutdown(std::time::Duration::from_secs(2), &shutdown).await {
            break;
        }
        tick = tick.wrapping_add(1);
        if tick.is_multiple_of(15) {
            deliver_pending_notices(&state, &groups).await;
        }
        for project in groups.due_projects().await {
            let Some(project_id) = project["id"].as_str() else {
                continue;
            };
            if let Err(error) = groups.start_due(project_id).await {
                tracing::warn!("group {project_id} scheduled start failed: {error}");
            }
        }
        for project in groups.list().await.into_iter().filter(|project| {
            matches!(
                project["status"].as_str().unwrap_or(""),
                "running" | "planning" | "paused" | "plan_ready"
            )
        }) {
            let Some(project_id) = project["id"].as_str().map(str::to_string) else {
                continue;
            };
            if (project["status"] == "planning" || project["plan_status"] == "queued")
                && groups.claim_planning(&project_id).await.unwrap_or(false)
            {
                let state = state.clone();
                let groups = groups.clone();
                tokio::spawn(async move {
                    run_group_planner(state, groups, project_id).await;
                });
                continue;
            }
            if project["status"] == "running" {
                // Fill the project's available worker slots. claim_next_ready
                // is atomic and capacity-aware, so an over-claim is impossible.
                for _ in 0..8 {
                    match groups.claim_next_ready(&project_id).await {
                        Ok(Some(item)) => {
                            let state = state.clone();
                            let groups = groups.clone();
                            let project_id = project_id.clone();
                            tokio::spawn(async move {
                                run_group_item(state, groups, project_id, item).await;
                            });
                        }
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!("group runner could not claim an item: {error}");
                            break;
                        }
                    }
                }
            }
            dispatch_group_chat(&state, &groups, &project).await;
        }
    }
}
