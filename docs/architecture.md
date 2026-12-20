# Stark architecture

Current-state reference for the shipped system. The code is the source of
truth; this page explains the component boundaries and how they connect.

## System shape

Stark is two Rust programs and one shared HTTP contract:

- **Rune UI** (`desktop-rune`) — native desktop app and wasm browser app.
- **Stark server** (`backend-rs`) — agent runtime, tools, persistence, API.
- **Shared protocol** (`shared/stark-protocol`) — wire types, ids, cursors,
  the pure run-recovery machine and the typed canvas document.
- **Transport** — JSON + SSE over `http://127.0.0.1:8124` by default.

There is no legacy web client, desktop wrapper, non-Rust backend, or
server-rendered SPA. The backend is API-only. The Rune wasm build is served
independently by its own static host or dev proxy.

## Rune client

Core UI behavior is byte-identical from the vendored
`vendor/opencode/packages/desktop` tree (see `vendor/VENDOR.md`): the chat transcript path-depends on the canonical
`session-view`/`opencode-kit`/`opencode-ui` crates in the pinned submodule
and is fed by a Stark bridge + timeline host, never a reimplementation.
Backend behavior and protocol
(run lifecycle, stream/SSE, tool calling, shell/PTY, memory/context, codemode)
follow the same vendored `vendor/opencode` tree byte-identical. Stark-owned
concepts are only: modular multi-level agents, island/live mode, cloud, and
group projects — described below and in their own docs. Tools, skills, and
MCP dispatch follow upstream; Stark adds only allowlists/policy around them.

| Crate | Responsibility |
|---|---|
| `stark-rune-app` | Shell, canvas, transcript, composer, settings, agents, cloud, group projects, voice |
| `stark-rune-web` | wasm entry point; mounts the same app |
| `stark-kit` | Pure models: markdown, transcript math, edge paths, shared data types |
| `stark-theme` | Design tokens and shared theme values |
| `stark-launcher` | Stable supervisor: versioned installs, server lifecycle, updates, rollback |

The UI is a single page. One app-drawn titlebar holds the navigation controls,
the open-session tabs and the new-session action. Below it, an icon rail, side
panel, canvas map and transcript surface stay mounted; panels swap content
instead of routing. On Windows Rune replaces the native caption with this 44pt
`.window_drag()` band and draws the minimize/maximize/close buttons over its
trailing edge; `Cx::chrome_insets` reserves that area and `Cx::caption_color`
keeps the symbols readable on the dark fill. Canvas cards are small chat
surfaces with their own drafts and sends. Overlays mount at the shell or modal
root so they escape clipping. Every view enables `Cx::press_on_return`, so
Return activates the focused control beside Rune's native Space; the app builds
with AccessKit enabled, exposing the shell’s roles and virtual transcript
positions to UIA, NSAccessibility and AT-SPI. The running-card ring is a
per-element WGSL shader fed by `u_rune.time`; the voice orbit is an animated SVG
icon sampled at display rate.

### Desktop presence

The native app is also a background desktop surface:

- **Stark Island** (`island.rs`) is a Rune overlay at the top-center of the
  primary display. It is transparent, topmost and skipped from the taskbar;
  only the notch itself is an input region, so the rest of its 620×560 window
  is click-through. The island exists only in live mode, and arming alone
  raises it: the prompt-dock mic warms the speech models and shows the idle
  island (104×24 mark + status dot, white hairline, no glow), while only the
  island's mic — or `Ctrl+Space` while armed — starts capture.
  Hover opens the **Overview / Work** shell on the active thread. Overview is
  the default and replaces the old status line with a two-seat mode rail:
  - **Overview** is a glanceable dashboard: running agents and their current
    activity, active run time, items waiting on the user, and the last three
    finished/stopped/failed runs. The top-right chevron opens Work and the
    adjacent close button collapses the island. There is no live status strip
    and no count in the rail.
  - **Work** is the activity shelf: running chats, active group projects and
    cloud runs, three rows at a time with the rest scrolling. The top-right
    add control fans into Chat / Group / Cloud; each offers a new item or picks
    an existing one. Choosing a chat opens one pinned in-overlay chat at a time
    (no tab strip), backed by the same markdown renderer as the main
    transcript. The chat surface captures the whole overlay so a click can
    never leak through.
  The chat prompt dock is one inline row: text field, Live split control and
  send. The Live control's left side starts/stops capture; its chevron opens
  the anchored settings menu. Per-chat settings are **Dictate** (STT turns
  speech into an editable draft), **Live** (STT auto-sends and the final reply
  is spoken through the backend TTS), **Off**, and an independent **Share
  screen** toggle. The screen worker captures the selected display, uploads
  frames to `/api/vision/frame`, and attaches the latest frame to the next
  turn. Only one chat can be live at a time; leaving the chat ends capture,
  speech and screen sharing. Live chats opt into keyboard activation
  (`OverlayHandle::set_activatable`) so the dock can take keys; the window
  style alone never steals focus. A fresh hover starts on Overview again.
  Turning the dock off disarms every bus, releases the models and hides the
  island. A hidden island releases its GPU surface after 20s.
- **Background lifetime** (`presence.rs`, `shell.rs`) uses `keep_running`:
  closing the main window hides it and stops capture but keeps live mode
  armed — agents, the tray and the idle island stay alive. `--background`
  starts windowless (tray only) and
  the launcher forwards `STARK_BACKGROUND` across update restarts.
- **Speech models are live-mode owned.** The backend loads Parakeet Unified
  English (0.6B Q8_0) and Silero VAD v6.2 lazily on first live use
  (`session.start`, file transcription) and `POST /api/voice/release_asr`
  drops both; TTS warms when the first bus arms or a chat selects Live
  (`POST /api/voice/warm_tts`) and releases only once no bus is armed, no chat
  is live and no reply is speaking (`POST /api/voice/release_tts`). The app
  captures PCM only; there is no on-device STT engine. Each completed turn
  passes Hex's 30 ms level gate and then Silero before Parakeet sees it, so a
  click, a fan or a noise-only turn never reaches the model; the client clears
  that turn's interim bubble and keeps capturing. The app sends its saved
  vocabulary (terms plus "sounds like" spellings and the Off/Light/Normal/
  Strong boost) with `session.start`; Parakeet's `ParakeetVocabularyOptions`
  rescores the decode and its exact-spelling pass fixes listed mishearings.
  Stopping capture drops back to armed-idle. An idle, disarmed app holds no
  STT memory; the ~500 MB UI baseline is the Rune/GPU/fonts working set, not
  speech. One dictation is one session: Parakeet turns split at a pause or
  the 30 s turn cap, the server joins their transcripts, and `session.final`
  arrives after `session.stop`. The app keeps capturing across `turn_final`
  previews and commits the whole dictation once, so a pause no longer drops
  the rest of the thought.
- **Tray** (`tray.rs`) owns a native status icon and menu: Open Stark, Listen,
  Show/Hide island, Auto-send voice, Start with Windows and Quit. A second
  launch signals the running UI through `Local\StarkRuneOpen` instead of
  showing an "already running" dialog.
- **Shortcuts** are OS-global: `Ctrl+Space` arms live mode, then toggles
  listening while armed, and `Ctrl+Alt+S`
  opens Stark. Voice finals either stage a reviewable composer draft or send
  immediately, depending on the local **Auto-send voice** preference.
- **Preferences** (`prefs.rs`) live in `.deep_agents/desktop.json`: island
  visibility, auto-send, capture exclusion, Start with Windows, the shared
  Parakeet vocabulary (one term per line, optional `|` sounds-like spellings)
  with its boost, follow-up behavior, display language, pinch to zoom,
  spellcheck, reduce-motion mode and smooth-timeline preference. Settings ›
  Preferences renders the local General and Appearance rows and applies the
  language locale, root magnify/spellcheck wiring, system/on/off reduced-motion
  policy and renderer-aware smooth timeline state (timeline hosts publish frame
  reduce motion and the window render tier to session-view animations). The file
  is local and is not part of chat exports.
- The browser build keeps the in-page voice dialog; native-only overlays, tray
  and global shortcuts are compiled out on wasm.

State is plain Rust. Host traits (`TranscriptHost`, `CanvasHost`,
`ProjectsHost`, `SettingsHost`, and related traits) let shared views resolve the
active thread or panel without borrowing the whole app. Handlers capture stable
IDs or keys, never row indices.

### Group projects

Group projects are independent SQLite databases under
`.deep_agents/groups/<id>/.gp/state.db`. The database is metadata only; agents
execute in the project's explicit **work folder**. A project owns member slots
(one row per unit), a current cycle, milestones/items, a schedule/repeat anchor,
planner state, per-run usage, and a durable message/event log. The runner is
capacity-aware (per-slot and `max_parallel`), retries failed items, blocks the
project when retries are exhausted, and creates a fresh plan copy for each
repeat cycle while keeping prior cycles visible. Owner/team messages are leased
to the worker and acknowledged with the item result, so a failed attempt does
not lose them.

### Run transport

1. `POST /api/chats/{chat_id}/run` starts a run and returns
   `{accepted, chat_id, run_id, after_seq}`. The body carries a stable
   `command_id` and may carry an `id` (the prompt/message id) and a `delivery`
   (`steer`/`queue`). Retrying the same id and payload returns the original
   admission instead of starting a second run or writing a second user message.
   A prompt that arrives while the chat is busy is admitted to the durable
   inbox when it names a `delivery`, instead of returning `409`.
2. `GET /api/chats/{chat_id}/events` is the live feed. It starts with
   `server.connected` and ends with a terminal `done`.
3. `GET /api/chats/{chat_id}/log?after=&follow=1` is the durable replay log.
   Durable events carry `durable.seq`; replay ends with `log.synced`.
4. `POST /api/steer` and `POST /api/followup` write a durable inbox row first,
   then attach it to the live run. If nothing is running, the inbox loop starts
   a run from it.
5. `POST /api/abort` cancels the run.
6. `GET /api/state?chat_id=` returns live `AppState`.
7. `GET /api/runs/active?chat_id=` is the source of truth after a feed closes.
8. `GET /api/chats/{chat_id}/inbox` lists queued prompts/notices;
   `DELETE /api/chats/{chat_id}/inbox/{id}` cancels one; and
   `GET /api/chats/{chat_id}/messages/{id}` is the delivery receipt.

A live `done` is terminal. EOF is not success: the client checks the active-run
endpoint, rebuilds completed items from `/log` when still active, then resumes
`/events`. Live `evt_...` ids are never used as cursors; only `durable.seq` is.

The shared protocol fixes the recovery order:

```text
after_seq floor
  -> server.connected watermark
  -> durable catch-up (exclusive cursor)
  -> buffered live handoff (deduped by durable seq)
  -> terminal reconciliation (/api/state when no terminal frame arrived)
```

`stark_protocol::RunRecoveryMachine` is the executable version of that order.
Admission registers the live receiver before returning `202`, and a retried
`command_id` replays the original admission from the durable ledger
(`.deep_agents/command_ledger.json`). The ledger is written before the `202`;
a failed write refuses the run. It is bounded to 256 records. A command stays
`pending` until its run future exists. Startup recovery admits it when the
checkpoint manifest is present; if a queued `chat_inbox` row carries the
command it is resumed by the inbox loop; only a pending command with neither
becomes `abandoned`.

### Session inbox

`chat_inbox` in `chats.db` is the durable unit for every prompt that is not an
agent-mailbox message. A row has `id`, `chat_id`, `kind` (`prompt`/`notice`),
`delivery` (`steer`/`queue`), `status` (`queued`/`delivering`/`delivered`/`cancelled`), body, metadata, `command_id` and `run_id`.

The row id becomes the user message id. Delivery inserts the message and marks
the row delivered in one transaction, so a crash cannot write a prompt twice
or lose it. A steer is taken at the next model step; a queue item is taken at
the turn end. A notice (`[GROUP RESULT]`, Code Mode restart, canvas wake) is marked
delivered without adding a chat message, matching the existing hidden
wake prompts. `inbox_loop` starts a run for any chat with a queued row and no
live run; a full run cap or a restart only delays it.

Events: `inbox.enqueued` when a live run takes a row, `inbox.delivered` when
the prompt becomes a message, and `inbox.cancelled` from the delete route.
The inbox list and the message-by-id route are the client's receipt check.
Delivered/cancelled rows are pruned after 30 days; the message is the record.

## Backend crates

| Crate | Responsibility |
|---|---|
| `stark-server` | Axum routes, SSE, pairing, composition root |
| `stark-orchestration` | Admission, live-run registry, terminal supervisor, durable command ledger |
| `stark-core` | Agent loop, delegation, compaction, rollout traces, workspaces |
| `stark-providers` | OpenAI Chat, OpenAI Responses, Anthropic Messages, Gemini and Bedrock Converse protocols, streaming, retries, tool-call deltas |
| `stark-tools` | Tool dispatch, inventory, skills, MCP, search, browser, retention |
| `stark-store` | SQLite, JSONL sessions, rollout logs, snapshots, backups |
| `stark-policy` | Approval policy and command rules |
| `stark-sandbox` | Process containment, secrets, network policy |
| `stark-contract` | Tool-spec schema and compatibility re-exports of the shared wire types |
| `stark-voice` | Native STT/TTS and voice capture |

`stark-contract` depends on `shared/stark-protocol`; the dependency is
one-way and guardrail-tested. Backend crates never depend on `desktop-rune`,
`stark-rune-*`, `stark-theme`, `stark-kit` or Rune.

The server owns one harness root. It fails closed when `STARK_HARNESS_ROOT` is
unset. Provider routing and per-agent configuration live under
`<harness>/.deep_agents/config/`. Keys come from the active entry in
`<harness>/.deep_agents/secrets/provider_keys.json`, falling back to the
provider's `key_env` variables in `<harness>/.env`.

A provider entry's `kind` selects its wire protocol: `openai-compatible`
(default), `openai-chat`, or `chat-completions` speak OpenAI Chat Completions;
`anthropic` speaks the native Anthropic Messages transport (`x-api-key`,
`anthropic-version`, `?beta=true` + interleaved-thinking beta); and
`anthropic-compatible`, `anthropic-messages`, or `messages` speak plain
HTTP+SSE Anthropic Messages; `openai-responses` (or `responses`) speaks the
OpenAI Responses API at `/responses`. Anthropic lowering follows upstream request
shapes (system blocks, tool_use/tool_result lowering, media blocks with
declared MIME, remote image/PDF URLs, inline/URL videos, and native media
options such as `file_id`, `title`, `context`, `citations` and
`transformations`, adaptive
thinking for Claude 4.6+ effort models, explicit budgeted thinking for Claude
3.7/4.x models and native `thinking` options with budget fitting to half
`max_tokens`, block-binding defaults for Claude 5.1+, and `output_config`
effort; default `max_tokens` 32000). Model and selected-variant `settings`
from `providers.json` resolve to each request's `native` provider options
across the main run loop, title generation, compaction summaries, generate
helpers, Code Mode `llm()`, warming pings, group planning, and session
summarize, while model-level `settings.cache.ttl` flows as the request cache
TTL across the same flows. Anthropic decodes its typed options (`thinking`,
`effort`, `output_config`, `contextManagement`,
cache/metadata/container/service-tier/speed/geo) plus generation options and
`toolChoice` (`top_p`, `top_k`, `stop_sequences`, mode/tool choice with
`disable_parallel_tool_use`) from model native settings, and passes unknown
native keys through at the top level as upstream `withNative` does. Its request cache
policy defaults to upstream `"auto"`: Anthropic `cache_control` markers are
allocated in tools -> system -> messages order (last tool, system boundaries,
conversation tail), and Bedrock emits positional `cachePoint` markers for
cache-capable Claude model ids; both cap at four breakpoints and carry the
request TTL resolved from model `settings.cache.ttl` (variants cannot change
it). Explicit per-part cache hints and mid-conversation tool updates remain
unrepresented. Hosted server tools round-trip inline in assistant messages
(`server_tool_use`, typed `web_search_tool_result` / `code_execution_tool_result`
/ `web_fetch_tool_result` blocks with their native `{blockType, result}`
payload, provider-executed markers, and terminal `provider.invalid-output`
malformed-input errors), are never dispatched locally by the core loop, and
persist inside rollout
function-call records for replay; in-band compaction blocks replay only to
their originating provider with the `compact-2026-01-12` beta. Its stream
parser maps text/thinking/tool deltas, server-tool results, compaction
checkpoints, merged usage (including summed iteration totals and answering
`contextTokens`), signatures/redacted thinking, error frames, and stop
reasons into Stark's canonical provider events. Responses
lowering uses developer messages for system text,
assistant/function_call/custom_tool_call items and
function_call_output/custom_tool_call_output results, `strict:false` function
tools, shared freeform/custom tool parsing, stateless (`store:false`)
`reasoning.encrypted_content` replay, effort/verbosity options, request-level
prompt-cache TTL options (`prompt_cache_options` / `prompt_cache_retention`),
affinity-based `prompt_cache_key`, and native Responses provider options
(store/include, metadata/safety/stream options, top-logprobs, truncation,
service-tier, reasoning mode/context/summary, allowed-tools choice, context
management and persistent-reasoning body shape), request generation options
(`top_p`, `presence_penalty`, `frequency_penalty`) and `toolChoice` from model
native settings, provider-executed hosted tool items (web search, file search,
code interpreter, MCP, computer use, image generation and hosted clock helpers,
route-scoped to OpenAI Responses or xAI Responses with metadata-key and schema
validation on replay) with native item replay or portable content fallback,
upstream media lowering
(`input_image`, `input_file`/`file_url`, `input_audio` including PCM format,
`input_video`, declared MIME/raw-base64 decoding, filename defaults and native
`detail` metadata, plus xAI video file lowering), generated assistant media
replay as portable image input, assistant message item ids and strict
`phase` metadata (`commentary`/`final_answer`/null) carried through text
start/end events and `text_native` replay, and maps `response.*` item and
tool-argument deltas, merged usage, errors and completed/incomplete stop
reasons into the same canonical events. Native compaction resolves from
provider/model/variant `settings.compaction.type = "native"` (native uses the
session model and skips the compaction-agent summary override): OpenAI/Azure/xAI
Responses call `POST /responses/compact` with the compact body contract
(developer system echo dropped, replacement messages and reasoning/media
metadata decoded, encrypted checkpoint parts replayed), while only OpenAI
Responses also uses streamed `compaction_trigger` checkpoints (one encrypted
checkpoint, response-id validation, retained recent user/automation messages
from local history). The installed window persists as `{messages: [...]}` in
the compaction record and replays on the producing provider/model; in-band
compaction parts (`id`/`encrypted` for Responses, `text` for Anthropic) persist
through rollout history, session content blocks and provider replay. Reasoning
parts persist their flat provider-native replay state in rollouts and history
and are replayed only for the producing provider/model/route (upstream
`canReplay`); OpenAI Chat replays readable reasoning as `reasoning_content`
and applies native Chat options (custom reasoning effort strings, verbosity,
service tier, parallel tool calls only with active tools, metadata, safety
identifier, and `store` only on OpenAI/Azure hosts), media lowering
(`input_audio` with base64 payload and format name, inline PDF `file` parts,
image/video URLs, and unsupported-type rejection), generation options
(`top_p`, penalties, `seed`, `stop`) and `toolChoice` (only with active tools),
request cache TTL as
`prompt_cache_options`/`prompt_cache_retention` on routes without explicit
markers, affinity `prompt_cache_key` on affinity-capable provider routes, and
gateway inline `cache_control` markers (DigitalOcean, OpenRouter/Vercel
Anthropic aliases, and Qwen system/message targets without tool markers).
`gemini` (or `google`) speaks Google's `:streamGenerateContent?alt=sse` API with
`x-goog-api-key`, `systemInstruction`, inline media with declared MIME,
remote HTTP(S) video and `gs://` `fileData` references, function declarations
and responses (including tool-result media nested in function-response parts
on Gemini 3 and hoisted legacy media turns on Gemini 2.5), Gemini effort
`thinkingConfig`, native generation options
(`cachedContent`, `safetySettings`, `serviceTier`, budget-fitted
`thinkingConfig`, `toolChoice` function-calling modes, standard generation
options `maxTokens`/`topP`/`topK`/penalties/`seed`/`stop`, unknown
`generationConfig` pass-through), inline media output events and generated
assistant media replay with `thoughtSignature`, continuation-token
request chaining with continued-usage aggregation, and cumulative
`usageMetadata`; its stream parser maps thought/text/function-call parts
(including per-part `thoughtSignature` metadata) and finish reasons into the
same provider events.
Gemini replay restores `thoughtSignature` on reasoning, visible-text and
function-call parts scoped to the producing provider/model/route, and applies
upstream's `skip_thought_signature_validator` sentinel to unsigned Gemini 3
function calls while leaving unsigned siblings after a signed parallel call
unmarked. `amazon-bedrock` (or `bedrock`) speaks Bedrock Converse at
`/model/{modelId}/converse-stream` with bearer-token or SigV4 auth, binary AWS
event-stream framing (length/CRC validation and split frames), system/message
lowering, inline media/documents, S3 audio/video media references, tool
replay normalization, adaptive and budgeted
Claude thinking with block-binding beta fields, and reasoning
signature/redacted replay. Bedrock auth mode, region and static credentials
resolve from model native settings (`auth`, `region`, `profile`,
`credentials`) with bearer/credential-chain fallback from
`AWS_BEARER_TOKEN_BEDROCK`, `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`/
`AWS_SESSION_TOKEN`, `AWS_REGION`/`AWS_DEFAULT_REGION`, the shared
credentials/config files, web-identity STS tokens, `credential_process`,
source-profile/credential-source role assumption, the SSO token cache,
container credentials and EC2 instance metadata; base URL `${AWS_REGION}`
placeholders and the default regional endpoint resolve from the same region.
Automatic `cachePoint`
markers follow the model-id capability policy with optional TTL. Generation
options and `toolChoice` lower from model native settings (`topP` and
`stopSequences` in `inferenceConfig`, `top_k` in
`additionalModelRequestFields`, and Converse `toolConfig.toolChoice` with
`none` omitting the choice while keeping tools). Explicit cache
hints/declared target opt-ins remain unrepresented.
Unknown kinds are reported as config issues and fall back to OpenAI Chat.
Failed provider responses honor an explicit `x-should-retry` header over the
status-based retry class (and return the first failure without internal retry
when it says false). Provider usage preserves separate cache-read and
cache-write input tokens; session accounting treats a provider-reported cost
(including zero) as authoritative, otherwise prices the billed token breakdown
from model `cost` entries (single or context-tiered arrays) or `STARK_PRICING_*`
overrides, and stores context-sized tokens scaled to Anthropic's answering
`contextTokens` for step, title and generate usage records (compaction reuses
the same context-sized breakdown).

`ImagePart` carries an optional declared `mime_type` (persisted in history,
rollout and run-image payloads) that overrides a data URL's prefix and types
remote references; core externalization records it in media blocks.

The desktop provider panel manages those saved keys through local-only
`/api/provider/keys*` routes and reads OpenCode Go allowance from the official
`{base_url}/usage` endpoint. The secrets directory is deliberately outside the
portable backup set. The active key applies on the next run; no server restart
is needed.

## Agent components

### Tools

`stark-tools/src/inventory.rs` is the source of truth for built-in tool
metadata. `backend-rs/specs/tool-specs.json` is the frozen internal
contract; `stark-contract::model_tool` projects it to upstream effective
names, schemas, and model-dependent visibility for direct calls and the Code
Mode catalog. Tools are grouped into scopes such as `developer`, `general`,
`house`, `dfd`, `orchestrator`, `devops`, `explore`, and `ui`.

Dispatch passes through the policy and plan guards, the question broker, the
process manager, and MCP routing. Tool output is bounded before it reaches the
model.

The developer, general, house, dfd, and ui scopes' internal `spawn_agent`
contract key projects to upstream's `subagent` tool (matching each scope's
`can_spawn` cap; orchestrator/devops/explore do not expose it): upstream
schema/description plus the sorted
"Available subagents" description hook. `subagent` calls validate depth,
agent mode, permissions, and `providerID/modelID[#variant]` chat-model refs,
create or continue a durable child record, return upstream's running
background handle, and steer follow-ups into a live child's inbox/run loop.
Child completion reports through upstream `SubagentCompletion` as a synthetic
parent inbox notice (`<background-result kind="subagent" sessionID=...
state=... description=...>` with `{source:"subagent", childID, agent, state}`
metadata): a completed child with running owned background work lists those
items under `Background work still running:` and uses model-text
`state="running"` while metadata keeps the completed status (suppressed when
`subagent_join` is enabled), while legacy `spawn_agent`/Codex multi-agent
children keep their `[AGENT RESULT]` mailbox rows.

### Agent registry

`stark-core/src/agent_registry.rs` is the runtime source of truth. It merges
the eight compiled `AgentSpec` seeds with custom records from
`.deep_agents/config/agents/*.json` into one `EffectiveAgent` shape used by the
picker, run selection, prompts, tools, access, delegation, schedules, and
groups.

- Built-ins are immutable seeds with compiled access, prompt-profile,
  delegation, and tool caps. A config file can narrow but never widen them.
- Custom agents have a closed tool list. Missing `tools` is an error; an
  explicit `[]` is a talk-only agent. Omitted `skills`/`mcp` means none for
  custom agents, not all. The per-agent skill allowlist is enforced both in
  the prompt catalog and at the `skill` dispatch gate.
- Invalid definitions are quarantined and reported; they are never partially
  applied.
- Aliases resolve at read time and are never listed. `coder` remains an alias
  for `developer`.
- Every run snapshots its runtime record. A chat stores its resolved
  `agent_key`; deleting that custom agent makes the next run fail explicitly
  instead of silently falling back to a more privileged built-in.
- Custom agents can opt into base Code Mode with `code_mode: "hybrid"` plus
  `execute` in their closed tool list. `execute` is the capability marker;
  custom `only`/`full_codemode` are rejected and stay built-in Developer
  features. Built-in Code Mode defaults are unchanged.
- Custom routing is opt-in and only used when no explicit agent/chat identity
  exists. A unique workspace-kind/path/repo match wins; ambiguous matches fall
  back to the built-in heuristic with a warning. Paths are normalized absolute
  globs: separators and Windows verbatim prefixes are canonicalized, matching
  is case-insensitive on Windows/macOS, and short/long Windows path forms are
  both tried. Invalid or relative rules are dropped with a warning at load
  instead of quarantining the agent. `routing.repos` matches a normalized
  `host/owner/repo` git remote; path and repo rules are ANDed when both exist.
- A workspace can be pinned to an agent explicitly through
  `PUT /api/workspaces/{id}/agent-binding`. Binding is never created
  automatically. Precedence is explicit run agent → chat `agentKey` →
  workspace binding → routing → built-in fallback.
- The registry is cached by `ConfigStore::revision()` (file mtimes/sizes), so
  the picker and a run see the same generation without parsing JSON on every
  request. Every effective agent carries a `definition_hash`; chats store the
  hash of their last run so a changed agent surfaces as `agent_changed`.
- Dispatch checks the effective ACL for every non-MCP tool. An unknown scope
  without an explicit ACL exposes nothing, not the full inventory.

The builder contract is enforced by
`backend-rs/specs/agent-def.schema.json` and the agent-builder handlers
in stark-server.

### Durable agents

`agent_messages` is the durable mailbox. A run leases up to 20 unconsumed
messages for two hours, builds its prompt, and `finish_with_ack` records the
terminal result and acknowledges the leased messages in one transaction. A
crash before that leaves the lease to expire, so the messages are recoverable
instead of lost. A follow-up delivered during the run still flips the agent
back to `queued`; a second supervisor cannot take a live lease.

A child result is delivered the same way: `notify_parent` writes the
`[AGENT RESULT]` row and queues the parent in one transaction. There is no
separate in-memory wake, so a result cannot be acknowledged before the parent
has accepted it. An interrupted agent with unconsumed mail is claimable on the
next tick, which lets delegation resume after a restart.

### Schedules

A due schedule is claimed by moving it to `queued`; startup puts every
`queued` row back to `scheduled`, so a crash cannot wedge an occurrence. The
dispatcher only advances `next_run_at` after admission returns a live run; a
full run cap releases the claim and retries on the next tick.

### Code Mode

The coding scope (`developer`) defaults to OpenCode's base Code Mode.
Core tools (`shell`, `read`, `apply_patch`, `edit`, `glob`, `grep`) stay on the
direct provider surface; the long-tail tools go into the `# Code Mode`
catalog and are called through `execute` alongside the direct-only tools
(`job`, `todowrite`, `skill`, `ask_user_question`, and delegation). Base
Code Mode exposes the `fetch` global only. `full_codemode` is opt-in and
defaults off, matching OpenCode release builds; enabling it pins the file and
shell tools into the catalog, hides `glob`/`grep`, adds the script
`timeout`/`background` inputs, and exposes `path` plus
Bun's `Bun.file`/`Bun.write`/`Bun.Glob`, exactly like OpenCode's full Code
Mode. `code_mode: "only"` is the execute-only full surface; `hybrid` is the
base surface; `off` removes `execute`.

`execute` runs the program in a Bun sidecar (`backend-rs/codemode-worker`,
Bun + `@opencode/codemode` on psychoscript) and is a dispatcher, not a
writer: nested calls cross back into Rust `dispatch` and pass through the same
plan, read-only, approval, MCP, cancellation, and output-bound gates as direct
calls. `fetch` and the Bun file APIs also cross back into Rust for
`webfetch`/`read`/`edit`/`external_directory` approval and plan/read-only
guards. MCP tools appear in programs under dotted paths (`github.get_issue`
for `mcp__github__get_issue`). A direct call to a catalog-only tool is
transparently repaired into an implicit one-call program and returns a
`<tool-repair>` note. With `full_codemode`, foreground `execute` blocks up to
`timeout` (default 2 minutes); slower scripts move to the background, return
`Script cm_... is still running; ...` with a job ID, and report through
`<background-result kind="codemode" ...>` follow-ups. OpenCode does not resume
Code Mode programs across a server restart: a running script becomes
`Interrupted by server restart.` and the server delivers that notice once at
boot. Its durable row is deleted only after the notice is queued, so a crash
before delivery produces it again instead of losing it. Workers are scoped per
chat (idle managers are reaped, and a process cap falls back to the
least-recently-used worker), so a synchronous program in one conversation
cannot block or kill another. Each `execute`
carries its own inventory key; the sidecar caches runtimes per inventory
(OpenCode's `WeakMap<Inventory, Runtime>` equivalent) instead of letting the
last `initialize` decide what a concurrent session sees. Because that sidecar
outlives sessions, it retains the four most recent inventories rather than an
unbounded set of language runtimes; this is transport-internal and never
model-visible. Production prefers a standalone `codemode-worker` binary built
with `bun build --compile`; Bun + source is the development fallback. The
server reports availability/runtime in `/api/health`. A delivered
background job is removed from memory and disk; no additional age or row cap
is applied. Like OpenCode, a script that stops yielding is not killed by the
two-minute foreground block; it only moves to the background. Stop is still
reliable: the host waits two seconds for the worker to acknowledge `cancel`,
then kills the Bun child (failing concurrent runs in that worker) and respawns
it lazily on the next call. Built-in
Developer config can set `code_mode` to `off`, `hybrid`, or `only`;
`off` restores the full direct surface and removes `execute`, while
`hybrid` keeps the base surface (core tools direct, long-tail through
`execute`, fetch only, no script timeout/background). Custom agents may opt
into `hybrid` by listing `execute`; their program catalog is built from the
same closed tool ACL.

The Code Mode catalog is an instruction source with OpenCode's split
delivery. The first observation is the chat's frozen epoch baseline: it is
rendered from the initial catalog, placed in the system prompt, and never
rewritten. A later `CodeModeInstructions.update`/`removed` delta is rendered
once and stored as a chronological system message, which the provider lowers
to OpenCode's XML-escaped `<system-update>` user text (merging into an
adjacent user message when one is last). The update precedes the user turn,
matching `InstructionState.prepare` before input promotion. A complete-to-partial
transition adds the `search` note; a removed tool/namespace gets OpenCode's
removal line; re-enabling after removal restates the full catalog as an update,
never as the baseline. A completed compaction advances the epoch like OpenCode's
`InstructionState.advanceEpoch`: the current catalog becomes the new baseline
and the in-memory system prompt is rebuilt for the next step, so updates that
fell out of history are not lost.

While a script runs, the worker publishes throttled `tool_progress` deltas
(at most one per 100 ms, with a trailing update) carrying the running
`toolCalls` rows and file diffs. The payload is OpenCode's `context.progress`
payload; only the transport differs (Stark has a dedicated delta, OpenCode
attaches the same data to the running tool call's state). The final result
carries the complete rows and diffs.

Every `execute` result and every background job notice passes through
OpenCode's `ToolOutput.truncate`: at most 2,000 lines and 50 KiB of UTF-8,
cut once at the line/byte boundary without splitting a grapheme, followed by
the exact `[showing lines …; full output saved to …]` marker. The full text
is spilled under `.deep_agents/tool-output/tool_<identifier>` and swept with
OpenCode's seven-day, hourly cleanup for that directory. This is the post-tool
stage OpenCode applies to all normalized tool results; without it a program
returning a large array would put megabytes into history and the next provider
request. The absolute directory is the harness data root and the identifier
carries OpenCode's random 12-hex/14-base62 tail, so fixtures substitute exactly
`tool-output/tool_FILE` for that one data field and byte-compare the rest of
the marker. The save-failure variant formats the runtime's OS error text and is
therefore not fixture-claimed across platforms.

Byte parity with OpenCode v2.4.1 is fixture-proven for the Code Mode surface:

- The catalog baseline, every update/removed block, the search-note
  transition, and the `<system-update>` wrapper are generated by the real
  OpenCode source under Bun and replayed against the Rust port
  (`backend-rs/codemode-worker/test/opencode-parity/`).
- `execute` and `apply_patch` custom-tool conversion is compared across every
  freeform format combination. `apply_patch` uses OpenCode's fixed
  `patch-grammar.txt` bytes when the model advertises Lark; text-only models
  keep the JSON tool.
- Freeform parse, exact `// @options:` header replay, malformed-header
  handling, streamed JSON fragments, and function-call argument normalization
  are compared with the real `OpenAIFreeform` helpers.
- `ToolOutput.truncate` is compared with the real source over line, byte,
  CRLF, and emoji/grapheme boundary cases, including the spill marker.

Not all provider-envelope fields are identical, because they depend on model
policy outside Code Mode: OpenCode computes `max_tokens` from its
models.dev output limits and context estimate, while Stark leaves the output
cap to the provider unless `STARK_MAX_OUTPUT_TOKENS` is set (Anthropic
Messages uses upstream's 32000 default); Stark always sends
its configured temperature, while OpenCode only sends one the selected
model/agent sets; cache/store options follow each harness's provider layer.
Stark omits `tool_choice`, matching OpenCode's normal requests. These fields do
not change the Code Mode tools, messages, or results.

OpenCode declares `execute` freeform (`{ type: "text", field: "code" }`) and
uses OpenAI custom tools only when the selected model advertises a freeform
format. Stark models can declare `"freeform": ["text", "lark"]`; the provider
then sends `execute` as an OpenAI custom tool: plain text for `{ code }`, and
for `{ code, timeout, background }` either unconstrained text with the
`// @options:` first line or the exact Lark grammar when the model advertises
`lark`. It parses custom tool calls back into the normal JSON arguments and
replays past calls as custom calls. Models without the capability keep the JSON function
form, exactly as OpenCode does. The Zen `deepseek-v4.1-flash` model used here
advertises no freeform format, so it still receives the JSON function tool.

### Skills

Skills are directories at `.agents/skills/<name>/SKILL.md` (workspace or
harness level). The catalog is injected into the prompt; the model loads a
skill with the `skill` tool. Agent configuration can restrict the visible
catalog. Workspace skills are trusted instructions from the repository;
symlinked skill directories and `SKILL.md` files are ignored in every root so
a cloned repo cannot point at an arbitrary host file. An agent may pin a skill
to the SHA-256 of its `SKILL.md`; a changed pinned skill is refused at
dispatch. The preview API returns each resolved skill's source and hash.

### MCP

MCP servers are configured in `.deep_agents/mcp_servers.json` and use the
official `rmcp` client. Both stdio and Streamable-HTTP transports are supported.
Tools are exposed as `mcp__<server>__<tool>`, can be scoped or filtered per
agent, and large catalogs are discovered through `tool_search`. Approvals,
timeouts, output truncation, and per-run activation stay in Stark above the
protocol layer.

### Plugins

There is no separate plugin runtime in the current tree. The extension points
are built-in tools, skills, and MCP servers. Adding a tool means a `ToolMeta`
entry, a contract entry, and a dispatch arm; adding a capability does not
require loading arbitrary code into the server process.

## Persistence and state

The harness root holds:

- `.deep_agents/chats.db` — chats, messages, workspaces, agents, groups,
  schedules, canvas, and related state.
- `.deep_agents/sessions/` and rollout JSONL — turn history and durable replay.
- `.deep_agents/snapshots/` — rewind checkpoints.
- `.deep_agents/uploads/`, `imports/`, `live_screen/` — retained inputs.
- `.deep_agents/config/` — providers, agents, MCP, and app configuration.
- `.deep_agents/secrets/` — saved provider API keys; never exported.
- `.deep_agents/worktrees/` — isolated agent worktrees.

Rollout ordinals are the durable cursor for the run log. Database snapshots,
backups, and retention are handled by `stark-store` and `stark-tools`.

Security/operations events also land in the `audit_events` table: route
decisions, ACL and skill denials, skill loads, worker kills, and agent
create/delete/reset. Audit rows carry keys, hashes, and reasons only — never
prompt text or file contents. `GET /api/audit` exposes a bounded, filterable
view, and rows older than 90 days are pruned at store open.

## Security and execution

- `stark-policy` decides which commands and tools require approval.
- `stark-sandbox` contains process trees, filters secrets, and enforces the
  configured network policy; filesystem enforcement depends on the OS backend.
- The server binds loopback by default. Remote access requires the pairing
  token; non-loopback API calls are guarded before dispatch.
- A harness lock prevents two servers from owning the same data root.
- `STARK_WORKTREES=required` fails closed: if isolation cannot be created, the
  spawn aborts instead of granting live-tree writes. `auto` may fall back with
  a visible note; `off` edits the live tree by explicit choice.
- `STARK_MAX_CONCURRENT_RUNS` is read once by `stark-orchestration`. Default
  `10`; `0` means unlimited. The same limit drives admission and the
  `/api/health` and cloud status payloads.

## Voice

`stark-voice` owns native STT/TTS and model resolution. Voice models live in a
shared `models/` directory in the installed Rune layout. The Rune web build
uses the browser's audio stack (`getUserMedia` and a hidden `HtmlAudioElement`);
the native build captures through Rune's `AudioInputStream` (16 kHz mono, with
the FFT resampler as a device-rate fallback), plays attachment audio through
`AudioClipPlayer`, and streams TTS PCM through `AudioOutput`. The server exposes
voice endpoints when models are present and returns `503` when they are not.

The VPS runtime installs language toolchains (Rust, Go, Node, PostgreSQL, and a
browser CLI) for agent workspaces. They are execution dependencies for agent
tasks, not part of the Stark application stack.

## Packaging and deployment

- `desktop-rune/packaging/` builds the portable flat Rune install tree and
  the `windows-x64-zst` updater payload.
- The Code Mode worker is built with `bun run build` into a standalone
  `codemode-worker` binary (`backend-rs/codemode-worker/dist/`). The server
  discovers it next to itself, under `resources/`, or via
  `STARK_CODEMODE_WORKER_BIN`; dev checkouts fall back to Bun + source.
- `stark-launcher` owns server lifecycle only; install/rollback belong to
  the shared `rune-update` supervisor behind `crates/stark-updater` (a
  one-to-one mirror of upstream's `features/updater` adapter). It is a Windows
  GUI-subsystem binary; the launcher, UI and bundled server embed the Stark
  icon, and the UI plus shortcuts share the `com.stark.rune` AppUserModelID
  for taskbar grouping.
- `.github/workflows/rune-master.yml` runs on every push to master: it builds,
  optionally Authenticode-signs, and publishes the canonical `schema: 1`
  feed manifest plus `.tar.zst` payload to `Stark_Rune_Releases`, updates the
  rolling `rune-master` installer release, and the installed app checks the
  feed ten seconds after launch and every ten minutes. Versions use
  `<next-patch>-master.<run>.<attempt>` so they increase with each build.
- `.github/workflows/build-linux.yml` and `deploy-vps.yml` ship the API-only
  Linux server from the same commit on every master push; no web client build
  is part of the artifact. `/api/health` reports the deployed revision in
  `build`.
- Windows x86_64 is the primary installed target today.

## Source map

```text
backend-rs/        Rust server and all backend crates
desktop-rune/      Rune native/wasm UI, launcher, packaging
shared/stark-protocol/  Wire contract shared by both programs
docs/              this architecture reference only
scripts/           operational deploy and release helpers
.github/           Rust/Rune validation and release workflows
```
