//! OpenCode `CodeModeInstructions` rendering and update diffs (MIT port of
//! `packages/core/src/codemode/instructions.ts`) plus the
//! `core/codemode-agents` guide texts (`codemode/agents.ts`).
//!
//! The catalog value rides general instruction state as the `core/codemode`
//! source (a stored `Catalog` JSON value); epoch baselines and chronological
//! updates are the instruction-state machine's job.

pub use super::catalog;
use super::catalog::{Block, Catalog};
use super::schema;

const EMPTY: &str = "No Code Mode tools are currently available. Later Code Mode catalog updates may add or remove tools. Do not call `execute` unless there is at least one available Code Mode tool.";

pub const REMOVED: &str = "The `execute` tool is no longer available. Permitted tools are now available as direct tool calls.";

/// `core/codemode-agents` guide while `agent()`/`agent.start()`/`llm()` are
/// available (upstream `agents.ts` `guide`, verbatim).
pub const AGENTS_GUIDE: &str = "## agent(), agent.start() and llm() in Code Mode

Scripts you run with `execute` also have these globals:
- `await agent(prompt, { schema?, agent?, model?, label?, retries? })` starts a subagent (default `\"general\"`, use `\"explore\"` for read-only work) in its own child session, waits for it, returns its final text or a value checked against `schema` (a JSON Schema object), and stops anything it left running.
- `await agent.start({ agent?, model?, label? })` starts a reusable worker handle (`id`, `await ask(message, { schema?, retries? })`, `await jobs()`, `await stop()`, `await close()`). Handles close automatically when `execute` returns — put multi-turn `w.ask()` calls in the same `execute` script; closed workers stay readable in history, not promptable.
- `await llm(prompt, { schema?, system?, model?, label?, retries? })` makes one fast model call with no tools and no history (defaults to the model's low variant). Use it whenever the script already has the text to classify, extract, summarize or verify.

For speed, put scouting, per-item pipelining (`Promise.all(items.map(async (item) => { const a = await ...; const b = a.flagged ? await ... : null; return ... }))`), and writing final files in ONE `execute` call instead of bouncing intermediate results back to the main session between turns. Read small shared files once in the script and include them in prompts instead of having every worker re-read them. `model` is `\"providerID/modelID\"` or `\"providerID/modelID#variant\"` (for example a `#low` variant for mechanical stages); omit it to inherit. Look ids and variants up with `tools.opencode.models`. After any usage/rate limit, no more calls start.

Each `agent()` or `agent.start()` worker is a full subagent run. Start agents only when the user asks for parallel agents, multi-agent work or a workflow; otherwise describe what a script would do and ask. Load the `codemode-agents` skill only if you need advanced multi-stage patterns.";

/// Guide while only `llm()` is available (upstream `llmOnlyGuide`, verbatim).
pub const LLM_ONLY_GUIDE: &str = "## llm() in Code Mode

Scripts you run with `execute` also have this global:
- `await llm(prompt, { schema?, system?, model?, label?, retries? })` makes one fast model call with no tools and no history (defaults to the model's low variant; pass `model: \"providerID/modelID#variant\"` to pick another, see `tools.opencode.models`). Use it whenever the script already has the text to classify, extract, summarize or verify. After any usage/rate limit, no more calls start.";

/// `core/codemode-agents` removed text (upstream `agents.ts`).
pub const AGENTS_REMOVED: &str =
    "agent(), agent.start() and llm() are no longer available in Code Mode scripts.";

fn standalone(block: &Block) -> bool {
    matches!(
        block,
        Block::Other { .. } | Block::Unlisted { .. } | Block::More { .. }
    ) || matches!(block, Block::Tool { path, .. } if path.len() == 1)
}

fn section(title: &str, body: &str, separator: &str, end: &str) -> Vec<String> {
    if body.is_empty() {
        Vec::new()
    } else {
        vec![format!("{title}{separator}{body}{end}")]
    }
}

fn strip_two_spaces(text: &str) -> String {
    text.split('\n')
        .map(|line| line.strip_prefix("  ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Port of `CodeModeInstructions.render`: header plus standalone blocks
/// (`## Tools`) and namespace blocks (`## Namespaces`).
pub fn render(catalog: &Catalog) -> String {
    if catalog.blocks.is_empty() {
        return EMPTY.to_string();
    }
    let text = |blocks: Vec<&Block>| {
        blocks
            .iter()
            .map(|block| block.text())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let standalone_blocks: Vec<&Block> = catalog
        .blocks
        .iter()
        .filter(|block| standalone(block))
        .collect();
    let namespace_blocks: Vec<&Block> = catalog
        .blocks
        .iter()
        .filter(|block| !standalone(block))
        .collect();
    let mut parts: Vec<String> = vec![catalog.header.clone()];
    parts.extend(section("## Tools\n", &text(standalone_blocks), "\n", ""));
    parts.extend(section(
        "## Namespaces\n\nA namespace is not a tool. Call `search({ namespace })` to find its tools.",
        &text(namespace_blocks),
        "\n",
        "",
    ));
    parts.join("\n\n")
}

/// Port of `CodeModeInstructions.update`: changed and new blocks are sent as
/// they are and removed ones by name, so the model ends up with exactly the
/// blocks a fresh catalog shows. A changed header or an empty side restates
/// the whole catalog instead.
pub fn update(previous: &Catalog, current: &Catalog) -> Option<String> {
    if previous.blocks.is_empty() && current.blocks.is_empty() {
        return None;
    }
    let replacement = format!(
        "Code Mode catalog updated. This catalog replaces the previous one:\n\n{}",
        render(current)
    );
    if previous.blocks.is_empty() || current.blocks.is_empty() || previous.header != current.header
    {
        return Some(replacement);
    }
    let before: std::collections::HashMap<String, String> = previous
        .blocks
        .iter()
        .map(|block| (block.key(), block.text().to_string()))
        .collect();
    let after: std::collections::HashSet<String> = current.blocks.iter().map(Block::key).collect();
    let upserted: Vec<&Block> = current
        .blocks
        .iter()
        .filter(|block| before.get(&block.key()).map(String::as_str) != Some(block.text()))
        .collect();
    let removed: Vec<&Block> = previous
        .blocks
        .iter()
        .filter(|block| !after.contains(&block.key()))
        .collect();
    // A namespace is gone, taking the blocks under it along, only when its
    // top-level namespace is. A nested one whose line went under a listed
    // top-level namespace may have been removed or may only have lost its
    // description: the blocks can't tell, so the model is told to search
    // instead of not to call.
    let listed_top: std::collections::HashSet<String> = current
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Namespace { path, .. } if path.len() == 1 => path.first().cloned(),
            _ => None,
        })
        .collect();
    let dropped: Vec<Vec<String>> = removed
        .iter()
        .filter_map(|block| match block {
            Block::Namespace { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    let gone: Vec<String> = dropped
        .iter()
        .filter(|path| !path.first().is_some_and(|first| listed_top.contains(first)))
        .map(|path| path.join("."))
        .collect();
    let unlisted_entries: Vec<String> = dropped
        .iter()
        .filter(|path| path.first().is_some_and(|first| listed_top.contains(first)))
        .map(|path| path.join("."))
        .collect();
    let outer: Vec<&String> = gone
        .iter()
        .filter(|name| {
            !gone
                .iter()
                .any(|parent| name.starts_with(&format!("{parent}.")))
        })
        .collect();
    let kept: Vec<&Block> = removed
        .iter()
        .copied()
        .filter(|block| {
            matches!(block, Block::Other { .. } | Block::More { .. })
                || !gone
                    .iter()
                    .any(|name| block.path().join(".").starts_with(&format!("{name}.")))
        })
        .collect();
    let listed = |tag: &str| -> String {
        upserted
            .iter()
            .filter(|block| block.tag() == tag)
            .map(|block| {
                if block.path().len() == 1 {
                    block.text().to_string()
                } else {
                    strip_two_spaces(block.text())
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let names = |tag: &str| -> String {
        kept.iter()
            .filter(|block| block.tag() == tag)
            .map(|block| schema::tool_expression(&block.path().join(".")))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let heading = current
        .blocks
        .iter()
        .find(|block| matches!(block, Block::Other { .. }));
    let others: Vec<&Block> = upserted
        .iter()
        .copied()
        .filter(|block| matches!(block.tag(), "unlisted" | "other" | "more"))
        .collect();
    let unlisted = if heading.is_some() {
        names("unlisted")
    } else {
        String::new()
    };
    let mut parts: Vec<String> = vec!["Code Mode catalog updated.".to_string()];
    parts.extend(section(
        "Added or updated tools (replaces any earlier signature):",
        &listed("tool"),
        "\n",
        "",
    ));
    parts.extend(section(
        "Added or updated namespaces (replaces any earlier entry):",
        &listed("namespace"),
        "\n",
        "",
    ));
    if let Some(heading) = heading
        && !others.is_empty()
    {
        let mut lines: Vec<String> = vec![heading.text().to_string()];
        lines.extend(
            others
                .iter()
                .filter(|block| matches!(block, Block::Unlisted { .. }))
                .map(|block| block.text().to_string()),
        );
        lines.extend(
            others
                .iter()
                .filter(|block| matches!(block, Block::More { .. }))
                .map(|block| block.text().to_string()),
        );
        parts.push(lines.join("\n"));
    }
    if heading.is_some() && kept.iter().any(|block| matches!(block, Block::More { .. })) {
        parts.push("Every other tool is listed now.".to_string());
    }
    if heading.is_none()
        && kept
            .iter()
            .any(|block| matches!(block, Block::Other { .. }))
    {
        parts.push("No other tools are listed now.".to_string());
    }
    parts.extend(section(
        "No longer listed (search before calling; the tool may be gone):",
        &unlisted,
        " ",
        ".",
    ));
    parts.extend(section(
        "Signatures removed (search before calling; the tool may be gone):",
        &names("tool"),
        " ",
        ".",
    ));
    parts.extend(section(
        "Namespaces no longer available (do not call):",
        &outer
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", "),
        " ",
        ".",
    ));
    parts.extend(section(
        "Namespace entries removed (search before calling):",
        &unlisted_entries
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", "),
        " ",
        ".",
    ));
    if parts.len() == 1 {
        return None;
    }
    let text = parts.join("\n\n");
    if text.encode_utf16().count() < replacement.encode_utf16().count() {
        Some(text)
    } else {
        Some(replacement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codemode::catalog::{Block, Catalog};

    fn catalog(blocks: Vec<Block>) -> Catalog {
        Catalog {
            header: catalog::header().to_string(),
            blocks,
        }
    }

    #[test]
    fn empty_catalog_renders_notice() {
        assert_eq!(render(&catalog(Vec::new())), EMPTY);
    }

    #[test]
    fn updated_tools_namespaces_and_removed_entries() {
        let previous = catalog(vec![
            Block::Tool {
                path: vec!["read".to_string()],
                text: "- tools.read(): Promise<string>".to_string(),
            },
            Block::Namespace {
                path: vec!["github".to_string()],
                text: "- github".to_string(),
            },
            Block::Tool {
                path: vec!["github".to_string(), "get".to_string()],
                text: "  - tools.github.get(): Promise<string>".to_string(),
            },
        ]);
        let current = catalog(vec![
            Block::Tool {
                path: vec!["read".to_string()],
                text: "- tools.read(): Promise<string>".to_string(),
            },
            Block::Namespace {
                path: vec!["github".to_string()],
                text: "- github".to_string(),
            },
            Block::Tool {
                path: vec!["github".to_string(), "new".to_string()],
                text: "  - tools.github.new(): Promise<string>".to_string(),
            },
        ]);
        let text = update(&previous, &current).expect("update");
        assert!(
            text.contains(
                "Added or updated tools (replaces any earlier signature):\n- tools.github.new"
            ),
            "{text}"
        );
        assert!(
            text.contains("Signatures removed (search before calling; the tool may be gone): tools.github.get."),
            "{text}"
        );
    }

    #[test]
    fn unchanged_catalog_has_no_update() {
        let one = catalog(vec![Block::Other {
            text: "Other tools".to_string(),
        }]);
        assert_eq!(update(&one, &one.clone()), None);
    }
}
