# Cloud handoffs

A cloud handoff moves a chat, a whole workspace, or a group project from this
machine to a paired VPS. The local copy is never deleted. The VPS imports by id
so chats, canvas watches, delegations, and group worker chats keep the same
identities.

The feature has two parts:

1. **Transfer** — `POST /api/cloud/send` builds a scoped zip and pushes it to
   `POST /api/cloud/receive`.
2. **Continue** — the desktop can switch its whole API surface to the cloud
   backend (`GET /api/cloud/connect`), or the VPS can run the imported work on
   its own (a chat task or a group board).

## Package contents

```text
manifest.json
chats/<chat_id>.json                 one file per imported chat
rollouts/<chat_id>.jsonl             durable trace when present
uploads/<workspace>/<chat>/<file>    attachments referenced by those chats
memory.md                            workspace memory index
group/...                            PROJECT.md, .gp/state.db snapshot, notes/tools
workspace.bundle                     git bundle (all refs) when the folder is a repo
workspace.patch                      binary diff for staged/unstaged tracked changes
workspace-untracked.zip              untracked files (gitignore respected)
workspace-tree.zip                   filtered tree fallback for non-git/oversize repos
```

The work folder is sent exactly as it is on disk:

- Git repos ship a bundle plus a `HEAD` patch, so the VPS gets committed
  history and uncommitted work without touching the local branch.
- Non-git folders, or bundles larger than 96 MiB, fall back to a filtered tree
  (`.git`, `.deep_agents`, `node_modules`, `target`, build caches, `.env*` are
  excluded).
- Packages are capped at 256 MiB and streamed to the receiver.

`.env`, job queues, checkpoints, logs, voice models, SQLite `-wal`/`-shm`
sidecars, and absolute paths never travel.

## Sending

```http
POST /api/cloud/send
{
  "workspace_id": "ws-…",
  "chat_id": "chat-…",       // chat handoff
  "group_id": "polish-…",    // group handoff (wins over chat_id)
  "task": "finish the failing tests",
  "start": true,
  "branch": "cloud/optional"
}
```

The response returns immediately with a handoff in `status:"queued"`; the
package is built in the background. Statuses:

```text
queued -> packaging -> staged | sending -> sent | failed
                                         received (VPS)
```

`staged` means no cloud target is configured; the package path is ready to carry
over. `failed` keeps the error on the handoff and can be retried with
`POST /api/cloud/handoffs/{id}/retry` once the target/token is fixed.

Whole-workspace sends (`chat_id` and `group_id` omitted) package every chat in
the workspace. A chat or workspace send is refused while one of its chats is
running.

### Group safety

A group send:

1. pauses the local board before packaging,
2. waits up to 10 seconds for the current item to settle (otherwise returns an
   actionable 409),
3. packages the paused board,
4. leaves the local board paused after a successful push so it cannot claim
   duplicate work.

`start:true` resumes the imported board on the VPS through the normal group
runner. The optional `task` is posted as an owner note to the imported board.

## Receiving

```http
POST /api/cloud/receive?force=0
Content-Type: application/zip
X-API-Token: <pairing token>
```

- Validates the manifest, ids, branch name, zip paths, database integrity, and
  size before writing.
- Imports chats by id. An existing chat keeps its current state unless
  `force=1`; the same handoff id is idempotent.
- Resolves the workspace from its portable `%PROJECTS_ROOT%`/`rel` record and
  imports the work folder only when the target folder is missing. An existing
  non-empty folder is kept; the handoff never overwrites VPS work silently.
- Re-clones a stored repository as a fallback when a package has no workspace
  payload.
- Re-bases a group project onto the receiver's work folder, stops stale runs,
  releases `doing` items, and preserves the schedule and cycle.
- If the manifest has `start:true` and a task, the receiving server calls the
  normal `start_run` path for the chat after import. Group `start` resumes the
  board. The handoff records `run_id`/`run_error`, so retries do not start a
  second run.

## Target configuration and auth

The server resolves the cloud target in this order:

1. `.deep_agents/cloud/config.json` + `.deep_agents/secrets/cloud.json`
2. `STARK_CLOUD_URL` + `STARK_CLOUD_TOKEN`

The token is private (`0600` on Unix) and is never included in status responses
or packages. `GET /api/cloud/connect` reveals it only to a loopback caller, for
the desktop backend switch.

```http
GET  /api/cloud/status
GET  /api/cloud/config
POST /api/cloud/config   {"url":"http://100.x:8123","token":"…"}
POST /api/cloud/test
GET  /api/cloud/connect  (loopback only)
GET  /api/cloud/handoffs
GET  /api/cloud/handoffs/{id}
POST /api/cloud/handoffs/{id}/retry
POST /api/cloud/send
POST /api/cloud/receive
```

Non-loopback API calls require `X-API-Token`. Native builds send the active
server profile's token on every API, SSE, and upload request. The token is kept
in the local `servers.json` preferences (never exported).

## Desktop

- **Cloud panel** — target settings and test, chat/workspace or group picker,
  task, `Start on cloud`, handoff cards, retry, and open actions.
- **Open on cloud** — adds/updates a `Cloud <host>` server profile with the
  loopback token, health-checks it through the existing server switcher, then
  opens the imported chat or group board.
- **Composer Cloud target** — hands the chat plus the prompt to the cloud and
  switches the backend. Once on a cloud backend the toggle becomes a static
  “Cloud backend” badge.
- **Sidebar cloud badge** opens the panel focused on that chat. The group modal
  cloud action opens the panel focused on that project.
- **Running chat attach** — opening a chat whose run is already active follows
  `/events`, then recovers through `/log` on a disconnect, so VPS work started
  before the desktop connected stays live.

## End-to-end tests

`backend-rs/crates/stark-server/tests/cloud_e2e.rs` starts two real server
processes with separate harness/projects roots and a mock provider. It covers:

- chat + attachments + git bundle/patch + untracked files,
- the handoff task actually running on the receiver,
- whole-workspace handoff,
- group import, workspace rebase, local pause, and VPS completion,
- non-loopback auth with a bad token, then retry after fixing the token.

Run it with:

```bash
cd backend-rs
cargo test -p stark-server --test cloud_e2e
```
