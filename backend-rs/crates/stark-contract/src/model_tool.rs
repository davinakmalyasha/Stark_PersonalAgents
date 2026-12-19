//! Model-facing projection of Stark's internal tool contract onto upstream
//! OpenCode's effective tool names, schemas, and model-dependent visibility.
//!
//! Upstream `tool/runtime.ts::effectiveName` flattens namespaces with
//! underscores (`opencode.session` + `rename` => `opencode_session_rename`)
//! and plugin `editor.add({ namespace })` prefixes artifact tools with
//! `opencode_`. The Stark engine keeps its historical internal keys; this
//! module is the single translation boundary between the engine and the
//! model. All strings here are copied from the pinned upstream tool plugins.

use serde_json::{Value, json};

const QUESTION_DESCRIPTION: &str = "Use this tool when you genuinely need a decision or clarification from the user, whether before starting, while working, or at the end of a turn. This allows you to:\n1. Gather user preferences or requirements\n2. Clarify ambiguous instructions\n3. Get decisions on implementation or plan choices\n4. Offer choices to the user about what direction or next step to take.\n\nUsage notes:\n- Only ask when the answer cannot be resolved from the codebase or context\n- A \"Type your own answer\" option is added automatically; don't include a separate option for free form answers\n- Set `multiple: true` to allow selecting more than one option\n- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label";

const READ_DESCRIPTION: &str = "Read the contents of a file or directory. Supports text files, images, and PDFs. Each text line is prefixed by its 1-based line number as <line>: <content>. The prefix is for reference and is not part of the file content. Directory entries are returned one per line. Use offset and limit to read large files or directories in sections. Prefer one larger read over many small slices, and use grep to find specific content in large files.";

const EDIT_DESCRIPTION: &str = "Edit the contents of a file by finding and replacing exact text. When editing text from Read output, preserve the exact indentation (tabs or spaces) and omit the line-number prefix, such as `1: `. Never include the prefix in oldString or newString. Write line breaks as \\n; the file's existing CRLF or LF line endings are matched and preserved. To change line endings themselves, make oldString and newString differ only in \\r; that edit applies to the exact bytes. If there is no exact match, the edit retries while ignoring typographic quote, dash, and space variants, then trailing whitespace on each line. The edit fails if oldString is not found. By default, oldString must identify a UNIQUE location. Multiple matches FAIL unless replaceAll is true. Add more surrounding context to disambiguate, or set replaceAll to true to replace every occurrence. Use replaceAll when the change should apply to every occurrence, such as renaming a variable.";

const SKILL_DESCRIPTION: &str = "Load a specialized skill's instructions and resources into the current conversation when the task at hand matches its description.\n\nThe skill ID must match an available skill or a skill explicitly referenced by the user.";

const PATCH_TEXT_DESCRIPTION: &str =
    "The full patch text describing add, update, and delete operations";

const PATCH_DESCRIPTION: &str = include_str!("upstream_patch.txt");

/// Historical internal names whose upstream effective name differs.
const NAME_PAIRS: &[(&str, &str)] = &[
    ("ask_user_question", "question"),
    ("apply_patch", "patch"),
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

/// Reverse of [`model_name`] for names that Stark implements under a legacy
/// internal key. Unknown names pass through (plugin/custom tools).
pub fn internal_name(model: &str) -> String {
    if let Some((internal, _)) = NAME_PAIRS.iter().find(|(_, outer)| *outer == model) {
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
                "description": "Questions to ask",
                "items": {
                    "type": "object",
                    "properties": {
                        "question": {"type": "string", "description": "Complete question"},
                        "header": {"type": "string", "description": "Very short label (max 30 chars)"},
                        "options": {
                            "type": "array",
                            "description": "Available choices",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": {"type": "string", "description": "Display text (1-5 words, concise)"},
                                    "description": {"type": "string", "description": "Explanation of choice"}
                                },
                                "required": ["label", "description"],
                                "additionalProperties": false
                            }
                        },
                        "multiple": {"type": "boolean", "description": "Allow selecting multiple choices"}
                    },
                    "required": ["question", "header", "options"],
                    "additionalProperties": false
                }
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
            "limit": {"type": "integer", "description": "The maximum number of lines or directory entries to read (defaults to and capped at 2000)"}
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

fn override_function(internal: &str, function: &mut Value) {
    match internal {
        "ask_user_question" => {
            function["description"] = json!(QUESTION_DESCRIPTION);
            function["parameters"] = question_schema();
        }
        "apply_patch" => {
            function["description"] = json!(PATCH_DESCRIPTION);
            function["parameters"] = patch_schema();
        }
        "read" => {
            function["description"] = json!(READ_DESCRIPTION);
            function["parameters"] = read_schema();
        }
        "edit" => {
            function["description"] = json!(EDIT_DESCRIPTION);
            function["parameters"] = edit_schema();
        }
        "skill" => {
            function["description"] = json!(SKILL_DESCRIPTION);
            function["parameters"] = skill_schema();
        }
        _ => {}
    }
}

/// Project one internal function-tool spec onto the upstream model surface.
pub fn project_spec(spec: &Value) -> Value {
    let mut out = spec.clone();
    let Some(function) = out.get_mut("function") else {
        return out;
    };
    let Some(internal) = function
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return out;
    };
    function["name"] = json!(model_name(&internal));
    override_function(&internal, function);
    out
}

/// Upstream `tool/model-policy.ts::usesPatch`: GPT-5+ (excluding `oss` and
/// `gpt-4*`) edits with `patch`; every other model edits with `edit`/`write`.
pub fn uses_patch_model(model_id: &str) -> bool {
    let id = model_id.to_lowercase();
    (id.contains("gpt-") || id.contains("gpt_")) && !id.contains("oss") && !id.contains("gpt-4")
}

/// Project every spec and apply model-dependent visibility. `model_id` is
/// the provider's model id (not the user-facing alias).
pub fn project_specs(specs: &[Value], model_id: &str) -> Vec<Value> {
    let use_patch = uses_patch_model(model_id);
    specs
        .iter()
        .map(project_spec)
        .filter(|spec| {
            let name = spec
                .get("function")
                .and_then(|f| f.get("name"))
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
    let args = args_to_internal(&internal, args);
    (internal, args)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }

    #[test]
    fn projection_applies_upstream_names_schemas_and_visibility() {
        let specs = vec![
            json!({"type":"function","function":{"name":"apply_patch","description":"old","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"edit","description":"old","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"write","description":"old","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"read","description":"old","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"skill","description":"old","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"ask_user_question","description":"old","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"opencode.session.rename","description":"old","parameters":{"type":"object"}}}),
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

        // Build one spec per schema row, project it, and compare required
        // keys and the exact property names from the upstream fixture.
        for (internal, model) in [("ask_user_question", "question"), ("apply_patch", "patch")] {
            let spec = json!({"type":"function","function":{"name":internal,"description":"x","parameters":{"type":"object"}}});
            let projected = project_spec(&spec);
            assert_eq!(projected["function"]["name"], model);
            let required = fixture["schema_required"][model].as_array().unwrap();
            for field in required {
                let field = field.as_str().unwrap();
                assert!(
                    projected["function"]["parameters"]["required"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|value| value == field),
                    "{model} requires {field}"
                );
            }
            let mut actual: Vec<&str> = projected["function"]["parameters"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            actual.sort_unstable();
            let mut expected: Vec<&str> = fixture["schema_properties"][model]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            expected.sort_unstable();
            assert_eq!(actual, expected, "{model} property names");
        }
        for (internal, model) in [("read", "read"), ("edit", "edit"), ("skill", "skill")] {
            let spec = json!({"type":"function","function":{"name":internal,"description":"x","parameters":{"type":"object"}}});
            let projected = project_spec(&spec);
            assert_eq!(projected["function"]["name"], model);
            let mut actual: Vec<&str> = projected["function"]["parameters"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            actual.sort_unstable();
            let mut expected: Vec<&str> = fixture["schema_properties"][model]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            expected.sort_unstable();
            assert_eq!(actual, expected, "{model} property names");
        }

        let specs = vec![
            json!({"type":"function","function":{"name":"apply_patch","description":"x","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"edit","description":"x","parameters":{"type":"object"}}}),
            json!({"type":"function","function":{"name":"write","description":"x","parameters":{"type":"object"}}}),
        ];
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
