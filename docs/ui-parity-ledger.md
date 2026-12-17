# UI parity ledger — canonical OpenCode transcript in Stark

Stark's chat transcript is **byte-identical OpenCode code**, not a lookalike.
This ledger records the pin, the mechanism, every Stark-side adapter, and
every backend contract gap. Nothing here may silently drift: update this
file in the same commit as any change it describes.

## Pin

| Item | Value |
|---|---|
| Reference repo | `anomalyco/opencode` `dev` |
| Pinned commit (`vendor/opencode` gitlink) | `1b0a3af3b35fec28b7dc45288116f91a344a8a05` |
| Rune desktop root | `vendor/opencode/packages/desktop/` |
| Rune rev (reference + `desktop-rune`) | `867889bac9ed5d1a665f2fe2480d0469c8a65cc6` |
| Parity check | `scripts/check-rune-ui.ps1` |

## Mechanism (why there is no copied fork)

`desktop-rune/crates/stark-rune-app` path-depends on the canonical crates
inside the pinned submodule:

- `vendor/opencode/packages/desktop/crates/session-view` — the whole
  transcript timeline (turn folding, reasoning rows, tool/shell/diff cards,
  subagent rows, markdown, working tail, jump-to-latest, virtualization).
- `vendor/opencode/packages/desktop/crates/opencode-kit` — canonical
  `Transcript`/`Message`/`Assistant`/`Part`/`ToolPayload` model + wire parsers.
- `vendor/opencode/packages/desktop/crates/opencode-ui` — palette/themes/icons
  and UI primitives the timeline is built from.
- `vendor/opencode/packages/desktop/features/find` (`opencode-feature-find`)
  — canonical session Find (⌘F bar, incremental transcript index, match
  highlights for user bubbles and assistant markdown, hover match previews).
- `vendor/opencode/packages/desktop/features/timeline-extras`
  (`opencode-feature-timeline-extras`) — canonical todo pill/panel
  (`todos` over `TodosHost`).
- `vendor/opencode/packages/desktop/features/history`
  (`opencode-feature-history`) — canonical message navigation +
  Jump-to-message dialog (`message_nav` over `MessageNavHost`), fork,
  fork-origin breadcrumb, prompt hover actions/right-click menu, and the
  rewind machine (server-backed since gap 11 landed).
- `vendor/opencode/packages/desktop/crates/opencode-kernel` — host traits
  (`AppEnv`) the feature crates build on.

Their own path deps (`opencode-runtime`, `opencode-i18n`, `opencode-search`,
`rune-parts`, `browser-policy`, `harness-log`, `net-trust`, `ureq-web`) close
the set transitively. Depending on the files in place is stronger than a
copied snapshot: identity is guaranteed by the gitlink SHA, and
`scripts/check-rune-ui.ps1` fails if the submodule, the Rune pin, or the
path deps drift. Stark-owned code never edits these crates; it only feeds
them (`transcript_bridge`) and hosts them (`canonical_host`, implementing
`session_view::TimelineHost`).

Builds therefore require the submodule: `git submodule update --init
vendor/opencode`. CI checkouts for desktop builds use `submodules: true`.

## Stark-owned adapters (the only non-canonical chat-path code)

| File | Role |
|---|---|
| `desktop-rune/crates/stark-rune-app/src/transcript_bridge.rs` | Stark rows/live accumulator → canonical OpenCode wire JSON → `opencode_kit::model::parse_messages` → `Transcript`. Name/argument/metadata normalization lives here. |
| `desktop-rune/crates/stark-rune-app/src/canonical_host.rs` | `session_view::TimelineHost` impl on `RuneTranscriptState`/`ShellState`/`CanvasState`: `ViewState` delegation (including chip-preview state), per-thread canonical transcript cache, Stark actions (open subagent, fork/rewind, copy, files, shell follow, queue/steer, fork-origin lookup) wired through canonical host hooks. Prompt hover actions (`user_actions`/`user_actions_version`) and right-click `context_menu` use upstream `rewind::{user_actions,message_items}` with group-room Reply + guards. Also `session_view::dock::DockHost` + `ComposerHost`: canonical per-thread `Dock` state, Stark ask batches translated to `Pending::Form`, permission list replies over Stark endpoints, split-button approval menu anchor (`dock_permission_menu`) and automation schedule labels (`dock_automation_schedule`); rendering/state machine is upstream `session_view::dock` (question > permission precedence, FIFO pin, morph/focus, composer-integrated question face only — classic removed upstream). |
| `desktop-rune/crates/stark-rune-app/src/video_fullscreen.rs` | Stark-owned reply-video fullscreen overlay (upstream `features/files` reply-fullscreen state machine + Chromium-style controls over `opencode_ui::video_overlay`), mounted at the transcript/shell/canvas roots and invoked by `TimelineHost::fullscreen_reply_video`. |
| `desktop-rune/crates/stark-rune-app/src/permission_prompt.rs` | Transport only: polls `GET /api/session/{id}/permission` into canonical `Pending::Permission`s (upstream `parse_permission`) and POSTs replies. No rendering. |
| `desktop-rune/crates/stark-rune-app/src/ask.rs` | Transport only for primary surfaces (batch poll/answer POST; dismiss stays client-only per Stark broker semantics). The bespoke panel remains only for canvas-card compact docks (deviation 11). |

Everything else in the chat path (row projection, labels, cards, spacing,
motion, copy strings) is canonical `session-view`/`opencode-ui` code.

## Bridge mapping (Stark → canonical), summary

- User rows → `type:"user"` messages (attachments mapped when they carry
  inline data; server-URL attachments are a ledgered gap below).
- Agent rows → `type:"assistant"` messages whose `content` parts are the
  ordered stream segments (reasoning → `reasoning` part with
  created/completed from the recorded `ms`; tool → `tool` part with canonical
  status/input/metadata/output; intermediate text → `text` part), followed by
  the final answer text part. Legacy `metadata.steps` become tool/reasoning
  parts when no timeline exists; `metadata.thinking` becomes a reasoning part
  when no reasoning segment exists.
- Tool names normalized to canonical where Stark differs: `bash`→`shell`,
  `call_subagent`/`delegate`→`subagent`, `apply_patch`→`patch`. Argument
  aliases normalized (`file_path`→`filePath`, `old_string`→`oldString`,
  `new_string`→`newString`).
- Compaction rows → `type:"compaction"` messages; aborted/stopped runs →
  assistant messages with an `aborted` step error (canonical interrupted
  phase); error rows → assistant messages carrying the error.
- Timestamps from Stark ISO-8601 stamps; durations from `metadata.duration`.

## Upstream delta adopted (pin `1b0a3af3`, Rune `867889bac9`)

Rune lockstep: `desktop-rune` now pins `867889bac9ed5d1a665f2fe2480d0469c8a65cc6`
across `rune`, `rune-kit` (package `rune-kit-core`), `rune-mermaid`, `rune-knobs`
and both app/web crates; the workspace mirrors the reference Rune feature set
(`animated`, `cpu-boot`, `desktop-shell`, `devtools`, `hunspell`, `json`,
`layer-effects`, `media`, `partial-damage`, `retained-paint`, `split`,
`text-edit`, `text-full`, `uber-shaders`, `virtual-list` plus Stark's
`embedded-fonts`, `accessibility`, platform features). Upstream dropped its
crates.io `[patch.crates-io]` Rune forks (wgpu, wgpu-hal, winit,
sctk-adwaita, parley_engine, naga, accesskit) at this rev, so
`desktop-rune/Cargo.toml` has no patch table and `scripts/check-rune-ui.ps1`
treats a workspace manifest with no direct Rune rev pins as valid while still
checking every member pin and `RUNE_REV`. Rune `867889bac9` also extracted
`Runtime` into `rune-runtime` and registers host/paint hooks from a pre-main
constructor in `rune` that upstream places in `.init_array` on non-MSVC
Windows; MinGW's PE runtime only runs `.ctors`, so `stark-rune-app`'s
`lib.rs`/`main.rs` carry a `windows-gnu` `.ctors` entry calling
`rune::ensure_el_hooks()` (standalone `Runtime::new` tests and headless
scenes otherwise paint no boxes under `x86_64-pc-windows-gnu`).

Inherited automatically through the canonical path deps (no Stark copy):

- **New question UI graduated** (`9ae120744`): classic question dock removed;
  only the composer-integrated question face remains (Stark already passed
  `dock_question_composer = true`). Upstream question prefs
  (`questionComposer`, `questionSubmitKey`) are gone; Stark never carried them.
- **Permission dock compact + automation-aware** (`211e903e9`, `aa3f6367d`):
  compact permission card, approval split-button menu, automation job
  name/schedule/code/command/prompt preview; `parse_permission` carries
  `PermissionAutomation`. Stark supplies the two new required `DockHost` hooks
  (`dock_permission_menu`, `dock_automation_schedule`).
- **Prompt hover time/actions + right-click context menu** (`fdaf322b8`,
  `56c8839d6`): user bubbles show sent time and hover Copy/Fork/Undo-or-Revert
  actions; right-click opens the combined image/message menu
  (`rewind::message_items`). Stark implements `user_actions`/
  `user_actions_version`/`context_menu` for all three window hosts; group rooms
  keep a Reply action and the existing fork/revert/queue/delete toast guards.
- **Inline session chips shortened + hover preview card** (`89188d755`):
  `session_view` shortens chips and renders the V2 preview overlay;
  `delegate_view_state!` now carries `ViewState.chip_preview` and
  `HAS_CHIP_PREVIEW`, so Stark's existing `session_view::overlays` host mounts
  it without extra code.
- **Find match previews** (`d57ce580e`, `1b0a3af3b`): upstream hover/wheel/pin
  preview card over the match count. Stark implements the new `FindHost`
  geometry/read hooks over the canonical recall marks, renders
  `preview_overlay` at the shell root, and exposes the upstream Experimental ›
  Find previews toggle (persisted in `LivePrefs.find_previews`, default off).
- **Find source identity / server scope** (`7a5ed55e4`, `e21b0b23a`): Find
  events now carry `source_id`; Stark's `FindHost::transcript_source_id`
  delegates to the host/port/thread source id and scene opens pass it.
- **Chat video controls** (`2509e6682`): seek bar, 15 s skip, playback-speed
  picker, fullscreen button and hover chrome come from canonical
  `session_view::video` + `opencode_ui::video_overlay::speed`; Stark's existing
  reply-media load hooks keep local clips playing.
- **Sources experiment** (`45a30a25b`): canonical `sources_chip` renders a
  turn's websearch/webfetch sources under replies; Stark wires
  `TimelineHost::sources_enabled` to `LivePrefs.sources` (Experimental toggle,
  default off like upstream).
- **Fork origin link** (`c2f410b9c`, `354f32f33`): canonical
  `ForkOrigin` breadcrumb + `session_fork`/`fork_source` hooks. Stark records
  the source chat id on forked `SessionInfo`s (from its fork endpoint) and
  resolves known titles from threads/chats/fork records.
- **Changed-file actions** (`354f32f33`): edit-card/patch/turn-diff file rows
  now call `TimelineHost::changed_file_actions`; Stark supplies an open-file
  hover button (same affordance as its read/write tool-row action).
- **Timeline/tool/turn updates**: execute plan/tree/zone cards, diff bands and
  chunk cache, turn tail/error spans, working fade/handoff, todo panel
  (`server_scope` added; Stark returns its active API host), message-nav
  Unicode-safe search, rewind state keyed by `(server, session)` and
  `UndoRewind.server`, and canonical mention/session-chip parsing all ride the
  path deps.
- **Wire/model hardening**: lenient SSE framing/deserializers, split
  stream-event parsers, `WireError`, attachment (`user_file_mentions`),
  `SessionInfo` fork-source/workspace fields, and `parse_permission`
  automation parsing are inherited; Stark's bridge keeps emitting the same
  canonical wire JSON.

Upstream app-only changes not inherited are recorded in the deviation ledger
below (new navigation/sidebar/Home shell, MCP Apps host surfaces, media/assets
panel + session media index, automations session-details panel, multi-server
scoping).

## Backend contract gaps (reported to backend agent, not implemented here)

The bridge degrades to canonical fallback cards when these are absent;
each gap is tracked until the backend supplies the field.

1. **Rich tool metadata in live deltas + persisted `liveTimeline`.**
   Backend already computes rich metadata (edit/patch `files` with
   patch/additions/deletions, shell `shellID/output/exitCode/status/
   background/fullOutputPath`, subagent `sessionID/title/status`), and the
   live `tool_finished` delta carries `metadata` — but its `text` is a
   300-char preview, and the client's persisted `liveTimeline` historically
   kept only `args` + preview. Contract requested on each timeline tool
   part: `id`, `name`, `status`, full `input`, full `metadata`, full
   `output`, `error`, `started/ran/completed` times, `agent`, `children`.
   (UI side now retains delta `metadata` on the live tool event and persists
   it; old rows without it render canonical fallback cards.)
2. **Stable assistant step identity/timestamps.** Deltas carry no call id or
   step id in `shared/stark-protocol` (`Delta` has no `id` field; the client
   accumulator mints fallback ids). Requested: call `id` on
   `tool_started/tool_progress/tool_finished`, step boundaries (assistant
   message id, created/completed, model, agent) so live and reloaded rows
   fold identically.
   (Partially landed backend-side on the canonical channel: `session.step.started`
   carries `assistantMessageID` + `model` + `agent`, `session.tool.*` carries the
   call `id` — all riding the same SSE stream behind their Stark deltas. The
   frontend accumulator now captures the call id and step model live; the Stark
   `Delta` wire itself still has no `id`, so pure-Stark replay still mints
   fallback ids.)
3. **Reasoning timing.** Persist per-thought `started`/`completed` (the
   client stamps `ms` from its own clock; backend rollout backfill exists)
   so `Thought Ns` survives reload exactly.
4. **Edit/patch diff depth.** Stark's `{file,status,additions,deletions,patch}`
   already matches canonical `FilesScan` (cards + counts render). Including
   `before`/`after` per file would deepen the canonical diff view; without
   them the card shows counts + patch text only.
5. **Subagent linkage.** Keep `children` refs (`chatId/agentName/label/
   workspaceId/jobId`) + call→child `sessionID` + child status/latest-step/
   result/error so canonical subagent rows and the background panel are exact.
6. **User attachment inline data.** Canonical user files need inline
   `data`/`uri` media; Stark attachments reference server URLs/paths. The
   host media fetch path is the long-term fix; until then canonical bubbles
   show name/type chips without decoded previews for those rows.
   (UI side now inlines on-disk native attachments as data URIs at bridge
   time, capped at 16 MiB; wasm/server-URL attachments still need this.)
7. **Rollout replay loses tool metadata.** `/log` replay deltas carry only
   `{kind,tool,id,ok,preview}` — no `metadata`, `ms`, `children`, or
   child-session linkage — so a row rebuilt from replay loses diff cards,
   shell/subagent linkage, and durations vs the `liveTimeline` path
   (three renderings of one call today: live / liveTimeline / replay).
   Replay should carry the same fields as live `tool_finished`.
   (Backend-side status: a canonical `GET /api/experimental/session/{id}/log`
   stream plus a durable projector replay the canonical events coherently.
   Frontend: after every Stark durable catch-up pass lands (`log.synced`),
   the driver fetches the canonical projector log and forwards only the
   enrichment companions (`session.step.started`, `session.tool.success`,
   `session.tool.failed`) into the frame stream, so replayed tool rows
   enrich to real call ids/full outputs/model exactly like live rows
   (incremental adoption; the Stark `/log` remains the transcript replay
   transport).)
8. **Full tool output in deltas.** Live `tool_finished.text` is a 300-char
   preview (`stark-core`), so expanded read/grep/error bodies truncate
   mid-line wherever metadata doesn't independently carry full output
   (shell/edit are exempt via metadata). Send full output (or a paged
   reference) in the delta and persist it in `liveTimeline`.
   (Partially landed: canonical `session.tool.success`/`session.tool.failed`
   carry the full output on the same stream; the frontend accumulator now
   enriches the settled tool event (preview → full, persisted via
   `liveTimeline`) before finalize. Stark delta text is still a 300-char
   preview, so Stark-protocol replay remains truncated.)
9. **Structured tool facts.** Emit canonical metadata the cards read:
   read `loaded[]`, grep `matches`, glob `count` (backend currently
   returns plain text outcomes); execute inner `toolCalls[*]` rows need
   `output` + `metadata` per inner call (today input-only);
   `ask_user_question` should return `metadata.answers` (UI synthesizes
   from the `[USER ANSWERS]` text meanwhile); persist `model` in message
   metadata (bridge reads it when present — settled footers currently
   lack model names); cancelled outcomes should carry an interrupted
   error type/wording canonical `stopped_summary` recognizes.
   (Model part landed: `session.step.started` carries the step model and the
   frontend stamps it into row `metadata.model` live. `loaded[]`/`matches`/
   `count`/`metadata.answers` emission by tools is unchanged backend-side.)
10. **Server-side reasoning stamps.** Per-thought `started`/`completed`
    from the server clock (the client stamps `ms` from its own arrival
    clock, and snapshot rebuilds stamp nothing).
    (Canonical `session.reasoning.started/ended` events now exist but carry
    no timestamps, and the envelope `created` is dropped on the legacy SSE
    surface — still open.)
11. **Staged revert (for upstream history adoption). RESOLVED.** Backend
    landed `POST /api/session/{id}/revert/stage` {messageID, files?},
    `DELETE /api/session/{id}/revert`, and `POST
    /api/session/{id}/revert/commit` (checkpoint-staged originals, busy
    409, auto-commit at prompt admission). Frontend wired: `send_write`
    stage/clear/commit on all three hosts fire these endpoints on worker
    threads and settle the machine asynchronously via per-host channels
    drained in polls; commit-on-send posts `/revert/commit` (prompt still
    deferred until it lands, failure restores rows + draft + toast).
    Rewind stages (`settle: true`) mirror upstream `revert_to`: interrupt,
    then wait, then stage (undo stages directly). Remaining divergences
    from upstream: drafts restore text/caret/pills only (file attachments
    ride Stark's untouched draft deck), and retry-style sends
    (`stage_send_prompt*`) bypass commit. Stark's destructive `/rewind`
    remains for the canvas mini-bubble immediate-rewind arm.

## Deviation ledger

Status: canonical transcript, dock (composer-only question + compact/automation permission), Find (with previews opt-in), todos pill, prompt hover actions + right-click menu, inline session-chip previews, todo/turn/tool updates, fork origin, message navigation, fork, toasts, turn-diffs (pref-gated), auto-accept (global + per-workspace), Sources (pref-gated), sources/find-preview settings, document preview, subagent provider logos, and chat-video fullscreen overlay are adopted; legacy Stark row stack deleted. Open/deviations: canvas/drill canonical dock faces and composers (Stark panels by recorded decision); upstream app-only navigation/sidebar shell, MCP Apps, session media/assets panel, automations details, multi-server scoping (see rows 14–17 and 20); backend gaps 1, 3–7, 9–10 partially open (see gap list).

| # | Deviation | Reason | Removal path |
|---|---|---|---|
| 1 | **Resolved:** legacy row builders deleted (`home_*` rows, `virtual_rows` stack, activity turn/trace builders, `render_body` wrappers — ~6,300 lines with their audio/document cascades). Remaining Stark mounts in `transcript_body_with`: the empty-home greeting stack, jump lane (empty-home only), conversation rail, artifact panel/review, voice bubble overlay. | — | — |
| 2 | **Resolved:** group-chat transcript migrated to canonical `timeline_area` via `group/bridge.rs` (owner → user rows with reply quotes registered as canonical quote comments; members → assistant rows carrying `agent`, with a bold speaker line prefixed in the body because upstream assistant rows never print the agent name; activity lines → system notices; live drafts/typing runs → streaming assistant tails; optimistic pending send → trailing user row). Stark group chrome stays around it: header, participant filter tabs (shared `entry_visible` restraint), @mention/target composer, board rail. Awaiting approvals render as the existing functional Stark cards stacked between timeline and composer (excluded from the wire, ask text under the card); resolved approvals render as rows. The retired per-message Reply button's job moves to a `group-reply` action in Stark's canonical prompt hover footer and right-click context menu (owner rows; member rows reply via @mention), and fork/revert/queue/delete are intercepted with a group toast for `gp:` sessions (fork guards also sit in the three `fork_from_message` impls). Dropped in the move: `to` chip, work-item chip, derived `log` chip, continuation grouping, and the 260 pt clamp + expand toggle (canonical markdown renders bodies in full). Canvas-card mini bubbles still render Stark code (map previews by design). | Canonical rows are single-agent by design; speaker identity rides the body prefix. | — |
| 3 | **Resolved:** canonical Find adopted in place (`opencode-feature-find`): upstream scanner/index/highlights for both user text and assistant markdown rows, upstream bar + shortcuts, Stark's `find.rs` scanner deleted. Stark supplies bridged transcripts via owned per-thread copies synced on poll (`sync_find_transcript`); drill-child sessions and unloaded older pages are not indexed (Stark loads full history; drill find unsupported). | — | — |
| 4 | Canonical TurnDiff rows wired but **off by default** (upstream `showTurnDiffs` default): bridge emits `snapshot.files` + idle notices, hosts synthesize `TurnDiffFile`s from run artifacts, pref in Settings. With the pref off Stark's artifacts panel owns the footer (counts/Review/Undo); with it on, the panel's counts/file list gate off and the canonical TurnDiff row owns them. Background-shell follow IS wired (`shell_output` paged cache). | Upstream default off; synthesis from artifacts avoids a checkpoint-diff endpoint. | — |
| 5 | **Resolved:** canonical timeline-width pref adopted (`LivePrefs.timeline_width` → upstream `Width::{Focused,Comfortable,Wide}.content()`), clamped by the measured viewport on narrow windows; selectable in Stark's settings sheet with upstream labels. | — | — |
| 6 | **Resolved:** Stark `ScrollPlace` capture/restore deleted (it keyed Stark row keys, a no-op under canonical keys); canonical `Ends::recall` owns scroll place. `ScrollPlace` keeps only the viewport rect (content-width host) and end/follow flags. | — | — |
| 7 | Prompt actions adopt upstream hover footer (`user_actions`/`user_actions_version`: send time, Copy, Fork, Undo-or-Revert) + right-click `context_menu` using `message_items` dispatch (`RewindHost` on all window hosts; sent-at/Pending header, Move-to-queue, Copy, Fork via `run_message_item`, Delete pending — the latter two wired to Stark inbox PATCH/DELETE + optimistic local mirror). Staged revert adopted with **server staging** (gap 11 landed): the upstream machine drives stage/undo/redo/toast, stage/clear/commit writes hit the session revert endpoints and settle asynchronously into the machine, the bridge hides the staged tail, and commit-on-send posts `/revert/commit` (prompt deferred until it lands; failure restores rows + draft + toast). Rewind stages (`settle: true`) interrupt+wait before staging (upstream `revert_to`); undo stages directly. Remaining divergences: drafts restore text/caret/pills only (file attachments ride Stark's untouched draft deck), and retry-style sends (`stage_send_prompt*`) bypass commit. | — | — |
| 9 | Retired-renderer tests deleted (rail ticks, scroll-place/rebuild counts, trace accordion animation, quote-well padding, selection survival, old lightbox/audio-player mounts). Canonical equivalents are upstream-verified behavior; feature tests were rewritten to canonical text/role assertions. | Those tests asserted Stark-internal keys/mechanics of the removed renderer. | Covered by canonical parity scenes (slice 3 QA). |
| 8 | **Resolved:** upstream dropped its crates.io `[patch.crates-io]` Rune forks (wgpu, wgpu-hal, winit, sctk-adwaita, parley_engine, naga, accesskit) at Rune rev `867889bac9`, so desktop-rune has no patch table and no fork-warning drift. | — | — |
| 10 | `todowrite` rows are hidden by canonical rules; the plan lives in the canonical todo pill + panel over the composer (`opencode-feature-timeline-extras::todos`, adopted — pill shows while the session runs with unfinished items). Day dividers from the legacy renderer are gone — canonical Rune has none either. | Upstream behavior on both. | — |
| 11 | Canonical dock (`session_view::dock`) + canonical composer (`session_view::composer`) adopted on primary surfaces (standalone, shell main/sheet): editor, attachment chips, submit/stop glyph swap, question/permission faces morph inside the one composer surface. Stark controls (run-target, usage orb/popover, provider pill, model dropup, voice arm/meter) ride the canonical toolbar hooks with their existing builders/handlers; attachments sync from Stark's draft deck into canonical attachment/path lists in polls. Canvas-card and drill docks keep Stark inputs/panels (functional, canonical precedence) because canonical handlers resolve one `active_session_id` per window host while Stark mounts cards/drill simultaneously — product decision recorded 2026-12-16. Dock container insets remain Stark's; `dock_pane_h` is overridden from the transcript window height (upstream probes layout memos Stark does not publish). | Canonical one-active-session design vs Stark multi-surface layout; composer adoption was a product decision (Stark controls preserved as toolbar items). | Per-surface adapter hosts for cards/drill if ever revisited. |

## Stark-owned surfaces (intentionally not canonical)

| 12 | Document preview rewired: bodies/`parse()` restored, canonical attachment cards reach the sheet via `TimelineHost::reveal_file` (previewable basename match → server preview fetch → sheet poll). Inline attachment audio playback retired with the legacy bubble — audio attachments now follow the canonical file-card path (reveal/preview/save); the engine keeps only lifecycle (`stop_all`/`has_active`/`revision`). | Canonical file-card handling owns attachments upstream. | Rewire inline audio only if Stark re-adopts it as a concept. |

| 13 | Auto-accept permissions adopted globally and per-workspace (`LivePrefs.auto_accept_permissions` + `auto_accept_by_workspace` overrides; Settings global toggle plus tri-state workspace rows — inherit/on/off with upstream `project.settings.autoAccept` copy — seeded from the chats snapshot at settings-open sites, standalone surface seeds its own workspace; ⇧⌘A with canonical toast feedback; host polls answer non-`required` asks "once"; canonical `dock_auto_accept` and both poll auto-replies resolve override → global per thread). Standalone canvas window threads do not load the pref (default off there). Canonical toast host adopted (`ToastHost`/`AppFeedback` on both window hosts; `StarkToastAction::UndoRewind` carried for history). | Overrides are frontend-local prefs (upstream project settings are server config); canvas-card/drill Stark panels keep their existing auto-reply path. | Server-owned per-project settings if the backend ever models them (gap-style swap). |
| 14 | **New navigation / sidebar / Home shell not adopted:** upstream made navigation the only window layout, reworked the sidebar (`56c8839d6`, `63c4a2d37`, `1b0a3af3b`: Top tabs default, Home tab, pinned/date groups, title/status rows, unsent-reply marks, sidebar options alignment), with app-only navigation state and tab groups. Stark keeps its rail + chat/project sidebars, map/canvas shell, Home card and group-project chrome; canonical timeline/composer/overlays are hosted inside it. | Stark shell/sidebar/canvas/group-project concepts are Stark-owned product surfaces; the upstream rework deletes/relocates app-only layout code (`features/tab-groups`, navigation model) that has no Stark analogue. | Port individual navigation behaviors (title/status rows, unread badges) only if Stark's shell adopts the upstream layout model. |
| 15 | **MCP Apps not mounted:** `TimelineHost::{mcp_apps_enabled,mcp_apps_stamp,render_mcp_apps,mcp_apps_height}` stay at defaults (disabled); canonical tool cards render normally. Upstream surface (`apps/desktop/src/surfaces/mcp_apps/*`, `72076`) runs isolated `browser-pane` tabs backed by a loopback wrapper + JSON-RPC bridge and a plugin-host-backed Settings toggle. | Stark has no plugin host or server-side `mcp_apps` flag plumbing; the experimental card surface would need a host bridge and settings endpoint. | Wire host hooks to a Stark browser surface once MCP app plugin/config support exists. |
| 16 | **Session media/assets panel + media index not mounted:** upstream `plugins/media` panel (`87b7b9c13`) and `reply_index` (`ReplyIndex` session asset index) are plugin-host/app features. Stark keeps its reply-media path (`reply_media_sources` / `load_reply_media` resolves local files directly; `reply_index()` returns `None`, so canonical galleries use the filesystem lookup path) and does not mount an assets side panel. | Plugin-host panel + server asset index are not part of Stark's Rune host; local media references still render/play through canonical `media` galleries when `transcript_media` is enabled. | Adopt `ReplyIndex` and an assets panel if Stark gains a media index endpoint/panel surface. |
| 17 | **Automations details list not mounted:** permission dock approval labels are wired (`dock_automation_schedule`), and Stark's backend exposes `/api/experimental/automation`, but upstream's session-details Automations list (`plugins/details/automations.js`, `1f61af764`) and composer pending-automations pill (`61190ec90`, later removed upstream) are plugin-host UI with an Automations page. Stark has no Automations page/plugin slot. | Plugin-host session-details slot and Automations surface absent in Stark; the experimental API exists backend-side for a future Stark surface. | Mount an upstream-equivalent details list + Automations page in Stark's host. |
| 18 | **Resolved:** canonical subagent timeline tiles render their provider mark: `TimelineHost::subagent_model_ref` returns tracked per-child `opencode_kit::model::ModelRef`s (`RuneTranscriptState::child_models`, populated on native child-run polls from canonical session metadata via `GET /api/session/{child}` with a 30s miss retry; all three hosts resolve the map). | — | — |
| 19 | **Resolved:** chat-video fullscreen overlay hosted at the transcript, shell, and canvas roots (`video_fullscreen`): `TimelineHost::fullscreen_reply_video` opens the shared player full-window over black with canonical `opencode_ui::video_overlay` visibility/speed state, Chromium-style play/time/mute/exit-fullscreen controls, timeline scrub, auto-hide scrim, and keys (Esc/`f` exit, Space play/pause, `m` mute, Left/Right seek 5s); it tracks/enters/exits OS full screen and reconciles on session switch or competing modal. Upstream Files/Review split surfaces are not adopted. | — | — |
| 20 | **Server scoping:** upstream canonical features key caches by `ServerKey` and expose `with_rewind_server` / `server_scope` / `transcript_source_id` for parallel servers. Stark keeps one active backend at a time and resets surfaces on switch; host hooks return the active API host (`TodosHost::server_scope`, `rewind_server`, source ids include host/port) and `with_rewind_server` stays default (no parallel server halves). | Stark's server switcher is single-active-server by architecture; cross-server parallel surfaces are not a Stark concept. | Adopt ServerKey-keyed hosts if Stark ever mounts multiple servers simultaneously. |

Island/live mode, canvas map/cards/toolbar, cloud, group projects, agent
builder chrome, launcher/updater: Stark layout and concepts stay. Their chat
transcripts still render through the canonical timeline above. The empty-home
greeting ("What to do Boss?") is also Stark-owned and remains mounted on the
empty home surface.
