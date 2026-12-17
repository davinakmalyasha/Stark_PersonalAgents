# Chat run event contract

This is the transport contract between `stark-server` and both Rune targets
(native and wasm). Types live in `shared/stark-protocol`; this page explains
the sequencing rules a client must follow.

## Command

```http
POST /api/chats/{chat_id}/run
```

```json
{
  "prompt": "…",
  "model": "…",
  "temperature": 0.7,
  "workspace_path": "D:/work",
  "workspace_id": "ws-harness",
  "attachments": [],
  "command_id": "cmd_…",
  "id": "msg_…",
  "delivery": "steer"
}
```

- `202` means **admitted**, not completed. The body is
  `{accepted, chat_id, run_id, after_seq, route_warning, agent_hash,
  agent_changed}` plus `message_id` when the command carried an `id` and
  `delivery` when it was admitted to the inbox instead of starting a run.
- `command_id` is the idempotency key. A retry with the same id and payload
  returns the original `202`; the same id with a changed payload returns
  `409 {"code":"command_conflict"}`. The admission receipt is written to
  `.deep_agents/command_ledger.json` before the `202`, so it survives a restart.
  A command is `pending` until its run future is live. Startup recovery checks
  the run's checkpoint manifest and the `chat_inbox` row: a started command
  becomes `admitted`, a queued row is resumed by the inbox loop, and only a
  command with neither is `abandoned`
  (`409 {"code":"command_abandoned","retryable":true}`).
- `id` is the inbox/user-message id. OpenCode's inbox item id becomes the
  message id on delivery; Stark does the same. Omit it on old clients.
- `workspace_id` is a registered project id (`ws-harness` is Main, the
  harness-root project). Omit it to keep the chat's stored workspace (or
  Main for a new chat). There is no workspace-kind field: agent selection
  is explicit agent → persisted chat agent → workspace binding → custom
  routing → built-in path fallback.
- `delivery` is `steer` (join the running turn at its next step) or `queue`
  (wait for the turn end). When the chat is busy, naming a delivery admits
  the prompt to the inbox and returns `202`; omitting it keeps the legacy
  `409 already_running` refusal.
- `409 already_running` means a different command is live and no delivery was
  requested.
- `503 draining` / `429 busy` are refusals; nothing was admitted.
- `/init` and `/review` are built-in session commands with upstream
  verbatim templates (`${path}` substitution, append-on-exists
  semantics), handled by the session command route alongside
  directory templates.

## Inbox

`POST /api/steer` and `POST /api/followup` take
`{chat_id, message, id?, delivery?}`. The row is durable before `{ok:true}` is
returned; `{ok:true, inbox_id, delivery, queued}` says whether a live run took
it or the inbox loop will start one.

`GET /api/chats/{chat_id}/inbox` returns
`{steering, follow_up, queued, items:[{id, kind, delivery, status, body, …}]}`.
`GET /api/inbox?chat_id=` keeps the old count shape and adds the same fields.
`DELETE /api/chats/{chat_id}/inbox/{id}` cancels a queued/delivering row.
`GET /api/chats/{chat_id}/messages/{id}` is the delivery receipt.

Canonical session prompt/inbox (upstream `session.prompt`,
`session.inbox.*`): `POST /api/session/{id}/prompt` takes
`{id?, text, files?, agents?, skills?, metadata?, delivery?,
resume?}` and returns `{data: SessionInbox.User}`
(`{id,sessionID,time:{created},type:"user",payload,delivery}`).
Files materialize upstream-style (`data:` URLs with canonical-base64
checks, `file:` URLs with `?start&end` line slicing and sorted
directory listings, `media:<sha256>` blob re-admission; 20 MiB cap;
mime sniffed with declared/extension fallback) into uploads, riding
the existing attachment note/image-part path; skills resolve through
the skill catalog (unknown → 400 `Skill not found: {id}` with
`field:"skills"`, prepared texts appended to the prompt body — see
divergences below); agents are validated and stored on the payload.
Reusing `id` in the same session returns the original item; using it
in another session or kind conflicts 409 with upstream's message.
`resume:false` parks the row (status `parked`): it never starts a run
by itself and is delivered by the next run a queued row triggers.
`GET /api/session/{id}/inbox` lists undelivered items oldest-first in
`SessionInbox.Info` shape; `DELETE …/inbox/{item}` is always 204
(missing items are no-ops) and emits `session.inbox.cancelled`;
`PATCH …/inbox/{item} {delivery}` re-modes pending items (204 +
`session.inbox.delivery.changed`) and conflicts 409 with upstream's
text otherwise. Divergences: no image resizing on materialization,
skill texts inline in the body instead of skill parts, agent
attachments have no delivery-time effect. A parked row never
starts a run by itself; it is delivered by the next run a queued
row (or a direct admission) triggers, even when the parked row is
the older row.

Live events: `inbox.enqueued` (`{chat_id, inbox_id, delivery}`) when a live run
takes a row, `inbox.delivered` (`{chat_id, inbox_id, delivery}`) when it becomes
a user message, and `inbox.cancelled` (`{chat_id, inbox_id}`). A delivered row
is no longer listed; the message-by-id route is the receipt from then on.
Delivered/cancelled rows are pruned after 30 days.

## Streams

`GET /api/chats/{chat_id}/events` is live-only. Its first frame is
`server.connected`:

```json
{"type":"server.connected","chat_id":"c1","running":true,"seq":42,"run_id":"r1"}
```

`GET /api/event` is the global feed (upstream `event.subscribe`):
every run's broadcast is relayed through a process-wide tap into
per-subscriber queues (4096 frames; a full queue ends that stream,
upstream `SubscriberOverflowError` semantics), framed as
`data: {…}\n\n` with heartbeat comments. The first frame is
`server.connected` with `data: {stream}` carrying this stream's
random UUID — the address `experimental.space.subscribe` resolves,
with space events reaching global streams through the same
extension path (bypassing the `types` filter, as upstream).
`?types=a&types=b` (repeatable) restricts to those types plus the
initial `server.connected`. Volatile by contract: events during
disconnection are missed and lagging taps skip. Divergences: no
`location`/`metadata` envelope fields (Stark events are chat-scoped
with the chat id in `data`), child-run events are not relayed, and
`types` values are not validated against a manifest.

`GET /api/chats/{chat_id}/log?after=<seq>&follow=1` replays durable frames and
ends the replay with a flat `log.synced`:

```json
{"type":"log.synced","aggregateID":"c1","seq":42}
```

Canonical step streaming (upstream `session.step.*` /
`session.text.*` / `session.reasoning.*` / `session.usage.updated`)
is dual-emitted alongside Stark's `delta`/`state` stream on the
same channels: per sampling step, `session.step.started`
(assistant id minted up front as `msg_{uuid}` and recorded onto
the durable assistant message; `started` is the dispatch time),
`session.step.first-token`, text/reasoning
`started`/`delta`/`ended` parts with per-kind ordinals,
`session.step.streamed` at the response-body boundary, then
`session.step.ended` (always terminated, zero tokens when no
usage arrived) followed by `session.usage.updated` with
session-cumulative totals seeded from durable usage records.
Tool events follow the same dual-emit: `session.tool.input.started`/
`delta`/`ended` during/after streaming (started once call id+name
are known, earlier fragments buffered and flushed as one delta;
ended per call at its final fragment or at sampling-loop exit
with the accumulated raw input), `session.tool.called` at
dispatch (only for parseable input; `executed` is upstream's
provider-hosted flag and always false for Stark's local tools),
terminal `session.tool.success`/`session.tool.failed` (durable
v2 shapes; success output as a single text content, failure
carrying upstream session-error types — `tool.input-json` for
malformed input, `tool.input-incomplete` for length-truncated
calls, `permission.rejected` for doom-blocked, `tool.execution`
otherwise — and object metadata passthrough on both),
`session.step.ended` after tool settlement, and
`session.retry.scheduled` at acquisition/mid-stream retries
(shared per-step attempt counter starting at 2, resume-at,
SessionError shape with upstream provider type mapping).
Terminal stream failures and cancellations emit
`session.step.failed`. Deferred: `session.tool.progress`
ephemeral metadata and `session.tool.durable` takeover data are
not emitted; parallel-batch terminals emit in call order (not
completion order); retry delay policy is Stark's providers
backoff (fallback ±10% jitter with 200ms floor via
`backoff_delay`; only the server-advised `Retry-After` path is
jitter-free). Canonical events are live-only (not
yet in the durable replay). Stark `delta` events remain
byte-identical for existing clients.

Both streams use the same envelope:

```json
{
  "id": "evt_c1_42",
  "type": "delta",
  "created": 1760000000000,
  "durable": {"aggregateID": "c1", "seq": 42, "version": 1},
  "data": {"kind": "text", "role": "assistant", "text": "…"}
}
```

`durable` is present only on replay frames. `id` is ephemeral and must never be
used as a cursor.

## Recovery order

```text
after_seq floor
  -> server.connected watermark
  -> durable catch-up (?after=<floor>, exclusive)
  -> buffered live handoff (deduped by durable seq)
  -> terminal reconciliation (/api/state when no terminal frame arrived)
```

1. Register the live subscription at admission, before the `202` is returned.
2. Connect `/events`; keep frames buffered while catching up.
3. Replay `/log` from `after_seq`, applying frames in ordinal order.
4. On `log.synced`, apply buffered live frames whose ordinal is newer.
5. `done`/`error` are terminal. `done` is emitted exactly once by the
   terminal supervisor after the agent status is persisted. EOF is not success:
   probe `/api/runs/active?chat_id=` and `/api/state?chat_id=` before deciding.
6. Reconnect by replaying from the highest applied ordinal.

`stark_protocol::RunRecoveryMachine` implements this ordering as a pure state
machine; native and wasm drivers execute its effects.

## Instructions and context assembly

Model context follows upstream OpenCode (`session/context.ts`,
`instructions/*`, `session/instruction-state.ts`):

- Sources combine most-shared first (MCP guidance, skill guidance,
  instruction discovery, date/environment built-ins, cwd instructions,
  per-session `api/<key>` entries, then the selected agent last) so the
  epoch baseline stays a reusable prompt-cache prefix. The system prompt
  is `[agent/default system part, baseline]`; later source changes arrive
  as chronological `<system-update>` messages frozen into the rollout at
  prepare time, and retire when a compaction advances the epoch.
- Discovery reads `AGENTS.md` (else `CLAUDE.md`) per directory: the
  harness-global file first, then project files nearest-first (512 KiB per
  file skipped above the cap), then files named by the layered config
  documents' `instructions` arrays (globs resolved upward from the
  workspace to the project root, absolute globs, `~/` expansion, and
  http(s) URLs fetched when the config changes with last-good
  retention). Reading a file below the working directory
  additionally injects nearby instruction files once per session as a
  durable synthetic message (`Loaded …` description), re-injected after a
  compaction boundary.
- There is no workspace memory store in core and no `memory` tool.
  Durable context is instructions + skills + compaction checkpoints, as
  upstream core; upstream's `home_memory` is a flagged internal plugin,
  ported as a compiled built-in (see Internal plugins).
- Project references (`core/reference-guidance`): config documents'
  `references` record resolves low→high (string shorthand entries are
  local when they start `.`/`/`/`~`, objects with `path` are local,
  others are git remotes; invalid aliases skipped). Local paths resolve
  against their document's directory (`~/` against home); git sources
  parse upstream-style (github shorthand, scp-like, URLs) into
  `.deep_agents/repos/<host>/<segments>[@branch]` cache paths
  (unparseable files/invalid branches drop out) and materialize by
  clone/fetch+reset on a detached thread with a 24h marker throttle.
  Described references render as the upstream `<available_references>`
  block (sorted by name) with list-update narration for
  added/changed/removed; hidden references still list via
  `GET /api/reference` (public source shape). Stark's home-memory
  guidance moved to its own `core/home-memory` key.
- Divergences: the full `machines` subsystem sits behind the
  `machines` flag with its instruction source fully wired; discovery
  has no file watcher
  (files are re-read per selection, so edits land on the next step) and the
  global file is the harness `.deep_agents` dir instead of the user config
  dir; the default
  system text is upstream `system.txt` with only the `OpenCode`→`Stark`
  product name changed, followed by Stark-appended plan-mode, subagent,
  read-only, and sandbox sections on the agent part.
- History lowering diverges: Stark assistant messages have no per-part
  native metadata or reasoning replay, and dangling tool calls get a
  synthesized interrupted result (upstream drops unran calls on a cut
  tail).

## Compaction

Compaction follows upstream `session/compaction.ts`:

- Triggers: `auto` before each step when the measured/estimated prompt
  reaches the model ceiling (15% or 16k reserve; unknown windows never
  auto-trigger), `overflow` after a provider context rejection (budget
  shrinks 85% → 70% → 50% → 35% of the rejected size), and `manual` via a
  `/compact` prompt. A background summary precomputes 60k tokens before
  the ceiling and swaps in when due with a short tail.
- The summary call reuses the unchanged request prefix while it fits, then
  falls back to history-before-tail, then to flattened text (tool outputs
  clipped, removed, user-only, omitted — oldest exchanges first, newest
  never omitted). Completed compactions are typed rollout records
  (`status`, `reason`, `summary`, `keepID`, model, tokens, error,
  subagent/background lists when the `compaction_jobs` flag is on); the
  kept tail is rebuilt from `keepID` at load, never stored twice.
- Idle compaction (`idle_compaction`, opt-in): only the final response of
  a turn calls precompute with `{idle:{started, ttl}}`. Cache lifetime
  comes from provider usage (`cache_creation.ephemeral_1h/5m_input_tokens`
  or OpenAI/DeepSeek `input_tokens_details`/`prompt_tokens_details`
  `cache_write_tokens_details.ttl_30m/12h`, with the shorter lifetime
  winning for mixed prefixes), else the model's configured `cache.ttl`,
  else a 1h inactivity window measured from now; lifetimes under 30
  minutes are ignored. It applies only to root sessions with no running
  job in their descendants, a non-native model, and a latest measured
  assistant response of at least 200k prompt tokens on the session model.
  At the ceiling minus lead the summary starts immediately; otherwise a
  timer fires at 90% of the TTL, reloads the session/rollout, and verifies
  the session is not archived, its model/location are unchanged, and the
  idle anchor still matches. Idle background summaries keep recent context
  with the normal keep split. A new prompt cancels the pending timer; after
  the TTL expires and the summary succeeded, resume applies it before the
  prompt is delivered (same anchor, no outstanding descendant work, tail
  within budget) and records started/ended compaction events so the next
  prompt stays a separate user message. Warm or failed summaries are left
  alone; the background summary usage is reported after draining past the
  finish event.
- Live deltas: `compaction_started` `{reason}`, `compaction_completed`
  `{reason, input_tokens, output_tokens, summary}`, `compaction_failed`
  `{reason, error:{type, message}}` (status deltas — the Stark transport
  of upstream `SessionEvent.Compaction.*`). The desktop divider is the
  upstream quiet-compaction row: "Compacting" → "Compacted" (expandable
  summary, `{{input}} in · {{output}} out`), failures name cancelled /
  interrupted / failed with an error card.
- Divergences: a configured `compaction` agent model overrides the
  summary model id on the session provider client (cross-provider
  overrides keep the session provider); native provider compaction
  unsupported (boundary handling ported). The epoch advance rebaselines every instruction
  source, `core/codemode` included, exactly like upstream instruction
  state. Context hooks do run on compaction requests: the goal
  reminder splice reaches the summary call (and background precompute)
  exactly as on regular requests.

## Context usage

`GET /api/experimental/session/{id}/context/usage?topItems=<1-50>&includeText=<bool>`
and `GET /api/experimental/session/{id}/context/raw?includePrompt=<bool>`
mirror upstream `session.contextUsage` / `session.contextRaw`: per-step
provider-delta attribution into buckets (baseline, agents, skills, files,
shell, media, compaction, codemode, …), cache totals, and the model
window (`limit`, `compactionTrigger`, `reserve`, `measured`). The
response envelope is `{data: …}`. Local-only, like the rest of the
experimental surface. Divergences: the prompt side is the estimated path
(stored instruction blobs), skill activations and reasoning parts are not
recorded as Stark entries, system updates carry no `instructionSources`
routing metadata (they bucket as notices), and Stark tool-result media
has no blob store to measure.

## Shell commands and PTY sessions
Shell execution mirrors upstream OpenCode (`Shell`/`Pty` services):

- `POST /api/shell` `{command, cwd?, timeout?, metadata?}` creates a durable
  shell record (`sh_…`); output streams to its `file`. `GET /api/shell`
  lists running commands, `GET /api/shell/{id}` reads one record, and
  `GET /api/shell/{id}/output?cursor=N&limit=M` pages capture bytes
  (default limit 65536; `cursor` is an absolute byte offset,
  `cursor == size` means caught up). `DELETE /api/shell/{id}` removes it.
- The `shell` tool is the model-facing surface: foreground timeouts move
  to the background and notify the session (`<background-result
  kind="shell">`); an explicit background timeout stops the command.
  With `subagent_join`, the direct and Code Mode schemas/descriptions
  expose `persistent` (marker and cleanup wording); a persistent shell
  implies background, has no timeout (durable timeout 0), records
  `metadata.persistent: true` on the shell record and job row, and is
  refused inside automations with `Persistent shells cannot be started
  inside automations.`. Without the flag the marker is ignored.
  Shells run as pipes in the detached persistent-PTY daemon
  (protocol v9, `.deep_agents/pty/`), so they outlive server restarts;
  `STARK_SHELL_DAEMON=0` forces the in-process runner.
- PTY sessions: `POST /api/pty` `{command?, args?, cwd?, title?, env?,
  size?}` (or Stark's `workspace_id` for cwd resolution),
  `GET /api/pty` list, `GET`/`PUT` (title/size) `/api/pty/{id}`,
  `DELETE /api/pty/{id}`, `POST /api/pty/{id}/write` `{data}`, and
  `GET /api/pty/{id}/output?cursor=N` attach-by-cursor (omit cursor for
  full replay of the 2 MiB retained buffer; `-1` tails). Exited sessions
  stay readable until 25 are retained.

Divergences from upstream are marked inline with
`// DIVERGES FROM vendor/opencode (<path>): <reason>` (legacy poll
transport on `/api/pty` alongside the canonical PTY WebSocket —
exited-session attach returns remaining output instead of closing —
sandbox-built PTY
environment, in-process shell fallback when `STARK_SHELL_DAEMON=0` or
the daemon binary cannot spawn, Stark permission engine in front of
shell creation, legacy `bash` arguments (`timeoutMs`,
`run_in_background`, `description`) still accepted). The persistent
PTY surface (`/api/experimental/persistent-pty/*`) is protocol v9 over
the daemon; its snapshot checkpoint is a Stark text-model state, not a
ghostty checkpoint, and `foregroundProcess` is not tracked yet. On
Windows, pipe shells run through the AppContainer direct-spawn path
when the profile would enforce (fail-closed on preparation failure;
workspaces under `%TEMP%` are declined by design); strict mode
(`STARK_SANDBOX_STRICT=1`) refuses unenforced spawns via
`ensure_enforced`.

## Code Mode (`execute`)

Mirrors upstream `codemode/*` (tool/catalog/instructions/job/fetch/bun):

- Modes are upstream `Mode{full, agents, repl, subagent}` decided per
  session: `full` needs the `full_codemode` flag and a reachable
  `execute` policy, `repl` needs full, `subagent` marks child sessions.
  Flags resolve upstream-style (`OPENCODE_FLAGS` → `experimental.*` →
  channel default; dev builds on, packaged releases off; `opencode_api`
  local-only). Availability is policy: `execute` in the agent's effective
  tools. There is no per-agent code-mode config.
  The `experimental.*`/`all_flags` layer is fed from the
  process-global config documents (harness global, `OPENCODE_CONFIG`,
  inline content; highest document that sets `experimental` wins
  wholesale). Divergence: upstream resolves flags per Location
  including project documents; Stark flags are process-global, so
  project-layer `experimental` keys do not feed flag resolution.
- `todowrite` is the upstream todo tool (opt-in `todo` flag): hidden
  from run-loop specs unless the flag is on, but direct calls still
  dispatch (documented divergence in `stark-tools/src/todo.rs`).
  The invented `update_plan`/PlanStore are deleted.
- The catalog rides instruction state as the `core/codemode` source
  (upstream block catalog JSON `{header, blocks}`), with
  `core/codemode-agents` second when agent globals are available.
  `CodeModeCatalog.build`: pinned top-level tools are listed with
  signatures by name first; unpinned top-level tools follow under
  `Other tools` (up to the 2,000-token budget in registration order,
  shown sorted by name, `More tools aren't listed here...` without a
  count when clipped); namespaces are listed recursively — a top-level
  or described namespace gets a ` - name // description` line with a
  `(more: search)` suffix when its folded tools mix pinned and
  unpinned, undocumented nested namespaces fold into the parent, pinned
  namespace tools list with their full path (indented), and unpinned
  namespace tools are search-only. `CodeModeInstructions.render` joins
  the header, `## Tools` (standalone blocks), and `## Namespaces`; an
  empty catalog renders the "No Code Mode tools..." notice. `update`
  diffs blocks by key (`tool:<path>`, `namespace:<path>`, `other`,
  `more`), restating changed tools/namespaces, carrying other-tool
  headings, naming removed signatures/namespaces/entries, and falling
  back to a full replacement when a side is empty, the header changed,
  or the delta is not shorter. Legacy summary catalog values decode
  through upstream `fromLegacy`.
- `execute` runs a confined program in the Bun sidecar against the real
  `@opencode/codemode` runtime. Input blocks
  (`// @input: name <<'TAG'`) are lifted to `inputs.<name>` before the
  run; parse failures carry the collision hint. Result metadata is
  exactly `{toolCalls, error?, files?}`; failures name the failed call
  when one of several stopped the script. Direct calls to catalog tools
  execute directly as nested calls (upstream snapshot repair) with the
  upstream `<tool-repair>` note.
- In full mode, scripts run as jobs: foreground waits `timeout`
  (default 2 min), then moves to the background with the upstream
  receipt text; completion arrives as `<background-result
  kind="codemode">`. A planned handoff suspends live full runs
  (one attempt, 1500 ms budget) into snapshot files under
  `.deep_agents/codemode/snapshots/` (magic + header + state, build
  fingerprint, 64 MiB cap); the next server resumes them and delivers
  the real result. Unsuspended running jobs deliver
  `Interrupted by server restart.`; lost/foreign snapshots deliver the
  upstream `lost` text.
- `fetch("opencode:///api/...")` goes in-process to this server's own
  API (already signed in), gated as the `opencode api <method> <path>`
  shell command; `/api/session/current` names the calling chat.
- `agent()`/`agent.start()`/`llm()` (flag `codemode_agents`) run Stark
  subagents and one-shot provider calls host-side, with upstream
  option-parsing texts, limit gating, and schema checking. `agent()` is
  a durable call: the child carries a `codemodeAgent` marker, schema
  children answer through the `structured_output` tool (visible only to
  them, input shaped by their schema), and the wait re-reads recorded
  outputs from the child rollout with upstream's one-reminder and
  history-counted retry rules. Schema validation is upstream's Effect
  codec in the worker; `llm()` schema answers retry up to 3 attempts
  with the issue list.
- REPL (flag `codemode_repl`, full only): true psychoscript sessions —
  top-level bindings persist across calls in a session, committed per
  cell host-side (snapshot + content-addressed blobs under
  `.deep_agents/codemode/repl/`); `modeKey` switches clear state with
  the empty-REPL notice. Warm caps: 64 sessions / 256 MiB / 30 min idle
  (5 min subagent). Suspended REPL cells resume via
  `experimental.resume`.

Formatter-on-write (upstream `Formatter.file` via FileWrite/patch):
the `edit` tool and `apply_patch` run the first matching enabled
formatter after committing (edit diffs the formatted result; patch
metadata describes pre-format writes). Builtins port upstream's
26 formatters (executable resolution, prettier/oxfmt/biome npm-bin
and config-file gating, ruff/air/uv/clang/pint enable rules) and
activate only when a config document sets `formatter` (bool resets,
objects merge low→high with per-name disabled/command/extensions/
environment overrides), exactly like upstream's config plugin.
Divergences: npm bins resolve via `node_modules/.bin` ancestors +
PATH (no bun runtime), codemode-worker file writes are not formatted
(they bypass the tool layer, as upstream's codemode fs does), and
spawn runs synchronously off a blocking task.

Divergences: `llm()` model overrides ride the run's configured provider
(parsed, not honored per call); foreground scripts interrupted by a
restart resume as background results instead of settling the original
call; the child marker lives in a sidecar file instead of session
metadata; `agent.start()` workers get one spawn acknowledgement turn
(Stark spawn always prompts) which the worker treats as no-turn via
`onlyAck`; a resumed `agent()` wait's background rounds are trimmed to
terminal-plus-no-child-jobs (no synthetic-notice polling);
`structured_output` executes are early-validated host-side with a JSON
Schema subset checker whose issue wording differs from upstream's
Effect formatter (`patternProperties` unenforced — the wait-time codec
check is authoritative); REPL blob writes go through immediately
instead of staging in the commit transaction (orphan blobs possible);
the empty-REPL notice derives from persisted state under the other
modeKey (or unrestorable persisted state) rather than upstream's
history-sequence check; a user-declined fetch approval rewraps as
`The user rejected fetching {url}: the request was not approved.` with
synthesized feedback (Stark approvals are select-only, no typed
correction channel).

## Background jobs (experimental)

Mirrors upstream `job.list`/`job.cancel` (`/api/experimental/job`):
one durable registry row per background job (`.deep_agents/jobs/`)
for kinds `shell`, `subagent`, `image`, `video`, `codemode`, in the
upstream `Job.Info` shape. Codemode jobs and shell commands mirror
into the registry at launch/finish/delivery; durable subagent spawns
register subagent rows (Code Mode `agent()` children do not — they are
durable waits, not jobs). List returns running plus
not-yet-delivered finished rows (delivered rows retained up to 25),
filtered by `sessionID`/`kind`/`status`, with `descendants=true`
walking the agent parent chain. Shell/subagent statuses refresh from
their producer stores at list time. Cancel is 204-idempotent:
shells stop via the shell manager, Code Mode jobs via the worker
cancel, subagents via the durable-agent cancel.

Divergences: no `experimental.job.updated` bus events yet (list is
pull-based); image/video rows are produced only by the generate
surface's foreground paths (no background job producer — see
Generate). Shell rows carry `persistent: true` when marked. Under
`subagent_join`: `cancel` treats pending promotable inbox rows in the
subtree, descendant running jobs, and a still-running child job row as
busy before stopping the tree; Code Mode `agent_resume` / worker asks
join non-persistent owned shells, Code Mode scripts, active descendant
agents and pending promotable inbox rows while ignoring persistent
shells; succeeded durable subagent reports and synchronous
`call_subagent` results hold parent delivery until the same quiescence
(Stark holds this in the running task and durable-agent mailbox rather
than upstream persisted held `Job.Service` rows/outbox rehydration);
closing an agent stops its chat subtree's inbox and background jobs.
Automation steer wakes read the nested synthetic metadata source.

## Sessions (`/api/session/*`)

Stark chats are sessions (workspace_id = project, parent_chat_id =
parent session). Routes mirror upstream shapes: list (filters,
LIKE search, anchor cursors), idempotent create, get, recursive
delete, active, fork, message list/get over the canonical rollout
(tools attached to their assistant message; token records attributed
to the preceding assistant message), experimental wait, and
export/import (rollout projection both ways).
`GET /api/session/{id}/context` (upstream `session.context`)
returns `{data}` with the active context: projected messages
from the latest completed compaction on, its `metadata.keepID`
reference plus `metadata.recent` rebuilt from the kept tail via
the core history loader, system messages before a native
compaction and superseded instruction notices dropped; missing
sessions get the tagged `SessionNotFoundError` 404. Divergences:
projection is lossy/infallible (upstream can 500 `UnknownError`
on an undecodable row); the core recent rebuild ranges to the
terminal compaction seq rather than the running seq (only
reachable when a sequential import interleaves messages between
running and terminal records; Stark writes the pair back-to-back).
`POST /api/session/{id}/generate` (upstream `session.generate`)
generates transient text from the settled session context (model
boundary history; a trailing assistant with unresolved calls or
no content is treated as the unsettled tail — Stark entries
carry no completion marker) plus the preview system prompt,
without mutating history; tokens/cost mirror a run step with
visible-output semantics (`output` excludes `reasoning`;
`cache.write` is 0 — Stark providers report no cache-write
usage) and usage records to the rollout tagged
`source:"generate"` (upstream's internal
`session.usage.recorded` bus event feeds stats; Stark records
the durable usage directly, folded into totals only, never
attached to a preceding assistant's figures). The payload also
accepts `files` and `skills` (upstream `SessionPrompt.materialize`
with `stage:false`): materialized file/skill texts precede the
prompt in the transient user content, media files ride as image
parts, non-inlineable attachments (anything but text/plain,
directories, png/jpeg/gif/webp, PDF, audio, video) fail 400
`InvalidRequestError` field `files` with
`Cannot include <name> in a one-shot answer (<mime>).`, missing
skills fail 400 field `skills` with `Skill not found: <id>`, and
malformed payload types fail tagged `InvalidRequestError`. Missing
sessions get the tagged `SessionNotFoundError` 404; provider/model
failures map to the tagged `ServiceUnavailableError` 503
(`session generation`). Divergences: fixed temperature 0.0, no
tools are offered (upstream offers session tools; text result
ignores tool calls either way), skill load errors are not split
into the 502 `SkillLoadError` shape, and system assembly uses agent
preview composition rather than stored instruction state.
`GET /api/experimental/session/{id}/log` (upstream
`session.log`) streams durable values after an exclusive
`after` sequence, then the `log.synced` marker (`seq` = replay
target), then live appends with `follow=true`; missing sessions
get the tagged `SessionNotFoundError` 404 before streaming.
The canonical route applies upstream's durable filter over
read-side remapped rollout lines (`{id, type, created, durable:
{aggregateID, seq, version}, data}` envelope, `seq` =
ordinal*1000 + per-line subindex): `session.created`, execution
events, step/text/reasoning/tool sequences reconstructed from
projected assistant messages, and `session.usage.recorded` for
tagged usage lines (instructions.updated at v2, tool
success/failed at v2).
Divergences: step reconstruction collapses inter-part
interleaving; tool-only steps report `finish:"unknown"` (no
stored finish); user messages/inbox items have no durable
events; shell events from imported records may carry fallback
shapes lacking required `Shell.Info` fields; instruction
deltas are unchecked against upstream's hash/`removed` record
shape; ids are `evt_{sessionID}_{seq}`; seq space changed with
remapping (pre-upgrade ordinal cursors undershoot and replay
duplicates once; synced marker reports the max mapped seq);
`session.created` slug is the session id, version is `"v2"`,
and location is Stark's portable cwd (never an absolute path).
Rename/metadata/archived/inbox/revert events have no rollout
lines and are absent from replay. Tier-2: interrupt
(stop-tree; `resume=true` cancels only the run), agent/model switch,
move, view watermark, `PUT` per-session environment overlay (merged
under per-spawn shell env), compact (steers a `/compact` prompt),
command templates from `.opencode/commands` dirs with
`$ARGUMENTS`/`$1..$9` substitution,
`POST /api/experimental/session/{id}/skill` invocation as a synthetic
follow-up delivery, synthetic inputs (idempotent per id+session),
session shell creation with background-result delivery, background
(flags the session's running shell/codemode jobs; foreground waits
detach into background observation), and instruction entries over the
durable `instruction_entry` store (256 KiB cap, 413 on overflow).

`PATCH /api/session/{id}` (upstream `session.update`) applies
title/metadata/permissions/archived in upstream order: non-empty
title renames (`session.renamed`; empty regenerates via the LLM
title service — PATCH awaits generation, run-loop forks it only
while the session is untitled, 100-char truncation,
conditional-update race guard, usage recorded with source
`title` even on failed attempts, builtin title system prompt,
primary-model fallback attempt; title agent model override from
agent config, same provider client; a session model's `persistent`
variant is stripped for title requests — upstream `selectTitle`),
metadata replaces wholesale (`session.metadata.updated`), permissions
validate as `{action,resource,effect}` rules and replace
(`session.permissions`; enforcement rides the permission-service
slice, storage/exposure are live), archived stamps/clears
`time.archived` with `session.archived`/`session.unarchived` only on
state change. Session list honors `archived=true|false` filtering.
Events emit on the chat stream, the idle space stream, and (via the
run tap or directly when idle) the global feed.

Agent/model switches (`POST /api/session/{id}/agent|model`) record
`agent-switched`/`model-switched` messages in the rollout projection
(upstream `session.agent.selected`/`session.model.selected` events,
emitted on the same streams with `{sessionID, agent|model,
previous?}`; `previous` is the stored value, omitted when none was
stored). Re-selecting the effective current agent (stored, else the
last run's resolved agent) or the same model
provider/id/variant is a no-op: no record, no event, store untouched.
Stark agent keys are stored trimmed/lowercased, so switch records
carry that normalized form (inline divergence marker). Model
switches require a full `{providerID, id}` ref object — a
missing/empty ref is a 400, never a silent clear. Assistant
projections stamp the resolved `agent` in effect (from run-start
`AgentContext` records and agent switches). When a run holds the
rollout writer lock, the switch record goes through the store's
unlocked append (tail repair + raw ordinal scan; the locked writer
rescan-skips past it, so ordinals never collide) and still precedes
the chats-row update (inline divergence marker in
`record_rollout_event_msg`). Session import preserves
`agent-switched`/`model-switched` records.

Execution lifecycle: the run wrapper emits
`session.execution.started` before the turn and exactly one
terminal event on every exit (including pre-turn store failures
after `started`) — `session.execution.succeeded`,
`session.execution.failed` (`{sessionID, error}` in upstream
`SessionError` shape `{type,message,status?,response?,retryAfterMs?}`,
type mapped from Stark's typed provider errors to upstream's
`provider.*` taxonomy; trace-only `RunError::Message` failures
fall back to type `unknown`), or
`session.execution.interrupted` (`reason: "user"`; interrupts win
over failures). The deprecated `session.idle` event is never
emitted (upstream has no publisher for it). Every exit also
records one durable `idle` rollout message
(`outcome: succeeded|failed|interrupted`, structured `error` on
failure with status/body/retry preserved) after the turn's
terminal record whenever a rollout exists; the projection settles
the latest incomplete assistant at the idle timestamp
(`time.completed`, plus `finish:"error"` and `error` on
failed/interrupted outcomes). Execution events are lifecycle
events on the chat streams and face the global feed via the run
tap; child-run execution events currently have no live relay
(pre-existing channel design — durable records exist).
Divergence (inline marker in `run_agent_timed`): upstream records
no idle for shutdown interruptions (claim preserved for resume)
and emits only `user|shutdown` reasons from its coordinator;
Stark's cancel token carries no reason, so shutdown cancels also
record an interrupted idle with reason `"user"`, settle the
assistant, and pause goals. `started` is per run invocation
(upstream: per busy period — Stark's last-step exit does not
coalesce queued follow-ups into the same execution).

Session moves (`POST /api/session/{id}/move`) record a
`location-switched` message and publish `session.moved`
(`{sessionID, location:{directory}, projectID?}`) after the move
tool applies; `previous` carries the pre-move
location/project. History replay lowers the record to a user
message (`The working directory has been changed to <dir>.`),
matching upstream `to-llm-message`. Nonexistent/file destinations
are rejected with upstream's verbatim `Directory does not exist: …`
/ `Not a directory: …` messages, and `delivery` must be
`steer|queue` when present. Divergence (inline marker in
`session_move_handler`): Stark applies moves immediately and
re-roots the project at the target directory (upstream resolves
the destination project computing subpath relative to it, hands
active executions an inbox move applied at step boundaries,
cascades to children, and probes destination configuration);
Stark has no subpath or sandbox `workspaceID` model (its workspace
id rides in `projectID`); codemode `session.move` tool calls are
not yet record-equivalent.

Synthetic inputs (`POST /api/session/{id}/synthetic` admissions
and mid-run instruction-discovery injections) record `synthetic`
messages (`{type:"synthetic", text, description?, metadata?}`).
Inbox deliveries do not emit `session.synthetic` (upstream
reserves it for direct publishes; the message derives from the
inbox delivery, which emits `inbox.delivered`); discovery
injections do emit it (`{sessionID, text, description?,
metadata?}` with `metadata.instruction.paths`). Delivery
kind/metadata are read back from the durable inbox row (nested
handler shape or flat internal-producer metadata both preserved),
so initial/steer/queue deliveries all record synthetically.
History replay lowers synthetics to user messages (upstream
`to-llm-message`), preserving discovery paths for
instruction-state reseeding; arbitrary metadata beyond
instruction paths is retained in the rollout/projection but not
in LLM entries. Output-limit continuation exists in-memory but is
not a durable synthetic record/`session.synthetic` emit; restart
codemode notices are delivered as background-result inbox items, not
`session.synthetic` records. The suspended-turn resume producer
is ported: at boot, chats whose last turn never reached a natural
terminal (unfinished turn, or a shutdown `Interrupted` idle —
Stark's cancel token carries no reason) get a durable per-turn
resume count (keyed by turn id in `execution_resume`, incremented
before the resumed turn runs); past 10 attempts the turn is
terminalized (`TurnAborted` + idle `failed` with `Execution was
interrupted repeatedly and will not be resumed automatically.`,
delivering rows cancelled, `session.execution.failed` emitted,
goal paused, counter cleared). Otherwise a `Continuing after
restart` synthetic (`metadata {notice: "restart"}`) is admitted
retimed just before the interrupted turn's rows so the resumed
run claims it first; archived chats and Code Mode marker sessions
are skipped (markers belong to the Code Mode restart path; the
dead-worker cleanup/adoption classification is not ported).
Background shells are recovered the same boot: daemon-known
shells are re-watched and report on completion, lost shells get
a parked `Command cancelled because the server restarted`
synthetic (foreground parts stay running in the rollout —
upstream settles them as backgrounded). The REPL-empty producer
remains unported.
Secondary SQL/session-entry stores still record synthetic
deliveries with user role (rollout is canonical).

Skill invocations (`POST /api/session/{id}/skill`) resolve by
exact ID (disk directory name, builtin id, or MCP
`<server>:<name>` id; unknown → 404, load failure → 502),
record a `skill` message and emit `session.skill.activated`
(`{sessionID, id, name, text}`) at invocation for any resume
value, with the frontmatter-stripped body (MCP skills carry
upstream's origin prefix). `resume: false` records without
waking; otherwise a wake-only inbox row starts/continues a run
whose context includes the skill text without a second record.
History replay lowers skills to user messages (compaction's
recent-verbatim window therefore treats them as user entries —
documented limitation). Legacy pre-redesign `skill` inbox rows
still record+emit at delivery. A live run does not reload
mid-run history, so an activation during a run is model-visible
from the next run (upstream reloads per step).

Compaction messages carry upstream status shapes:
`{type:"compaction", status:"running"|"completed"|"failed",
reason, summary|error, model?, credentialID?, native?, cost?,
tokens?, metadata?}`. Writers record a running marker followed
by the terminal record at publish (skipped compactions record
nothing; the running timestamp is therefore the publish time,
not the attempt start), and the projection folds the terminal
update into the running message (same id/creation time; manual
compactions carry their `inputID` as message identity
end-to-end). `session.compaction.started` / `ended` / `failed`
events are emitted at publish with `{sessionID, reason,
inputID?, ...}` payloads (ended carries model ref, native when
present, text, and tokens when spent; failed errors map through
upstream's taxonomy — payload-too-large/media-limit/
context-overflow become `provider.invalid-request`, manual
interrupts become `aborted`); the timely live signal during the
model call remains Stark's internal `compaction_started` delta.
Overflow triggers record reason `auto`. History loading ignores
running markers (only terminal records bind, with the folded
running/input identity). Import preserves status/reason/model/
native/credentialID/cost/error/tokens and reads the summary from
the `summary` field.

Session-opened shells (`POST /api/session/{id}/shell`) record
`shell` messages (`{type:"shell", shellID, command, status,
exit?, output?, metadata?:{background:true}, time:{created,
completed?}}`) folded in place from started to ended records,
and publish `session.shell.started` (full `Shell.Info`) and
`session.shell.ended` (Info + captured output) on the session
streams/global feed. Completion still also lands as the existing
background-result synthetic notice (upstream's completion inbox
item); history replay ignores background shell records
(foreground shells — only reachable via import — replay as
upstream's user message; foreground tool shells enter context
via their tool results, as before). Ended output is the paged
1 MiB preview (`cursor`/`size` are absolute capture-file offsets
preserved through records and import; unavailable captures use
upstream's unavailable-output text). Start failures admit a
synthetic error notice without waking, then return 503.

Instruction updates record `system` messages carrying
`metadata.notice = "instructions"` plus `instructionSources`
(source order) and `instructionDelta` (source key → hash or
`"removed"`), projected with upstream's
`Instructions updated: <sources>` description and metadata, and
emitted as `session.instructions.updated` (`{sessionID, delta,
text?}`) after the fold commits. Initial-baseline and
empty-render observations publish the delta event without text
(durable delta-only records; no system message, as upstream);
history retirement of notices at compaction epochs is unchanged.

## Permissions

`PermissionService` (upstream `Permission.Service` core semantics)
evaluates agent rules (Stark: scope-keyed `permissions.json` via
the injected resolver) overridden by session rules
(`session.update` permissions, now enforced), with per-project
saved allow rules as ask-settling fallback. No-match defaults are
Stark's existing `default_effect` (external_directory / doom_loop
/ env-file reads ask; everything else allows) instead of
upstream's builtin agent tables. Routes mirror upstream:
`GET /api/permission/request` (location envelope),
`GET/PATCH/DELETE /api/permission/saved[/{id}]` (tagged
404/409 errors), `POST/GET /api/session/{id}/permission`,
`GET .../{requestID}`, `POST .../{requestID}/reply`
(`once|always|reject`; reject cascades same-session +
same-source-message batch, always persists saved rules and
settles newly-allowed pendings). Asks publish
`permission.asked` (full request) and replies
`permission.replied` (`{sessionID, requestID, reply}`) on the
session streams/global feed; session delete rejects pendings.
The tool gate delegates to the service when attached (canonical
runs): deny blocks with the upstream message, reject declines,
correction returns the feedback as the tool error; `always`
replies save only the resources the caller supplied (the gate
supplies path-action resources and `*` for glob/grep; dispatch
stamps upstream tool-call `source` attribution
`{type:"tool", messageID, id}` on permission requests for both
parallel and sequential tool calls, including `machine_forward`). Managed-policy statements and plugin evaluate
hooks are not ported; unattended rulesets are accepted per ask
(no production caller supplies them yet). Canonical runs
evaluate permissions.json rules with upstream wildcard semantics
(`*` crosses separators); legacy asker-less contexts keep the
segment-limited matcher. Without an attached service (tests,
direct tool contexts) the legacy permissions.json +
question-broker gate applies unchanged.

Canonical alias/debug routes: `GET /api/location` (+ `POST
…/reload`), `GET /api/agent[/{id}]`, `GET /api/model` (repeatable
`types`, default chat) and `/api/model/default`,
`GET /api/provider/{id}` (list keeps Stark's divergent UI payload),
`GET /api/config` (bare document entries), `PATCH
/api/experimental/config` (shell/agents/experimental patch into the
global document + reload), `GET /api/config/shell`, `GET
/api/experimental/flag` (`ConfigFlag.ui` flags only: full_codemode, mcp_apps, env_secrets, sidebar_multi_select, no_project), `GET /api/command`
(builtins + templates + MCP prompts), `GET /api/skill` +
`GET /api/experimental/skill/{id}/file/*` (confined reads),
`GET /api/info` (bare ServerInfo; `persistentPty: true`),
`POST /api/pair` + `GET /auth/connect/{code}` (5-minute single-use
codes; session token minted only with an env server password,
browser redirect+cookie otherwise upstream-shaped; managed-policy
`experimental.server.pair` deny honored from document policies),
`POST /api/debug/heap-dump` (JSON memory dump — no JS heap in Rust;
only `rss` is real), `GET/DELETE /api/debug/location` (registry
workspaces; evict reloads config + drops the agent cache), and
`GET /api/experimental/migration/v1` (always `completed` — Stark's
store is native). `POST /api/location/reload` and `DELETE
/api/debug/location` cancel pending permissions (`Permission.CancelledError`,
"Permission request cancelled because the location shut down.") and
forms (`form.cancelled`), then publish `location.shutdown` `{}` on
the global event feed; Stark has one process-global location, so every
pending interaction is settled. Divergence: cancelled interactions
surface as cancelled/aborted tool outcomes rather than upstream's
step-boundary interruption. `POST /api/experimental/location/scratch`
creates `<harness>/scratch/<uuid>`; resolving such a directory yields
the hidden persistent `scratch-<uuid>` project id (sessions there
reuse it; `/api/project`, `/api/workspaces`, and project updates omit
or reject scratch ids). Stark's `{data}` envelope replaces upstream
`Location.response` throughout.

Canonical filesystem (`/api/fs/*`, `/api/experimental/fs/*`):
`read` serves confined files with upstream `serveFile` semantics
(weak ETag `W/"<size-hex>-<mtime-hex>"`, Last-Modified, conditional
304s, single-range 206/416 with If-Range, download headers with CSP
sandbox); `list` returns direct children relative to the location
(dirs first, trailing `/`); `find` fuzzy-ranks recursive entries
(subsequence scorer instead of upstream's fuzzysort index);
`write` takes the raw body to an absolute or location-relative path
(created parents, unconfined) and returns the absolute path;
`watch`/`unwatch` register files with the FileWatch service (24h
TTL, 5m sweep, 256/location soonest-expiry eviction) publishing
`filesystem.changed {file,event}` on the global feed. Stark
locations are always local, so remote-environment unavailable
paths don't apply.

VCS routes (`/api/vcs*`, upstream git adapter): `GET /api/vcs`
(provider + current/default branch), `GET /api/vcs/base`
(reflog-created-from inference with ancestor checks, else the
default branch only when current; `DiffError` texts verbatim),
`GET /api/vcs/branch` (for-each-ref order, symrefs excluded,
search/limit clamped like upstream), `GET /api/vcs/status`
(porcelain kinds + numstat counts, untracked line counts),
`GET /api/vcs/diff?mode&base&context&untracked` (working/branch/
committed modes; one batched patch with per-file fallbacks, 10 MiB
per-file/total budgets degrading to the jsdiff empty patch, untracked
files or folders with the `more` overflow entry), and
`POST /api/vcs/init?provider=git|hg` (conflict 409 when a repo root
already contains the directory, unknown provider 400, init failures
503; success reloads config and emits `worktree.updated`).
Divergences: only git reads exist (hg init shells out when present),
and untracked stats/patches use per-file `--no-index` commands
instead of upstream's throwaway-index batch (same outputs).

Session diff/revert (upstream `session.diff`, `session.revert.*`):
`GET /api/session/{id}/diff?from&to&context` returns structured
per-file diffs (`{file,patch,additions,deletions,status}`) over the
legacy turn range (a user message's turn spans to the next user
message; `to` extends through a later turn), comparing the range's
first recorded before-states with its last after-states from
checkpoint manifests (after-blobs recorded at run finalize; git-style
`diff --git` patches via unified diff, binary files empty-patch,
10 MiB total patch budget). `POST …/revert/stage {messageID,
files?}` stages a reversible boundary: files changed after it are
restored to their first later-step before-states (originals captured
in checkpoint staging, first capture wins across re-stages), the
staged `{messageID,snapshot,files}` persists on the chat and is
exposed as `revert` in session info, and `session.revert.staged` is
emitted; busy sessions refuse 409. `DELETE …/revert` restores the
originals and emits `session.revert.cleared`; `POST …/revert/commit`
truncates messages from the boundary and queued inbox since it,
emits `session.revert.committed`, and auto-commits at prompt
admission when the session is idle (upstream joins this to
preparation; a steer into a running session defers). Stark's own
destructive `/rewind` route remains as the non-staged path.
Divergences: steered prompts form their own turns (no idle markers),
no location-switch ranges exist in Stark, and the committed arm
skips instruction-state rewind and blob/REPL release (no seq-keyed
equivalents).

## MCP resources and prompts

Connected servers' `resources/list`, `resources/templates/list`,
and `prompts/list` are cached at install and refreshed on
list-changed notifications (upstream shapes:
`{server,name,uri|uriTemplate,description?,mimeType?}`).
`GET /api/mcp/resource` returns the raw catalog. Model tools
`opencode.list_mcp_resources` (scope-filtered, `ui://` app views
excluded) and `opencode.read_mcp_resource` (full contents; text
parts render `[Resource <uri>]`, media blobs render a
`[Resource <uri> (<mime>)]` line with the structured content in
tool metadata — Stark tool outcomes have no file-part channel,
documented divergence from upstream's file parts).
`<server>:<prompt>` slash commands dispatch through the session
command route with upstream required-argument validation and
`prompts/get` text extraction (embedded text resources included,
binary/media excluded).

Elicitation advertises form + URL capabilities: form asks one
broker question per schema property (enum/boolean become options,
answers typed back per property type; unanswered cancels), URL
mode asks for confirmation after the user completes the external
flow (rmcp has no completion-notification channel — documented
divergence). Negotiated initialize `instructions` are captured at
install and preferred over config-file instructions;
`serverInfo.title` rides the status snapshot.

Tool results shape like upstream `toContent`: text passes through,
resource links contribute their URI, embedded text resources render
`[Resource <uri>]`, textual blobs decode inline, and other blobs
(media included) are base64-decoded, saved under
`.deep_agents/mcp-media/<sha>.<ext>`, and referenced with upstream's
`[Binary resource ...]` line (documented divergence: upstream sends
inline file parts for media mimes; Stark text outcomes reference
the saved file instead). Codemode idempotency now honors tool
annotations (`readOnlyHint`/`idempotentHint`).

Server config accepts the upstream discriminated shapes
(`{type:"local",command:[...],environment,timeout{startup,catalog,
execution}ms,disabled,protocol,pool}` /
`{type:"remote",url,headers,oauth{...}|false,identity}`) alongside
Stark's flat shape, normalized on save; the global config
document's `mcp` key merges over `.deep_agents/mcp_servers.json`
(project-layer documents are not read — the manager is
harness-global). `disabled` servers skip startup;
`POST /api/mcp/servers/{name}/connect` overrides until restart and
`/disconnect` stops the session runtime-only (status `disabled`),
mirroring upstream. The upstream aliases are registered alongside
the legacy `{servers}` routes: `GET /api/mcp` returns the location
envelope (`{location, data}`) with upstream `Mcp.Server` items
(`{name, status:{status,…}, title?}`), and
`PUT|DELETE /api/experimental/mcp/{server}` plus
`POST …/connect|disconnect` answer `204` (unknown servers get the
tagged `McpServerNotFoundError` 404). PUT validates the upstream
`ServerConfig` discriminator (`type` required: `local` needs a
string-array `command`, `remote` a non-empty `url`). Divergences:
internal failures surface extra `400 InvalidRequestError` /
`503 ServiceUnavailableError` responses on PUT/DELETE/connect/
disconnect (upstream declares only not-found on those), PUT
persists to the MCP server store where upstream `add` is a
runtime override, and `GET /api/mcp` resolves location via the
flat `directory=` query (matching the rest of Stark's location
envelope handlers). The legacy `{servers}` routes also remain.
`oauth:false` surfaces a 401 as a plain
failure. Protocol negotiation (`2026-07-28` probing) and pooled
connections are stored config only — rmcp negotiates its default
revision set (documented divergence).

MCP skills (always on, upstream removed the `mcp_skills` flag):
the client declares the `io.modelcontextprotocol/skills` extension; listed
skills parse into served entries (safe relative files, required
`SKILL.md`, upstream version hash; `dynamic` sets rejected) and
register as virtual `<server>:<name>` skills in the catalog,
summaries, and skill tool. Loads verify size + sha256 against the
listing before returning content, with allowlist/hash-pin checks
keyed by full id or bare name. `<server>:<scheme://.../SKILL.md>`
addresses confirm through `skills/get`. Same-named skills from one
server disambiguate by trailing URI segments (upstream `ids()`).

Retained catalogs: successful listings persist under
`.deep_agents/mcp/retained/<sha256>.json` keyed like upstream
`savedKey` (only tool-determining config fields; 30-day TTL,
pruned at startup; identity servers save nothing). At startup the
catalog seeds before connecting and is served while the server is
starting/failed/auth-required — never while disabled — so prompts
stay cache-stable across outages. Failed connects record backoff
(upstream `nextRetry` 1s→10s after a success, cold-start
2s×4^n×6 before the first); a tool call past the backoff revives
the server in the background and fails fast.

Tool calls repair like upstream `opencode.tool.input.repair`:
foreign names (`bash`/`Bash`) alias to `shell` only when the
target exists and the called name does not, shell `cwd` renames to
`workdir`, and inputs repair against the tool schema (stringified
JSON, numeric/boolean strings, null/placeholder drops,
closed-object extra drops, tuple/dictionary items, `$ref`/union
narrowing, depth 6). Repaired alias calls prepend the upstream
`<tool-repair>` note (direct and inside-execute variants).
Divergence: core-branched tools (delegate, groups, schedule, …)
bypass `dispatch` and skip repair; their handlers validate
arguments themselves.

Environment secrets (flag `env_secrets`, opt-in-only):
`GET/PUT/DELETE /api/experimental/secret` manage write-only
global/project secrets (summary JSON never carries values; 403
with upstream's message while the flag is off; reserved names,
name/value validation and project-over-global resolution match
upstream). While the flag is on: secrets inject into shell
command environments, tool outputs are scrubbed (active +
retired values, plain/base64/base64url/JSON-escaped/URI-encoded
variants, `[REDACTED:<NAME>]`), the `core/secrets` instruction
source lists effective names without values, and the
`request_secret` tool asks via the broker form and re-reads the
store (it never receives the value). Project-scoped sets validate
that the project exists (`Unknown project: <id>`, field
`projectID`, after name/value validation), and both set and
successful remove publish the global `env_secret.updated`
`{name, scope, projectID?}` event (removing an absent secret
publishes nothing, matching upstream). `request_secret` asserts
the canonical `request_secret` permission (`save: ["*"]`, tool-call
source stamped) when an asker is attached, failing with
`Permission denied: <name>`; asker-less contexts keep the form as
the consent point (documented divergence).

Built-in skills (`opencode`, `report`) register after disk roots
(so a same-named disk skill shadows them) with upstream ids and
descriptions. Documented divergences: the `opencode` index is
Stark-original and repo-local (upstream points at opencode.ai
docs for the upstream product); `report` is upstream's workflow
adapted to this repo (slug, diagnostics snapshot built at
registration with Stark version/channel/OS/terminal/shell and
the internal plugin list); the API reference section appends
only under the `opencode_api` flag, listing Stark's implemented
route groups.

## MCP bus events

MCP lifecycle publishes onto the global event feed via a
stark-tools bus hook registered at server startup:
`mcp.status.changed` `{server}` when a server's status settles
(connected/failed/disabled; transient states do not publish),
`mcp.tools.changed` + `mcp.skills.changed` `{server}` when a
refresh changes the retained tool set, `mcp.resources.changed`
+ `mcp.prompts.changed` `{server}` after a catalog refresh,
`experimental.mcp.event` `{id, server, name, eventId,
timestamp, data, cursor}` for each routed subscription event,
and `experimental.mcp.subscription.changed` `{id}` when a
followed stream opens and closes. Divergences: experimental
events publish at route ingress for every open stream
(upstream publishes at follow delivery with position gating;
at-least-once dedupe on `id`/`eventId` is the consumer
contract either way), and subscription ids are the ephemeral
JSON-RPC request ids rather than upstream's persistent
subscription registry ids.

## Integrations and credentials

`GET /api/integration` and `GET /api/integration/{id}` list
registered integrations with credential connections attached;
`POST /api/experimental/integration/wellknown` registers a
well-known source (manifest fetched from
`{origin}/.well-known/opencode`, 15s timeout). Credentials live in
the store (`cred_…` ids, one active per integration):
`GET|POST /api/credential`, `PATCH /api/credential/{id}` (label),
`POST /api/credential/{id}/activate`, `DELETE` — create conflicts
409. `connect/key` and `connect/external` store active credentials
for a registered integration. Registered today: remote MCP servers
(`mcp_<sha1(name\0url)[:16]>`, one OAuth method) and well-known
sources (id = origin, `login` command method). Expired OAuth
grants surface as `needs_auth` connection status. Stark envelope
is `{data}` instead of upstream's `Location.response` (documented
divergence).

Console (`opencode` integration): registered with a `device` OAuth
method (hidden `server` form, default
`https://opencode.ai/console`) and a service-account key method.
`POST /api/integration/opencode/connect/oauth` starts the upstream
device flow (`client_id: opencode-cli`, `supports_org_scope: true`),
polls in the background, resolves user/org identity (org by token
match, else name-sorted first), and stores an active oauth
credential (`access`/`refresh`/`expires`/`methodID: device`,
metadata `server`/`accountID`/`email`/`orgID`/`orgName`). Status/
cancel ride the existing oauth attempt routes; `complete` is a
no-op for device attempts. Credentials refresh on use
(`/auth/device/token` grant `refresh_token`; rotated values persist
in place; `invalid_grant` surfaces "Reconnect OpenCode Console to
continue."; removing the Console OAuth credential best-effort revokes
its refresh token (`POST /auth/oauth/revoke`, URL-encoded body,
5s timeout) before deleting the local row). `GET /api/experimental/usage/limits` returns
`{data: Info|null}` (503 on fetch failure, upstream
`ServiceUnavailableError`): workspace id/name/usage URL, Go meters
(403 = no Go), and Console budgets (403 = none). The
`/api/v2/config` transport is classified in code (404 → none,
401 `Unauthorized` → signed-out, 403 SSO body → SSO-required with
`/auth/sso/<connectionID>/start?redirectTo=…`, header flags for
watches/lists/artifacts) and applied: a 5-minute snapshot poll
(upstream `load` cadence) sanitizes the remote document
(`ConfigIntegration.make`: credentials stripped from
provider/model/variant settings, `env` removed, remote-only MCP
servers, policies filtered to known actions/effects, websearch
selection kept — all other keys dropped) and publishes it as a
process-global integration layer right after the global documents,
so user/project documents override its settings while its MCP
servers register (remote only). Instructions/skills sync rides
the same poll: when the lists header is present,
`/api/v2/instructions` files join discovery after configured
sources (`OpenCode Console instruction <id>` paths) and
`/api/v2/skills` bundles download (slug/file-path safety,
slug match, SKILL.md frontmatter validity — upstream texts) and
materialize under `.deep_agents/skills/console/<slug>/` for the
ordinary catalog; failures keep the last shown copies.
Event watches (flag `console_watches` + watches header on the
remote config): one hub connection — WebSocket
`/api/event-watches/stream` first (lease close 4401 reconnects
immediately; oversized 1009 logs and backs off), long-poll
`/api/event-watches/events?wait=25&cursor=` fallback with 10-minute
WS retry, exponential backoff 1s→60s. Inbound batches settle:
status changes wait 15s quiet / 30s max; anything written (or an
`event`) goes at once with what was held. Delivery wakes sessions
through deterministic-id synthetics (`msg_watch_<sha256(ids)[..26]>`,
conflict-on-replay acks without re-waking) with upstream wake
texts/descriptions verbatim, fence-aware bodies, and the
5-in-10-minutes / 20-since-prompt limits (own words reset;
CI kinds count to prompt limit only; unattended skip the prompt
limit only). Acked in ≤1000-id chunks. Tools shipped in the
`console_watch` namespace: `watch` (target or server+event,
unattended mark), `unwatch`, `watches`, `events` (descriptions
collapsed, 300-char cut). Shell auto-watch on completed shell
commands: `gh pr create` URLs, `git push` github branches, and
artifact-share slugs (root session) register watches off the tool
path; 403 refusals notify once per reason. User prompts clear
the streak; chat deletion forgets (72h marks) and cancels
server-side. Divergences: single-process hub (no multi-Location
refcount), WS acks also sent via HTTP `/ack`.
Console artifacts provider (`console`): entry must be
`index.html`/`index.md`; slug = slugified title (≤47, trimmed)
+ `-` + last 6 of the artifact id; publish flow = prepare
(missing blobs only) → PUT blobs → PUT slug with title ≤200
trimmed; read inlines texts and downloads blobs at the listing
revision; delete tolerates 404. Refusals map upstream wordings
(owner collision, no-artifact 404 GET, artifacts-off 404 writes,
problem message or status). Destination =
`console:<orgID>` / `console:key-<sha256(key)[..12]>` /
`console:account-<id>` (+ host for non-default servers). Slug
mapping persists in plugin KV (`opencode.artifacts`); updates
republish the same slug with `replace`.

Web search: the `websearch` tool (upstream plugin/websearch.ts)
plus `GET /api/websearch/provider` and `POST /api/websearch`.
Registry in stark-store: selection (`websearch:provider` KV:
id/random/false), session affinity, cooldowns with upstream
failover (429 Retry-After, 402/432 + tool errors +15min; auth
stays visible). The Console hosted provider posts
`{query, providerID}` to `{server}/api/websearch` with bearer +
`x-org-id`, checks the returned providerID, 25s timeout with
upstream texts. Tool flow: permission via the broker consent
form only when no provider is selected (allow/choose/disable
texts verbatim; disable persists `false`; subagents
auto-decline), results formatted upstream-style with Published
lines; errors map 429/401 verbatim, other statuses generic.
The Console stack is now complete (sign-in, refresh, remote
config application, lists sync, watches, artifacts, search);
remaining divergence is the single-process hub (no
multi-Location refcount).

Web fetch: the `webfetch` tool (built-in contract tool;
permission action `webfetch` over resource `[url]` — the full
asserting gate on the initial request, probe-only
`assert_not_denied` (no prompt) on each redirect target — saving
site patterns `origin` / `origin/*` on always-allow (exact URL when
there is no parseable origin; nothing for wildcard URLs)) accepts `url`, `format` (`text|markdown|html`,
default `markdown`) and optional `timeout` seconds (`0 <
timeout <= 120`, default 30). HTTP/HTTPS URLs only, no
credentials; redirects (301/302/303/307/308) follow manually up
to 10 hops with every target checked through `assert_not_denied`
(no prompt). Bodies are bounded to 5 MiB; image/non-text content
is rejected with upstream messages; a 403 `cf-mitigated:
challenge` retries once with `User-Agent: opencode`.
`format=markdown` converts HTML via a built-in converter
(headings, lists, links, emphasis, code fences, blockquotes,
tables, details/summary, escaping, size cap), `text` extracts
visible text, `html` returns markup; the result carries metadata
`{"contentType": ...}`. Exposed to all built-in scopes as a
read-only, plan-safe direct tool in base Code Mode and hidden
under `full_codemode` alongside `glob`/`grep`. Divergence: the
HTML tokenizer is a dependency-free streaming subset rather than
a full `htmlparser2` port (malformed-markup and exotic
inline-code edge cases differ).

Connection attempts: `POST /api/integration/{id}/connect/oauth`
begins an MCP OAuth attempt (10-minute lifetime; browser callback
or paste-code via `.../oauth/{attemptID}/complete`, status poll,
DELETE cancels) — success persists the grant as the integration's
active OAuth credential and the legacy MCP token file, and silent
restore prefers the store credential. `.../connect/command`
spawns the method argv (stdin ignored, stderr surfaces as the
pending message); stdout trimmed becomes a key credential.
Configured `oauth.client_id/client_secret/scope/callback_port/
redirect_uri` are honored; `auth_server_metadata_url` is not yet
consumed by rmcp's discovery (documented divergence).

## Spaces

`/api/experimental/space/{write,sync,subscribe,unsubscribe,reset}`
mirror upstream semantics: revisioned rows with tombstones
(10k purge retention + floor), epoch cursors
(`epoch.revision[.head]`), 500-row sync/subscribe batches,
snapshot vs delta pages, `experimental.space.resync` when a
catch-up does not fit or the cursor is unusable. Stream mapping
divergence: upstream subscribes a global `/api/event` stream by
id; Stark subscribes the per-chat SSE stream by chat id (also
announced as `stream_id` on `server.connected`), with space
events delivered on that chat's event feed.

## Automations

`/api/experimental/automation` mirrors upstream: create (prompt /
code / shell actions; `at`/`every`/`cron` triggers with IANA tz;
event triggers refused over HTTP), list/get,`PATCH` update
(`expires`/`timeout: false` clears), pause/resume/run-now, delete.
The `schedule` tool keeps Stark's name with extended actions
(create legacy `at`+`recurrence` or upstream `trigger`+`do`,
get/update/pause/resume/run/delete) and `/automation` slash
command dispatches the upstream template; list rows append
`created by <sessionID>`, and an update whose trigger is unchanged
skips re-authorization (keeps the stored event watch position).
Runner semantics:
phase-kept `every` (missed slots skipped), cron fall-back dedup,
expiry settles `expired`, ≥60s late marks `late`, identical
pending prompt coalesces to `skipped`, failed prompt retries in
5m, shell runs capture output with timeout stop, code runs
receive `{state, now, runs, args}` input and may persist state /
stop (`done`) / hand off one `send` (steer creator or spawn a
subagent child `ses_aut_<id>_<run>`); settlement is
run-count-guarded so mid-run updates win. Wakes are synthetic
steering notices (`kind: "synthetic"`, `delivery: "steer"`) with a
`Automation "<name>"` description (event wakes append
` · server/event: summary`) and metadata
`{source:"automation", automation:{id,name,run,dueAt?,late?,trigger}}`;
event prompts render the untrusted event data inside a fenced
`json` block with backticks and U+0085/U+2028/U+2029 escaped,
and automation synthetic entries count as task input in the
compaction recent-verbatim window. Divergences: no
creation-time AST tool authorization for code actions (runtime
catalog ACL enforces scope), no leader election (single process),
and the schedule tool keeps the `automation_*` namespace under its
single `schedule` name.

Event-triggered automations: created/updated only from the
`schedule` tool in a local session (REST refuses with upstream's
reason; the tool runs the upstream `prepare` event branch —
authorizing agent recorded, events check: server connected +
declaring, push delivery, args vs inputSchema). The runner
reconciles one watch per active event automation each tick
(follow with cursor resume, 100-id replay dedupe, oversized-cursor
terminal, reopen backoff 1s→30s jittered, pending while the
server is disconnected, terminal pause with the upstream reason
when the server rejects/terminates or stops offering events).
Deliveries run the normal actions with the event threaded in
(prompt gets the upstream untrusted-data block, >32 KiB settles
`skipped` and moves past; code input gains `event`; shell
unchanged) and commit the cursor advance in the same guarded
settle. Watches re-check placement per delivery (creating session
exists in the workspace, authorizing agent unchanged), settle
`disabled` +1h retry when the directory's `automations` config is
off, `expired` past expiry even idle, and close on edit/pause/
delete for reconcile to reopen; manual run-now on an event row
fires once without advancing. Position `{agent, cursor}` persists
in the store (internal; never exposed in the API Info, matching
upstream). Divergences: the `opencode_watch_mcp_event` permission
assert rides the creating tool call's approval surface instead of
re-asserting per delivery, and the agent re-check compares the
recorded agent key with the session's when the chat carries one.

MCP Events (SEP-3415, beta; always on, upstream removed the
`mcp_events` flag): the client declares
`io.modelcontextprotocol/events` and only follows servers that
declare the extension. `events/list` (paginated,
malformed/uncompilable schemas skipped with warnings) backs the
`opencode.list_mcp_events` tool in the frozen contract (upstream
shape: push types only as `{server,event,description?,args,data}`,
idempotent in Code Mode); `events/stream`
sends name/arguments/cursor(+`maxAgeMs` on resume, default 1h
replay cap) as an rmcp custom request and routes
`notifications/events/*` back by `_meta` subscription id
(the request's JSON-RPC id), validating event names, payload
schemas (compiled once per type), ISO-8601 timestamps and
cursors; silence past three heartbeat intervals (90s pre-grant)
fails the stream typed. Stream sends release the per-server
session lock immediately (the handle owns the response channel);
dropping the receiver cancels the request. DIVERGES FROM
vendor/opencode (packages/core/src/mcp/client.ts): rmcp 3.10
lacks the typed subscriptions stream, so `x-mcp-header` mirrored
headers ride params `_meta` and the header-mismatch relist/retry
is not ported; the follow's connect-wake is replaced by backoff
polling of server sessions.

## Artifacts

`/api/experimental/artifacts` (providers/list/create/get/update/
delete/view) serves the local provider: snapshots under
`.deep_agents/artifacts/<id>/`, metadata in the store, manifest
(`artifact.json`) asset/server/binding/cron splitting with
upstream validations, entry resolution (index.html → index.md →
sole file → explicit), inline content caps (64 KiB/file, 256 KiB
total, omitted sizes listed), and the same-ID/same-URL update
semantics (omitted files carry over unless replaced; directory
tool updates are complete). Tools `artifact_create/read/update/
delete` (62 contract tools) register only while the `artifacts`
flag is on; create's description renders the live provider
prompt. The Console artifacts provider is also implemented
(entry must be `index.html`/`index.md`; prepare/blobs/publish/
read/delete with upstream refusal mapping — see Console section).
Divergences: directory publishing confines to the workspace with
a broker approval outside it instead of per-file permission
assertions; `artifact.updated` events are not published.

## Push notifications

Upstream's relay scheme (not VAPID/Web Push): phones register at
`PUT /api/experimental/push/device/{id}` (https callback, P-256
public key; server answers its ECDH public key), and each
notification is sealed AES-256-GCM under HKDF(ECDH, salt=device id,
info=`OpenCode mobile notifications v2`) and POSTed as `{box}`
(silent `{box, silent:true}` for clears) with the upstream
2600-byte truncation ladder; 404/410 evicts the device. Bells
(device > session > device default; `attention` level receives
only attention notifications), pauses, and settings mirror
upstream. The watcher is poll-based over run/broker state
(documented divergence from upstream bus subscriptions): turn
finished/failed (subagent-running suppression), permission/form
batches, clears on answer/new prompt/view (>5s)/delete. Push
`send` plugin hooks are not honored yet.

## Generate

`/api/experimental/generate/{text,image,speech,transcription,decisions,
video}` (plus legacy `/generate` = text) mirrors upstream:
resolution is explicit model → `experimental.<kind>_generate`
config preference → session provider's first of kind → active →
any; typed errors (model-not-found 404, unsupported-model 422,
invalid-request 400, provider 502 with the upstream reason
taxonomy authentication/rate_limit/content_filter/
invalid_request/overloaded/provider, unavailable 503). Image runs over the
OpenAI-compatible images API (generations/edits, URL results
downloaded inline); transcription over `/audio/transcriptions`;
speech over `/audio/speech` returns raw audio bytes with the
format's media type (mp3 `audio/mpeg`, opus `audio/ogg`, …;
case-sensitive lookup, unknown formats fall back to
`application/octet-stream`, plus `cache-control: no-store`;
strict `Generate.SpeechRequest` payload — required `Model.Ref
{providerID, id, variant?}` model, non-empty text, string
optionals, numeric speed > 0; providers without a `base_url` fail
typed unavailable and `timestamps:true` is rejected); decisions
over chat completions with probability validation.
Tools: `generate_image` (foreground — divergence from upstream's
background job + synthetic notice; accepts up to 16 input images,
optional `aspect` validated against the upstream `width:height`
pattern and `resolution` size tier, forwarded as the provider size),
`classify` (decision model with chat fallback), `generate_video`
(registered only when a video-typed model exists; no Stark video
provider kind yet, so routes resolve-then-fail typed and the tool is
filtered out; upstream Meta Muse Video 2 / xAI video providers are
not ported). `POST /api/experimental/generate/transcription` accepts
`timestamps: "segment"|"word"`: whisper*/jeff-asr models return both
segments/words (diarize models segments only; other models fail
tagged `UnsupportedModelError` capability `media.timestamps`), the
multipart request uses `response_format=verbose_json` plus
`timestamp_granularities[]`, and the result includes `segments` and
`words` arrays of `{text,startSeconds,endSeconds}` only when asked.
Perplexity is registered as a second websearch provider
(integration `perplexity`, `PERPLEXITY_API_KEY` or key credential,
listed only while a non-empty key exists, POST
`https://api.perplexity.ai/search` max_results 8) and hosted
OpenCode Console HTTP 402 returns the upstream payment-required
message.

## Session assets

`GET /api/experimental/session/{id}/asset` (behind `session_asset`;
503 `ServiceUnavailableError` service `session_asset` while off,
404 tagged `SessionNotFoundError`) lists the images, videos, audio
files and documents a session shows: query `type` (repeatable
image/video/audio/document), `order` asc|desc, `counts`, `source`
user/tool/generated/reply/written, `messageID`, `distinct`, positive
`limit` (default 100, no upper bound), `cursor` `seq.position`; the
response is `{data, cursor:{next?}, counts?}` with counts over the
post-distinct set before the type filter. `Info` carries `id`
(`<messageID>:file:<i>` / `:attachment:<i>` / `:tool:<callID>:<i>` /
`:read:<callID>` / `:generated:<i>` / `:text:<part>:<i>` /
`:written:<callID>`), `sessionID`, `messageID`, `callID?`, `source`,
`type`, `mime`, `name?`, `key`, `blobID?`, `path?`, `environmentID?`,
`bytes?`, `text?`, `time{created,updated}`. Extraction covers user
files and metadata attachments, generated-save notices (synthetic and
generate tool outputs), completed `read` documents, `write` outputs,
and media paths named in finished reply text (backtick/quote/link/
word mentions with `file://`, `~/` and relative resolution, fenced
code skipped). DIVERGES FROM vendor/opencode
(packages/core/src/session/asset.ts): the index is rebuilt per
request from canonical rollout messages rather than a `session_asset`
table, so there are no durable `session.asset.*` events,
`time.updated` equals `time.created`, `size{durationMs}` media
metadata is omitted, `blobID` is Stark's content hash, and staged
reverts hide rows at/after the boundary without event invalidation.

## Machines

Behind the `machines` flag (routes registered only when it is on
at startup): `GET|POST /api/experimental/machine` (add returns an
upstream-shaped join string `ocjoin_<base64url JSON{v,home,secret,
expires,reach}>`; duplicate paired names conflict 409 unless
`replace`), `DELETE /{name}`, `POST /{name}/update` (503 offline),
and file endpoints `POST /file/ticket` / `GET /file/read` /
`GET /file/list`.
Machine paths parse as `{machine}:/abs`, `{machine}:~/…`,
`win:C:/…`, `wrk_<id>:/…`, or plain absolute/`~/` local paths.
Tickets are single-path, 1-hour, validated in the read handler
(the auth middleware exempts the ticket read path narrowly);
reads serve ETag/Last-Modified and single-range requests,
including over a live worker link (fs stat/read/list RPCs).

Worker link (`GET /api/experimental/machine/link`, binary-only
WebSocket, 65,535-byte frames; takes no server password — auth
middleware exempts the upgrade): Noise_XX_25519_AESGCM_SHA256
handshake with prologue `opencode-link-v1`; the home proves its
Ed25519 key by signing `HOME || home-static || h1`, the worker
proves its key with `MACHINE || worker-static || h2` plus the
flag byte and 32-byte join secret (zeros for reconnects). A paired
key reconnects; an unknown key pairs only with a valid unexpired
join secret (matching the pending invite's stored
sha256(secret) base64url digest, spent on the first presenting try;
legacy slice-A invite hashes are not accepted). The
home's first transport message is the welcome name (upstream slug
rules). Rekeying every 2^20 messages both directions; framed
messages split at 65,518-byte pieces (0x01 more / 0x00 final,
160 MiB cap). The worker's first framed message must be a valid
hello (`protocol`, `os`, `arch`, `home`, `instance`, `processes`);
protocol outside 3–4 gets the best-effort `hello-refused`
protocol-mismatch hint (with `recommendedVersion` only when the
worker protocol is below 3), other
shapes close silently. Status renders online (hello
os/arch/version), incompatible (last refusal), offline (paired),
unpaired. Home identity: raw 32-byte seed at
`.deep_agents/machine/home-key` (0o700/0o600, never replaced).
Protocol 4 (mux-v1) links run the binary channel multiplexer
(`machine_mux`): settings exchange with control credit deltas,
control channel JSON messages with MSG_END reassembly and
half-window updates, dynamic bulk channels with per-channel
credit budgets and DRR tier scheduling, reset tombstones,
GOAWAY draining, plus resumable-snapshot / cipher-resume primitives
(no server path persists or restores a resumed link yet). Driver file operations
use `bulk-read`/`bulk-write` channels on mux links for files over
64 KiB (and all unbounded reads/streams): `bulk-read` acks carry
`FileInfo`, buffered reads cap at 64 MiB (16 MiB on workerd
budgets), `bulk-write` sends an outcome JSON as `DATA(MSG_END |
FIN)`, and failures reset the channel; smaller operations ride
control-channel JSON. Peer links are brokered by the home: on-demand
`peer-accept`/`peer-connect` links keyed by both paired machine keys,
`peer-receive`/`peer-send` file copies (with revoke on failure or
interruption, no revoke on lost answer), `peer-allow`/`peer-forward`
port forwards with id tracking, `peer-revoke`, `peer-close` and
worker-reported `peer-closed`; hello `links` are reused and links
ended while a worker was away are closed on reconnect. Native Iroh
reach/relay transport (`machine_iroh`, same `iroh` crate the upstream
`@number0/iroh` binding wraps): the home binds an Iroh endpoint with
the home Ed25519 seed as its secret key, ALPN `opencode-link/1`, and
`experimental.machine_relays` relay configuration (unset = n0 public
relays, `false`/`[]` = direct UDP only, URL list = custom relays).
The endpoint binds lazily on the first join string, and at start when
machines already exist; bind failure logs once and falls back to
URL-only join reach. Each incoming QUIC bi-stream carries 2-byte
big-endian length-prefixed Noise link frames (64 KiB reads, 60s send
stall closes the connection with code 1008, 10s connect/stream
deadlines, 32 concurrent handshakes—released after hello—and a 5s
`hello-refused` send-stream flush). Join reach keeps explicit URLs
first and appends `{type:"iroh"}` (plus `relays` for custom relay
lists); payload reach still requires URL entries. Online machine
status reports `connection` from live path snapshots
(`{type:"iroh", route:{path:"direct"|"relayed", rtt}}`, selected
path else direct before relayed then lowest RTT), and mux-v1 sessions
opened on relayed Iroh routes use the relayed bulk payload/credit
budget.

Machine driver + tools (same flag): a process driver tracks
per-machine processes (`started` pid settling, `failed`
start/attach/kill recovery rules, output offsets with gap
re-attach on exit, `release` on exit, kill with 3s force
escalation, stdin writes ≤64KiB chunks with pending guard,
15s start grace then Unknown). Instance change on reconnect
fails tracked processes `Restarted`; same instance re-attaches
from delivered offsets (attach messages are sent by the link
handler after registration). Tools: `machine_list` (Info list),
`machine_copy`/`machine_move` (two paired machines copy over the
peer link; transfers with this server stream through it under the live
transfer policy: direct links 4 MiB chunks, public Iroh relays 64 KiB
and one home-global read/write permit per direction, custom relays
256 KiB and four permits, re-evaluated on route failover; sources
stream natively over mux `bulk-read` or 64 KiB local reads when the
target has a write stream, else non-relayed remote sources read ahead
first 256 KiB then doubling to 1 MiB with three reads in flight while
relayed pagination follows the policy chunk size; target write streams
are `bulk-write` over mux or local staged `0600`/`0666` sibling temp
with existing Unix mode preservation and atomic rename, and non-mux
targets use per-chunk gated write/append into a sibling temp then
atomic move; empty files create zero-byte targets; temp removed on
failure; source removed on move; broker approval for external
endpoints), `machine_forward`/`machine_unforward`
(`machine_forward` permission action with resource `"from to"`,
peers exchange `peer-allow`/`peer-forward`, unforward revokes both
ends), `cd` (session cwd override in plugin_kv `opencode.session`,
applied from the next step — the run loop re-reads it each step;
instruction selection and relative tool paths honor it; machine
targets validated by fs stat with upstream texts, store errors
surface as `Unable to change working directory to …`).
Shell routing: when the shell tool's workdir (explicit or the
session cwd) names a live machine, the command runs there via
the driver (`<shell> -c <command>` argv, hello shell defaulting
to `sh`; policy preparation stays in the tools layer; env =
session overlay without secrets — the worker injects its own);
foreground races completion/cancel/timeout exactly like local
shell, background/timeout detach with `<background-result>`
notification. Link failover follows upstream `connect`: a
restarted instance loses the superseded link and every draining
link at once; a same-instance replacement with pending RPCs or
open mux channels drains make-before-break (GOAWAY Superseded
`link superseded`, 5s grace, pending entries tagged by
connection and failed only for the draining link; the serve loop
lingers until its next message or carrier end after the grace
fires, where upstream interrupts the stream at once). Machine
removal also loses draining links. Peer links this home ended
while a worker was away are replayed as spawned `peer-close`
requests after connection registration rather than synchronously
inside `connect` (end state equivalent; first RPC ordering can
differ). Divergences: approvals ride
the broker question instead of permission rules (machine_forward
uses the canonical asker when attached), `cd` external
authorization is not enforced (documented); machine shell env
merges the session overlay (per-spawn Stark vars win) but does
not forward caller `env_extra`. The worker client's pull-mode
and stdio surfaces (`worker-client.ts`: `serveDirect` dialing
and `ssh ... opencode-worker stdio` framing) are not ported —
upstream callers are SDK-side workspace drivers, no home-server
route uses them.

Client-hosted MCP attach: `POST /api/experimental/client-mcp/token`
(header `x-opencode-ticket: 1` + origin check) mints a single-use
60s ticket; `GET /api/experimental/client-mcp?name=&ticket=`
upgrades to a WebSocket carrying one JSON-RPC message per text
frame (binary frames decoded as UTF-8; invalid frames dropped).
The named server's tools/resources/prompts/skills serve while
the socket is open, stacking over same-name attaches/configured
servers and restoring the previous entry on disconnect. The auth
middleware exempts only the ticket-carrying upgrade path.

MCP Apps (flag `mcp_apps`): with the flag on, the client declares
the `io.modelcontextprotocol/ui` extension, tool specs carry
their `_meta` beside `function`, and tools whose app visibility
excludes `model` are hidden from the model surface.
`POST /api/experimental/mcp/{server}/app/resource` reads app
resources (`ui://` without approval; others broker-approved)
and `.../app/call` calls app-visible tools after broker
approval, returning the `AppCallResult` shape. Both 403 when
the flag is off.

## Plugin RPC

`POST /api/rpc/{rpcID}/{method}` with body `{input}` dispatches to
the currently registered definition (upstream `rpc.call`; success
`{output}`, failures carry upstream `_tag`/`type`/`message` with
400 for `rpc.*` client errors and 500 for `rpc.internal`). The
registry is process-global with last-registration-wins and
explicit dispose; internal definitions register at startup (no
activation wait — the async-load law). Definition events publish
as `rpc.<id>.<event>` on the owning session's event stream.
Declared-error schemas are not validated yet (handlers return typed
failures verbatim).

## Internal plugins

Stark ports upstream internal plugins as compiled Rust built-ins
(`stark-core/src/plugins.rs`), in upstream `internal.ts` order:
optimize (OpenAI/GPT-6.2/Astra override templates, Anthropic/Meta
append templates, Arcee/Trinity override — verbatim .txt assets,
skipped when the agent defines its own system text, which now
actually replaces the base prompt), verbosity (`text_verbosity=low`
for supported OpenAI/Azure/gateway models → chat-completions
`verbosity` field; model/variant settings win), identity
(`# Your Model` part after the base), goal (v2.6 rewrite: `/goal`
command via the session command route — unquoted
`set | pause | resume | clear`, ≤4,000-char objective, monotonic
`updatedAt` revision on pause/resume/continue/settle, kickoff
synthetic `Goal: …` with description unless prompt attachments
present, in which case the kickoff is admitted as a prompt row with
metadata `{source:"goal", goalID}`; root fallback title replacement
only (`New Chat`/`New session`/timestamped fallback titles);
state in `plugin_kv` under `session:<id>`; startup sweep pauses
active goals from an earlier boot and drops deleted sessions'
goals; state readable via the `opencode.goal` RPC `get` — every write
publishes `rpc.opencode.goal.changed` `{sessionID, goal}` on the
session's event stream; `experimental.step` hook records one durable
hidden synthetic reminder (`metadata:{source:"goal",goalID,reminder:true}`,
no description) after a compaction that left the round without the
objective block — detection is the latest assistant/completed
compaction being a compaction, visibility is checked against
replayed context, and it respects pending goal inbox items, boot and
revision; the reminder stays in history so steps, reviews,
continuations and generate calls share the same prefix; `experimental.idle`
judge scans stored rollout messages back to the latest goal
marker, collects that round's user messages (2,000-char shared
excerpt budget, oldest first), counts assistant tool calls and
completed compactions as progress, passes the session's own running
shell jobs as `background` (offering `wait` only then) and offers
`paused` only when the round has user messages (with the pause rule
text); one retry on unusable/unoffered verdicts, context overflow
compacts once per goal revision then pauses `The goal reviewer's
request is too large for the model`; a pending inbox row admitted
while judging drops the verdict; continued rounds increment rounds
and stalls (3 consecutive same-normalized-reason or no-progress
rounds pause `Not making progress: …`), 50-round cap pauses, and
errors pause `The goal stopped after an error`; pauses on user
stop/failure/restart; `session.inbox.cancelled` and
`session.revert.committed` reconcile/drop goals whose kickoff marker
is gone when nothing is pending; `session.deleted` removes state;
the 30-minute wait-limit timer arms on execution success (and
`touch` on step started/ended restarts a watched ancestor of the
acting session)), warming (decision port; per-session
keep-alive loops restarted on each request), home-memory
(flag-gated reference source + workspace dirs; hourly tick runs
daily maintenance: root conversations since the watermark are
transcribed (upstream cut/limit rules) into an admitted
maintenance-session prompt, watermark advancing only on
acceptance), fork-notice (parked synthetic — never starts a run by
itself; delivered when a later run triggers, upstream `resume:false`).

Documented divergences: external JS plugins load via the QuickJS
host (`stark-js-host`, activated from `stark-server`'s
`permissions.rs`); host domains exposed are `tool`, `storage`,
`options`, `location`, `plugin.list`, `app`, `ctx.session.form`
(over the FormService bridge), `permission`
(list/get/reply/assert; `permission.hook` throws explicitly —
permission.evaluate hooks are not consulted), `credential.activate`
and read/list `agent`, `model`, `provider`,
`mcp`, `reference`, `skill` — remaining domains (`event`,
`command`, `session` beyond `form`, `shell`, `rpc`, `worktree`,
`vcs`, `websearch`, `integration`, `aisdk`, `experimental`,
`generate`) and transform/reload members of the read domains
still throw "not available"; the goal
judge's background list is this session's running
shells (offering `wait` only while one runs) and idle returns
early while the session's own subagent/image/video/codemode job is
running (job registry + own-child fallback); the 30-minute
wait-limit timer arms on execution success, is removed on execution
start/delete, is re-armed by descendant step activity (`touch`), and
settles only the goal revision captured at arm time; warming pings are
single-message (no session context) and the cache-miss stop is
skipped (Stark usage has cache reads but no cache-write count).

## Cross-session, wait/cancel and worktree tools

Model tools `opencode.session.create` and `opencode.session.prompt`
port upstream `tool/plugin/cross-session.ts` and are exposed
unconditionally to local sessions (upstream removed the
`session_tools` flag; Stark is always a local environment). Create
resolves its optional `directory` against the calling session's
directory (existing directories only; `~` supported), resolves a
runnable agent through workspace routing when omitted (missing or
hidden targets are refused with `Agent <name> can't run a session.`;
an omitted name renders as `default` in that message), validates
`providerID/modelID[#variant]` with upstream `Model.resolveRef`
reasons (non-chat kinds refused), copies the caller's permissions,
creates an independent session, and optionally delivers the initial
prompt. Prompt admits through the durable inbox with metadata
`{sessionOrigin:{sessionID:<caller>}}` and maps `queue` to queued
delivery or steer by default; it no longer refuses subagent or
ancestor targets (upstream removed both refusals). Both refuse
callers at the configured `experimental.subagent_depth` limit
(default 2) with `Subagent depth limit reached (N), so this session
can't reach other sessions. Put the result in your final response
instead.` Messages carrying `sessionOrigin` metadata get the user
notice `[From session <id> — respond normally here, do not reply
back unless asked]` prepended whenever LLM history is assembled
(context, compaction, generate and live steer/follow-up paths); the
notice survives reloads via persisted message metadata.

`opencode.session.interrupt` `{sessionID}` interrupts a session
through the server stop tree (`stop_tree`: jobs, inbox, runs and
descendants to quiescence) and refuses the caller or an ancestor
(`A session can't interrupt itself or a session above it`).
`cancel` `{ids}` (registered while `full_codemode` is enabled) and
`wait` `{}` (registered only when `full_codemode && codemode_wait &&
!subagent_join`) port upstream `tool/plugin/{cancel,wait}.ts`:
cancel stops caller-owned running shell/codemode jobs or child
subagent sessions (under `subagent_join` it also treats pending
promotable inbox prompts and subtree/own running jobs as busy) and
returns upstream `{Cancelled|had already
finished|No running background work}` lines; wait polls running jobs
for up to 4.5 minutes (`STARK_WAIT_MAX_MS` test hook), claims
queued background-result notices inline, wakes early on steering
user/automation inbox items, and renders the upstream job text.
`write` was restored to the frozen contract (63→67 tools with
interrupt/cancel/wait/list_mcp_events): `{path,content}` creates
missing parent directories, preserves an existing UTF-8 BOM, runs
the first matching formatter, gates `edit`, and answers
`Created/Wrote file successfully: <resource>` with a `files` diff in
metadata. Divergences:
upstream's agent `mode: "subagent"` category has no Stark
equivalent (hidden agents are refused instead); agent/model/session/
prompt work runs through a server-installed host hook; wait's
inline-result claiming only recognises notices that carry a
job/shell/child id in inbox metadata.

`opencode.worktree_create` `{name}`, `opencode.worktree_list` `{}`
and `opencode.worktree_remove` `{directory, force?}` port upstream
`opencode.ts` worktree tools over the session repository via the git
CLI: named detached worktrees are created under
`.deep_agents/worktree/<first 6 chars of workspace id>` with `-2…-10`
collision suffixes (`{directory}` output; content `Created worktree
in <dir>.`); list reads `git worktree list --porcelain` (main
checkout without strategy, linked worktrees `strategy: "git"`);
remove resolves relative/absolute paths from the session location
directory, gates an `edit` permission assertion over the forward-slash
directory, refuses non-worktrees of the project and dirty worktrees
without `force`, and uses upstream `removeFailure` messages. They are
exposed unconditionally (Stark has no non-local environment).
Divergence: these tools do not read or update the server's
`.deep_agents/worktree-inventory.json` nor publish `worktree.updated`
(they are git-live views; the REST worktree routes above still own
the inventory).

## Projects and worktrees

`GET /api/project[?archived=true|false]` lists Stark workspaces in
upstream `Info` shape (`id`, `canonical`, `vcs`, `name`, `icon{override,color}`,
`commands{start}`, `time{created,updated,active,archived?}`,
`sandboxes` — always `[]`, matching upstream's never-populated
column), ordered by `time.active` desc then id asc; archived rows
are excluded unless `archived=true`, and any other `archived` value
is a 400 `InvalidRequestError`. `PATCH /api/project/{projectID}`
applies upstream `project.update` semantics: fields absent are
untouched, empty string clears `name`/`icon.*`/`commands.start`
(whitespace stored verbatim), `canonical` must be an absolute path,
`time.updated` bumps on every update, and `project.updated` (full
Info) is published on the global feed. Unknown projects return the
upstream tagged shape (404 `_tag: ProjectNotFoundError` with
`projectID`/`message`); validation failures are 400
`_tag: InvalidRequestError` with `message`/`field`.

Worktrees mirror upstream `worktree.list/create/remove/refresh`:
saved inventory in `.deep_agents/worktree-inventory.json` (rows
`{directory, strategy?}`, newest first; corrupt files fail closed
with 500 rather than being overwritten). Create requires a valid
git source (canonical checkout — lazily seeded once a repository
backs it — or a saved row), defaults the parent to
`.deep_agents/worktree/<first 6 of project id>`, names destinations
with upstream's adjective-noun slug when `name` is absent, suffixes
`-2…-10` on collision (then `Worktree destination already exists`),
detaches at `branch` (default `HEAD`, schema-validated), runs the
project's `commands.start` setup synchronously with
`OPENCODE_WORKTREE_BASE`/`OPENCODE_WORKTREE_PATH` env, rolls back
(git force-remove + row removal) on setup failure with upstream's
`Command failed (exit N): …` message, and publishes
`worktree.updated {projectID}` whenever the inventory changes.
Remove requires an explicit boolean `force`; dirty linked
worktrees fail with `forceRequired: true` (the boolean is always
encoded for git failures, `false` when clean-operation errors
occur), missing-repository rows discard only under `force`, and
rows under unknown strategies are refused, never deleted. Refresh
prunes vanished rows and, only when the canonical checkout exists,
discovers git worktrees from the canonical + strategy-less roots
(main checkout strategy-less, linked rows `strategy: "git"`;
claims never overwrite an existing strategy or `time_created`).

Documented divergences (also inline in `projects.rs`): only the
git strategy exists (no plugin strategies); inventory lives in a
JSON file instead of the project database and default parent is
under `.deep_agents/worktree/` (a configured `worktree.directory`
is ignored); project archival is not sweep-driven;
`time.active` derives from latest chat activity instead of
throttled `project.activate` (no `project.updated` on activate);
discovered `icon.url` is not computed; `Info.vcs` is recomputed
from filesystem markers per request instead of stored
resolve-time state; rows seed lazily at list/create instead of at
resolve; project ids are Stark per-folder workspace ids, so clones
do not merge into one upstream project.

## Config watcher

A background task polls the config signature (providers file,
provider keys, agent files, global documents + explicit config
file, and the MCP servers file under the harness root) and
publishes `config.updated` (`{}` data) to the global event feed
on change; polling `revision()` also reloads config state and
the global flags layer. Upstream uses filesystem watches with
100ms debounce and deep-equal publish gating over a larger
discovery set; Stark's stamp-based signature can publish on
content-identical rewrites/touches and can miss
mtime-preserved same-length edits. Excluded layers: per-workspace
project documents (read fresh per request) and skills/commands
directories. Credential switches land in the keys file and are
covered by the signature. Granular
`agent.updated`/`provider.updated`/`model.updated`/
`command.updated` events are published by their owning domains
upstream on config change — Stark emits none of them yet (the
watcher emitting only `config.updated` matches upstream's
reload; the domain projections are a separate gap).

## Media blobs

User images externalize at record time when the `media_blob`
flag is on (upstream `SessionBlob.externalize`): inline data
URLs become `media:{sha256}` refs in the rollout (text/plain
and directory mimes stay inline), with `blob_ref` rows linking
session/message/ordinal to the hash. Loads hydrate refs back to
inline data for the model (missing blobs read as
`[media unavailable: …]` text); message projection describes
files without bytes (`{mime, uri, source}` for refs, `{mime,
data, source}` inline). The media content route serves only
referenced blobs (tagged `FileNotFoundError` 404 otherwise) and
blob delete refuses while referenced (tagged `ConflictError`
409); refs release on session delete and revert, and rebuild
from the rollout on fork/import. Divergences: blob ids are the
hash (no per-blob row id), hydration has no byte cache, and
tool-result media externalizes only through the user-message
image path (Stark tool outcomes are text-only).

## Browser tunnel

`GET /api/experimental/browser/tunnel` runs upstream's check
order (origin, WS upgrade, ticket-not-in-query, ticket header,
session/connection/protocol headers, ticket consume) with
empty 403s on failure (the auth layer bypasses pairing for
ticketed upgrades like upstream). Tickets are single-use,
30s-TTL (2048 pending max), bound to
location/session/connection/protocol/generation in the
process-global gateway (`browser_tunnel` module, producer API
for the attachment owner), resolved like upstream
(`location[directory]` query, else percent-decoded
`x-opencode-directory` header, else cwd; Stark's `?directory=`
remains a fallback) with lexical directory normalization on
both sides. A consumed ticket upgrades the WebSocket (frame
cap 66570 bytes) and hands it to the binding's upgrade
callback, with location validity checked after consumption
like upstream. Stark does not enforce upstream's `ses` session
id prefix (Stark session ids differ; mismatches still fail
closed without burning the ticket).
Non-upgrade requests get Axum's 426 from the
`WebSocketUpgrade` extractor before handler checks (upstream
answers empty 400/403). Native attachment owner (`browser_runtime`,
`browser_egress`, `browser_stream`): registers the
`experimental.browser` RPC definition with attach/state/command/
result and tunnel.ticket/grant/open/read/write/close; live
attachments carry per-session attempt generations, egress policy
(IP classification, DNS pins, hosts-file loopback aliases,
reserved ports, grants) and a 64-tunnel legacy pool; tunnel.ticket
mints single-use gateway tickets whose upgrade starts the binary
StreamMux server (stream-wire frame codec, per-stream credit
windows, round-robin DATA with control priority, 128 streams/32
pending connects/8 MiB per attachment caps, heartbeat, reset/
half-close, policy-checked TCP targets). Attachments grant the session's browser/skill permission rules
on attach (serialized with closes, 10s timeout), revoke them when
the attachment closes, keep the grant across replacements, and
store/reconcile stale grant-owner records in plugin KV; attach
waits for startup reconciliation. Attachments follow the upstream connection/request state machine
(`browser_machine`, ported from `plugin-browser/src/machine.ts`):
`attaching` -> `attached` -> `revoking` with serialized per-session
permission syncs (grant waits for an in-flight revoke; grant failure
or timeout revokes what may have been written; stale sync/attach
events are ignored), attachment replacement closes the old attachment
with `replaced` and revokes nothing of the replacement (replace while
attaching reuses the in-flight grant; old connections never receive
`attached` or dispatch requests), and pending browser requests are
tracked per attached connection with `command` returning the stored
command, `result` settling or ignoring late results, 60s timeout
settling with `[browser.timeout]` plus a cancel control, caller
interruption emitting cancel without settlement, and close/replace/
move/delete failing pending requests as possibly run without cancel.
Control events (`attached` with stream capability when enabled,
`command`, `cancel`) publish on the global event feed as
`rpc.experimental.browser.control`. Session move closes the attachment
and revokes its browser rules; session delete closes the attachment,
fails pending requests, removes its grant-owner record and leaves the
deleted row's rules alone. Child prompts revoke inherited browser
grant rules unless the child has its own attachment. OS hosts-file
loopback aliases load through a small identity/timestamp/size cache
(16 paths) coalesced per path, matching upstream `loadHostsLoopbackSet`.
The server's own bound HTTP port is registered as a reserved local
port. StreamMux bounds the WebSocket send buffer (default 256 KiB,
`max_ws_buffered_bytes`): DATA pauses while control frames still flow,
and the heartbeat sends both WebSocket pings and stream `PING` frames.
The attached desktop request path is wired into Stark's `browser_act`
tool: when the session has a live desktop attachment, actions
navigate/click/fill/type/press/extract/screenshot/close are translated
onto the attachment's `command`/`result` RPC (refs `@eN` use evaluate
ref scripts, CSS selectors use page evaluate scripts) and the remaining
actions use the native `agent-browser` CLI; with no attachment,
`browser_act` keeps its native CLI path. Ticket bindings carry a
location reference (canonical directory plus optional workspace id);
attachments bind to the session's workspace directory, and tunnel
upgrade consume compares both fields (`location[workspaceID]` query or
`x-opencode-workspace-id` header, optional). Divergences: RPC input
schema errors are surfaced as unavailable errors from manual
validation.

## Voice routes (canonical)

`GET /api/experimental/voice/models` lists custom realtime
models configured via model `settings.realtime` whose protocol
names a known engine (`openai-live`, `openai-realtime`,
`xai-realtime`, `gemini-live`); transports default to the
engine's and intersect with configured lists, availability
requires an endpoint (engine-provider match or
`settings.baseURL`) and a credential (`auth: "none"`,
`settings.apiKey`, or provider key), available ones first with
`default` set to the first available. Builtin engine offers
merge from the models.dev catalog (fetched from
`models.opencode.ai` experimental v2 API, 5-minute file cache
under `.deep_agents/cache/models-dev`, etag revalidation,
stale-on-error; override via `STARK_MODELS_DEV_URL`): voices
are catalog realtime models that speak audio and support tools;
engines with a provider credential or a direct-access matched
configured model list the matched customs, otherwise the
catalog voices list unavailable (newest first). Available
customs (excluding matched) come first, then builtin offers,
then unavailable customs. `voice.models` resolves
location first; `voice.session` validates payload, then
location (tagged `LocationNotFoundError` on bad directories).
`POST /api/experimental/voice/session` validates payload
shape and model support (`InvalidRequestError`: unsupported
model / transport mismatch), resolves access (endpoint from
`settings.baseURL` or the provider's `base_url`, required for
non-engine providers; provider key first, `settings.apiKey`
fallback, unless `realtime.auth: "none"`; model `headers` sent
on negotiation requests; missing keys answer tagged
`ServiceUnavailableError` with the upstream message), then
brokers the session per engine mirroring upstream
`Realtime.connect`: OpenAI Live `POST /live/sessions` (WebRTC
SDP answer), OpenAI Realtime ephemeral `client_secrets` or
direct WebSocket, WebRTC multipart SDP exchange at
`/realtime/calls`, xAI ephemeral/direct WebSocket, Gemini
`auth_tokens` (`x-goog-api-key`) issuing constrained WebSocket
URLs. Upstream failures are classified like upstream's
provider-error classifier (extracted provider message; rejected
signals — invalid-request codes, remaining 4xx, payload/context
limits, content policy — map to tagged `InvalidRequestError`;
auth/quota/rate-limit/server signals to tagged
`ServiceUnavailableError`, service = provider).
Stark's local TTS/ASR voice surface remains under `/api/voice/*`.

## Plugin routes

`GET /api/plugin` lists Stark's compiled builtin plugins
(`opencode.home-memory`, `opencode.goal` — both always listed
active; the home-memory flag gates its maintenance loop, not
its listing) followed by discovered external plugins in
upstream `Plugin.Info` shape inside the location envelope
(bad directories 404 with `LocationNotFoundError` before the
handler). Discovery scans the harness `.deep_agents/{plugin,
plugins}` directories (`.ts`/`.js` files and entrypoint-bearing
directories; empty/TUI-only dirs gate out) and global config
documents' `plugins` entries (legacy `plugin` first, tuple and
`{package}` object forms accepted, relative/`file://` targets
resolve against the document directory, absolute file targets
drop, selectors are no-ops, `-target` disables earlier entries
in place). Per-workspace plugin roots are not scanned (global
inventory model). Local plugins activate through the Stark JS
host (`stark-js-host`, QuickJS): promise-style
`export default {id, setup}` and Effect-style `{id, effect}`
definitions run with a host context (`tool.transform`/`list`/`hook`/
`reload` with `execute.before`/`execute.after`, `storage`, `options`,
`location`, `app`, `ctx.session.form`, `permission` list/get/reply/
assert, `credential.activate`, and read/list `agent`, `model`,
`provider`, `mcp`, `reference`, `skill`; `event`, `command`,
`session` beyond `form`, `shell`, `rpc`, `worktree`, `vcs`,
`websearch`, `integration`, `aisdk`, `experimental`, `generate`
and transform/reload members of the read domains throw "not
available"). Plugin tool execution contexts expose real
`signal` (reflects `ToolContext.cancel`: `aborted`, one-shot
`{type:"abort"}` listener dispatch at the next promise-pump
yield point — cooperative only, synchronous JS cannot be
interrupted) and `progress(update)` (emits a `tool_progress`
delta carrying the effective tool name and the update object
verbatim, replacing prior progress metadata), plus `messageID`/
`id` stamped from the run's tool call (`Tool.Context`).
`ctx.tool.reload()` replays `tool.transform` callbacks and
re-registers tools/overrides/removals/namespaces, restoring the
previous registrations on failure; `ctx.tool.hook` registrations
are not replayed and are dropped from dispatch after a successful
reload until re-registered (a failed reload restores them).
Effect-style plugins use a bundled `effect` shim (generators and
`Effect.fn`/`fnUntraced`, combinator coverage for catch/match/timeout/
provide/service/fork/schedule, Context services/references and
`Context.Service`, Layer dependency graphs (`provide`/`provideMerge`/
`merge`/`effectDiscard`), real Scope finalizers draining on host
unload, fibers/Deferred/Duration/Option/Either/Result/Exit,
async-iterable Stream helpers, and a pragmatic Schema builder with
filters (`isPattern`/`isBetween`/length bounds), optional/default
fields, records, `StructWithRest`, `TaggedError`, base64 bytes and
JSON codecs plus sync/effect/result/option decoders and encoders).
Tool `input`/`parameters` and `output` schemas accept plain JSON
Schema objects, and Effect Schema values are converted to JSON
Schema for advertised tool metadata (filters map to
pattern/length/numeric bounds, optional/default fields to
`required`/`default`, annotations to
`description`/`title`; raw or unconvertible Schema values fall
back to an open object schema). Cause fidelity follows upstream: `fail` vs `die` (sync/callback
throws) vs interrupt are distinct causes — `catchAll`/`match`/
`option`/`either` recover failures only, effects run through
`Effect.exit`/`matchCause`/`catchCause` receive `Fail`/`Die`/
`Interrupt` cause objects, `catchDefect` and `orDie` convert
between them — and `Schedule` drivers back real `retry`/`repeat`/
`schedule` (spaced/fixed/exponential/recurs/during, `max`/`min`
composites with AND/OR termination, `upTo`/`while`/`modifyDelay`/
`jittered` modifiers, `times`/`while`/`until` options, `toStep`),
with fibers interruptible at yield/sleep checkpoints
(`onInterrupt` finalizers run; a synchronous JS loop cannot be
preempted). Remaining gaps: full Effect semantics beyond this
surface, and host domains `event`/`command`/`session` (beyond
`form`)/`shell`/`rpc`/`worktree`/`vcs`/`websearch`/`integration`/
`aisdk`/`experimental`/`generate` plus transform/reload members of
the bridged read domains stay explicit throwing stubs. Tools join the model tool surface and
dispatch like built-ins; failures (invalid shape, setup/effect
throws, unsupported TypeScript syntax) list as `failed` with the
host error. TypeScript sources (`.ts`/`.tsx`/`.mts`/`.cts`) are
type-stripped before evaluation (annotations, interfaces,
generics, `as`/`satisfies`/non-null unwraps, type-only
imports, `implements`, modifier keywords removed via oxc AST
span splicing, result must re-parse as JS); enums, namespaces,
parameter properties, and decorators fail the load explicitly.
Package plugins install through the npm CLI into a
generationed cache under `.deep_agents/cache/npm` (upstream
layout and spec parsing for registry/git shapes; installs are
cached after the first, failures list `failed` with the
install error) and activate like locals with their installed
`version` in the source. Duplicate plugin ids list the later
one failed (and never register). Plugin tools dispatch through the same gates as
built-ins (agent allowlist, plan/read-only, Code Mode
partition), honor `options.codemode: false` (excluded from
programs) and `options.permission` (permission gate), and
`execute.before`/`execute.after` hooks wrap built-in calls too
(before: input mutation/tool rename; after: result/error
mutation). Editor `update` on a foreign tool wraps its execute
(the original remains callable via `ctx.tool.call`), and
editor `remove` on a foreign tool hides it from specs and
dispatch. Removing or disabling a plugin unregisters its
tools/hooks and runs its setup cleanup. Loads are
fingerprint-cached (including imported sibling files); a failed
reload retains the previous generation. `GET /api/plugin/gui?id=` serves the bundle
(`directory`, `manifest`, `revision`, `options`) of an active
plugin with a `plugin.toml` manifest, otherwise answers the
tagged `PluginNotFoundError` 404 for any id (including empty);
a missing `id` parameter is a plain 400.
`POST /api/plugin/check` merges `outdated: true` into a known
package's source when the registry/git remote reports a newer
revision (check failures leave the flags unset; payload
decode, then location, then a named unknown target answers
tagged `InvalidRequestError` field `target`), and
`POST /api/plugin/update` applies the same ordering: unknown
targets are field-`targets` invalid requests, known package
targets reinstall prefer-online into a new cache generation
(failures aggregated as tagged `ServiceUnavailableError` service
`plugin`), and an empty list is a 204 no-op once location
resolves.

## Forms

`FormService` ports upstream `Form.Service`: create/ask/get/list/
state/reply/cancel/close with field validation (unknown fields,
required/`when`-active gating, per-type format/pattern/range/
option checks) and answer validation at reply, pending forms
held in memory with 10-minute settled retention, and
session-delete/shutdown settlement as cancelled. Stark runs one
process-global form service (upstream is per-location; a session
move settles its forms like source-location teardown). Reply/
cancel publish before settling state; publish failure cannot
roll back in Stark (broadcast emit is infallible). Events
`form.created` (`{form}`), `form.replied` (`{id, sessionID,
answer}`), and `form.cancelled` (`{id, sessionID}`) publish on
the owning session's streams. Canonical HTTP surfaces:
`GET /api/form` (location envelope, pending forms only) and the
session-scoped routes `GET|POST /api/session/{id}/form`,
`GET|DELETE …/form/{form_id}` (cancel takes `?message=`), and
`POST …/form/{form_id}/reply`. `GET|POST /api/session/{id}/form`
answer `{data: Form.Info[]}` / `{data: Form.Info}`,
`GET …/form/{form_id}` answers `{data: Form.Info + state}`, and
`POST …/form/{form_id}/reply` and `DELETE …/form/{form_id}?message=`
answer 204 with no body, with upstream's tagged
`FormNotFoundError`/`FormAlreadySettledError`/
`FormInvalidAnswerError` (create conflicts map to
`ConflictError`, field validation to `InvalidRequestError`).
Reply payloads are decoded first: a missing or non-object
`answer` is `400 InvalidRequestError` (field `answer`) before the
session/form ownership checks, like upstream's payload decode.
`ask` is exposed to JS plugins: `stark-server` installs a
`ServerFormBridge` over the process-global `FormService` at
startup, and `stark-js-host` exposes upstream's
`ctx.session.form` (`list({sessionID})`, `create({id?,
sessionID, title, metadata?, fields})`, `get({sessionID,
formID})` returning `Form.Info` plus `state`, `reply(...)`,
`cancel(...)`; ownership mismatch reads as `Form.NotFoundError`),
plus a Stark extension `ask({id?, sessionID, title, metadata?,
fields})` returning a promise for the terminal state. Bridge
errors carry upstream `Form.*Error` tags (`Form.NotFoundError`,
`Form.AlreadySettledError`, `Form.AlreadyExistsError`,
`Form.InvalidAnswerError`, `Form.InvalidFormError`;
interrupted asks map to `Form.InterruptedError`). Long-lived asks
use a pending-promise pump that releases the plugin runtime lock
between polls; cancellation tokens cancel asks on plugin cleanup
or owning-call failure. Upstream has no top-level `ctx.form`, so
only `ctx.session.form` is exposed; other `ctx.session` members
remain throwing stubs. MCP elicitation migration is queued (Stark
elicitation still routes through the question broker) and the
`question` tool keeps its divergent broker path for now. The list route accepts
Stark's flat `directory=` parameter (not upstream's canonical
`location[directory]`/header, which are ignored) and echoes
`project` in the location envelope; an explicitly named
nonexistent directory 404s.

## PTY websocket (canonical)

`POST /api/pty/{ptyID}/connect-token` (custom
`x-opencode-ticket: 1` header + origin policy, else tagged 403)
mints a single-use 60s ticket in the location envelope;
`GET /api/pty/{ptyID}/connect` upgrades to a websocket speaking
upstream's ephemeral protocol: raw text replay chunks (64Ki
char bounds) followed by one binary meta frame (`0x00` + JSON
`{cursor}`), live output as text frames, client text/binary
input written to the process (invalid UTF-8 binary dropped).
A missing PTY 404s before the upgrade; an exited-but-retained
PTY upgrades then closes 4404 (`session exited`); process exit
or removal while attached closes 1000. The `cursor` query
(single occurrence, JS `Number()` + safe-integer parse) resumes
replay (`-1` = current end). Tickets are scoped to
`{kind}:{ptyID}` only (Stark's single-location server; no
directory/workspace scoping) and are consumed only on a scope
match (wrong-scope presentation does not burn the ticket); a
ticketed connect bypasses Stark's pairing auth like upstream's
authorization layer. Divergences: the mint route takes Stark's
flat `directory=` parameter, echoes an extra `project` field in
the location envelope, and checks location after the PTY; the
ring cursor counts bytes, not UTF-16 units (ASCII-identical);
replay chunks bound chars, not UTF-16 units; `pty_origin_allowed`
compares port-stripped hosts; non-upgrade requests get Axum's
426 before handler checks run; no location-hold 1012 shutdown
close. The divergent REST write/output routes remain for
existing Stark clients.

## Upstream sync notes (1b0a3af3)

The vendor pin moved from `f3fc5c1` to dev `1b0a3af3` (v2.6.0/v2.6.1
Rune release window). Backend-relevant changes ported: flag registry
resync (upstream 29 keys; `session_tools`/`mcp_skills`/`mcp_events`
removed and their features now unconditional, `codemode_wait`,
`subagent_join`, `idle_compaction`, `identity_status`, `session_asset`,
`no_project` added; `/api/experimental/flag` now reports only
`ConfigFlag.ui`); `session.generate` files/skills; transcription
segment/word timings; `generate_image` 16 refs + aspect/resolution;
`location.scratch` + `no_project` (scratch folders resolve to hidden
persistent `scratch-<uuid>` project ids filtered from project lists
and updates); location reload/evict cancel pending permissions and
forms and publish `location.shutdown`; session asset endpoint; revert
metadata-only stage omits the snapshot and VCS full context clamps to
1,000,000; session stats empty project filter; warming auto-skip when
the full cache TTL covers the window; automation synthetic steer
notices/event prompt fencing/creator-session view/unchanged-trigger
reauth skip; Perplexity websearch provider + hosted 402 text;
`grep` defaults to 100 hits and honors `literal`, `caseSensitive` and
`limit` (schema/description/documentation match upstream); built-in
`report` skill adds headless/SSH guidance and Trinity's tool-guidance
placeholder matches upstream order;
structured MCP error prefers `structuredContent` in Code Mode and
MCP catalog listings plus resource reads retry transient failures
(two more attempts, 250ms/1s); Code Mode durable
state uses `RUN_STATE_FORMAT = "run-state/1"` and the new execute
contract text; MCP skills/events unconditional; question guidance;
Console remote config allow-list extended (model/default_agent/
compaction/tool_output/media/warming/agents with per-rule permission
filtering and allow-rule removal); Console OAuth credential removal
revokes its refresh token (5s best-effort). Tool contract grew to 67 tools
(write, cancel, wait, opencode.session.interrupt,
opencode.list_mcp_events; read-only spec filtering now uses the
inventory guard). Idle compaction end-of-turn timers/cold resume with
provider cache-TTL reporting; `subagent_join` persistent shells
(marker wording/schema, background/no-timeout, automation refusal,
job-row marker), wait-tool suppression, join quiescence in Code Mode
agents/workers, held reports for durable/synchronous subagents,
joined cancel busy checks and nested automation wake metadata are all
ported. Remaining upstream changes are the documented service
dispositions below (provider plugins/gateway discovery, Console
consumers for the new config keys, video providers, OIDC identities)
and the Rune UI parity work tracked in docs/ui-parity-ledger.md. Goal
judge/reminder rewrite and the block Code Mode
catalog/instructions port landed with the step hook and
stored-catalog legacy decoder noted above.

## Previous sync notes (f3fc5c1)

The vendor pin moved from `c02cfe4` to canonical `f3fc5c1`
(reference sync cherry-pick). Backend-relevant changes ported:
subagent delegation hides the spawn tool when the `subagent`
action is wholly denied or the depth limit (default now 2) is
reached; session create under a missing parent folder returns
the upstream FolderNotFound message as a 400; browser pairing
redirects to `/#pair=<code>` without consuming the code (JSON
clients redeem for a token). No-equivalent-surface items (no
code change): hosted-tool JSON-result replay markers and the
OpenAI `persistent` effort mapping (Stark applies model/variant
at run start), Responses-API audio
modality (no Stark Responses audio path), store subpath root
fallback (Stark sessions have no subpath), and the plugin
`experimental.step` hook (the Stark plugin hosts expose no step
hook).

## Remaining service dispositions

Audited against upstream `packages/core/src` top-level services:
features with no Stark counterpart are listed here as deliberate
dispositions (same behavior is either absent by design or covered
by a Stark-owned mechanism):

- Locations/environments: Stark has one local Location. Sessions
  run on the host, inside OS process-containment sandboxes, or on
  paired machines — there are no workspace-provider sandboxes, no
  workspace-scoped placements, and no per-Location service
  instances (flags, forms, permissions and the event hub are
  process-global); no 60-minute idle Location eviction (only the
  explicit `debug/location` evict).
- Leader election (`kv/lease.ts`, `LeaderLease`): single-process
  server, nothing to elect; automation leadership is trivial.
- Video generation service (`video-generation.ts`): absent until a
  Stark video provider kind exists (routes resolve-then-fail typed,
  `generate_video` is filtered out, no KV job records/polling).
- Image normalization (`image/`, Photon): no resizer and no
  `media.image` limit config; inline chat images are hard-capped
  (4 images / 2.5 MB each) and materialized files at 20 MiB.
- Provider plugins and the AI SDK runtime (`plugin/provider/*`,
  `aisdk*`, `provider-packages*`): not ported (Bedrock, Vertex,
  Azure, GitHub Copilot, Claude Agent, OpenRouter,
  OpenAI-subscription, etc.). Stark has one OpenAI-compatible
  provider client configured from `.deep_agents/config/providers.json`
  with no provider sign-in/OAuth, native protocol adapters or
  per-provider catalog discovery (`GET /api/provider` stays Stark's
  UI payload; Copilot/Modal model catalogs are not ported). The new
  gateway discovery plugin surfaces, Bifrost input limits, provider
  TLS client certificates and identity-header auth are likewise not
  ported; Console remote `model`/`agents`/`compaction`/`tool_output`/
  `media` keys are sanitized into the integration document but only
  `warming` has a Stark runtime consumer today. `identity_status`
  (OIDC sign-in-required reporting) is unported with generic OIDC.
- Ripgrep binary management: no bundled or downloaded ripgrep;
  content search uses the host `rg` when on PATH and otherwise an
  in-process gitignore walker + regex fallback. `glob` uses
  Codex/Nucleo ranking; no fff fuzzy-finder index (`find` uses a
  subsequence scorer).
- OpenAI Chat mid-turn native system updates (`capabilities.systemUpdates`),
  `reasoning_details` replay on model switch, and the SDK's queue/refine
  media status preview fields are not modeled: Stark lowers system
  updates as wrapped user messages and does not replay reasoning
  between turns (see the thinking-signatures entry above).
- models.dev catalog: used only for the builtin voice offers
  (5-minute file cache, etag, stale-on-error); no bundled snapshot
  (offline ⇒ no builtin voices), provider/model catalogs come from
  `providers.json`, and models.dev pricing/capabilities/speeds/
  promotions/declared default variants are not modeled.
- Generic OIDC identities plus upstream's legacy `account*` tables:
  not implemented. The remote-MCP `identity` field is accepted and
  stored but ignored (no OAuth integration is registered for such
  servers); Console identity stays bespoke.
- Shared fused TTL cache (`shared-cache.ts`): no generic stale-on-
  error single-flight layer; caches are feature-local.
- Managed-policy statements: only the document-policy
  `experimental.server.pair` deny is honored (earliest-loaded
  wins); all other managed-policy actions (`tool.use`,
  `experimental.tool.auto`, `experimental.permission.save`,
  `integration.use`, `provider.use`, `mcp.use`, `skill.use`,
  `websearch.use`) and plugin `permission.evaluate` hooks are not
  enforced.
- Thinking signatures / reasoning replay: no per-part native
  metadata or signed-thinking replay, and no route-level
  `requireSignature` learning (`ThinkingSignature`); reasoning is
  not replayed across turns (rollout Reasoning items are ignored by
  history lowering); within a live run it is appended only to the
  in-flight messages as plain assistant text.
- Provider cache affinity: parent-chat fallback only (no
  fork-source chain); gateway affinity headers are sent only in
  `opencode` mode and there is no `prompt_cache_key` request body.
- Media-limit learning (`session/media-limit.ts`): provider
  media-count/byte caps are not learned; rejections classify to
  `provider.media-limit` and the request is not adaptively trimmed
  (fixed inline caps only).
- Media/persistence edge items: no password-protected PDF
  detection during media admission; no full legacy `v1/config`
  migration pipeline (stark-config covers common legacy aliases).

## Invariants

- One chat has at most one live run.
- The durable ordinal is the only replay cursor.
- Canonical model history is the rollout JSONL; SQLite messages are the UI
  projection.
- Live delivery is best-effort; durable replay is authoritative.
