# `stark-orchestration`

Application services between transport and the agent runtime.

## Owned today

- **`RunManager`** — one live run per chat, the machine-wide cap, shutdown
  state, steering/follow-up queues, cached terminal state, and the
  admission-time live receiver.
- **`RunSupervisor`** — the single terminal path: persist agent status, cache
  the final `AppState`, emit `done` exactly once, then notify projections.
- **`CommandLedger`** — durable `command_id` → admission receipt records.
  `FileCommandLedger` writes before acknowledging, bounds its history to 256
  entries and keeps a corrupt file as `<name>.corrupt` instead of failing
  startup. `MemoryCommandLedger` is for tests.
  The receipt is durable before the run is spawned. A crash in that small
  window leaves a receipt without a live run; the client reconciles via
  `/api/state` and a fresh command id starts a new run. Closing that window
  needs the pending-command recovery part of the outbox phase.
- **One concurrency definition** — `STARK_MAX_CONCURRENT_RUNS` is parsed once
  (`10` default, `0` unlimited). Admission and status endpoints share it.

## Boundary

```text
stark-server (HTTP/SSE)
        |
        v
stark-orchestration (admission, registry, ledger)
        |
        v
stark-core (agent loop)
```

`stark-orchestration` may depend on `stark-protocol` and `stark-store`; it must
not depend on `stark-server`, Rune, or any desktop crate.

## Still in `stark-server`

These move here next, one at a time, without behavior changes:

- `DurableAgentSupervisor` — move the remaining agent loop/wake path here.
  Mailbox leases and ack-after-finish already live in `AgentStore`.
- `GroupRunner` — transactional plan/item lifecycle and worker admission.
- `ScheduleDispatcher` — due-schedule selection and dispatch.
- `DurableOutbox` — acknowledgement after downstream work is recorded.

Until then, the server's remaining orchestration calls this crate for
admission and uses the same `stark-protocol` DTOs.
