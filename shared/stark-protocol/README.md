# `stark-protocol`

One wire contract for the Stark backend and both desktop targets (native and
wasm). This crate owns **types only**:

- event envelope, deltas, durable metadata and control frames;
- command/response bodies and typed API errors;
- stable id newtypes and the explicit `ThreadId`;
- replay cursors and the pure `RunRecoveryMachine`;
- the typed `CanvasDocument`;
- `AppState` / usage DTOs;
- the session inbox contract (`Delivery`, `RunInput`, optional prompt id).

It has no runtime, no I/O, no `rune`, no `axum`, and no path dependencies. The
guardrail test enforces that.

## Invariants

1. `HTTP 202` means **admitted**, not completed.
2. The durable rollout ordinal (`durable.seq`) is the **only** replay cursor.
   Ephemeral `evt_` ids are never compared or resumed from.
3. Live SSE is best-effort. Durable replay is authoritative.
4. Client and server fold the same envelopes. Recorded streams and live
   streams must parse through one path.
5. Backend owns durable truth. The UI owns interaction state and projections.
6. `ThreadId` is captured at render time. Card order or "currently open" is
   never a target.
7. A prompt's inbox id becomes its user-message id. Delivery writes the message
   and acknowledges the inbox row in one transaction.

## Envelope

Live and durable frames share one data-only envelope:

```json
{
  "id": "evt_c1_6",
  "type": "delta",
  "created": 1760000000000,
  "durable": { "aggregateID": "c1", "seq": 6, "version": 1 },
  "data": { "kind": "text", "role": "assistant", "text": "hi" }
}
```

`durable` is present only on replay frames. `log.synced` is the one flat
control frame:

```json
{ "type": "log.synced", "aggregateID": "c1", "seq": 6 }
```

## Run recovery order

```text
after_seq floor
  -> server.connected watermark
  -> durable catch-up (?after=<floor>, exclusive)
  -> buffered live handoff (deduped by durable seq)
  -> terminal reconciliation (/api/state when no terminal frame arrived)
```

`RunRecoveryMachine` returns effects (`ConnectLive`, `FetchDurable`,
`ApplyDurable`, `BufferLive`, `ApplyLive`, `Settle`, …) and never performs I/O.
Native and wasm drivers execute the effects; the ordering is tested once here.

The live subscription is registered **at admission**, before the 202 is
returned. Otherwise events emitted between admission and the first `/events`
connection are lost; `after_seq` alone cannot recover them because the durable
log is written asynchronously. `stark-orchestration` does this in
`RunManager::claim` and replays a repeated `command_id` from
`.deep_agents/command_ledger.json` (bounded to 256 records).

## Adoption

Phase 0a introduced this crate and re-exported the old
`stark_contract::{Delta, AppState, ServerEvent}` paths. Later phases move each
consumer to `stark_protocol` directly, then delete the compatibility re-exports.

The canvas schema is additive. Existing `PUT /api/ui/state` payloads stay
untouched until the document store lands; the typed schema exists so the
migration cannot silently drop project cards again.
