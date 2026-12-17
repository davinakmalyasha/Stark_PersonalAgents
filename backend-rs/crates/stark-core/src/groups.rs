use std::path::PathBuf;

use serde_json::{Value, json};
use stark_store::{GroupStore, NewGroupMessage};
use stark_tools::ToolOutcome;

use crate::RunContext;

/// Runtime identity for the group a run belongs to. This is what turns the
/// extra group tools on; a normal chat never sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRunContext {
    pub store_root: PathBuf,
    pub project_id: String,
    pub member_id: Option<String>,
    pub display: String,
    pub agent_key: String,
    pub item_id: Option<String>,
    pub run_id: Option<String>,
    pub trigger_seq: Option<i64>,
    pub depth: i64,
    pub kind: GroupRunKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupRunKind {
    Item,
    Chat,
    Supervisor,
    Standup,
}

impl GroupRunKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Chat => "chat",
            Self::Supervisor => "supervisor",
            Self::Standup => "standup",
        }
    }
}

pub(crate) fn store_for(ctx: &RunContext) -> GroupStore {
    ctx.group
        .as_ref()
        .map(|group| GroupStore::new(&group.store_root))
        .unwrap_or_else(GroupStore::default_root)
}

fn group_project(ctx: &RunContext, args: &Value) -> Result<String, String> {
    if let Some(group) = &ctx.group {
        return Ok(group.project_id.clone());
    }
    args.get("project_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "project_id is required outside a group run".to_string())
}

/// The schemas appended to a group run only. They are intentionally absent
/// from the frozen contract: a normal chat must not see group powers.
pub fn group_tool_specs() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "group_board",
                "description": "Read the shared group board: milestones, items, statuses, assignees and versions. Use it to see work another agent added. Call once per turn unless something changed.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "project_id": {"type": "string", "description": "Project id; defaults to this run's project."},
                        "view": {"type": "string", "enum": ["board", "milestones", "items"], "description": "Focused view; defaults to board."}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "group_inbox",
                "description": "Read messages addressed to you in this group project, oldest first. Unread messages are normally included in your prompt; use this to re-read a thread or the recent room log.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "How many messages to return (default 20)."},
                        "unread_only": {"type": "boolean", "description": "Only messages you have not read yet (default false)."}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "group_send",
                "description": "Send a durable message to the owner, the Orchestrator, one teammate, several teammates, or everyone in this group project. Tags decide who is woken; the message is always visible in the shared group log. Use intent=ask or handoff when you need a reply; use inform for FYI.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "to": {"description": "A member display name/id, an array of names/ids, or everyone/owner/orchestrator.", "oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}, "minItems": 1}]},
                        "body": {"type": "string", "description": "The message body."},
                        "intent": {"type": "string", "enum": ["ask", "handoff", "inform", "note"], "description": "ask/handoff wake the recipient; inform is visible but does not wake. Default ask."},
                        "reply_to": {"type": "integer", "description": "Message seq this replies to."},
                        "reply_all": {"type": "boolean", "description": "Send the reply to everyone who received the parent message."}
                    },
                    "required": ["to", "body"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "group_milestone",
                "description": "List, propose, accept, reject, or update milestones. Members propose milestones; the Orchestrator accepts them. A proposal is visible on the shared board as status=proposed. Do not delete milestones; ask the Orchestrator.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["list", "propose", "accept", "reject", "update"]},
                        "milestone_id": {"type": "string", "description": "Target milestone for accept/reject/update."},
                        "title": {"type": "string"},
                        "detail": {"type": "string"},
                        "reason": {"type": "string", "description": "Why the milestone is needed (propose)."},
                        "depends_on": {"type": "array", "items": {"type": "string"}},
                        "version": {"type": "integer", "description": "Expected version for update; stale writes are rejected."},
                        "note": {"type": "string", "description": "Accept/reject note."}
                    },
                    "required": ["action"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "group_task",
                "description": "Add a work item under an existing live milestone. The item is owned by you. Use this when you discover concrete follow-up work that does not need a new milestone.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "milestone_id": {"type": "string"},
                        "title": {"type": "string"},
                        "detail": {"type": "string"},
                        "acceptance": {"type": "array", "description": "Machine-checkable or clearly manual acceptance criteria."},
                        "priority": {"type": "integer"}
                    },
                    "required": ["milestone_id", "title"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "group_standup",
                "description": "Set or clear the proactive standup interval for this project. The Orchestrator reviews the board and messages the team at that interval while the project is running.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "minutes": {"type": "integer", "minimum": 0, "maximum": 1440, "description": "0 disables standups; 30 is the default."}
                    },
                    "required": ["minutes"]
                }
            }
        }),
    ]
}

fn target_list(args: &Value) -> Vec<String> {
    match args.get("to") {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(Value::String(value)) => vec![value.clone()],
        _ => vec!["all".to_string()],
    }
}

fn clip(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

pub(crate) async fn group_send(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let Some(group) = &ctx.group else {
        return ToolOutcome::err("group_send is only available inside a group project run");
    };
    let body = args
        .get("body")
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(body) = body else {
        return ToolOutcome::err("group_send needs a non-empty body");
    };
    let to = target_list(args);
    let intent = args.get("intent").and_then(Value::as_str).unwrap_or("ask");
    let reply_to = args
        .get("reply_to")
        .and_then(Value::as_i64)
        .or(group.trigger_seq);
    let reply_all = args
        .get("reply_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let from_kind = match group.kind {
        GroupRunKind::Supervisor | GroupRunKind::Standup => "supervisor",
        _ => "member",
    };
    match store_for(ctx)
        .send_addressed(NewGroupMessage {
            project_id: &group.project_id,
            body,
            to: &to,
            kind: "note",
            intent: if intent == "note" { "ask" } else { intent },
            from_kind,
            from_member_id: group.member_id.as_deref(),
            from_label: &group.display,
            item_id: group.item_id.as_deref(),
            run_id: group.run_id.as_deref(),
            reply_to,
            reply_all,
            deliver: true,
        })
        .await
    {
        Ok(seq) => ToolOutcome::ok(format!(
            "[OK] Message #{seq} sent to {}. Recipients are woken on their next turn.",
            to.join(", ")
        )),
        Err(error) => ToolOutcome::err(format!("[ERR] group_send failed: {error}")),
    }
}

pub(crate) async fn group_inbox(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let Some(group) = &ctx.group else {
        return ToolOutcome::err("group_inbox is only available inside a group project run");
    };
    let store = store_for(ctx);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let messages = if unread_only {
        if let Some(member_id) = &group.member_id {
            store
                .unread_for_member(&group.project_id, member_id, limit)
                .await
        } else {
            store.unread_for_supervisor(&group.project_id, limit).await
        }
    } else {
        store.detail(&group.project_id, 120).await.map(|detail| {
            detail["messages"]
                .as_array()
                .map(|messages| {
                    let start = messages.len().saturating_sub(limit);
                    messages[start..].to_vec()
                })
                .unwrap_or_default()
        })
    };
    match messages {
        Ok(messages) if messages.is_empty() => ToolOutcome::ok("[OK] No messages."),
        Ok(messages) => {
            let body = messages
                .iter()
                .map(|message| {
                    format!(
                        "#{} {} → {} [{}]: {}",
                        message["seq"].as_i64().unwrap_or(0),
                        message["from"].as_str().unwrap_or("unknown"),
                        message["to"].as_str().unwrap_or("all"),
                        message["kind"].as_str().unwrap_or("note"),
                        clip(message["body"].as_str().unwrap_or(""), 1_200)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            ToolOutcome::ok(format!("[GROUP INBOX]\n{body}"))
        }
        Err(error) => ToolOutcome::err(format!("[ERR] group_inbox failed: {error}")),
    }
}

pub(crate) async fn group_milestone(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let Some(group) = &ctx.group else {
        return ToolOutcome::err("group_milestone is only available inside a group project run");
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("list")
        .to_ascii_lowercase();
    let store = store_for(ctx);
    match action.as_str() {
        "list" => group_board(ctx, args).await,
        "propose" => {
            let Some(member_id) = group.member_id.as_deref() else {
                return ToolOutcome::err("only a member can propose a milestone");
            };
            match store
                .propose_milestone(&group.project_id, args, member_id)
                .await
            {
                Ok(value) => ToolOutcome::ok(format!(
                    "[OK] Proposed milestone {} — visible on the board and sent to the Orchestrator.",
                    value["id"].as_str().unwrap_or("")
                )),
                Err(error) => ToolOutcome::err(format!("[ERR] propose failed: {error}")),
            }
        }
        "update" => {
            let Some(member_id) = group.member_id.as_deref() else {
                return ToolOutcome::err("use group_update to edit milestones as the Orchestrator");
            };
            match store
                .update_proposed_milestone(&group.project_id, args, member_id)
                .await
            {
                Ok(message) => ToolOutcome::ok(format!("[OK] {message}")),
                Err(error) => ToolOutcome::err(format!("[ERR] milestone update failed: {error}")),
            }
        }
        "accept" | "reject" => {
            if group.member_id.is_some() {
                return ToolOutcome::err(
                    "only the Orchestrator or owner can accept/reject a milestone proposal",
                );
            }
            let Some(milestone_id) = args.get("milestone_id").and_then(Value::as_str) else {
                return ToolOutcome::err("accept/reject needs milestone_id");
            };
            let note = args.get("note").and_then(Value::as_str).unwrap_or("");
            match store
                .resolve_milestone_proposal(
                    &group.project_id,
                    milestone_id,
                    action == "accept",
                    note,
                    &group.display,
                )
                .await
            {
                Ok(message) => ToolOutcome::ok(format!("[OK] {message}")),
                Err(error) => ToolOutcome::err(format!("[ERR] milestone review failed: {error}")),
            }
        }
        other => ToolOutcome::err(format!(
            "[ERR] unknown group_milestone action '{other}' (list, propose, update, accept, reject)"
        )),
    }
}

pub(crate) async fn group_task(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let Some(group) = &ctx.group else {
        return ToolOutcome::err("group_task is only available inside a group project run");
    };
    let Some(member_id) = group.member_id.as_deref() else {
        return ToolOutcome::err("group_task is only available to a project member");
    };
    if args
        .get("acceptance")
        .and_then(Value::as_array)
        .is_none_or(|acceptance| acceptance.is_empty())
    {
        return ToolOutcome::err("group_task needs at least one acceptance criterion");
    }
    match store_for(ctx)
        .add_item_for_member(&group.project_id, args, member_id)
        .await
    {
        Ok(message) => ToolOutcome::ok(format!("[OK] {message}")),
        Err(error) => ToolOutcome::err(format!("[ERR] group_task failed: {error}")),
    }
}

pub(crate) async fn group_standup(ctx: &RunContext, args: &Value) -> ToolOutcome {
    let Some(group) = &ctx.group else {
        return ToolOutcome::err("group_standup is only available inside a group project run");
    };
    if !matches!(group.kind, GroupRunKind::Supervisor | GroupRunKind::Standup) {
        return ToolOutcome::err("only the Orchestrator can set the standup interval");
    }
    let Some(minutes) = args.get("minutes").and_then(Value::as_i64) else {
        return ToolOutcome::err("group_standup needs minutes");
    };
    match store_for(ctx)
        .set_standup_minutes(&group.project_id, minutes)
        .await
    {
        Ok(()) => ToolOutcome::ok(if minutes > 0 {
            format!("[OK] Standups every {minutes} minutes.")
        } else {
            "[OK] Standups disabled.".to_string()
        }),
        Err(error) => ToolOutcome::err(format!("[ERR] group_standup failed: {error}")),
    }
}

pub(crate) async fn create_group(ctx: &RunContext, args: &Value) -> ToolOutcome {
    match store_for(ctx)
        .create_with_origin(args, &ctx.workspace_id, &ctx.chat_id)
        .await
    {
        Ok(detail) => ToolOutcome::ok(format!(
            "[OK] Group project '{}' created at {}.\nGroup progress is event-driven; call group_board once when the user asks for status.",
            detail["id"].as_str().unwrap_or(""),
            detail["path"].as_str().unwrap_or("")
        )),
        Err(error) => ToolOutcome::err(format!("[ERR] create_group failed: {error}")),
    }
}

pub(crate) async fn group_board(ctx: &RunContext, args: &Value) -> ToolOutcome {
    if !crate::status_budget::allow(&ctx.chat_id, crate::status_budget::StatusKind::Group) {
        return ToolOutcome::err(
            "[STATUS ALREADY CHECKED] Group progress is event-driven. Wait for the next [GROUP RESULT] or answer with the last known state. Do not poll.",
        );
    }
    let project_id = match group_project(ctx, args) {
        Ok(project_id) => project_id,
        Err(error) => return ToolOutcome::err(format!("[ERR] group_board: {error}")),
    };
    match store_for(ctx).detail(&project_id, 60).await {
        Ok(detail) => ToolOutcome::ok(format_board(&detail)),
        Err(error) => ToolOutcome::err(format!("[ERR] group_board failed: {error}")),
    }
}

pub(crate) async fn group_item_detail(ctx: &RunContext, args: &Value) -> ToolOutcome {
    if !crate::status_budget::allow(&ctx.chat_id, crate::status_budget::StatusKind::Group) {
        return ToolOutcome::err(
            "[STATUS ALREADY CHECKED] Group progress is event-driven. Wait for the next [GROUP RESULT] or answer with the last known state. Do not poll.",
        );
    }
    let project_id = match group_project(ctx, args) {
        Ok(project_id) => project_id,
        Err(error) => return ToolOutcome::err(format!("[ERR] group_item_detail: {error}")),
    };
    let Some(item_id) = args.get("item_id").and_then(Value::as_str) else {
        return ToolOutcome::err("[ERR] group_item_detail requires item_id");
    };
    match store_for(ctx).item(&project_id, item_id).await {
        Ok(item) => ToolOutcome::ok(
            serde_json::to_string_pretty(&item).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err(error) => ToolOutcome::err(format!("[ERR] group_item_detail failed: {error}")),
    }
}

pub(crate) async fn group_events(ctx: &RunContext, args: &Value) -> ToolOutcome {
    if !crate::status_budget::allow(&ctx.chat_id, crate::status_budget::StatusKind::Group) {
        return ToolOutcome::err(
            "[STATUS ALREADY CHECKED] Group progress is event-driven. Wait for the next [GROUP RESULT] or answer with the last known state. Do not poll.",
        );
    }
    let project_id = match group_project(ctx, args) {
        Ok(project_id) => project_id,
        Err(error) => return ToolOutcome::err(format!("[ERR] group_events: {error}")),
    };
    let since = args.get("since").and_then(Value::as_i64).unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    match store_for(ctx).events(&project_id, since, limit).await {
        Ok(events) => {
            if events.is_empty() {
                return ToolOutcome::ok("[OK] No events.");
            }
            let lines = events
                .iter()
                .map(|event| {
                    format!(
                        "#{} {} {} {}",
                        event["seq"].as_i64().unwrap_or(0),
                        event["kind"].as_str().unwrap_or(""),
                        event["actor"].as_str().unwrap_or(""),
                        event["item_id"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>();
            ToolOutcome::ok(format!("[GROUP EVENTS]\n{}", lines.join("\n")))
        }
        Err(error) => ToolOutcome::err(format!("[ERR] group_events failed: {error}")),
    }
}

pub(crate) async fn group_update(ctx: &RunContext, args: &Value) -> ToolOutcome {
    if ctx
        .group
        .as_ref()
        .is_some_and(|group| group.member_id.is_some())
    {
        return ToolOutcome::err(
            "[BLOCKED] group_update is the Orchestrator/admin surface. Use group_milestone or group_task.",
        );
    }
    let project_id = match group_project(ctx, args) {
        Ok(project_id) => project_id,
        Err(error) => return ToolOutcome::err(format!("[ERR] group_update: {error}")),
    };
    let Some(op) = args.get("op").and_then(Value::as_str) else {
        return ToolOutcome::err("[ERR] group_update requires op");
    };
    let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
    match store_for(ctx).update(&project_id, op, &params).await {
        Ok(result) => ToolOutcome::ok(format!(
            "[OK] {}",
            result["message"].as_str().unwrap_or("updated")
        )),
        Err(error) => ToolOutcome::err(format!("[ERR] group_update failed: {error}")),
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn group_tool_pack_covers_board_mail_planning_and_standup() {
        let names: Vec<String> = group_tool_specs()
            .iter()
            .filter_map(|spec| {
                spec.get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        for expected in [
            "group_board",
            "group_inbox",
            "group_send",
            "group_milestone",
            "group_task",
            "group_standup",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "missing {expected}"
            );
        }
        let to = target_list(&json!({"to": ["Developer 1", "UI 1"]}));
        assert_eq!(to, vec!["Developer 1", "UI 1"]);
        assert_eq!(target_list(&json!({"to": "everyone"})), vec!["everyone"]);
    }

    async fn group_ctx(root: &std::path::Path, project_id: &str, member: Value) -> RunContext {
        use stark_providers::{Provider, ProviderConfig};
        use stark_store::ChatStore;
        use std::sync::{Arc, Mutex};
        use tokio::sync::broadcast;
        use tokio_util::sync::CancellationToken;

        let store = ChatStore::open(root).await.unwrap();
        let provider = Provider::new(ProviderConfig {
            mode: "deepseek".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap();
        let (tx, _) = broadcast::channel(16);
        RunContext {
            group: Some(GroupRunContext {
                store_root: root.join("projects"),
                project_id: project_id.to_string(),
                member_id: member["id"].as_str().map(str::to_string),
                display: member["display"].as_str().unwrap_or("Member").to_string(),
                agent_key: member["agent_key"]
                    .as_str()
                    .unwrap_or("developer")
                    .to_string(),
                item_id: None,
                run_id: Some("tool-run".to_string()),
                trigger_seq: None,
                depth: 0,
                kind: GroupRunKind::Chat,
            }),
            chat_id: "group-tool-chat".to_string(),
            workspace_id: "ws-harness".to_string(),
            workspace: root.to_path_buf(),
            role: member["display"].as_str().map(str::to_string),
            scope: "developer".to_string(),
            depth: 0,
            file_access: crate::FileAccess::Read,
            model: "mock".to_string(),
            temperature: 0.2,
            images: Vec::new(),
            provider,
            store,
            questions: Arc::new(stark_tools::QuestionBroker::new()),
            tx,
            latest: Arc::new(Mutex::new(None)),
            steering: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            follow_up: Arc::new(Mutex::new(std::collections::VecDeque::new())),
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
    async fn group_tools_send_tag_add_task_and_propose_a_milestone() {
        let dir = tempfile::tempdir().unwrap();
        let groups = GroupStore::new(dir.path().join("projects"));
        groups
            .create(
                &json!({
                    "id": "tool-project",
                    "goal": "Test tools",
                    "members": [{"agent_key": "developer", "amount": 3}],
                    "milestones": [{"id": "m1", "title": "Build"}]
                }),
                "ws-harness",
            )
            .await
            .unwrap();
        let detail = groups.detail("tool-project", 0).await.unwrap();
        let first = detail["members"][0].clone();
        let second = detail["members"][1].clone();
        let third = detail["members"][2].clone();
        let second_display = second["display"].as_str().unwrap().to_string();
        let third_display = third["display"].as_str().unwrap().to_string();
        let ctx = group_ctx(dir.path(), "tool-project", first.clone()).await;

        let sent = group_send(
            &ctx,
            &json!({
                "to": [second_display, third_display],
                "body": "Schema is ready",
                "intent": "handoff"
            }),
        )
        .await;
        assert!(!sent.is_error, "{}", sent.content);
        assert_eq!(
            groups
                .unread_for_member("tool-project", second["id"].as_str().unwrap(), 10)
                .await
                .unwrap()
                .len(),
            1
        );

        let task = group_task(
            &ctx,
            &json!({
                "milestone_id": "m1",
                "title": "Wire the client",
                "detail": "Use the v2 schema",
                "acceptance": ["The client points at v2"]
            }),
        )
        .await;
        assert!(!task.is_error, "{}", task.content);
        let detail = groups.detail("tool-project", 20).await.unwrap();
        assert!(detail["items"].as_array().unwrap().iter().any(|item| {
            item["title"] == "Wire the client" && item["owner_member_id"] == first["id"]
        }));

        let proposal = group_milestone(
            &ctx,
            &json!({"action": "propose", "title": "Research", "reason": "The API is unclear"}),
        )
        .await;
        assert!(!proposal.is_error, "{}", proposal.content);
        assert_eq!(
            groups
                .unread_for_supervisor("tool-project", 10)
                .await
                .unwrap()
                .len(),
            1
        );
        let standup = group_standup(&ctx, &json!({"minutes": 30})).await;
        assert!(standup.is_error, "members cannot set standups");
    }
}

fn format_board(detail: &Value) -> String {
    let project = &detail["project"];
    let mut lines = vec![format!(
        "[GROUP] {} — {}",
        detail["id"].as_str().unwrap_or(""),
        project["status"].as_str().unwrap_or("unknown")
    )];
    lines.push(format!(
        "title: {}",
        project["title"].as_str().unwrap_or("")
    ));
    lines.push(format!("goal: {}", project["goal"].as_str().unwrap_or("")));
    lines.push(format!(
        "cycle: {} · plan: {} · status: {}",
        project["cycle"].as_i64().unwrap_or(1),
        project["plan_status"].as_str().unwrap_or("none"),
        project["status"].as_str().unwrap_or("unknown")
    ));
    if let Some(members) = detail["members"].as_array() {
        let names = members
            .iter()
            .map(|member| {
                format!(
                    "{} ({}{})",
                    member["display"].as_str().unwrap_or("Agent"),
                    member["agent_key"].as_str().unwrap_or("developer"),
                    member["current_item"]
                        .as_str()
                        .map(|item| format!(", working on {item}"))
                        .unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("team: {names}"));
    }
    lines.push("milestones:".to_string());
    for milestone in detail["milestones"].as_array().into_iter().flatten() {
        lines.push(format!(
            "- [{}] {} ({}, v{}){}",
            milestone["status"].as_str().unwrap_or(""),
            milestone["title"].as_str().unwrap_or(""),
            milestone["id"].as_str().unwrap_or(""),
            milestone["version"].as_i64().unwrap_or(0),
            milestone["proposed_by"]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(|value| format!(" proposed by {value}"))
                .unwrap_or_default()
        ));
    }
    lines.push("items:".to_string());
    for item in detail["items"].as_array().into_iter().flatten() {
        lines.push(format!(
            "- [{}] {} ({})",
            item["status"].as_str().unwrap_or(""),
            item["title"].as_str().unwrap_or(""),
            item["id"].as_str().unwrap_or("")
        ));
    }
    lines.join("\n")
}
