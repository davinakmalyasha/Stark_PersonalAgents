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
| `desktop-rune/crates/stark-rune-app/src/canonical_host.rs` | `session_view::TimelineHost` impl on `ShellState`/`RuneTranscriptState`: `ViewState` delegation, per-thread canonical transcript cache, Stark actions (open subagent, fork/rewind, copy, files, shell follow, queue/steer) wired through canonical host hooks. |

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
3. **Reasoning timing.** Persist per-thought `started`/`completed` (the
   client stamps `ms` from its own clock; backend rollout backfill exists)
   so `Thought Ns` survives reload exactly.
4. **Edit/patch diff metadata shape.** Canonical cards read
   `metadata.files[*].{filePath,before,after}` / diffs; Stark emits
   `{file,status,additions,deletions,patch}`. Either emit the canonical
   shape or the bridge keeps translating (today: patch text rides in the
   tool output/metadata and the canonical fallback renders it).
5. **Subagent linkage.** Keep `children` refs (`chatId/agentName/label/
   workspaceId/jobId`) + call→child `sessionID` + child status/latest-step/
   result/error so canonical subagent rows and the background panel are exact.
6. **User attachment inline data.** Canonical user files need inline
   `data`/`uri` media; Stark attachments reference server URLs/paths. The
   host media fetch path is the long-term fix; until then canonical bubbles
   show name/type chips without decoded previews for those rows.

## Deviation ledger

Status after slices 0–2 (Rune pin alignment, bridge, canonical wiring):

| # | Deviation | Reason | Removal path |
|---|---|---|---|
| 1 | Legacy Stark transcript stack is still *built* (but never mounted) on canonical surfaces; empty-home state still uses it. | Keeps the empty-home surface byte-stable while the canonical path lands. | Delete `rune_transcript` row rendering once parity scenes pass (slice 4 cleanup). |
| 2 | Subagent drill panel, group-chat transcript, and canvas-card mini bubbles still render through Stark's old code. | Stark-owned surfaces; their full-chat views are canonical. | Migrate drill/group transcripts to `session_view` (slice 4–5). |
| 3 | Stark find (Ctrl+F) highlights do not yet flow into canonical rows (host `find_*` hooks default empty). | Find state is Stark-owned; canonical find is host-plumbed. | Wire `find_row_version/find_*_highlights` to Stark find state (slice 6). |
| 4 | `turn_diffs` (canonical Changed-files footer) off — Stark's artifacts panel (counts/Review/Undo) renders through the canonical `message_footer` hook instead, so no duplicate files list. `shell_output` host hook unset (shell output rides the tool payload instead). | Checkpoint-diff endpoint wiring would duplicate the artifacts surface. | Revisit when panes migrate (slice 4/6). |
| 5 | `content_width` comes from the measured viewport rect (previous frame), not a user timeline-width setting. | Stark has no timeline-width setting yet. | Add setting or keep measured width (slice 6). |
| 6 | Stark scroll-place restore (`scroll_key_to` by Stark row key) is a no-op under canonical row keys; canonical recall/jump handles place itself. | Different row-key space. | Map restore through canonical ends/recall if regressed (slice 3 QA). |
| 7 | User-menu is Desktop-shaped (chevron → Copy/Fork/Undo-or-Revert popup via `opencode_ui::popup`), wired to Stark's `start_fork`/`rewind_row`. Remaining deltas vs upstream history feature: no sent-at group header, no Move-to-queue/Delete pending items, no revert-state staging/toast (Stark rewinds immediately, menu press = confirm). | Upstream history feature crate (staging, toasts, queue ops) is slice-4+ scope. | Port upstream history feature behaviors as needed (slice 4+). |
| 9 | Retired-renderer tests deleted (rail ticks, scroll-place/rebuild counts, trace accordion animation, quote-well padding, selection survival, old lightbox/audio-player mounts). Canonical equivalents are upstream-verified behavior; feature tests were rewritten to canonical text/role assertions. | Those tests asserted Stark-internal keys/mechanics of the removed renderer. | Covered by canonical parity scenes (slice 3 QA). |
| 8 | Patch warnings for `wgpu`/`sctk-adwaita` on Windows host graphs (unused there; used on macOS/Linux graphs, mirrored from the reference workspace). | Same patch set upstream carries. | None — intentional mirror. |

## Stark-owned surfaces (intentionally not canonical)

Island/live mode, canvas map/cards/toolbar, cloud, group projects, agent
builder chrome, launcher/updater: Stark layout and concepts stay. Their chat
transcripts still render through the canonical timeline above.
