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

- Session timeline: `vendor/opencode-rune/crates/session-view/src/timeline/*`
  (`projection`, `turns`, `tail`, `working`, `activity`), virtual rows,
  disclosure glides, scroll follower.
- Subagents: `vendor/opencode-rune/features/subagents/*` (activity capsule,
  running-work machine, drill panel) and
  `crates/session-view/src/subagent_card.rs` (Running/Done/Failed/Steered).
- Composer, pickers, prompts, menus: `apps/desktop/src/session/*`,
  `apps/desktop/src/shell/*`, `crates/opencode-ui/*`, `crates/opencode-kit/*`.
- Agent runtime protocol: `vendor/opencode-rune/crates/opencode-runtime/*`;
  backend wire behavior follows `vendor/opencode` where it defines the
  contract (`packages/opencode/src`).

When upstream changes one of these, port the change; do not invent a Stark
variant. If a Stark adaptation is unavoidable, note it inline with
`// DIVERGES FROM vendor/opencode-rune (<path>): <reason>` so the next pull
can re-check it.

## What stays Stark-owned (concepts, not upstream code)

- Multi-agent durable backend: orchestrator/workspace agents, mailbox, wake,
  leases (`backend-rs/crates/stark-core`, `stark-server/src/durable_agents.rs`).
- Modular agents: registry, custom agent JSON, capabilities
  (`docs/agent-builder-api.md`).
- Tools, skills, MCP dispatch and allowlists.
- Cloud handoffs (`docs/cloud.md`) and group projects (`docs/group-projects.md`).
- Chat run event contract (`docs/chat-event-contract.md`) where it extends
  upstream for Stark's durable inbox/steer/queue.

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
