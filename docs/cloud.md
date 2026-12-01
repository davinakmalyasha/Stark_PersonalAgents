# Cloud handoffs

A cloud handoff moves a chat, a whole workspace, or a group project from this
machine to a paired VPS. The local copy is never deleted. The VPS imports by id
so chats, canvas watches, delegations, and group worker chats keep the same
identities.

The feature has three parts:

1. **Transfer** — `POST /api/cloud/send` builds a scoped zip and pushes it to
   `POST /api/cloud/receive`.
2. **Continue** — the desktop can switch its whole API surface to the cloud
   backend (`GET /api/cloud/connect`), or the VPS can run the imported work on
   its own (a chat task or a group board).
3. **Return** — `POST /api/cloud/handoffs/{id}/pull` asks the receiver for the
   current result and brings it back. Chats merge by message id, workspace
   changes land in a review worktree, and a group board is imported paused.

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
sender view: queued | preparing | uploading | staged | failed |
             imported | running | paused | done | returned | stopped
```

`staged` means no cloud target is configured; the package path is ready to carry
over. `failed` keeps the error on the handoff and can be retried with
`POST /api/cloud/handoffs/{id}/retry` once the target/token is fixed.
`remote_state` on the sender carries the receiver's live state; `returned` is
set after a pull. The local handoff outbox keeps the newest 12 packages and
removes older zips automatically.

Whole-workspace sends (`chat_id` and `group_id` omitted) package every chat in
the workspace. A chat or workspace send is refused while one of its chats is
running. A workspace send with a task creates a new cloud chat in that
workspace and starts the task there; without a task it is a transfer only.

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

## Returning work

`POST /api/cloud/handoffs/{id}/pull` is the explicit return step. It fetches
`GET /api/cloud/handoffs/{id}/export` from the receiver (token-authenticated),
then applies the result locally:

- **Chat** — remote messages are merged by id. Local-only messages are kept;
  a same-id difference is reported as a conflict. `{"replace":true}` replaces
  the local history with the cloud copy.
- **Workspace** — the receiver's branch, patch, and untracked files are imported
  into a new local review branch and worktree under
  `.deep_agents/worktrees/`. The live working tree is never modified. The
  handoff records `return_branch`, `return_path`, and a short `return_stat`.
- **Group** — the cloud board is imported on the returned review worktree and
  the previous local board moves to Trash. A running local board refuses the
  return until it is stopped.

Pulls are refused while the receiver still reports an active chat run or group
board. The handoff records `pulled_at`, `return_branch`, `return_path`, and a
short `return_note` summary. `POST /api/cloud/handoffs/{id}/apply` is a
separate, explicit merge of that review branch into the live checkout; it
refuses a dirty tree and leaves conflicts in the checkout for the user.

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
GET  /api/cloud/handoffs?sync=1
GET  /api/cloud/handoffs/{id}
POST /api/cloud/handoffs/{id}/retry
GET  /api/cloud/handoffs/{id}/export  (receiver; returns a zip)
POST /api/cloud/handoffs/{id}/pull    {"replace":false}
POST /api/cloud/handoffs/{id}/apply   (merge a returned branch into the live tree)
POST /api/cloud/handoffs/{id}/stop    (stop the remote chat run or board)
POST /api/cloud/send
POST /api/cloud/receive
```

`?sync=1` refreshes local handoff records from the receiver before returning
them. Remote state is reported as `remote_state` (`running`, `paused`,
`finished`, `done`, `failed`, `imported`) plus `remote_run` and
`remote_checked_at`. A `sync_error` is returned separately so a stale status
does not hide the local handoff list.

Non-loopback API calls require `X-API-Token`. Native builds send the active
server profile's token on every API, SSE, and upload request. The token is kept
in the local `servers.json` preferences (never exported).

## Desktop

- **Cloud panel** — connection card, one-click send for the current chat,
  workspace, or group, active handoffs, and recent history. Setup, workspace /
  chat / group picking, and handoff details live in wide sheets.
- **One-click handoff** — a chat card’s menu and the command palette both offer
  `Send current chat to cloud`; the send runs as soon as the cloud board is
  available.
- **Cloud activity** — filters for `All`, `Active`, `Needs attention`, and
  `Returned`, with counts and per-handoff details.
- **Return** — the handoff detail sheet offers `Bring back` and `Replace local`
  for chats; returned workspaces expose their review branch and path.
- **Open on cloud** — adds/updates a `Cloud <host>` server profile with the
  loopback token, health-checks it through the existing server switcher, then
  opens the imported chat or group board.
- **Back to local** — the same Cloud panel returns to the saved local profile
  when the desktop is currently on the cloud backend. Sending is disabled
  while the cloud backend itself is active.
- **Composer Cloud target** — hands the chat plus the prompt to the cloud and
  switches the backend. Once on a cloud backend the toggle becomes a static
  “Cloud backend” badge.
- **Sidebar cloud badge** opens the panel focused on that chat. The group modal
  cloud action opens the panel focused on that project. The rail shows an
  active / needs-attention dot from the current handoff list.
- **Running chat attach** — opening a chat whose run is already active follows
  `/events`, then recovers through `/log` on a disconnect, so VPS work started
  before the desktop connected stays live.

## End-to-end tests

`backend-rs/crates/stark-server/tests/cloud_e2e.rs` starts two real server
processes with separate harness/projects roots and a mock provider. It covers:

- chat + attachments + git bundle/patch + untracked files,
- the handoff task actually running on the receiver,
- returning the finished chat (remote messages merge into the local copy),
- returning workspace changes into a review worktree without touching the live tree,
- whole-workspace handoff,
- group import, workspace rebase, local pause, VPS completion, and return,
- non-loopback auth with a bad token, then retry after fixing the token.

Run it with:

```bash
cd backend-rs
cargo test -p stark-server --test cloud_e2e
```
