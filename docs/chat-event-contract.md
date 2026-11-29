# Chat run event contract

This is the transport contract between `stark-server` and both Rune targets
(native and wasm). Types live in `shared/stark-protocol`; this page explains
the sequencing rules a client must follow.

## Command

```http
POST /api/chats/{chat_id}/run
```

```json
{
  "prompt": "…",
  "model": "…",
  "temperature": 0.7,
  "workspace_path": "D:/work",
  "workspace_id": "_general",
  "workspace_kind": "general",
  "attachments": [],
  "command_id": "cmd_…"
}
```

- `202` means **admitted**, not completed. The body is
  `{accepted, chat_id, run_id, after_seq, route_warning, agent_hash, agent_changed}`.
- `command_id` is the idempotency key. A retry with the same id and payload
  returns the original `202`; the same id with a changed payload returns
  `409 {"code":"command_conflict"}`. The admission receipt is written to
  `.deep_agents/command_ledger.json` before the `202`, so it survives a restart.
  A command is `pending` until its run future is live. Startup recovery checks
  the run's checkpoint manifest: a started command becomes `admitted`, one that
  never started becomes `abandoned` and a retry gets
  `409 {"code":"command_abandoned","retryable":true}` instead of a dead run id.
- `409 already_running` means a different command is live on this chat.
- `503 draining` / `429 busy` are refusals; nothing was admitted.

## Streams

`GET /api/chats/{chat_id}/events` is live-only. Its first frame is
`server.connected`:

```json
{"type":"server.connected","chat_id":"c1","running":true,"seq":42,"run_id":"r1"}
```

`GET /api/chats/{chat_id}/log?after=<seq>&follow=1` replays durable frames and
ends the replay with a flat `log.synced`:

```json
{"type":"log.synced","aggregateID":"c1","seq":42}
```

Both streams use the same envelope:

```json
{
  "id": "evt_c1_42",
  "type": "delta",
  "created": 1760000000000,
  "durable": {"aggregateID": "c1", "seq": 42, "version": 1},
  "data": {"kind": "text", "role": "assistant", "text": "…"}
}
```

`durable` is present only on replay frames. `id` is ephemeral and must never be
used as a cursor.

## Recovery order

```text
after_seq floor
  -> server.connected watermark
  -> durable catch-up (?after=<floor>, exclusive)
  -> buffered live handoff (deduped by durable seq)
  -> terminal reconciliation (/api/state when no terminal frame arrived)
```

1. Register the live subscription at admission, before the `202` is returned.
2. Connect `/events`; keep frames buffered while catching up.
3. Replay `/log` from `after_seq`, applying frames in ordinal order.
4. On `log.synced`, apply buffered live frames whose ordinal is newer.
5. `done`/`error` are terminal. `done` is emitted exactly once by the
   terminal supervisor after the agent status is persisted. EOF is not success:
   probe `/api/runs/active?chat_id=` and `/api/state?chat_id=` before deciding.
6. Reconnect by replaying from the highest applied ordinal.

`stark_protocol::RunRecoveryMachine` implements this ordering as a pure state
machine; native and wasm drivers execute its effects.

## Invariants

- One chat has at most one live run.
- The durable ordinal is the only replay cursor.
- Canonical model history is the rollout JSONL; SQLite messages are the UI
  projection.
- Live delivery is best-effort; durable replay is authoritative.
