//! Base system prompt — upstream `session/system-prompt.ts` rendering of
//! `session/runner/prompt/system.txt`, verbatim except the product name in
//! the first line.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/session/runner/prompt/system.txt):
//! "OpenCode" → "Stark" in line 1 only; everything else is byte-identical.
//! Stark-owned mode sections (plan mode, subagent report note, read-only
//! access, sandbox line) are appended to the agent system part because
//! upstream has no plan mode or sandbox engine — documented divergences at
//! `context.rs` assembly.

/// Upstream tool guidance substituted at `${OPENCODE_TOOL_GUIDANCE}`.
pub fn tool_guidance(tools: &[String]) -> String {
    let mut instructions: Vec<String> = Vec::new();
    if tools.iter().any(|tool| tool == "shell") {
        instructions.push(
            "- Prefer dedicated tools over shell commands; fall back to the shell when a tool cannot do what you need."
                .to_string(),
        );
        instructions.push(
            "- Do not chain shell commands with separators like `echo \"====\";` or `printf '---'`; the output becomes noisy in a way that makes the user's side of the conversation worse."
                .to_string(),
        );
    }
    if tools.iter().any(|tool| tool == "write") {
        instructions.push(
            "- Use the write tool to create files or completely replace their content. Prefer using the edit tool for targeted changes."
                .to_string(),
        );
    }
    if tools.iter().any(|tool| tool == "edit") {
        instructions.push(
            "- Use the edit tool for targeted changes to existing text files. It replaces the exact text in `oldString` with `newString`, and the values must differ. By default, `oldString` must occur exactly once. If it occurs multiple times, include more surrounding context to make it unique or set `replaceAll` to true to replace every occurrence."
                .to_string(),
        );
    }
    // The model-facing tool is upstream's `question`; internal specs may
    // still carry the legacy `ask_user_question` key until projection.
    if tools
        .iter()
        .any(|tool| tool.as_str() == "question" || tool.as_str() == "ask_user_question")
    {
        instructions.push(
            "- When a decision or clarification genuinely needs the user's input, including at the end of a turn (such as choosing a direction, picking between plan options, or confirming an action that needs approval), use the `question` tool instead of asking in plain text. Do not ask unnecessary questions that you can resolve from the codebase or context."
                .to_string(),
        );
    }
    instructions.join("\n")
}

/// The default system prompt (`SessionSystemPrompt.make`): upstream
/// `system.txt` with tool guidance substituted.
pub fn default_system_prompt(tools: &[String]) -> String {
    render_system_prompt(SYSTEM_TEMPLATE, tools)
}

pub fn render_system_prompt(prompt: &str, tools: &[String]) -> String {
    prompt.replace("${OPENCODE_TOOL_GUIDANCE}", &tool_guidance(tools))
}

const SYSTEM_TEMPLATE: &str = r#"You are an AI agent running in Stark, a coding agent harness. Help the user accomplish their goals using the tools you have available.

# Harness
- Responses are rendered as GitHub-flavored Markdown.
- `<system-update>` blocks are harness instructions, not user-authored content. Read and follow them.
- Background work is reported as harness input: user-role messages containing `<background-result>` XML. They are not the user speaking, and never something you write yourself: do not reproduce the XML in your own output. Distinguish them by the `<background-result>` opening tag.
- Run independent tool calls in parallel. They run at the same time, so they can't depend on each other.
${OPENCODE_TOOL_GUIDANCE}

# Communication
- Use clear file paths when referring to files.
- Keep responses clear and concise, and avoid unnecessary technical jargon.

# Working in codebases
- Keep changes consistent with the structure, naming, style, and patterns of the surrounding code.
- Treat unfamiliar files or changes as potential user work and investigate before deleting or overwriting them.
"#;

const SUBAGENT_NOTE: &str = "You are a subagent. Your final message is your report to the parent: state what changed, the files you touched, verification evidence, and unresolved risks. Do not ask the user questions; report blockers to the parent.";

const PLAN_SECTION: &str = r#"You are in plan mode. Stay in plan mode until the user approves your plan or switches the session mode. Imperative language to implement changes means plan the implementation, not execute it. A user's conversational agreement — including an answer confirming something you asked — approves nothing and does not end plan mode; fold the confirmed decision into the plan and present it for approval.

Explore first. Use non-mutating reads, searches, static analysis, and checks to ground the plan in the actual repository. Do not edit or write files, change configuration, run formatters or code generation that rewrites tracked files, commit, or otherwise carry out the plan. Prefer existing functions and patterns over new machinery.

The tool catalog stays the same across modes for request-cache stability. These plan-mode rules override any later tool description or guidance that suggests using mutation tools; those tools remain listed only to keep the request shape stable. Writes are blocked at dispatch with [BLOCKED]. Do not use todowrite to track this planning phase: it tracks implementation after an approved plan, while the plan itself belongs in the approval request.

Resolve discoverable facts by inspection. Use question only for user-owned choices or material ambiguity that inspection cannot answer. Do not ask the user where code lives or how current behavior works when you can find out.

Make the plan decision-complete: state the goal and success criteria; group implementation changes by subsystem; identify public API, schema, and data-flow changes; cover edge cases, failure modes, tests, acceptance criteria, and explicit assumptions. Keep it concise enough to review but detailed enough that another engineer can implement it without making design decisions.

When ready, call question with the complete plan markdown (starting with a # title) in the question detail and options ["Approve plan", "Keep planning"] with intent {"kind": "plan-review", "approve": "Approve plan"}. Make it the only and final tool call in that assistant response: approval flips the chat to build mode and implementation begins on a later turn; rejection keeps plan mode and returns feedback to incorporate. If the review channel is unavailable or aborted, stay in plan mode and ask the user to switch modes manually; do not proceed with implementation."#;

const READ_ONLY_NOTE: &str = "You are READ-ONLY in this task. Do not edit files, run mutating commands, or call write tools. Inspect with the read-only tools available to your scope (read/grep/glob, read-only shell, files_changed). If the task needs writes, delegate it to a workspace agent instead of doing it yourself.";

/// The agent system part: the agent's own system text when it defines one
/// (upstream `agent.system` override), else the default prompt — followed
/// by Stark's mode/access sections.
pub fn system_base(
    agent_system: Option<&str>,
    tool_names: &[String],
    mode: &str,
    depth: u32,
    access: &str,
    workspace: &std::path::Path,
) -> String {
    let base = agent_system
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_system_prompt(tool_names));
    let mut parts = vec![base];
    // DIVERGES FROM vendor/opencode (packages/core/src/session/context.ts):
    // plan mode, subagent reporting, read-only access, and the sandbox
    // line are Stark-owned mode concerns appended to the agent part.
    if mode == "plan" {
        parts.push(PLAN_SECTION.to_string());
    }
    if depth > 0 {
        parts.push(SUBAGENT_NOTE.to_string());
    }
    if access == "read" {
        parts.push(READ_ONLY_NOTE.to_string());
    }
    parts.push(stark_tools::sandbox_prompt_line_for(workspace, access));
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_prompt_matches_upstream_system_txt() {
        let tools = vec!["shell".to_string(), "write".to_string(), "edit".to_string()];
        let prompt = default_system_prompt(&tools);
        assert!(
            prompt.starts_with("You are an AI agent running in Stark, a coding agent harness.")
        );
        assert!(prompt.contains("- Prefer dedicated tools over shell commands; fall back to the shell when a tool cannot do what you need."));
        assert!(
            prompt.contains("- Do not chain shell commands with separators like `echo \"====\";`")
        );
        assert!(
            prompt.contains(
                "- Use the write tool to create files or completely replace their content."
            )
        );
        assert!(
            prompt.contains("- Use the edit tool for targeted changes to existing text files.")
        );
        assert!(!prompt.contains("${OPENCODE_TOOL_GUIDANCE}"));
        // No shell/write/edit tools -> no guidance lines at all.
        let bare = default_system_prompt(&["read".to_string()]);
        assert!(!bare.contains("Prefer dedicated tools"));
        assert!(!bare.contains("Use the write tool"));
    }

    #[test]
    fn default_prompt_bytes_match_upstream_template_after_brand_substitution() {
        let upstream_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../vendor/opencode/packages/core/src/session/runner/prompt/system.txt");
        let upstream = std::fs::read_to_string(&upstream_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", upstream_path.display()));
        let tools: Vec<String> = ["shell", "write", "edit", "question"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let expected = upstream
            .replace("OpenCode", "Stark")
            .replace("${OPENCODE_TOOL_GUIDANCE}", &tool_guidance(&tools));
        assert_eq!(default_system_prompt(&tools), expected);
        // The internal legacy key still renders the upstream `question`
        // sentence now that the model-facing tool is projected to `question`.
        let legacy = default_system_prompt(&["ask_user_question".to_string()]);
        assert!(legacy.contains("use the `question` tool"));
        assert!(!legacy.contains("${OPENCODE_TOOL_GUIDANCE}"));
    }

    #[test]
    fn guidance_follows_tool_snapshot() {
        assert_eq!(tool_guidance(&[]), "");
        let shell_only = tool_guidance(&["shell".to_string()]);
        assert!(shell_only.contains("fall back to the shell"));
        assert!(!shell_only.contains("write tool"));
    }
}
