/**
 * OpenCode `CodeModeFetch.extension`: the `fetch` global.
 *
 * Port of `packages/core/src/codemode/fetch.ts` (MIT, OpenCode authors). The
 * permission service and `opencode://` API become a host RPC; the request
 * itself runs in the Bun sidecar with the real `Response` object.
 *
 * Registered via `Host.fn` with an idempotent GET/HEAD predicate, exactly
 * as upstream: a handoff suspend during a slow GET aborts it and the
 * resume sends it again; anything else is not retried.
 */
import { Effect } from "effect"
import { Extension, Host } from "@opencode/codemode"
import { isRecord } from "./record.ts"
import { Run, type RunShape } from "./run.ts"
import type { HostCall } from "./host.ts"

const TIMEOUT_MS = 30_000
export const MAX_REDIRECTS = 20
const redirectStatuses = new Set([301, 302, 303, 307, 308])

type Init = {
  readonly method?: string
  readonly headers?: Record<string, string> | Array<[string, string]>
  readonly body?: string | Uint8Array<ArrayBuffer> | URLSearchParams | Blob
  readonly redirect?: "follow" | "manual" | "error"
}

export type BunBody = {
  readonly body: (run: RunShape, value: unknown) => Promise<unknown>
}

/** Serializes a fetch body for the host `api_fetch` RPC. */
const encodeBody = async (body: Init["body"]): Promise<unknown> => {
  if (body === undefined || body === null) return null
  if (typeof body === "string") return { kind: "text", text: body }
  if (body instanceof Uint8Array) return { kind: "base64", data: Buffer.from(body).toString("base64") }
  if (body instanceof URLSearchParams) return { kind: "text", text: body.toString() }
  if (body instanceof Blob)
    return { kind: "base64", data: Buffer.from(await body.arrayBuffer()).toString("base64") }
  return null
}

export function makeFetch(call: HostCall, bun: BunBody) {
  const fetch = (input: string | URL, given: Init = {}) =>
    Run.use((run) =>
      Effect.tryPromise({
        try: () => execute(run, input, given),
        catch: (error) => error,
      }),
    )

  const execute = async (run: RunShape, input: string | URL, given: Init): Promise<unknown> => {
    // A BunFile reaches here as a plain copy, which `globalThis.fetch` would
    // send as "[object Object]", as it would any other object.
    const init: Init = { ...given, body: (await bun.body(run, given.body)) as Init["body"] }
    if (
      typeof init.body === "object" &&
      init.body !== null &&
      !(init.body instanceof Uint8Array) &&
      !(init.body instanceof URLSearchParams) &&
      !(init.body instanceof Blob)
    )
      throw new TypeError(
        "A fetch body must be a string, a Uint8Array, URLSearchParams, or a file from Bun.file().",
      )
    // Rules match the URL as written. The fragment is never sent, and would
    // keep a rule for the exact URL from matching.
    const url = String(input).split("#")[0]!
    const parsed = URL.parse(url)
    if (parsed?.protocol === "file:") throw new Error("fetch cannot be used for filesystem access.")
    // Rules match the URL, so `https://user@evil.com` would slip past a rule
    // for `https://evil.com/*`.
    if (parsed?.username || parsed?.password)
      throw new TypeError("fetch cannot be used with credentials in the URL.")
    if (parsed?.protocol === "opencode:") {
      if (!url.startsWith("opencode:///") || !parsed.pathname.startsWith("/api/"))
        throw new TypeError(
          `Invalid opencode URI "${url}": use opencode:///api/..., for example "opencode:///api/session".`,
        )
      return fetchOpencode(run, url, init)
    }

    const method = (init.method ?? "GET").toUpperCase()
    await call(run, "fetch_check", [url, method, false])
    // Redirects are followed here so each new URL meets the same deny rules.
    const check = (next: string) => call(run, "fetch_check", [next, method, true])
    const signal = AbortSignal.any([run.abort.signal, AbortSignal.timeout(TIMEOUT_MS)])
    let target = url
    let request = init
    for (let redirects = 0; ; redirects++) {
      const response = await globalThis.fetch(target, { ...request, redirect: "manual", signal })
      const location = response.headers.get("location")
      if (!redirectStatuses.has(response.status) || location === null || init.redirect === "manual")
        return new Extension.StreamingResponse(response, redirects > 0)
      await response.body?.cancel().catch(() => {})
      if (init.redirect === "error")
        throw new TypeError(`fetch got a redirect from ${target} with redirect: "error".`)
      if (redirects >= MAX_REDIRECTS)
        throw new Error(`Too many redirects (more than ${MAX_REDIRECTS})`)
      const next = new URL(location, target)
      if (next.protocol !== "http:" && next.protocol !== "https:")
        throw new Error(`fetch cannot follow a redirect to ${next.protocol} URLs.`)
      if (next.username || next.password)
        throw new Error("fetch cannot follow a redirect with credentials in the URL.")
      next.hash = ""
      await check(next.href)
      request = redirected(request, response.status, target, next)
      target = next.href
    }
  }

  /**
   * OpenCode `fetchOpencode`: an `opencode:///api/...` URL goes to this
   * process's API in-process. The host owns the permission check (as the
   * `opencode api` shell command), the `opencode_api` flag, the
   * `/api/session/current` substitution, and the request itself; here we only
   * shape headers/body and rebuild a real `Response`. No timeout: the request
   * ends with the execute call.
   */
  const fetchOpencode = async (run: RunShape, url: string, init: Init): Promise<unknown> => {
    const method = (init.method ?? "GET").toUpperCase()
    const headers = new Headers(init.headers)
    const path = url.slice("opencode://".length)
    if (!headers.has("x-opencode-directory") && !path.includes("location[directory]="))
      headers.set("x-opencode-directory", encodeURIComponent(run.cwd))
    const body = method === "GET" || method === "HEAD" ? null : await encodeBody(init.body)
    const raw = (await call(run, "api_fetch", [
      url,
      method,
      Object.fromEntries(headers),
      body,
    ])) as { status: number; headers: Array<[string, string]>; bodyBase64: string }
    const response = new Response(Buffer.from(raw.bodyBase64, "base64"), {
      status: raw.status,
      headers: raw.headers,
    })
    return new Extension.StreamingResponse(response, false)
  }

  // The request a browser sends after a redirect: 303, and 301/302 after a POST,
  // become a GET without a body, and credentials are not sent to another origin.
  const redirected = (request: Init, status: number, from: string, to: URL): Init => {
    const method = request.method?.toUpperCase() ?? "GET"
    const toGet = status === 303 ? method !== "HEAD" : (status === 301 || status === 302) && method === "POST"
    const headers = new Headers(request.headers)
    if (toGet)
      ["content-type", "content-length", "content-encoding", "content-language", "content-location"].forEach(
        (name) => headers.delete(name),
      )
    if (new URL(from).origin !== to.origin)
      ["authorization", "cookie", "proxy-authorization"].forEach((name) => headers.delete(name))
    return {
      method: toGet ? "GET" : request.method,
      headers: Array.from(headers),
      body: toGet ? undefined : request.body,
    }
  }

  return Extension.make({
    name: "fetch",
    globals: {
      fetch: Host.fn((args) => fetch(args[0] as string | URL, (args[1] ?? {}) as Init), {
        type: "async",
        idempotent: (args) => {
          const init = args[1]
          // fetch only accepts a string method, and a request with anything else may be a write it would reject. Never
          // treat one as a read: the suspend would abort it and a resume would send it again.
          if (isRecord(init) && init.method !== undefined && typeof init.method !== "string") return false
          const method = isRecord(init) && typeof init.method === "string" ? init.method.toUpperCase() : "GET"
          return method === "GET" || method === "HEAD"
        },
        takesFunctions: true,
      }),
    },
  })
}

/** What to show for a fetch call: its method and URL. */
export const display = (args: ReadonlyArray<unknown>) => {
  const [input, init] = args
  const method = isRecord(init) && init.method !== undefined ? String(init.method).toUpperCase() : "GET"
  return { method, url: String(input) }
}
