/**
 * OpenCode `CodeModeAgents.extension`: the `agent()`, `agent.start()` and
 * `llm()` globals (MIT, OpenCode authors).
 *
 * Port of `packages/core/src/codemode/agents.ts` plus the wait semantics of
 * `packages/core/src/tool/plugin/codemode-agents.ts`, adapted to Stark's
 * host bridge: `Implementation` is the Rust host over RPC
 * (`agent_start`/`agent_resume`/`agent_history`/`agent_recorded`/
 * `agent_prompt`/`agent_close`), schema checking is upstream's Effect
 * codec, and a schema child's answer is its completed `structured_output`
 * call read back from its rollout. `agent()` is a durable call: a suspend
 * during the wait re-runs the wait from the child's durable history, so
 * attempt counting and the one-reminder rule survive a restart.
 */
import { Effect, JsonSchema, Result, Schema, SchemaIssue, SchemaRepresentation } from "effect"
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

/** The tool a schema child returns its result through (upstream `OUTPUT_TOOL`). */
const OUTPUT_TOOL = "structured_output"
const REMINDER_PROMPT = `You ended without calling ${OUTPUT_TOOL}. Call it now with your result, and do nothing else.`
const LLM_ATTEMPTS = 3

const isLimit = (type: string) => /rate-limit|quota|-limit$/.test(type)

/** A schema a script passed, ready to send to a model and to check its answer against (upstream `Output`). */
interface Output {
  /** Sent to the model. Its root is always an object; another root is wrapped as `{ value }`. */
  readonly json: JsonSchema.JsonSchema
  /** True when `json` wraps the script's schema in `{ value }`, so the answer is unwrapped before the script gets it. */
  readonly wrapped: boolean
  readonly codec: Schema.Codec<unknown>
}

type AgentData = { readonly childSessionID: string }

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
// Schema compile/check (upstream `compile`/`output`/`check`, verbatim)

export function compile(json: JsonSchema.JsonSchema, wrapped: boolean): Result.Result<Output, string> {
  // Patterns guide the model but are not enforced: a regex written by one model and run on another's output could
  // block the server.
  const codec = Result.try(() =>
    Schema.make<Schema.Codec<unknown>>(
      SchemaRepresentation.fromJsonSchemaDocument(JsonSchema.fromSchemaDraft2020_12(json), { patterns: "ignore" }).ast,
    ),
  )
  if (Result.isFailure(codec))
    return Result.fail(`schema is not a JSON Schema this runtime can validate against: ${String(codec.failure)}`)
  return Result.succeed({ json, wrapped, codec: codec.success })
}

export function output(schema: unknown): Result.Result<Output, string> {
  if (!isRecord(schema)) return Result.fail("schema must be a JSON Schema object.")
  // A script's JSON Schema is a boundary value: the codec below is what checks that it is usable.
  const json = schema as JsonSchema.JsonSchema
  if (json.type === "object") return compile(json, false)
  // Refs such as `#/$defs/item` resolve against the root, so definitions and root-only keywords move up to the wrapper.
  const { $schema, $id, $defs, definitions, ...value } = json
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

/** Checks a model's answer against `output`; the failure lists what to fix, for the model to try again. */
export function check(output: Output, value: unknown): Result.Result<unknown, string> {
  const decoded = Schema.decodeUnknownResult(output.codec)(value, { errors: "all" })
  if (Result.isSuccess(decoded))
    return Result.succeed(output.wrapped && isRecord(decoded.success) ? decoded.success.value : decoded.success)
  const issues = formatter(decoded.failure.issue).issues
  const lines = issues.slice(0, 8).map((issue) => `- ${path(output, issue.path) || "root"}: ${issue.message}`)
  if (issues.length > 8) lines.push(`- ...and ${issues.length - 8} more`)
  return Result.fail(lines.join("\n"))
}

const formatter = SchemaIssue.makeFormatterStandardSchemaV1()

const path = (output: Output, segments: ReadonlyArray<PropertyKey | { readonly key: PropertyKey }> | undefined) =>
  (segments ?? [])
    .map((segment) => (typeof segment === "object" ? segment.key : segment))
    .slice(output.wrapped ? 1 : 0)
    .reduce<string>(
      (text, key) =>
        typeof key === "number" ? `${text}[${key}]` : text === "" ? String(key) : `${text}.${String(key)}`,
      "",
    )

// ---------------------------------------------------------------------------
// Option parsing (upstream Schema structs, upstream texts)

const Retries = Schema.Int.check(Schema.isBetween({ minimum: 0, maximum: 3 }))

const StartOptions = Schema.Struct({
  agent: Schema.optional(Schema.String),
  model: Schema.optional(Schema.String),
  label: Schema.optional(Schema.String),
})

const AskOptions = Schema.Struct({
  schema: Schema.optional(Schema.Unknown),
  retries: Schema.optional(Retries),
})

const AgentOptions = Schema.Struct({ ...StartOptions.fields, ...AskOptions.fields })

const LlmOptions = Schema.Struct({
  model: Schema.optional(Schema.String),
  system: Schema.optional(Schema.String),
  label: Schema.optional(Schema.String),
  schema: Schema.optional(Schema.Unknown),
  retries: Schema.optional(Retries),
})

type OptionsSchemas = typeof AgentOptions | typeof LlmOptions | typeof StartOptions | typeof AskOptions

const parseOptions = <S extends OptionsSchemas>(
  options: S,
  name: string,
  value: unknown,
): S["Type"] | undefined => {
  if (value === undefined) return undefined
  const decoded = Schema.decodeUnknownResult(options)(value, { errors: "all", onExcessProperty: "error" })
  if (Result.isSuccess(decoded)) return decoded.success as S["Type"]
  const keys = Object.keys((options as unknown as { fields: Record<string, unknown> }).fields).join(", ")
  throw new TypeError(`${name}() options are invalid (valid options: ${keys}): ${decoded.failure.message}`)
}

const parseInput = <S extends OptionsSchemas>(
  options: S,
  name: string,
  prompt: unknown,
  value: unknown,
): { readonly prompt: string; readonly options: S["Type"] | undefined } => {
  if (typeof prompt !== "string" || prompt.trim() === "")
    throw new TypeError(`${name}(prompt, options?) needs a non-empty prompt string.`)
  return { prompt, options: parseOptions(options, name, value) }
}

const parseOutput = (name: string, schema: unknown): Output | undefined => {
  if (schema === undefined) return undefined
  const result = output(schema)
  if (Result.isSuccess(result)) return result.success
  throw new TypeError(`${name}(): ${result.failure}`)
}

interface AgentInput {
  readonly prompt: string
  readonly agent?: string
  readonly model?: string
  readonly label?: string
  readonly output?: Output
  readonly retries: number
}

// The arguments cross to start and wait alike, so a resumed wait rebuilds the same input from call.args.
const parseAgent = (args: ReadonlyArray<unknown>): AgentInput => {
  const input = parseInput(AgentOptions, "agent", args[0], args[1])
  const parsed = parseOutput("agent", input.options?.schema)
  return {
    prompt: input.prompt,
    ...(input.options?.agent === undefined ? {} : { agent: input.options.agent }),
    ...(input.options?.model === undefined ? {} : { model: input.options.model }),
    ...(input.options?.label === undefined ? {} : { label: input.options.label }),
    ...(parsed === undefined ? {} : { output: parsed }),
    retries: input.options?.retries ?? 0,
  }
}

// Upstream `frame()`/`followUpStructured()` (codemode-agents.ts), verbatim.
const frame = (prompt: string, structured: boolean, join = false) =>
  [
    "You are a subagent started by a Code Mode script. The script reads your response as data as soon as you stop; no person reads it.",
    "- Do the task below, and only that task.",
    ...(join
      ? []
      : [
          "- If a background script or shell command is running and your answer depends on it, wait for it before finishing instead of ending your turn early. Anything still running when the worker closes is stopped.",
        ]),
    structured
      ? `- When you are done, call the \`${OUTPUT_TOOL}\` tool once with your result. Its input schema is the shape the script needs; your turn ends as soon as it is accepted. Do not put the result in a text reply.`
      : "- End with the result itself as your final message: no greetings, confirmations or summary of what you did. If asked for JSON, reply with only the JSON, with no code fence.",
    "",
    "Task:",
    prompt,
  ].join("\n")

const followUpStructured = (message: string) =>
  `${message}\n\nWhen you are done, call the \`${OUTPUT_TOOL}\` tool once with your result. Its input schema is the shape the script needs; your turn ends as soon as it is accepted. Do not put the result in a text reply.`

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

  const notStarted = (kind: "agent" | "llm", stopped: string) =>
    `${kind}() was not started: an earlier call hit a limit (${stopped}).`

  const stoppedError = (run: RunShape): Error | undefined => {
    const stopped = runState(run).stopped
    return stopped === undefined ? undefined : new Error(notStarted("agent", stopped))
  }

  const recordLimit = (run: RunShape, error: unknown): boolean => {
    if (error instanceof CallError && error.limit) {
      runState(run).stopped ??= error.message
      return true
    }
    return false
  }

  // Runs the call unless the run already hit a limit, and retries failures
  // that are not limits (upstream `gateCall`).
  const gateCall = async <A>(run: RunShape, kind: "agent" | "llm", retries: number, fn: () => Promise<A>): Promise<A> => {
    const state = runState(run)
    if (state.stopped !== undefined)
      throw new CallError(notStarted(kind, state.stopped), true)
    let last: unknown
    for (let attempt = 0; attempt <= retries; attempt++) {
      if (state.stopped !== undefined)
        throw new CallError(`an earlier call hit a limit (${state.stopped})`, true)
      try {
        return await fn()
      } catch (error) {
        last = error
        if (recordLimit(run, error))
          throw error
        if (attempt >= retries) throw error
      }
    }
    throw last
  }

  const schemaMissError = (childID: string) =>
    new CallError(`The agent finished without returning a result that matches the schema (session ${childID}).`, false)

  type ResumeResult = {
    readonly text: string
    readonly error?: { readonly message: string; readonly type: string }
  }

  type HistoryResult = {
    readonly userTexts: string[]
    readonly onlyAck: boolean
    readonly join?: boolean
  }

  const resume = async (run: RunShape, childID: string): Promise<ResumeResult> =>
    (await host(run, "agent_resume", [childID])) as ResumeResult

  const assistantError = (childID: string, error: { readonly message: string; readonly type: string }) =>
    new CallError(`${error.message} (session ${childID})`, isLimit(error.type))

  /** Newest-first completed `structured_output` inputs that check against `output` (upstream `recordedOutput`). */
  const recordedValue = async (run: RunShape, childID: string, output: Output, skip = 0) => {
    const raw = (await host(run, "agent_recorded", [childID])) as unknown[]
    // Newest first: entries recorded after the `skip` older ones sit at the head.
    for (const input of raw.slice(0, Math.max(0, raw.length - skip))) {
      const checked = check(output, input)
      if (Result.isSuccess(checked)) return { found: true as const, value: checked.success }
    }
    return { found: false as const }
  }

  const history = async (run: RunShape, childID: string) =>
    (await host(run, "agent_history", [childID])) as HistoryResult

  const closeQuiet = async (run: RunShape, childID: string) => {
    try {
      await host(run, "agent_close", [childID])
    } catch {
      // Best effort: the call is ending either way.
    }
  }

  // -- durable agent() -------------------------------------------------------

  const startImpl = async (run: RunShape, args: ReadonlyArray<unknown>): Promise<AgentData> => {
    const input = parseAgent(args)
    const stopped = stoppedError(run)
    if (stopped !== undefined) throw stopped
    try {
      const data = (await host(run, "agent_start", [
        {
          prompt: input.prompt,
          ...(input.agent === undefined ? {} : { agent: input.agent }),
          ...(input.model === undefined ? {} : { model: input.model }),
          ...(input.label === undefined ? {} : { label: input.label }),
          ...(input.output === undefined
            ? {}
            : { output: { json: input.output.json, wrapped: input.output.wrapped } }),
          retries: input.retries,
          runID: run.runId,
        },
      ])) as { childSessionID?: unknown }
      return { childSessionID: String(data.childSessionID) }
    } catch (error) {
      if (recordLimit(run, error)) throw new Error((error as CallError).message)
      throw error
    }
  }

  const waitImpl = async (run: RunShape, data: AgentData, args: ReadonlyArray<unknown>): Promise<unknown> => {
    const input = parseAgent(args)
    const childID = data.childSessionID
    const output = input.output
    const taskVariants = [
      frame(input.prompt, output !== undefined, false),
      frame(input.prompt, output !== undefined, true),
    ]
    const taskPrompts = async () =>
      (await history(run, childID)).userTexts.filter((text) => taskVariants.includes(text)).length

    // A failed attempt retries the task in the same child while retries
    // remain, counting attempts already recorded in its history so a
    // resume never starts the count over (upstream `failed`).
    const failed = async (error: CallError): Promise<boolean> => {
      if (error.limit || (await taskPrompts()) > input.retries) return false
      const h = await history(run, childID)
      await host(run, "agent_prompt", [childID, frame(input.prompt, output !== undefined, h.join === true)])
      return true
    }

    const attempt = async (): Promise<unknown> => {
      for (;;) {
        const resumed = await resume(run, childID)
        if (resumed.error) {
          if (await failed(assistantError(childID, resumed.error))) continue
          throw assistantError(childID, resumed.error)
        }
        if (output === undefined) return resumed.text
        const recorded = await recordedValue(run, childID, output)
        if (recorded.found) return recorded.value
        // One reminder per attempt; a resumed wait finds that reminder as
        // the latest user turn already and fails the attempt instead.
        const texts = (await history(run, childID)).userTexts
        if (texts[texts.length - 1] === REMINDER_PROMPT) {
          if (await failed(schemaMissError(childID))) continue
          throw schemaMissError(childID)
        }
        await host(run, "agent_prompt", [childID, REMINDER_PROMPT])
        const reminded = await resume(run, childID)
        if (reminded.error) {
          if (await failed(assistantError(childID, reminded.error))) continue
          throw assistantError(childID, reminded.error)
        }
        const again = await recordedValue(run, childID, output)
        if (again.found) return again.value
        if (await failed(schemaMissError(childID))) continue
        throw schemaMissError(childID)
      }
    }

    // Close and tear down the child on success or terminal failure, never
    // when suspended: a suspend re-runs this wait from history instead.
    try {
      const value = await attempt()
      await closeQuiet(run, childID)
      return value
    } catch (error) {
      if (error instanceof CallError) {
        recordLimit(run, error)
        await closeQuiet(run, childID)
        throw new Error(error.message)
      }
      throw error
    }
  }

  const cancelImpl = async (run: RunShape, data: AgentData): Promise<void> => {
    try {
      await host(run, "agent_cancel", [data.childSessionID])
    } catch {
      // Best effort: the run is aborting either way.
    }
  }

  // -- agent.start() workers ---------------------------------------------------

  const makeHandle = (run: RunShape, id: string) => {
    let closed = false
    const tracked = (): Set<string> => {
      let set = handles.get(run)
      if (!set) {
        set = new Set()
        handles.set(run, set)
      }
      return set
    }
    tracked().add(id)

    const drain = async (text: string): Promise<ResumeResult> => {
      await host(run, "agent_prompt", [id, text])
      return resume(run, id)
    }

    const runAsk = async (message: string, output: Output | undefined): Promise<unknown> => {
      const before = output === undefined ? 0 : ((await host(run, "agent_recorded", [id])) as unknown[]).length
      const current = await history(run, id)
      const first = current.onlyAck
      const promptText = first
        ? frame(message, output !== undefined, current.join === true)
        : output === undefined
          ? message
          : followUpStructured(message)
      if (output === undefined) {
        const drained = await drain(promptText)
        if (drained.error) throw assistantError(id, drained.error)
        return drained.text
      }
      if (closed) throw new CallError(`Worker ${id} is closed.`, false)
      await host(run, "agent_worker_set_output", [id, { json: output.json, wrapped: output.wrapped }])
      try {
        const drained = await drain(promptText)
        if (drained.error) throw assistantError(id, drained.error)
        const firstTry = await recordedValue(run, id, output, before)
        if (firstTry.found) return firstTry.value
        // One reminder: a model that answered in text usually calls the tool when told.
        const reminded = await drain(REMINDER_PROMPT)
        if (reminded.error) throw assistantError(id, reminded.error)
        const secondTry = await recordedValue(run, id, output, before)
        if (!secondTry.found) throw schemaMissError(id)
        return secondTry.value
      } finally {
        if (!closed) await host(run, "agent_worker_set_output", [id, null]).catch(() => {})
      }
    }

    return {
      id,
      ask: async (message: unknown, options?: unknown) => {
        const parsed = parseInput(AskOptions, "handle.ask", message, options)
        const parsedOutput = parseOutput("handle.ask", parsed.options?.schema)
        const stopped = stoppedError(run)
        if (stopped !== undefined) throw stopped
        return gateCall(run, "agent", parsed.options?.retries ?? 0, () =>
          runAsk(parsed.prompt, parsedOutput),
        ).catch((error: unknown) => {
          if (error instanceof CallError) throw new Error(error.message)
          throw error
        })
      },
      jobs: async () => host(run, "agent_worker_jobs", [id]),
      stop: async () => host(run, "agent_worker_stop", [id]),
      close: async () => {
        closed = true
        tracked().delete(id)
        await host(run, "agent_worker_close", [id])
      },
    }
  }

  const workerStartImpl = async (run: RunShape, value: unknown): Promise<unknown> => {
    const parsed = parseOptions(StartOptions, "agent.start", value)
    const stopped = stoppedError(run)
    if (stopped !== undefined) throw stopped
    try {
      const created = (await host(run, "agent_worker_start", [
        {
          ...(parsed?.agent === undefined ? {} : { agent: parsed.agent }),
          ...(parsed?.model === undefined ? {} : { model: parsed.model }),
          ...(parsed?.label === undefined ? {} : { label: parsed.label }),
        },
      ])) as { id?: unknown }
      return makeHandle(run, String(created.id))
    } catch (error) {
      if (recordLimit(run, error)) throw new Error((error as CallError).message)
      throw error
    }
  }

  // -- llm() -------------------------------------------------------------------

  const llmImpl = async (run: RunShape, args: ReadonlyArray<unknown>): Promise<unknown> => {
    const input = parseInput(LlmOptions, "llm", args[0], args[1])
    const output = parseOutput("llm", input.options?.schema)
    return gateCall(run, "llm", input.options?.retries ?? 0, async () => {
      const base = {
        ...(input.options?.model === undefined ? {} : { model: input.options.model }),
        ...(input.options?.system === undefined ? {} : { system: input.options.system }),
      }
      if (output === undefined) return host(run, "llm_call", [{ prompt: input.prompt, ...base }])
      // Each attempt tells the model what was wrong with the last answer.
      let issues: string | undefined
      for (let attempt = 0; attempt < LLM_ATTEMPTS; attempt++) {
        const prompt =
          issues === undefined
            ? input.prompt
            : `${input.prompt}\n\nYour previous answer did not match the required schema:\n${issues}\nAnswer again, fixing these.`
        const raw = (await host(run, "llm_call", [
          { prompt, ...base, schema: output.json },
        ])) as string
        let value: unknown
        try {
          value = typeof raw === "string" ? JSON.parse(raw) : raw
        } catch {
          issues = "- the answer did not use the required output tool"
          continue
        }
        const checked = check(output, value)
        if (Result.isSuccess(checked)) return checked.success
        issues = checked.failure
      }
      throw new CallError(
        `llm() did not return a value that matches the schema after ${LLM_ATTEMPTS} attempts:\n${issues}`,
        false,
      )
    }).catch((error: unknown) => {
      if (error instanceof CallError) throw new Error(error.message)
      throw error
    })
  }

  const attempt = <A>(fn: (run: RunShape) => Promise<A>) => Run.use((run) => Effect.tryPromise({ try: () => fn(run), catch: (error) => error }))

  const extension = Extension.make({
    name: "agents",
    globals: {
      agent: Host.durableFn({
        start: (args) => attempt((run) => startImpl(run, args)),
        wait: (data, call) =>
          attempt((run) => waitImpl(run, data as AgentData, call.args)),
        cancel: (data) => attempt((run) => cancelImpl(run, data as AgentData)),
        properties: {
          start: Host.fn((args) => attempt((run) => workerStartImpl(run, args[0])), { type: "async" }),
        },
      }),
      llm: Host.fn((args) => attempt((run) => llmImpl(run, args)), { type: "async", idempotent: true }),
    },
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
