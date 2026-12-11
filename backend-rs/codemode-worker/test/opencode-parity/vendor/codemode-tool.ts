// Verbatim excerpts from OpenCode `packages/core/src/codemode/tool.ts`
// (MIT, © OpenCode authors): the invariant `execute` description, its
// full/repl variants, and the `FullInput` parameter descriptions.

export const description = (full: boolean, repl: boolean) =>
  [
    full
      ? "Run JavaScript in a confined Code Mode runtime to work with files and data, script tool calls and HTTP requests, and compose their results."
      : "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results.",
    "Write plain JavaScript and send it exactly as written: no code fence, and no JSON or other wrapper around it.",
    repl
      ? "This is a persistent JavaScript REPL: top-level variables, functions, and classes persist across calls (and can be redeclared), so keep data you'll reuse in variables instead of re-reading files or re-running commands."
      : "Each call is a fresh program; nothing carries over from earlier calls.",
    full
      ? "`fetch` is available for HTTP requests, and Bun's file APIs (`Bun.file`, `Bun.write`, `Bun.Glob`) for files, in place of Node's `fs`. Imports and timers are unavailable: there is no `setTimeout` or sleep. All other external access goes through `tools`."
      : "`fetch` is available for HTTP requests. Imports, direct filesystem access, and timers are unavailable: there is no `setTimeout` or sleep. All other external access goes through `tools`.",
    "Inside `execute`, the only callable tools are those explicitly listed in the Code Mode catalog instructions or returned by the `search` function. Ignore tools shown outside the Code Mode catalog. They are not available in the Code Mode runtime.",
    'Call tools through `tools` using only exact paths and signatures from the catalog. Do not infer or normalize tool names; preserve bracket notation such as `tools.<namespace>["tool-name"](input)`.',
    "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result.",
    "Await every call whose completion matters; pending calls are interrupted when execution ends. Do as much as you can in one script: start independent calls together with `Promise.allSettled`, and run dependent steps in order.",
    ...(full
      ? [
          "A script still running after its timeout (2 minutes by default) moves to the background and keeps running; with `background: true` it starts there. Its result arrives later as a <background-result> message that wakes this session, even after your turn ends. Meanwhile, do other work or end your turn. Don't poll, sleep, or run it again.",
          "Put multi-line text in an input block and read it as `inputs.<name>`; nothing in it needs escaping. Pick a tag that doesn't appear in the text. To end the text with a newline, leave an empty line before the closing tag.",
          "// @input: readme <<'END'",
          "Run `npm run ${task}` from C:\\work\\app",
          "END",
          'await tools.write({ path: "README.md", content: inputs.readme })',
          "A multi-line command works the same way: `tools.shell({ command: inputs.cmd })`.",
        ]
      : []),
  ].join("\n")

export const TIMEOUT_DESCRIPTION = `Optional time in milliseconds to wait for the script before moving it to the background (default ${2 * 60 * 1_000}). The script keeps running in the background after that; it is never stopped. With \`background: true\` the call returns immediately instead.`

export const BACKGROUND_DESCRIPTION =
  "Start the script in the background and return its job ID at once, for work you don't need to wait on."
