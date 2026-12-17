# Vendored upstream reference

This directory holds the upstream repository Stark follows. It is the source
of truth for how core features and the Rune desktop UI are implemented. Stark
code must follow it byte-identical in behavior; only Stark's visual design
(tokens, layout constants, dark theme) and Stark-owned backend concepts may
differ.

| Reference | Submodule | Upstream branch | Pinned SHA (update on pull) |
|---|---|---|---|
| opencode (agent backend/CLI + Rune desktop UI) | `vendor/opencode` | `dev` | `1b0a3af3b35fec28b7dc45288116f91a344a8a05` |

The Rune desktop app lives inside the official reference at
`vendor/opencode/packages/desktop/` (`apps/`, `features/`, `crates/`,
`plugins/`, `skills/`, and assets). The former `vendor/opencode-rune`
submodule was removed because official `anomalyco/opencode` now contains that
tree. Map old references as:

```text
vendor/opencode-rune/<path>
  -> vendor/opencode/packages/desktop/<path>
```

Rune framework revs:

| Consumer | Rune rev |
|---|---|
| reference (`vendor/opencode/packages/desktop/Cargo.toml`) pins | `867889bac9ed5d1a665f2fe2480d0469c8a65cc6` |
| `desktop-rune` pins (`desktop-rune/crates/*/Cargo.toml` + `Cargo.lock`) | `867889bac9ed5d1a665f2fe2480d0469c8a65cc6` |

`desktop-rune` is aligned to the reference Rune rev by the UI workstream
(branch `feat/rune-ui-v2.6`; at this rev upstream dropped its crates.io
`[patch.crates-io]` Rune forks, so the workspace manifest carries no patch
table); `desktop-rune/crates/stark-rune-app`
path-depends on the canonical transcript crates in this submodule
(`packages/desktop/crates/session-view`, `opencode-kit`, `opencode-ui`) so
the chat renderer is byte-identical by construction. See
`docs/ui-parity-ledger.md`.

## What follows upstream byte-identical

Behavior and protocol follow upstream; only Stark's visual design (tokens,
dark theme) and the Stark-owned concepts below may differ. When upstream
changes one of these, port the change; do not invent a Stark variant.

- Run lifecycle / inbox: `vendor/opencode/packages/core/src/session/prompt.ts`,
  `inbox.ts`, `execution.ts`, `run-coordinator.ts`, `session.ts`;
  client `vendor/opencode/packages/desktop/apps/desktop/src/session/inbox/*`,
  `session/events/*`, `session/pages/*`,
  `packages/desktop/crates/opencode-runtime/src/machines/*`.
- Stream/SSE: `vendor/opencode/packages/server/src/event-feed.ts`,
  `handlers/event.ts`, `core/src/session/event.ts`, `message-updater.ts`;
  client `packages/desktop/apps/desktop/src/session/events/*`.
- Tool calling + subagents: `vendor/opencode/packages/core/src/tool/*`,
  `session/subagent-*.ts`, `stop-tree.ts`;
  client `packages/desktop/crates/session-view/src/tools/*`, `activity/*`,
  `subagent_card.rs`, `packages/desktop/features/subagents/*`,
  `packages/desktop/features/inbox/*`.
- Shell/PTY: `vendor/opencode` schema `shell/pty/persistent-pty`,
  `server/src/handlers/shell|pty|persistent-pty*`;
  client `packages/desktop/crates/terminal/*` (`persistent_pty.rs`, `pty.rs`),
  `packages/desktop/features/subagents/src/shells/*`,
  `packages/desktop/features/terminal-surface/*`.
- Memory/context: `vendor/opencode/packages/core/src/session/context*.ts`,
  `compaction*.ts`, `instructions*.ts`, `skill.ts`;
  client `packages/desktop/crates/session-view/src/compaction.rs`, `usage.rs`,
  `sources_chip.rs`.
- Codemode: `vendor/opencode/packages/codemode/src/codemode/*` (tool contract,
  snapshot/identity, step cap).
- Session timeline/projection/composer/pickers/menus as listed before:
  `packages/desktop/crates/session-view/src/timeline/*`, `turns/*`,
  `working.rs`, `run_state.rs`, `packages/desktop/apps/desktop/src/session/*`,
  `packages/desktop/apps/desktop/src/shell/*`.

If a Stark adaptation is unavoidable, note it inline with
`// DIVERGES FROM vendor/opencode (<path>): <reason>` so the next pull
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
# Update the reference to latest upstream dev, then record the SHA above.
.\scripts\vendor-pull.ps1
```

The script runs `git submodule update --remote --merge` for
`vendor/opencode`, prints the new SHA, and reads the Rune rev now pinned by
`vendor/opencode/packages/desktop/Cargo.toml` so `desktop-rune/Cargo.toml`,
`Cargo.lock`, and the pin table above can be bumped when porting UI changes.
Then re-run `.\scripts\check-rune.ps1` and port any upstream behavior changes
before pushing.
