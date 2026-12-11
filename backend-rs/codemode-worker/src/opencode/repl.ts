/**
 * Code Mode REPL sessions (`codemode_repl`): top-level declarations persist
 * across execute calls within a session.
 *
 * Port of `packages/core/src/codemode/repl.ts` (MIT, OpenCode authors),
 * trimmed to Stark's host-RPC shape: warm-session caps, IDLE TTLs,
 * `modeKey` invalidation with the empty-REPL notice, per-cell commit of the
 * live psychoscript session (`experimental.session`/`restore`/`resume`),
 * and a content-addressed blob store for unloaded bindings, both persisted
 * host-side (`repl_state_*` / `repl_blob_*` RPCs) so bindings survive a
 * worker restart.
 *
 * DIVERGES FROM vendor/opencode (packages/core/src/codemode/repl.ts):
 * - Persistence is host files (one snapshot per session+modeKey, sha256
 *   blob files) instead of upstream SQLite rows; blob writes go through
 *   immediately instead of staging in the commit transaction, so a
 *   cancelled cell can strand orphan blobs (content-addressed garbage,
 *   never referenced by a committed snapshot).
 * - No per-session lock/epoch machinery, revert release, fork sharing, or
 *   background-run tracking: Stark's session model has no REPL
 *   revert/fork surface for them to serve. The consumed-snapshot guard
 *   and leftover resumed programs are kept, process-locally.
 * - The empty notice is derived from persisted state existing under the
 *   other modeKey (or a state that could not be restored), not upstream's
 *   history-sequence check.
 * - Eviction commits are best-effort and a suspended entry is never
 *   saved: the resume snapshot owns a suspended cell's state.
 */
import { createHash } from "node:crypto"
import { Effect, Fiber } from "effect"
import { CodeMode, toBytes } from "@opencode/codemode"
import { Run, type RunShape } from "./run.ts"
import type { HostCall } from "./host.ts"
import type { ExecuteResult } from "../protocol.ts"

export const MAX_WARM_SESSIONS = 64
export const MAX_WARM_BYTES = 256 * 1024 * 1024
export const IDLE_TTL_MS = 30 * 60_000
export const SUBAGENT_IDLE_TTL_MS = 5 * 60_000
const WARM_SESSION_OVERHEAD_BYTES = 600 * 1024

export const EMPTY_NOTICE =
  "The Code Mode REPL is empty: variables, functions, and classes from earlier execute calls do not exist here (even if a compaction summary lists them). Redefine what you need before using it, and check before repeating side-effecting actions."

export const modeKey = (agents: boolean) => `full:${agents ? "agents" : "plain"}`

const sha256 = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex")

// Upstream `seedGlobalThis`/`hasNoUserBindings`/`maxLastCell`, verbatim.
const GLOBAL_THIS = "globalThis"

const isUntouchedGlobalThis = (item: CodeMode.SessionBinding) =>
  item.name === GLOBAL_THIS && item.cellId === "cell-1" && item.lastCell === 1 && item.sizeHint === 0

function hasNoUserBindings(session: CodeMode.Session<never>): boolean {
  const bindings = session.bindings()
  return bindings.length === 0 || (bindings.length === 1 && isUntouchedGlobalThis(bindings[0]!))
}

// Seed an empty per-session `globalThis` bag as a real binding so cell-1 writes persist and cold values unload cleanly.
const seedGlobalThis = (session: CodeMode.Session<never>, run: RunShape) =>
  session.bindings().some((item) => item.name === GLOBAL_THIS)
    ? Promise.resolve()
    : Effect.runPromise(
        session.eval(`const ${GLOBAL_THIS} = {}`).pipe(Effect.provideService(Run, run), Effect.ignore),
      ).catch(() => {})

function maxLastCell(bindings: ReadonlyArray<CodeMode.SessionBinding>): number {
  let max = 0
  for (const item of bindings) if (item.lastCell > max) max = item.lastCell
  return max
}

const cancelProgram = async (program: CodeMode.Program<never, CodeMode.SnapshotError>, run: RunShape) => {
  try {
    const fiber = Effect.runFork(
      program.run().pipe(Effect.ignoreCause, Effect.provideService(Run, run)),
    )
    await Effect.runPromise(Fiber.interrupt(fiber))
  } catch {
    // Best effort: the program is being dropped either way.
  }
}

/** Content-addressed blob store over the host bridge (upstream `makeStore`, write-through). */
function makeStore(call: HostCall, run: RunShape): CodeMode.SessionStore {
  return {
    put: async (bytes) => {
      const hash = sha256(bytes)
      await call(run, "repl_blob_put", [hash, Buffer.from(bytes).toString("base64")])
      return hash
    },
    get: async (key) => {
      const raw = (await call(run, "repl_blob_get", [key])) as { dataBase64?: string } | null
      if (!raw?.dataBase64) throw new Error(`Missing REPL blob ${key}.`)
      return new Uint8Array(Buffer.from(raw.dataBase64, "base64"))
    },
  }
}

type Runtime = ReturnType<typeof CodeMode.make>
type Session = CodeMode.Session<never>

interface WarmEntry {
  readonly key: string
  readonly sessionId: string
  readonly mk: string
  session: Session
  store: CodeMode.SessionStore
  lastUsed: number
  subagent: boolean
  bytes: number
  cellCounter: number
  persisted: boolean
  /** Started in place of state that could not be kept, so the session must still be told its REPL is empty. */
  replaced: boolean
  dirty: boolean
  resumed?: {
    readonly hash: string
    readonly programs: Map<string, CodeMode.Program<never, CodeMode.SnapshotError>>
  }
}

type Deps = { call: HostCall; run: RunShape }

const sessions = new Map<string, WarmEntry>()
const consumedHashes = new Set<string>()

const keyOf = (sessionId: string, agents: boolean) => `${sessionId}\0${modeKey(agents)}`
const idleTtlMs = (entry: WarmEntry) => (entry.subagent ? SUBAGENT_IDLE_TTL_MS : IDLE_TTL_MS)

/** Evicts idle warm sessions whose TTL elapsed (upstream `sweepIdle`). */
export async function sweepIdle(deps: Deps, now = Date.now()): Promise<void> {
  for (const [key, entry] of [...sessions]) {
    if (now - entry.lastUsed > idleTtlMs(entry)) {
      await commit(entry, deps).catch(() => {})
      sessions.delete(key)
    }
  }
}

async function evictWarm(deps: Deps, keepKey: string): Promise<void> {
  let totalBytes = 0
  for (const entry of sessions.values()) totalBytes += entry.bytes
  const oldestFirst = [...sessions.entries()].sort((a, b) => a[1].lastUsed - b[1].lastUsed)
  for (const [key, entry] of oldestFirst) {
    if (key === keepKey) continue
    if (sessions.size <= MAX_WARM_SESSIONS && totalBytes <= MAX_WARM_BYTES) break
    await commit(entry, deps).catch(() => {})
    sessions.delete(key)
    totalBytes -= entry.bytes
  }
}

/** Persists one warm session's snapshot host-side (upstream `commitEntry`, trimmed). */
async function commit(entry: WarmEntry, deps: Deps): Promise<void> {
  if (!entry.persisted && entry.cellCounter === 0 && hasNoUserBindings(entry.session)) {
    entry.dirty = false
    return
  }
  const snapshot = await Effect.runPromise(
    Effect.exit(entry.session.save().pipe(Effect.provideService(Run, deps.run))),
  ).catch(() => undefined)
  if (!snapshot || snapshot._tag === "Failure") return
  const raw = toBytes(snapshot.value)
  await deps.call(deps.run, "repl_state_save", [
    entry.sessionId,
    entry.mk,
    Buffer.from(raw).toString("base64"),
  ])
  entry.persisted = true
  entry.dirty = false
  entry.bytes = WARM_SESSION_OVERHEAD_BYTES + raw.byteLength
}

async function acquire(
  deps: Deps,
  sessionId: string,
  agents: boolean,
  subagent: boolean,
  runtime: Runtime,
  extensions: ReadonlyArray<never>,
): Promise<{ entry: WarmEntry; notice?: string }> {
  const { call, run } = deps
  await sweepIdle(deps)
  const key = keyOf(sessionId, agents)
  const warm = sessions.get(key)
  if (warm) {
    warm.lastUsed = Date.now()
    warm.subagent = subagent
    const notice =
      warm.replaced && warm.cellCounter === 0 && !warm.persisted && hasNoUserBindings(warm.session)
        ? EMPTY_NOTICE
        : undefined
    return { entry: warm, ...(notice ? { notice } : {}) }
  }

  const mk = modeKey(agents)
  const store = makeStore(call, run)
  const stateOf = async (mode: string): Promise<Uint8Array | null> => {
    const raw = (await call(run, "repl_state_load", [sessionId, mode])) as { stateBase64?: string } | null
    return raw?.stateBase64 ? new Uint8Array(Buffer.from(raw.stateBase64, "base64")) : null
  }
  const attach = (session: Session, replaced: boolean, persisted: boolean, bytes: number): WarmEntry => {
    const entry: WarmEntry = {
      key,
      sessionId,
      mk,
      session,
      store,
      lastUsed: Date.now(),
      subagent,
      bytes,
      cellCounter: maxLastCell(session.bindings()),
      persisted,
      replaced,
      dirty: false,
    }
    sessions.set(key, entry)
    return entry
  }

  const raw = await stateOf(mk)
  if (raw !== null) {
    const restored = await Effect.runPromise(
      Effect.exit(
        runtime.experimental
          .restore(raw, { extensions, store } as never)
          .pipe(Effect.provideService(Run, run)),
      ),
    ).catch(() => undefined)
    if (restored && restored._tag === "Success") {
      const session = restored.value as unknown as Session
      await seedGlobalThis(session, run)
      return { entry: attach(session, false, true, WARM_SESSION_OVERHEAD_BYTES + raw.byteLength) }
    }
    // State that cannot be restored (build mismatch, missing blob): start
    // empty and tell the session its REPL is gone (upstream `replaced`).
    const session = runtime.experimental.session(undefined, {
      extensions,
      store,
      runId: run.runId,
    } as never) as unknown as Session
    await seedGlobalThis(session, run)
    return { entry: attach(session, true, false, WARM_SESSION_OVERHEAD_BYTES), notice: EMPTY_NOTICE }
  }

  const other = await stateOf(modeKey(!agents))
  const session = runtime.experimental.session(undefined, {
    extensions,
    store,
    runId: run.runId,
  } as never) as unknown as Session
  await seedGlobalThis(session, run)
  const entry = attach(session, false, false, WARM_SESSION_OVERHEAD_BYTES)
  return { entry, ...(other !== null ? { notice: EMPTY_NOTICE } : {}) }
}

export type ReplProgramRunner = (
  program: CodeMode.Program<never, CodeMode.SnapshotError>,
) => Promise<ExecuteResult>

/** Runs one REPL cell in the session's live interpreter and commits it on success. */
export async function evalCell(
  run: RunShape,
  sessionId: string,
  agents: boolean,
  subagent: boolean,
  code: string,
  bindings: Readonly<Record<string, CodeMode.DataValue>> | undefined,
  runtime: Runtime,
  extensions: ReadonlyArray<never>,
  call: HostCall,
  runProgram: ReplProgramRunner,
): Promise<{ notice?: string }> {
  const deps = { call, run }
  const { entry, notice } = await acquire(deps, sessionId, agents, subagent, runtime, extensions)
  await evictWarm(deps, entry.key)
  const program = entry.session.program(code, bindings, { runId: run.runId }) as unknown as CodeMode.Program<
    never,
    CodeMode.SnapshotError
  >
  entry.dirty = true
  const outcome = await runProgram(program)
  entry.cellCounter = maxLastCell(entry.session.bindings())
  entry.lastUsed = Date.now()
  if (outcome.ok) await commit(entry, deps).catch(() => {})
  await evictWarm(deps, entry.key)
  return notice ? { notice } : {}
}

/** Resumes a suspended REPL cell from its saved snapshot (upstream `resume`). */
export async function resumeCell(
  run: RunShape,
  sessionId: string,
  agents: boolean,
  subagent: boolean,
  state: Uint8Array,
  runtime: Runtime,
  extensions: ReadonlyArray<never>,
  call: HostCall,
  runProgram: ReplProgramRunner,
): Promise<ExecuteResult> {
  const key = keyOf(sessionId, agents)
  const hash = sha256(state)
  const warm = sessions.get(key)

  // A sibling cell from the same multi-cell snapshot may already be warm.
  if (warm?.resumed?.hash === hash) {
    const pending = warm.resumed.programs.get(run.runId)
    if (pending) {
      warm.resumed.programs.delete(run.runId)
      if (warm.resumed.programs.size === 0) warm.resumed = undefined
      warm.subagent = subagent
      warm.lastUsed = Date.now()
      const outcome = await runProgram(pending)
      warm.cellCounter = maxLastCell(warm.session.bindings())
      if (outcome.ok) await commit(warm, { call, run }).catch(() => {})
      return outcome
    }
  }
  if (consumedHashes.has(hash))
    throw new Error(`Suspended session snapshot for run ${run.runId} was already consumed.`)

  const store = makeStore(call, run)
  const resumed = await Effect.runPromise(
    runtime.experimental
      .resume(state, { extensions, store, runId: run.runId } as never)
      .pipe(Effect.provideService(Run, run)),
  )
  const remaining = new Map<string, CodeMode.Program<never, CodeMode.SnapshotError>>(
    resumed.programs.map(
      (item) => [item.runId, item.program as unknown as CodeMode.Program<never, CodeMode.SnapshotError>],
    ),
  )
  const matched = remaining.get(run.runId)
  if (matched !== undefined) {
    remaining.delete(run.runId)
  } else if (resumed.programs.length === 1) {
    remaining.clear()
  } else {
    throw new Error(`Suspended session snapshot does not contain run ${run.runId}.`)
  }
  consumedHashes.add(hash)

  if (warm?.resumed) {
    for (const leftover of warm.resumed.programs.values()) await cancelProgram(leftover, run)
    warm.resumed = undefined
  }
  const session = resumed.session as unknown as Session
  const entry: WarmEntry = {
    key,
    sessionId,
    mk: modeKey(agents),
    session,
    store,
    lastUsed: Date.now(),
    subagent,
    bytes: WARM_SESSION_OVERHEAD_BYTES + state.byteLength,
    cellCounter: maxLastCell(session.bindings()),
    persisted: warm?.persisted ?? false,
    replaced: false,
    dirty: true,
    resumed: remaining.size > 0 ? { hash, programs: remaining } : undefined,
  }
  sessions.set(key, entry)
  const deps = { call, run }
  await evictWarm(deps, key)
  const outcome = await runProgram(matched ?? (resumed.program as never))
  entry.cellCounter = maxLastCell(entry.session.bindings())
  entry.lastUsed = Date.now()
  if (outcome.ok) await commit(entry, deps).catch(() => {})
  await evictWarm(deps, key)
  return outcome
}
