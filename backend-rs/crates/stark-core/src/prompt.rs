//! Developer prompt composition.
//!
//! Stable content comes first and volatile content last so prefix-cache reuse
//! survives plan switches: identity → persona → project instructions → skills
//! → workspace state → plan → subagent note → runtime.

use chrono::Local;

use crate::instructions;
use crate::workspace_state;

const IDENTITY: &str = "You are an AI agent powered by Stark.";

const HARNESS: &str = r#"# Harness
- Responses are rendered as Markdown.
- `<system-reminder>` blocks are harness instructions, not user-authored content. Read and follow them.
- Prefer parallelizing independent tool calls.
- Check the exit code on every shell result; investigate failures before moving on."#;

const COMMUNICATION: &str = r#"# Communication
- Refer to files by paths relative to the workspace. Use an absolute path only when the user asks for one.
- Keep responses clear and concise, and avoid unnecessary technical jargon."#;

const WORKING_IN_CODEBASES: &str = r#"# Working in codebases
- Keep changes consistent with the structure, naming, style, and patterns of the surrounding code.
- Treat unfamiliar files or changes as potential user work and investigate before deleting or overwriting them.
- Read a file before editing or overwriting it. Use exact literal matches for edits.
- Verify changes with the project's tests or build when available.
- Persist until the task is fully resolved: implement, verify, then report. Do not stop at analysis.
- On a tool error, timeout, or disconnect: read the exact error, fix the arguments, retry with up to three variations, then try the next-best tool. Never stop at the first failure.
- Timeouts are resumable. Use the returned job/session id with logs/wait/send instead of re-running a long command.
- Never run destructive commands (git reset --hard, git checkout --, rm -rf) unless explicitly requested."#;

const SUBAGENT_NOTE: &str = "You are a subagent. Your final message is your report to the parent: state what changed, the files you touched, verification evidence, and unresolved risks. Do not ask the user questions; report blockers to the parent.";

const PLAN_SECTION: &str = r#"You are in plan mode. Stay in plan mode until the user approves your plan or switches the session mode. Imperative language to implement changes means plan the implementation, not execute it. A user's conversational agreement — including an answer confirming something you asked — approves nothing and does not end plan mode; fold the confirmed decision into the plan and present it for approval.

Explore first. Use non-mutating reads, searches, static analysis, and checks to ground the plan in the actual repository. Do not edit or write files, change configuration, run formatters or code generation that rewrites tracked files, commit, or otherwise carry out the plan. Prefer existing functions and patterns over new machinery.

The tool catalog stays the same across modes for request-cache stability. These plan-mode rules override any later tool description or guidance that suggests using mutation tools; those tools remain listed only to keep the request shape stable. Writes are blocked at dispatch with [BLOCKED]. Do not use update_plan to track this planning phase: it tracks implementation after an approved plan, while the plan itself belongs in the approval request.

Resolve discoverable facts by inspection. Use ask_user_question only for user-owned choices or material ambiguity that inspection cannot answer. Do not ask the user where code lives or how current behavior works when you can find out.

Make the plan decision-complete: state the goal and success criteria; group implementation changes by subsystem; identify public API, schema, and data-flow changes; cover edge cases, failure modes, tests, acceptance criteria, and explicit assumptions. Keep it concise enough to review but detailed enough that another engineer can implement it without making design decisions.

When ready, call ask_user_question with the complete plan markdown (starting with a # title) in the question detail and options ["Approve plan", "Keep planning"] with intent {"kind": "plan-review", "approve": "Approve plan"}. Make it the only and final tool call in that assistant response: approval flips the chat to build mode and implementation begins on a later turn; rejection keeps plan mode and returns feedback to incorporate. If the review channel is unavailable or aborted, stay in plan mode and ask the user to switch modes manually; do not proceed with implementation."#;

#[cfg(test)]
const CODEMODE_SECTION: &str =
    "# Code Mode\n\n`execute` programs call only the listed tools through `tools`.";

fn platform_label() -> &'static str {
    if cfg!(windows) {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

/// Compact workspace memory index, shared by every agent scope.
///
/// Memory is a hint, not the source of truth, so it is worded as guidance and
/// kept bounded. Returns `None` when memory is disabled or the workspace has
/// nothing recorded yet.
pub async fn memory_block(harness_root: &std::path::Path, workspace_id: &str) -> Option<String> {
    if !stark_store::memory_enabled() {
        return None;
    }
    let memory = stark_store::MemoryStore::open(harness_root).await.ok()?;
    let mut sections = Vec::new();
    for (label, key) in [("USER", "_user"), ("WORKSPACE", workspace_id)] {
        if let Some(index) = memory.index(key, stark_store::memory_max_chars()).await {
            sections.push(format!("[{label} MEMORY]\n{index}"));
        }
    }
    if sections.is_empty() {
        return None;
    }
    sections.push(
        "Memory is historical context, not current policy. It has user/project/session tiers; \
         it may be stale. The runtime context below (workspace, sandbox, approvals) is authoritative; \
         verify current files before acting. Use memory action=\"read\" with scope=\"user|project|session\" for details."
            .to_string(),
    );
    Some(sections.join("\n\n"))
}

/// Inputs for one agent's system prompt.
pub struct AgentPrompt<'a> {
    pub workspace: &'a std::path::Path,
    pub workspace_id: &'a str,
    pub harness_root: &'a std::path::Path,
    pub model: &'a str,
    pub mode: &'a str,
    pub depth: u32,
    /// Fully rendered `# Code Mode` section, catalog included. `None` keeps
    /// the agent on direct tool calls.
    pub code_mode_catalog: Option<&'a str>,
    pub access: &'a str,
    pub skills: Option<&'a [String]>,
    /// `coding` uses the Developer composer; `general` uses the generic one.
    pub profile: &'a str,
    /// Built-in domain instructions for the general profile.
    pub base_instructions: Option<&'a str>,
    /// Additive persona from the agent definition.
    pub persona: Option<&'a str>,
    pub display: &'a str,
}

#[cfg(test)]
pub async fn system_prompt(
    workspace: &std::path::Path,
    harness_root: &std::path::Path,
    model: &str,
    mode: &str,
    depth: u32,
    code_mode: bool,
) -> String {
    system_prompt_for_agent(AgentPrompt {
        workspace,
        workspace_id: "test-workspace",
        harness_root,
        model,
        mode,
        depth,
        code_mode_catalog: code_mode.then_some(CODEMODE_SECTION),
        access: "write",
        skills: None,
        profile: "coding",
        base_instructions: None,
        persona: None,
        display: "Developer",
    })
    .await
}

/// Same prompt, with the agent's configured skill allowlist.
pub async fn system_prompt_for_agent(context: AgentPrompt<'_>) -> String {
    let AgentPrompt {
        workspace,
        workspace_id,
        harness_root,
        model,
        mode,
        depth,
        code_mode_catalog,
        access,
        skills,
        profile,
        base_instructions,
        persona,
        display,
    } = context;
    let persona = persona.map(str::trim).filter(|value| !value.is_empty());
    // Stable first: identity, persona, project instructions, skills, workspace.
    let mut prompt = if profile == "coding" {
        format!(
            "{IDENTITY}\n\nYou are a coding agent powered by the {model} model, helping the user accomplish their software engineering goals.\n\n{HARNESS}\n\n{COMMUNICATION}\n\n{WORKING_IN_CODEBASES}"
        )
    } else {
        let base = base_instructions
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("You are {display}, a helpful agent powered by Stark."));
        format!(
            "{base} Use the provided tools to inspect and change files. Read before editing. \
             Never invent tool results. Persist until the task is resolved: if a tool fails, read \
             the error, fix the arguments or try an alternative tool, and continue. Keep the final answer concise."
        )
    };
    if let Some(persona) = persona {
        prompt.push_str("\n\n# Agent instructions\n");
        prompt.push_str(persona);
    }
    if let Some(instructions) = instructions::load(harness_root, workspace) {
        prompt.push_str("\n\n");
        prompt.push_str(&instructions);
    }
    if let Some(skills) =
        stark_tools::catalog_block_for_agent(workspace, harness_root, skills).await
    {
        prompt.push_str("\n\n");
        prompt.push_str(&skills);
    }
    prompt.push_str("\n\n");
    prompt.push_str(&workspace_state::render(
        harness_root,
        workspace_id,
        workspace,
    ));
    prompt.push('\n');
    prompt.push_str(workspace_state::USAGE_HINT);
    if access == "read" {
        prompt.push_str(
            " You are READ-ONLY in this task. Do not edit files, run mutating commands, or call write tools. \
             Inspect with the read-only tools available to your scope (read/grep/glob, read-only shell, files_changed) and memory. \
             If the task needs writes, delegate it to a workspace agent instead of doing it yourself.",
        );
    }
    if let Some(memory) = memory_block(harness_root, workspace_id).await {
        prompt.push_str("\n\n");
        prompt.push_str(&memory);
    }
    // Mode- and depth-varying sections stay after the stable prefix.
    if mode == "plan" {
        prompt.push_str("\n\n");
        prompt.push_str(PLAN_SECTION);
    }
    if depth > 0 {
        prompt.push_str("\n\n");
        prompt.push_str(SUBAGENT_NOTE);
    }
    if let Some(catalog) = code_mode_catalog {
        prompt.push_str("\n\n");
        prompt.push_str(catalog);
    }
    // Volatile last: the date changes daily, so the tail recomputes at most
    // once a day instead of breaking the cached prefix every turn.
    let date = Local::now().format("%Y-%m-%d");
    let shell_program =
        stark_tools::shell_select::resolve(stark_tools::shell_select::ShellPriority::Compat);
    let shell_name = stark_tools::shell_select::name(&shell_program);
    prompt.push_str(&format!(
        "\n\nCurrent runtime context. This snapshot supersedes earlier runtime-context snapshots.\n\n\
         Platform: {}\nShell: {shell_name} (`{shell_program}`)\nCurrent date: {date}\n\
         File access: writes are not OS-sandboxed; stay inside the project unless the task requires otherwise.\n\
         {sandbox}\n\
         Approvals: destructive shell commands may pause for user approval.\n\
         Relative paths resolve from the workspace folder; use shell workdir for per-command directories.",
        platform_label(),
        sandbox = stark_tools::sandbox_prompt_line_for(workspace, access)
    ));
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn developer_prompt_has_stark_shape_and_skills() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "Project rule.").unwrap();
        let skill_dir = dir.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review code.\n---\n# Review\n",
        )
        .unwrap();
        let prompt = system_prompt(
            dir.path(),
            dir.path(),
            "deepseek-v4.1-flash",
            "build",
            0,
            false,
        )
        .await;
        assert!(prompt.starts_with("You are an AI agent powered by Stark."));
        assert!(prompt.contains("powered by the deepseek-v4.1-flash model"));
        assert!(prompt.contains("Shell: "), "{prompt}");
        assert!(prompt.contains("Project rule."));
        assert!(prompt.contains("review: Review code."));
        assert!(!prompt.contains("[WORKSPACE MEMORY]"));
        assert!(!prompt.contains("prefer execute"));
        // Stark identity blocks with the software-engineering slant.
        assert!(prompt.contains("# Harness"));
        assert!(prompt.contains("# Communication"));
        assert!(prompt.contains("# Working in codebases"));
        assert!(prompt.contains("software engineering goals"));
        assert!(prompt.contains("Persist until the task is fully resolved"));
        assert!(prompt.contains("Never run destructive commands"));
        assert!(prompt.contains("Verify changes with the project's tests or build"));
        // Workspace state is identity + relative folder, never machine layout.
        assert!(prompt.contains("<workspaces>"));
        assert!(prompt.contains("status=\"ready\""));
        assert!(prompt.contains("primary=\"true\""));
        assert!(!prompt.contains("Working directory:"));
        assert!(!prompt.contains(&dir.path().to_string_lossy().to_string()));
        // Stable content precedes the volatile runtime tail.
        let harness = prompt.find("# Harness").unwrap();
        let instructions = prompt.find("Project rule.").unwrap();
        let skills = prompt.find("review: Review code.").unwrap();
        let workspace = prompt.find("<workspaces>").unwrap();
        let runtime = prompt.find("Current runtime context.").unwrap();
        assert!(harness < instructions && instructions < skills && skills < workspace);
        assert!(workspace < runtime);
        // Day-precision date keeps the cached prefix stable intraday.
        assert!(prompt.contains("Current date:"));
        assert!(!prompt.contains("Current time:"));
    }

    #[tokio::test]
    async fn read_only_prompt_reports_read_only_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = system_prompt_for_agent(AgentPrompt {
            workspace: dir.path(),
            workspace_id: "ws-harness",
            harness_root: dir.path(),
            model: "model",
            mode: "build",
            depth: 0,
            code_mode_catalog: None,
            access: "read",
            skills: None,
            profile: "coding",
            base_instructions: None,
            persona: None,
            display: "Developer",
        })
        .await;
        assert!(
            prompt.contains("Sandbox: read-only"),
            "read-only access must not be advertised as workspace-write: {prompt}"
        );
    }

    #[tokio::test]
    async fn plan_prompt_uses_ask_user_question_for_approval() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = system_prompt(dir.path(), dir.path(), "model", "plan", 0, false).await;
        assert!(prompt.contains("ask_user_question"));
        assert!(prompt.contains("plan-review"));
        assert!(!prompt.contains("exit_plan_mode"));
        assert!(prompt.contains("Do not use update_plan"));
        // Plan section sits after stable content, before the runtime tail.
        let plan = prompt.find("You are in plan mode.").unwrap();
        let runtime = prompt.find("Current runtime context.").unwrap();
        assert!(plan < runtime);
    }

    #[tokio::test]
    async fn subagent_note_comes_before_the_runtime_tail() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = system_prompt(dir.path(), dir.path(), "model", "build", 1, false).await;
        assert!(prompt.contains("Your final message is your report to the parent"));
        let note = prompt.find("Your final message is your report").unwrap();
        let runtime = prompt.find("Current runtime context.").unwrap();
        assert!(note < runtime);
    }

    #[tokio::test]
    async fn codemode_section_only_with_flag_and_before_tail() {
        let dir = tempfile::tempdir().unwrap();
        let plain = system_prompt(dir.path(), dir.path(), "model", "build", 0, false).await;
        assert!(!plain.contains("# Code Mode"));
        let coded = system_prompt(dir.path(), dir.path(), "model", "build", 0, true).await;
        assert!(coded.contains("# Code Mode"));
        assert!(coded.contains("`execute`"));
        let section = coded.find("# Code Mode").unwrap();
        let runtime = coded.find("Current runtime context.").unwrap();
        assert!(section < runtime);
    }
}
