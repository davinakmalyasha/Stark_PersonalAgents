//! Group project runner.
//!
//! Owns the due-project loop, planning claims, worker claims and the item
//! lifecycle. Persistence and per-project transactions stay in `stark-store`.

use super::*;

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
    let session = ProviderSession {
        session_id: &session_key,
        affinity: &session_key,
        reasoning_effort: agent.thinking.as_deref(),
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
                            usage.input_tokens as i64,
                            usage.output_tokens as i64,
                            usage.cost,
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
                            usage.input_tokens as i64,
                            usage.output_tokens as i64,
                            usage.cost,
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

pub(crate) const GROUP_RUNTIME_NOTICE: &str = "Group projects run in their project folder. owner_member selects the agent; items tagged needs-approval (or flagged requires_approval) park for approval.";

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
        "_general".to_string()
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
    let title = format!(
        "Group: {} · {} ({})",
        item["title"].as_str().unwrap_or("Task"),
        item["title_project"]
            .as_str()
            .or_else(|| detail["project"]["title"].as_str())
            .unwrap_or("Project"),
        member_display
    );
    let chat = match state
        .store
        .create_chat(
            &workspace_id,
            workspace.to_string_lossy().as_ref(),
            &title,
            &model,
        )
        .await
    {
        Ok(chat) => chat,
        Err(error) => {
            let message = format!("Could not create the worker chat: {error}");
            let _ = groups
                .finish_item_with_usage(&project_id, &item_id, false, &message, 0, 0, 0.0, None)
                .await;
            return;
        }
    };
    let chat_id = chat["id"].as_str().unwrap_or_default().to_string();
    let _ = state
        .store
        .set_chat_agent_with_hash(&chat_id, &agent.key, Some(&agent.definition_hash))
        .await;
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
    };
    // Lease the member's undelivered messages for this attempt. The item's
    // terminal write consumes them; a crash leaves the lease to expire so the
    // next attempt still sees them.
    let pending = groups
        .lease_messages(&project_id, &member_id, &agent_run_id, 20)
        .await
        .unwrap_or_default();
    let message_block = if pending.is_empty() {
        "No new messages.".to_string()
    } else {
        pending
            .iter()
            .map(|message| {
                format!(
                    "- {} ({}): {}",
                    message["from"].as_str().unwrap_or("owner"),
                    message["kind"].as_str().unwrap_or("note"),
                    message["body"].as_str().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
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

Messages from the owner/team since your last turn:
{messages}

Rules:
- Work inside the project workspace: {workspace}
- Do not edit or read the project's metadata folder (.deep_agents/groups).
- Inspect before editing. Report the exact files changed and evidence for each acceptance criterion.
- If you cannot complete the item, say exactly what blocked you; do not claim success.
- Work only on this item. Do not start other team members' items."#,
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

pub(crate) async fn group_loop(state: ServerState, shutdown: CancellationToken) {
    let groups = state.groups.clone();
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
        for project in groups
            .list()
            .await
            .into_iter()
            .filter(|project| project["status"] == "running" || project["status"] == "planning")
        {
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
            if project["status"] != "running" {
                continue;
            }
            // Fill the project's available worker slots. claim_next_ready is
            // atomic and capacity-aware, so an over-claim is impossible.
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
    }
}
