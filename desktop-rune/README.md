# Stark — Rune UI

Stark's native and browser interface, built with
[Rune](https://github.com/anomalyco/rune). This is the only UI.

This README is context only. It explains the project, the Rune concepts the
port relies on, and the architecture. The code is the source of truth.

## Rune

Pinned upstream revision:

```
a3d635d18b546e83f992b14a4a34e982c2214d51
```

Pin table and update workflow live in [`vendor/VENDOR.md`](../vendor/VENDOR.md):
`vendor/opencode` is the single canonical submodule on its `dev` branch —
pull it with `.\scripts\vendor-pull.ps1`, then bump the Rune rev here in
lockstep (the script prints both revs). `scripts/check-rune-ui.ps1` gates
the pin, the lockstep revs, and the in-place path deps below.

Stark consumes Rune as a git dependency, and the workspace `[patch.crates-io]`
block pins the mandatory Rune forks (`wgpu`, `wgpu-hal`, `winit`,
`sctk-adwaita`, `parley_engine`, `naga`) at the same rev. The implementation
reference is the vendored tree, not this document:

- Core UI behavior (session timeline, subagents, composer, pickers, menus) is
  byte-identical from `vendor/opencode/packages/desktop` (`crates/session-view`,
  `crates/opencode-ui`, `features/*`, `apps/desktop/src`). The transcript is
  not a port: `stark-rune-app` path-depends on the canonical `session-view` /
  `opencode-kit` / `opencode-ui` crates in the pinned submodule and feeds
  them through `transcript_bridge` + `canonical_host` (see
  [`../docs/ui-parity-ledger.md`](../docs/ui-parity-ledger.md)). Backend
  behavior (run lifecycle, stream, tool calling, shell, memory/context,
  codemode) follows `vendor/opencode` byte-identical. Only Stark-owned
  concepts (modular multi-level agents, island/live mode, cloud, group
  projects) and their surrounding Stark chrome may differ.
- The running-card ring is an inert full-size ring child whose `El::shader`
  WGSL draws the moving gradient from `u_rune.time`; the static
  `border_gradient` underneath is the CPU/shader-less fallback. The live-mode
  voice orbit is an animated SVG icon (`stroke-dashoffset` SMIL) sampled at
  display rate. No Rune fork is needed for either effect.

The code is the authority for behavior; do not infer API shape from this
document.

Rune builds a native element tree, lays it out, paints it, and owns motion,
focus, text shaping, scrolling and accessibility. A Stark view is a function
`&State -> El`; handlers mutate the state, and the next commit rebuilds the
tree. Layout, paint, animation and input stay inside Rune.

## Repository map

- `crates/stark-rune-app` — the native application: shell, canvas,
  transcript, composer, group projects, settings, cloud, agents and fixtures.
- `crates/stark-kit` — pure, UI-free models: markdown parsing, transcript row
  math, edge paths and shared data types.
- `crates/stark-theme` — Stark tokens and shared theme values.
- `crates/stark-rune-web` — wasm entry point; it mounts the same app.
- `crates/stark-launcher` — stable supervisor: versioned installs, server
  lifecycle, pending-update application and rollback.
- `packaging/` — portable/versioned tree, updater payload and NSIS bootstrap.

## Rune capability map

These are the behavior primitives that replace CSS assumptions. Prefer them
over approximating a CSS property.

- **Paint layers** — `El::box_shadow` appends to a shadow list; outer and
  inset layers all render. `El::border_gradient`, `linear_gradient` and
  `radial_gradient` cover layered surfaces without stacking fake elements.
- **Overlays** — `anchored`, `anchored_fit`, `anchored_round` place
  out-of-flow content beside an earlier keyed anchor and flip/fit at the
  window edge. Attach at the root to escape clipping ancestors.
- **Menus and focus** — a button-opened menu can be `modal(true, close)`,
  which traps focus and restores the opener when removed. Use `focus_group`,
  `focus_selected`, `focus_return`, `focus_highlight` and `default_button`.
- **Virtual rows** — `virtual_rows` builds only mounted rows;
  `virtual_rows_version` skips key calls when the key sequence is unchanged;
  `on_visible_rows` reports the visible index range once. `memo` inside a
  `virtual_rows` row is dropped when the row leaves the mounted window (rows
  built eagerly with `virtualize` keep their cached subtree).
- **Text and selection** — `selection_group` joins selectable blocks into one
  selection. Put it on the **virtual list itself** (not each row) and Rune
  pins both endpoints, rebuilds unmounted rows on demand, and copies across
  them (up to 10,000 rows / 4 MiB). `selection_copy` can return source text;
  `help` and `help_when_truncated` draw native tooltips; `live_region`
  announces status changes to assistive technology.
- **Scrolling** — `stick_bottom`, `scroll_anchor`, `scroll_margin`,
  `scroll_edge_fade`, `Tx::scroll_to_bottom` and `Tx::scroll_into_view`.
  Virtual rows already preserve the first visible row.
- **Clipping and blur** — `clip_rounded`, `clip_fade_linear`,
  `cutout_circle`; `backdrop_blur(sigma)` blurs Rune's own content in-window,
  matching CSS `backdrop-filter`.
- **Growth and caching** — growth stacks and `fold_glide` animate disclosure
  rows; `cache` rasterizes a settled subtree until its draw output changes.
- **Native dialogs** — `Tx::open_file`, `Tx::save_file` and `Tx::open_folder`
  take `FileDialogOptions`; headless runs script the answers instead of
  showing a picker. The browser build uses a real `<input type="file">` and
  the same multipart upload endpoint.
- **Compositing** — `App::srgb_blend` is on by default, matching CSS alpha
  compositing over dark surfaces. `El::focus_within_flat` drops an element's
  shadows and hover fill while focus is inside it.
- **Border ring and orbit** — the canvas running ring is an inert ring child
  whose `El::shader` draws the moving gradient from `u_rune.time`; the
  `border_gradient` under it is the fallback. The live-mode voice orbit is an
  animated SVG icon (`stroke-dashoffset` SMIL) drawn in Rune's icon atlas at
  display-rate sampling. Both advance inside the renderer: no layout change, no
  per-frame app rebuild.
- **Return activation** — `Cx::press_on_return()` is set by every app view, so
  a focused button with `on_press` activates on unmodified Return window-wide,
  matching the browser. Buttons use bare `on_press`; no per-button key helper.
- **Accessibility** — the `accessibility` feature is enabled and the AccessKit
  forks are patched at the Rune rev. Windows UIA, macOS NSAccessibility and
  Linux AT-SPI trees expose roles, labels and virtual transcript positions.
- **Audio** — native playback uses Rune's `AudioClipPlayer` (gapless decode,
  seek, volume, mute) and `AudioOutput` (streamed TTS PCM); no rodio or cpal.
  The microphone uses `AudioInputStream` at 16 kHz mono, with the FFT resampler
  as a fallback when a device refuses that rate. Web keeps the hidden
  `HtmlAudioElement` and `getUserMedia` paths. The engine lives in the thread,
  so virtual rows can unmount without stopping a clip.
- **Transcript virtualization** — known per-row heights and a viewport-based
  overscan replace the uniform 96 pt / 32-row default; the virtual list reports
  ordered-set positions to assistive technology.
- **Window chrome** — native uses Rune's custom `Titlebar`: one 44pt band with
  the navigation toggle, chat search, session tabs, compact `+` and Rune's
  Windows caption buttons. `Cx::chrome_insets` reserves the caption area;
  the band drags the window and keeps Aero Snap, snap layouts and the window
  menu. The browser renders the same band without caption buttons; Linux keeps
  its native frame.
- **Provider keys** — the prompt-dock provider pill opens a Rune sheet that
  lists masked OpenCode Go keys, lets you add/select/remove them, and shows
  the active key's 5-hour, weekly and monthly allowance from the official
  usage endpoint. Saved keys live in the harness secrets directory and take
  effect on the next run; the `.env` key remains a fallback.
- **Updates** — `updater.rs` follows the master feed, like opencode-rune: the
  first check waits 10 seconds after launch, then runs every 10 minutes, and
  keeps checking while a build is ready. A verified payload waits under
  `updates/<version>.staged` with `ready.json`; the titlebar's **Update** pill
  is the only restart offer. Restart moves it into `app/<version>` and writes
  `pending.json`; `stark-launcher` applies it after the UI exits and rolls back
  on a failed launch. Nothing auto-quits. Every push to master publishes a new
  signed version, so no tag or manual check is involved.
- **Browser shell** — the wasm transport resolves the API origin from
  `__STARK_API_ORIGIN__` or the page origin, carries the pairing token on
  every request, and gates the app on a 401. The phone layout hides the rail,
  adds the bottom navigation with safe-area padding, and turns the side panel
  into a backdrop-backed drawer.

### Known boundaries

- The public Rune installer is Windows x86_64 today. The versioned layout and
  feed carry a platform key so other targets can be added without changing the
  app protocol.
- First-run SmartScreen trust needs Authenticode signing; minisign protects
  update integrity even when no Authenticode certificate is configured.
- Web updates are server deployments; the browser build reports that instead
  of checking the desktop feed.
- Updates are full payloads, not deltas. Models live in a shared `models/`
  directory so they are not duplicated per version.
- Focus-within can add a ring or flatten shadows, but cannot swap arbitrary
  shadow stacks.
- `memo` inside `virtual_rows` caches only built rows; it is not an offscreen
  cache (Rune's virtual selection rebuilds rows it needs by key).

## Architecture

The shell is one page: an app-drawn titlebar with the open-session tabs, an
icon rail, a side panel, a canvas map and a transcript/chat surface. The
canvas and transcript are always mounted; panels switch content rather than
routes. Overlays mount at the shell or modal root so they escape the clipping
of the surface that opened them.

Canvas cards are small chat surfaces, not previews: each card dock owns its
own attachment draft and send path, pending questions replace the dock with
the compact Ask panel, and the latest bubbles carry copy, fork and two-step
rewind actions. Background cards poll Ask alongside the open transcript, so a
question raised on the map is visible without opening the card.

Session history is one sheet shared by the shell and every canvas card. Fork
lists the chat's prompts newest-first and branches *before* the chosen prompt;
the new chat opens with that prompt back in its composer, and the history above
it is copied (message rows and the session transcript together). Checkpoints
list the run snapshots captured while the agent wrote files and restore them
with the same two-step confirm as rewind. The composer's queue pullout lists
the prompts waiting behind the running turn; sending with text while a run is
live steers it into that queue, and attachments wait for the next turn.

Uploaded documents open in a full-window preview instead of leaving the app.
DOCX paragraphs and XLSX rows are parsed from their Office zip parts by the
server, PDFs reuse the same text extractor as the `read_pdf` tool, and source
files render in a virtualized line view with a language label. Images and
audio keep their existing lightbox/player; unknown binaries keep the download
chip.

The palette's **Open terminal** command starts a real PTY in the active
workspace. The pane polls only new output, keeps the last 240 KB, strips ANSI
cursor/colour sequences (Rune text has no terminal emulator), and sends input,
Ctrl+C and stop through the server's `ProcessManager`. It is separate from
agents' background jobs, and closing the pane kills its shell.

**Open browser** previews the same `agent-browser` session the browser tool
drives: type a URL, press Open, and the pane captures the real page with its
title. Refresh recaptures; the desktop app shows the PNG in the native image
cache. The web build explains that the screenshot path is desktop-only rather
than trying to read a server-local file.

**Switch server…** manages saved Stark backends in `servers.json` beside the
desktop preferences. Choosing one probes `/api/health`, installs the endpoint
for every client, drops the old chats/tabs/cards/projects/agents/terminal/
browser state, and refreshes the session list from the new backend. The
desktop app owns the switch; the web build keeps its build-time origin.

Mermaid fences in markdown render through Rune's `rune-mermaid` parser
and layout engine using the transcript's own surface, line and text colours.
Supported flowcharts, sequence/state/class/ER diagrams, charts and the rest
draw without JavaScript or a web view; unsupported diagram types and an
unparseable fence fall back to the ordinary code card, and several diagrams
in one transcript are keyed under their own parent.

Installed builds run through `StarkRune.exe` (the launcher). It owns the
bundled `stark-server`, starts the UI from `app/<version>`, and applies a
staged update only after the UI exits. `current.json` is the atomic switch;
`ready.json` is a downloaded build waiting for the titlebar Restart; `pending.json` is
the explicit restart handoff; `blocked.json` records a version that failed to
start. A failed new build rolls back to the previous version automatically.
`runtime/updater.log` records every check, download, verification, stage and
failure, because the UI's stderr is discarded.

The launcher is a Windows GUI-subsystem binary, so the shortcut does not open a
terminal. The launcher, UI and bundled server embed `stark.ico`; the shortcuts
use it and carry the `com.stark.rune` AppUserModelID, and the Rune UI sets the
same ID plus its live window icon. Launcher or shortcut changes are delivered
by the Setup; the automatic update payload replaces only the staged build and
`app/<version>`.
Every push to master publishes a signed build to the dedicated public feed
repo (`davinakmalyasha/Stark_Rune_Releases`), and the installed app checks that
feed 10 seconds after launch and every 10 minutes. The rolling `rune-master` release on the
main repo carries the matching installer. The VPS is deployed from the same
commit by `build-linux`/`deploy-vps`, and its `/api/health` reports the
revision in `build`.

Rune keeps its data in `%LOCALAPPDATA%\StarkRune\data`
(override with `STARK_HARNESS_ROOT`); use Settings' backup import to adopt an
existing `D:\StarkData` tree instead of running two servers on one database.
The launcher refuses to reuse a backend on port 8124 unless it reports the
same app version, so a development server cannot silently capture the
installed app.

Development uses `scripts/dev-rune.ps1` (latest master against the repo harness
root) and `scripts/check-rune.ps1` (format, clippy, tests). Packaging and feed
details live in `packaging/RELEASE.md`.

State is plain Rust. `TranscriptHost`, `CanvasHost`, `ProjectsHost`,
`SettingsHost` and related traits let shared views resolve the active thread
or panel without borrowing the whole app. Handlers capture stable IDs or
keys, never row indices, because virtual rows and memo reuse can move a row.

### Keyboard

- `Ctrl+K` or `Ctrl+Shift+P` opens the command palette: shell actions, open
  sessions and recent sessions, filtered as you type. `↑`/`↓` move, `Home`/
  `End` jump, `Enter` runs and `Esc` closes.
- `Ctrl+F` opens find over the active transcript. `Enter`/`↓` moves to the
  next occurrence, `Shift+Enter`/`↑` to the previous one, and the active row
  paints a temporary inset ring while the bar is open.
- `Ctrl+Tab` and `Ctrl+Shift+Tab` cycle the open session tabs, scrolling the
  active tab into view.
- The palette's **Fork session…** and **Restore checkpoint…** commands open the
  session-history sheet on their matching tab. A user message's branch action
  forks from that prompt directly.

`stark-theme` and the Rune layout primitives are the source of truth for
colors, spacing, radii, type and timing. Where a CSS-like name describes
behavior Rune does not expose directly, look for a behavior primitive in
Rune's source first. When the behavior genuinely does not exist, keep the
closest honest implementation and record the boundary here rather than
approximating silently.
