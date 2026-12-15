---
name: OpenCode
description: Use this skill for any question about Stark itself, including how it works, using or configuring it, troubleshooting it, developing plugins or integrations, using the server or API, and contributing to the codebase. Also use it for Stark agents, commands, skills, tools, permissions, MCP servers, providers, models, themes, keybinds, formatters, and the Rune desktop app.
---

# Stark

This is an index of core Stark concepts. Stark ports upstream OpenCode
behavior byte-identically where it has an equivalent surface, and keeps
Stark-owned multi-level agents, visual design, island/live mode, cloud,
and group projects on top. Before answering a question or editing
config, read the repo sources of truth: `docs/architecture.md`,
`docs/chat-event-contract.md`, `docs/agent-builder-api.md`, and
`vendor/VENDOR.md` (upstream pins and the byte-identical map). The
vendored upstream tree at `vendor/opencode` (backend/CLI under
`packages/`; the Rune desktop app under `packages/desktop/`) is a
read-only reference: read it to answer how upstream behaves,
never edit it.

## Layout

- `backend-rs/` — the Rust server and crates (`stark-server` HTTP/SSE
  API, `stark-core` run loop, `stark-tools` tools + Code Mode,
  `stark-store` SQLite, `stark-providers`, `stark-config`,
  `stark-orchestration`, `stark-policy`, `stark-sandbox`,
  `stark-voice`, `stark-contract`).
- `desktop-rune/` — the Rune desktop and web apps (see
  `vendor/VENDOR.md` for the pinned Rune revisions).
- `backend-rs/codemode-worker/` — the TypeScript Code Mode worker
  (`@opencode/codemode` + `psychoscript`); rebuild with `bun run build`
  after TS changes.
- `scripts/vendor-pull.ps1` refreshes vendored upstream pins;
  `scripts/check-rune.ps1` is the full format/lint/test gate for both
  workspaces.

## Configuration

- Providers and models: `.deep_agents/config/providers.json`
  (provider id → models with canonical ids, labels, context windows,
  reasoning/freeform flags, optional upstream `package`/`settings`/
  `variants` used by the prompt plugins).
- Agents: built-ins are compiled in; custom agents live under
  `.deep_agents/config/agents/<key>.json` (system prompt, persona,
  tools, skills, MCP allowlists, access).
- Layered JSONC documents (global < `OPENCODE_CONFIG` < project
  ancestors < `OPENCODE_CONFIG_CONTENT`): instructions globs/URLs,
  `mcp` server definitions, and `experimental.*` flags come from
  these. Flags default on in local/dev builds and off in releases,
  except opt-in-only flags (`todo`, `env_secrets`, `model_speeds`)
  which must be named via `OPENCODE_FLAGS` or `experimental.<key>`.
- MCP servers: `.deep_agents/mcp_servers.json` plus the document
  `mcp` key; both Stark's flat shape and upstream's discriminated
  `local`/`remote` shapes are accepted.

## Core concepts

- Sessions are chats (`/api/session/*`): workspace id is the project,
  parent chat is the parent session. The run loop is upstream's:
  prompt admission through the inbox (steer by default, queue waits),
  one provider step per turn-loop iteration, tools dispatched through
  `stark-tools`, durable history in rollouts.
- Code Mode: `execute` runs JavaScript in the worker against the
  catalog (`tools.*`, `fetch`, `llm()`, `agent()`); catalog tools
  cannot be called directly outside `execute`.
- Instructions assemble in upstream source order (codemode → MCP →
  references → skills → discovery → built-ins → cwd → API entries →
  agent) and freeze into an epoch baseline at session start;
  instruction updates append as chronological notices.
- Internal plugins (goal, optimize prompt templates, verbosity,
  identity, warming, home-memory, fork-notice, tool-input-repair)
  run as compiled Rust built-ins; the goal verdict loop, prompt
  optimization per model family, and `text_verbosity` option follow
  upstream's plugins.
- Shell runs on the persistent-PTY daemon (protocol v9 pipes);
  `/api/experimental/pty` plus the WebSocket connect with single-use
  tickets mirror upstream's persistent-PTY surface.

## Diagnostics

- Server logs and state live under the harness root
  (`.deep_agents/`): `mcp_oauth/`, `pty/handoff.json`, job records
  under `jobs/`, retained MCP catalogs under `mcp/retained/`.
- Verify changes with `cargo test` in the affected crate and the
  full gate `scripts/check-rune.ps1` before calling work done.
