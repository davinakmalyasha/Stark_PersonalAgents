# Tool contract v10 (frozen wire spec)

`tool-specs.json` is the single model-facing tool contract for the Rust server:
67 tools across eight built-in scopes (developer, general, house, dfd,
orchestrator, devops, explore, ui). It is validated by `stark-contract`
(`contract_version: 10`, `tool_count: 67`) and consumed by
`stark-tools::tool_specs_for_scope_with_access`; the runtime inventory in
`stark-tools/src/inventory.rs` must stay one-to-one with its exposed tools.

## Surfaces

- **Workspace tools** — the DeepSeek Harness -> Codex aligned workspace surface
  used by Developer, General, House, DFD, DevOps, UI and Explore.
- **Orchestrator tools** — workspace/registry, delegation, grouping, notes,
  schedules and canvas tools.
- **OpenCode-native tools** — `opencode.models`, `opencode.session.*`
  (rename/move/search/read/create/prompt/interrupt), `opencode.worktree_*`,
  `opencode.list_mcp_resources`/`opencode.read_mcp_resource` and
  `opencode.list_mcp_events`.
- **Code Mode** — `execute` (full_codemode adds timeout/background and the pin
  set); `cancel` is registered while `full_codemode` is enabled and `wait`
  only while `full_codemode && codemode_wait && !subagent_join`.

The write tool (`{path, content}`) is part of the contract; legacy names
(`read_file`, `edit_file`, `search_code`, `run_command`, `call_subagent`,
`ask_user`, `todo_write`) are not. A dispatch denylist remains for old
transcripts.

## Developer manifest (41)

```
apply_patch, artifact_create, artifact_delete, artifact_read, artifact_update,
ask_user_question, cancel, classify, close_agent, edit, execute, generate_image,
generate_video, glob, grep, interrupt_agent, job, message_agent,
opencode.list_mcp_events, opencode.list_mcp_resources, opencode.models,
opencode.read_mcp_resource, opencode.session.create, opencode.session.interrupt,
opencode.session.move, opencode.session.prompt, opencode.session.read,
opencode.session.rename, opencode.session.search, opencode.worktree_create,
opencode.worktree_list, opencode.worktree_remove, read, shell, skill, spawn_agent,
todowrite, wait, wait_agent, webfetch, write
```

## Code Mode

`full_codemode` is an experimental flag (default on in debug/dev builds, off in
releases). The developer defaults to OpenCode's base Code Mode: core tools
(`shell`, `read`, `apply_patch`, `edit`, `write`, `glob`, `grep`, `webfetch`)
stay direct, the long tail is catalog-only and runs through `execute` with the
`tools` global. `tool_search` is General-only. A direct call to a catalog tool
is repaired into an implicit one-call program and returns a `<tool-repair>`
note. `code_mode: "only"` selects the execute-only full surface, `"hybrid"` the
base surface and `"off"` removes `execute`. Full mode pins file/shell tools,
adds `timeout`/`background` inputs and hides `glob`/`grep`/`webfetch`;
`cancel`/`wait` follow the upstream flag gates (`wait` is suppressed by
`subagent_join`).

Programs run in the Bun sidecar (`../codemode-worker`), call back into Rust
dispatch, and use dotted paths (`ib.server.tool`). Pinned tools are listed
inline; lookup/idempotent metadata follows upstream tool options
(`read`/`websearch` idempotent in full mode; `opencode.models`,
`opencode.session.search/read`, MCP resource/events, artifact_read and
worktree_list/automation_list/machine_list always).

`execute` is declared freeform (`{ type: "text", field: "code" }`); providers
that advertise no freeform format receive the same tool as a JSON function.
The description text is byte-matched to upstream dev `1b0a3af3` in
`codemode/mod.rs::execute_description` (fixtures under `codemode/testdata/`).

## Editing

Do not add a tool to `scope_map` without a matching `ToolMeta` entry in the
unified inventory and a dispatch arm. Tests fail loudly when contract, inventory
or counts drift. `backend-rs/crates/stark-server/openapi.json` is a byte copy of
the pinned upstream protocol spec (`vendor/opencode/packages/protocol/openapi.json`).

Rules for custom definitions:

- `tools` is the complete allowlist; omitted tools means an invalid definition.
- Unknown tools/skills/MCP servers are rejected on save.
- Read-only agents cannot receive mutating tools (specs filter with the same
  inventory guard dispatch uses).
- Custom Code Mode is opt-in `hybrid` and requires `execute` in the closed
  list. Custom `only`/`full_codemode` are rejected and remain built-in
  Developer features.
- `routing` is custom-only, unique-match, and ignored when an explicit agent
  or chat agent key exists. Paths are normalized absolute globs; `repos`
  match a normalized `host/owner/repo` git remote. When both are present,
  both must match. Relative or empty rules fail save validation and are
  dropped with a warning on load.
- Explicit workspace -> agent bindings are user-written only; routing never
  persists one.
