//! OpenCode `CodeModeInstructions` update rendering (MIT port of
//! `packages/core/src/codemode/instructions.ts`) plus the
//! `core/codemode-agents` guide texts (`codemode/agents.ts`).
//!
//! The summary itself rides general instruction state as the
//! `core/codemode` source (value = `Catalog.Summary` JSON); there is no
//! separate per-chat file state. Epoch baselines and chronological updates
//! are the instruction-state machine's job.

use std::collections::{HashMap, HashSet};

pub use super::catalog;
use super::catalog::{CatalogItem, Listing, NamespaceSummary, Summary};

const UPDATE_BUDGET: usize = 1_000;

const SEARCH_NOTE: &str = "You can also look up tools that aren't listed with the global `search(...)` function inside `execute`. Before calling a tool that is not listed, find it this way. Do not guess tool names. Each result's `path` is the complete call expression: write it out as code, for example `await tools.ns.tool_name({ ... })`. Do not use it as a key such as `tools[path]`.

- ";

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

/// Upstream `CodeModeCatalog.lookup(inventory)`: every item's listing as the
/// catalog would show it, keyed by path. Rendered once against the inventory
/// that produced the current summary and stored with the update.
pub fn lookup_map(items: &[CatalogItem]) -> HashMap<String, Listing> {
    items
        .iter()
        .map(|item| (item.path.clone(), catalog::listing_for_item(item)))
        .collect()
}

fn complete(summary: &Summary) -> bool {
    summary
        .namespaces
        .iter()
        .all(|namespace| namespace.entries.len() == namespace.tools.len())
}

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// OpenCode `fit`: the leading listings whose cost fits `budget`, looked up
/// only until it is spent. Unknown paths are skipped, not fatal.
fn fit(paths: &[&str], lookup: &HashMap<String, Listing>, budget: usize) -> Vec<Listing> {
    let mut listings = Vec::new();
    let mut total = 0usize;
    for path in paths {
        let Some(listing) = lookup.get(*path) else {
            continue;
        };
        total += catalog::cost(&listing.line);
        if total > budget {
            break;
        }
        listings.push(listing.clone());
    }
    listings
}

/// OpenCode `CodeModeInstructions.update`: a delta, a full replacement when
/// the delta is not smaller, or `None` when nothing changed.
pub fn update(
    previous: &Summary,
    current: &Summary,
    lookup: &HashMap<String, Listing>,
) -> Option<String> {
    let replacement = format!(
        "The Code Mode tool catalog has changed. This catalog supersedes the previous Code Mode tool catalog.\n\n{}",
        catalog::render(current)
    );
    if current.total == 0 || previous.total == 0 {
        return Some(replacement);
    }

    // `Instructions.diffByKey` over namespace name + description.
    let current_names: HashSet<&str> = current
        .namespaces
        .iter()
        .map(|namespace| namespace.name.as_str())
        .collect();
    let previous_by_name: HashMap<&str, &NamespaceSummary> = previous
        .namespaces
        .iter()
        .map(|namespace| (namespace.name.as_str(), namespace))
        .collect();
    let added_namespaces: Vec<&NamespaceSummary> = current
        .namespaces
        .iter()
        .filter(|namespace| !previous_by_name.contains_key(namespace.name.as_str()))
        .collect();
    let changed_namespaces: Vec<&NamespaceSummary> = current
        .namespaces
        .iter()
        .filter(|namespace| {
            previous_by_name
                .get(namespace.name.as_str())
                .is_some_and(|before| before.description != namespace.description)
        })
        .collect();
    let removed_namespaces: Vec<&NamespaceSummary> = previous
        .namespaces
        .iter()
        .filter(|namespace| !current_names.contains(namespace.name.as_str()))
        .collect();
    // A namespace whose description changed is restated as if new.
    let restated: Vec<&NamespaceSummary> = added_namespaces
        .iter()
        .chain(changed_namespaces.iter())
        .copied()
        .collect();
    let unchanged: HashSet<&str> = current
        .namespaces
        .iter()
        .map(|namespace| namespace.name.as_str())
        .filter(|name| !restated.iter().any(|item| item.name == *name))
        .collect();
    let kept = |path: &str| unchanged.contains(path.split('.').next().unwrap_or(path));
    let before: HashSet<&str> = previous
        .namespaces
        .iter()
        .flat_map(|namespace| namespace.tools.iter().map(String::as_str))
        .collect();
    let after: HashSet<&str> = current
        .namespaces
        .iter()
        .flat_map(|namespace| namespace.tools.iter().map(String::as_str))
        .collect();
    let added: Vec<&str> = current
        .namespaces
        .iter()
        .flat_map(|namespace| namespace.tools.iter().map(String::as_str))
        .filter(|path| kept(path) && !before.contains(path))
        .collect();
    let removed: Vec<&str> = previous
        .namespaces
        .iter()
        .flat_map(|namespace| namespace.tools.iter().map(String::as_str))
        .filter(|path| kept(path) && !after.contains(path))
        .collect();
    // `changed` covers listings the model was shown whose text moved, plus
    // existing tools shown now for the first time (e.g. newly pinned) whose
    // current listing was never sent before.
    let shown_before: HashSet<&str> = previous
        .namespaces
        .iter()
        .flat_map(|namespace| namespace.entries.iter().map(|entry| entry.path.as_str()))
        .collect();
    let mut changed: Vec<Listing> = previous
        .namespaces
        .iter()
        .flat_map(|namespace| namespace.entries.iter())
        .filter(|entry| kept(&entry.path) && after.contains(entry.path.as_str()))
        .filter_map(|entry| {
            let listing = lookup.get(&entry.path)?;
            (listing.line != entry.line).then(|| listing.clone())
        })
        .collect();
    changed.extend(
        current
            .namespaces
            .iter()
            .flat_map(|namespace| namespace.entries.iter())
            .filter(|entry| {
                kept(&entry.path)
                    && before.contains(entry.path.as_str())
                    && !shown_before.contains(entry.path.as_str())
            })
            .cloned(),
    );

    let mut parts = vec!["The Code Mode tool catalog has changed.".to_string()];
    if !restated.is_empty() {
        // Restated namespaces are always shown in full (upstream `update`).
        let mut lines = vec!["New tools are available:".to_string()];
        for namespace in &restated {
            lines.push(catalog::namespace_line(
                &namespace.name,
                namespace.description.as_deref(),
                &namespace.tools,
                namespace.entries.len(),
            ));
            lines.extend(namespace.entries.iter().map(|entry| entry.line.clone()));
        }
        parts.push(lines.join("\n"));
    }
    if !added.is_empty() {
        // Signatures added to existing namespaces share one fixed budget
        // while the catalog is partial; a complete catalog shows them all.
        let shown = fit(
            &added,
            lookup,
            if complete(current) {
                usize::MAX
            } else {
                UPDATE_BUDGET
            },
        );
        let rest = added.len() - shown.len();
        let mut lines =
            vec!["New tools are available in addition to those previously listed:".to_string()];
        lines.extend(shown.into_iter().map(|entry| entry.line));
        if rest > 0 {
            lines.push(format!("  - {rest} more; search for them"));
        }
        parts.push(lines.join("\n"));
    }
    if complete(previous) && !complete(current) {
        parts.push(format!("{SEARCH_NOTE}{}", catalog::SEARCH_SIGNATURE));
    }
    if !changed.is_empty() {
        let mut lines =
            vec!["Changed tool listings supersede the previously listed ones:".to_string()];
        lines.extend(changed.into_iter().map(|entry| entry.line));
        parts.push(lines.join("\n"));
    }
    if !removed.is_empty() {
        parts.push(format!(
            "The following tools are no longer available and must not be called: {}.",
            removed
                .iter()
                .map(|path| super::schema::tool_expression(path))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !removed_namespaces.is_empty() {
        parts.push(format!(
            "The following tool namespaces are no longer available and must not be used: {}.",
            removed_namespaces
                .iter()
                .map(|namespace| format!("`{}`", namespace.name))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if parts.len() == 1 {
        return None;
    }
    let delta = parts.join("\n\n");
    if js_len(&delta) < js_len(&replacement) {
        Some(delta)
    } else {
        Some(replacement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(name: &str, tools: &[&str]) -> NamespaceSummary {
        NamespaceSummary {
            name: name.to_string(),
            description: None,
            tools: tools.iter().map(|tool| tool.to_string()).collect(),
            entries: tools
                .iter()
                .map(|tool| Listing {
                    path: tool.to_string(),
                    line: format!("  - tools.{tool}(): Promise<string | null>"),
                })
                .collect(),
        }
    }

    fn summary(namespaces: Vec<NamespaceSummary>) -> Summary {
        Summary {
            total: namespaces
                .iter()
                .map(|namespace| namespace.tools.len())
                .sum(),
            namespaces,
        }
    }

    #[test]
    fn added_changed_and_removed_follow_opencode() {
        let previous = summary(vec![ns("github", &["github.get", "github.old"])]);
        let current = summary(vec![ns("github", &["github.get", "github.new"])]);
        let lookup = HashMap::from([
            (
                "github.get".to_string(),
                Listing {
                    path: "github.get".to_string(),
                    line: "  - tools.github.get({ id: number }): Promise<string | null>"
                        .to_string(),
                },
            ),
            (
                "github.new".to_string(),
                Listing {
                    path: "github.new".to_string(),
                    line: "  - tools.github.new(): Promise<string | null>".to_string(),
                },
            ),
        ]);
        let text = update(&previous, &current, &lookup).expect("update");
        assert!(
            text.contains("New tools are available in addition to"),
            "{text}"
        );
        assert!(text.contains("tools.github.new"), "{text}");
        assert!(text.contains("Changed tool listings supersede"), "{text}");
        assert!(text.contains("no longer available"), "{text}");
        assert!(text.contains("tools.github.old"), "{text}");
    }

    #[test]
    fn update_matches_opencode_source() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("testdata/opencode_instructions.json")).unwrap();
        let line = |path: &str| format!("  - tools.{path}(): Promise<string | null>");
        let github = |entries: &[&str]| NamespaceSummary {
            name: "github".to_string(),
            description: None,
            tools: vec!["github.get".to_string(), "github.new".to_string()],
            entries: entries
                .iter()
                .map(|path| Listing {
                    path: path.to_string(),
                    line: line(path),
                })
                .collect(),
        };
        let read = || NamespaceSummary {
            name: "read".to_string(),
            description: None,
            tools: vec!["read".to_string()],
            entries: vec![Listing {
                path: "read".to_string(),
                line: line("read"),
            }],
        };
        let previous = summary(vec![
            NamespaceSummary {
                name: "github".to_string(),
                description: None,
                tools: vec!["github.get".to_string(), "github.old".to_string()],
                entries: vec![
                    Listing {
                        path: "github.get".to_string(),
                        line: line("github.get"),
                    },
                    Listing {
                        path: "github.old".to_string(),
                        line: line("github.old"),
                    },
                ],
            },
            read(),
        ]);
        let current = summary(vec![github(&["github.get", "github.new"]), read()]);
        let partial = summary(vec![github(&["github.get"]), read()]);
        let namespace_removed = summary(vec![read()]);
        let lookup = HashMap::from([
            (
                "github.get".to_string(),
                Listing {
                    path: "github.get".to_string(),
                    line: "  - tools.github.get({ id: number }): Promise<string | null>"
                        .to_string(),
                },
            ),
            (
                "github.new".to_string(),
                Listing {
                    path: "github.new".to_string(),
                    line: line("github.new"),
                },
            ),
            (
                "read".to_string(),
                Listing {
                    path: "read".to_string(),
                    line: line("read"),
                },
            ),
        ]);
        assert_eq!(
            update(&previous, &current, &lookup).as_deref(),
            fixture["added_removed_changed"].as_str()
        );
        assert_eq!(
            update(&current, &partial, &lookup).as_deref(),
            fixture["partial"].as_str()
        );
        assert_eq!(
            update(&previous, &namespace_removed, &lookup).as_deref(),
            fixture["namespace_removed"].as_str()
        );
        assert_eq!(
            update(&previous, &previous, &lookup).as_deref(),
            fixture["unchanged"].as_str()
        );
    }

    #[test]
    fn restated_namespace_is_shown_in_full_not_budget_split() {
        // Upstream `update`: restated (added/changed) namespaces always show
        // every entry; only tools added to existing namespaces share the
        // fixed UPDATE_BUDGET. A namespace whose description changed is
        // restated as if new.
        let tools: Vec<String> = (0..30).map(|index| format!("big.t{index}")).collect();
        let listing = |path: &str| Listing {
            path: path.to_string(),
            line: format!(
                "  - tools.{path}({{}}): Promise<string | null> {}",
                "y".repeat(160)
            ),
        };
        let previous = summary(vec![NamespaceSummary {
            name: "big".to_string(),
            description: Some("Old description.".to_string()),
            tools: tools.clone(),
            entries: tools.iter().map(|path| listing(path)).collect(),
        }]);
        let current = summary(vec![NamespaceSummary {
            name: "big".to_string(),
            description: Some("New description.".to_string()),
            tools: tools.clone(),
            entries: tools.iter().map(|path| listing(path)).collect(),
        }]);
        let lookup: HashMap<String, Listing> = tools
            .iter()
            .map(|path| (path.clone(), listing(path)))
            .collect();
        let text = update(&previous, &current, &lookup).expect("restated update");
        for path in &tools {
            assert!(text.contains(&format!("tools.{path}")), "{path} missing");
        }
    }

    #[test]
    fn newly_shown_existing_tool_appears_in_changed() {
        // Upstream `update` second `changed` clause: a tool that existed
        // before but was not shown (e.g. newly pinned) is listed as changed
        // with its current listing.
        let previous = summary(vec![NamespaceSummary {
            name: "github".to_string(),
            description: None,
            tools: vec!["github.get".to_string()],
            entries: vec![],
        }]);
        let shown = Listing {
            path: "github.get".to_string(),
            line: "  - tools.github.get(): Promise<string | null>".to_string(),
        };
        let current = summary(vec![NamespaceSummary {
            name: "github".to_string(),
            description: None,
            tools: vec!["github.get".to_string()],
            entries: vec![shown.clone()],
        }]);
        let lookup = HashMap::from([("github.get".to_string(), shown.clone())]);
        let text = update(&previous, &current, &lookup).expect("newly shown update");
        assert!(text.contains("Changed tool listings supersede"), "{text}");
        assert!(text.contains("tools.github.get()"), "{text}");
    }

    #[test]
    fn unchanged_catalog_has_no_delta() {
        let summary = summary(vec![ns("read", &["read"])]);
        let lookup = HashMap::new();
        assert_eq!(update(&summary, &summary, &lookup), None);
    }
}
