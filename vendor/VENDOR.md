# Vendored upstream references

This directory holds the upstream repositories Stark follows. They are the
source of truth for how core features are implemented. Stark code must follow
them byte-identical in behavior; only Stark's visual design (tokens, layout
constants, dark theme) and Stark-owned backend concepts may differ.

| Reference | Submodule | Upstream branch | Pinned SHA (update on pull) |
|---|---|---|---|
| opencode-rune (Rust desktop UI) | `vendor/opencode-rune` | `dev` | `f964e33b9326145b117b8e0f7053cec2e1800750` |
| opencode (agent backend/CLI) | `vendor/opencode` | `dev` | `97c1d139333aa15f8fe260f4230e3c828c2e02b4` |

Rune framework revs (must stay in lockstep):

| Consumer | Rune rev |
|---|---|
| `vendor/opencode-rune` pins | `3a642a498114e136700108f12353105ea5d81f60` |
| `desktop-rune` pins (`desktop-rune/Cargo.toml` + `Cargo.lock`) | `a990f2b9ad5f2644a9b69ee7c245f4829a0343c5` |

## What follows upstream byte-identical

Behavior and protocol follow upstream; only Stark's visual design (tokens,
dark theme) and the Stark-owned concepts below may differ. When upstream
changes one of these, port the change; do not invent a Stark variant.

- Run lifecycle / inbox: `vendor/opencode/packages/core/src/session/prompt.ts`,
  `inbox.ts`, `execution.ts`, `run-coordinator.ts`, `session.ts`;
  client `vendor/opencode-rune/apps/desktop/src/session/inbox/*`,
  `session/events/*`, `session/pages/*`,
  `crates/opencode-runtime/src/machines/*`.
- Stream/SSE: `vendor/opencode/packages/server/src/event-feed.ts`,
  `handlers/event.ts`, `core/src/session/event.ts`, `message-updater.ts`;
  client `session/events/stream/*`, `events/incoming.ts`.
- Tool calling + subagents: `vendor/opencode/packages/core/src/tool/*`,
  `session/subagent-*.ts`, `stop-tree.ts`;
  client `crates/session-view/src/tools/*`, `activity/*`, `subagent_card.rs`,
  `features/subagents/*`, `features/inbox/*`.
- Shell/PTY: `vendor/opencode` schema `shell/pty/persistent-pty`,
  `server/src/handlers/shell|pty|persistent-pty*`;
  client `crates/terminal/*` (`persistent_pty.rs`, `pty.rs`),
  `features/subagents/src/shells/*`, `features/terminal-surface/*`.
- Memory/context: `vendor/opencode/packages/core/src/session/context*.ts`,
  `compaction*.ts`, `instructions*.ts`, `skill.ts`;
  client `crates/session-view/src/compaction.rs`, `usage.rs`, `sources_chip.rs`.
- Codemode: `vendor/opencode/packages/codemode/src/codemode/*` (tool contract,
  snapshot/identity, step cap).
- Session timeline/projection/composer/pickers/menus as listed before:
  `crates/session-view/src/timeline/*`, `turns/*`, `working.rs`,
  `run_state.rs`, `apps/desktop/src/session/*`, `apps/desktop/src/shell/*`.

If a Stark adaptation is unavoidable, note it inline with
`// DIVERGES FROM vendor/opencode(-rune) (<path>): <reason>` so the next pull
can re-check it.

## What stays Stark-owned (concepts, not upstream code)

- Modular multi-level agents: orchestrator/workspace agents, mailbox, wake,
  leases, registry, custom agent JSON
  (`backend-rs/crates/stark-core`, `stark-server/src/durable_agents.rs`,
  `docs/agent-builder-api.md`).
- Visual design: tokens, layout constants, dark theme.
- Island / live mode: `desktop-rune/.../island.rs`, `presence.rs`, voice.
- Cloud handoffs (`docs/cloud.md`) and group projects (`docs/group-projects.md`).
- Chat run event contract (`docs/chat-event-contract.md`) only where it
  documents Stark's durable inbox/steer/queue transport of the upstream model.

## Updating (this is the "just pull" workflow)

```powershell
# Update both references to latest upstream dev, then record the SHAs below.
.\scripts\vendor-pull.ps1
```

The script runs `git submodule update --remote --merge` for both entries,
prints the new SHAs, and prints the rune rev `vendor/opencode-rune` now pins
(from its `Cargo.toml`) so `desktop-rune/Cargo.toml`, `Cargo.lock`, and the pin
table above can be bumped in the same commit. Then re-run
`.\scripts\check-rune.ps1` and port any upstream behavior changes before
pushing.
