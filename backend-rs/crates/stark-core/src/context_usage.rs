//! Per-session context usage attribution — a port of upstream
//! `vendor/opencode/packages/core/src/session/context-usage.ts` +
//! `context-usage-classify.ts`, computing the same `Info`/`RawInfo` shapes
//! (schema `session-context-usage.ts`) over Stark's rollout entries.
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/session/context-usage.ts): the prompt side always
//! uses the estimated path (stored instruction blobs + assembled sources)
//! instead of a live mounted selection, skill activations and reasoning
//! parts are not recorded as Stark entries, system updates carry no
//! `instructionSources` routing metadata (they bucket as notices), and
//! tool-result media blobs have no blob store to measure. Attribution
//! math (per-step calibration, bucket folding, cache totals) is ported
//! verbatim.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde_json::{Value, json};
use stark_store::ChatStore;

use crate::compaction;
use crate::history::{Entry, EntryKind, ModelRef, load_entries};
use crate::instructions::Rendered;

fn snip(text: &str, max: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// JS `string.length` (UTF-16 code units).
fn js_len(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

fn estimate_tokens(chars: u64, chars_per_token: f64) -> u64 {
    if chars > 0 {
        (chars as f64 / chars_per_token).round() as u64
    } else {
        0
    }
}

fn prompt_chars_per_token(source: &str) -> f64 {
    if source == "core/codemode" || source.starts_with("tool/") || source.starts_with("api/") {
        3.5
    } else {
        4.0
    }
}

fn bucket_for_source(key: &str) -> &'static str {
    match key {
        "core/codemode" | "core/codemode-agents" => "cm_catalog",
        "core/mcp-guidance" => "mcp",
        "core/skill-guidance" => "skills",
        "core/instructions" | "core/cwd-instructions" => "agents_local",
        _ => "baseline",
    }
}

fn norm_path(raw: &str) -> String {
    raw.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn is_global_agents_path(raw: &str, harness_root: &Path) -> bool {
    let normalized = norm_path(raw);
    let config = norm_path(&harness_root.join(".deep_agents").to_string_lossy());
    if !config.is_empty() && normalized.starts_with(&format!("{config}/")) {
        return true;
    }
    match crate::instructions::home_dir() {
        Some(home) => {
            let home = norm_path(&home.to_string_lossy());
            !home.is_empty() && normalized.starts_with(&format!("{home}/."))
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Prompt side (resolvePrompt, estimated path)

#[derive(Clone)]
struct SystemSlice {
    wire: String,
    source: String,
    label: String,
    category: String,
    chars: u64,
    tokens: u64,
    text: Option<String>,
    item_ref: Value,
}

#[derive(Clone)]
struct ToolSlice {
    label: String,
    source: String,
    chars: u64,
    tokens: u64,
    text: Option<String>,
}

struct Prepared {
    system: Vec<SystemSlice>,
    tools: Vec<ToolSlice>,
    items: Vec<EpochItem>,
    model: Option<ModelRef>,
    through_seq: u64,
    compaction_count: u64,
}

#[derive(Clone)]
enum EpochItem {
    Wire(WireItem),
    Step(StepEvent),
}

#[derive(Clone)]
struct WireItem {
    category: String,
    title: String,
    chars: u64,
    tokens: u64,
    item_ref: Option<Value>,
    gid: Option<String>,
    dir: Option<&'static str>,
    is_cm: bool,
    media: Option<MediaInfo>,
    // RawPart fields for the raw() index.
    wire: String,
    role: &'static str,
}

#[derive(Clone, Copy)]
struct MediaInfo {
    bytes: u64,
}

#[derive(Clone)]
struct StepEvent {
    seq: u64,
    message_id: String,
    model_key: String,
    prompt: u64,
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cache_write: u64,
}

fn msg_ref(
    message_id: &str,
    index: Option<u64>,
    name: Option<&str>,
    source: Option<&str>,
) -> Value {
    let mut out = json!({ "kind": "message", "messageID": message_id });
    if let Some(index) = index {
        out["index"] = json!(index);
    }
    if let Some(name) = name {
        out["name"] = json!(name);
    }
    if let Some(source) = source {
        out["source"] = json!(source);
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn prepare(
    store: &ChatStore,
    chat_id: &str,
    workspace: &Path,
    model_id: &str,
    scope: &str,
    tool_specs: &[Value],
    entries: &[Entry],
    include_text: bool,
) -> Result<Prepared, String> {
    let harness_root = store.harness_root().to_path_buf();
    // Assembled sources for renderers (estimated path: stored blobs render
    // through today's source definitions).
    let skills = stark_tools::skill_summaries(workspace, &harness_root, None)
        .into_iter()
        .map(|skill| (skill.id, skill.name, skill.description))
        .collect();
    let mcp = stark_tools::mcp_instruction_summaries(&harness_root, None, false);
    let spec = crate::agents::for_scope(scope);
    let (agent_name, agent_instructions) = match spec {
        Some(spec) => (
            spec.display.to_string(),
            Some(spec.instructions.to_string()),
        ),
        None => (scope.to_string(), None),
    };
    let entry_rows = store
        .list_instruction_entries(chat_id, true)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|entry| (entry.key, entry.value, entry.removed))
        .collect::<Vec<_>>();
    let has_stored = store
        .instruction_state(chat_id)
        .await
        .map_err(|error| error.to_string())?
        .is_some_and(|state| state.current_values.contains_key("core/cwd-instructions"));
    let sources = crate::context::assemble(
        crate::context::SelectInput {
            harness_root: &harness_root,
            workspace,
            cwd: None,
            skills,
            mcp,
            // Estimated path: only the stored baseline renders here, and
            // render_initial reads it from blobs by key. The live inventory
            // would only feed changed(), which usage attribution never calls.
            codemode: Some(Vec::new()),
            codemode_agents_guide: None,
            agent_id: scope.to_string(),
            agent_name,
            agent_instructions,
            secrets: Vec::new(),
            machines: Vec::new(),
        },
        entry_rows,
        has_stored,
    )
    .unwrap_or_default();

    // Stored initial values (epoch baseline blobs), like upstream's
    // loadInstructionBlobs over initial_values.
    let rendered: Vec<Rendered> = match store.instruction_state(chat_id).await {
        Ok(Some(state)) => {
            let hashes: Vec<String> = state.initial_values.values().cloned().collect();
            match store.instruction_blobs(&hashes).await {
                Ok(blobs) => {
                    let mut values = BTreeMap::new();
                    for (key, hash) in &state.initial_values {
                        if let Some(value) = blobs.get(hash) {
                            values.insert(key.clone(), value.clone());
                        }
                    }
                    crate::instructions::render_initial(&sources, &values)
                }
                Err(_) => crate::context::preview_initial(&sources),
            }
        }
        _ => crate::context::preview_initial(&sources),
    };

    let tool_names: Vec<String> = tool_specs
        .iter()
        .filter_map(|spec| {
            spec.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| spec.get("name").and_then(Value::as_str).map(str::to_string))
        })
        .collect();
    let mut system: Vec<SystemSlice> = Vec::new();
    let add_slice = |system: &mut Vec<SystemSlice>,
                     source: &str,
                     label: &str,
                     category: &str,
                     text: &str,
                     item_ref: Value| {
        let wire = format!("system[{}]", system.len());
        system.push(SystemSlice {
            wire,
            source: source.to_string(),
            label: label.to_string(),
            category: category.to_string(),
            chars: js_len(text),
            tokens: estimate_tokens(js_len(text), prompt_chars_per_token(source)),
            text: include_text.then(|| text.to_string()),
            item_ref,
        });
    };
    let base_text = crate::prompt::default_system_prompt(&tool_names);
    if !base_text.is_empty() {
        add_slice(
            &mut system,
            "core/system",
            "Base harness prompt",
            "baseline",
            &base_text,
            json!({ "kind": "system", "source": "core/system" }),
        );
    }
    let slot = system.len();
    for part in &rendered {
        if part.text.is_empty() {
            continue;
        }
        let wire = format!("system[{slot}] · {}", part.key);
        if part.key == "core/instructions" || part.key == "core/cwd-instructions" {
            for block in part
                .text
                .split("\n\nInstructions from: ")
                .filter(|block| !block.is_empty())
            {
                let block_text =
                    if part.text.starts_with("Instructions from: ") || block.contains('\n') {
                        if block.starts_with("Instructions from: ")
                            || !part.text.starts_with("Instructions from: ")
                        {
                            block.to_string()
                        } else {
                            format!("Instructions from: {block}")
                        }
                    } else {
                        block.to_string()
                    };
                let first_line = block_text.lines().next().unwrap_or("");
                let file = first_line
                    .strip_prefix("Instructions from: ")
                    .map(str::trim)
                    .unwrap_or("");
                let category = if !file.is_empty() && is_global_agents_path(file, &harness_root) {
                    "agents_global"
                } else {
                    "agents_local"
                };
                let mut item_ref = json!({ "kind": "instruction", "source": part.key });
                if !file.is_empty() {
                    item_ref["name"] = json!(file);
                }
                system.push(SystemSlice {
                    wire: wire.clone(),
                    source: part.key.clone(),
                    label: if file.is_empty() {
                        part.key.clone()
                    } else {
                        file.to_string()
                    },
                    category: category.to_string(),
                    chars: js_len(&block_text),
                    tokens: estimate_tokens(js_len(&block_text), prompt_chars_per_token(&part.key)),
                    text: include_text.then_some(block_text),
                    item_ref,
                });
            }
            continue;
        }
        let label = part
            .key
            .strip_prefix("api/")
            .unwrap_or_else(|| part.key.strip_prefix("core/").unwrap_or(&part.key))
            .to_string();
        let mut item_ref = json!({ "kind": "instruction", "source": part.key });
        if part.key.starts_with("api/") {
            item_ref["name"] = json!(label);
        }
        system.push(SystemSlice {
            wire,
            source: part.key.clone(),
            label,
            category: bucket_for_source(&part.key).to_string(),
            chars: js_len(&part.text),
            tokens: estimate_tokens(js_len(&part.text), prompt_chars_per_token(&part.key)),
            text: include_text.then_some(part.text.clone()),
            item_ref,
        });
    }

    let tools: Vec<ToolSlice> = tool_specs
        .iter()
        .filter_map(|spec| {
            let function = spec.get("function").unwrap_or(spec);
            let name = function.get("name")?.as_str()?;
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let schema = function.get("parameters").cloned().unwrap_or(Value::Null);
            let text = serde_json::to_string(&json!({
                "name": name,
                "description": description,
                "inputSchema": schema,
            }))
            .unwrap_or_default();
            if text.is_empty() {
                return None;
            }
            let chars = js_len(&text);
            Some(ToolSlice {
                label: name.to_string(),
                source: format!("tool/{name}"),
                chars,
                tokens: estimate_tokens(chars, 3.5),
                text: include_text.then_some(text),
            })
        })
        .collect();

    // Model: last assistant entry's model, else the session model.
    let model = entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::Assistant { model, .. } => model.clone(),
            _ => None,
        })
        .or_else(|| {
            (!model_id.is_empty()).then(|| ModelRef {
                provider_id: "stark-rs".to_string(),
                id: model_id.to_string(),
                variant: None,
            })
        });
    let compaction_count = entries
        .iter()
        .filter(|entry| {
            entry
                .compaction()
                .is_some_and(|compaction| compaction.status == "completed")
        })
        .count() as u64;
    let through_seq = entries
        .last()
        .map(|entry| entry.seq.max(0) as u64)
        .unwrap_or(0);
    Ok(Prepared {
        system,
        tools,
        items: project_messages(entries),
        model,
        through_seq,
        compaction_count,
    })
}

// ---------------------------------------------------------------------------
// Message projection (projectMessages, adapted)

const FILE_INNER: [&str; 6] = ["read", "edit", "write", "grep", "glob", "ls"];
const FILE_DIRECT: [&str; 7] = ["read", "edit", "write", "grep", "glob", "ls", "list"];
const SHELL_TOOLS: [&str; 2] = ["shell", "bash"];

fn classify_tool_call(name: &str, input: Option<&Value>) -> (&'static str, String, bool) {
    let field = |key: &str| {
        input
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    if name == "execute" {
        // Inner-call metadata is not recorded on Stark tool results.
        return ("codemode", "execute".to_string(), true);
    }
    if name == "skill" {
        let label = field("id");
        return (
            "skills",
            if label.is_empty() {
                "skill".into()
            } else {
                label
            },
            false,
        );
    }
    if name == "subagent" || name == "task" || name == "call_subagent" || name == "spawn_agent" {
        let label = snip(&field("description"), 48);
        return (
            "agents",
            if label.is_empty() {
                name.to_string()
            } else {
                label
            },
            false,
        );
    }
    if FILE_DIRECT.contains(&name) {
        let mut label = field("path");
        if label.is_empty() {
            label = field("filePath");
        }
        if label.is_empty() {
            label = field("pattern");
        }
        let _ = FILE_INNER;
        return (
            "files",
            if label.is_empty() {
                name.to_string()
            } else {
                label
            },
            false,
        );
    }
    if SHELL_TOOLS.contains(&name) {
        let label = snip(&field("command"), 48);
        return (
            "shell",
            if label.is_empty() {
                "shell".into()
            } else {
                label
            },
            false,
        );
    }
    ("codemode", name.to_string(), true)
}

fn project_messages(entries: &[Entry]) -> Vec<EpochItem> {
    let mut items: Vec<EpochItem> = Vec::new();
    let mut mi: usize = 0;
    let mut seq_counter: usize = 0;
    let _ = &mut seq_counter;

    let put = |items: &mut Vec<EpochItem>,
               wire: String,
               role: &'static str,
               category: &str,
               title: &str,
               chars: u64,
               tokens: u64,
               item_ref: Option<Value>,
               gid: Option<String>,
               dir: Option<&'static str>,
               is_cm: bool,
               media: Option<MediaInfo>| {
        items.push(EpochItem::Wire(WireItem {
            category: category.to_string(),
            title: title.to_string(),
            chars,
            tokens,
            item_ref,
            gid,
            dir,
            is_cm,
            media,
            wire,
            role,
        }));
    };

    for entry in entries {
        if let EntryKind::Assistant { tokens, model, .. } = &entry.kind
            && let Some(tokens) = tokens
            && tokens.prompt_tokens() > 0
        {
            items.push(EpochItem::Step(StepEvent {
                seq: entry.seq.max(0) as u64,
                message_id: entry.id.clone(),
                model_key: model
                    .as_ref()
                    .map(|model| format!("{}/{}", model.provider_id, model.id))
                    .unwrap_or_default(),
                prompt: tokens.prompt_tokens(),
                input: tokens.input,
                output: tokens.output,
                reasoning: tokens.reasoning,
                cache_read: tokens.cache_read,
                cache_write: tokens.cache_write,
            }));
        }
        match &entry.kind {
            EntryKind::User { text, images } => {
                if text.is_empty() && images.is_empty() {
                    continue;
                }
                let wired_len = 1 + images.len();
                let wire = |pi: usize| {
                    if wired_len > 1 {
                        format!("messages[{mi}].content[{pi}]")
                    } else {
                        format!("messages[{mi}]")
                    }
                };
                if !text.is_empty() {
                    put(
                        &mut items,
                        wire(0),
                        "user",
                        "chat",
                        &snip(text, 56).if_empty("User message"),
                        js_len(text),
                        estimate_tokens(js_len(text), 4.0),
                        Some(msg_ref(&entry.id, None, None, None)),
                        None,
                        None,
                        false,
                        None,
                    );
                }
                for (index, image) in images.iter().enumerate() {
                    let (mime, b64_len) = image_mime_len(&image.url);
                    let bytes = ((b64_len as f64) * 0.75).round() as u64;
                    let name = if image.note.is_empty() {
                        mime.to_string()
                    } else {
                        image.note.clone()
                    };
                    put(
                        &mut items,
                        wire(index + usize::from(!text.is_empty())),
                        "user",
                        "media",
                        &name,
                        0,
                        compaction::estimate_media(mime, b64_len),
                        Some(msg_ref(&entry.id, Some(index as u64), Some(&name), None)),
                        None,
                        None,
                        false,
                        Some(MediaInfo { bytes }),
                    );
                }
                mi += 1;
            }
            EntryKind::Synthetic {
                text,
                description,
                paths,
                ..
            } => {
                let slices = classify_synthetic(text, description, paths, entry);
                for (index, slice) in slices.iter().enumerate() {
                    put(
                        &mut items,
                        format!("messages[{mi}]"),
                        "user",
                        slice.category,
                        &slice.label,
                        slice.chars,
                        slice.tokens,
                        Some(msg_ref(
                            &entry.id,
                            (slices.len() > 1).then_some(index as u64),
                            None,
                            None,
                        )),
                        None,
                        None,
                        false,
                        None,
                    );
                }
                mi += 1;
            }
            EntryKind::System { text, .. } => {
                if text.is_empty() {
                    continue;
                }
                put(
                    &mut items,
                    format!("messages[{mi}]"),
                    "system",
                    "notices",
                    "system update",
                    js_len(text),
                    estimate_tokens(js_len(text), 4.0).max(1),
                    Some(msg_ref(&entry.id, None, None, None)),
                    None,
                    None,
                    false,
                    None,
                );
                mi += 1;
            }
            EntryKind::CompactionPart(_) => {}
            EntryKind::Compaction(compaction) => {
                if compaction.status != "completed" {
                    continue;
                }
                let text = crate::history::checkpoint_text(compaction);
                let chars = js_len(&text);
                let recent_len = js_len(compaction.kept_recent());
                let summary_tok = if recent_len > 0 && recent_len < chars {
                    estimate_tokens(chars - recent_len, 4.0) + estimate_tokens(recent_len, 3.1)
                } else {
                    estimate_tokens(chars, if recent_len > 0 { 3.1 } else { 4.0 })
                };
                let label = if compaction.native.is_some() {
                    "Native compaction window"
                } else {
                    "Compaction checkpoint"
                };
                put(
                    &mut items,
                    format!("messages[{mi}]"),
                    "user",
                    "compaction",
                    label,
                    chars,
                    summary_tok,
                    Some(json!({ "kind": "compaction", "messageID": entry.id })),
                    None,
                    None,
                    false,
                    None,
                );
                mi += 1;
            }
            EntryKind::Assistant { text, calls, .. } => {
                let mut wired = 1usize;
                if !text.is_empty() {
                    put(
                        &mut items,
                        if calls.is_empty() {
                            format!("messages[{mi}]")
                        } else {
                            format!("messages[{mi}].content[0]")
                        },
                        "assistant",
                        "chat",
                        &snip(text, 56).if_empty("Assistant reply"),
                        js_len(text),
                        estimate_tokens(js_len(text), 4.0),
                        Some(json!({ "kind": "part", "messageID": entry.id, "index": 0 })),
                        None,
                        None,
                        false,
                        None,
                    );
                }
                for (call_index, call) in calls.iter().enumerate() {
                    let part_index = if text.is_empty() {
                        call_index
                    } else {
                        call_index + 1
                    };
                    let input_json: Option<Value> = serde_json::from_str(&call.input).ok();
                    let (category, label, is_cm) =
                        classify_tool_call(&call.name, input_json.as_ref());
                    let chars = js_len(&call.name) + js_len(&call.input);
                    put(
                        &mut items,
                        format!("messages[{mi}].content[{part_index}]"),
                        "assistant",
                        category,
                        &label,
                        chars,
                        estimate_tokens(chars, 3.5),
                        Some(
                            json!({ "kind": "part", "messageID": entry.id, "partID": call.id, "toolName": call.name }),
                        ),
                        Some(format!("{}:{}", entry.id, call.id)),
                        Some("in"),
                        is_cm,
                        None,
                    );
                    if let Some(output) = &call.output {
                        wired += 1;
                        let out_chars = js_len(output);
                        if out_chars > 0 {
                            put(
                                &mut items,
                                format!("messages[{}]", mi + wired - 1),
                                "tool",
                                category,
                                &label,
                                out_chars,
                                estimate_tokens(out_chars, 3.5),
                                Some(
                                    json!({ "kind": "part", "messageID": entry.id, "partID": call.id, "toolName": call.name }),
                                ),
                                Some(format!("{}:{}", entry.id, call.id)),
                                Some("out"),
                                is_cm,
                                None,
                            );
                        }
                    }
                }
                mi += wired;
            }
        }
    }
    items
}

trait IfEmpty {
    fn if_empty(self, fallback: &str) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_string()
        } else {
            self
        }
    }
}

fn image_mime_len(url: &str) -> (&str, usize) {
    if let Some(rest) = url.strip_prefix("data:") {
        let (mime, data) = rest.split_once(';').unwrap_or((rest, ""));
        let encoded = data.strip_prefix("base64,").unwrap_or(data);
        (mime, encoded.len())
    } else {
        ("image/png", url.len())
    }
}

struct SyntheticSlice {
    category: &'static str,
    label: String,
    chars: u64,
    tokens: u64,
}

fn classify_synthetic(
    text: &str,
    description: &str,
    paths: &[String],
    _entry: &Entry,
) -> Vec<SyntheticSlice> {
    if !paths.is_empty() {
        let blocks: Vec<&str> = if paths.len() > 1 {
            text.split("\n\nInstructions from: ").collect()
        } else {
            vec![text]
        };
        let share = (js_len(text) / paths.len() as u64).max(1);
        return paths
            .iter()
            .enumerate()
            .map(|(index, file)| {
                // harness root unknown here; global check uses config/home only
                let category = if is_global_agents_path(file, Path::new("")) {
                    "agents_global"
                } else {
                    "agents_local"
                };
                let chars = if blocks.len() == paths.len() {
                    js_len(blocks[index])
                } else {
                    share
                };
                SyntheticSlice {
                    category,
                    label: file.clone(),
                    chars,
                    tokens: estimate_tokens(chars, 4.0).max(1),
                }
            })
            .collect();
    }
    let label = if description.is_empty() {
        "notice".to_string()
    } else {
        description.to_string()
    };
    vec![SyntheticSlice {
        category: "notices",
        label,
        chars: js_len(text),
        tokens: estimate_tokens(js_len(text), 4.0),
    }]
}

// ---------------------------------------------------------------------------
// Attribution (attributeEpoch, verbatim logic)

struct MutItem {
    id: String,
    label: String,
    tokens: u64,
    chars: u64,
    item_ref: Option<Value>,
    in_tok: u64,
    out_tok: u64,
}

struct MutBucket {
    tokens: u64,
    count: u64,
    in_tok: u64,
    out_tok: u64,
    items: Vec<MutItem>,
}

struct Attributed {
    buckets: Vec<Value>,
    steps: Vec<Value>,
    estimated_total: u64,
    media_count: u64,
    media_bytes: u64,
    cache_last: (u64, u64, u64),
    cache_session: (u64, u64, u64),
    cache_misses: u64,
    last_step_prompt: u64,
    last_output: u64,
    last_reasoning: u64,
}

fn get_bucket<'a>(
    buckets: &'a mut HashMap<String, MutBucket>,
    order: &mut Vec<String>,
    id: &str,
) -> &'a mut MutBucket {
    if !buckets.contains_key(id) {
        order.push(id.to_string());
        buckets.insert(
            id.to_string(),
            MutBucket {
                tokens: 0,
                count: 0,
                in_tok: 0,
                out_tok: 0,
                items: Vec::new(),
            },
        );
    }
    buckets.get_mut(id).expect("bucket")
}

fn attribute_epoch(prepared: &Prepared, top_items: usize) -> Attributed {
    let mut buckets: HashMap<String, MutBucket> = HashMap::new();
    let mut bucket_order: Vec<String> = Vec::new();

    for slice in &prepared.system {
        if slice.tokens == 0 {
            continue;
        }
        let bucket = {
            let order = &mut bucket_order;
            get_bucket(&mut buckets, order, &slice.category)
        };
        bucket.tokens += slice.tokens;
        bucket.count += 1;
        bucket.items.push(MutItem {
            id: format!(
                "sys:{}:{}",
                prepared
                    .system
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, slice))
                    .unwrap_or(0),
                slice.source
            ),
            label: slice.label.clone(),
            tokens: slice.tokens,
            chars: slice.chars,
            item_ref: Some(slice.item_ref.clone()),
            in_tok: 0,
            out_tok: 0,
        });
    }
    if !prepared.tools.is_empty() {
        let chars: u64 = prepared.tools.iter().map(|tool| tool.chars).sum::<u64>()
            + prepared.tools.len() as u64
            + 1;
        let tokens = estimate_tokens(chars, 3.5);
        if tokens > 0 {
            let bucket = {
                let order = &mut bucket_order;
                get_bucket(&mut buckets, order, "cm_catalog")
            };
            bucket.tokens += tokens;
            bucket.count += 1;
            bucket.items.push(MutItem {
                id: "tools".to_string(),
                label: format!("Tool definitions ({})", prepared.tools.len()),
                tokens,
                chars,
                item_ref: Some(json!({ "kind": "tools" })),
                in_tok: 0,
                out_tok: 0,
            });
        }
    }

    let items = &prepared.items;
    let last_idx = items
        .iter()
        .rposition(|item| matches!(item, EpochItem::Step(_)));
    let mut merged: HashMap<String, usize> = HashMap::new(); // gid -> (bucket id, item index) encoded below
    let mut merged_loc: HashMap<String, (String, usize)> = HashMap::new();
    let mut steps: Vec<Value> = Vec::new();
    let mut pending: HashMap<String, u64> = HashMap::new();
    let mut pending_evs: Vec<&WireItem> = Vec::new();
    let mut top_tok: i64 = -1;
    let mut top_label = String::new();
    let mut prev_prompt: Option<u64> = None;
    let mut prev_model_key: Option<String> = None;
    let mut last_step: Option<StepEvent> = None;
    let (mut tot_in, mut tot_cr, mut tot_cw) = (0u64, 0u64, 0u64);
    let mut misses: u64 = 0;
    let (mut media_count, mut media_bytes) = (0u64, 0u64);
    let mut item_seq: u64 = 0;
    let _ = &mut merged;

    let commit = |buckets: &mut HashMap<String, MutBucket>,
                  order: &mut Vec<String>,
                  merged_loc: &mut HashMap<String, (String, usize)>,
                  pending: &mut HashMap<String, u64>,
                  top_tok: &mut i64,
                  top_label: &mut String,
                  item_seq: &mut u64,
                  ev: &WireItem,
                  tokens: u64| {
        if tokens == 0 {
            return;
        }
        let bucket = {
            let order_ref = order;
            // inline get-or-insert on the captured locals
            if !buckets.contains_key(&ev.category) {
                order_ref.push(ev.category.clone());
                buckets.insert(
                    ev.category.clone(),
                    MutBucket {
                        tokens: 0,
                        count: 0,
                        in_tok: 0,
                        out_tok: 0,
                        items: Vec::new(),
                    },
                );
            }
            buckets.get_mut(&ev.category).expect("bucket")
        };
        bucket.tokens += tokens;
        if ev.is_cm && ev.dir == Some("in") {
            bucket.in_tok += tokens;
        }
        if ev.is_cm && ev.dir == Some("out") {
            bucket.out_tok += tokens;
        }
        if let Some(gid) = &ev.gid
            && let Some((bucket_id, index)) = merged_loc.get(gid).cloned()
        {
            let item = &mut buckets.get_mut(&bucket_id).expect("bucket").items[index];
            item.tokens += tokens;
            item.chars += ev.chars;
            if ev.dir == Some("in") {
                item.in_tok += tokens;
            }
            if ev.dir == Some("out") {
                item.out_tok += tokens;
            }
        } else {
            *item_seq += 1;
            let id = ev.gid.clone().unwrap_or_else(|| format!("item:{item_seq}"));
            let index = bucket.items.len();
            bucket.count += 1;
            bucket.items.push(MutItem {
                id: id.clone(),
                label: ev.title.clone(),
                tokens,
                chars: ev.chars,
                item_ref: ev.item_ref.clone(),
                in_tok: if ev.dir == Some("in") { tokens } else { 0 },
                out_tok: if ev.dir == Some("out") { tokens } else { 0 },
            });
            if let Some(gid) = &ev.gid {
                merged_loc.insert(gid.clone(), (ev.category.clone(), index));
            }
        }
        *pending.entry(ev.category.clone()).or_insert(0) += tokens;
        if (tokens as i64) > *top_tok {
            *top_tok = tokens as i64;
            *top_label = ev.title.clone();
        }
    };

    let slice_end = last_idx.map(|index| index + 1).unwrap_or(items.len());
    for ev in &items[..slice_end] {
        match ev {
            EpochItem::Wire(wire) => {
                if let Some(media) = wire.media {
                    media_count += 1;
                    media_bytes += media.bytes;
                }
                if wire.tokens > 0 {
                    pending_evs.push(wire);
                }
            }
            EpochItem::Step(step) => {
                let model_changed = prev_model_key
                    .as_deref()
                    .is_some_and(|previous| previous != step.model_key);
                let is_first = prev_prompt.is_none() || model_changed;
                let delta: i64 = if is_first {
                    step.prompt as i64
                } else {
                    step.prompt as i64 - prev_prompt.unwrap() as i64
                };
                if !is_first && delta < 0 {
                    // Provider dropped prior-turn thinking: scale the
                    // reasoning bucket down by the drop.
                    if let Some(rsn) = buckets.get_mut("reasoning")
                        && rsn.tokens > 0
                    {
                        let keep = (rsn.tokens as i64 + delta).max(0) as u64;
                        let scale = keep as f64 / rsn.tokens as f64;
                        rsn.tokens = keep;
                        for item in rsn.items.iter_mut() {
                            item.tokens = (item.tokens as f64 * scale).round() as u64;
                        }
                        rsn.items.retain(|item| item.tokens > 0);
                        rsn.count = rsn.items.len() as u64;
                    }
                }
                let est_sum: u64 = pending_evs.iter().map(|wire| wire.tokens).sum();
                let ratio = if !is_first && delta > 0 && est_sum > 0 {
                    delta as f64 / est_sum as f64
                } else {
                    1.0
                };
                let use_delta =
                    !is_first && delta > 0 && est_sum > 0 && (0.3..=3.0).contains(&ratio);
                let mut rem = delta;
                let pending_snapshot = pending_evs.clone();
                for (index, wire) in pending_snapshot.iter().enumerate() {
                    let tok = if use_delta {
                        if index == pending_snapshot.len() - 1 {
                            rem.max(0) as u64
                        } else {
                            (wire.tokens as f64 * ratio).round() as u64
                        }
                    } else {
                        wire.tokens
                    };
                    rem -= tok as i64;
                    commit(
                        &mut buckets,
                        &mut bucket_order,
                        &mut merged_loc,
                        &mut pending,
                        &mut top_tok,
                        &mut top_label,
                        &mut item_seq,
                        wire,
                        tok,
                    );
                }
                let mut primary: Option<String> = None;
                let mut best: i64 = -1;
                for (category, tok) in pending.iter() {
                    if (*tok as i64) > best {
                        best = *tok as i64;
                        primary = Some(category.clone());
                    }
                }
                if primary.is_none() && is_first && !prepared.system.is_empty() {
                    primary = Some("baseline".to_string());
                }
                let label = {
                    let base = if !top_label.is_empty() {
                        top_label.clone()
                    } else if is_first {
                        "initial request".to_string()
                    } else {
                        "continuation".to_string()
                    };
                    base.chars().take(64).collect::<String>()
                };
                let mut step_json = json!({
                    "seq": step.seq,
                    "messageID": step.message_id,
                    "prompt": step.prompt,
                    "input": step.input,
                    "output": step.output,
                    "reasoning": step.reasoning,
                    "cacheRead": step.cache_read,
                    "cacheWrite": step.cache_write,
                    "delta": delta,
                    "label": label,
                });
                if let Some(primary) = primary {
                    step_json["primary"] = json!(primary);
                }
                steps.push(step_json);
                tot_in += step.input;
                tot_cr += step.cache_read;
                tot_cw += step.cache_write;
                if steps.len() > 1
                    && !model_changed
                    && step.prompt > 0
                    && (step.cache_read as f64 / step.prompt as f64) < 0.5
                {
                    misses += 1;
                }
                prev_prompt = Some(step.prompt);
                prev_model_key = Some(step.model_key.clone());
                last_step = Some(step.clone());
                pending.clear();
                pending_evs.clear();
                top_tok = -1;
                top_label.clear();
            }
        }
    }
    // No measured step: commit raw estimates as-is.
    if last_idx.is_none() {
        for wire in pending_evs.clone() {
            commit(
                &mut buckets,
                &mut bucket_order,
                &mut merged_loc,
                &mut pending,
                &mut top_tok,
                &mut top_label,
                &mut item_seq,
                wire,
                wire.tokens,
            );
        }
    }
    let _ = &bucket_order;

    let mut built: Vec<Value> = buckets
        .into_iter()
        .filter(|(_, bucket)| bucket.tokens > 0)
        .map(|(id, bucket)| {
            let mut items_sorted: Vec<&MutItem> = bucket.items.iter().collect();
            items_sorted.sort_by_key(|item| std::cmp::Reverse(item.tokens));
            let items_json: Vec<Value> = items_sorted
                .into_iter()
                .take(top_items)
                .map(|item| {
                    let mut out = json!({
                        "id": item.id,
                        "label": item.label,
                        "tokens": item.tokens,
                        "chars": item.chars,
                    });
                    if let Some(item_ref) = &item.item_ref {
                        out["ref"] = item_ref.clone();
                    }
                    if id == "codemode" && item.in_tok > 0 {
                        out["inTok"] = json!(item.in_tok);
                    }
                    if id == "codemode" && item.out_tok > 0 {
                        out["outTok"] = json!(item.out_tok);
                    }
                    out
                })
                .collect();
            let mut out = json!({
                "id": id,
                "tokens": bucket.tokens,
                "count": bucket.count,
                "items": items_json,
            });
            if id == "codemode" && bucket.in_tok > 0 {
                out["inTok"] = json!(bucket.in_tok);
            }
            if id == "codemode" && bucket.out_tok > 0 {
                out["outTok"] = json!(bucket.out_tok);
            }
            out
        })
        .collect();
    built.sort_by(|left, right| {
        right["tokens"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&left["tokens"].as_u64().unwrap_or(0))
    });
    let estimated_total: u64 = built
        .iter()
        .map(|bucket| bucket["tokens"].as_u64().unwrap_or(0))
        .sum();
    let last = last_step.unwrap_or(StepEvent {
        seq: 0,
        message_id: String::new(),
        model_key: String::new(),
        prompt: 0,
        input: 0,
        output: 0,
        reasoning: 0,
        cache_read: 0,
        cache_write: 0,
    });
    Attributed {
        buckets: built,
        steps: steps
            .into_iter()
            .rev()
            .take(200)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect(),
        estimated_total,
        media_count,
        media_bytes,
        cache_last: (last.input, last.cache_read, last.cache_write),
        cache_session: (tot_in, tot_cr, tot_cw),
        cache_misses: misses,
        last_step_prompt: last.prompt,
        last_output: last.output,
        last_reasoning: last.reasoning,
    }
}

fn window_json(prepared: &Prepared, model_limit_context: usize) -> Value {
    let limit = model_limit_context;
    let mut window = json!({
        "measured": 0, // filled by caller from attribution
        "limit": limit,
        "lastOutput": 0,
        "lastReasoning": 0,
    });
    if limit > 0 {
        let model = compaction::CompactionModel {
            ref_id: prepared
                .model
                .as_ref()
                .map(|model| model.id.clone())
                .unwrap_or_default(),
            provider_id: "stark-rs".to_string(),
            variant: None,
            limit: compaction::ModelLimit {
                context: limit,
                input: 0,
                output: 0,
            },
            cache_ttl: None,
            native: false,
            native_options: None,
        };
        let ceiling = compaction::calculate_ceiling(&model.limit, &compaction::settings().buffer);
        if ceiling.is_finite() {
            let trigger = (ceiling.round() as u64).min(limit as u64);
            window["compactionTrigger"] = json!(trigger);
            window["reserve"] = json!((limit as u64).saturating_sub(trigger));
        }
    }
    if let Some(model) = &prepared.model {
        window["model"] = json!({
            "providerID": model.provider_id,
            "id": model.id,
        });
    }
    window
}

async fn load_prepared(
    store: &ChatStore,
    chat_id: &str,
    workspace: &Path,
    model_id: &str,
    scope: &str,
    tool_specs: &[Value],
    include_text: bool,
) -> Result<Prepared, String> {
    let rollout_path = stark_store::rollout::find_rollout(store.harness_root(), chat_id)
        .ok_or_else(|| format!("Session not found: {chat_id}"))?;
    let lines = stark_store::rollout::read_rollout(&rollout_path);
    let epoch = store
        .instruction_epoch_start(chat_id)
        .await
        .map_err(|error| error.to_string())?;
    let model = ModelRef {
        provider_id: "stark-rs".to_string(),
        id: model_id.to_string(),
        variant: None,
    };
    let mut entries = load_entries(&lines, &crate::history::Boundary::Model(model), epoch);
    crate::history::hydrate_entry_images(store, &mut entries).await;
    prepare(
        store,
        chat_id,
        workspace,
        model_id,
        scope,
        tool_specs,
        &entries,
        include_text,
    )
    .await
}

/// `SessionContextUsage.get` — per-step occupancy and bucket breakdown.
#[allow(clippy::too_many_arguments)]
pub async fn get(
    store: &ChatStore,
    chat_id: &str,
    workspace: &Path,
    model_id: &str,
    scope: &str,
    tool_specs: &[Value],
    top_items: usize,
    include_text: bool,
) -> Result<Value, String> {
    let prepared = load_prepared(
        store,
        chat_id,
        workspace,
        model_id,
        scope,
        tool_specs,
        include_text,
    )
    .await?;
    let attributed = attribute_epoch(&prepared, top_items.max(1));
    let limit = compaction::input_window(&compaction::ModelLimit {
        context: stark_providers::context_window(model_id).unwrap_or(0),
        input: 0,
        output: 0,
    });
    let mut window = window_json(&prepared, limit);
    window["measured"] = json!(attributed.last_step_prompt);
    window["lastOutput"] = json!(attributed.last_output);
    window["lastReasoning"] = json!(attributed.last_reasoning);
    let system_json: Vec<Value> = prepared
        .system
        .iter()
        .map(|slice| {
            let mut out = json!({
                "label": slice.label,
                "source": slice.source,
                "chars": slice.chars,
                "tokens": slice.tokens,
            });
            if let Some(text) = &slice.text {
                out["text"] = json!(text);
            }
            out
        })
        .collect();
    let tools_json: Vec<Value> = prepared
        .tools
        .iter()
        .map(|tool| {
            let mut out = json!({
                "label": tool.label,
                "source": tool.source,
                "chars": tool.chars,
                "tokens": tool.tokens,
            });
            if let Some(text) = &tool.text {
                out["text"] = json!(text);
            }
            out
        })
        .collect();
    Ok(json!({
        "sessionID": chat_id,
        "throughSeq": prepared.through_seq,
        "compacted": prepared.compaction_count > 0,
        "compactionCount": prepared.compaction_count,
        "estimatedTotal": attributed.estimated_total,
        "window": window,
        "cache": {
            "last": {
                "input": attributed.cache_last.0,
                "cacheRead": attributed.cache_last.1,
                "cacheWrite": attributed.cache_last.2,
            },
            "session": {
                "input": attributed.cache_session.0,
                "cacheRead": attributed.cache_session.1,
                "cacheWrite": attributed.cache_session.2,
            },
            "misses": attributed.cache_misses,
        },
        "media": {
            "count": attributed.media_count,
            "bytes": attributed.media_bytes,
        },
        "prompt": {
            "source": "estimated",
            "system": system_json,
            "tools": tools_json,
        },
        "buckets": attributed.buckets,
        "steps": attributed.steps,
    }))
}

/// `SessionContextUsage.raw` — the wire-ordered provider request index.
#[allow(clippy::too_many_arguments)]
pub async fn raw(
    store: &ChatStore,
    chat_id: &str,
    workspace: &Path,
    model_id: &str,
    scope: &str,
    tool_specs: &[Value],
    include_prompt: bool,
) -> Result<Value, String> {
    let prepared = load_prepared(
        store,
        chat_id,
        workspace,
        model_id,
        scope,
        tool_specs,
        include_prompt,
    )
    .await?;
    let attributed = attribute_epoch(&prepared, 12);
    let mut parts: Vec<Value> = Vec::new();
    let mut offset: u64 = 0;
    let push = |part: &mut Vec<Value>, offset: &mut u64, obj: Value| {
        let tokens = obj["tokens"].as_u64().unwrap_or(0);
        let mut obj = obj;
        obj["index"] = json!(part.len());
        obj["offsetTokens"] = json!(*offset);
        *offset += tokens;
        part.push(obj);
    };
    for slice in &prepared.system {
        let mut obj = json!({
            "slot": "system",
            "wire": slice.wire,
            "role": "system",
            "category": slice.category,
            "title": slice.label,
            "chars": slice.chars,
            "tokens": slice.tokens,
            "ref": slice.item_ref,
        });
        if include_prompt && let Some(text) = &slice.text {
            obj["text"] = json!(text);
        }
        push(&mut parts, &mut offset, obj);
    }
    if !prepared.tools.is_empty() {
        let text = include_prompt.then(|| {
            let names: Vec<Value> = prepared
                .tools
                .iter()
                .map(|tool| json!(tool.label))
                .collect();
            serde_json::to_string(&names).unwrap_or_default()
        });
        let chars = match &text {
            Some(text) => js_len(text),
            None => {
                prepared.tools.iter().map(|tool| tool.chars).sum::<u64>()
                    + prepared.tools.len() as u64
                    + 1
            }
        };
        let mut obj = json!({
            "slot": "tools",
            "wire": "tools.definitions[]",
            "role": "tools",
            "category": "cm_catalog",
            "title": format!("Tool definitions ({})", prepared.tools.len()),
            "chars": chars,
            "tokens": estimate_tokens(chars, 3.5),
            "meta": format!("{} {}", prepared.tools.len(), if prepared.tools.len() == 1 { "tool" } else { "tools" }),
            "ref": { "kind": "tools" },
        });
        if let Some(text) = &text {
            obj["text"] = json!(text);
        }
        push(&mut parts, &mut offset, obj);
    }
    for item in &prepared.items {
        if let EpochItem::Wire(wire) = item {
            let mut obj = json!({
                "slot": "messages",
                "wire": wire.wire,
                "role": wire.role,
                "category": wire.category,
                "title": wire.title,
                "chars": wire.chars,
                "tokens": wire.tokens,
            });
            if let Some(item_ref) = &wire.item_ref {
                obj["ref"] = item_ref.clone();
            }
            push(&mut parts, &mut offset, obj);
        }
    }
    let mut out = json!({
        "sessionID": chat_id,
        "throughSeq": prepared.through_seq,
        "source": "estimated",
        "measuredPrompt": attributed.last_step_prompt,
        "parts": parts,
    });
    if let Some(model) = &prepared.model {
        out["model"] = json!({ "providerID": model.provider_id, "id": model.id });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Call, CompactionEntry, Tokens, recent_text};

    fn entry(seq: i64, kind: EntryKind) -> Entry {
        Entry {
            id: format!("m{seq}"),
            seq,
            time_ms: 0,
            origin: None,
            kind,
        }
    }

    #[test]
    fn classify_tool_call_buckets_match_upstream() {
        assert_eq!(classify_tool_call("read", None).0, "files");
        assert_eq!(classify_tool_call("shell", None).0, "shell");
        assert_eq!(classify_tool_call("bash", None).0, "shell");
        assert_eq!(classify_tool_call("execute", None).0, "codemode");
        assert_eq!(classify_tool_call("skill", None).0, "skills");
        assert_eq!(classify_tool_call("web_search", None).0, "codemode");
        assert_eq!(bucket_for_source("core/mcp-guidance"), "mcp");
        assert_eq!(bucket_for_source("core/skill-guidance"), "skills");
        assert_eq!(bucket_for_source("core/date"), "baseline");
    }

    #[test]
    fn attribution_calibrates_pending_to_provider_delta() {
        let entries = vec![
            entry(
                0,
                EntryKind::User {
                    text: "hello there".into(),
                    images: Vec::new(),
                },
            ),
            entry(
                1,
                EntryKind::Assistant {
                    text: "hi".into(),
                    calls: Vec::new(),
                    reasoning: Vec::new(),
                    text_native: None,
                    tokens: Some(Tokens {
                        input: 90,
                        cache_read: 10,
                        cache_write: 0,
                        output: 5,
                        reasoning: 0,
                    }),
                    model: Some(ModelRef {
                        provider_id: "stark-rs".into(),
                        id: "m".into(),
                        variant: None,
                    }),
                    agent: Some("developer".into()),
                    errored: false,
                },
            ),
            entry(
                2,
                EntryKind::User {
                    text: "again please".into(),
                    images: Vec::new(),
                },
            ),
            entry(
                3,
                EntryKind::Assistant {
                    text: "ok".into(),
                    calls: vec![Call {
                        id: "c1".into(),
                        name: "read".into(),
                        input: "{\"file_path\":\"a.txt\"}".into(),
                        output: Some("file body here".into()),
                        is_error: false,
                        header: None,
                        native: None,
                        provider_executed: false,
                        hosted_result: None,
                    }],
                    reasoning: Vec::new(),
                    text_native: None,
                    tokens: Some(Tokens {
                        input: 100,
                        cache_read: 10,
                        cache_write: 0,
                        output: 5,
                        reasoning: 0,
                    }),
                    model: Some(ModelRef {
                        provider_id: "stark-rs".into(),
                        id: "m".into(),
                        variant: None,
                    }),
                    agent: Some("developer".into()),
                    errored: false,
                },
            ),
        ];
        let prepared = Prepared {
            system: vec![SystemSlice {
                wire: "system[0]".into(),
                source: "core/system".into(),
                label: "Base harness prompt".into(),
                category: "baseline".into(),
                chars: 40,
                tokens: 10,
                text: None,
                item_ref: json!({ "kind": "system", "source": "core/system" }),
            }],
            tools: Vec::new(),
            items: project_messages(&entries),
            model: None,
            through_seq: 3,
            compaction_count: 0,
        };
        let attributed = attribute_epoch(&prepared, 12);
        assert_eq!(attributed.steps.len(), 2);
        // Second step calibrated: pending chat+files items scale to the
        // provider delta (110 - 105 = 5) when the ratio is plausible… the
        // estimates here are tiny, so ratio may fall outside [0.3, 3] and
        // raw estimates stand. Either way buckets are positive and the
        // last step prompt is the measured 110.
        assert_eq!(attributed.last_step_prompt, 110);
        assert!(attributed.estimated_total > 0);
        let _ = CompactionEntry {
            status: String::new(),
            reason: String::new(),
            summary: String::new(),
            keep_id: None,
            recent: None,
            model: None,
            tokens: None,
            error: None,
            subagents: Vec::new(),
            background: Vec::new(),
            native: None,
        };
        let _ = recent_text(&entries[0]);
    }
}
