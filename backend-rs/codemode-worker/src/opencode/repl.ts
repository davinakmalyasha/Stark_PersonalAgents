/**
 * Code Mode REPL sessions (`codemode_repl`): top-level declarations persist
 * across execute calls within a session.
 *
 * Port of `packages/core/src/codemode/repl.ts` (MIT, OpenCode authors) for
 * the parts the pinned runtime can express: warm-session caps, IDLE TTLs,
 * `modeKey` invalidation with the empty-REPL notice, and SQLite-equivalent
 * persistence of session state across worker restarts.
 *
 * DIVERGES FROM vendor/opencode (packages/core/src/codemode/repl.ts):
 * upstream persists live interpreter bindings via psychoscript sessions
 * (0.15); the worker pins psychoscript 0.2.1, which has no session API.
 * Stark sessions replay prior cells into one program per eval, persisted
 * as cell sources host-side. Consequences: prior cells' tool calls re-run
 * on each eval (rows accumulate across cells), per-cell input blocks
 * resolve against the current call's inputs, `const`/`let` redeclaration
 * across cells is rewritten to `var`, class redeclaration still fails,
 * and sessions cap at MAX_CELLS cells before clearing.
 */
import { Run, type RunShape } from "./run.ts"

export const MAX_WARM_SESSIONS = 64
export const MAX_WARM_BYTES = 256 * 1024 * 1024
export const IDLE_TTL_MS = 30 * 60_000
export const SUBAGENT_IDLE_TTL_MS = 5 * 60_000
/** Replay cap (divergence): sessions clear past this many cells. */
export const MAX_CELLS = 50

export const EMPTY_NOTICE =
  "The Code Mode REPL is empty: variables, functions, and classes from earlier execute calls do not exist here (even if a compaction summary lists them). Redefine what you need before using it, and check before repeating side-effecting actions."

export const modeKey = (agents: boolean) => `full:${agents ? "agents" : "plain"}`

export type ReplSessionShape = {
  cells: string[]
  lastUsed: number
  subagent: boolean
  bytes: number
}

const sessions = new Map<string, ReplSessionShape>()

const keyOf = (sessionId: string, agents: boolean) => `${sessionId}\0${modeKey(agents)}`

const cellBytes = (cells: ReadonlyArray<string>) =>
  cells.reduce((total, cell) => total + new TextEncoder().encode(cell).length, 0)

/** Evicts idle warm sessions whose TTL elapsed (upstream `sweepIdle`). */
export function sweepIdle(now = Date.now()): void {
  for (const [key, session] of sessions) {
    const ttl = session.subagent ? SUBAGENT_IDLE_TTL_MS : IDLE_TTL_MS
    if (now - session.lastUsed > ttl) sessions.delete(key)
  }
}

function evictWarm(keepKey: string): void {
  let totalBytes = 0
  for (const session of sessions.values()) totalBytes += session.bytes
  const oldestFirst = [...sessions.entries()].sort((a, b) => a[1].lastUsed - b[1].lastUsed)
  for (const [key, session] of oldestFirst) {
    if (key === keepKey) continue
    if (sessions.size <= MAX_WARM_SESSIONS && totalBytes <= MAX_WARM_BYTES) break
    sessions.delete(key)
    totalBytes -= session.bytes
  }
}

/**
 * Rewrites one cell for replay: top-level `return` becomes an assignment to
 * the shared result slot; in later cells `const`/`let` declarations become
 * `var` so redeclaration across cells works (upstream sessions allow it).
 */
export function transformCell(code: string, _first: boolean): string {
  // Every cell's top-level const/let becomes var so redeclaration across
  // cells works when concatenated (upstream sessions allow redeclare).
  let out = code.replace(/^(\s*)(?:const|let)\s+/gm, "$1var ")
  out = out.replace(
    /(^|[;{}])(\s*)return\b([^\n;]*);?/gm,
    (_match, prefix: string, indent: string, expr: string) =>
      `${prefix}${indent}__replResult = ${expr.trim() === "" ? "undefined" : `(${expr.trim()})`};`,
  )
  return out
}

export function buildProgram(cells: ReadonlyArray<string>): string {
  const body = cells.map((cell, index) => transformCell(cell, index === 0)).join("\n")
  return `let __replResult;\n${body}\nreturn __replResult;`
}

export type ReplLoad = (run: RunShape, sessionId: string, key: string) => Promise<string[] | null>
export type ReplSave = (run: RunShape, sessionId: string, key: string, cells: string[]) => Promise<void>

export async function evalCell(
  run: RunShape,
  sessionId: string,
  agents: boolean,
  subagent: boolean,
  code: string,
  load: ReplLoad,
  save: ReplSave,
  runProgram: (code: string) => Promise<{ ok: boolean }>,
): Promise<{ notice?: string }> {
  sweepIdle()
  const key = keyOf(sessionId, agents)
  let session = sessions.get(key)
  let notice: string | undefined
  if (!session) {
    const persisted = await load(run, sessionId, modeKey(agents))
    const other = await load(run, sessionId, modeKey(!agents))
    if (persisted === null && other !== null && other.length > 0) notice = EMPTY_NOTICE
    session = {
      cells: persisted ?? [],
      lastUsed: Date.now(),
      subagent,
      bytes: cellBytes(persisted ?? []),
    }
    sessions.set(key, session)
  }
  session.lastUsed = Date.now()
  session.subagent = subagent
  if (session.cells.length >= MAX_CELLS) {
    session.cells = []
    session.bytes = 0
    notice = EMPTY_NOTICE
  }
  evictWarm(key)
  const prepared = buildProgram([...session.cells, code])
  const outcome = await runProgram(prepared)
  if (outcome.ok) {
    session.cells.push(code)
    session.bytes = cellBytes(session.cells)
    evictWarm(key)
    await save(run, sessionId, modeKey(agents), session.cells)
  }
  return notice ? { notice } : {}
}
