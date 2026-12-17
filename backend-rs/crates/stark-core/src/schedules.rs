//! The `schedule` tool — Stark's automation surface. Legacy actions
//! (`create` with `at`/`recurrence`, `list`, `cancel`) keep working;
//! `create` also accepts the upstream automation shape
//! (`trigger` + `do` action), and `get|update|pause|resume|run|delete`
//! mirror the upstream automation tools scoped to this session's
//! workspace.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/tool/plugin/
//! automation.ts): upstream registers an `automation` namespace of
//! separate tools (create/update/list/pause/resume/delete); Stark
//! keeps its single `schedule` tool with an `action` discriminator
//! and the inner automation action under `do` (the outer `action`
//! key is the verb).

use serde_json::{Value, json};
use stark_store::{
    ScheduleRecord, ScheduleStore, parse_automation_time, parse_duration_ms, parse_schedule_time,
    validate_trigger,
};
use stark_tools::ToolOutcome;

use crate::RunContext;

#[allow(clippy::result_large_err)]
async fn store_open(ctx: &RunContext) -> Result<ScheduleStore, ToolOutcome> {
    ScheduleStore::open(ctx.store.harness_root())
        .await
        .map_err(|error| ToolOutcome::err(format!("Error: {error}")))
}

fn record_view(record: &ScheduleRecord) -> String {
    let info = stark_store::schedule_json(record);
    let mut view = format!(
        "- {} · {} · {} · {} · next={}",
        record.id,
        record.name,
        info["status"].as_str().unwrap_or("active"),
        record.trigger()["type"].as_str().unwrap_or("at"),
        if record.next_run_at.is_empty() {
            "—".to_string()
        } else {
            record.next_run_at.clone()
        }
    );
    // Upstream `Automation.View` summary names the creating session.
    if !record.chat_id.is_empty() {
        view.push_str(&format!(" · created by {}", record.chat_id));
    }
    view
}

/// Upstream `AutomationEvent.check` at create/update (the
/// `prepare` event branch): the server must be connected and offer
/// events, the type must allow push delivery, and args must match
/// its input schema. Returns the authorizing agent id recorded in
/// the watch position. The upstream permission assert
/// (`opencode_watch_mcp_event`) rides Stark's tool-approval surface
/// at the creating tool call (documented divergence in
/// stark-tools mcp_events header).
#[allow(clippy::result_large_err)]
async fn check_event_trigger(ctx: &RunContext, trigger: &Value) -> Result<String, ToolOutcome> {
    let server = trigger["server"].as_str().unwrap_or("");
    let event = trigger["event"].as_str().unwrap_or("");
    // The authorizing agent key (upstream invocation agent id):
    // watch re-checks compare it with the session's agent_key.
    let agent = ctx.scope.clone();
    let Some(manager) = stark_tools::McpManager::global() else {
        return Err(ToolOutcome::err(format!(
            "Error: MCP server {server} is not connected or offers no events"
        )));
    };
    if !manager.server_declares_events(server) {
        return Err(ToolOutcome::err(format!(
            "Error: MCP server {server} is not connected or offers no events"
        )));
    }
    stark_tools::mcp_events::check_event(&manager, server, event, trigger.get("args"))
        .await
        .map_err(|rejected| ToolOutcome::err(format!("Error: {}", rejected.message)))?;
    Ok(agent)
}

fn validate_action(action: &Value, session_id: &str) -> Result<Value, String> {
    let Some(object) = action.as_object() else {
        return Err("action must be an object".to_string());
    };
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "prompt" => {
            let prompt = object.get("prompt").and_then(Value::as_str).unwrap_or("");
            if prompt.trim().is_empty() {
                return Err("prompt action requires non-empty `prompt`".to_string());
            }
            let mut out = object.clone();
            if !out.contains_key("to") {
                out.insert("to".to_string(), json!({"session": session_id}));
            }
            Ok(Value::Object(out))
        }
        "code" => {
            let code = object.get("code").and_then(Value::as_str).unwrap_or("");
            if code.trim().is_empty() {
                return Err("code action requires non-empty `code`".to_string());
            }
            Ok(action.clone())
        }
        "shell" => {
            let command = object.get("command").and_then(Value::as_str).unwrap_or("");
            if command.trim().is_empty() {
                return Err("shell action requires non-empty `command`".to_string());
            }
            Ok(action.clone())
        }
        other => Err(format!("unknown action type: {other}")),
    }
}

async fn create_automation(ctx: &RunContext, store: &ScheduleStore, args: &Value) -> ToolOutcome {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return ToolOutcome::err("Error: name is required to create an automation.");
    }
    let Some(trigger) = args.get("trigger").cloned() else {
        return ToolOutcome::err("Error: trigger is required to create an automation.");
    };
    if let Err(error) = validate_trigger(&trigger) {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let event_position_json = if trigger.get("type").and_then(Value::as_str) == Some("event") {
        match check_event_trigger(ctx, &trigger).await {
            Ok(agent) => Some(json!({"agent": agent, "cursor": null}).to_string()),
            Err(outcome) => return outcome,
        }
    } else {
        None
    };
    let Some(raw_action) = args.get("do").cloned() else {
        return ToolOutcome::err("Error: `do` action is required to create an automation.");
    };
    let action = match validate_action(&raw_action, &ctx.chat_id) {
        Ok(action) => action,
        Err(error) => return ToolOutcome::err(format!("Error: {error}")),
    };
    let tz = trigger
        .get("tz")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(stark_store::resolve_local_tz);
    let now = chrono::Utc::now();
    let expires_at = match args.get("expires").and_then(Value::as_str) {
        Some(raw) => match parse_automation_time(raw, &tz, now) {
            Some(parsed) => Some(parsed.to_rfc3339()),
            None => return ToolOutcome::err(format!("Error: invalid `expires` time: {raw}")),
        },
        None => None,
    };
    if let Some(timeout) = args.get("timeout").and_then(Value::as_str)
        && parse_duration_ms(timeout).is_none_or(|ms| ms <= 0)
    {
        return ToolOutcome::err(format!("Error: invalid `timeout` duration: {timeout}"));
    }
    let state_json = args.get("state").map(|state| state.to_string());
    let prompt = action
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let record = ScheduleRecord {
        chat_id: ctx.chat_id.clone(),
        workspace_id: ctx.workspace_id.clone(),
        workspace_path: ctx.workspace.to_string_lossy().to_string(),
        scope: ctx.scope.clone(),
        role: ctx.role.clone(),
        model: ctx.model.clone(),
        temperature: ctx.temperature,
        name,
        prompt,
        tz,
        expires_at,
        timeout: args
            .get("timeout")
            .and_then(Value::as_str)
            .map(str::to_string),
        state_json,
        event_position_json,
        ..Default::default()
    };
    match store.create_automation(record, &trigger, &action).await {
        Ok(record) => ToolOutcome::ok(format!(
            "[OK] Created automation '{}' ({}) next={} id={}",
            record.name,
            record.trigger()["type"].as_str().unwrap_or(""),
            record.next_run_at,
            record.id
        )),
        Err(error) => ToolOutcome::err(format!("Error: {error}")),
    }
}

pub(crate) async fn schedule(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("create")
        .trim()
        .to_lowercase();
    let store = match store_open(ctx).await {
        Ok(store) => store,
        Err(outcome) => return outcome,
    };
    match action.as_str() {
        "create" => {
            if args.get("trigger").is_some() {
                return create_automation(ctx, &store, args).await;
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Scheduled wake")
                .trim();
            let at = args.get("at").and_then(Value::as_str).unwrap_or("");
            let Some(at) = parse_schedule_time(at) else {
                return ToolOutcome::err("Error: at must be an ISO timestamp or HH:MM");
            };
            let prompt = args
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_string();
            let recurrence = args
                .get("recurrence")
                .and_then(Value::as_str)
                .unwrap_or("none")
                .trim()
                .to_lowercase();
            let record = ScheduleRecord {
                chat_id: ctx.chat_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                workspace_path: ctx.workspace.to_string_lossy().to_string(),
                scope: ctx.scope.clone(),
                role: ctx.role.clone(),
                model: ctx.model.clone(),
                temperature: ctx.temperature,
                name: name.to_string(),
                prompt,
                next_run_at: at.to_rfc3339(),
                recurrence,
                status: "scheduled".to_string(),
                ..Default::default()
            };
            match store.create(record).await {
                Ok(record) => ToolOutcome::ok(format!(
                    "[OK] Scheduled '{}' at {} ({}) id={}",
                    record.name, record.next_run_at, record.recurrence, record.id
                )),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "list" => match store.list_workspace(&ctx.workspace_id).await {
            Ok(records) if records.is_empty() => ToolOutcome::ok("No automations."),
            Ok(records) => {
                let lines = records.iter().map(record_view).collect::<Vec<_>>();
                ToolOutcome::ok(format!("[AUTOMATIONS]\n{}", lines.join("\n")))
            }
            Err(error) => ToolOutcome::err(format!("Error: {error}")),
        },
        "cancel" => {
            let Some(schedule_id) = args
                .get("schedule_id")
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
            else {
                return ToolOutcome::err("Error: schedule_id is required to cancel.");
            };
            match store.cancel(schedule_id).await {
                Ok(true) => ToolOutcome::ok(format!("[OK] Cancelled {schedule_id}.")),
                Ok(false) => ToolOutcome::err(format!("Error: unknown schedule '{schedule_id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "get" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: id is required.");
            };
            match store.get(id).await {
                Ok(Some(record)) => ToolOutcome::ok(
                    serde_json::to_string_pretty(&stark_store::schedule_json(&record))
                        .unwrap_or_default(),
                ),
                Ok(None) => ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "pause" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: id is required.");
            };
            match store.pause(id).await {
                Ok(Some(record)) => {
                    ToolOutcome::ok(format!("[OK] Paused {} ({}).", record.id, record.name))
                }
                Ok(None) => ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "resume" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: id is required.");
            };
            match store.resume(id).await {
                Ok(Some(record)) => ToolOutcome::ok(format!(
                    "[OK] Resumed {} ({}), next={}.",
                    record.id, record.name, record.next_run_at
                )),
                Ok(None) => ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "run" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: id is required.");
            };
            match store.run_now(id).await {
                Ok(Some(_)) => ToolOutcome::ok(format!(
                    "[OK] {id} will run now; the schedule itself does not advance."
                )),
                Ok(None) => ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "update" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: id is required.");
            };
            let existing = match store.get(id).await {
                Ok(Some(record)) => record,
                Ok(None) => return ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => return ToolOutcome::err(format!("Error: {error}")),
            };
            let name = args.get("name").and_then(Value::as_str);
            let trigger = args.get("trigger");
            if let Some(trigger) = trigger
                && let Err(error) = validate_trigger(trigger)
            {
                return ToolOutcome::err(format!("Error: {error}"));
            }
            // Upstream skips reauthorization when the definition is
            // unchanged: an unchanged event trigger keeps its stored watch
            // position/agent and does not re-check the connected server.
            let trigger_changed = trigger.is_some_and(|trigger| *trigger != existing.trigger());
            let event_agent: Option<String> = if trigger_changed
                && trigger.is_some_and(|t| t.get("type").and_then(Value::as_str) == Some("event"))
            {
                match check_event_trigger(ctx, trigger.unwrap()).await {
                    Ok(agent) => Some(agent),
                    Err(outcome) => return outcome,
                }
            } else {
                None
            };
            let action = match args.get("do") {
                Some(raw) => match validate_action(raw, &ctx.chat_id) {
                    Ok(action) => Some(action),
                    Err(error) => return ToolOutcome::err(format!("Error: {error}")),
                },
                None => None,
            };
            let now = chrono::Utc::now();
            let tz = existing.tz_name();
            let expires: Option<Option<String>> = match args.get("expires") {
                Some(Value::Bool(false)) => Some(None),
                Some(Value::String(raw)) => match parse_automation_time(raw, &tz, now) {
                    Some(parsed) => Some(Some(parsed.to_rfc3339())),
                    None => {
                        return ToolOutcome::err(format!("Error: invalid `expires` time: {raw}"));
                    }
                },
                _ => None,
            };
            let timeout: Option<Option<String>> = match args.get("timeout") {
                Some(Value::Bool(false)) => Some(None),
                Some(Value::String(raw)) => {
                    if parse_duration_ms(raw).is_none_or(|ms| ms <= 0) {
                        return ToolOutcome::err(format!(
                            "Error: invalid `timeout` duration: {raw}"
                        ));
                    }
                    Some(Some(raw.clone()))
                }
                _ => None,
            };
            let state_json: Option<Option<String>> =
                args.get("state").map(|state| Some(state.to_string()));
            let has_expiry_field = args.as_object().is_some_and(|o| o.contains_key("expires"));
            match store
                .update(
                    id,
                    name,
                    trigger,
                    action.as_ref(),
                    expires.clone(),
                    timeout.clone(),
                    state_json.clone(),
                    has_expiry_field,
                    event_agent.as_deref(),
                )
                .await
            {
                Ok(Some(record)) => ToolOutcome::ok(format!(
                    "[OK] Updated {} ({}), next={}.",
                    record.id, record.name, record.next_run_at
                )),
                Ok(None) => ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        "delete" => {
            let Some(id) = args.get("id").and_then(Value::as_str) else {
                return ToolOutcome::err("Error: id is required.");
            };
            match store.remove(id).await {
                Ok(true) => ToolOutcome::ok(format!("Deleted automation {id}.")),
                Ok(false) => ToolOutcome::err(format!("Error: unknown automation '{id}'.")),
                Err(error) => ToolOutcome::err(format!("Error: {error}")),
            }
        }
        other => ToolOutcome::err(format!(
            "Error: unknown action '{other}' (create|list|cancel|get|update|pause|resume|run|delete)."
        )),
    }
}
