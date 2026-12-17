//! Cross-session tool host hook (`opencode.session.create` /
//! `opencode.session.prompt`) — the server half of upstream
//! `tool/plugin/cross-session.ts` (MIT, OpenCode authors).
//!
//! The tools layer owns input validation, directory existence, and
//! subagent-depth checks; this module resolves agents/models,
//! creates independent sessions (agent, model, copied permissions, optional
//! initial prompt), and admits prompts with the `sessionOrigin` metadata
//! marker through the durable inbox + run manager. Prompting a subagent or a
//! session above the caller is allowed, as upstream (the old target refusal
//! was removed with the session_tools flag).

use super::*;
use stark_tools::opencode_tools::session_origin_metadata;
use stark_tools::{CrossSessionError, CrossSessionHook};

pub(crate) fn install(state: &ServerState) {
    let hook_state = state.clone();
    let hook: CrossSessionHook = Arc::new(move |operation: String, args: Value| {
        let state = hook_state.clone();
        Box::pin(async move { handle(&state, &operation, args).await })
    });
    stark_tools::set_cross_session_hook(hook);
}

pub(crate) async fn handle(
    state: &ServerState,
    operation: &str,
    args: Value,
) -> Result<Value, CrossSessionError> {
    match operation {
        "create" => create_session(state, &args).await,
        "prompt" => prompt_session(state, &args).await,
        "interrupt" => interrupt_session(state, &args).await,
        "cancel" => cancel_work(state, &args).await,
        other => Err(CrossSessionError::Wrapped(format!(
            "unknown cross-session operation: {other}"
        ))),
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

/// Server half of `opencode.session.interrupt`: refuses the caller or an
/// ancestor, then stops the target session tree (jobs, inbox, runs,
/// children) through the same quiescence loop `session.interrupt` uses.
async fn interrupt_session(state: &ServerState, args: &Value) -> Result<Value, CrossSessionError> {
    let caller_id = args
        .get("callerSessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("caller session id is required".to_string()))?;
    let session_id = args
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("session id is required".to_string()))?;
    if state
        .store
        .get_chat(session_id)
        .await
        .map_err(|error| CrossSessionError::Wrapped(error.to_string()))?
        .is_none()
    {
        return Err(CrossSessionError::Wrapped(format!(
            "session not found: {session_id}"
        )));
    }
    let mut cursor = Some(caller_id.to_string());
    let mut depth = 0u32;
    while let Some(id) = cursor {
        if id == session_id {
            return Err(CrossSessionError::Message(
                "A session can't interrupt itself or a session above it".to_string(),
            ));
        }
        cursor = match state.store.get_chat(&id).await.ok().flatten() {
            Some(row) => {
                let parent = chat_parent_id(&row);
                (!parent.is_empty()).then_some(parent)
            }
            None => None,
        };
        depth += 1;
        if depth > 10_000 {
            break;
        }
    }
    super::stop_tree(state, session_id).await;
    Ok(json!({"interrupted": true}))
}

async fn pending_inbox_tree(state: &ServerState, session_id: &str, promotable_only: bool) -> bool {
    let mut queue = vec![session_id.to_string()];
    let mut seen = std::collections::HashSet::new();
    while let Some(current) = queue.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        if state.store.list_inputs(&current).await.is_ok_and(|rows| {
            rows.iter().any(|row| {
                !promotable_only
                    || (matches!(row.kind.as_str(), "prompt" | "user" | "synthetic")
                        && matches!(row.delivery.as_str(), "steer" | "queue"))
            })
        }) {
            return true;
        }
        if seen.len() > 10_000 {
            break;
        }
        for child in super::child_chat_ids(state, &current).await {
            if !seen.contains(&child) {
                queue.push(child);
            }
        }
    }
    false
}

async fn cancel_job_by_id(
    state: &ServerState,
    registry: &stark_tools::job_registry::JobRegistry,
    job: &stark_tools::job_registry::JobInfo,
) -> bool {
    use stark_tools::job_registry::JobKind;
    match job.kind {
        JobKind::Shell => {
            let shell_id = job.shell_id.clone().unwrap_or_else(|| job.id.clone());
            if state.shells.stop(&shell_id, "killed").await.is_ok() {
                registry.update(
                    &job.id,
                    stark_tools::job_registry::JobStatus::Cancelled,
                    None,
                    None,
                );
                true
            } else {
                false
            }
        }
        JobKind::Codemode => {
            let manager =
                stark_tools::WorkerManager::for_chat(&state.harness_root, &job.session_id);
            if manager.cancel(&job.id).await {
                registry.update(
                    &job.id,
                    stark_tools::job_registry::JobStatus::Cancelled,
                    None,
                    None,
                );
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Server half of the `cancel` tool (upstream `tool/plugin/cancel.ts`):
/// cancels caller-owned background jobs, or stops child subagent sessions.
async fn cancel_work(state: &ServerState, args: &Value) -> Result<Value, CrossSessionError> {
    use stark_tools::job_registry::{JobFilter, JobKind, JobRegistry, JobStatus};
    let caller_id = args
        .get("callerSessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("caller session id is required".to_string()))?;
    let ids = args
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| CrossSessionError::Wrapped("ids are required".to_string()))?;
    let registry = JobRegistry::for_root(state.harness_root.clone());
    super::refresh_job_statuses(state, &registry).await;
    let join = stark_config::flags::enabled("subagent_join");
    let parent_map: std::collections::HashMap<String, String> = state
        .store
        .all_chats()
        .await
        .iter()
        .filter_map(|row| {
            let id = row.get("id").and_then(Value::as_str)?;
            let parent = row
                .get("parentChatId")
                .and_then(Value::as_str)
                .filter(|parent| !parent.trim().is_empty())?;
            Some((id.to_string(), parent.to_string()))
        })
        .collect();
    let running_own = registry.list(
        &JobFilter {
            session_id: Some(caller_id.to_string()),
            status: Some(JobStatus::Running),
            ..Default::default()
        },
        &|_| None,
    );
    let mut lines: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in ids {
        let Some(id) = item.as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        if let Some(job) = running_own
            .iter()
            .find(|job| job.id == id && job.kind != JobKind::Subagent)
        {
            let cancelled = cancel_job_by_id(state, &registry, job).await;
            lines.push(if cancelled {
                format!("Cancelled {id}.")
            } else {
                format!("{id} had already finished.")
            });
            continue;
        }
        let Some(row) = state.store.get_chat(id).await.ok().flatten() else {
            lines.push(format!("No running background work with id {id}."));
            continue;
        };
        if chat_parent_id(&row) != caller_id
            || stark_core::has_codemode_marker(&state.harness_root, id)
        {
            lines.push(format!("No running background work with id {id}."));
            continue;
        }
        let reported = state
            .store
            .list_inputs(caller_id)
            .await
            .map(|items| {
                items.iter().any(|item| {
                    item.kind == "synthetic"
                        && item.metadata.get("childID").and_then(Value::as_str) == Some(id)
                })
            })
            .unwrap_or(false);
        let active = state.runs.is_running(id) || stark_core::child_run_active(id);
        let running_jobs = registry.list(
            &JobFilter {
                session_id: Some(id.to_string()),
                status: Some(JobStatus::Running),
                descendants: true,
                ..Default::default()
            },
            &|session| parent_map.get(session).cloned(),
        );
        let join_running = join
            && registry.all_infos().iter().any(|job| {
                job.status == JobStatus::Running
                    && job.kind == JobKind::Subagent
                    && job.child_session_id.as_deref() == Some(id)
            });
        let pending = pending_inbox_tree(state, id, join).await;
        let busy = active || !running_jobs.is_empty() || pending || join_running;
        if !busy {
            lines.push(if reported {
                format!("{id} had already finished.")
            } else {
                format!("No running background work with id {id}.")
            });
            continue;
        }
        super::stop_tree(state, id).await;
        lines.push(if reported {
            format!("{id} had already finished.")
        } else {
            format!("Cancelled {id}.")
        });
    }
    Ok(json!({"lines": lines}))
}

async fn create_session(state: &ServerState, args: &Value) -> Result<Value, CrossSessionError> {
    let caller_id = args
        .get("callerSessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("caller session id is required".to_string()))?;
    let directory_text = args
        .get("directory")
        .and_then(Value::as_str)
        .filter(|directory| !directory.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("directory is required".to_string()))?;
    let directory = PathBuf::from(directory_text);
    if !directory.is_dir() {
        return Err(CrossSessionError::Wrapped(format!(
            "directory does not exist: {directory_text}"
        )));
    }
    let caller_row = state
        .store
        .get_chat(caller_id)
        .await
        .map_err(|error| CrossSessionError::Wrapped(error.to_string()))?
        .ok_or_else(|| CrossSessionError::Wrapped(format!("session not found: {caller_id}")))?;

    let agent = resolve_agent(state, &directory, args.get("agent").and_then(Value::as_str)).await?;
    let model = match args.get("model").and_then(Value::as_str) {
        Some(requested) => resolve_model_ref(state, requested)?,
        None => caller_row
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|model| !model.trim().is_empty())
            .or_else(|| {
                args.get("callerModel")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|model| !model.trim().is_empty())
            })
            .unwrap_or_default(),
    };
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or("New session")
        .to_string();
    let caller_permissions = caller_row
        .get("permissions")
        .filter(|value| !value.is_null())
        .cloned();

    let (workspace_id, workspace_path) = session_resolve_workspace(state, &directory, None);
    let workspace_path_text = workspace_path.to_string_lossy().to_string();
    let created = state
        .store
        .create_chat(&workspace_id, &workspace_path_text, &title, &model)
        .await
        .map_err(|error| CrossSessionError::Wrapped(error.to_string()))?;
    let chat_id = created
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| CrossSessionError::Wrapped("session creation returned no id".to_string()))?
        .to_string();
    state
        .store
        .set_chat_agent(&chat_id, &agent.key)
        .await
        .map_err(|error| CrossSessionError::Wrapped(error.to_string()))?;
    // Upstream: a session with restricted permissions can't create an
    // unrestricted one.
    if let Some(permissions) = caller_permissions {
        state
            .store
            .set_chat_permissions(&chat_id, &permissions)
            .await
            .map_err(|error| CrossSessionError::Wrapped(error.to_string()))?;
    }
    if let Some(prompt) = args
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.is_empty())
    {
        deliver_prompt(
            state,
            &chat_id,
            prompt,
            Delivery::Steer,
            session_origin_metadata(caller_id),
        )
        .await
        .map_err(CrossSessionError::Wrapped)?;
    }
    Ok(json!({"sessionID": chat_id, "directory": workspace_path_text}))
}

async fn prompt_session(state: &ServerState, args: &Value) -> Result<Value, CrossSessionError> {
    let caller_id = args
        .get("callerSessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("caller session id is required".to_string()))?;
    let session_id = args
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("session id is required".to_string()))?;
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| CrossSessionError::Wrapped("prompt text is required".to_string()))?;
    let delivery = match args.get("delivery").and_then(Value::as_str) {
        Some("queue") => Delivery::Queue,
        Some("steer") | None => Delivery::Steer,
        Some(_) => {
            return Err(CrossSessionError::Wrapped("invalid delivery".to_string()));
        }
    };
    let metadata = args
        .get("metadata")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| session_origin_metadata(caller_id));
    deliver_prompt(state, session_id, text, delivery, metadata)
        .await
        .map_err(CrossSessionError::Wrapped)?;
    Ok(json!({"delivered": true}))
}

/// Admits one cross-session prompt to the durable inbox with the canonical
/// prompt envelope (`.prompt.metadata` carries `{sessionOrigin:{sessionID}}`),
/// then attaches it to a live run or starts the target session's run.
async fn deliver_prompt(
    state: &ServerState,
    chat_id: &str,
    text: &str,
    delivery: Delivery,
    metadata: Value,
) -> Result<(), String> {
    let chat = state
        .store
        .get_chat(chat_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("session not found: {chat_id}"))?;
    let target = canvas_target(state, &chat)?;
    let envelope = json!({
        "attachments": [],
        "prompt": {
            "text": text,
            "metadata": metadata,
        },
    });
    let input = RunInput {
        id: next_input_id(),
        text: text.to_string(),
        images: Vec::new(),
    };
    match enqueue_follow_up(state, &target, input, "prompt", delivery, envelope).await {
        FollowUpOutcome::Admitted
        | FollowUpOutcome::Attached
        | FollowUpOutcome::Queued
        | FollowUpOutcome::Stopped => Ok(()),
        FollowUpOutcome::Rejected => Err("prompt admission rejected".to_string()),
    }
}

async fn resolve_agent(
    state: &ServerState,
    directory: &std::path::Path,
    requested: Option<&str>,
) -> Result<EffectiveAgent, CrossSessionError> {
    let registry = agent_registry(state);
    let agent = match requested {
        Some(name) => registry
            .get(name.trim())
            .cloned()
            .or_else(|| {
                registry
                    .list()
                    .iter()
                    .find(|agent| agent.display.eq_ignore_ascii_case(name.trim()))
                    .cloned()
            })
            .ok_or_else(|| {
                CrossSessionError::Message(format!("Agent {name} can't run a session."))
            })?,
        None => {
            let binding_key = workspace_binding_key(directory);
            let bound = state
                .store
                .workspace_agent_binding(&binding_key)
                .await
                .ok()
                .flatten();
            let bound_agent = bound
                .as_deref()
                .and_then(|key| registry.get(key).map(|agent| agent.key.clone()));
            let record_bound = if bound_agent.is_none() {
                state
                    .registry
                    .find_by_path(directory.to_string_lossy().as_ref())
                    .and_then(|record| record.agent_key)
            } else {
                None
            };
            let mut warning = None;
            route_agent(
                &registry,
                directory,
                &state.harness_root,
                bound_agent.as_deref().or(record_bound.as_deref()),
                &mut warning,
            )
        }
    };
    // Upstream rejects hidden agents and `mode: "subagent"`; Stark has no
    // subagent-mode category, so hidden (`ui_visible == false`) agents map
    // to the same refusal.
    if !agent.ui_visible {
        return Err(CrossSessionError::Message(format!(
            "Agent {} can't run a session.",
            requested.unwrap_or("default")
        )));
    }
    Ok(agent)
}

/// Upstream `Model.resolveRef`: parses `providerID/modelID[#variant]`,
/// requires an available chat model, and validates the variant. Error
/// strings are the upstream `ResolveRefError.reason` values.
fn resolve_model_ref(state: &ServerState, input: &str) -> Result<String, CrossSessionError> {
    let invalid = || {
        CrossSessionError::Message(format!(
            "Invalid model \"{input}\". Use \"providerID/modelID\" or \"providerID/modelID#variant\"."
        ))
    };
    let provider_end = input.find('/').ok_or_else(invalid)?;
    if provider_end == 0 {
        return Err(invalid());
    }
    let provider_id = &input[..provider_end];
    let rest = &input[provider_end + 1..];
    let (id, variant) = match rest.split_once('#') {
        Some((id, variant)) => {
            if id.is_empty() || variant.is_empty() || variant.contains('#') {
                return Err(invalid());
            }
            (id, Some(variant))
        }
        None => {
            if rest.is_empty() || provider_id.contains('#') {
                return Err(invalid());
            }
            (rest, None)
        }
    };
    if provider_id.contains('#') {
        return Err(invalid());
    }
    let providers = state.config.providers();
    let Some(provider) = providers.providers.get(provider_id) else {
        return Err(CrossSessionError::Message(format!(
            "Model \"{provider_id}/{id}\" is not available. Use the models tool to see what is available."
        )));
    };
    let matching: Vec<&stark_config::ModelSpec> = provider
        .models
        .values()
        .filter(|model| model.id == id)
        .collect();
    let Some(model) = matching
        .iter()
        .find(|model| model.model_kind() == "chat")
        .copied()
    else {
        if let Some(other) = matching.first() {
            let kind = match other.model_kind() {
                "image" => "an image",
                "video" => "a video",
                "decision" => "a decision",
                _ => "",
            };
            if !kind.is_empty() {
                return Err(CrossSessionError::Message(format!(
                    "Model \"{provider_id}/{id}\" is {kind} model; subagents need a chat model. Use the models tool to find one."
                )));
            }
        }
        return Err(CrossSessionError::Message(format!(
            "Model \"{provider_id}/{id}\" is not available. Use the models tool to see what is available."
        )));
    };
    if let Some(variant) = variant
        && !model
            .variants
            .iter()
            .any(|candidate| candidate.id == variant)
    {
        let reason = if model.variants.is_empty() {
            format!("Model \"{provider_id}/{id}\" has no variants. Omit the variant.")
        } else {
            let available = model
                .variants
                .iter()
                .map(|variant| variant.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Variant \"{variant}\" is not available for \"{provider_id}/{id}\". Available: {available}."
            )
        };
        return Err(CrossSessionError::Message(reason));
    }
    Ok(match variant {
        Some(variant) => format!("{provider_id}/{id}#{variant}"),
        None => format!("{provider_id}/{id}"),
    })
}
