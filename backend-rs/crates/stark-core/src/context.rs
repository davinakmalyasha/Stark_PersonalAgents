//! Two-phase request context assembly — a port of upstream
//! `vendor/opencode/packages/core/src/session/context.ts` (`select` fixes
//! session/agent/instructions; instruction state prepares/commits the
//! epoch before history loads) and `session/instruction-state.ts`.
//!
//! Instruction sources combine in upstream order, most-shared first so the
//! baseline stays a reusable prompt-cache prefix:
//! codemode (Phase 6) → codemode agents → MCP → references → machines →
//! skills → discovery → built-ins → cwd → API entries → agent (last: it
//! changes on agent switch, so everything above stays cached).
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/session/context.ts):
//! codemode instructions keep their existing epoch renderer until Phase 6
//! folds them in as the `core/codemode` source; references and machines
//! have no Stark counterpart and read `Removed` through empty sources that
//! preserve upstream keys and removal narration.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;
use stark_store::ChatStore;

use crate::instructions::{
    Admission, Observed, Rendered, Source, Values, agent_source, builtins_source,
    cwd_instructions_source, diff, discovery_source, empty_source, entry_source, join,
    mcp_instructions_source, read_all, render_initial, render_update, skill_guidance_source,
};

/// Everything instruction selection needs for one run.
pub struct SelectInput<'a> {
    pub harness_root: &'a Path,
    pub workspace: &'a Path,
    pub cwd: Option<&'a Path>,
    /// `(id, name, description)` skill summaries, policy-filtered, id-sorted.
    pub skills: Vec<(String, String, String)>,
    /// `(server, instructions, codemode)` MCP summaries.
    pub mcp: Vec<(String, String, bool)>,
    pub agent_id: String,
    pub agent_name: String,
    pub agent_instructions: Option<String>,
}

pub struct Selection {
    pub sources: Vec<Source>,
}

/// Builds the ordered source list for a session (upstream `select`'s
/// instruction half). Entry sources load from the store.
pub async fn select(
    store: &ChatStore,
    session_id: &str,
    input: SelectInput<'_>,
) -> Result<Selection, String> {
    let state = store
        .instruction_state(session_id)
        .await
        .map_err(|error| error.to_string())?;
    let has_stored_cwd = state
        .as_ref()
        .is_some_and(|state| state.current_values.contains_key("core/cwd-instructions"));
    let entries = store
        .list_instruction_entries(session_id, true)
        .await
        .map_err(|error| error.to_string())?;
    let entry_rows: Vec<(String, Option<Value>, bool)> = entries
        .into_iter()
        .map(|entry| (entry.key, entry.value, entry.removed))
        .collect();
    let sources = assemble(input, entry_rows, has_stored_cwd)?;
    Ok(Selection { sources })
}

/// Assembles sources in upstream combine order (shared by `select` and the
/// agent-builder preview, which has no session entries).
pub fn assemble(
    input: SelectInput<'_>,
    entry_rows: Vec<(String, Option<Value>, bool)>,
    has_stored_cwd: bool,
) -> Result<Vec<Source>, String> {
    let mut lists: Vec<Vec<Source>> = Vec::new();
    // CodeModeInstructions + CodeModeAgents land in Phase 6 (see module doc).
    lists.push(mcp_instructions_source(input.mcp));
    lists.push(empty_source("core/reference-guidance"));
    lists.push(empty_source("core/machines/v2"));
    lists.push(skill_guidance_source(input.skills));
    lists.push(discovery_source(input.harness_root, input.workspace, true));
    lists.push(builtins_source(
        input.harness_root,
        input.workspace,
        input.cwd,
    ));
    lists.push(cwd_instructions_source(
        input.workspace,
        input.cwd,
        has_stored_cwd,
        true,
    ));
    let mut entry_lists = Vec::new();
    for (key, value, removed) in entry_rows {
        entry_lists.push(entry_source(&key, value, removed));
    }
    lists.push(entry_lists.into_iter().flatten().collect());
    lists.push(agent_source(
        &input.agent_id,
        &input.agent_name,
        input.agent_instructions.as_deref(),
    ));
    crate::instructions::combine(lists)
}

/// The outcome of observing sources against the stored fold, before the
/// caller records any update message durably.
pub struct Prepared {
    pub initial: bool,
    pub admission: Admission,
    /// Rendered chronological update text, frozen for the durable record.
    /// `None` on the first observation (baseline is not chronological).
    pub update_text: Option<String>,
    pub previous: Values,
}

/// Observes the selection's sources and diffs them against stored state
/// (upstream `InstructionState.observe`). Errors when initialization is
/// blocked by an unavailable source.
pub async fn prepare(
    store: &ChatStore,
    session_id: &str,
    sources: &[Source],
) -> Result<Prepared, String> {
    let (observed, stored) = (
        read_all(sources),
        store
            .instruction_state(session_id)
            .await
            .map_err(|error| error.to_string())?,
    );
    let previous = stored.as_ref().map(|state| state.current_values.clone());
    let admission = diff(&observed, previous.as_ref()).map_err(|blocked| {
        format!(
            "Instruction initialization blocked by unavailable sources: {}",
            blocked.join(", ")
        )
    })?;
    let initial = stored.is_none();
    let update_text = if initial || admission.delta.is_empty() {
        None
    } else {
        let previous_values = dereference(store, &admission, stored.as_ref()).await?;
        let delta_values = dereference_delta(store, &admission).await?;
        let text = render_update(sources, &previous_values, &delta_values);
        (!text.is_empty()).then_some(text)
    };
    Ok(Prepared {
        initial,
        admission,
        update_text,
        previous: previous.unwrap_or_default(),
    })
}

/// Commits a prepared observation at `seq` (blobs + fold, one transaction).
/// Callers skip the commit entirely when not initial and the delta is empty.
pub async fn commit(
    store: &ChatStore,
    session_id: &str,
    prepared: &Prepared,
    seq: i64,
) -> Result<(), String> {
    if !prepared.initial && prepared.admission.delta.is_empty() {
        return Ok(());
    }
    store
        .apply_instruction_commit(
            session_id,
            seq,
            &prepared.admission.delta,
            &prepared.admission.blobs,
            &prepared.admission.current,
        )
        .await
        .map_err(|error| error.to_string())
}

/// The epoch baseline rendered from stored state (upstream
/// `InstructionState.initial`). State must exist (call `prepare`+`commit`
/// first).
pub async fn initial(
    store: &ChatStore,
    session_id: &str,
    sources: &[Source],
) -> Result<Vec<Rendered>, String> {
    let state = store
        .instruction_state(session_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("Instruction state not found during assembly: {session_id}"))?;
    let blobs = load_blobs(store, state.initial_values.values()).await?;
    let values = dereference_values(&state.initial_values, &blobs)?;
    Ok(render_initial(sources, &values))
}

/// Preview assembly without a session: render the current observed values
/// as the initial baseline (agent-builder preview shows what a new session
/// would receive).
pub fn preview_initial(sources: &[Source]) -> Vec<Rendered> {
    let observed = read_all(sources);
    let mut values: BTreeMap<String, Value> = BTreeMap::new();
    for (key, value) in observed {
        if let Observed::Value(value) = value {
            values.insert(key, value);
        }
    }
    render_initial(sources, &values)
}

/// Joins rendered instructions the way the model sees them.
pub fn join_initial(rendered: &[Rendered]) -> String {
    join(rendered)
}

async fn load_blobs(
    store: &ChatStore,
    hashes: impl Iterator<Item = &String>,
) -> Result<BTreeMap<String, Value>, String> {
    let wanted: Vec<String> = hashes.cloned().collect();
    store
        .instruction_blobs(&wanted)
        .await
        .map_err(|error| error.to_string())
}

fn dereference_values(
    values: &Values,
    blobs: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, String> {
    let mut out = BTreeMap::new();
    for (key, hash) in values {
        let value = blobs
            .get(hash)
            .ok_or_else(|| format!("Instruction blob not found: {hash}"))?;
        out.insert(key.clone(), value.clone());
    }
    Ok(out)
}

async fn dereference(
    store: &ChatStore,
    admission: &Admission,
    stored: Option<&stark_store::InstructionStateRow>,
) -> Result<BTreeMap<String, Value>, String> {
    let Some(stored) = stored else {
        return Ok(BTreeMap::new());
    };
    let replaced: Vec<&String> = stored
        .current_values
        .iter()
        .filter(|(key, _)| admission.delta.contains_key(*key))
        .map(|(_, hash)| hash)
        .collect();
    let blobs = load_blobs(store, replaced.into_iter()).await?;
    let previous: Values = stored
        .current_values
        .iter()
        .filter(|(key, _)| admission.delta.contains_key(*key))
        .map(|(key, hash)| (key.clone(), hash.clone()))
        .collect();
    dereference_values(&previous, &blobs)
}

async fn dereference_delta(
    store: &ChatStore,
    admission: &Admission,
) -> Result<BTreeMap<String, Option<Value>>, String> {
    // New blobs are in the admission; hashes colliding with stored blobs
    // resolve identically either way.
    let hashes: Vec<String> = admission
        .delta
        .values()
        .filter(|hash| hash.as_str() != "removed")
        .cloned()
        .collect();
    let stored_blobs = load_blobs(store, hashes.iter()).await?;
    let mut out = BTreeMap::new();
    for (key, hash) in &admission.delta {
        if hash == "removed" {
            out.insert(key.clone(), None);
        } else if let Some(value) = admission.blobs.get(hash).or_else(|| stored_blobs.get(hash)) {
            out.insert(key.clone(), Some(value.clone()));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn prepare_initializes_baseline_then_renders_updates() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let sources = crate::instructions::date_source();
        let prepared = prepare(&store, "chat-1", &sources).await.unwrap();
        assert!(prepared.initial);
        assert!(prepared.update_text.is_none());
        commit(&store, "chat-1", &prepared, 0).await.unwrap();

        let initial_rendered = initial(&store, "chat-1", &sources).await.unwrap();
        assert_eq!(initial_rendered.len(), 1);
        assert_eq!(initial_rendered[0].key, "core/date");
        assert!(initial_rendered[0].text.starts_with("Today's date: "));

        // Second prepare with the same sources: no delta, no update.
        let again = prepare(&store, "chat-1", &sources).await.unwrap();
        assert!(!again.initial);
        assert!(again.admission.delta.is_empty());
        assert!(again.update_text.is_none());

        // A changed source renders a chronological update.
        let changed = vec![crate::instructions::Source::value(
            "core/date",
            json!("Fri Dec 11 2026"),
            |v| v.as_str().map(|text| format!("Today's date: {text}")),
            |_, v| {
                v.as_str()
                    .map(|text| format!("Today's date is now: {text}"))
            },
            |_| None,
        )];
        let updated = prepare(&store, "chat-1", &changed).await.unwrap();
        assert_eq!(
            updated.update_text.as_deref(),
            Some("Today's date is now: Fri Dec 11 2026")
        );
        commit(&store, "chat-1", &updated, 5).await.unwrap();
        // Baseline still renders the epoch's original value.
        let initial_rendered2 = initial(&store, "chat-1", &changed).await.unwrap();
        assert!(initial_rendered2[0].text.contains("2026"));
        assert!(
            !initial_rendered2[0].text.contains("Fri Dec 11"),
            "epoch baseline frozen: {}",
            initial_rendered2[0].text
        );
    }

    #[tokio::test]
    async fn select_orders_sources_with_agent_last() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let selection = select(
            &store,
            "chat-1",
            SelectInput {
                harness_root: dir.path(),
                workspace: &workspace,
                cwd: None,
                skills: Vec::new(),
                mcp: Vec::new(),
                agent_id: "developer".to_string(),
                agent_name: "Developer".to_string(),
                agent_instructions: Some("Write code.".to_string()),
            },
        )
        .await
        .unwrap();
        let keys: Vec<&str> = selection
            .sources
            .iter()
            .map(|source| source.key.as_str())
            .collect();
        assert_eq!(keys.last(), Some(&"core/agent"));
        assert!(keys.contains(&"core/skill-guidance"));
        assert!(keys.contains(&"core/instructions"));
        assert!(keys.contains(&"core/date"));
        assert!(keys.contains(&"core/environment"));
        assert!(keys.contains(&"core/cwd-instructions"));
        assert!(keys.contains(&"core/mcp-guidance"));
        // Empty skill guidance reads Removed (upstream source(removed)).
        let skill = selection
            .sources
            .iter()
            .find(|source| source.key == "core/skill-guidance")
            .unwrap();
        assert_eq!(skill.read(), Observed::Removed);
    }
}
