//! Two-phase request context assembly — a port of upstream
//! `vendor/opencode/packages/core/src/session/context.ts` (`select` fixes
//! session/agent/instructions; instruction state prepares/commits the
//! epoch before history loads) and `session/instruction-state.ts`.
//!
//! Instruction sources combine in upstream order, most-shared first so the
//! baseline stays a reusable prompt-cache prefix:
//! codemode → codemode agents → MCP → references → machines →
//! skills → discovery → built-ins → cwd → secrets → API entries →
//! agent (last: it changes on agent switch, so everything above stays cached).
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/session/context.ts):
//! machines and references are wired: `machines_source` (the full
//! machines subsystem, behind the `machines` flag) and
//! `reference_guidance_source` feed the combine order above; the
//! home-memory `files` workspace description remains flag-gated.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;
use stark_store::ChatStore;

use crate::instructions::{
    Admission, Observed, Rendered, Source, Values, agent_source, builtins_source,
    codemode_agents_source, codemode_source, cwd_instructions_source, diff, discovery_source,
    empty_source, entry_source, env_secrets_source, join, mcp_instructions_source, read_all,
    render_initial, render_update, skill_guidance_source,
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
    /// Code Mode inventory for the `core/codemode` source; `None` is the
    /// removed observation (execute unavailable for this session).
    pub codemode: Option<Vec<stark_tools::CodeModeCatalogItem>>,
    /// Guide text for the `core/codemode-agents` source; `None` reads Removed.
    pub codemode_agents_guide: Option<String>,
    pub agent_id: String,
    pub agent_name: String,
    pub agent_instructions: Option<String>,
    /// Effective `(name, scope)` env secrets for the `core/secrets`
    /// source. `select()` recomputes this from the store for the
    /// session's project (flag-gated); direct `assemble` callers pass
    /// their own snapshot (empty = Removed).
    pub secrets: Vec<(String, String)>,
    /// `(name, availability)` machine entries for the
    /// `core/machines/v2` source. `select()` recomputes from the
    /// registry (flag-gated); direct callers pass a snapshot.
    pub machines: Vec<(String, String)>,
}

pub struct Selection {
    pub sources: Vec<Source>,
}

/// Builds the ordered source list for a session (upstream `select`'s
/// instruction half). Entry sources load from the store.
pub async fn select(
    store: &ChatStore,
    session_id: &str,
    mut input: SelectInput<'_>,
) -> Result<Selection, String> {
    // Env-secret names for the session's project (upstream
    // `envSecretInstructions.load()`), flag-gated; recomputed here so
    // run-loop callers don't plumb them.
    if stark_config::flags::enabled("env_secrets") {
        let project_id = store
            .get_chat(session_id)
            .await
            .ok()
            .flatten()
            .and_then(|chat| {
                chat.get("workspaceId")
                    .or_else(|| chat.get("workspace_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "ws-harness".to_string());
        input.secrets = stark_store::env_secrets::effective_secret_names(store, &project_id)
            .await
            .map_err(|error| error.to_string())?;
    }
    // Machine entries (upstream `machineInstructions.load()`): the
    // registry is the source of truth; flag-gated inside.
    input.machines = crate::instructions::machine_entries(store).await;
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
    let entry_lists: Vec<Source> = entry_rows
        .iter()
        .flat_map(|(key, value, removed)| entry_source(key, value.clone(), *removed))
        .collect();
    let lists = vec![
        codemode_source(input.codemode),
        codemode_agents_source(input.codemode_agents_guide),
        mcp_instructions_source(input.mcp),
        crate::references::reference_guidance_source(input.workspace, input.harness_root),
        if crate::plugins::home_memory_enabled() {
            crate::instructions::home_memory_source(input.harness_root)
        } else {
            empty_source("core/home-memory")
        },
        crate::instructions::machines_source(input.machines),
        skill_guidance_source(input.skills),
        discovery_source(input.harness_root, input.workspace, true),
        builtins_source(input.harness_root, input.workspace, input.cwd),
        cwd_instructions_source(input.workspace, input.cwd, has_stored_cwd, true),
        env_secrets_source(input.secrets),
        entry_lists,
        agent_source(
            &input.agent_id,
            &input.agent_name,
            input.agent_instructions.as_deref(),
        ),
    ];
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
            json!("SOME-FIXED-DATE"),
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
            Some("Today's date is now: SOME-FIXED-DATE")
        );
        commit(&store, "chat-1", &updated, 5).await.unwrap();
        // Baseline still renders the epoch's original value.
        let initial_rendered2 = initial(&store, "chat-1", &changed).await.unwrap();
        assert!(
            !initial_rendered2[0].text.contains("SOME-FIXED-DATE"),
            "epoch baseline frozen: {}",
            initial_rendered2[0].text
        );

        // Epoch advance (compaction) rebaselines onto current values.
        store.advance_instruction_epoch("chat-1", 9).await.unwrap();
        let rebased = initial(&store, "chat-1", &changed).await.unwrap();
        assert!(
            rebased[0].text.contains("SOME-FIXED-DATE"),
            "epoch advance rebaselines: {}",
            rebased[0].text
        );
    }

    #[tokio::test]
    async fn codemode_sequence_matches_opencode_source() {
        // Differential goldens generated from upstream CodeModeInstructions +
        // Instructions state machine (codemode-worker parity generator).
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../crates/stark-tools/src/codemode/testdata/opencode_instruction_sequence.json"
        ))
        .unwrap();
        for scenario in fixture["scenarios"].as_array().unwrap() {
            let name = scenario["name"].as_str().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let store = ChatStore::open(dir.path()).await.unwrap();
            for (index, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
                let inventory = step["inventory"].as_array().map(|items| {
                    items
                        .iter()
                        .map(|item| stark_tools::CodeModeCatalogItem {
                            path: item["path"].as_str().unwrap().to_string(),
                            description: item["description"].as_str().unwrap().to_string(),
                            signature: item["signature"].as_str().unwrap().to_string(),
                            pinned: item["pinned"].as_bool().unwrap(),
                            namespace_description: None,
                        })
                        .collect::<Vec<_>>()
                });
                let sources = crate::instructions::codemode_source(inventory);
                let prepared = prepare(&store, name, &sources).await.unwrap();
                if !prepared.initial {
                    assert_eq!(
                        prepared.update_text.as_deref(),
                        step["update"].as_str(),
                        "{name} step {index} update"
                    );
                }
                commit(&store, name, &prepared, index as i64).await.unwrap();
                let baseline = initial(&store, name, &sources).await.unwrap();
                let joined = join_initial(&baseline);
                let expected = step["initial"].as_str();
                match expected {
                    Some(text) => assert_eq!(joined, text, "{name} step {index} initial"),
                    None => assert!(joined.is_empty(), "{name} step {index} initial empty"),
                }
            }
        }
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
                codemode: None,
                codemode_agents_guide: None,
                agent_id: "developer".to_string(),
                agent_name: "Developer".to_string(),
                agent_instructions: Some("Write code.".to_string()),
                secrets: Vec::new(),
                machines: Vec::new(),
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
        assert_eq!(keys.first(), Some(&"core/codemode"));
        assert_eq!(keys.get(1), Some(&"core/codemode-agents"));
        assert!(keys.contains(&"core/skill-guidance"));
        assert!(keys.contains(&"core/instructions"));
        assert!(keys.contains(&"core/date"));
        assert!(keys.contains(&"core/environment"));
        assert!(keys.contains(&"core/cwd-instructions"));
        assert!(keys.contains(&"core/secrets"));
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
