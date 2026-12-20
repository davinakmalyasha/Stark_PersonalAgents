//! Model-facing projection of Stark's internal tool contract onto upstream
//! OpenCode's effective tool names, schemas, and model-dependent visibility.
//!
//! Upstream `tool/runtime.ts::effectiveName` flattens namespaces with
//! underscores (`opencode.session` + `rename` => `opencode_session_rename`)
//! while Code Mode's `qualifiedName` keeps the dotted namespace path
//! (`opencode.session.rename`). Plugin `editor.add({ namespace })` prefixes
//! artifact tools with `opencode.`. The Stark engine keeps its historical
//! internal keys; this module is the single translation boundary between the
//! engine and the model. All strings and schemas here are copied from the
//! pinned upstream tool plugins (`backend-rs/specs/upstream-tool-surface.json`
//! pins the fixture assertions).

use serde_json::{Value, json};

const QUESTION_DESCRIPTION: &str = "Use this tool when you genuinely need a decision or clarification from the user, whether before starting, while working, or at the end of a turn. This allows you to:\n1. Gather user preferences or requirements\n2. Clarify ambiguous instructions\n3. Get decisions on implementation or plan choices\n4. Offer choices to the user about what direction or next step to take.\n\nUsage notes:\n- Only ask when the answer cannot be resolved from the codebase or context\n- A \"Type your own answer\" option is added automatically; don't include a separate option for free form answers\n- Set `multiple: true` to allow selecting more than one option\n- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label";

const READ_DESCRIPTION: &str = "Read the contents of a file or directory. Supports text files, images, and PDFs. Each text line is prefixed by its 1-based line number as <line>: <content>. The prefix is for reference and is not part of the file content. Directory entries are returned one per line. Use offset and limit to read large files or directories in sections. Prefer one larger read over many small slices, and use grep to find specific content in large files.";

const READ_CODEMODE_DESCRIPTION: &str = "Read a file or directory: text, images, and PDFs. An image or PDF is attached to the execute result even if the program doesn't return it. A call returns one page, at most 2000 lines or 50 KB, and `next` is where the following page starts. Use `Bun.file` to read files without these limits.";

const EDIT_DESCRIPTION: &str = "Edit the contents of a file by finding and replacing exact text. When editing text from Read output, preserve the exact indentation (tabs or spaces) and omit the line-number prefix, such as `1: `. Never include the prefix in oldString or newString. Write line breaks as \\n; the file's existing CRLF or LF line endings are matched and preserved. To change line endings themselves, make oldString and newString differ only in \\r; that edit applies to the exact bytes. If there is no exact match, the edit retries while ignoring typographic quote, dash, and space variants, then trailing whitespace on each line. The edit fails if oldString is not found. By default, oldString must identify a UNIQUE location. Multiple matches FAIL unless replaceAll is true. Add more surrounding context to disambiguate, or set replaceAll to true to replace every occurrence. Use replaceAll when the change should apply to every occurrence, such as renaming a variable.";

const EDIT_CODEMODE_DESCRIPTION: &str = "Edit a file by replacing `oldString` with `newString` (must differ). Preserve exact indentation without line-number prefixes. Use `\\n` for line breaks; existing LF/CRLF endings are preserved unless `oldString` and `newString` differ only in `\\r`. `oldString` must match once unless `replaceAll` is true; add context to disambiguate.";

const WRITE_DESCRIPTION: &str = "Writes a file to the local filesystem, overwriting if one exists.\n\nMissing parent directories are created automatically.\n\nUse this tool to create new files or overwrite existing files. For partial changes, use the edit tool instead.";

const WRITE_CODEMODE_DESCRIPTION: &str = "Create a new file or overwrite an existing file on the local filesystem, creating missing parent directories automatically. Prefer `edit` for partial changes to existing files.";

const SKILL_DESCRIPTION: &str = "Load a specialized skill's instructions and resources into the current conversation when the task at hand matches its description.\n\nThe skill ID must match an available skill or a skill explicitly referenced by the user.";

const PATCH_TEXT_DESCRIPTION: &str =
    "The full patch text describing add, update, and delete operations";

const PATCH_DESCRIPTION: &str = include_str!("upstream_patch.txt");

const PATCH_CODEMODE_DESCRIPTION: &str = "Apply multi-file edits inside `*** Begin Patch` ... `*** End Patch`. Start each operation with `*** Add File: <path>` (every content line prefixed with `+`), `*** Delete File: <path>`, or `*** Update File: <path>` (optional `*** Move to: <path>`, then `@@ [context]` hunks with space/`-`/`+` line prefixes).";

const GLOB_DESCRIPTION: &str =
    "Search file paths using a glob pattern (examples: \"**/*.ts\", \"src/**/*.tsx\").";

const GREP_DESCRIPTION: &str = "Search file contents using ripgrep's regular expression syntax or literal text matching. Use it to locate specific code, symbols, or text patterns, and narrow searches with `path` or `include`. Returns matching file paths, line numbers, and line previews.";

const WEBFETCH_DESCRIPTION: &str = "Fetch content from an HTTP or HTTPS URL and return it as text, markdown, or HTML. Markdown is the default.\n\nUse a more targeted tool when one is available. This tool is read-only. Large text results may be replaced with a preview while the complete output is retained in managed storage.";

const TODO_DESCRIPTION: &str = "Create and update a todo list for the current session. The user sees it as your working plan.\n\nUse it proactively when a task has 3 or more distinct steps, or when the user gives several tasks or asks for a todo list. Skip it for a single simple task or a purely conversational request. When in doubt, use it.\n\n- Send the full list on every call; it replaces the previous one.\n- Mark items `in_progress` when you start them and `completed` as soon as they're actually done.\n- Only call it when the list changes.";

const IMAGE_DESCRIPTION: &str = "Generates a new image, or edits existing ones.\nOnly call this when the user asks you to create or edit an image. If you think an image would help but the user didn't ask for one, ask them first instead of generating it.\nImages you pass are used as the source to edit, or as references for style and subject.\nEach call makes one image. For several images, call it once per image.\nIt runs in the background: the call starts a job and returns right away, and you are notified automatically when the image is saved, with its path. Never poll, sleep, or check for the file while you wait.\nDon't repeat a request unless the user asks.";

const VIDEO_DESCRIPTION: &str = "Generates a video from a prompt, optionally starting or ending on given images and guided by reference images, videos or audio.\nOnly call this when the user asks for a video: videos are slow and expensive.\nIt runs in the background, and you are notified with every saved file when it finishes. Never poll, sleep, or check for the file while you wait.";

const SHELL_BACKGROUND_WAIT: &str = "Run the command in the background and return immediately (useful for dev servers and long-running builds). You do not need to use '&' at the end of the command when using this parameter. You will be notified when it completes; call `wait` if you need the result before continuing. Don't poll for completion.";

const SHELL_BACKGROUND: &str = "Run the command in the background and return immediately (useful for dev servers and long-running builds). You do not need to use '&' at the end of the command when using this parameter. You will be notified when it completes. DO NOT poll for completion.";

const SHELL_TIMEOUT: &str = "Optional timeout in milliseconds. The foreground wait defaults to 120000 and is capped at 600000 (10 minutes). After that, the command moves to the background and you will be notified when it finishes. With background: true, an explicit timeout stops the command.";

const SHELL_PERSISTENT_MARKER: &str = "Set persistent: true only when someone will use the process after you finish your task; a process started only to help you complete the task is not persistent.";

const SHELL_CODEMODE_TIMEOUT: &str =
    "Stops the command and throws after this many milliseconds (default 600000, max 7200000).";

const SUBAGENT_JOIN_RUNNING: &str = "Subagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message when the child goes idle.";

const SUBAGENT_CONTINUING_RUNNING: &str = "Subagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message each time the child goes idle, including after later work.";

const ITEM_DESCRIPTION_OPTION: &str = "Display text (1-5 words, concise)";
const ITEM_DESCRIPTION_CHOICE: &str = "Explanation of choice";

/// `usesPatch` model policy: GPT-5+ (excluding `oss` and `gpt-4*`) edits with
/// `patch`; every other model edits with `edit`/`write`.
pub fn uses_patch_model(model_id: &str) -> bool {
    let id = model_id.to_lowercase();
    (id.contains("gpt-") || id.contains("gpt_")) && !id.contains("oss") && !id.contains("gpt-4")
}

/// Runtime flags that alter the upstream model-facing tool definitions.
#[derive(Clone, Copy, Debug, Default)]
pub struct SurfaceOptions {
    pub wait_offered: bool,
    pub subagent_join: bool,
    pub codemode_shell_timeout: bool,
}

impl SurfaceOptions {
    pub fn current() -> Self {
        let subagent_join = stark_config::flags::enabled("subagent_join");
        Self {
            wait_offered: stark_config::flags::enabled("full_codemode")
                && stark_config::flags::enabled("codemode_wait")
                && !subagent_join,
            subagent_join,
            codemode_shell_timeout: stark_config::flags::enabled("codemode_shell_timeout"),
        }
    }
}

/// Direct provider-facing effective names (`effectiveName`: flattened
/// namespaces with underscores).
const NAME_PAIRS: &[(&str, &str)] = &[
    ("ask_user_question", "question"),
    ("apply_patch", "patch"),
    ("spawn_agent", "subagent"),
    ("artifact_create", "opencode_artifact_create"),
    ("artifact_read", "opencode_artifact_read"),
    ("artifact_update", "opencode_artifact_update"),
    ("artifact_delete", "opencode_artifact_delete"),
    ("opencode.models", "opencode_models"),
    ("opencode.worktree_create", "opencode_worktree_create"),
    ("opencode.worktree_list", "opencode_worktree_list"),
    ("opencode.worktree_remove", "opencode_worktree_remove"),
    ("opencode.list_mcp_resources", "opencode_list_mcp_resources"),
    ("opencode.read_mcp_resource", "opencode_read_mcp_resource"),
    ("opencode.list_mcp_events", "opencode_list_mcp_events"),
    ("opencode.session.rename", "opencode_session_rename"),
    ("opencode.session.move", "opencode_session_move"),
    ("opencode.session.search", "opencode_session_search"),
    ("opencode.session.read", "opencode_session_read"),
    ("opencode.session.create", "opencode_session_create"),
    ("opencode.session.prompt", "opencode_session_prompt"),
    ("opencode.session.interrupt", "opencode_session_interrupt"),
];

/// Code Mode program paths (`qualifiedName`: dotted namespace path).
const PROGRAM_NAME_PAIRS: &[(&str, &str)] = &[
    ("ask_user_question", "question"),
    ("apply_patch", "patch"),
    ("artifact_create", "opencode.artifact_create"),
    ("artifact_read", "opencode.artifact_read"),
    ("artifact_update", "opencode.artifact_update"),
    ("artifact_delete", "opencode.artifact_delete"),
];

/// Upstream effective (provider/model-facing) name for an internal tool.
pub fn model_name(internal: &str) -> String {
    if let Some((_, model)) = NAME_PAIRS.iter().find(|(inner, _)| *inner == internal) {
        return (*model).to_string();
    }
    if internal.starts_with("opencode.") {
        return internal.replace('.', "_");
    }
    internal.to_string()
}

/// Upstream Code Mode program path for an internal tool.
pub fn program_name(internal: &str) -> String {
    if let Some((_, program)) = PROGRAM_NAME_PAIRS
        .iter()
        .find(|(inner, _)| *inner == internal)
    {
        return (*program).to_string();
    }
    internal.to_string()
}

/// Reverse of [`model_name`] / [`program_name`] for names that Stark
/// implements under a legacy internal key. Unknown names pass through
/// (plugin/custom tools).
pub fn internal_name(model: &str) -> String {
    if let Some((internal, _)) = NAME_PAIRS.iter().find(|(_, outer)| *outer == model) {
        return (*internal).to_string();
    }
    if let Some((internal, _)) = PROGRAM_NAME_PAIRS.iter().find(|(_, outer)| *outer == model) {
        return (*internal).to_string();
    }
    model.to_string()
}

fn question_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "question": {"type": "string", "description": "Complete question"},
                        "header": {"type": "string", "description": "Very short label (max 30 chars)"},
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": {"type": "string", "description": ITEM_DESCRIPTION_OPTION},
                                    "description": {"type": "string", "description": ITEM_DESCRIPTION_CHOICE}
                                },
                                "required": ["label", "description"],
                                "additionalProperties": false
                            },
                            "description": "Available choices"
                        },
                        "multiple": {"type": "boolean", "description": "Allow selecting multiple choices"}
                    },
                    "required": ["question", "header", "options"],
                    "additionalProperties": false
                },
                "minItems": 1,
                "description": "Questions to ask"
            }
        },
        "required": ["questions"],
        "additionalProperties": false
    })
}

fn read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "File or directory to read"},
            "offset": {"type": "integer", "description": "The line or directory entry to start reading from (1-based)"},
            "limit": {"type": "integer", "minimum": 0, "description": "The maximum number of lines or directory entries to read (defaults to and capped at 2000)"}
        },
        "required": ["path"],
        "additionalProperties": false
    })
}

fn edit_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "File to edit"},
            "oldString": {"type": "string", "description": "Exact text to find and replace"},
            "newString": {"type": "string", "description": "Text to replace oldString with (must differ from oldString)"},
            "replaceAll": {"type": "boolean", "description": "Whether to replace every occurrence of oldString. When false, oldString must match exactly once. Defaults to false."}
        },
        "required": ["path", "oldString", "newString"],
        "additionalProperties": false
    })
}

fn write_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "Path to the file to write to"},
            "content": {"type": "string", "description": "Content to write to the file"}
        },
        "required": ["path", "content"],
        "additionalProperties": false
    })
}

fn skill_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "The ID of an available skill or a skill explicitly referenced by the user"}
        },
        "required": ["id"],
        "additionalProperties": false
    })
}

fn patch_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "patchText": {"type": "string", "description": PATCH_TEXT_DESCRIPTION}
        },
        "required": ["patchText"],
        "additionalProperties": false
    })
}

fn glob_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": {"type": "string", "description": "Glob pattern to match files against"},
            "path": {"type": "string", "description": "Directory to search. Defaults to the current working directory."},
            "hidden": {"type": "boolean", "description": "Include hidden files and directories (default: false)."},
            "limit": {"type": "integer", "exclusiveMinimum": 0, "description": "Maximum number of matching files to return (default: 100)"}
        },
        "required": ["pattern"],
        "additionalProperties": false
    })
}

fn grep_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": {"type": "string", "minLength": 1, "description": "Regular expression or literal text to match in file contents."},
            "path": {"type": "string", "description": "File or directory to search. Defaults to the current working directory."},
            "include": {"type": "string", "description": "Glob pattern to filter files (for example, \"*.js\" or \"*.{ts,tsx}\")"},
            "literal": {"type": "boolean", "description": "Treat `pattern` as exact text instead of a regular expression (default: false). When true, alternation (`|`) and other regex operators are matched literally; omit `literal` for regex searches."},
            "caseSensitive": {"type": "boolean", "description": "Use case-sensitive matching (default: true)."},
            "limit": {"type": "integer", "exclusiveMinimum": 0, "description": "Maximum number of matching lines to return (default: 100)"}
        },
        "required": ["pattern"],
        "additionalProperties": false
    })
}

fn webfetch_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "The HTTP or HTTPS URL to fetch content from"},
            "format": {
                "type": "string",
                "enum": ["text", "markdown", "html"],
                "description": "The format to return the content in. Defaults to markdown."
            },
            "timeout": {
                "type": "number",
                "exclusiveMinimum": 0,
                "maximum": 120,
                "description": "Optional timeout in seconds (maximum: 120)"
            }
        },
        "required": ["url"],
        "additionalProperties": false
    })
}

fn shell_schema(full: bool, options: &SurfaceOptions, persistent: bool) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "command".to_string(),
        json!({"type": "string", "description": "Shell command string to execute"}),
    );
    properties.insert("workdir".to_string(), json!({
        "type": "string",
        "description": "Working directory to execute the command in. Defaults to the current working directory. When possible, avoid changing directories in the command and set the working directory here instead."
    }));
    if full {
        if options.codemode_shell_timeout {
            properties.insert(
                "timeout".to_string(),
                json!({"type": "integer", "minimum": 0, "description": SHELL_CODEMODE_TIMEOUT}),
            );
        }
    } else {
        properties.insert(
            "timeout".to_string(),
            json!({"type": "integer", "minimum": 0, "description": SHELL_TIMEOUT}),
        );
        let background = if options.wait_offered {
            SHELL_BACKGROUND_WAIT
        } else {
            SHELL_BACKGROUND
        };
        properties.insert(
            "background".to_string(),
            json!({"type": "boolean", "description": background}),
        );
    }
    if persistent {
        properties.insert(
            "persistent".to_string(),
            json!({"type": "boolean", "description": SHELL_PERSISTENT_MARKER}),
        );
    }
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": ["command"],
        "additionalProperties": false
    })
}

fn todowrite_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "todos": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "description": "Brief description of the task"},
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "completed", "cancelled"],
                            "description": "Current status of the task: pending, in_progress, completed, cancelled"
                        }
                    },
                    "required": ["content", "status"],
                    "additionalProperties": false
                },
                "description": "The updated todo list"
            }
        },
        "required": ["todos"],
        "additionalProperties": false
    })
}

fn list_mcp_resources_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "server": {"type": "string", "description": "MCP server name as configured. Omit to list every server."}
        },
        "additionalProperties": false
    })
}

fn read_mcp_resource_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "server": {"type": "string", "description": "The server field of the discovered resource."},
            "uri": {"type": "string", "description": "Exact resource URI from discovery, an expanded uriTemplate, or the user."}
        },
        "required": ["server", "uri"],
        "additionalProperties": false
    })
}

fn list_mcp_events_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "server": {"type": "string", "description": "MCP server name as configured"}
        },
        "required": ["server"],
        "additionalProperties": false
    })
}

fn models_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Text to search for in model names and IDs."},
            "provider": {"type": "string", "description": "Provider ID or name to filter by. Try your own provider first."},
            "type": {
                "type": "string",
                "enum": ["chat", "image", "video", "decision"],
                "description": "Which kind of model to list. Defaults to \"chat\".\n\"chat\": a language model (LLM). Powers sessions, agents and subagents, and can call tools.\n\"image\": generates or edits images from a prompt. It can't chat or call tools.\n\"video\": generates videos from a prompt. It can't chat or call tools.\n\"decision\": a classifier that answers questions with probabilities, for the classify tool. It can't chat or call tools."
            },
            "all": {"type": "boolean", "description": "Include older versions of each model family. By default only the newest version is listed."},
            "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum number of models to return. Defaults to 20."},
            "offset": {"type": "integer", "minimum": 0, "description": "Number of models to skip, for paging through results."}
        },
        "additionalProperties": false
    })
}

fn session_rename_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sessionID": {"type": "string", "description": "Omit to rename the current session."},
            "title": {"type": "string", "description": "New session title."}
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

fn session_move_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sessionID": {"type": "string", "description": "Omit to move the current session."},
            "directory": {"type": "string", "description": "Destination directory, relative to the target session's directory or absolute. Supports ~."}
        },
        "required": ["directory"],
        "additionalProperties": false
    })
}

fn session_search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "Distinctive keywords, names, numbers or phrases. Omit to list sessions."},
            "scope": {"type": "string", "enum": ["project", "all"], "description": "Which sessions to cover: \"project\" (default) for this project, \"all\" for every project."},
            "sessionID": {"type": "string", "description": "Search only inside this session, in any project."},
            "directory": {"type": "string", "description": "Only sessions in this directory or below it."},
            "subagents": {"type": "boolean", "description": "When listing, include subagent sessions (default false). Searches include them by default."},
            "limit": {"type": "integer", "description": "Max sessions. Default 5 when searching (max 20), 20 when listing (max 100)."},
            "offset": {"type": "integer", "minimum": 0, "description": "When listing, skip this many sessions."}
        },
        "additionalProperties": false
    })
}

fn session_read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sessionID": {"type": "string", "description": "Session to read."},
            "messageID": {"type": "string", "description": "Anchor message, from session.search or a cursor. Omit to start from the newest or oldest message."},
            "direction": {"type": "string", "enum": ["around", "before", "after"], "description": "Which messages to read relative to the anchor (default \"around\"). Without messageID, \"around\" and \"before\" read the newest messages and \"after\" the oldest."},
            "limit": {"type": "integer", "description": "Number of messages. Default 7, at most 50."},
            "full": {"type": "boolean", "description": "Show each tool call's full input, output and error, and include system messages. Default false."}
        },
        "required": ["sessionID"],
        "additionalProperties": false
    })
}

fn session_create_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "minLength": 1},
            "directory": {"type": "string", "minLength": 1, "description": "Existing directory for the new session, relative to this session's directory or absolute. Supports ~."},
            "agent": {"type": "string", "minLength": 1},
            "model": {"type": "string", "minLength": 1, "description": "Model reference: \"providerID/modelID\" or \"providerID/modelID#variant\". Defaults to this session's."},
            "prompt": {"type": "string", "minLength": 1}
        },
        "additionalProperties": false
    })
}

fn session_prompt_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sessionID": {"type": "string"},
            "text": {"type": "string", "minLength": 1},
            "queue": {"type": "boolean", "description": "Wait until the session's current work is done."}
        },
        "required": ["sessionID", "text"],
        "additionalProperties": false
    })
}

fn session_interrupt_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sessionID": {"type": "string", "description": "The session to interrupt."}
        },
        "required": ["sessionID"],
        "additionalProperties": false
    })
}

fn worktree_create_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Worktree name."}
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

fn worktree_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn worktree_remove_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "directory": {"type": "string", "description": "Absolute path of the worktree to remove."},
            "force": {"type": "boolean", "description": "Discard modified and untracked files. Only set this when the user has confirmed forced removal."}
        },
        "required": ["directory"],
        "additionalProperties": false
    })
}

fn artifact_create_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "description": "Human-readable artifact title."},
            "files": {
                "type": "object",
                "additionalProperties": {"type": "string"},
                "description": "UTF-8 file map keyed by relative path (for example index.html and assets/app.js). Pass this or directory, not both."
            },
            "directory": {
                "type": "string",
                "description": "Folder to publish, such as a build's output. Dotfiles and node_modules are skipped. Pass this or files, not both."
            },
            "entry": {"type": "string", "description": "Entry file path relative to the artifact root, or to the assets folder with artifact.json. Defaults to index.html, index.md, or the sole file."},
            "provider": {"type": "string", "description": "Artifact provider ID to override the default provider for this request."},
            "visibility": {
                "type": "string",
                "enum": ["local", "private", "public"],
                "description": "Who can open it: one of the provider's audiences. Defaults to the provider's default audience."
            }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

fn artifact_read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Artifact ID (art_...) to read."}
        },
        "required": ["id"],
        "additionalProperties": false
    })
}

fn artifact_update_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Artifact ID (art_...) to update."},
            "title": {"type": "string", "description": "Updated title, or omit to keep the current title."},
            "files": {
                "type": "object",
                "additionalProperties": {"type": "string"},
                "description": "Replacement UTF-8 file map keyed by relative path. Pass this or directory, not both."
            },
            "directory": {
                "type": "string",
                "description": "Folder to publish, such as a build's output. Dotfiles and node_modules are skipped. Pass this or files, not both."
            },
            "entry": {"type": "string", "description": "Updated entry file path."}
        },
        "required": ["id"],
        "additionalProperties": false
    })
}

fn artifact_delete_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "Artifact ID (art_...) to delete."}
        },
        "required": ["id"],
        "additionalProperties": false
    })
}

fn image_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": {"type": "string", "minLength": 1, "description": "What to create, or for edits, what to change. Be specific about subject, style, composition and any text that should appear in the image."},
            "images": {
                "type": "array",
                "items": {"type": "string", "minLength": 1},
                "minItems": 1,
                "maxItems": 16,
                "description": "Images to edit, or to use as references for style and subject when creating a new image, in order (up to 16). Local file paths (relative to the session directory or absolute) or http(s) URLs."
            },
            "aspect": {"type": "string", "description": "Aspect ratio as \"width:height\", such as \"16:9\" or \"1:1\"."},
            "resolution": {"type": "string", "description": "Output size tier, such as \"1K\", \"2K\", or \"4K\"."},
            "model": {"type": "string", "description": "NEVER set this unless the user explicitly asks for a particular image model or variant. The value is written as \"providerID/modelID\", or \"providerID/modelID#variant\" to include a variant. Do not guess the ID: look it up with the models tool using type: \"image\", filtering to your own provider first."},
            "path": {"type": "string", "description": "Where to save the image, relative to the session directory or absolute. The extension is replaced with the image's real format, and existing files are overwritten. Further images from the same request go next to it with -1, -2, … before the extension. Defaults to a new file in the session's temp folder."}
        },
        "required": ["prompt"],
        "additionalProperties": false
    })
}

fn video_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": {"type": "string", "minLength": 1, "description": "What happens in the video. Describe the subject, action, camera movement, style and, when sound is on, any dialogue or sound."},
            "start": {"type": "string", "minLength": 1, "description": "Image the video starts on exactly. A local file path (relative to the session directory or absolute) or an http(s) URL."},
            "end": {"type": "string", "minLength": 1, "description": "Image the video ends on exactly. A local file path or an http(s) URL."},
            "references": {
                "type": "array",
                "items": {"type": "string", "minLength": 1},
                "minItems": 1,
                "description": "Images, videos or audio that guide the subject, style, motion or voice without being shown as-is. Local file paths or http(s) URLs."
            },
            "duration": {"type": "integer", "exclusiveMinimum": 0, "description": "Length in seconds."},
            "aspect": {"type": "string", "description": "Aspect ratio as \"width:height\", such as \"16:9\" or \"9:16\", or \"auto\" to follow the start image."},
            "resolution": {"type": "string", "description": "Output resolution, such as \"480p\", \"720p\", \"1080p\" or \"4k\"."},
            "sound": {"type": "boolean", "description": "Whether the video has generated sound. Unset uses the model's default."},
            "model": {"type": "string", "description": "NEVER set this unless the user explicitly asks for a particular video model or variant. The value is written as \"providerID/modelID\", or \"providerID/modelID#variant\" to include a variant. Do not guess the ID: look it up with the models tool using type: \"video\", filtering to your own provider first."},
            "path": {"type": "string", "description": "Where to save the video, relative to the session directory or absolute, usually ending in .mp4. An existing file is overwritten. Further videos from the same job go next to it with -1, -2, … before the extension. Defaults to a new file in the session's temp folder."}
        },
        "required": ["prompt"],
        "additionalProperties": false
    })
}

fn cancel_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ids": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "description": "Ids of the background work to cancel."
            }
        },
        "required": ["ids"],
        "additionalProperties": false
    })
}

fn wait_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn subagent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent": {"type": "string", "description": "The type of specialized agent to use for this task. If the user asks for a subagent by a name that is not one of the available subagents, they most likely mean a model: pick a suitable agent and pass the name through the model parameter instead."},
            "description": {"type": "string", "description": "A short 3-5 word label for the task, displayed to the user"},
            "prompt": {"type": "string", "description": "The task for the subagent to perform"},
            "model": {"type": "string", "description": "NEVER set this unless the user explicitly asks for a particular model or variant. It must be a chat model; image and decision models can't run subagents. The value is written as \"providerID/modelID\", or \"providerID/modelID#variant\" to include a variant. Do not guess the ID: look the model up with the models tool, filtering to your own provider first."},
            "sessionID": {"type": "string", "description": "Send a follow-up to an existing subagent, running or finished. Omit to start a new one."}
        },
        "required": ["agent", "description", "prompt"],
        "additionalProperties": false
    })
}

/// Upstream `SubagentTool.backgroundResult`: the immediate model-facing
/// handle returned by the `subagent` tool.
pub fn subagent_background_result(session_id: &str, wait: bool, join: bool) -> String {
    [
        if join {
            format!(
                "The subagent is working in the background (sessionID: {session_id}). You will receive a <background-result kind=\"subagent\"> message when it goes idle."
            )
        } else {
            format!(
                "The subagent is working in the background (sessionID: {session_id}). You will receive a <background-result kind=\"subagent\"> message when it goes idle, and again after each later round of work."
            )
        },
        "DO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work."
            .to_string(),
        if wait {
            "Keep working on other tasks, or call `wait` when you have nothing else to do."
        } else {
            "Work on non-overlapping tasks, or briefly tell the user what you launched and end your response."
        }
        .to_string(),
        "To send it follow-ups or change its instructions while it runs, call subagent again with this sessionID."
            .to_string(),
    ]
    .join("\n")
}

fn subagent_description(options: &SurfaceOptions) -> String {
    let join = options.subagent_join;
    let wait = options.wait_offered;
    [
        "Spawns an agent in a child session to work on the specified task.",
        if join {
            SUBAGENT_JOIN_RUNNING
        } else {
            SUBAGENT_CONTINUING_RUNNING
        },
        if wait {
            "Keep working on non-overlapping tasks, or call `wait` when you have nothing else to do. Do not sleep, poll, or proactively check on the child's progress."
        } else {
            "Keep working on non-overlapping tasks, or briefly tell the user what you launched and end your response. Do not sleep, poll, or proactively check on the child's progress."
        },
        "New child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.",
        "Pass the returned sessionID to continue that specific child conversation. A follow-up to a running child joins its current run.",
    ]
    .join("\n")
}

fn set(function: &mut Value, description: &str, schema: Value) {
    function["description"] = json!(description);
    function["parameters"] = schema;
}

fn set_schema(function: &mut Value, schema: Value) {
    function["parameters"] = schema;
}

fn has_persistent(function: &Value) -> bool {
    function
        .pointer("/parameters/properties/persistent")
        .is_some()
}

fn override_function(internal: &str, function: &mut Value, full: bool, options: &SurfaceOptions) {
    match internal {
        "ask_user_question" => set(function, QUESTION_DESCRIPTION, question_schema()),
        "apply_patch" => set(
            function,
            if full {
                PATCH_CODEMODE_DESCRIPTION
            } else {
                PATCH_DESCRIPTION
            },
            patch_schema(),
        ),
        "read" => set(
            function,
            if full {
                READ_CODEMODE_DESCRIPTION
            } else {
                READ_DESCRIPTION
            },
            read_schema(),
        ),
        "edit" => set(
            function,
            if full {
                EDIT_CODEMODE_DESCRIPTION
            } else {
                EDIT_DESCRIPTION
            },
            edit_schema(),
        ),
        "write" => set(
            function,
            if full {
                WRITE_CODEMODE_DESCRIPTION
            } else {
                WRITE_DESCRIPTION
            },
            write_schema(),
        ),
        "skill" => set(function, SKILL_DESCRIPTION, skill_schema()),
        "glob" => set(function, GLOB_DESCRIPTION, glob_schema()),
        "grep" => set(function, GREP_DESCRIPTION, grep_schema()),
        "webfetch" => set(function, WEBFETCH_DESCRIPTION, webfetch_schema()),
        "shell" => {
            // The description names the selected shell and OS; the spec
            // carries it already. Only the schema is projected here.
            let persistent = options.subagent_join || has_persistent(function);
            let schema = shell_schema(full, options, persistent);
            set_schema(function, schema);
        }
        "todowrite" => set(function, TODO_DESCRIPTION, todowrite_schema()),
        "opencode.list_mcp_resources" => set_schema(function, list_mcp_resources_schema()),
        "opencode.read_mcp_resource" => set_schema(function, read_mcp_resource_schema()),
        "opencode.list_mcp_events" => set_schema(function, list_mcp_events_schema()),
        "opencode.models" => set_schema(function, models_schema()),
        "opencode.session.rename" => set_schema(function, session_rename_schema()),
        "opencode.session.move" => set_schema(function, session_move_schema()),
        "opencode.session.search" => set_schema(function, session_search_schema()),
        "opencode.session.read" => set_schema(function, session_read_schema()),
        "opencode.session.create" => set_schema(function, session_create_schema()),
        "opencode.session.prompt" => set_schema(function, session_prompt_schema()),
        "opencode.session.interrupt" => set_schema(function, session_interrupt_schema()),
        "opencode.worktree_create" => set_schema(function, worktree_create_schema()),
        "opencode.worktree_list" => set_schema(function, worktree_list_schema()),
        "opencode.worktree_remove" => set_schema(function, worktree_remove_schema()),
        "artifact_create" => set_schema(function, artifact_create_schema()),
        "artifact_read" => set_schema(function, artifact_read_schema()),
        "artifact_update" => set_schema(function, artifact_update_schema()),
        "artifact_delete" => set_schema(function, artifact_delete_schema()),
        "generate_image" => set(function, IMAGE_DESCRIPTION, image_schema()),
        "generate_video" => set(function, VIDEO_DESCRIPTION, video_schema()),
        "cancel" => set_schema(function, cancel_schema()),
        "wait" => set_schema(function, wait_schema()),
        "subagent" | "spawn_agent" => {
            set(function, &subagent_description(options), subagent_schema())
        }
        _ => {}
    }
}

/// Project one internal direct function-tool spec onto the upstream model
/// surface.
pub fn project_spec(spec: &Value) -> Value {
    project_spec_with_options(spec, &SurfaceOptions::current())
}

pub fn project_spec_with_options(spec: &Value, options: &SurfaceOptions) -> Value {
    let mut out = spec.clone();
    let Some(function) = out.get_mut("function") else {
        return out;
    };
    let Some(raw) = function
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return out;
    };
    let internal = internal_name(&raw);
    function["name"] = json!(model_name(&internal));
    override_function(&internal, function, false, options);
    apply_subagent_catalog_override(&internal, function);
    out
}

/// Project one internal spec onto the upstream Code Mode program surface.
pub fn project_program_spec(spec: &Value, full: bool, options: &SurfaceOptions) -> Value {
    let mut out = spec.clone();
    let Some(function) = out.get_mut("function") else {
        return out;
    };
    let Some(raw) = function
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return out;
    };
    let internal = internal_name(&raw);
    function["name"] = json!(program_name(&internal));
    override_function(&internal, function, full, options);
    apply_subagent_catalog_override(&internal, function);
    out
}

/// Preserve the runtime `Available subagents:` hook appended by core onto
/// the upstream subagent description, dropping the internal marker before
/// the spec reaches a provider.
fn apply_subagent_catalog_override(internal: &str, function: &mut Value) {
    if !matches!(internal, "spawn_agent" | "subagent") {
        return;
    }
    if let Some(catalog) = function
        .get("x-stark-subagent-catalog")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let base = function["description"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        function["description"] = json!(format!("{base}{catalog}"));
    }
    if let Some(object) = function.as_object_mut() {
        object.remove("x-stark-subagent-catalog");
    }
}

/// Apply upstream `modelTools` visibility to a projected tool list. `None`
/// means the model is unknown (for example an inventory preview), where
/// upstream hides neither family.
pub fn apply_model_visibility(specs: Vec<Value>, model_id: Option<&str>) -> Vec<Value> {
    let Some(model_id) = model_id else {
        return specs;
    };
    let use_patch = uses_patch_model(model_id);
    specs
        .into_iter()
        .filter(|spec| {
            let name = spec
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if use_patch {
                !matches!(name, "edit" | "write")
            } else {
                name != "patch"
            }
        })
        .collect()
}

/// Project every spec and apply model-dependent visibility. `model_id` is
/// the provider's model id (not the user-facing alias).
pub fn project_specs(specs: &[Value], model_id: &str) -> Vec<Value> {
    let options = SurfaceOptions::current();
    let projected = specs
        .iter()
        .map(|spec| project_spec_with_options(spec, &options))
        .collect();
    apply_model_visibility(projected, Some(model_id))
}

pub fn project_program_specs(specs: &[Value], full: bool, options: &SurfaceOptions) -> Vec<Value> {
    specs
        .iter()
        .map(|spec| project_program_spec(spec, full, options))
        .collect()
}

/// Convert provider-facing model arguments back to Stark's internal keys.
pub fn args_to_internal(internal: &str, args: &Value) -> Value {
    let mut out = args.clone();
    let Some(object) = out.as_object_mut() else {
        return out;
    };
    match internal {
        "ask_user_question" => {
            if let Some(questions) = object.get_mut("questions").and_then(Value::as_array_mut) {
                for (index, question) in questions.iter_mut().enumerate() {
                    let Some(q) = question.as_object_mut() else {
                        continue;
                    };
                    q.entry("id".to_string())
                        .or_insert_with(|| json!(format!("q{index}")));
                    if let Some(multiple) = q.remove("multiple") {
                        q.entry("multi_select".to_string()).or_insert(multiple);
                    }
                }
            }
        }
        "apply_patch" => {
            if !object.contains_key("input")
                && let Some(patch_text) = object.remove("patchText")
            {
                object.insert("input".to_string(), patch_text);
            }
        }
        "read" => {
            if !object.contains_key("file_path")
                && let Some(path) = object.remove("path")
            {
                object.insert("file_path".to_string(), path);
            }
        }
        "edit" => {
            if !object.contains_key("file_path")
                && let Some(path) = object.remove("path")
            {
                object.insert("file_path".to_string(), path);
            }
            let renames = [
                ("oldString", "old_string"),
                ("newString", "new_string"),
                ("replaceAll", "replace_all"),
            ];
            for (from, to) in renames {
                if !object.contains_key(to)
                    && let Some(value) = object.remove(from)
                {
                    object.insert(to.to_string(), value);
                }
            }
        }
        "skill" => {
            if !object.contains_key("name")
                && let Some(id) = object.remove("id")
            {
                object.insert("name".to_string(), id);
            }
        }
        _ => {}
    }
    out
}

/// Internal name + arguments for a tool call arriving from the model.
pub fn internalize_call(model: &str, args: &Value) -> (String, Value) {
    let internal = internal_name(model);
    let args = if internal == "apply_patch" {
        match args {
            Value::String(text) => json!({"patchText": text}),
            other => other.clone(),
        }
    } else {
        args.clone()
    };
    let args = args_to_internal(&internal, &args);
    (internal, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> Value {
        json!({"type":"function","function":{"name":name,"description":"x","parameters":{"type":"object"}}})
    }

    #[test]
    fn effective_names_match_upstream_normalization() {
        assert_eq!(model_name("ask_user_question"), "question");
        assert_eq!(model_name("apply_patch"), "patch");
        assert_eq!(model_name("artifact_create"), "opencode_artifact_create");
        assert_eq!(
            model_name("opencode.session.rename"),
            "opencode_session_rename"
        );
        assert_eq!(model_name("opencode.models"), "opencode_models");
        assert_eq!(
            model_name("opencode.list_mcp_resources"),
            "opencode_list_mcp_resources"
        );
        assert_eq!(
            internal_name("opencode_session_rename"),
            "opencode.session.rename"
        );
        assert_eq!(internal_name("question"), "ask_user_question");
        assert_eq!(internal_name("patch"), "apply_patch");
        assert_eq!(program_name("artifact_create"), "opencode.artifact_create");
        assert_eq!(internal_name("opencode.artifact_create"), "artifact_create");
        assert_eq!(program_name("ask_user_question"), "question");
        assert_eq!(program_name("apply_patch"), "patch");
        assert_eq!(model_name("spawn_agent"), "subagent");
        assert_eq!(internal_name("subagent"), "spawn_agent");
    }

    #[test]
    fn subagent_projection_and_background_handle_match_upstream() {
        let projected = project_spec_with_options(
            &spec("spawn_agent"),
            &SurfaceOptions {
                wait_offered: true,
                subagent_join: false,
                codemode_shell_timeout: false,
            },
        );
        assert_eq!(projected["function"]["name"], json!("subagent"));
        assert_eq!(
            projected["function"]["parameters"]["required"],
            json!(["agent", "description", "prompt"])
        );
        assert_eq!(
            projected["function"]["description"],
            json!([
                "Spawns an agent in a child session to work on the specified task.",
                "Subagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message each time the child goes idle, including after later work.",
                "Keep working on non-overlapping tasks, or call `wait` when you have nothing else to do. Do not sleep, poll, or proactively check on the child's progress.",
                "New child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.",
                "Pass the returned sessionID to continue that specific child conversation. A follow-up to a running child joins its current run.",
            ]
            .join("\n"))
        );
        assert_eq!(
            subagent_background_result("del-child", true, false),
            [
                "The subagent is working in the background (sessionID: del-child). You will receive a <background-result kind=\"subagent\"> message when it goes idle, and again after each later round of work.",
                "DO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.",
                "Keep working on other tasks, or call `wait` when you have nothing else to do.",
                "To send it follow-ups or change its instructions while it runs, call subagent again with this sessionID.",
            ]
            .join("\n")
        );
        let joined = subagent_background_result("del-child", false, true);
        assert!(joined.contains("message when it goes idle."));
        assert!(!joined.contains("later round of work"));
        assert!(joined.contains("briefly tell the user what you launched and end your response."));
    }

    #[test]
    fn model_policy_matches_upstream_uses_patch() {
        assert!(uses_patch_model("gpt-5"));
        assert!(uses_patch_model("gpt-5-codex"));
        assert!(uses_patch_model("gpt-6.2-sol"));
        assert!(!uses_patch_model("gpt-4.1"));
        assert!(!uses_patch_model("gpt-oss-120b"));
        assert!(!uses_patch_model("deepseek-v4.1-flash"));
        assert!(!uses_patch_model("claude-sonnet-4"));
    }

    #[test]
    fn args_round_trip_upstream_shapes_to_internal_keys() {
        let (name, args) = internalize_call(
            "patch",
            &json!({"patchText": "*** Begin Patch\n*** End Patch"}),
        );
        assert_eq!(name, "apply_patch");
        assert_eq!(args["input"], "*** Begin Patch\n*** End Patch");

        let (name, args) = internalize_call("patch", &json!("*** Begin Patch\n*** End Patch"));
        assert_eq!(name, "apply_patch");
        assert_eq!(args["input"], "*** Begin Patch\n*** End Patch");

        let (name, args) = internalize_call(
            "edit",
            &json!({"path": "a.rs", "oldString": "a", "newString": "b", "replaceAll": true}),
        );
        assert_eq!(name, "edit");
        assert_eq!(
            args,
            json!({"file_path": "a.rs", "old_string": "a", "new_string": "b", "replace_all": true})
        );

        let (name, args) = internalize_call(
            "question",
            &json!({"questions": [{"question": "Q?", "header": "H", "options": [{"label": "A", "description": "d"}], "multiple": true}]}),
        );
        assert_eq!(name, "ask_user_question");
        assert_eq!(args["questions"][0]["id"], "q0");
        assert_eq!(args["questions"][0]["multi_select"], true);
        assert!(args["questions"][0].get("multiple").is_none());

        let (name, args) = internalize_call("opencode.artifact_create", &json!({"title": "T"}));
        assert_eq!(name, "artifact_create");
        assert_eq!(args["title"], "T");
    }

    #[test]
    fn projection_applies_upstream_names_schemas_and_visibility() {
        let specs = vec![
            spec("apply_patch"),
            spec("edit"),
            spec("write"),
            spec("read"),
            spec("skill"),
            spec("ask_user_question"),
            spec("opencode.session.rename"),
        ];
        let deepseek = project_specs(&specs, "deepseek-v4.1-flash");
        let names: Vec<&str> = deepseek
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "edit",
                "write",
                "read",
                "skill",
                "question",
                "opencode_session_rename"
            ]
        );
        let edit = &deepseek[0]["function"];
        assert_eq!(edit["description"], EDIT_DESCRIPTION);
        assert_eq!(
            edit["parameters"]["required"],
            json!(["path", "oldString", "newString"])
        );
        let gpt = project_specs(&specs, "gpt-5-codex");
        let names: Vec<&str> = gpt
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"patch"));
        assert!(!names.contains(&"edit"));
        assert!(!names.contains(&"write"));
        let patch = &gpt[0]["function"];
        assert_eq!(patch["description"], PATCH_DESCRIPTION);
        assert_eq!(patch["parameters"]["required"], json!(["patchText"]));
    }

    #[test]
    fn program_projection_uses_namespace_paths_and_codemode_overrides() {
        let specs = vec![
            spec("ask_user_question"),
            spec("apply_patch"),
            spec("artifact_create"),
            spec("read"),
            spec("edit"),
            spec("write"),
            spec("shell"),
        ];
        let full = project_program_specs(&specs, true, &SurfaceOptions::default());
        let names: Vec<&str> = full
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "question",
                "patch",
                "opencode.artifact_create",
                "read",
                "edit",
                "write",
                "shell"
            ]
        );
        assert_eq!(full[0]["function"]["parameters"], question_schema());
        assert_eq!(
            full[1]["function"]["description"],
            PATCH_CODEMODE_DESCRIPTION
        );
        assert_eq!(
            full[2]["function"]["parameters"]["required"],
            json!(["title"])
        );
        assert_eq!(
            full[3]["function"]["description"],
            READ_CODEMODE_DESCRIPTION
        );
        assert_eq!(
            full[4]["function"]["description"],
            EDIT_CODEMODE_DESCRIPTION
        );
        assert_eq!(
            full[5]["function"]["description"],
            WRITE_CODEMODE_DESCRIPTION
        );
        assert!(
            full[6]["function"]["parameters"]["properties"]
                .get("background")
                .is_none()
        );
        assert!(
            full[6]["function"]["parameters"]["properties"]
                .get("timeout")
                .is_none()
        );
    }

    #[test]
    fn shell_schema_reflects_wait_and_persistent_flags() {
        let options = SurfaceOptions {
            wait_offered: true,
            subagent_join: true,
            codemode_shell_timeout: false,
        };
        let projected = project_spec_with_options(&spec("shell"), &options);
        let properties = &projected["function"]["parameters"]["properties"];
        assert_eq!(
            properties["background"]["description"],
            SHELL_BACKGROUND_WAIT
        );
        assert_eq!(properties["timeout"]["description"], SHELL_TIMEOUT);
        assert_eq!(
            properties["persistent"]["description"],
            SHELL_PERSISTENT_MARKER
        );
        let plain = project_spec_with_options(&spec("shell"), &SurfaceOptions::default());
        assert_eq!(
            plain["function"]["parameters"]["properties"]["background"]["description"],
            SHELL_BACKGROUND
        );
        assert!(
            plain["function"]["parameters"]["properties"]
                .get("persistent")
                .is_none()
        );
    }

    #[test]
    fn projected_surface_matches_upstream_tool_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../specs/upstream-tool-surface.json"))
                .expect("upstream tool fixture");
        for (internal, expected) in fixture["effective_names"]
            .as_object()
            .expect("effective names")
        {
            assert_eq!(
                model_name(internal),
                expected.as_str().unwrap(),
                "effective name for {internal}"
            );
            assert_eq!(internal_name(expected.as_str().unwrap()), *internal);
        }

        // Every schema row in the fixture projects from its internal tool
        // spec to the exact required keys and property names.
        let schemas_required = fixture["schema_required"]
            .as_object()
            .expect("schema required");
        let schemas_properties = fixture["schema_properties"]
            .as_object()
            .expect("schema properties");
        assert_eq!(
            schemas_required
                .keys()
                .collect::<std::collections::BTreeSet<_>>(),
            schemas_properties
                .keys()
                .collect::<std::collections::BTreeSet<_>>()
        );
        for (model, expected_properties) in schemas_properties {
            let internal = internal_name(model);
            let projected = project_spec_with_options(&spec(&internal), &SurfaceOptions::default());
            assert_eq!(
                projected["function"]["name"],
                json!(model),
                "projected name for {model}"
            );
            let required: Vec<&str> = projected["function"]["parameters"]
                .get("required")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let expected_required: Vec<&str> = schemas_required[model]
                .as_array()
                .expect("required array")
                .iter()
                .map(|value| value.as_str().unwrap())
                .collect();
            assert_eq!(required, expected_required, "{model} required keys");
            let mut actual: Vec<&str> = projected["function"]["parameters"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            actual.sort_unstable();
            let mut expected: Vec<&str> = expected_properties
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            expected.sort_unstable();
            assert_eq!(actual, expected, "{model} property names");
            assert_eq!(
                projected["function"]["parameters"]["additionalProperties"],
                json!(false),
                "{model} additionalProperties"
            );
        }

        let specs = vec![spec("apply_patch"), spec("edit"), spec("write")];
        for (model, expected) in fixture["visibility"].as_object().unwrap() {
            let names: Vec<String> = project_specs(&specs, model)
                .iter()
                .filter_map(|s| s["function"]["name"].as_str().map(str::to_string))
                .collect();
            assert_eq!(
                names.contains(&"patch".to_string()),
                expected["visible_patch"].as_bool().unwrap(),
                "patch visibility for {model}"
            );
            for hidden in expected["hidden"].as_array().unwrap() {
                let hidden = hidden.as_str().unwrap();
                assert!(
                    !names.iter().any(|name| name == hidden),
                    "{model} must hide {hidden}"
                );
            }
        }
    }
}
