//! Session compaction — a port of upstream
//! `vendor/opencode/packages/core/src/session/compaction.ts` plus
//! `compaction-background.ts` / `compaction-subagents.ts` list formatting.
//!
//! The summary model call reuses the runner's unchanged request prefix
//! (system + tool definitions + whole conversation) so it reads from the
//! prompt cache, and only shrinks to flattened text when that cannot fit:
//!
//! ```text
//! first:  [E1 … E8][E9 E10]                  →  [S1 + "E9 E10"]
//! again:  [S1 + "E9 E10"][E11 … E18][E19]    →  [S2 + "E19"]
//! ```
//!
//! Later requests open with one checkpoint user message (see
//! `history::checkpoint_text`); the kept tail is referenced by
//! `metadata.keepID` and rebuilt by history loading, never stored twice.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/session/compaction.ts):
//! a configured compaction agent model overrides the summary model
//! id on the session provider client (see `compaction_model_for` in
//! `lib.rs`); native compaction uses the session model and calls the
//! OpenAI Responses `/responses/compact` endpoint or in-band
//! `compaction_trigger`. The goal reminder is a durable synthetic
//! recorded by the step hook before the step request, so compaction
//! loads it from history when it is present.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use futures_util::StreamExt;
use serde_json::{Value, json};
use stark_providers::{ChatMessage, Provider, ProviderEvent, ProviderSession, Usage};
use tokio_util::sync::CancellationToken;

use crate::history::{
    Entry, EntryKind, ModelRef, Tokens, parse_entry_seq, recent_text, to_llm_messages,
    to_llm_messages_indexed,
};
use crate::instructions::{Rendered, join};

pub const SUBAGENTS_NOTE: &str = "<subagents> lists this session's direct subagent sessions, with their status when this checkpoint was written; a subagent whose own background work is still going counts as running.";
pub const BACKGROUND_NOTE: &str = "<background-work> lists this session's background jobs that were running when this checkpoint was written; each sends a <background-result> when it finishes.";

/// `<subagents>` checkpoint block from publish-time metadata entries
/// (`{id, agent?, title?, status}`).
pub fn format_subagents(entries: &[Value]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut lines = vec!["<subagents>".to_string()];
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        let details = [
            entry.get("agent").and_then(Value::as_str).unwrap_or(""),
            entry.get("status").and_then(Value::as_str).unwrap_or(""),
        ]
        .iter()
        .filter(|text| !text.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
        let title = entry.get("title").and_then(Value::as_str).unwrap_or("");
        let head = format!("- {id} ({details})");
        lines.push(if title.is_empty() {
            head
        } else {
            format!("{head}: {title}")
        });
    }
    lines.push("</subagents>".to_string());
    lines.join("\n")
}

fn clean(one_line: &str) -> String {
    one_line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `<background-work>` checkpoint block from publish-time metadata items
/// (`{kind:"shell", shell_id, command, session_id?}` etc., upstream
/// `SubagentCompletion.line` shapes for the kinds Stark produces).
pub fn format_background(items: &[Value]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let mut lines = vec!["<background-work>".to_string()];
    for item in items {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let session_id = item.get("session_id").and_then(Value::as_str).unwrap_or("");
        let location = if session_id.is_empty() {
            String::new()
        } else {
            format!(", in {session_id}")
        };
        lines.push(match kind {
            "shell" => format!(
                "- shell ({}{location}): {}",
                item.get("shell_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                clean(
                    item.get("command")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                )
            ),
            "video" => format!(
                "- video ({}{location})",
                item.get("path").and_then(Value::as_str).unwrap_or_default()
            ),
            "image" => format!(
                "- image ({}{location}): {}",
                item.get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                item.get("path").and_then(Value::as_str).unwrap_or_default()
            ),
            "codemode" => format!(
                "- Code Mode script ({}{location})",
                item.get("job_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ),
            _ => format!(
                "- subagent ({}, sessionID: {}): {}",
                item.get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                item.get("child_session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                clean(
                    item.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                )
            ),
        });
    }
    lines.push("</background-work>".to_string());
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Settings and estimates

#[derive(Clone, Debug, PartialEq)]
pub enum Buffer {
    Tokens(usize),
    Percent(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub auto: bool,
    pub buffer: Option<Buffer>,
    pub keep: usize,
    pub background: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto: true,
            buffer: None,
            keep: 15_000,
            background: true,
        }
    }
}

fn settings_override() -> &'static Mutex<Option<Settings>> {
    static OVERRIDE: OnceLock<Mutex<Option<Settings>>> = OnceLock::new();
    OVERRIDE.get_or_init(|| Mutex::new(None))
}

/// Test/server configuration hook (upstream's `State` editor `configure`).
pub fn configure_settings(settings: Settings) {
    *settings_override().lock().unwrap() = Some(settings);
}

pub fn settings() -> Settings {
    if let Some(settings) = settings_override().lock().unwrap().clone() {
        return settings;
    }
    let parse_positive = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|value| *value > 0)
    };
    let buffer = std::env::var("STARK_COMPACTION_BUFFER")
        .ok()
        .and_then(|raw| {
            let raw = raw.trim();
            if let Some(percent) = raw.strip_suffix('%') {
                percent.trim().parse::<f64>().ok().map(Buffer::Percent)
            } else {
                raw.parse::<usize>().ok().map(Buffer::Tokens)
            }
        });
    Settings {
        auto: std::env::var("STARK_COMPACTION_AUTO")
            .map(|raw| raw.trim() != "0")
            .unwrap_or(true),
        buffer,
        keep: parse_positive("STARK_COMPACTION_KEEP").unwrap_or(15_000),
        background: std::env::var("STARK_COMPACTION_BACKGROUND")
            .map(|raw| raw.trim() != "0")
            .unwrap_or(true),
    }
}

/// The `compaction_jobs` flag: list subagents and background jobs in
/// checkpoints. Off in release builds upstream; Stark defaults off too.
pub fn compaction_jobs_enabled() -> bool {
    stark_config::flags::enabled("compaction_jobs")
}

const RESERVE_MIN: f64 = 16_000.0;
const RESERVE_SHARE: f64 = 0.15;
const UNKNOWN_WINDOW: f64 = 200_000.0;
const SUMMARY_OUTPUT_FLOOR: f64 = 32_000.0;
const OUTPUT_TOKEN_FALLBACK: f64 = 32_000.0;
const OUTPUT_TOKEN_MAX: f64 = 256_000.0;
const OUTPUT_TOKEN_MIN: f64 = 1_024.0;
const ESTIMATE_ERROR: f64 = 0.15;

const SHRINK_STEPS: [f64; 4] = [0.85, 0.7, 0.5, 0.35];
const OUTPUTS_CLIPPED: usize = 1;
const OUTPUTS_REMOVED: usize = 2;
const USER_ONLY: usize = 3;
const OMITTED: usize = 4;
const TRANSCRIPT_LEVELS: [usize; 5] = [0, OUTPUTS_CLIPPED, OUTPUTS_REMOVED, USER_ONLY, OMITTED];
const TRANSCRIPT_CLIP: usize = 2_000;
const IMAGE_TOKEN_ESTIMATE: f64 = 1_500.0;
const PDF_TOKEN_ESTIMATE: f64 = 2_000.0;
const VIDEO_BASE64_PER_TOKEN: f64 = 500.0;
const AUDIO_BASE64_PER_TOKEN: f64 = 650.0;
const PRECOMPUTE_LEAD: f64 = 60_000.0;
const CACHE_LIFETIME: f64 = 5.0 * 60_000.0;
const CACHE_MARGIN: f64 = 30_000.0;
const PRECOMPUTED_TAIL_SHARE: f64 = 0.4;
const PRECOMPUTE_MAX_FAILURES: usize = 2;
const LEGACY_HEADING: &str = "## Additional Context";

/// JS `Math.round(str.length / 4)` — length in UTF-16 code units.
pub fn token_estimate(text: &str) -> u64 {
    let units = text.encode_utf16().count() as f64;
    (units / 4.0).round().max(0.0) as u64
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Estimate {
    pub measured: u64,
    pub estimated: u64,
}

impl Estimate {
    pub fn total(&self) -> u64 {
        self.measured + self.estimated
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelLimit {
    pub context: usize,
    pub input: usize,
    pub output: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactionModel {
    pub ref_id: String,
    pub provider_id: String,
    pub variant: Option<String>,
    pub limit: ModelLimit,
    pub cache_ttl: Option<String>,
    pub native: bool,
    /// Resolved upstream model/variant `native` provider options.
    pub native_options: Option<Value>,
}

impl CompactionModel {
    pub fn ref_model(&self) -> ModelRef {
        ModelRef {
            provider_id: self.provider_id.clone(),
            id: self.ref_id.clone(),
            variant: self.variant.clone(),
        }
    }
}

/// Everything the compaction engine needs about one loaded request context
/// (upstream `SessionContext.Loaded`).
#[derive(Clone)]
pub struct Loaded {
    pub entries: Vec<Entry>,
    pub initial: Vec<Rendered>,
    /// Verbosity plugin decision for compaction requests (upstream
    /// compaction hook applies the same verbosity rule).
    pub text_verbosity: Option<String>,
    /// Agent/default system part (tool guidance already substituted).
    pub system_base: String,
    pub tool_specs: Vec<Value>,
    pub model: CompactionModel,
    pub agent_id: String,
}

impl Loaded {
    pub fn system_parts(&self) -> Vec<String> {
        let mut parts = vec![self.system_base.clone()];
        let initial = join(&self.initial);
        if !initial.is_empty() {
            parts.push(initial);
        }
        parts.into_iter().filter(|part| !part.is_empty()).collect()
    }
    pub fn system_text(&self) -> String {
        self.system_parts().join("\n\n")
    }
}

// ---------------------------------------------------------------------------
// Outcomes

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub ty: String,
    pub message: String,
}

impl Failure {
    fn new(ty: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ty: ty.into(),
            message: message.into(),
        }
    }
}

fn nothing_to_compact() -> Failure {
    Failure::new("compaction.unavailable", "Nothing to compact yet")
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResultData {
    pub text: String,
    pub native: Option<Value>,
    pub keep_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactOutcome {
    pub result: Result<ResultData, Failure>,
    /// Total usage billed across every compaction call this outcome made.
    pub spent: Tokens,
}

/// A ready idle compaction summary applied before delivering the next prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct ResumedCompaction {
    pub data: ResultData,
    pub spent: Tokens,
}

/// The provider's cache window for the response that ended a turn.
#[derive(Clone, Debug, PartialEq)]
pub struct IdleRequest {
    /// Step start time (epoch millis) when the cache write was made.
    pub started: i64,
    /// Provider-reported cache lifetime (for example `"1h"` or `"30m"`).
    pub ttl: Option<String>,
}

/// Optional inputs to `precompute`: a current size estimate and/or the idle
/// cache window from the final response of a turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preparation {
    pub estimate: Option<Estimate>,
    pub idle: Option<IdleRequest>,
}

pub enum Trigger {
    Auto { estimate: Option<Estimate> },
    Overflow { estimate: Option<Estimate> },
    Manual { input_id: String },
}

impl Trigger {
    pub fn reason(&self) -> &'static str {
        match self {
            Trigger::Auto { .. } => "auto",
            // Upstream maps overflow compactions to reason `auto`.
            Trigger::Overflow { .. } => "auto",
            Trigger::Manual { .. } => "manual",
        }
    }
    fn estimate(&self) -> Option<Estimate> {
        match self {
            Trigger::Auto { estimate } | Trigger::Overflow { estimate } => *estimate,
            Trigger::Manual { .. } => None,
        }
    }
}

pub enum Outcome {
    Skipped,
    Completed(CompactOutcome),
    Failed(CompactOutcome),
}

// ---------------------------------------------------------------------------
// Prompt construction (upstream buildPrompt, verbatim)

const SUMMARY_TEMPLATE: &str = r#"You MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.
<template>
## Objective
- [one or two brief sentences describing what the user is trying to accomplish]

## Requirements
- [constraints, preferences, requirements, and scope boundaries stated by the user, or "(none)"]

## Decisions
- [decisions already made and why, or "(none)"]

## Work State
Break the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.
### Completed
- [goals that have been completed; otherwise "(none)"]

### Active
- [goals currently being worked on; otherwise "(none)"]

### Blocked
- [anything blocking progress, and why; otherwise "(none)"]

## Next Move
1. [ordered list of next actions, or "(none)"]

## Relevant Files
List the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write "(none)".
- `[file or directory path]`: [brief reason it matters]

## Important Context
- [facts the next agent cannot continue without and cannot easily find on its own; or "(none)"]
</template>"#;

const SUMMARY_RULES: &str = r#"Rules:
- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.
- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.
- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.
- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.
- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.
- Do not mention the summary process or that context was compacted."#;

const NUDGE: &str = "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template.";

pub fn build_prompt(update: bool, legacy: bool, jobs: bool) -> String {
    let shared = [
        format!(
            "Summarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like {}. The next agent receives current versions of all of these separately.",
            if jobs { "this session's ID" } else { "the session ID" }
        ),
        SUMMARY_TEMPLATE.to_string(),
        SUMMARY_RULES.to_string(),
        "Do not continue the task or call tools.".to_string(),
        "Return only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary.".to_string(),
    ];
    if !update {
        return [
            "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work.".to_string(),
            shared.join("\n\n"),
        ]
        .join("\n\n");
    }
    let mut parts = vec![
        "Update the existing checkpoint in the conversation above into one consolidated summary."
            .to_string(),
    ];
    if legacy {
        parts.push("The existing checkpoint was written with an earlier format that recorded far more detail than this one asks for. Rewrite it at the level of detail described below rather than carrying its detail forward. Keep its requirements, decisions, and open questions; they came from earlier conversation with the user.".to_string());
    }
    parts.push("Newer history always takes precedence over the existing checkpoint. Preserve previous information unless newer history clearly contradicts, supersedes, resolves, or makes it stale. If something is no longer relevant to continuing the work, you may remove it.".to_string());
    parts.push("Incorporate newer requirements, decisions, progress, and context. Reconcile Work State and Next Move: move completed work out of Active, remove resolved blockers and answered questions, and preserve unresolved or pending work.".to_string());
    parts.push(format!(
        "Return only the updated Markdown sections. Do not reproduce the {} wrapper tags from the previous checkpoint.",
        if jobs {
            "`<conversation-checkpoint>`, `<summary>`, `<recent-context>`, `<subagents>`, or `<background-work>`"
        } else {
            "`<conversation-checkpoint>`, `<summary>`, or `<recent-context>`"
        }
    ));
    parts.push(shared.join("\n\n"));
    parts.join("\n\n")
}

fn filled(text: &str) -> bool {
    let headings: Vec<&str> = SUMMARY_TEMPLATE
        .lines()
        .filter(|line| line.starts_with("##"))
        .collect();
    text.lines().any(|line| headings.contains(&line.trim()))
}

// ---------------------------------------------------------------------------
// Size estimation (estimatePrompt, ceilings, fitOutput)

pub fn input_window(limit: &ModelLimit) -> usize {
    if limit.input > 0 && limit.context > 0 {
        limit.input.min(limit.context)
    } else {
        limit.input.max(limit.context)
    }
}

pub fn calculate_ceiling(limit: &ModelLimit, buffer: &Option<Buffer>) -> f64 {
    let window = input_window(limit) as f64;
    if window <= 0.0 {
        return f64::INFINITY;
    }
    let tokens = match buffer {
        Some(Buffer::Percent(percent)) => (window * percent / 100.0).round(),
        Some(Buffer::Tokens(tokens)) => *tokens as f64,
        None => 0.0,
    };
    if buffer.is_some() && tokens < window {
        return window - tokens;
    }
    let reserve = (window * RESERVE_SHARE)
        .floor()
        .max(if window >= 2.0 * RESERVE_MIN {
            RESERVE_MIN
        } else {
            0.0
        });
    window - reserve
}

fn summary_room(limit: &ModelLimit, output: f64) -> f64 {
    (input_window(limit) as f64 - RESERVE_MIN.min(output)).max(0.0)
}

/// Upstream `outputLimit` with headroom 0.
pub fn output_limit(limit: &ModelLimit, input: Option<Estimate>) -> f64 {
    let requested = if limit.output > 0 {
        (limit.output as f64).min(OUTPUT_TOKEN_MAX)
    } else {
        OUTPUT_TOKEN_FALLBACK.min(OUTPUT_TOKEN_MAX)
    };
    let Some(input) = input else {
        return requested;
    };
    if limit.context == 0 {
        return requested;
    }
    let room = limit.context as f64
        - input.measured as f64
        - (input.estimated as f64 * (1.0 + ESTIMATE_ERROR)).ceil();
    requested.min(OUTPUT_TOKEN_MIN.max(room))
}

fn fit_output(
    current: Option<f64>,
    limit: &ModelLimit,
    size: Option<Estimate>,
    fallback_estimate: f64,
) -> Option<f64> {
    let current = current?;
    let input = size.unwrap_or(Estimate {
        measured: 0,
        estimated: fallback_estimate as u64,
    });
    let with_margin = output_limit(limit, Some(input));
    let total = Estimate {
        measured: input.total(),
        estimated: 0,
    };
    let without_margin = output_limit(limit, Some(total)).min(SUMMARY_OUTPUT_FLOOR);
    Some(current.min(with_margin.max(without_margin)))
}

pub fn estimate_media(mime: &str, base64_len: usize) -> u64 {
    let mime = mime.to_lowercase();
    if mime.starts_with("image/") {
        IMAGE_TOKEN_ESTIMATE as u64
    } else if mime == "application/pdf" {
        PDF_TOKEN_ESTIMATE as u64
    } else if mime.starts_with("video/") {
        (IMAGE_TOKEN_ESTIMATE).max((base64_len as f64 / VIDEO_BASE64_PER_TOKEN).ceil()) as u64
    } else if mime.starts_with("audio/") {
        (base64_len as f64 / AUDIO_BASE64_PER_TOKEN).ceil() as u64
    } else {
        0
    }
}

fn image_mime_and_len(url: &str) -> (&str, usize) {
    if let Some(rest) = url.strip_prefix("data:") {
        let (mime, data) = rest.split_once(';').unwrap_or((rest, ""));
        let encoded = data.strip_prefix("base64,").unwrap_or(data);
        (mime, encoded.len())
    } else {
        ("image/png", url.len())
    }
}

pub fn estimate_message(message: &ChatMessage) -> u64 {
    let mut sum: u64 = 0;
    if let Some(content) = &message.content {
        sum += token_estimate(content);
    }
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            sum += token_estimate(&format!(
                "{}{}",
                call.function.name, call.function.arguments
            ));
        }
    }
    for image in &message.images {
        let (mime, len) = image_mime_and_len(&image.url);
        sum += estimate_media(mime, len);
    }
    sum
}

fn estimate_tool_spec(spec: &Value) -> u64 {
    if let Some(function) = spec.get("function") {
        let name = function.get("name").and_then(Value::as_str).unwrap_or("");
        let description = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let schema = function
            .get("parameters")
            .map(|params| serde_json::to_string(params).unwrap_or_default())
            .unwrap_or_default();
        return token_estimate(&format!("{name}{description}{schema}"));
    }
    token_estimate(&serde_json::to_string(spec).unwrap_or_default())
}

fn estimate_request(system_parts: &[String], tools: &[Value], messages: &[ChatMessage]) -> u64 {
    system_parts
        .iter()
        .map(|part| token_estimate(part))
        .sum::<u64>()
        + tools.iter().map(estimate_tool_spec).sum::<u64>()
        + messages.iter().map(estimate_message).sum::<u64>()
}

fn has_measured_prompt(entry: &Entry, model: &CompactionModel) -> bool {
    let EntryKind::Assistant {
        tokens,
        model: entry_model,
        errored,
        ..
    } = &entry.kind
    else {
        return false;
    };
    if *errored {
        return false;
    }
    let Some(tokens) = tokens else {
        return false;
    };
    if tokens.prompt_tokens() == 0 {
        return false;
    }
    entry_model.as_ref().is_some_and(|entry_model| {
        entry_model.provider_id == model.provider_id && entry_model.id == model.ref_id
    })
}

/// The size of the prompt `loaded` sends: provider-measured anchor plus an
/// estimate of everything after it.
pub fn estimate_prompt(loaded: &Loaded) -> Estimate {
    let anchor_index = loaded
        .entries
        .iter()
        .rposition(|entry| has_measured_prompt(entry, &loaded.model));
    let messages = to_llm_messages(&loaded.entries[anchor_index.unwrap_or(0)..]);
    // The anchor's own message is covered by its measured usage; its tool
    // results (separate messages here) are not.
    let unmeasured: &[ChatMessage] = if anchor_index.is_some() && !messages.is_empty() {
        &messages[1..]
    } else {
        &messages
    };
    let Some(anchor_index) = anchor_index else {
        return Estimate {
            measured: 0,
            estimated: estimate_request(&loaded.system_parts(), &loaded.tool_specs, unmeasured),
        };
    };
    let EntryKind::Assistant { tokens, .. } = &loaded.entries[anchor_index].kind else {
        unreachable!()
    };
    let tokens = tokens.expect("measured anchor has tokens");
    Estimate {
        measured: tokens.total(),
        estimated: unmeasured.iter().map(estimate_message).sum(),
    }
}

pub fn estimate_context(loaded: &Loaded) -> u64 {
    estimate_prompt(loaded).total()
}

fn measured_prompt(loaded: &Loaded) -> Option<Estimate> {
    let anchor = loaded
        .entries
        .iter()
        .rev()
        .find(|entry| has_measured_prompt(entry, &loaded.model))?;
    let EntryKind::Assistant { model, agent, .. } = &anchor.kind else {
        return None;
    };
    let model = model.as_ref()?;
    if model.id != loaded.model.ref_id || model.variant != loaded.model.variant {
        return None;
    }
    if agent.as_deref() != Some(loaded.agent_id.as_str()) {
        return None;
    }
    Some(estimate_prompt(loaded))
}

fn due(loaded: &Loaded, ceiling: f64, estimate: Option<Estimate>) -> bool {
    let Some(last) = loaded.entries.last() else {
        return false;
    };
    if let Some(compaction) = last.compaction()
        && compaction.status == "completed"
    {
        return false;
    }
    let measured = loaded
        .entries
        .iter()
        .rposition(|entry| has_measured_prompt(entry, &loaded.model));
    let native = loaded.entries.iter().rposition(|entry| {
        entry
            .compaction()
            .is_some_and(crate::history::CompactionEntry::is_native)
    });
    if measured.is_some() && native.is_some_and(|native| measured.unwrap() < native) {
        return false;
    }
    let estimate = estimate.unwrap_or_else(|| estimate_prompt(loaded));
    estimate.total() as f64 >= ceiling
}

fn budget_cap(model: &CompactionModel, buffer: &Option<Buffer>) -> f64 {
    let ceiling = calculate_ceiling(&model.limit, buffer);
    if ceiling.is_finite() {
        ceiling
    } else {
        let _ = UNKNOWN_WINDOW;
        calculate_ceiling(
            &ModelLimit {
                context: UNKNOWN_WINDOW as usize,
                input: model.limit.input,
                output: model.limit.output,
            },
            buffer,
        )
    }
}

// ---------------------------------------------------------------------------
// Split (splitConversation / recentStart)

struct SplitEntry {
    entry_index: usize,
    text: String,
}

fn split_entries(entries: &[Entry]) -> Vec<SplitEntry> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            recent_text(entry)
                .filter(|text| !text.is_empty())
                .map(|text| SplitEntry {
                    entry_index: index,
                    text,
                })
        })
        .collect()
}

fn oldest_to_drop<T>(items: &[T], size: impl Fn(&T) -> u64, budget: u64) -> usize {
    let mut total: u64 = 0;
    let mut start = items.len();
    while start > 0 {
        let next = total + size(&items[start - 1]);
        if next > budget {
            break;
        }
        total = next;
        start -= 1;
    }
    start
}

fn recent_start(entries: &[SplitEntry], all: &[Entry], keep: usize) -> usize {
    let start = oldest_to_drop(
        entries,
        |entry| token_estimate(&entry.text) + 1,
        keep as u64,
    );
    if start > 0 {
        return start;
    }
    let latest_user = entries
        .iter()
        .rposition(|entry| all[entry.entry_index].is_task_input());
    if let Some(latest) = latest_user
        && latest > 0
    {
        return latest;
    }
    let previous = crate::history::previous_compaction(all);
    if previous.is_some_and(|previous| !previous.kept_recent().is_empty()) {
        0
    } else {
        entries.len()
    }
}

fn split_conversation(entries: &[Entry], keep: usize) -> Option<Option<String>> {
    let split = split_entries(entries);
    if split.is_empty() {
        return None;
    }
    let start = recent_start(&split, entries, keep);
    Some(
        split
            .get(start)
            .map(|entry| entries[entry.entry_index].id.clone()),
    )
}

// ---------------------------------------------------------------------------
// Transcript flattening (flattenMessage / clip)

fn clip(value: &str) -> String {
    if value.chars().count() <= TRANSCRIPT_CLIP {
        return value.to_string();
    }
    let chars: Vec<char> = value.chars().collect();
    let half = TRANSCRIPT_CLIP / 2;
    let omitted = chars.len() - TRANSCRIPT_CLIP;
    let start: String = chars[..half].iter().collect();
    let end: String = chars[chars.len() - half..].iter().collect();
    format!("{start}\n[… {omitted} characters omitted …]\n{end}")
}

fn flatten_message(message: &ChatMessage, level: usize) -> String {
    if message.role == "system" || level == OMITTED {
        return String::new();
    }
    if level >= USER_ONLY && message.role != "user" {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    if let Some(content) = message.content.as_deref().filter(|text| !text.is_empty()) {
        if message.role == "tool" {
            let label = if content.starts_with("[ERROR]") {
                "Tool error"
            } else {
                "Tool result"
            };
            if level >= OUTPUTS_REMOVED {
                lines.push(format!("[{label} omitted]"));
            } else {
                let text = if level >= OUTPUTS_CLIPPED {
                    clip(content)
                } else {
                    content.to_string()
                };
                lines.push(format!("[{label}]: {text}"));
            }
        } else {
            let label = if message.role == "user" {
                "User"
            } else {
                "Assistant"
            };
            let text = if level >= USER_ONLY {
                clip(content)
            } else {
                content.to_string()
            };
            lines.push(format!("[{label}]: {text}"));
        }
    }
    if level < USER_ONLY {
        if let Some(calls) = &message.tool_calls {
            for call in calls {
                let input = if level >= OUTPUTS_REMOVED {
                    clip(&call.function.arguments)
                } else {
                    call.function.arguments.clone()
                };
                lines.push(format!(
                    "[Assistant tool call]: {}({input})",
                    call.function.name
                ));
            }
        }
        for image in &message.images {
            let (mime, _) = image_mime_and_len(&image.url);
            lines.push(format!("[{mime} omitted]"));
        }
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Streaming one summary call

#[derive(Debug)]
enum SendError {
    Ai {
        kind: AiKind,
        ty: String,
        message: String,
        retryable: bool,
    },
    Failure(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AiKind {
    Overflow,
    PayloadTooLarge,
    MediaLimit,
    Other,
}

fn tokens_from_usage(usage: &Usage) -> Tokens {
    let billed = crate::session_usage::billed_tokens(usage);
    let tokens = billed.context_sized(usage.context_tokens);
    Tokens {
        input: tokens.input,
        cache_read: tokens.cache_read,
        cache_write: tokens.cache_write,
        output: tokens.output.saturating_add(tokens.reasoning),
        reasoning: tokens.reasoning,
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_summary(
    provider: &Provider,
    model: &str,
    cancel: &CancellationToken,
    messages: &[ChatMessage],
    tools: &[Value],
    max_tokens: Option<u64>,
    session_id: &str,
    affinity: &str,
    text_verbosity: Option<&str>,
    native_options: Option<&Value>,
    cache_ttl: Option<&str>,
    spend: &mut Tokens,
    sink: &Option<Arc<Mutex<Vec<Tokens>>>>,
) -> Result<String, SendError> {
    // The compaction agent's model rides the session provider client
    // (upstream resolves provider+model; Stark applies the model id).
    let effective = provider
        .with_model(model)
        .unwrap_or_else(|_| provider.clone());
    let session = ProviderSession {
        session_id,
        affinity,
        reasoning_effort: None,
        max_tokens,
        text_verbosity,
        native: native_options,
        cache_ttl,
    };
    let mut stream = match effective
        .stream_chat_for_session(messages, tools, 0.0, session)
        .await
    {
        Ok(stream) => stream,
        Err(error) => return Err(classify_error(&error)),
    };
    let mut text = String::new();
    let mut finish_seen = false;
    loop {
        let event = if finish_seen {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(SendError::Failure(Failure::new("compaction.interrupted", "Compaction was interrupted")));
                }
                event = tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()) => event.unwrap_or_default()
            }
        } else {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(SendError::Failure(Failure::new("compaction.interrupted", "Compaction was interrupted")));
                }
                event = stream.next() => event,
            }
        };
        match event {
            Some(Ok(ProviderEvent::Text(chunk))) => {
                if !finish_seen {
                    text.push_str(&chunk);
                }
            }
            Some(Ok(ProviderEvent::Usage(usage))) => {
                let recorded = tokens_from_usage(&usage);
                *spend = spend.add(&recorded);
                if let Some(sink) = sink {
                    sink.lock().unwrap().push(recorded);
                }
            }
            Some(Ok(ProviderEvent::Done { finish_reason })) => match finish_reason.as_deref() {
                Some(
                    "length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded",
                ) => {
                    return Err(SendError::Failure(Failure::new(
                        "compaction.failed",
                        "Compaction summary reached the output token limit",
                    )));
                }
                Some("content_filter" | "content-filter" | "refusal") => {
                    return Err(SendError::Failure(Failure::new(
                        "provider.content-filter",
                        "Compaction summary was blocked by the provider",
                    )));
                }
                Some("error") => {
                    return Err(SendError::Ai {
                        kind: AiKind::Other,
                        ty: "provider.unknown".to_string(),
                        message: "Compaction generation failed".to_string(),
                        retryable: false,
                    });
                }
                Some(_) => finish_seen = true,
                None => break,
            },
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                if finish_seen {
                    break;
                }
                return Err(classify_error(&error));
            }
            None => break,
        }
    }
    Ok(text)
}

fn classify_error(error: &stark_providers::ProviderError) -> SendError {
    if error.is_content_filter() {
        return SendError::Failure(Failure::new(
            "provider.content-filter",
            format!("Compaction summary was blocked by the provider: {error}"),
        ));
    }
    let message = error.to_string();
    let lower = message.to_lowercase();
    let (kind, ty) = if lower.contains("payload too large") || lower.contains("status 413") {
        (AiKind::PayloadTooLarge, "provider.payload-too-large")
    } else if lower.contains("media")
        && (lower.contains("limit") || lower.contains("support") || lower.contains("size"))
    {
        (AiKind::MediaLimit, "provider.media-limit")
    } else if (lower.contains("context")
        || lower.contains("maximum context")
        || lower.contains("too many tokens"))
        && (lower.contains("length")
            || lower.contains("exceed")
            || lower.contains("large")
            || lower.contains("tokens")
            || lower.contains("400"))
    {
        (AiKind::Overflow, "provider.context-overflow")
    } else {
        (AiKind::Other, "provider.unknown")
    };
    SendError::Ai {
        kind,
        ty: ty.to_string(),
        message,
        retryable: error.is_retryable(),
    }
}

// ---------------------------------------------------------------------------
// Prepared requests

struct Prepared {
    /// (entry id, message) tagged transcript including the system message.
    tagged: Vec<(Option<String>, ChatMessage)>,
    tools: Vec<Value>,
    max_tokens: Option<f64>,
}

impl Prepared {
    fn messages(&self) -> Vec<ChatMessage> {
        self.tagged
            .iter()
            .map(|(_, message)| message.clone())
            .collect()
    }
    fn estimate(&self, loaded: &Loaded) -> u64 {
        estimate_request(&loaded.system_parts(), &self.tools, &self.messages())
    }
}

fn prepare(loaded: &Loaded, entries: &[Entry], budget: f64) -> Prepared {
    let mut tagged: Vec<(Option<String>, ChatMessage)> =
        vec![(None, ChatMessage::system(loaded.system_text()))];
    tagged.extend(to_llm_messages_indexed(entries));
    let max_tokens = output_limit(
        &loaded.model.limit,
        Some(Estimate {
            measured: budget.max(0.0) as u64,
            estimated: 0,
        }),
    );
    Prepared {
        tagged,
        tools: loaded.tool_specs.clone(),
        max_tokens: Some(max_tokens),
    }
}

fn without_tail(prepared: &Prepared, keep_id: Option<&str>) -> Prepared {
    let Some(keep_id) = keep_id else {
        return Prepared {
            tagged: prepared.tagged.clone(),
            tools: prepared.tools.clone(),
            max_tokens: prepared.max_tokens,
        };
    };
    let cut = prepared
        .tagged
        .iter()
        .position(|(id, _)| id.as_deref() == Some(keep_id));
    match cut {
        Some(index) => Prepared {
            tagged: prepared.tagged[..index].to_vec(),
            tools: prepared.tools.clone(),
            max_tokens: prepared.max_tokens,
        },
        None => Prepared {
            tagged: prepared.tagged.clone(),
            tools: prepared.tools.clone(),
            max_tokens: prepared.max_tokens,
        },
    }
}

fn flatten_and_drop_oldest(
    history_req: &Prepared,
    loaded: &Loaded,
    target: f64,
) -> Option<Prepared> {
    let previous = crate::history::previous_compaction(&loaded.entries);
    let end = match previous {
        Some(_) => {
            let previous_id = loaded
                .entries
                .first()
                .map(|entry| entry.id.as_str())
                .unwrap_or_default();
            history_req
                .tagged
                .iter()
                .rposition(|(id, _)| id.as_deref() == Some(previous_id))
                .map(|index| index + 1)
                .unwrap_or(0)
        }
        None => 0,
    };
    let summary = previous.filter(|compaction| !compaction.is_native());
    let lead: Vec<(Option<String>, ChatMessage)> = match summary {
        Some(compaction) => {
            let mut entry = loaded.entries.first().cloned()?;
            if let EntryKind::Compaction(stored) = &mut entry.kind {
                stored.recent = Some(String::new());
                let _ = compaction;
            }
            let mut tagged: Vec<(Option<String>, ChatMessage)> =
                vec![(None, ChatMessage::system(loaded.system_text()))];
            tagged.extend(to_llm_messages_indexed(std::slice::from_ref(&entry)));
            tagged
        }
        None => history_req.tagged[..end].to_vec(),
    };
    let recent = summary
        .map(|compaction| compaction.kept_recent().to_string())
        .unwrap_or_default();

    // Exchanges: previous recent text first, then user-anchored groups.
    let mut exchanges: Vec<[String; TRANSCRIPT_LEVELS.len()]> = Vec::new();
    if !recent.is_empty() {
        exchanges.push([
            recent.clone(),
            recent.clone(),
            recent.clone(),
            recent,
            String::new(),
        ]);
    }
    let mut groups: Vec<Vec<ChatMessage>> = Vec::new();
    for (_, message) in history_req.tagged.iter().skip(end) {
        if message.role == "user" || groups.is_empty() {
            groups.push(Vec::new());
        }
        groups.last_mut()?.push(message.clone());
    }
    for group in groups {
        let renders: [String; 5] = std::array::from_fn(|level_index| {
            let level = TRANSCRIPT_LEVELS[level_index];
            group
                .iter()
                .map(|message| flatten_message(message, level))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        });
        if !renders[0].is_empty() {
            exchanges.push(renders);
        }
    }
    if exchanges.is_empty() {
        return None;
    }
    let note = |omitted: usize| {
        if omitted == 0 {
            String::new()
        } else {
            format!(
                "[{omitted} older {} omitted]\n\n",
                if omitted == 1 {
                    "exchange"
                } else {
                    "exchanges"
                }
            )
        }
    };
    let size = |text: &str| {
        if text.is_empty() {
            0
        } else {
            token_estimate(text) + 1
        }
    };
    let lead_messages: Vec<ChatMessage> = lead.iter().map(|(_, message)| message.clone()).collect();
    let room = target
        - estimate_request(&[], &[], &lead_messages) as f64
        - token_estimate(&note(exchanges.len())) as f64;
    let mut levels = vec![0usize; exchanges.len()];
    let mut total: i64 = exchanges
        .iter()
        .map(|renders| size(&renders[0]) as i64)
        .sum();
    let newest = exchanges.len() - 1;
    for level in TRANSCRIPT_LEVELS.iter().skip(1) {
        for index in 0..exchanges.len() {
            if total as f64 <= room {
                break;
            }
            let level_index = TRANSCRIPT_LEVELS
                .iter()
                .position(|candidate| candidate == level)
                .expect("level");
            if index == newest && exchanges[index][level_index].is_empty() {
                continue;
            }
            total += size(&exchanges[index][level_index]) as i64
                - size(&exchanges[index][levels[index]]) as i64;
            levels[index] = level_index;
        }
    }
    if total as f64 > room {
        return None;
    }
    let omitted = exchanges
        .iter()
        .enumerate()
        .filter(|(index, renders)| renders[levels[*index]].is_empty())
        .count();
    let text = exchanges
        .iter()
        .enumerate()
        .map(|(index, renders)| renders[levels[index]].clone())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut tagged = lead;
    tagged.push((None, ChatMessage::user(format!("{}{text}", note(omitted)))));
    Some(Prepared {
        tagged,
        tools: Vec::new(),
        max_tokens: history_req.max_tokens,
    })
}

// ---------------------------------------------------------------------------
// summarize / deliver

struct BackgroundCtx {
    sink: Option<Arc<Mutex<Vec<Tokens>>>>,
    idle: bool,
}

#[allow(clippy::too_many_arguments)]
async fn send_prompted(
    provider: &Provider,
    cancel: &CancellationToken,
    base: &Prepared,
    loaded: &Loaded,
    prompt: &str,
    size: Option<Estimate>,
    session_id: &str,
    affinity: &str,
    store: Option<&stark_store::ChatStore>,
    spend: &mut Tokens,
    sink: &Option<Arc<Mutex<Vec<Tokens>>>>,
) -> Result<String, SendError> {
    let overhead = Estimate {
        measured: size.map(|size| size.measured).unwrap_or(0),
        estimated: size.map(|size| size.estimated).unwrap_or(0) + token_estimate(prompt),
    };
    let mut messages = base.messages();
    // The goal reminder is a durable synthetic recorded by the step hook
    // after a compaction; history loading includes it when present.
    let _ = store;
    messages.push(ChatMessage::user(prompt));
    let fitted = fit_output(
        base.max_tokens,
        &loaded.model.limit,
        Some(overhead),
        base.estimate(loaded) as f64 + token_estimate(prompt) as f64,
    );
    let reply = stream_summary(
        provider,
        &loaded.model.ref_id,
        cancel,
        &messages,
        &base.tools,
        fitted.map(|value| value.max(1.0) as u64),
        session_id,
        affinity,
        loaded.text_verbosity.as_deref(),
        loaded.model.native_options.as_ref(),
        loaded.model.cache_ttl.as_deref(),
        spend,
        sink,
    )
    .await?;
    if filled(&reply) {
        return Ok(reply);
    }
    let mut nudged_messages = messages;
    nudged_messages.push(ChatMessage::user(NUDGE));
    let nudged_overhead = Estimate {
        measured: overhead.measured,
        estimated: overhead.estimated + token_estimate(NUDGE),
    };
    let fitted = fit_output(
        base.max_tokens,
        &loaded.model.limit,
        Some(nudged_overhead),
        base.estimate(loaded) as f64 + token_estimate(prompt) as f64 + token_estimate(NUDGE) as f64,
    );
    let retry = stream_summary(
        provider,
        &loaded.model.ref_id,
        cancel,
        &nudged_messages,
        &base.tools,
        fitted.map(|value| value.max(1.0) as u64),
        session_id,
        affinity,
        loaded.text_verbosity.as_deref(),
        loaded.model.native_options.as_ref(),
        loaded.model.cache_ttl.as_deref(),
        spend,
        sink,
    )
    .await?;
    if filled(&retry) {
        return Ok(retry);
    }
    Err(SendError::Failure(Failure::new(
        "compaction.failed",
        if retry.trim().is_empty() {
            "Compaction produced no summary"
        } else {
            "Compaction summary did not match the required template"
        },
    )))
}

#[allow(clippy::too_many_arguments)]
async fn summarize_inner(
    trigger_reason: &str,
    loaded: &Loaded,
    entries: &[Entry],
    budget: f64,
    keep: usize,
    background: Option<BackgroundCtx>,
    provider: &Provider,
    cancel: &CancellationToken,
    session_id: &str,
    affinity: &str,
    store: Option<&stark_store::ChatStore>,
    spend: &mut Tokens,
) -> Result<ResultData, Failure> {
    let split_keep_id = match split_conversation(entries, keep) {
        Some(keep_id) => keep_id,
        None => return Err(nothing_to_compact()),
    };
    // Near the limit, new messages form the tail. An idle session may only add a single reply, so keep recent context too.
    let keep_id = if background.as_ref().is_some_and(|context| !context.idle) {
        None
    } else {
        split_keep_id
    };
    let previous = crate::history::previous_compaction(entries);
    let prompt = build_prompt(
        previous.is_some(),
        previous.is_some_and(|previous| previous.summary.contains(LEGACY_HEADING)),
        compaction_jobs_enabled(),
    );
    let prepared = prepare(loaded, entries, budget);
    let measured = if trigger_reason == "overflow" {
        None
    } else {
        measured_prompt(&Loaded {
            entries: entries.to_vec(),
            ..loaded.clone()
        })
    };
    let sink = background.as_ref().and_then(|context| context.sink.clone());
    let overhead = (token_estimate(&prompt) + token_estimate(NUDGE)) as f64;
    let fit_bound = if trigger_reason == "overflow" {
        budget
    } else {
        budget.max(summary_room(
            &loaded.model.limit,
            prepared.max_tokens.unwrap_or(RESERVE_MIN),
        ))
    };
    let history_req = without_tail(&prepared, keep_id.as_deref());
    let mut target = budget - overhead;
    let mut fit = fit_bound - overhead;
    let mut rejections = 0usize;
    let mut rejected: Option<f64> = None;
    let mut as_text = trigger_reason == "overflow";
    let mut retry_attempts = 0u64;

    loop {
        if cancel.is_cancelled() {
            return Err(Failure::new(
                "compaction.interrupted",
                "Compaction was interrupted",
            ));
        }
        #[derive(PartialEq, Clone, Copy)]
        enum Which {
            Prepared,
            History,
            Flattened,
        }
        let prepared_estimate = prepared.estimate(loaded) as f64;
        let unchanged: Option<(Prepared, Which)> = if as_text {
            None
        } else if measured
            .map(|estimate| estimate.total() as f64)
            .unwrap_or(prepared_estimate)
            <= fit
        {
            Some((
                Prepared {
                    tagged: prepared.tagged.clone(),
                    tools: prepared.tools.clone(),
                    max_tokens: prepared.max_tokens,
                },
                Which::Prepared,
            ))
        } else if history_req.estimate(loaded) as f64 <= target {
            Some((
                Prepared {
                    tagged: history_req.tagged.clone(),
                    tools: history_req.tools.clone(),
                    max_tokens: history_req.max_tokens,
                },
                Which::History,
            ))
        } else {
            None
        };
        let (request, which) = match unchanged {
            Some(found) => found,
            None => match flatten_and_drop_oldest(&history_req, loaded, target) {
                Some(flattened) => (flattened, Which::Flattened),
                None => {
                    if rejections > 0 {
                        return Err(Failure::new(
                            "compaction.failed",
                            "The compaction request cannot be reduced further without losing the latest exchange or checkpoint",
                        ));
                    }
                    if as_text {
                        match flatten_and_drop_oldest(&history_req, loaded, f64::INFINITY) {
                            Some(flattened) => (flattened, Which::Flattened),
                            None => {
                                return Err(Failure::new(
                                    "compaction.failed",
                                    "The compaction request cannot be reduced further without losing the latest exchange or checkpoint",
                                ));
                            }
                        }
                    } else {
                        (
                            Prepared {
                                tagged: history_req.tagged.clone(),
                                tools: history_req.tools.clone(),
                                max_tokens: history_req.max_tokens,
                            },
                            Which::History,
                        )
                    }
                }
            },
        };
        let size = if which == Which::Prepared {
            measured.map(|estimate| Estimate {
                measured: estimate.measured,
                estimated: estimate.estimated + token_estimate(&prompt),
            })
        } else {
            None
        };
        let attempt = send_prompted(
            provider, cancel, &request, loaded, &prompt, size, session_id, affinity, store, spend,
            &sink,
        )
        .await;
        match attempt {
            Ok(text) => {
                return Ok(ResultData {
                    text,
                    native: None,
                    keep_id: keep_id.clone(),
                });
            }
            Err(SendError::Failure(failure)) => return Err(failure),
            Err(SendError::Ai {
                kind,
                ty,
                message,
                retryable,
            }) => {
                if matches!(kind, AiKind::PayloadTooLarge | AiKind::MediaLimit)
                    && matches!(which, Which::Prepared | Which::History)
                {
                    as_text = true;
                    continue;
                }
                if matches!(kind, AiKind::PayloadTooLarge | AiKind::Overflow) {
                    let Some(step) = SHRINK_STEPS.get(rejections).copied() else {
                        return Err(Failure::new(ty, message));
                    };
                    rejected.get_or_insert_with(|| {
                        size.map(|size| size.total() as f64)
                            .unwrap_or_else(|| request.estimate(loaded) as f64)
                    });
                    if size.is_some() || which == Which::History {
                        as_text = true;
                    }
                    target = (rejected.unwrap() * step).floor();
                    fit = target;
                    rejections += 1;
                    continue;
                }
                // Session retry policy (divergence: no plugin retry hook).
                let max_retries = stark_providers::stream_max_retries();
                if retryable && retry_attempts < max_retries {
                    retry_attempts += 1;
                    tokio::time::sleep(stark_providers::backoff_delay(retry_attempts)).await;
                    continue;
                }
                return Err(Failure::new(ty, message));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Precompute (background summaries held for swap-in)

#[derive(Clone, Debug)]
struct IdleWindow {
    id: String,
    #[allow(dead_code)]
    start: i64,
    expires: i64,
}

pub struct Precomputed {
    idle: Option<IdleWindow>,
    first_id: Option<String>,
    keep_id: String,
    tail_limit: f64,
    failures: usize,
    usage: Arc<Mutex<Vec<Tokens>>>,
    outcome: Arc<Mutex<Option<Result<ResultData, Failure>>>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

fn precomputed_map() -> &'static Mutex<HashMap<String, Precomputed>> {
    static MAP: OnceLock<Mutex<HashMap<String, Precomputed>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn idle_timers() -> &'static Mutex<HashMap<String, tokio::task::JoinHandle<()>>> {
    static TIMERS: OnceLock<Mutex<HashMap<String, tokio::task::JoinHandle<()>>>> = OnceLock::new();
    TIMERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cancel_idle_timer(session_id: &str) {
    if let Some(handle) = idle_timers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(session_id)
    {
        handle.abort();
    }
}

fn held_index(held: &Precomputed, loaded: &Loaded) -> Option<usize> {
    if held.first_id != loaded.entries.first().map(|entry| entry.id.clone()) {
        return None;
    }
    loaded
        .entries
        .iter()
        .position(|entry| entry.id == held.keep_id)
}

fn tail_tokens(loaded: &Loaded, index: usize) -> u64 {
    let text = loaded.entries[index..]
        .iter()
        .filter_map(recent_text)
        .collect::<Vec<_>>()
        .join("\n\n");
    token_estimate(&text)
}

fn cache_lifetime(ttl: Option<&str>) -> f64 {
    let Some(ttl) = ttl else {
        return CACHE_LIFETIME;
    };
    let (digits, unit) = ttl.split_at(
        ttl.find(|character: char| !character.is_ascii_digit())
            .unwrap_or(ttl.len()),
    );
    let Ok(value) = digits.parse::<f64>() else {
        return CACHE_LIFETIME;
    };
    let multiplier = match unit {
        "ms" => 1.0,
        "s" => 1_000.0,
        "m" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => return CACHE_LIFETIME,
    };
    value * multiplier
}

/// Running background jobs owned by a Session or its descendants. Producer
/// stores are authoritative when present (the generic mirror can lag).
async fn descendant_running_jobs(
    store: &stark_store::ChatStore,
    session_id: &str,
) -> Vec<stark_tools::job_registry::JobInfo> {
    use stark_tools::job_registry::{JobFilter, JobKind, JobRegistry, JobStatus};
    let chats = store.all_chats().await;
    let mut parents: HashMap<String, String> = HashMap::new();
    for chat in &chats {
        let Some(id) = chat.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(parent) = chat
            .get("parentChatId")
            .and_then(Value::as_str)
            .filter(|parent| !parent.trim().is_empty())
        {
            parents.insert(id.to_string(), parent.to_string());
        }
    }
    let registry = JobRegistry::for_root(store.harness_root());
    let rows = registry.list(
        &JobFilter {
            session_id: Some(session_id.to_string()),
            status: Some(JobStatus::Running),
            descendants: true,
            ..Default::default()
        },
        &|id| parents.get(id).cloned(),
    );
    if rows.is_empty() {
        return rows;
    }
    let root = store.harness_root();
    let agents = stark_store::AgentStore::open(root).await.ok();
    let shells = stark_store::ShellStore::open(root).await.ok();
    let mut running = Vec::new();
    for info in rows {
        match info.kind {
            JobKind::Shell => {
                if let Some(shell_id) = info.shell_id.as_deref()
                    && let Some(shells) = &shells
                    && let Ok(Some(record)) = shells.get(shell_id).await
                    && record.status != "running"
                {
                    continue;
                }
                running.push(info);
            }
            JobKind::Subagent => {
                if let Some(child) = info.child_session_id.as_deref()
                    && let Some(agents) = &agents
                    && let Ok(Some(agent)) = agents.by_chat(child).await
                    && matches!(
                        agent.status.as_str(),
                        "completed" | "failed" | "cancelled" | "interrupted" | "closed"
                    )
                {
                    continue;
                }
                running.push(info);
            }
            _ => running.push(info),
        }
    }
    running
}

async fn idle_anchor(
    loaded: &Loaded,
    store: Option<&stark_store::ChatStore>,
    session_id: &str,
) -> Option<String> {
    let settings = settings();
    if !settings.auto || !settings.background || loaded.model.native {
        return None;
    }
    let store = store?;
    let chat = store.get_chat(session_id).await.ok().flatten()?;
    if !chat
        .get("parentChatId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return None;
    }
    let anchor = loaded
        .entries
        .iter()
        .rev()
        .find(|entry| matches!(entry.kind, EntryKind::Assistant { .. }))?;
    let EntryKind::Assistant {
        tokens,
        model,
        errored,
        ..
    } = &anchor.kind
    else {
        return None;
    };
    if *errored {
        return None;
    }
    let tokens = tokens.as_ref()?;
    let model = model.as_ref()?;
    if model.provider_id != loaded.model.provider_id
        || model.id != loaded.model.ref_id
        || model.variant != loaded.model.variant
    {
        return None;
    }
    if !has_measured_prompt(anchor, &loaded.model) {
        return None;
    }
    if tokens.prompt_tokens() < 200_000 {
        return None;
    }
    if !idle_compaction_enabled() {
        return None;
    }
    if !descendant_running_jobs(store, session_id).await.is_empty() {
        return None;
    }
    Some(anchor.id.clone())
}

async fn idle_window(
    loaded: &Loaded,
    request: &IdleRequest,
    store: Option<&stark_store::ChatStore>,
    session_id: &str,
) -> Option<IdleWindow> {
    let lifetime = request
        .ttl
        .clone()
        .or_else(|| loaded.model.cache_ttl.clone());
    // With no cache signal, time inactivity instead. Don't change the normal background cache-age guard.
    let ttl = cache_lifetime(lifetime.as_deref().or(Some("1h")));
    if ttl < 30.0 * 60_000.0 {
        return None;
    }
    let id = idle_anchor(loaded, store, session_id).await?;
    let start = if lifetime.is_some() {
        request.started
    } else {
        now_ms()
    };
    Some(IdleWindow {
        id,
        start: start + (ttl * 0.9) as i64,
        expires: start + ttl as i64,
    })
}

#[derive(Clone, Debug, PartialEq)]
struct SessionSnapshot {
    model: String,
    workspace_id: String,
    workspace_path: String,
}

fn session_snapshot(chat: &Value) -> SessionSnapshot {
    let text = |key: &str| {
        chat.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    SessionSnapshot {
        model: text("model"),
        workspace_id: text("workspaceId"),
        workspace_path: text("workspacePath"),
    }
}

async fn reload_idle_loaded(
    store: &stark_store::ChatStore,
    session_id: &str,
    template: &Loaded,
    snapshot: &SessionSnapshot,
) -> Option<Loaded> {
    if store.chat_is_archived(session_id).await {
        return None;
    }
    let chat = store.get_chat(session_id).await.ok().flatten()?;
    if session_snapshot(&chat) != *snapshot {
        return None;
    }
    let lines = stark_store::rollout::find_rollout(store.harness_root(), session_id)
        .map(|path| stark_store::rollout::read_rollout(&path))
        .unwrap_or_default();
    let epoch = store
        .instruction_epoch_start(session_id)
        .await
        .ok()
        .flatten();
    let boundary = crate::history::Boundary::Model(crate::history::ModelRef {
        provider_id: template.model.provider_id.clone(),
        id: template.model.ref_id.clone(),
        variant: template.model.variant.clone(),
    });
    let mut entries = crate::history::load_entries(&lines, &boundary, epoch);
    crate::history::hydrate_entry_images(store, &mut entries).await;
    Some(Loaded {
        entries,
        ..template.clone()
    })
}

/// Starts a held background summary of everything before the latest measured
/// response. Reuses, replaces, or counts failures against an existing held
/// summary exactly like upstream `startSummary`.
#[allow(clippy::too_many_arguments)]
async fn start_summary(
    loaded: &Loaded,
    window: Option<IdleWindow>,
    idle: bool,
    provider: &Provider,
    cancel: &CancellationToken,
    session_id: &str,
    affinity: &str,
    store: Option<&stark_store::ChatStore>,
) {
    let settings = settings();
    let Some(anchor_index) = loaded
        .entries
        .iter()
        .rposition(|entry| has_measured_prompt(entry, &loaded.model))
    else {
        return;
    };
    if anchor_index == 0 {
        return;
    }
    let Some(anchor) = loaded.entries.get(anchor_index) else {
        return;
    };
    let EntryKind::Assistant {
        tokens: anchor_tokens,
        model: anchor_model,
        ..
    } = &anchor.kind
    else {
        return;
    };
    if anchor_tokens.is_none() {
        return;
    }
    let anchor_model = match anchor_model {
        Some(model) => model.clone(),
        None => return,
    };
    let anchor_id = anchor.id.clone();

    let mut failures = 0usize;
    {
        let mut map = precomputed_map()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(existing) = map.get(session_id) {
            let finished = existing
                .handle
                .as_ref()
                .is_some_and(|handle| handle.is_finished());
            let failed =
                finished && matches!(existing.outcome.lock().unwrap().as_ref(), Some(Err(_)));
            failures = existing.failures + usize::from(failed);
            match held_index(existing, loaded) {
                Some(index)
                    if !failed && tail_tokens(loaded, index) as f64 <= existing.tail_limit =>
                {
                    if window.is_some()
                        && let Some(entry) = map.get_mut(session_id)
                    {
                        entry.idle = window;
                    }
                    return;
                }
                Some(_) if existing.keep_id == anchor_id || failures >= PRECOMPUTE_MAX_FAILURES => {
                    if let Some(entry) = map.get_mut(session_id) {
                        entry.failures = failures;
                    }
                    return;
                }
                _ => {}
            }
            tracing::info!("background compaction replaced");
            if let Some(mut old) = map.remove(session_id)
                && let Some(handle) = old.handle.take()
            {
                handle.abort();
            }
        }
    }
    // After a model switch nothing is cached for the new model yet; wait until its first response has written it.
    if anchor_model.provider_id != loaded.model.provider_id
        || anchor_model.id != loaded.model.ref_id
        || anchor_model.variant != loaded.model.variant
    {
        return;
    }
    let expires = window
        .as_ref()
        .map(|window| window.expires)
        .unwrap_or_else(|| {
            anchor.time_ms + cache_lifetime(loaded.model.cache_ttl.as_deref()) as i64
        });
    if now_ms() > expires - CACHE_MARGIN as i64 {
        return;
    }
    let cap = budget_cap(&loaded.model, &settings.buffer);
    let usage: Arc<Mutex<Vec<Tokens>>> = Arc::new(Mutex::new(Vec::new()));
    let outcome: Arc<Mutex<Option<Result<ResultData, Failure>>>> = Arc::new(Mutex::new(None));
    let mut background_entries = loaded.entries.clone();
    background_entries.truncate(anchor_index);
    let context = Loaded {
        entries: background_entries,
        ..loaded.clone()
    };
    let task_usage = usage.clone();
    let task_outcome = outcome.clone();
    let task_provider = provider.clone();
    let task_cancel = cancel.clone();
    let task_session = session_id.to_string();
    let task_affinity = affinity.to_string();
    let task_store = store.cloned();
    let keep = settings.keep;
    let handle = tokio::spawn(async move {
        let mut spend = Tokens::default();
        let sink = Some(task_usage.clone());
        let result = summarize_inner(
            "auto",
            &context,
            &context.entries.clone(),
            cap,
            keep,
            Some(BackgroundCtx { sink, idle }),
            &task_provider,
            &task_cancel,
            &task_session,
            &task_affinity,
            task_store.as_ref(),
            &mut spend,
        )
        .await;
        *task_outcome.lock().unwrap() = Some(result);
    });
    precomputed_map()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(
            session_id.to_string(),
            Precomputed {
                idle: window,
                first_id: loaded.entries.first().map(|entry| entry.id.clone()),
                keep_id: anchor_id,
                tail_limit: (cap * PRECOMPUTED_TAIL_SHARE).floor(),
                failures,
                usage,
                outcome,
                handle: Some(handle),
            },
        );
}

/// Starts a background summary when the context nears the ceiling, or arms
/// the idle write timer at the end of a turn. Never waits for it.
#[allow(clippy::too_many_arguments)]
pub async fn precompute(
    loaded: Loaded,
    options: Preparation,
    provider: Provider,
    cancel: CancellationToken,
    session_id: &str,
    affinity: &str,
    store: Option<stark_store::ChatStore>,
) {
    let settings = settings();
    if !settings.background || !settings.auto || loaded.model.native {
        return;
    }
    let ceiling = calculate_ceiling(&loaded.model.limit, &settings.buffer);
    let estimate = options.estimate.unwrap_or_else(|| estimate_prompt(&loaded));
    let first_measured = loaded
        .entries
        .iter()
        .find(|entry| has_measured_prompt(entry, &loaded.model));
    let cycle_start = first_measured
        .and_then(|entry| match &entry.kind {
            EntryKind::Assistant { tokens, .. } => {
                tokens.map(|tokens| tokens.prompt_tokens() as f64)
            }
            _ => None,
        })
        .unwrap_or(0.0);
    let window = match &options.idle {
        Some(request) => idle_window(&loaded, request, store.as_ref(), session_id).await,
        None => None,
    };
    let lead = PRECOMPUTE_LEAD.min((ceiling - cycle_start) / 2.0);
    if (estimate.total() as f64) >= ceiling - lead {
        start_summary(
            &loaded,
            window,
            false,
            &provider,
            &cancel,
            session_id,
            affinity,
            store.as_ref(),
        )
        .await;
        return;
    }
    let Some(window) = window else {
        return;
    };
    let Some(store) = store else {
        return;
    };
    let Some(chat) = store.get_chat(session_id).await.ok().flatten() else {
        return;
    };
    let snapshot = session_snapshot(&chat);
    cancel_idle_timer(session_id);
    let template = Loaded {
        entries: Vec::new(),
        ..loaded.clone()
    };
    let task_provider = provider.clone();
    let task_cancel = cancel.clone();
    let task_session = session_id.to_string();
    let task_affinity = affinity.to_string();
    let timer_window = window;
    let handle = tokio::spawn(async move {
        let delay = (timer_window.start - now_ms()).max(0) as u64;
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        let Some(fresh) = reload_idle_loaded(&store, &task_session, &template, &snapshot).await
        else {
            return;
        };
        if idle_anchor(&fresh, Some(&store), &task_session)
            .await
            .as_deref()
            != Some(timer_window.id.as_str())
        {
            return;
        }
        start_summary(
            &fresh,
            Some(timer_window),
            true,
            &task_provider,
            &task_cancel,
            &task_session,
            &task_affinity,
            Some(&store),
        )
        .await;
    });
    idle_timers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(session_id.to_string(), handle);
}

/// Applies a ready idle summary before the next prompt is promoted. A warm or
/// failed held summary leaves the next prompt alone. Clears the pending idle
/// timer on any activity (upstream `SessionCompaction.resume`).
pub async fn resume(
    loaded: &Loaded,
    cancel: &CancellationToken,
    session_id: &str,
    store: Option<&stark_store::ChatStore>,
) -> Option<ResumedCompaction> {
    cancel_idle_timer(session_id);
    let idle_id = {
        let map = precomputed_map()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let held = map.get(session_id)?;
        let idle = held.idle.as_ref()?;
        if now_ms() < idle.expires {
            return None;
        }
        let ready = held
            .handle
            .as_ref()
            .is_some_and(|handle| handle.is_finished());
        if !ready {
            return None;
        }
        if !matches!(held.outcome.lock().unwrap().as_ref(), Some(Ok(_))) {
            return None;
        }
        idle.id.clone()
    };
    if idle_anchor(loaded, store, session_id).await.as_deref() != Some(idle_id.as_str()) {
        return None;
    }
    let held = precomputed_map()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(session_id)?;
    let settings = settings();
    let budget = budget_cap(&loaded.model, &settings.buffer);
    let (data, usage) = use_precomputed(held, loaded, budget, false, cancel).await?;
    let spent = usage
        .iter()
        .fold(Tokens::default(), |total, recorded| total.add(recorded));
    Some(ResumedCompaction { data, spent })
}

#[cfg(test)]
pub(crate) fn idle_summary_ready_for_test(session_id: &str) -> bool {
    let map = precomputed_map()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(held) = map.get(session_id) else {
        return false;
    };
    held.idle.is_some() && held.outcome.lock().unwrap().is_some()
}

#[cfg(test)]
pub(crate) fn expire_idle_summary_for_test(session_id: &str) -> bool {
    let mut map = precomputed_map()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(held) = map.get_mut(session_id) else {
        return false;
    };
    let Some(idle) = held.idle.as_mut() else {
        return false;
    };
    idle.expires = now_ms() - 1;
    true
}

#[cfg(test)]
pub(crate) fn clear_idle_summary_for_test(session_id: &str) {
    precomputed_map()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(session_id);
    cancel_idle_timer(session_id);
}

#[cfg(test)]
static IDLE_FLAG_TEST_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
static IDLE_FLAG_TEST_OVERRIDE: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-1);

#[cfg(test)]
pub(crate) struct IdleFlagGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for IdleFlagGuard {
    fn drop(&mut self) {
        IDLE_FLAG_TEST_OVERRIDE.store(-1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
pub(crate) fn set_idle_flag_for_test(enabled: bool) -> IdleFlagGuard {
    let lock = IDLE_FLAG_TEST_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    IDLE_FLAG_TEST_OVERRIDE.store(
        if enabled { 1 } else { 0 },
        std::sync::atomic::Ordering::SeqCst,
    );
    IdleFlagGuard { _lock: lock }
}

fn idle_compaction_enabled() -> bool {
    #[cfg(test)]
    {
        let value = IDLE_FLAG_TEST_OVERRIDE.load(std::sync::atomic::Ordering::SeqCst);
        if value >= 0 {
            return value == 1;
        }
    }
    stark_config::flags::enabled("idle_compaction")
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn use_precomputed(
    mut held: Precomputed,
    loaded: &Loaded,
    budget: f64,
    native: bool,
    cancel: &CancellationToken,
) -> Option<(ResultData, Vec<Tokens>)> {
    let discard = |held: &mut Precomputed, reason: &str| {
        tracing::info!("background compaction discarded: {reason}");
        if let Some(handle) = held.handle.take() {
            handle.abort();
        }
    };
    let Some(index) = held_index(&held, loaded) else {
        discard(&mut held, "history changed");
        return None;
    };
    if native || tail_tokens(loaded, index) as f64 > (budget * PRECOMPUTED_TAIL_SHARE).floor() {
        discard(
            &mut held,
            if native {
                "native compaction"
            } else {
                "tail too long"
            },
        );
        return None;
    }
    if let Some(mut handle) = held.handle.take() {
        tokio::select! {
            _ = cancel.cancelled() => {
                handle.abort();
                return None;
            }
            result = &mut handle => {
                let _ = result;
            }
        }
    }
    let outcome = held.outcome.lock().unwrap().clone()?;
    match outcome {
        Ok(mut data) => {
            // Background summaries without an explicit kept range retain the
            // targeted response and everything after it. Idle summaries keep
            // their own recent-context boundary when present.
            data.keep_id = data.keep_id.or_else(|| Some(held.keep_id.clone()));
            let usage = held.usage.lock().unwrap().clone();
            Some((data, usage))
        }
        Err(_) => None,
    }
}

// ---------------------------------------------------------------------------
// compact()

/// Everything one compaction attempt needs beyond the loaded context.
pub struct CompactCall {
    pub session_id: String,
    pub affinity: String,
    pub started: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Retained for caller compatibility; the goal reminder is a durable
    /// synthetic recorded by the step hook and loads from history.
    pub store: Option<stark_store::ChatStore>,
}

pub async fn compact(
    loaded: &Loaded,
    trigger: Trigger,
    provider: &Provider,
    cancel: &CancellationToken,
    call: &CompactCall,
) -> Outcome {
    cancel_idle_timer(&call.session_id);
    let settings = settings();
    let reason = trigger.reason();
    if reason != "manual" && !settings.auto {
        return Outcome::Skipped;
    }
    let estimate = trigger
        .estimate()
        .unwrap_or_else(|| estimate_prompt(loaded));
    if reason == "auto"
        && !due(
            loaded,
            calculate_ceiling(&loaded.model.limit, &settings.buffer),
            Some(estimate),
        )
    {
        return Outcome::Skipped;
    }
    let held = precomputed_map().lock().unwrap().remove(&call.session_id);
    let native = loaded.model.native;
    let cap = budget_cap(&loaded.model, &settings.buffer);
    let budget = if reason == "overflow" {
        cap.min((estimate.total() as f64 * SHRINK_STEPS[0]).floor())
    } else {
        cap
    };
    if reason != "manual"
        && let Some(started) = &call.started
    {
        started();
    }
    let mut spent = Tokens::default();
    let swapped = match held {
        Some(held) => use_precomputed(held, loaded, budget, native, cancel).await,
        None => None,
    };
    if let Some((data, usage)) = swapped {
        for recorded in &usage {
            spent = spent.add(recorded);
        }
        return Outcome::Completed(CompactOutcome {
            result: Ok(data),
            spent,
        });
    }
    let result = if native {
        compact_natively(
            loaded,
            budget,
            settings.keep,
            provider,
            cancel,
            call,
            &mut spent,
        )
        .await
    } else {
        summarize_inner(
            reason,
            loaded,
            &loaded.entries,
            budget,
            settings.keep,
            None,
            provider,
            cancel,
            &call.session_id,
            &call.affinity,
            call.store.as_ref(),
            &mut spent,
        )
        .await
        .map(|mut data| {
            // summarize_inner already resolved keep_id from the split.
            let _ = &mut data;
            data
        })
    };
    match result {
        Ok(data) => Outcome::Completed(CompactOutcome {
            result: Ok(data),
            spent,
        }),
        Err(failure) => Outcome::Failed(CompactOutcome {
            result: Err(failure),
            spent,
        }),
    }
}

async fn local_history_entries(loaded: &Loaded, call: &CompactCall) -> Vec<Entry> {
    if let Some(store) = &call.store
        && let Some(path) =
            stark_store::rollout::find_rollout(store.harness_root(), &call.session_id)
    {
        let lines = stark_store::rollout::read_rollout(&path);
        let epoch = store
            .instruction_epoch_start(&call.session_id)
            .await
            .ok()
            .flatten();
        return crate::history::load_entries(&lines, &crate::history::Boundary::Local, epoch);
    }
    loaded.entries.clone()
}

fn native_error_type(error: &stark_providers::ProviderError) -> String {
    let ty = match error {
        stark_providers::ProviderError::HttpStatus { status, .. } => match status {
            429 => "provider.rate-limit",
            401 | 403 => "provider.auth",
            400..=499 => "provider.invalid-request",
            _ => "provider.internal",
        },
        stark_providers::ProviderError::UsageLimit(_) => "provider.quota",
        stark_providers::ProviderError::Request(_)
        | stark_providers::ProviderError::Transport(_)
        | stark_providers::ProviderError::Stream { .. } => "provider.transport",
        stark_providers::ProviderError::Json(_)
        | stark_providers::ProviderError::InvalidOutput { .. } => "provider.invalid-output",
        stark_providers::ProviderError::ContentFilter(_) => "provider.content-filter",
        stark_providers::ProviderError::MissingApiKey => "provider.auth",
    };
    ty.to_string()
}

fn classify_native_error(error: &stark_providers::ProviderError) -> SendError {
    if error.is_content_filter() {
        return SendError::Failure(Failure::new(
            "provider.content-filter",
            format!("Compaction summary was blocked by the provider: {error}"),
        ));
    }
    let message = error.to_string();
    let lower = message.to_lowercase();
    let kind = if lower.contains("payload too large") || lower.contains("status 413") {
        AiKind::PayloadTooLarge
    } else if lower.contains("media")
        && (lower.contains("limit") || lower.contains("support") || lower.contains("size"))
    {
        AiKind::MediaLimit
    } else if (lower.contains("context")
        || lower.contains("maximum context")
        || lower.contains("too many tokens"))
        && (lower.contains("length")
            || lower.contains("exceed")
            || lower.contains("large")
            || lower.contains("tokens")
            || lower.contains("400"))
    {
        AiKind::Overflow
    } else {
        AiKind::Other
    };
    SendError::Ai {
        kind,
        ty: native_error_type(error),
        message,
        retryable: error.is_retryable(),
    }
}

/// Sends one native compaction request over the route's mechanism. Trigger
/// routes prepend the retained recent user messages and append the encrypted
/// checkpoint; endpoint routes use the provider's replacement window.
async fn send_native_compaction(
    provider: &Provider,
    messages: &[ChatMessage],
    tools: &[Value],
    session: ProviderSession<'_>,
    retained: &[ChatMessage],
) -> Result<(ResultData, Option<Usage>), SendError> {
    if provider.supports_compaction_trigger() {
        let response = provider
            .compact_trigger(messages, tools, session)
            .await
            .map_err(|error| classify_native_error(&error))?;
        let mut window = retained.to_vec();
        window.push(ChatMessage::assistant("").with_compaction(Some(response.checkpoint.clone())));
        Ok((
            ResultData {
                text: String::new(),
                native: Some(json!({
                    "messages": crate::history::encode_native_messages(&window),
                })),
                keep_id: None,
            },
            response.usage,
        ))
    } else {
        let response = provider
            .compact_endpoint(messages, tools, session)
            .await
            .map_err(|error| classify_native_error(&error))?;
        Ok((
            ResultData {
                text: String::new(),
                native: Some(json!({
                    "messages": crate::history::encode_native_messages(&response.messages),
                })),
                keep_id: None,
            },
            response.usage,
        ))
    }
}

async fn compact_natively(
    loaded: &Loaded,
    budget: f64,
    keep: usize,
    provider: &Provider,
    cancel: &CancellationToken,
    call: &CompactCall,
    spend: &mut Tokens,
) -> Result<ResultData, Failure> {
    let has_text = loaded
        .entries
        .iter()
        .any(|entry| recent_text(entry).is_some_and(|text| !text.is_empty()));
    if !has_text {
        return Err(nothing_to_compact());
    }
    let effective = provider
        .with_model(&loaded.model.ref_id)
        .unwrap_or_else(|_| provider.clone());
    let trigger = effective.supports_compaction_trigger();
    let endpoint = effective.supports_compaction_endpoint();
    if !trigger && !endpoint {
        let mode = effective.config().mode.trim();
        let provider_name = if mode.is_empty() {
            loaded.model.provider_id.as_str()
        } else {
            mode
        };
        return Err(Failure::new(
            "provider.unsupported-operation",
            format!(
                "Native compaction is not supported for {}/{}",
                provider_name,
                effective.protocol().as_str()
            ),
        ));
    }
    // Trigger compaction retains whole recent user messages (and automation
    // tasks) from the local transcript, ignoring earlier native checkpoints.
    let retained_messages: Vec<ChatMessage> = if trigger {
        let history = local_history_entries(loaded, call).await;
        recent_user_entries(&history, keep)
            .iter()
            .flat_map(|entry| to_llm_messages(std::slice::from_ref(entry)))
            .collect()
    } else {
        Vec::new()
    };
    let prepared = prepare(loaded, &loaded.entries, budget);
    let clone_prepared = |source: &Prepared| Prepared {
        tagged: source.tagged.clone(),
        tools: source.tools.clone(),
        max_tokens: source.max_tokens,
    };
    let mut target = budget;
    let mut fit = budget;
    let mut rejections = 0usize;
    let mut rejected: Option<f64> = None;
    let mut as_text = false;
    let mut retry_attempts = 0u64;
    #[derive(Clone, Copy, PartialEq)]
    enum Which {
        Prepared,
        History,
        Flattened,
    }
    loop {
        if cancel.is_cancelled() {
            return Err(Failure::new(
                "compaction.interrupted",
                "Compaction was interrupted",
            ));
        }
        let prepared_estimate = prepared.estimate(loaded) as f64;
        let unchanged = if as_text {
            None
        } else if prepared_estimate <= fit {
            Some((clone_prepared(&prepared), Which::Prepared))
        } else if prepared_estimate <= target {
            Some((clone_prepared(&prepared), Which::History))
        } else {
            None
        };
        let (request, which) = match unchanged {
            Some(found) => found,
            None => match flatten_and_drop_oldest(&prepared, loaded, target) {
                Some(flattened) => (flattened, Which::Flattened),
                None if rejections > 0 => {
                    return Err(Failure::new(
                        "compaction.failed",
                        "The compaction request cannot be reduced further without losing the latest exchange or checkpoint",
                    ));
                }
                None if as_text => {
                    match flatten_and_drop_oldest(&prepared, loaded, f64::INFINITY) {
                        Some(flattened) => (flattened, Which::Flattened),
                        None => {
                            return Err(Failure::new(
                                "compaction.failed",
                                "The compaction request cannot be reduced further without losing the latest exchange or checkpoint",
                            ));
                        }
                    }
                }
                None => (clone_prepared(&prepared), Which::History),
            },
        };
        let messages = request.messages();
        let session = ProviderSession {
            session_id: &call.session_id,
            affinity: &call.affinity,
            reasoning_effort: None,
            max_tokens: None,
            text_verbosity: loaded.text_verbosity.as_deref(),
            native: loaded.model.native_options.as_ref(),
            cache_ttl: loaded.model.cache_ttl.as_deref(),
        };
        let future = Box::pin(send_native_compaction(
            &effective,
            &messages,
            &request.tools,
            session,
            &retained_messages,
        ));
        tokio::pin!(future);
        let attempt = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(Failure::new(
                    "compaction.interrupted",
                    "Compaction was interrupted",
                ));
            }
            result = &mut future => result,
        };
        match attempt {
            Ok((data, usage)) => {
                if let Some(usage) = usage.as_ref() {
                    let recorded = tokens_from_usage(usage);
                    *spend = spend.add(&recorded);
                }
                return Ok(data);
            }
            Err(SendError::Failure(failure)) => return Err(failure),
            Err(SendError::Ai {
                kind,
                ty,
                message,
                retryable,
            }) => {
                if matches!(kind, AiKind::PayloadTooLarge | AiKind::MediaLimit)
                    && matches!(which, Which::Prepared | Which::History)
                {
                    as_text = true;
                    continue;
                }
                if matches!(kind, AiKind::PayloadTooLarge | AiKind::Overflow) {
                    let Some(step) = SHRINK_STEPS.get(rejections).copied() else {
                        return Err(Failure::new(ty, message));
                    };
                    rejected.get_or_insert_with(|| request.estimate(loaded) as f64);
                    if which != Which::Flattened {
                        as_text = true;
                    }
                    target = (rejected.unwrap() * step).floor();
                    fit = target;
                    rejections += 1;
                    continue;
                }
                let max_retries = stark_providers::stream_max_retries();
                if retryable && retry_attempts < max_retries {
                    retry_attempts += 1;
                    tokio::time::sleep(stark_providers::backoff_delay(retry_attempts)).await;
                    continue;
                }
                return Err(Failure::new(ty, message));
            }
        }
    }
}

/// The newest whole, real user messages within `keep` tokens — used by the
/// native-compaction retained set (upstream `recentUserMessages`).
pub fn recent_user_entries(entries: &[Entry], keep: usize) -> Vec<Entry> {
    let users: Vec<&Entry> = entries
        .iter()
        .filter(|entry| entry.is_task_input())
        .collect();
    let start = oldest_to_drop(
        &users,
        |entry| {
            to_llm_messages(std::slice::from_ref(*entry))
                .iter()
                .map(estimate_message)
                .sum::<u64>()
        },
        keep as u64,
    );
    users[start..]
        .iter()
        .map(|entry| (*entry).clone())
        .collect()
}

/// Serializes usage the way publish hooks and projections consume it.
pub fn tokens_json(tokens: &Tokens) -> Value {
    json!({
        "input": tokens.input,
        "output": tokens.output,
        "reasoning": tokens.reasoning,
        "cache": { "read": tokens.cache_read, "write": tokens.cache_write },
    })
}

pub fn usage_from_provider(usage: &Usage) -> Tokens {
    tokens_from_usage(usage)
}

pub fn entry_seq(id: &str) -> Option<i64> {
    parse_entry_seq(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Boundary;

    fn loaded_with(entries: Vec<Entry>, context: usize) -> Loaded {
        Loaded {
            entries,
            text_verbosity: None,
            initial: Vec::new(),
            system_base: "sys".to_string(),
            tool_specs: Vec::new(),
            model: CompactionModel {
                ref_id: "m1".to_string(),
                provider_id: "p1".to_string(),
                variant: None,
                limit: ModelLimit {
                    context,
                    input: 0,
                    output: 0,
                },
                cache_ttl: None,
                native: false,
                native_options: None,
            },
            agent_id: "developer".to_string(),
        }
    }

    fn user_entry(seq: i64, text: &str) -> Entry {
        Entry {
            id: format!("m{seq}"),
            seq,
            time_ms: 0,
            origin: None,
            kind: EntryKind::User {
                text: text.to_string(),
                images: Vec::new(),
            },
        }
    }

    fn assistant_entry(seq: i64, text: &str, tokens: Option<Tokens>) -> Entry {
        Entry {
            id: format!("m{seq}"),
            seq,
            time_ms: 0,
            origin: None,
            kind: EntryKind::Assistant {
                text: text.to_string(),
                calls: Vec::new(),
                reasoning: Vec::new(),
                text_native: None,
                tokens,
                model: Some(ModelRef {
                    provider_id: "p1".to_string(),
                    id: "m1".to_string(),
                    variant: None,
                }),
                agent: Some("developer".to_string()),
                errored: false,
            },
        }
    }

    #[test]
    fn ceiling_matches_upstream_reserve_rules() {
        let limit = ModelLimit {
            context: 500_000,
            input: 0,
            output: 0,
        };
        assert_eq!(calculate_ceiling(&limit, &None), 425_000.0);
        let limit = ModelLimit {
            context: 20_000,
            input: 0,
            output: 0,
        };
        assert_eq!(calculate_ceiling(&limit, &None), 17_000.0);
        // Buffer percent and tokens.
        let limit = ModelLimit {
            context: 100_000,
            input: 0,
            output: 0,
        };
        assert_eq!(
            calculate_ceiling(&limit, &Some(Buffer::Percent(20.0))),
            80_000.0
        );
        assert_eq!(
            calculate_ceiling(&limit, &Some(Buffer::Tokens(10_000))),
            90_000.0
        );
        // Unknown window: infinite ceiling.
        let limit = ModelLimit::default();
        assert_eq!(calculate_ceiling(&limit, &None), f64::INFINITY);
        // Input window is the min of input/context when both are known.
        let limit = ModelLimit {
            context: 200_000,
            input: 150_000,
            output: 0,
        };
        assert_eq!(input_window(&limit), 150_000);
    }

    #[test]
    fn token_estimate_uses_utf16_units() {
        assert_eq!(token_estimate("abcd"), 1);
        assert_eq!(token_estimate("abcdef"), 2); // 1.5 rounds to 2
        assert_eq!(token_estimate("😀😀"), 1); // 2 surrogate pairs = 4 UTF-16 units = 1 token
        assert_eq!(token_estimate(""), 0);
    }

    #[test]
    fn estimate_prompt_anchors_on_measured_assistant() {
        let entries = vec![
            user_entry(0, "hi"),
            assistant_entry(
                1,
                "hello",
                Some(Tokens {
                    input: 90,
                    cache_read: 10,
                    cache_write: 0,
                    output: 20,
                    reasoning: 5,
                }),
            ),
        ];
        let loaded = loaded_with(entries, 100_000);
        let estimate = estimate_prompt(&loaded);
        assert_eq!(estimate.measured, 125);
        // Unmeasured excludes the anchor assistant message itself; system
        // and tools are covered by the measurement.
        assert_eq!(estimate.estimated, 0);
    }

    #[test]
    fn estimate_prompt_without_anchor_estimates_everything() {
        let entries = vec![user_entry(0, "hi"), assistant_entry(1, "hello", None)];
        let loaded = loaded_with(entries, 100_000);
        let estimate = estimate_prompt(&loaded);
        assert_eq!(estimate.measured, 0);
        assert!(estimate.estimated > 0);
    }

    #[test]
    fn due_respects_completed_compaction_last() {
        let mut entries = vec![user_entry(0, "hi")];
        let loaded = loaded_with(entries.clone(), 1_000);
        // Tiny ceiling: estimate of sys+hi exceeds it -> due.
        assert!(due(&loaded, 1.0, None));
        entries.push(Entry {
            id: "m1".to_string(),
            seq: 1,
            time_ms: 0,
            origin: None,
            kind: EntryKind::Compaction(crate::history::CompactionEntry {
                status: "completed".to_string(),
                reason: "auto".to_string(),
                summary: "s".to_string(),
                keep_id: None,
                recent: None,
                model: None,
                tokens: None,
                error: None,
                subagents: Vec::new(),
                background: Vec::new(),
                native: None,
            }),
        });
        let loaded = loaded_with(entries, 1_000);
        assert!(!due(&loaded, 0.0, None));
    }

    #[test]
    fn split_keeps_newest_within_keep_budget() {
        let entries: Vec<Entry> = (0..10)
            .map(|index| user_entry(index, &"word ".repeat(100)))
            .collect();
        let keep_id = split_conversation(&entries, 300).expect("split");
        let keep_id = keep_id.expect("some kept");
        let seq = parse_entry_seq(&keep_id).unwrap();
        assert!(seq > 0, "oldest entries dropped, kept from m{seq}");
    }

    #[test]
    fn build_prompt_includes_upstream_lead_and_template() {
        let prompt = build_prompt(false, false, false);
        assert!(prompt.starts_with("You MUST summarize the conversation above"));
        assert!(prompt.contains("Summarize only what the user and the assistant said and did"));
        assert!(prompt.contains("<template>\n## Objective"));
        assert!(prompt.contains("the session ID"));
        let update = build_prompt(true, true, true);
        assert!(update.contains("Update the existing checkpoint"));
        assert!(update.contains("earlier format that recorded far more detail"));
        assert!(update.contains("this session's ID"));
        assert!(update.contains("<subagents>`, or `<background-work>`"));
    }

    #[test]
    fn flatten_message_levels_clip_and_omit() {
        let message = ChatMessage::user("x".repeat(5_000));
        let whole = flatten_message(&message, 0);
        assert_eq!(whole, format!("[User]: {}", "x".repeat(5_000)));
        let clipped = flatten_message(&message, USER_ONLY);
        assert!(clipped.contains("characters omitted"));
        assert!(clipped.chars().count() < whole.chars().count());
    }

    #[test]
    fn output_limit_falls_back_and_fits_room() {
        let limit = ModelLimit {
            context: 100_000,
            input: 0,
            output: 0,
        };
        assert_eq!(output_limit(&limit, None), 32_000.0);
        let room = output_limit(
            &limit,
            Some(Estimate {
                measured: 99_000,
                estimated: 0,
            }),
        );
        assert_eq!(room, 1_024.0);
        let unknown = ModelLimit::default();
        assert_eq!(
            output_limit(
                &unknown,
                Some(Estimate {
                    measured: 5,
                    estimated: 5
                })
            ),
            32_000.0
        );
    }

    #[test]
    fn boundary_still_loads_latest() {
        // Sanity: history loader boundary enum used by compaction callers.
        let _ = Boundary::Latest;
    }
    async fn summary_provider(seen: Arc<Mutex<Vec<Value>>>) -> stark_providers::Provider {
        use axum::body::Body;
        use axum::http::header;
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};

        async fn handler(
            axum::extract::State(seen): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push(body);
            let content = "## Objective\n- manual summary";
            let mut payload = String::new();
            for frame in [
                json!({"choices":[{"delta":{"content":content},"finish_reason":null}]}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":5,"total_tokens":105}}),
            ] {
                payload.push_str(&format!("data: {frame}\n\n"));
            }
            payload.push_str("data: [DONE]\n\n");
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(payload))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/chat/completions", post(handler))
                    .with_state(seen),
            )
            .await
            .unwrap();
        });
        stark_providers::Provider::new(stark_providers::ProviderConfig {
            mode: "deepseek".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test".to_string(),
            model: "mock".to_string(),
        })
        .unwrap()
    }

    async fn append_idle_turn(
        writer: &mut stark_store::rollout::RolloutWriter,
        user: &str,
        assistant: &str,
        prompt_tokens: u64,
    ) {
        use stark_store::rollout::{ResponseItemPayload, RolloutItem, TokenUsagePayload};
        writer
            .append(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Message {
                    id: None,
                    role: "user".to_string(),
                    content: Value::String(user.to_string()),
                    provider: None,
                    model: None,
                    stop_reason: None,

                    native: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
        writer
            .append(RolloutItem::TokenUsageRecord {
                payload: TokenUsagePayload {
                    input_tokens: prompt_tokens,
                    output_tokens: 10,
                    cached_tokens: Some(prompt_tokens.saturating_sub(10_000)),
                    cache_write_tokens: None,
                    reasoning_tokens: Some(0),
                    total_tokens: Some(prompt_tokens + 10),
                    cost: Some(0.0),
                    source: None,
                },
            })
            .await
            .unwrap();
        writer
            .append(RolloutItem::ResponseItem {
                payload: ResponseItemPayload::Message {
                    id: None,
                    role: "assistant".to_string(),
                    content: Value::String(assistant.to_string()),
                    provider: Some("stark-rs".to_string()),
                    model: Some("mock".to_string()),
                    stop_reason: Some("stop".to_string()),

                    native: None,
                },
                metadata: None,
            })
            .await
            .unwrap();
    }

    fn idle_loaded(entries: Vec<Entry>, cache_ttl: Option<&str>) -> Loaded {
        Loaded {
            entries,
            text_verbosity: None,
            initial: Vec::new(),
            system_base: "sys".to_string(),
            tool_specs: Vec::new(),
            model: CompactionModel {
                ref_id: "mock".to_string(),
                provider_id: "stark-rs".to_string(),
                variant: None,
                limit: ModelLimit {
                    context: 1_000_000,
                    input: 0,
                    output: 0,
                },
                cache_ttl: cache_ttl.map(str::to_string),
                native: false,
                native_options: None,
            },
            agent_id: "developer".to_string(),
        }
    }

    async fn idle_fixture(
        input: u64,
    ) -> (
        tempfile::TempDir,
        stark_store::ChatStore,
        String,
        Loaded,
        Arc<Mutex<Vec<Value>>>,
        stark_providers::Provider,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = stark_store::ChatStore::open(dir.path()).await.unwrap();
        let chat = store
            .create_chat("ws-harness", &dir.path().to_string_lossy(), "Idle", "mock")
            .await
            .unwrap();
        let session_id = chat["id"].as_str().unwrap().to_string();
        {
            let mut writer = stark_store::rollout::RolloutWriter::open(
                dir.path(),
                &session_id,
                "ws-harness",
                dir.path(),
                "mock",
            )
            .await
            .unwrap();
            append_idle_turn(&mut writer, "First question", "First answer", 80_000).await;
            append_idle_turn(&mut writer, "Latest question", "Latest answer", input).await;
        }
        let path = stark_store::rollout::find_rollout(dir.path(), &session_id).unwrap();
        let lines = stark_store::rollout::read_rollout(&path);
        let entries = crate::history::load_entries(
            &lines,
            &Boundary::Model(ModelRef {
                provider_id: "stark-rs".to_string(),
                id: "mock".to_string(),
                variant: None,
            }),
            None,
        );
        let loaded = idle_loaded(entries, None);
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let provider = summary_provider(seen.clone()).await;
        (dir, store, session_id, loaded, seen, provider)
    }

    #[tokio::test]
    async fn summary_request_forwards_model_native_options() {
        use axum::body::Body;
        use axum::http::header;
        use axum::response::Response;
        use axum::routing::post;
        use axum::{Json, Router};
        use stark_providers::{ProviderConfig, ProviderProtocol};

        async fn handler(
            axum::extract::State(seen): axum::extract::State<Arc<Mutex<Vec<Value>>>>,
            Json(body): Json<Value>,
        ) -> Response {
            seen.lock().unwrap().push(body);
            let frames = [
                json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5","stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"## Objective\n- test summary"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ];
            let mut payload = String::new();
            for frame in frames {
                payload.push_str(&format!(
                    "event: {}\ndata: {}\n\n",
                    frame["type"].as_str().unwrap(),
                    frame
                ));
            }
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(payload))
                .unwrap()
        }

        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = seen.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/messages", post(handler))
                    .with_state(captured),
            )
            .await
            .unwrap();
        });

        let loaded = Loaded {
            entries: Vec::new(),
            initial: Vec::new(),
            text_verbosity: None,
            system_base: "sys".to_string(),
            tool_specs: Vec::new(),
            model: CompactionModel {
                ref_id: "claude-opus-5".to_string(),
                provider_id: "claude".to_string(),
                variant: None,
                limit: ModelLimit {
                    context: 200_000,
                    input: 0,
                    output: 0,
                },
                cache_ttl: Some("1h".to_string()),
                native: false,
                native_options: Some(json!({
                    "thinking": {"type": "enabled", "budget_tokens": 2048}
                })),
            },
            agent_id: "developer".to_string(),
        };
        let base = Prepared {
            tagged: vec![
                (None, ChatMessage::system("sys")),
                (None, ChatMessage::user("hi")),
            ],
            tools: Vec::new(),
            max_tokens: Some(10_000.0),
        };
        let provider = Provider::new(ProviderConfig {
            mode: "claude".to_string(),
            base_url: format!("http://{address}"),
            api_key: "test".to_string(),
            model: "claude-opus-5".to_string(),
        })
        .unwrap()
        .with_protocol(ProviderProtocol::AnthropicMessages);
        let cancel = CancellationToken::new();
        let mut spend = Tokens::default();
        let reply = send_prompted(
            &provider,
            &cancel,
            &base,
            &loaded,
            "Summarize",
            None,
            "session",
            "affinity",
            None,
            &mut spend,
            &None,
        )
        .await
        .unwrap();
        assert!(reply.contains("## Objective"), "{reply}");
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(
            requests[0]["thinking"],
            json!({"type": "enabled", "budget_tokens": 2048})
        );
        assert_eq!(
            requests[0]["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert!(
            requests[0]["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|message| {
                    message["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block["cache_control"] == json!({"type": "ephemeral", "ttl": "1h"})
                        })
                    })
                })),
            "{}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn idle_compaction_writes_at_window_and_cold_resume_applies_summary() {
        let _flags = set_idle_flag_for_test(true);
        let (_dir, store, session_id, loaded, seen, provider) = idle_fixture(210_000).await;
        let cancel = CancellationToken::new();
        let started = now_ms() - 27 * 60_000 + 700;
        precompute(
            loaded.clone(),
            Preparation {
                estimate: None,
                idle: Some(IdleRequest {
                    started,
                    ttl: Some("30m".to_string()),
                }),
            },
            provider,
            cancel.clone(),
            &session_id,
            "",
            Some(store.clone()),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "timer must wait for the idle window"
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
        while seen.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(seen.lock().unwrap().len(), 1, "timer started one summary");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
        loop {
            let ready = {
                let map = precomputed_map().lock().unwrap();
                map.get(&session_id)
                    .and_then(|held| held.outcome.lock().unwrap().clone())
                    .is_some()
            };
            if ready || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        {
            let mut map = precomputed_map().lock().unwrap();
            let held = map.get_mut(&session_id).expect("held summary");
            assert!(matches!(held.outcome.lock().unwrap().as_ref(), Some(Ok(_))));
            held.idle.as_mut().unwrap().expires = now_ms() - 1;
        }
        let resumed = resume(&loaded, &cancel, &session_id, Some(&store))
            .await
            .expect("idle summary applied on cold resume");
        assert!(resumed.data.text.contains("manual summary"));
        assert!(resumed.data.keep_id.is_some());
        assert!(resumed.spent.total() > 0);
        assert!(
            resume(&loaded, &cancel, &session_id, Some(&store))
                .await
                .is_none(),
            "held summary is consumed once"
        );
        precomputed_map().lock().unwrap().remove(&session_id);
        cancel_idle_timer(&session_id);
    }

    #[tokio::test]
    async fn idle_compaction_cancels_the_pending_timer_on_activity() {
        let _flags = set_idle_flag_for_test(true);
        let (_dir, store, session_id, loaded, seen, provider) = idle_fixture(210_000).await;
        let cancel = CancellationToken::new();
        let started = now_ms() - 27 * 60_000 + 500;
        precompute(
            loaded.clone(),
            Preparation {
                estimate: None,
                idle: Some(IdleRequest {
                    started,
                    ttl: Some("30m".to_string()),
                }),
            },
            provider,
            cancel.clone(),
            &session_id,
            "",
            Some(store.clone()),
        )
        .await;
        assert!(
            resume(&loaded, &cancel, &session_id, Some(&store))
                .await
                .is_none()
        );
        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "activity before the window cancels the timer"
        );
        precomputed_map().lock().unwrap().remove(&session_id);
        cancel_idle_timer(&session_id);
    }

    #[tokio::test]
    async fn idle_compaction_respects_threshold_flag_ttl_and_outstanding_work() {
        let _flags = set_idle_flag_for_test(true);
        let (dir, store, session_id, loaded, _seen, _provider) = idle_fixture(210_000).await;

        // Unknown lifetime times inactivity from now, not the step start.
        let now = now_ms();
        let window = idle_window(
            &loaded,
            &IdleRequest {
                started: now - 60 * 60_000,
                ttl: None,
            },
            Some(&store),
            &session_id,
        )
        .await
        .expect("unknown lifetime still arms a window");
        assert!(window.start > now + 53 * 60_000, "{}", window.start);
        assert!(window.expires > now + 59 * 60_000, "{}", window.expires);

        // Five-minute reported/configured cache lifetimes do not arm idle compaction.
        assert!(
            idle_window(
                &loaded,
                &IdleRequest {
                    started: now,
                    ttl: Some("5m".to_string()),
                },
                Some(&store),
                &session_id,
            )
            .await
            .is_none()
        );
        let short = idle_loaded(loaded.entries.clone(), Some("5m"));
        assert!(
            idle_window(
                &short,
                &IdleRequest {
                    started: now,
                    ttl: None,
                },
                Some(&store),
                &session_id,
            )
            .await
            .is_none()
        );

        // Prompts below 200k input tokens are skipped.
        let (_dir2, store2, session_id2, small, _seen2, _provider2) = idle_fixture(199_999).await;
        assert!(
            idle_anchor(&small, Some(&store2), &session_id2)
                .await
                .is_none()
        );

        // Descendant background work blocks the idle anchor (and timer).
        assert!(
            idle_anchor(&loaded, Some(&store), &session_id)
                .await
                .is_some()
        );
        let child = store
            .create_child_chat(
                "ws-harness",
                &dir.path().to_string_lossy(),
                "Child",
                "mock",
                &session_id,
            )
            .await
            .unwrap();
        let child_id = child["id"].as_str().unwrap().to_string();
        stark_tools::job_registry::JobRegistry::for_root(dir.path().to_path_buf()).register(
            stark_tools::job_registry::JobInfo::new(
                "job-idle-child",
                stark_tools::job_registry::JobKind::Shell,
                &child_id,
            ),
        );
        assert!(
            idle_anchor(&loaded, Some(&store), &session_id)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn idle_compaction_requires_the_experimental_flag() {
        let _flags = set_idle_flag_for_test(false);
        let (_dir, store, session_id, loaded, _seen, _provider) = idle_fixture(210_000).await;
        assert!(
            idle_anchor(&loaded, Some(&store), &session_id)
                .await
                .is_none()
        );
    }
    #[test]
    fn recent_user_entries_counts_media_and_drops_whole_messages() {
        let long = "x".repeat(63_000 * 4);
        let mut newest = user_entry(1, &long);
        if let EntryKind::User { images, .. } = &mut newest.kind {
            images.push(stark_providers::ImagePart::new(
                "data:image/png;base64,aGVsbG8=",
                "",
            ));
        }
        assert!(recent_user_entries(&[user_entry(0, "old"), newest.clone()], 64_000).is_empty());
        let mut short = newest.clone();
        if let EntryKind::User { text, .. } = &mut short.kind {
            *text = "new".to_string();
        }
        let retained = recent_user_entries(&[user_entry(0, &long), short], 64_000);
        assert_eq!(retained.len(), 1);
        assert!(matches!(
            &retained[0].kind,
            EntryKind::User { text, .. } if text == "new"
        ));
    }

    #[tokio::test]
    async fn native_compaction_trigger_installs_checkpoint_window() {
        use axum::routing::post;
        use axum::{Json, Router};

        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = bodies.clone();
        let app = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(body);
                    (
                        [("content-type", "text/event-stream")],
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"type\":\"compaction\",\"id\":\"cmp_1\",\"encrypted_content\":\"opaque\"}],\"usage\":{\"input_tokens\":20,\"output_tokens\":4,\"total_tokens\":24}}}\n\n",
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = Provider::new(stark_providers::ProviderConfig {
            mode: "openai".to_string(),
            base_url: format!("http://{address}/v1"),
            api_key: "test".to_string(),
            model: "m1".to_string(),
        })
        .unwrap()
        .with_protocol(stark_providers::ProviderProtocol::OpenAiResponses);
        let entries = vec![
            user_entry(0, "First real user request"),
            Entry {
                id: "m1".to_string(),
                seq: 1,
                time_ms: 0,
                origin: None,
                kind: EntryKind::Synthetic {
                    text: "Synthetic context".to_string(),
                    description: String::new(),
                    paths: Vec::new(),
                    metadata: Some(json!({"source": "shell"})),
                },
            },
            user_entry(2, "Second real user request"),
        ];
        let mut loaded = loaded_with(entries, 200_000);
        loaded.model.native = true;
        let mut spend = Tokens::default();
        let cancel = CancellationToken::new();
        let data = compact_natively(
            &loaded,
            170_000.0,
            15_000,
            &provider,
            &cancel,
            &CompactCall {
                session_id: "chat".to_string(),
                affinity: "chat".to_string(),
                started: None,
                store: None,
            },
            &mut spend,
        )
        .await
        .unwrap();
        assert_eq!(data.text, "");
        assert!(data.keep_id.is_none());
        let window = data.native.unwrap();
        let messages = window["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        let user_texts: Vec<&str> = messages
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"][0]["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            user_texts,
            vec!["First real user request", "Second real user request"]
        );
        assert!(!window.to_string().contains("Synthetic context"));
        let last = messages.last().unwrap();
        assert_eq!(last["role"], "assistant");
        assert_eq!(last["content"][0]["type"], "compaction");
        assert_eq!(last["content"][0]["provider"], "openai");
        assert_eq!(last["content"][0]["id"], "cmp_1");
        assert_eq!(last["content"][0]["encrypted"], "opaque");
        assert_eq!(spend.input, 20);
        assert_eq!(spend.output, 4);

        let body = &bodies.lock().unwrap()[0];
        assert_eq!(
            body["input"].as_array().unwrap().last().unwrap(),
            &json!({"type": "compaction_trigger"})
        );
        assert_eq!(body["model"], json!("m1"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["store"], json!(false));

        // The installed window replays as the two retained users plus the
        // encrypted assistant checkpoint.
        let compaction = Entry {
            id: "m3".to_string(),
            seq: 3,
            time_ms: 0,
            origin: None,
            kind: EntryKind::Compaction(crate::history::CompactionEntry {
                status: "completed".to_string(),
                reason: "manual".to_string(),
                summary: String::new(),
                keep_id: None,
                recent: None,
                model: Some(ModelRef {
                    provider_id: "stark-rs".to_string(),
                    id: "m1".to_string(),
                    variant: None,
                }),
                tokens: None,
                error: None,
                subagents: Vec::new(),
                background: Vec::new(),
                native: Some(window),
            }),
        };
        let replayed = crate::history::to_llm_messages(std::slice::from_ref(&compaction));
        assert_eq!(replayed.len(), 3);
        assert_eq!(
            replayed[0].content.as_deref(),
            Some("First real user request")
        );
        assert_eq!(
            replayed[1].content.as_deref(),
            Some("Second real user request")
        );
        let checkpoint = replayed[2].compaction.as_ref().unwrap();
        assert_eq!(checkpoint.provider, "openai");
        assert_eq!(checkpoint.id.as_deref(), Some("cmp_1"));
        assert_eq!(checkpoint.encrypted.as_deref(), Some("opaque"));
    }

    #[tokio::test]
    async fn native_compaction_endpoint_installs_replacement_window() {
        use axum::routing::post;
        use axum::{Json, Router};

        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = bodies.clone();
        let app = Router::new().route(
            "/v1/responses/compact",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(body);
                    Json(json!({
                        "id": "compact_endpoint",
                        "object": "response.compaction",
                        "output": [
                            {
                                "type": "message",
                                "role": "user",
                                "content": [{"type": "input_text", "text": "endpoint retained"}],
                            },
                            {"type": "compaction", "id": "cmp_2", "encrypted_content": "enc2"},
                        ],
                        "usage": {"input_tokens": 10, "output_tokens": 3, "total_tokens": 13},
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = Provider::new(stark_providers::ProviderConfig {
            mode: "xai".to_string(),
            base_url: format!("http://{address}/v1"),
            api_key: "test".to_string(),
            model: "m1".to_string(),
        })
        .unwrap()
        .with_protocol(stark_providers::ProviderProtocol::OpenAiResponses);
        assert!(!provider.supports_compaction_trigger());
        assert!(provider.supports_compaction_endpoint());
        let mut loaded = loaded_with(vec![user_entry(0, "Original user")], 200_000);
        loaded.model.native = true;
        loaded.model.provider_id = "xai".to_string();
        let mut spend = Tokens::default();
        let cancel = CancellationToken::new();
        let data = compact_natively(
            &loaded,
            170_000.0,
            15_000,
            &provider,
            &cancel,
            &CompactCall {
                session_id: "chat".to_string(),
                affinity: "chat".to_string(),
                started: None,
                store: None,
            },
            &mut spend,
        )
        .await
        .unwrap();
        assert_eq!(data.text, "");
        let window = data.native.unwrap();
        let messages = window["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][0]["text"], "endpoint retained");
        assert_eq!(messages[1]["content"][0]["provider"], "xai");
        assert_eq!(messages[1]["content"][0]["id"], "cmp_2");
        assert_eq!(messages[1]["content"][0]["encrypted"], "enc2");
        assert_eq!(spend.input, 10);
        assert_eq!(spend.output, 3);
        let body = &bodies.lock().unwrap()[0];
        assert!(body.get("stream").is_none());
        assert!(body.get("store").is_none());
    }
}
