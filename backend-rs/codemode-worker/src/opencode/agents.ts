/**
 * OpenCode `CodeModeAgents.extension`: the `agent()`, `agent.start()` and
 * `llm()` globals (MIT, OpenCode authors).
 *
 * The subagent/LLM implementation is Striker's host side (agent registry,
 * provider), reached over the host RPC like every other extension. Parsing,
 * gating (usage-limit stops + retries), and schema checking mirror
 * upstream `agents.ts`.
 *
 * DIVERGES FROM vendor/opencode (packages/core/src/codemode/agents.ts):
 * - Schema compilation is a minimal JSON-Schema checker rather than
 *   Effect's SchemaRepresentation codec; issue texts differ in wording.
 * - `agent()` check failures are not re-asked to the child (upstream's
 *   implementation retries with feedback); the error reaches the script.
 * - A schema answer is the child's final text parsed as JSON (upstream
 *   `structured_output` tool call) — the prompt demands pure JSON.
 * - `agent()` is a plain async global, not a durable call: a suspend
 *   during `agent()` fails (psychoscript 0.2.1's durableFn has no Effect
 *   environment to reach the run's host bridge). The child session still
 *   exists host-side; the run ends interrupted at the restart.
 */
import { Effect } from "effect"
import { Extension, Host } from "@opencode/codemode"
import { isRecord } from "./record.ts"
import { Run, type RunShape } from "./run.ts"
import { HostCallError, type HostCall } from "./host.ts"

class CallError extends Error {
  readonly limit: boolean
  constructor(message: string, limit: boolean) {
    super(message)
    this.limit = limit
  }
}

type Output = {
  readonly json: Record<string, unknown>
  readonly wrapped: boolean
}

type AgentData = { readonly childSessionID: string; readonly [key: string]: unknown }

type RunState = { stopped: string | undefined }

// Keyed by the run object, which each execute call makes anew, so stops are
// per script run (upstream `runs` WeakMap).
const runs = new WeakMap<RunShape, RunState>()
const runState = (run: RunShape): RunState => {
  const existing = runs.get(run)
  if (existing) return existing
  const created: RunState = { stopped: undefined }
  runs.set(run, created)
  return created
}

// ---------------------------------------------------------------------------
// Schema compile/check (minimal JSON Schema validation)

const compile = (json: Record<string, unknown>, wrapped: boolean): Output => ({ json, wrapped })

const outputOf = (schema: unknown): Output | string => {
  if (!isRecord(schema)) return "schema must be a JSON Schema object."
  if (schema["type"] === "object") return compile(schema, false)
  const { $schema, $id, $defs, definitions, ...value } = schema
  return compile(
    {
      ...($schema === undefined ? {} : { $schema }),
      ...($id === undefined ? {} : { $id }),
      type: "object",
      properties: { value },
      required: ["value"],
      additionalProperties: false,
      ...($defs === undefined ? {} : { $defs }),
      ...(definitions === undefined ? {} : { definitions }),
    },
    true,
  )
}

type Issue = { path: string; message: string }

const resolveRef = (root: unknown, ref: string): unknown => {
  if (!ref.startsWith("#/")) return undefined
  let current: unknown = root
  for (const part of ref.slice(2).split("/")) {
    if (!isRecord(current) && !Array.isArray(current)) return undefined
    current = (current as Record<string, unknown>)[part.replaceAll("~1", "/").replaceAll("~0", "~")]
  }
  return current
}

const typeName = (value: unknown): string =>
  value === null ? "null" : Array.isArray(value) ? "array" : typeof value

function validate(
  schema: unknown,
  value: unknown,
  root: unknown,
  path: string,
  issues: Issue[],
): void {
  if (!isRecord(schema)) return
  if (typeof schema["$ref"] === "string") {
    validate(resolveRef(root, schema["$ref"]), value, root, path, issues)
    return
  }
  const types = schema["type"]
  const typeList = Array.isArray(types) ? types : typeof types === "string" ? [types] : []
  if (typeList.length > 0) {
    const matches = (kind: string) =>
      kind === "integer"
        ? typeof value === "number" && Number.isInteger(value)
        : typeName(value) === kind || (kind === "number" && typeof value === "number")
    if (!typeList.some((kind) => typeof kind === "string" && matches(kind))) {
      issues.push({ path, message: `expected ${typeList.join(" or ")}, got ${typeName(value)}` })
      return
    }
  }
  if ("const" in schema && !deepEqual(value, schema["const"])) {
    issues.push({ path, message: `expected ${JSON.stringify(schema["const"])}` })
  }
  if (Array.isArray(schema["enum"]) && !schema["enum"].some((item) => deepEqual(value, item))) {
    issues.push({ path, message: "value is not one of the allowed values" })
  }
  if (typeof value === "string") {
    if (typeof schema["minLength"] === "number" && value.length < schema["minLength"])
      issues.push({ path, message: `string is shorter than ${schema["minLength"]} characters` })
    if (typeof schema["maxLength"] === "number" && value.length > schema["maxLength"])
      issues.push({ path, message: `string is longer than ${schema["maxLength"]} characters` })
  }
  if (typeof value === "number") {
    if (typeof schema["minimum"] === "number" && value < schema["minimum"])
      issues.push({ path, message: `number is less than ${schema["minimum"]}` })
    if (typeof schema["maximum"] === "number" && value > schema["maximum"])
      issues.push({ path, message: `number is greater than ${schema["maximum"]}` })
    if (typeof schema["exclusiveMinimum"] === "number" && value <= schema["exclusiveMinimum"])
      issues.push({ path, message: `number is not greater than ${schema["exclusiveMinimum"]}` })
    if (typeof schema["exclusiveMaximum"] === "number" && value >= schema["exclusiveMaximum"])
      issues.push({ path, message: `number is not less than ${schema["exclusiveMaximum"]}` })
  }
  if (Array.isArray(value)) {
    if (typeof schema["minItems"] === "number" && value.length < schema["minItems"])
      issues.push({ path, message: `array has fewer than ${schema["minItems"]} items` })
    if (typeof schema["maxItems"] === "number" && value.length > schema["maxItems"])
      issues.push({ path, message: `array has more than ${schema["maxItems"]} items` })
    const items = schema["items"]
    if (isRecord(items) || typeof items === "boolean")
      value.forEach((item, index) => {
        if (items !== false) validate(items, item, root, `${path}[${index}]`, issues)
      })
  }
  if (isRecord(value)) {
    const properties = isRecord(schema["properties"]) ? schema["properties"] : {}
    if (Array.isArray(schema["required"])) {
      for (const key of schema["required"]) {
        if (typeof key === "string" && !(key in value))
          issues.push({ path: joinPath(path, key), message: "missing required property" })
      }
    }
    for (const [key, subschema] of Object.entries(properties)) {
      if (key in value) validate(subschema, value[key], root, joinPath(path, key), issues)
    }
    if (schema["additionalProperties"] === false) {
      for (const key of Object.keys(value)) {
        if (!(key in properties))
          issues.push({ path: joinPath(path, key), message: "unexpected property" })
      }
    } else if (isRecord(schema["additionalProperties"])) {
      for (const [key, item] of Object.entries(value)) {
        if (!(key in properties))
          validate(schema["additionalProperties"], item, root, joinPath(path, key), issues)
      }
    }
    const patternProps = schema["patternProperties"]
    if (isRecord(patternProps)) {
      for (const [pattern, subschema] of Object.entries(patternProps)) {
        const regex = new RegExp(pattern)
        for (const [key, item] of Object.entries(value)) {
          if (regex.test(key)) validate(subschema, item, root, joinPath(path, key), issues)
        }
      }
    }
  }
  if (Array.isArray(schema["allOf"]))
    for (const sub of schema["allOf"]) validate(sub, value, root, path, issues)
  if (Array.isArray(schema["anyOf"])) {
    const subs = schema["anyOf"]
    const ok = subs.some((sub) => {
      const probe: Issue[] = []
      validate(sub, value, root, path, probe)
      return probe.length === 0
    })
    if (!ok) issues.push({ path, message: "does not match any of the allowed schemas" })
  }
  if (Array.isArray(schema["oneOf"])) {
    const count = schema["oneOf"].filter((sub) => {
      const probe: Issue[] = []
      validate(sub, value, root, path, probe)
      return probe.length === 0
    }).length
    if (count !== 1) issues.push({ path, message: "does not match exactly one schema" })
  }
  if ("not" in schema) {
    const probe: Issue[] = []
    validate(schema["not"], value, root, path, probe)
    if (probe.length === 0) issues.push({ path, message: "matches a forbidden schema" })
  }
}

const joinPath = (path: string, key: string): string =>
  typeof key === "string" && /^\d+$/.test(key) ? `${path}[${key}]` : path === "" ? key : `${path}.${key}`

const deepEqual = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b)

/** Checks a value against `output`; failure lists what to fix (upstream `check`). */
export function check(output: Output, value: unknown): unknown {
  const issues: Issue[] = []
  validate(output.json, value, output.json, "", issues)
  if (issues.length === 0) {
    return output.wrapped && isRecord(value) ? value["value"] : value
  }
  const lines = issues.slice(0, 8).map((issue) => `- ${issue.path || "root"}: ${issue.message}`)
  if (issues.length > 8) lines.push(`- ...and ${issues.length - 8} more`)
  throw new Error(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Option parsing (upstream texts where the runtime allows)

type Options = {
  readonly prompt: string
  readonly options?: Record<string, unknown>
}

const parseOptions = (name: string, value: unknown, keys: ReadonlyArray<string>): Record<string, unknown> | undefined => {
  if (value === undefined) return undefined
  if (!isRecord(value))
    throw new TypeError(`${name}() options are invalid (valid options: ${keys.join(", ")}): expected an object`)
  const bad = Object.keys(value).find((key) => !keys.includes(key))
  if (bad !== undefined)
    throw new TypeError(
      `${name}() options are invalid (valid options: ${keys.join(", ")}): unexpected key "${bad}"`,
    )
  const retries = value["retries"]
  if (retries !== undefined && (!Number.isInteger(retries) || (retries as number) < 0 || (retries as number) > 3))
    throw new TypeError(`${name}() options are invalid (valid options: ${keys.join(", ")}): retries must be an integer between 0 and 3`)
  return value
}

const parseInput = (name: string, prompt: unknown, value: unknown, keys: ReadonlyArray<string>): Options => {
  if (typeof prompt !== "string" || prompt.trim() === "")
    throw new TypeError(`${name}(prompt, options?) needs a non-empty prompt string.`)
  return { prompt, options: parseOptions(name, value, keys) }
}

const parseOutput = (name: string, schema: unknown): Output | undefined => {
  if (schema === undefined) return undefined
  const compiled = outputOf(schema)
  if (typeof compiled === "string") throw new TypeError(`${name}(): ${compiled}`)
  return compiled
}

const retriesOf = (options: Record<string, unknown> | undefined): number =>
  typeof options?.["retries"] === "number" ? (options["retries"] as number) : 0

// ---------------------------------------------------------------------------

export function makeAgents(call: HostCall) {
  const handles = new WeakMap<RunShape, Set<string>>()

  const host = async (run: RunShape, name: string, args: unknown[]): Promise<unknown> => {
    try {
      return await call(run, name, args)
    } catch (error) {
      if (error instanceof HostCallError && error.code === "limit")
        throw new CallError(error.message, true)
      throw error
    }
  }

  const stoppedError = (run: RunShape): Error | undefined => {
    const stopped = runState(run).stopped
    return stopped === undefined
      ? undefined
      : new Error(`agent() was not started: an earlier call hit a limit (${stopped}).`)
  }

  // Runs the call unless the run already hit a limit, and retries failures
  // that are not limits (upstream `gateCall`).
  const gateCall = async <A>(run: RunShape, kind: "agent" | "llm", retries: number, fn: () => Promise<A>): Promise<A> => {
    const state = runState(run)
    if (state.stopped !== undefined)
      throw new CallError(`${kind}() was not started: an earlier call hit a limit (${state.stopped}).`, true)
    let last: unknown
    for (let attempt = 0; attempt <= retries; attempt++) {
      if (state.stopped !== undefined)
        throw new CallError(`an earlier call hit a limit (${state.stopped})`, true)
      try {
        return await fn()
      } catch (error) {
        last = error
        if (error instanceof CallError && error.limit) {
          state.stopped ??= error.message
          throw error
        }
        if (attempt >= retries) throw error
      }
    }
    throw last
  }

  const checked = (raw: unknown, schema: unknown, name: string): unknown => {
    if (schema === undefined) return raw
    const compiled = parseOutput(name, schema) as Output
    let value: unknown
    try {
      value = typeof raw === "string" ? JSON.parse(raw) : raw
    } catch {
      throw new Error(`- root: model did not return JSON matching the schema`)
    }
    // The host prompt asks for JSON matching the script's schema root
    // value, so validate against the (possibly wrapped) schema directly
    // and return the value itself.
    const effective: Output = compiled.wrapped
      ? compile(
          (compiled.json["properties"] as Record<string, unknown>)["value"] as Record<
            string,
            unknown
          >,
          false,
        )
      : compiled
    const issues: Issue[] = []
    validate(effective.json, value, compiled.json, "", issues)
    if (issues.length > 0) {
      const lines = issues.slice(0, 8).map((issue) => `- ${issue.path || "root"}: ${issue.message}`)
      if (issues.length > 8) lines.push(`- ...and ${issues.length - 8} more`)
      throw new Error(lines.join("\n"))
    }
    return value
  }

  const startWorker = async (run: RunShape, options: Record<string, unknown> | undefined): Promise<string> => {
    const raw = (await host(run, "agent_worker_start", [
      {
        ...(options?.["agent"] === undefined ? {} : { agent: options["agent"] }),
        ...(options?.["model"] === undefined ? {} : { model: options["model"] }),
        ...(options?.["label"] === undefined ? {} : { label: options["label"] }),
      },
    ])) as { id: string }
    let set = handles.get(run)
    if (!set) {
      set = new Set()
      handles.set(run, set)
    }
    set.add(raw.id)
    return raw.id
  }

  const makeHandle = (run: RunShape, id: string) => ({
    id,
    ask: async (message: unknown, options?: unknown) => {
      const parsed = parseInput("handle.ask", message, options, ["schema", "retries"])
      const schema = parsed.options?.["schema"]
      parseOutput("handle.ask", schema)
      const stopped = stoppedError(run)
      if (stopped !== undefined) throw stopped
      const raw = await gateCall(run, "agent", retriesOf(parsed.options), async () =>
        host(run, "agent_worker_ask", [id, { message: parsed.prompt }]),
      )
      return checked(raw, schema, "handle.ask")
    },
    jobs: async () => host(run, "agent_worker_jobs", [id]),
    stop: async () => host(run, "agent_worker_stop", [id]),
    close: async () => host(run, "agent_worker_close", [id]),
  })

  const agentImpl = async (run: RunShape, prompt: unknown, options?: unknown): Promise<unknown> => {
        const input = parseInput("agent", prompt, options, ["agent", "model", "label", "schema", "retries"])
        const schema = input.options?.["schema"]
        parseOutput("agent", schema)
        const stopped = stoppedError(run)
        if (stopped !== undefined) throw stopped
        const data = (await host(run, "agent_start", [
          {
            prompt: input.prompt,
            ...(input.options?.["agent"] === undefined ? {} : { agent: input.options["agent"] }),
            ...(input.options?.["model"] === undefined ? {} : { model: input.options["model"] }),
            ...(input.options?.["label"] === undefined ? {} : { label: input.options["label"] }),
            ...(input.options?.["schema"] === undefined ? {} : { schema: input.options["schema"] }),
            retries: retriesOf(input.options),
          },
        ])) as AgentData
        try {
          const raw = await gateCall(run, "agent", retriesOf(input.options), async () =>
            host(run, "agent_wait", [
              data,
              {
                prompt: input.prompt,
                ...(schema === undefined ? {} : { schema }),
                retries: retriesOf(input.options),
              },
            ]),
          )
          return checked(raw, schema, "agent")
        } catch (error) {
          if (error instanceof CallError && error.limit) runState(run).stopped ??= error.message
          throw error
        }
        }

  const agentFn = (prompt: unknown, options?: unknown) =>
    Run.use((run) =>
      Effect.tryPromise({
        try: () => agentImpl(run, prompt, options),
        catch: (error) => error,
      }),
    )

  const agentStartImpl = async (run: RunShape, options?: unknown): Promise<unknown> => {
        const parsed = parseOptions("agent.start", options, ["agent", "model", "label"])
        const stopped = stoppedError(run)
        if (stopped !== undefined) throw stopped
        let id: string
        try {
          id = await startWorker(run, parsed)
        } catch (error) {
          if (error instanceof CallError && error.limit) runState(run).stopped ??= error.message
          throw error
        }
        return makeHandle(run, id)
        }

  const agentStart = (options?: unknown) =>
    Run.use((run) =>
      Effect.tryPromise({
        try: () => agentStartImpl(run, options),
        catch: (error) => error,
      }),
    )

  const agentGlobal = Object.assign(
    Host.fn((args) => agentFn(args[0], args[1]), { type: "async" }),
    {
      start: Host.fn((args) => agentStart(args[0]), { type: "async" }),
    },
  )

  const llmImpl = async (run: RunShape, prompt: unknown, options?: unknown): Promise<unknown> => {
        const input = parseInput("llm", prompt, options, ["model", "system", "label", "schema", "retries"])
        const schema = input.options?.["schema"]
        parseOutput("llm", schema)
        return await gateCall(run, "llm", retriesOf(input.options), async () => {
          const raw = await host(run, "llm_call", [
            {
              prompt: input.prompt,
              ...(input.options?.["model"] === undefined ? {} : { model: input.options["model"] }),
              ...(input.options?.["system"] === undefined ? {} : { system: input.options["system"] }),
              ...(input.options?.["schema"] === undefined ? {} : { schema: input.options["schema"] }),
            },
          ])
          return checked(raw, schema, "llm")
        })
        }

  const llm = Host.fn(
    (args) =>
      Run.use((run) =>
        Effect.tryPromise({
          try: () => llmImpl(run, args[0], args[1]),
          catch: (error) => error,
        }),
      ),
    { type: "async", idempotent: true },
  )

  const extension = Extension.make({
    name: "agents",
    globals: { agent: agentGlobal, llm },
  })

  /** Row rendering for the execute call's progress (upstream `display`). */
  const display = (name: string, args: ReadonlyArray<unknown>) => {
    if (name === "agent.start") {
      const options = isRecord(args[0]) ? args[0] : {}
      return {
        ...(typeof options["label"] === "string" ? { label: options["label"] } : {}),
        ...(typeof options["agent"] === "string" ? { agent: options["agent"] } : {}),
        ...(typeof options["model"] === "string" ? { model: options["model"] } : {}),
      }
    }
    const prompt = typeof args[0] === "string" ? args[0] : ""
    const options = isRecord(args[1]) ? args[1] : {}
    return {
      prompt: prompt.length > 200 ? `${prompt.slice(0, 199)}…` : prompt,
      ...(typeof options["label"] === "string" ? { label: options["label"] } : {}),
      ...(name === "agent" && typeof options["agent"] === "string" ? { agent: options["agent"] } : {}),
      ...(typeof options["model"] === "string" ? { model: options["model"] } : {}),
      ...(options["schema"] !== undefined ? { schema: true } : {}),
    }
  }

  /** Closes every worker handle a run opened (upstream scope finalizer). */
  const closeRunHandles = async (run: RunShape): Promise<void> => {
    const set = handles.get(run)
    if (!set) return
    handles.delete(run)
    for (const id of set) {
      try {
        await host(run, "agent_worker_close", [id])
      } catch {
        // Best effort: the run is ending either way.
      }
    }
  }

  return { extension, display, closeRunHandles }
}
