# UI parity ledger — canonical OpenCode transcript in Stark

Stark's chat transcript is **byte-identical OpenCode code**, not a lookalike.
This ledger records the pin, the mechanism, every Stark-side adapter, and
every backend contract gap. Nothing here may silently drift: update this
file in the same commit as any change it describes.

## Pin

| Item | Value |
|---|---|
| Reference repo | `anomalyco/opencode` `dev` |
| Pinned commit (`vendor/opencode` gitlink) | `f3fc5c1e26f1b5bd8b28ffff27297ad57f8dfade` |
| Rune desktop root | `vendor/opencode/packages/desktop/` |
| Rune rev (reference + `desktop-rune`) | `a3d635d18b546e83f992b14a4a34e982c2214d51` |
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
  highlights for user bubbles and assistant markdown).
- `vendor/opencode/packages/desktop/features/timeline-extras`
  (`opencode-feature-timeline-extras`) — canonical todo pill/panel
  (`todos` over `TodosHost`).
- `vendor/opencode/packages/desktop/features/history`
  (`opencode-feature-history`) — canonical message navigation +
  Jump-to-message dialog (`message_nav` over `MessageNavHost`), fork,
  and the rewind machine (server-backed since gap 11 landed).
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
| `desktop-rune/crates/stark-rune-app/src/canonical_host.rs` | `session_view::TimelineHost` impl on `ShellState`/`RuneTranscriptState`: `ViewState` delegation, per-thread canonical transcript cache, Stark actions (open subagent, fork/rewind, copy, files, shell follow, queue/steer) wired through canonical host hooks. Also `session_view::dock::DockHost` + `ComposerHost`: canonical per-thread `Dock` state, Stark ask batches translated to `Pending::Form`, permission list replies over Stark endpoints; rendering/state machine is upstream `session_view::dock` (question > permission precedence, FIFO pin, morph/focus, composer-integrated question face default like the reference). |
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
    Remaining divergences from upstream: the stage write's settle-first
    step is skipped (a busy session gets the server's 409 and the machine's
    failure path instead of interrupt+wait), drafts restore
    text/caret/pills only (file attachments ride Stark's untouched draft
    deck), and retry-style sends (`stage_send_prompt*`) bypass commit.
    Stark's destructive `/rewind` remains for the canvas mini-bubble
    immediate-rewind arm.

## Deviation ledger

Status: canonical transcript, dock (question/permission), Find, todos pill, message navigation, fork, toasts, turn-diffs (pref-gated), auto-accept (global + per-workspace), and document preview are adopted; legacy Stark row stack deleted. Open: canvas/drill canonical dock faces and composers (Stark panels by recorded decision); backend gaps 1, 3–7, 9–10 partially open (see gap list).

| # | Deviation | Reason | Removal path |
|---|---|---|---|
| 1 | **Resolved:** legacy row builders deleted (`home_*` rows, `virtual_rows` stack, activity turn/trace builders, `render_body` wrappers — ~6,300 lines with their audio/document cascades). Remaining Stark mounts in `transcript_body_with`: the empty-home greeting stack, jump lane (empty-home only), conversation rail, artifact panel/review, voice bubble overlay. | — | — |
| 2 | **Resolved:** group-chat transcript migrated to canonical `timeline_area` via `group/bridge.rs` (owner → user rows with reply quotes registered as canonical quote comments; members → assistant rows carrying `agent`, with a bold speaker line prefixed in the body because upstream assistant rows never print the agent name; activity lines → system notices; live drafts/typing runs → streaming assistant tails; optimistic pending send → trailing user row). Stark group chrome stays around it: header, participant filter tabs (shared `entry_visible` restraint), @mention/target composer, board rail. Awaiting approvals render as the existing functional Stark cards stacked between timeline and composer (excluded from the wire, ask text under the card); resolved approvals render as rows. The retired per-message Reply button's job moves to a `group-reply` item in Stark's canonical user menu (owner rows; member rows reply via @mention), and fork/revert/queue/delete are intercepted with a group toast for `gp:` sessions (fork guards also sit in the three `fork_from_message` impls). Dropped in the move: `to` chip, work-item chip, derived `log` chip, continuation grouping, and the 260 pt clamp + expand toggle (canonical markdown renders bodies in full). Canvas-card mini bubbles still render Stark code (map previews by design). | Canonical rows are single-agent by design; speaker identity rides the body prefix. | — |
| 3 | **Resolved:** canonical Find adopted in place (`opencode-feature-find`): upstream scanner/index/highlights for both user text and assistant markdown rows, upstream bar + shortcuts, Stark's `find.rs` scanner deleted. Stark supplies bridged transcripts via owned per-thread copies synced on poll (`sync_find_transcript`); drill-child sessions and unloaded older pages are not indexed (Stark loads full history; drill find unsupported). | — | — |
| 4 | Canonical TurnDiff rows wired but **off by default** (upstream `showTurnDiffs` default): bridge emits `snapshot.files` + idle notices, hosts synthesize `TurnDiffFile`s from run artifacts, pref in Settings. With the pref off Stark's artifacts panel owns the footer (counts/Review/Undo); with it on, the panel's counts/file list gate off and the canonical TurnDiff row owns them. Background-shell follow IS wired (`shell_output` paged cache). | Upstream default off; synthesis from artifacts avoids a checkpoint-diff endpoint. | — |
| 5 | **Resolved:** canonical timeline-width pref adopted (`LivePrefs.timeline_width` → upstream `Width::{Focused,Comfortable,Wide}.content()`), clamped by the measured viewport on narrow windows; selectable in Stark's settings sheet with upstream labels. | — | — |
| 6 | **Resolved:** Stark `ScrollPlace` capture/restore deleted (it keyed Stark row keys, a no-op under canonical keys); canonical `Ends::recall` owns scroll place. `ScrollPlace` keeps only the viewport rect (content-width host) and end/follow flags. | — | — |
| 7 | User menu adopts upstream `message_items` rendering + dispatch (`RewindHost` on all window hosts; sent-at/Pending header, Move-to-queue, Copy, Fork via `run_message_item`, Delete pending — the latter two wired to Stark inbox PATCH/DELETE + optimistic local mirror). Staged revert adopted with **server staging** (gap 11 landed): the upstream machine drives stage/undo/redo/toast, stage/clear/commit writes hit the session revert endpoints and settle asynchronously into the machine, the bridge hides the staged tail, and commit-on-send posts `/revert/commit` (prompt deferred until it lands; failure restores rows + draft + toast). Divergences vs upstream: stage skips the settle-first interrupt+wait (busy sessions surface the server 409 failure path instead), drafts restore text/caret/pills only (file attachments ride Stark's untouched draft deck), and retry-style sends (`stage_send_prompt*`) bypass commit. | — | — |
| 9 | Retired-renderer tests deleted (rail ticks, scroll-place/rebuild counts, trace accordion animation, quote-well padding, selection survival, old lightbox/audio-player mounts). Canonical equivalents are upstream-verified behavior; feature tests were rewritten to canonical text/role assertions. | Those tests asserted Stark-internal keys/mechanics of the removed renderer. | Covered by canonical parity scenes (slice 3 QA). |
| 8 | Patch warnings for `wgpu`/`sctk-adwaita` on Windows host graphs (unused there; used on macOS/Linux graphs, mirrored from the reference workspace). | Same patch set upstream carries. | None — intentional mirror. |
| 10 | `todowrite` rows are hidden by canonical rules; the plan lives in the canonical todo pill + panel over the composer (`opencode-feature-timeline-extras::todos`, adopted — pill shows while the session runs with unfinished items). Day dividers from the legacy renderer are gone — canonical Rune has none either. | Upstream behavior on both. | — |
| 11 | Canonical dock (`session_view::dock`) + canonical composer (`session_view::composer`) adopted on primary surfaces (standalone, shell main/sheet): editor, attachment chips, submit/stop glyph swap, question/permission faces morph inside the one composer surface. Stark controls (run-target, usage orb/popover, provider pill, model dropup, voice arm/meter) ride the canonical toolbar hooks with their existing builders/handlers; attachments sync from Stark's draft deck into canonical attachment/path lists in polls. Canvas-card and drill docks keep Stark inputs/panels (functional, canonical precedence) because canonical handlers resolve one `active_session_id` per window host while Stark mounts cards/drill simultaneously — product decision recorded 2026-12-16. Dock container insets remain Stark's; `dock_pane_h` is overridden from the transcript window height (upstream probes layout memos Stark does not publish). | Canonical one-active-session design vs Stark multi-surface layout; composer adoption was a product decision (Stark controls preserved as toolbar items). | Per-surface adapter hosts for cards/drill if ever revisited. |

## Stark-owned surfaces (intentionally not canonical)

| 12 | Document preview rewired: bodies/`parse()` restored, canonical attachment cards reach the sheet via `TimelineHost::reveal_file` (previewable basename match → server preview fetch → sheet poll). Inline attachment audio playback retired with the legacy bubble — audio attachments now follow the canonical file-card path (reveal/preview/save); the engine keeps only lifecycle (`stop_all`/`has_active`/`revision`). | Canonical file-card handling owns attachments upstream. | Rewire inline audio only if Stark re-adopts it as a concept. |

| 13 | Auto-accept permissions adopted globally and per-workspace (`LivePrefs.auto_accept_permissions` + `auto_accept_by_workspace` overrides; Settings global toggle plus tri-state workspace rows — inherit/on/off with upstream `project.settings.autoAccept` copy — seeded from the chats snapshot at settings-open sites, standalone surface seeds its own workspace; ⇧⌘A with canonical toast feedback; host polls answer non-`required` asks "once"; canonical `dock_auto_accept` and both poll auto-replies resolve override → global per thread). Standalone canvas window threads do not load the pref (default off there). Canonical toast host adopted (`ToastHost`/`AppFeedback` on both window hosts; `StarkToastAction::UndoRewind` carried for history). | Overrides are frontend-local prefs (upstream project settings are server config); canvas-card/drill Stark panels keep their existing auto-reply path. | Server-owned per-project settings if the backend ever models them (gap-style swap). |

Island/live mode, canvas map/cards/toolbar, cloud, group projects, agent
builder chrome, launcher/updater: Stark layout and concepts stay. Their chat
transcripts still render through the canonical timeline above. The empty-home
greeting ("What to do Boss?") is also Stark-owned and remains mounted on the
empty home surface.
