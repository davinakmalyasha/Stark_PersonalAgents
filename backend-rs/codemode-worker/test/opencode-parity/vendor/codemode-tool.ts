// Verbatim excerpts from OpenCode `packages/core/src/codemode/tool.ts`
// (MIT, © OpenCode authors): the invariant `execute` description, its
// full/repl/wait variants, and the `FullInput` parameter descriptions.

export const description = (full: boolean, repl: boolean, wait: boolean) =>
  [
    full
      ? "Run JavaScript in a confined Code Mode runtime to work with files and data, script tool calls and HTTP requests, and compose results."
      : "Run JavaScript in a confined Code Mode runtime to script tool calls and HTTP requests and compose their results.",
    "Send plain JavaScript exactly as written: no code fence, JSON or other wrapper.",
    "The `sessionID` global is the calling session's ID.",
    repl
      ? "Persistent REPL: top-level variables, functions and classes persist across calls (redeclarable, no `globalThis` needed); keep reused data in variables instead of re-reading files or re-running commands."
      : "Each call is a fresh program; nothing carries over from earlier calls.",
    full
      ? "`fetch` does HTTP; `Bun.file`, `Bun.write` and `Bun.Glob` replace Node's `fs`. No imports or timers (no `setTimeout` or sleep). All other external access is via `tools`."
      : "`fetch` does HTTP. No imports, direct filesystem access or timers (no `setTimeout` or sleep). All other external access is via `tools`.",
    'Inside `execute`, call only tools listed in the Code Mode catalog instructions or returned by `search`, via `tools` with their exact paths and signatures; ignore tools shown outside that catalog, which this runtime lacks. Don\'t infer or normalize names; keep bracket notation like `tools.<namespace>["tool-name"](input)`.',
    "Prefer an explicit `return`; if omitted, the final top-level expression becomes the result.",
    "Await every call whose completion matters; pending calls are interrupted when the script ends. Do as much as you can in one script: independent calls together with `Promise.allSettled`, dependent steps in order.",
    ...(full
      ? [
          wait
            ? "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. Until it finishes, do other work, or call the top-level `wait` tool when you have nothing else to do to block and get its result. Don't poll, sleep, or run it again."
            : "If a script is still running after its timeout (2 minutes by default), it moves to the background and keeps going; `background: true` starts it there. You will be notified when it finishes. Don't poll, sleep, or run it again.",
          // Only described with full Code Mode, where scripts can call write, edit and shell.
          "Put multi-line text in an input block and read it as `inputs.<name>`; nothing in it needs escaping. Pick a tag absent from the text and close with a line of just that tag, not a comment; for a trailing newline, leave an empty line before it.",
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
