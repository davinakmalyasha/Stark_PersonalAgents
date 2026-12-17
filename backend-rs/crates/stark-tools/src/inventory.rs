//! Unified built-in tool inventory: one entry per tool.
//!
//! This is the single source of truth for tool metadata. The contract JSON
//! (`backend-rs/specs/tool-specs.json`) stays frozen as the wire schema, but
//! every Rust-side list derives from here:
//! - `IMPLEMENTED` membership -> [`is_implemented`]
//! - plan-mode write guard -> [`is_plan_write`]
//! - read-only access guard -> [`is_read_blocked`]
//!
//! Adding a tool = add one `ToolMeta` entry here, add the contract JSON
//! entry, and add the `dispatch` arm. Tests fail loudly if any of those steps
//! is missed.

pub struct ToolMeta {
    pub name: &'static str,
    /// Blocked at dispatch in plan mode (`PLAN_WRITE_TOOLS` semantics).
    pub plan_write: bool,
    /// Unconditionally blocked for `access == "read"` agents. Conditional
    /// guards (bash/job/browser_act/agent) stay in `lib.rs`.
    pub read_blocked: bool,
    /// Callable from inside a `execute` program. Direct-only tools
    /// (subagents, user questions, jobs, schedules, canvas, `execute` itself)
    /// must be called directly.
    pub program: bool,
    /// Opts into the Code Mode catalog (OpenCode `options.codemode !== false`).
    /// Core shell/file/search tools stay direct in the base surface and join
    /// the catalog only under `full_codemode`; every other program-capable
    /// tool is catalog-only.
    pub codemode: bool,
    /// Short past-tense verb for the activity timeline.
    pub verb: &'static str,
    /// Gerund phrase for grouped summaries ("read files").
    pub summary: &'static str,
}

pub const INVENTORY: &[ToolMeta] = &[
    ToolMeta {
        name: "structured_output",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Returned result",
        summary: "returned the result",
    },
    ToolMeta {
        name: "todowrite",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Updated todos",
        summary: "updated the todo list",
    },
    ToolMeta {
        name: "opencode.models",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Listed models",
        summary: "listed models",
    },
    ToolMeta {
        name: "opencode.session.rename",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Renamed session",
        summary: "renamed a session",
    },
    ToolMeta {
        name: "opencode.session.move",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Moved session",
        summary: "moved a session",
    },
    ToolMeta {
        name: "opencode.session.search",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Searched sessions",
        summary: "searched sessions",
    },
    ToolMeta {
        name: "opencode.session.read",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read session",
        summary: "read a session",
    },
    ToolMeta {
        name: "opencode.session.create",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Created session",
        summary: "created a session",
    },
    ToolMeta {
        name: "opencode.session.prompt",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Prompted session",
        summary: "prompted a session",
    },
    ToolMeta {
        name: "opencode.session.interrupt",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Interrupted session",
        summary: "interrupted a session",
    },
    ToolMeta {
        name: "cancel",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Cancelled work",
        summary: "cancelled background work",
    },
    ToolMeta {
        name: "wait",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Waited for jobs",
        summary: "waited for background jobs",
    },
    ToolMeta {
        name: "opencode.worktree_create",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Created worktree",
        summary: "created a worktree",
    },
    ToolMeta {
        name: "opencode.worktree_list",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Listed worktrees",
        summary: "listed worktrees",
    },
    ToolMeta {
        name: "opencode.worktree_remove",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Removed worktree",
        summary: "removed a worktree",
    },
    ToolMeta {
        name: "opencode.list_mcp_resources",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Listed MCP resources",
        summary: "listed MCP resources",
    },
    ToolMeta {
        name: "opencode.read_mcp_resource",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read MCP resource",
        summary: "read an MCP resource",
    },
    ToolMeta {
        name: "opencode.list_mcp_events",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Listed MCP events",
        summary: "listed MCP events",
    },
    ToolMeta {
        name: "artifact_create",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Published artifact",
        summary: "published an artifact",
    },
    ToolMeta {
        name: "artifact_read",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read artifact",
        summary: "read an artifact",
    },
    ToolMeta {
        name: "artifact_update",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Updated artifact",
        summary: "updated an artifact",
    },
    ToolMeta {
        name: "generate_image",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Generated image",
        summary: "generated an image",
    },
    ToolMeta {
        name: "generate_video",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Generated video",
        summary: "generated a video",
    },
    ToolMeta {
        name: "classify",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Classified",
        summary: "classified content",
    },
    ToolMeta {
        name: "artifact_delete",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Deleted artifact",
        summary: "deleted an artifact",
    },
    ToolMeta {
        name: "browser_act",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Used browser",
        summary: "used the browser",
    },
    ToolMeta {
        name: "delegate",
        plan_write: true,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Delegated",
        summary: "created an agent",
    },
    ToolMeta {
        name: "delegation_status",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Checked delegation",
        summary: "checked delegations",
    },
    ToolMeta {
        name: "job_message",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Messaged job",
        summary: "messaged a job",
    },
    ToolMeta {
        name: "job_cancel",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Cancelled job",
        summary: "cancelled a job",
    },
    ToolMeta {
        name: "give_note",
        plan_write: false,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Left note",
        summary: "left a note",
    },
    ToolMeta {
        name: "dfd_bridge",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Used DFD bridge",
        summary: "used the DFD bridge",
    },
    ToolMeta {
        name: "create_client",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Created client",
        summary: "created a client",
    },
    ToolMeta {
        name: "files_changed",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Listed changes",
        summary: "listed changed files",
    },
    ToolMeta {
        name: "read_pdf",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read PDF",
        summary: "read a PDF",
    },
    ToolMeta {
        name: "create_docx",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Created docx",
        summary: "created a docx",
    },
    ToolMeta {
        name: "create_xlsx",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Created xlsx",
        summary: "created an xlsx",
    },
    ToolMeta {
        name: "workspace",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Managed workspace",
        summary: "managed workspaces",
    },
    ToolMeta {
        name: "create_group",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Created group",
        summary: "created a group",
    },
    ToolMeta {
        name: "group_board",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read group board",
        summary: "read the group board",
    },
    ToolMeta {
        name: "group_item_detail",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read group item",
        summary: "read a group item",
    },
    ToolMeta {
        name: "group_events",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Read group events",
        summary: "read group events",
    },
    ToolMeta {
        name: "group_update",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Updated group",
        summary: "updated a group",
    },
    ToolMeta {
        name: "schedule",
        plan_write: false,
        read_blocked: true,
        program: false,
        codemode: false,
        verb: "Scheduled",
        summary: "managed schedules",
    },
    ToolMeta {
        name: "look_at_screen",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Looked at screen",
        summary: "looked at the screen",
    },
    ToolMeta {
        name: "set_screen_share",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: true,
        verb: "Set screen share",
        summary: "set screen sharing",
    },
    ToolMeta {
        name: "canvas_mode",
        plan_write: false,
        read_blocked: true,
        program: false,
        codemode: false,
        verb: "Used canvas",
        summary: "used the canvas",
    },
    ToolMeta {
        // Pure dispatcher: inner calls pass through the same plan/read-only
        // gates, so the wrapper itself is never the write-class tool.
        name: "execute",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Ran code",
        summary: "ran code",
    },
    ToolMeta {
        name: "agent",
        plan_write: true,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Managed agent",
        summary: "managed an agent",
    },
    ToolMeta {
        name: "shell",
        plan_write: false,
        read_blocked: false,
        program: true,
        // OpenCode registers core tools with `codemode: false`; they join
        // the catalog only under `full_codemode`.
        codemode: false,
        verb: "Ran command",
        summary: "ran commands",
    },
    ToolMeta {
        name: "job",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Managed job",
        summary: "managed a job",
    },
    ToolMeta {
        name: "read",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: false,
        verb: "Read",
        summary: "read files",
    },
    ToolMeta {
        name: "apply_patch",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: false,
        verb: "Patched",
        summary: "patched files",
    },
    ToolMeta {
        name: "edit",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: false,
        verb: "Edited",
        summary: "edited files",
    },
    ToolMeta {
        name: "write",
        plan_write: true,
        read_blocked: true,
        program: true,
        codemode: false,
        verb: "Wrote",
        summary: "wrote files",
    },
    ToolMeta {
        name: "glob",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: false,
        verb: "Listed files",
        summary: "explored files",
    },
    ToolMeta {
        name: "grep",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: false,
        verb: "Searched",
        summary: "searched code",
    },
    ToolMeta {
        name: "webfetch",
        plan_write: false,
        read_blocked: false,
        program: true,
        codemode: false,
        verb: "Fetched",
        summary: "fetched URLs",
    },
    ToolMeta {
        name: "ask_user_question",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Asked",
        summary: "asked a question",
    },
    ToolMeta {
        name: "skill",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Loaded skill",
        summary: "loaded a skill",
    },
    ToolMeta {
        name: "spawn_agent",
        plan_write: true,
        read_blocked: true,
        program: false,
        codemode: false,
        verb: "Spawned agent",
        summary: "created an agent",
    },
    ToolMeta {
        name: "message_agent",
        plan_write: true,
        read_blocked: true,
        program: false,
        codemode: false,
        verb: "Messaged agent",
        summary: "messaged an agent",
    },
    ToolMeta {
        name: "wait_agent",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Waited for agent",
        summary: "waited for an agent",
    },
    ToolMeta {
        name: "interrupt_agent",
        plan_write: true,
        read_blocked: true,
        program: false,
        codemode: false,
        verb: "Interrupted agent",
        summary: "interrupted an agent",
    },
    ToolMeta {
        name: "close_agent",
        plan_write: true,
        read_blocked: true,
        program: false,
        codemode: false,
        verb: "Closed agent",
        summary: "closed an agent",
    },
    ToolMeta {
        name: "tool_search",
        plan_write: false,
        read_blocked: false,
        program: false,
        codemode: false,
        verb: "Searched tools",
        summary: "searched tools",
    },
    ToolMeta {
        name: "personal_os",
        plan_write: true,
        read_blocked: false,
        program: true,
        codemode: true,
        verb: "Used personal OS",
        summary: "managed personal data",
    },
];

pub fn find(name: &str) -> Option<&'static ToolMeta> {
    INVENTORY.iter().find(|tool| tool.name == name)
}

pub fn is_implemented(name: &str) -> bool {
    find(name).is_some()
}

pub fn is_plan_write(name: &str) -> bool {
    find(name).is_some_and(|tool| tool.plan_write)
}

pub fn is_read_blocked(name: &str) -> bool {
    find(name).is_some_and(|tool| tool.read_blocked)
}

pub fn is_program(name: &str) -> bool {
    find(name).is_some_and(|tool| tool.program)
}

/// OpenCode `options.codemode !== false`: the tool opts into the Code Mode
/// catalog. Core shell/file/search tools opt out and stay direct unless
/// `full_codemode` pins them.
pub fn is_codemode(name: &str) -> bool {
    find(name).is_some_and(|tool| tool.codemode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn no_duplicate_names() {
        let mut seen = HashSet::new();
        for tool in INVENTORY {
            assert!(
                seen.insert(tool.name),
                "duplicate inventory entry: {}",
                tool.name
            );
        }
    }

    #[test]
    fn matches_exposed_contract() {
        let file = crate::contract();
        let exposed: Vec<&str> = file
            .tools
            .iter()
            .filter(|tool| tool.exposed)
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(
            exposed.len(),
            INVENTORY.len(),
            "inventory drifted from exposed contract tools"
        );
        for tool in INVENTORY {
            assert!(
                exposed.contains(&tool.name),
                "inventory tool missing from contract: {}",
                tool.name
            );
        }
        for name in &exposed {
            assert!(
                find(name).is_some(),
                "exposed contract tool missing from inventory: {name}"
            );
        }
    }

    #[test]
    fn guard_quirks_preserved() {
        // delegate is plan-guarded but callable in read-only mode (core handles it).
        assert!(is_plan_write("delegate") && !is_read_blocked("delegate"));
        // schedule is read-blocked but allowed in plan mode.
        assert!(is_read_blocked("schedule") && !is_plan_write("schedule"));
        // workspace is the registry primitive: visible in plan mode and in
        // read-only specs; create/remove are gated at dispatch by action.
        assert!(!is_plan_write("workspace") && !is_read_blocked("workspace"));
        assert!(is_implemented("workspace"));
        // Removed tools stay removed: no handler, no guard entry.
        assert!(!is_plan_write("github_apply_gate") && !is_implemented("github_apply_gate"));
        // Apply-patch is the mutating tool; read is non-mutating.
        assert!(is_plan_write("apply_patch") && is_read_blocked("apply_patch"));
        assert!(!is_plan_write("read") && !is_read_blocked("read"));
    }

    #[test]
    fn program_flags_match_legacy_direct_only_set() {
        // Previously hardcoded DISALLOWED in codemode.rs; now data.
        let direct_only = [
            "execute",
            "cancel",
            "wait",
            "ask_user",
            "ask_user_question",
            "delegate",
            "delegation_status",
            "call_subagent",
            "spawn_agent",
            "message_agent",
            "wait_agent",
            "interrupt_agent",
            "close_agent",
            "job",
            "job_message",
            "job_cancel",
            "schedule",
            "canvas_mode",
            "tool_search",
            "todowrite",
            "skill",
            "agent",
            "structured_output",
        ];
        for tool in INVENTORY {
            assert_eq!(
                is_program(tool.name),
                !direct_only.contains(&tool.name),
                "program flag drift for {}",
                tool.name
            );
        }
    }
}
