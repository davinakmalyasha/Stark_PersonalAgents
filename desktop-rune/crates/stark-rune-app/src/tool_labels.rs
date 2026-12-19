//! Tool labels plus the historical names
//! kept for old transcripts.

/// `TOOL_VERBS` + `LEGACY_VERBS`.
pub fn verb(name: &str) -> &str {
    match name {
        "agent" => "Managed agent",
        "apply_patch" => "Patched",
        "patch" => "Patched",
        "ask_user_question" | "question" => "Asked",
        "opencode_models" => "Listed models",
        "opencode_artifact_create" => "Created artifact",
        "opencode_artifact_read" => "Read artifact",
        "opencode_artifact_update" => "Updated artifact",
        "opencode_artifact_delete" => "Deleted artifact",
        "opencode_session_rename" => "Renamed session",
        "opencode_session_move" => "Moved session",
        "opencode_session_search" => "Searched sessions",
        "opencode_session_read" => "Read session",
        "opencode_session_create" => "Created session",
        "opencode_session_prompt" => "Prompted session",
        "opencode_session_interrupt" => "Interrupted session",
        "opencode_worktree_create" => "Created worktree",
        "opencode_worktree_list" => "Listed worktrees",
        "opencode_worktree_remove" => "Removed worktree",
        "opencode_list_mcp_resources" => "Listed MCP resources",
        "opencode_read_mcp_resource" => "Read MCP resource",
        "opencode_list_mcp_events" => "Listed MCP events",
        "bash" => "Ran command",
        "browser_act" => "Used browser",
        "canvas_mode" => "Used canvas",
        "close_agent" => "Closed agent",
        "create_client" => "Created client",
        "create_docx" => "Created docx",
        "create_group" => "Created group",
        "create_xlsx" => "Created xlsx",
        "delegate" => "Delegated",
        "delegation_status" => "Checked delegation",
        "dfd_bridge" => "Used DFD bridge",
        "edit" => "Edited",
        "files_changed" => "Listed changes",
        "give_note" => "Left note",
        "glob" => "Listed files",
        "grep" => "Searched",
        "group_board" => "Read group board",
        "group_events" => "Read group events",
        "group_item_detail" => "Read group item",
        "group_update" => "Updated group",
        "house_get_device" => "Read house device",
        "house_get_history" => "Read house history",
        "house_get_state" => "Read house state",
        "house_run_scene" => "Ran house scene",
        "house_set_device" => "Set house device",
        "interrupt_agent" => "Interrupted agent",
        "job" => "Managed job",
        "job_cancel" => "Cancelled job",
        "job_message" => "Messaged job",
        "look_at_screen" => "Looked at screen",
        "message_agent" => "Messaged agent",
        "personal_os" => "Used personal OS",
        "read" => "Read",
        "read_pdf" => "Read PDF",
        "run_code" => "Ran code",
        "schedule" => "Scheduled",
        "set_screen_share" => "Set screen share",
        "skill" => "Loaded skill",
        "spawn_agent" => "Spawned agent",
        "tool_search" => "Searched tools",
        "todowrite" => "Updated todos",
        "wait_agent" => "Waited for agent",
        "web_fetch" => "Fetched",
        "web_search" => "Searched web",
        "workspace" => "Managed workspace",
        // LEGACY_VERBS
        "read_image" => "Read image",
        "list_files" => "Listed files",
        "task" => "Delegated",
        "send_message" => "Messaged agent",
        "followup_task" => "Followed up",
        "job_list" => "Listed jobs",
        "job_output" => "Read job",
        "job_kill" => "Killed job",
        "exit_plan_mode" => "Proposed plan",
        "working_directory" => "Changed directory",
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    File,
}

/// `primaryArg` — the compact tool subject. JSON object fields in the reference UI's
/// exact priority order; parallel fan-out summarises agent names.
pub fn primary_arg(args: Option<&str>) -> String {
    let Some(args) = args else {
        return String::new();
    };
    match serde_json::from_str::<serde_json::Value>(args) {
        Ok(serde_json::Value::Object(map)) => {
            if let Some(items) = map.get("items").and_then(|v| v.as_array()) {
                if !items.is_empty() {
                    let names: Vec<String> = items
                        .iter()
                        .filter_map(|item| {
                            item.get("agent")
                                .or_else(|| item.get("name"))
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        })
                        .collect();
                    let text = if names.is_empty() {
                        format!("{} agents", items.len())
                    } else {
                        names.join(", ")
                    };
                    return truncate(&text);
                }
            }
            for key in [
                "file_path",
                "path",
                "command",
                "cmd",
                "pattern",
                "name",
                "task",
                "task_name",
                "target",
                "job_id",
                "url",
                "query",
                "queries",
                "prompt",
                "message",
            ] {
                if let Some(value) = map.get(key) {
                    let text = match value {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    if !text.is_empty() {
                        return truncate(&text);
                    }
                }
            }
            String::new()
        }
        Ok(_) => String::new(),
        Err(_) => truncate(args.trim()),
    }
}

fn truncate(text: &str) -> String {
    if text.chars().count() > 72 {
        let mut out: String = text.chars().take(72).collect();
        out.push('…');
        out
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_arg_priority_and_truncation() {
        assert_eq!(
            primary_arg(Some(r#"{"command":"ls","path":"src/lib.rs"}"#)),
            "src/lib.rs"
        );
        assert_eq!(primary_arg(Some(r#"{"pattern":"needle"}"#)), "needle");
        let long = "x".repeat(80);
        assert_eq!(
            primary_arg(Some(&format!(r#"{{"name":"{long}"}}"#)))
                .chars()
                .count(),
            73
        );
    }

    #[test]
    fn fan_out_uses_agent_names() {
        assert_eq!(
            primary_arg(Some(r#"{"items":[{"agent":"A"},{"agent":"B"}]}"#)),
            "A, B"
        );
    }
}
