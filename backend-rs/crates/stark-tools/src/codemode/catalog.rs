//! Code Mode catalog: OpenCode v2 `packages/core/src/codemode/catalog.ts`,
//! ported to Rust.
//!
//! The block catalog is the exact text the model was shown, so a later
//! catalog update is a diff of two stored values (`header` + `blocks`).
//! Selection, namespace folding, listing text, the `other` budget and the
//! legacy summary decoder are byte-matched to OpenCode.
//!
//! MIT attribution: algorithm and prompt © OpenCode authors (MIT).

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::schema;

/// One tool as the runner reports it: dotted program path, description,
/// signature and whether it is pinned in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogItem {
    pub path: String,
    pub description: String,
    pub signature: String,
    pub pinned: bool,
    /// Description of the tool's first-segment namespace (upstream inventory
    /// `Namespace.description`, e.g. an MCP server's instructions). `None`
    /// renders no `// …` suffix on the namespace line.
    pub namespace_description: Option<String>,
}

/// Stored catalog block (`CodeModeCatalog.Block`). Serialized with the
/// Effect tagged-struct `_tag` key, matching stored/inspected values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum Block {
    #[serde(rename = "tool")]
    Tool { path: Vec<String>, text: String },
    #[serde(rename = "namespace")]
    Namespace { path: Vec<String>, text: String },
    #[serde(rename = "unlisted")]
    Unlisted { path: Vec<String>, text: String },
    #[serde(rename = "other")]
    Other { text: String },
    #[serde(rename = "more")]
    More { text: String },
}

impl Block {
    pub fn text(&self) -> &str {
        match self {
            Block::Tool { text, .. }
            | Block::Namespace { text, .. }
            | Block::Unlisted { text, .. }
            | Block::Other { text }
            | Block::More { text } => text,
        }
    }

    pub fn tag(&self) -> &'static str {
        match self {
            Block::Tool { .. } => "tool",
            Block::Namespace { .. } => "namespace",
            Block::Unlisted { .. } => "unlisted",
            Block::Other { .. } => "other",
            Block::More { .. } => "more",
        }
    }

    pub fn path(&self) -> &[String] {
        match self {
            Block::Tool { path, .. }
            | Block::Namespace { path, .. }
            | Block::Unlisted { path, .. } => path,
            Block::Other { .. } | Block::More { .. } => &[],
        }
    }

    /// Identifies a block across catalogs: an update replaces or retracts
    /// blocks by key. A top-level tool has one key whether listed with its
    /// signature or without.
    pub fn key(&self) -> String {
        match self {
            Block::Other { .. } => "other".to_string(),
            Block::More { .. } => "more".to_string(),
            Block::Unlisted { path, .. } | Block::Tool { path, .. } => {
                format!("tool:{}", path.join("."))
            }
            Block::Namespace { path, .. } => format!("namespace:{}", path.join(".")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub header: String,
    pub blocks: Vec<Block>,
}

const CHARACTERS_PER_TOKEN: usize = 4;
const OTHER_BUDGET: usize = 2_000;

/// Exact `search` signature from `@opencode/codemode` (`searchSignature`).
pub const SEARCH_SIGNATURE: &str = "search(query: string | {\n  query?: string,\n  namespace?: string,\n  /** @integer @exclusiveMinimum 0 */\n  limit?: number,\n  /** @integer @minimum 0 */\n  offset?: number,\n}): {\n  items: Array<{\n      path: string,\n      description: string,\n      signature: string,\n    }>,\n  /** @integer @minimum 0 */\n  remaining: number,\n  next: {\n      /** @integer @minimum 0 */\n      offset: number,\n    } | null,\n}";

/// OpenCode `Token.estimate`: `Math.round(length / 4)` over UTF-16 units.
pub fn cost(text: &str) -> usize {
    let units = text.encode_utf16().count();
    (units + CHARACTERS_PER_TOKEN / 2) / CHARACTERS_PER_TOKEN
}

/// OpenCode compares strings with JavaScript `<`, which orders UTF-16 code
/// units. For BMP text this equals code-point order; astral characters sort
/// before high BMP characters in JS, unlike Rust's UTF-8 byte order.
pub fn js_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

pub fn header() -> &'static str {
    static HEADER: OnceLock<String> = OnceLock::new();
    HEADER.get_or_init(|| {
        format!(
            "# Code Mode\n\nThe tools and namespaces below, and `search`, cannot be called directly: they only work as JavaScript inside `execute`. Every other tool you have is a normal tool call: call it directly, never inside `execute`.\n\nTools with signatures below are ready to call on `tools` with `await`. For any other tool (standalone tools without signatures, or tools in a namespace) call `search(...)` first and use the exact `path` and `signature` it returns, for example `await tools.github.get_issue({{ ... }})`. Search before saying you can't do something. Never guess names or arguments.\n\n- {SEARCH_SIGNATURE}"
        )
    })
}

#[derive(Clone, Debug)]
struct InvTool {
    name: String,
    description: String,
    signature: String,
    pinned: bool,
    order: usize,
}

#[derive(Clone, Debug)]
struct InvNamespace {
    name: String,
    description: Option<String>,
    tools: Vec<InvEntry>,
}

#[derive(Clone, Debug)]
enum InvEntry {
    Tool(InvTool),
    Namespace(InvNamespace),
}

impl InvEntry {
    fn name(&self) -> &str {
        match self {
            InvEntry::Tool(tool) => &tool.name,
            InvEntry::Namespace(namespace) => &namespace.name,
        }
    }
}

#[derive(Clone, Debug)]
struct InvInventory {
    tools: Vec<InvEntry>,
}

fn insert_tool(
    entries: &mut Vec<InvEntry>,
    namespace_segments: &[&str],
    tool: InvTool,
    top_description: Option<&str>,
) {
    if namespace_segments.is_empty() {
        if let Some(existing) = entries.iter_mut().find(|entry| match entry {
            InvEntry::Tool(existing) => existing.name == tool.name,
            _ => false,
        }) {
            *existing = InvEntry::Tool(tool);
        } else {
            entries.push(InvEntry::Tool(tool));
        }
        return;
    }
    let segment = namespace_segments[0];
    let exists = entries
        .iter()
        .any(|entry| matches!(entry, InvEntry::Namespace(namespace) if namespace.name == segment));
    if !exists {
        entries.push(InvEntry::Namespace(InvNamespace {
            name: segment.to_string(),
            description: None,
            tools: Vec::new(),
        }));
    }
    let namespace = entries
        .iter_mut()
        .find_map(|entry| match entry {
            InvEntry::Namespace(namespace) if namespace.name == segment => Some(namespace),
            _ => None,
        })
        .expect("namespace");
    if namespace.description.is_none()
        && let Some(description) = top_description
        && !description.trim().is_empty()
    {
        namespace.description = Some(description.to_string());
    }
    insert_tool(&mut namespace.tools, &namespace_segments[1..], tool, None);
}

/// Converts Stark's flat tool inventory into upstream's nested
/// `CodeModeCatalog.Inventory` tree. Path segments before the last name the
/// namespace chain; `namespace_description` attaches to the first-segment
/// namespace it describes.
fn inventory_from_items(items: &[CatalogItem]) -> InvInventory {
    let mut root: Vec<InvEntry> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let segments: Vec<&str> = item.path.split('.').collect();
        let tool = InvTool {
            name: segments.last().copied().unwrap_or(&item.path).to_string(),
            description: item.description.clone(),
            signature: item.signature.clone(),
            pinned: item.pinned,
            order: index,
        };
        if segments.len() <= 1 {
            insert_tool(&mut root, &[], tool, None);
        } else {
            insert_tool(
                &mut root,
                &segments[..segments.len() - 1],
                tool,
                item.namespace_description.as_deref(),
            );
        }
    }
    InvInventory { tools: root }
}

enum BlockTag {
    Tool,
    Namespace,
}

fn listing(
    tag: BlockTag,
    path: &[String],
    head: &str,
    description: Option<&str>,
    suffix: &str,
) -> Block {
    let description = description.unwrap_or("");
    let trimmed = description.trim();
    let mut lines = trimmed.split('\n');
    let first = lines.next().unwrap_or("").trim_end();
    let mut text = if first.is_empty() {
        format!("- {head}{suffix}")
    } else {
        format!("- {head} // {first}{suffix}")
    };
    for line in lines {
        let formatted = format!("  // {line}").trim_end().to_string();
        text.push('\n');
        text.push_str(&formatted);
    }
    let text = if path.len() == 1 {
        text
    } else {
        text.split('\n')
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let path = path.to_vec();
    match tag {
        BlockTag::Tool => Block::Tool { path, text },
        BlockTag::Namespace => Block::Namespace { path, text },
    }
}

fn described(namespace: &InvNamespace) -> bool {
    namespace
        .description
        .as_deref()
        .is_some_and(|description| !description.trim().is_empty())
}

fn has_tools(namespace: &InvNamespace) -> bool {
    namespace.tools.iter().any(|entry| match entry {
        InvEntry::Tool(_) => true,
        InvEntry::Namespace(child) => has_tools(child),
    })
}

fn folded(namespace: &InvNamespace) -> Vec<&InvTool> {
    let mut tools = Vec::new();
    for entry in &namespace.tools {
        match entry {
            InvEntry::Tool(tool) => tools.push(tool),
            InvEntry::Namespace(child) => {
                if !described(child) {
                    tools.extend(folded(child));
                }
            }
        }
    }
    tools
}

fn more(tools: &[&InvTool]) -> &'static str {
    if tools.iter().any(|tool| tool.pinned) && tools.iter().any(|tool| !tool.pinned) {
        " (more: search)"
    } else {
        ""
    }
}

fn namespace_blocks(namespace: &InvNamespace, parent: &[String], out: &mut Vec<Block>) {
    if !has_tools(namespace) {
        return;
    }
    let mut path = parent.to_vec();
    path.push(namespace.name.clone());
    if parent.is_empty() || described(namespace) {
        let folded_tools = folded(namespace);
        let suffix = more(&folded_tools);
        let head = path.join(".");
        out.push(listing(
            BlockTag::Namespace,
            &path,
            &head,
            namespace.description.as_deref(),
            suffix,
        ));
    }
    let mut entries: Vec<&InvEntry> = namespace.tools.iter().collect();
    entries.sort_by(|left, right| js_cmp(left.name(), right.name()));
    for entry in entries {
        match entry {
            InvEntry::Namespace(child) => namespace_blocks(child, &path, out),
            InvEntry::Tool(tool) if tool.pinned => {
                let mut tool_path = path.clone();
                tool_path.push(tool.name.clone());
                out.push(listing(
                    BlockTag::Tool,
                    &tool_path,
                    &tool.signature,
                    Some(&tool.description),
                    "",
                ));
            }
            InvEntry::Tool(_) => {}
        }
    }
}

/// OpenCode `sentenceOf`: the first line's leading sentence (up to `.`, `!`
/// or `?` followed by whitespace or end).
fn sentence_of(description: &str) -> String {
    let trimmed = description.trim();
    let first_line = trimmed.split('\n').next().unwrap_or("").trim();
    for (index, ch) in first_line.char_indices() {
        if matches!(ch, '.' | '!' | '?') {
            let end = index + ch.len_utf8();
            let rest = &first_line[end..];
            if rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace) {
                return first_line[..end].to_string();
            }
        }
    }
    first_line.to_string()
}

fn other(entries: &[(String, String)]) -> Vec<Block> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut shown: Vec<(String, String)> = Vec::new();
    let mut total = 0usize;
    for (name, description) in entries {
        let sentence = sentence_of(description);
        let text = if sentence.is_empty() {
            format!("- {}", schema::tool_expression(name))
        } else {
            format!("- {} // {sentence}", schema::tool_expression(name))
        };
        total += cost(&text);
        if total > OTHER_BUDGET {
            break;
        }
        shown.push((name.clone(), text));
    }
    let all_shown = shown.len() == entries.len();
    shown.sort_by(|left, right| js_cmp(&left.0, &right.0));
    let mut blocks = vec![Block::Other {
        text: "Other tools (look up the signature with `search(...)` before calling):".to_string(),
    }];
    blocks.extend(shown.into_iter().map(|(name, text)| Block::Unlisted {
        path: vec![name],
        text,
    }));
    if !all_shown {
        blocks.push(Block::More {
            text: "More tools aren't listed here: find them with `search(...)`.".to_string(),
        });
    }
    blocks
}

/// Port of `CodeModeCatalog.build`: pinned top-level tools first, then the
/// other-tools budget, then namespaces with their pinned tools.
pub fn build(items: &[CatalogItem]) -> Catalog {
    let inventory = inventory_from_items(items);
    let mut blocks: Vec<Block> = Vec::new();
    let mut entries: Vec<&InvEntry> = inventory.tools.iter().collect();
    entries.sort_by(|left, right| js_cmp(left.name(), right.name()));
    let tools: Vec<&InvTool> = entries
        .iter()
        .filter_map(|entry| match entry {
            InvEntry::Tool(tool) => Some(tool),
            InvEntry::Namespace(_) => None,
        })
        .collect();
    for tool in &tools {
        if tool.pinned {
            blocks.push(listing(
                BlockTag::Tool,
                std::slice::from_ref(&tool.name),
                &tool.signature,
                Some(&tool.description),
                "",
            ));
        }
    }
    let mut unpinned: Vec<&InvTool> = tools.iter().copied().filter(|tool| !tool.pinned).collect();
    unpinned.sort_by_key(|tool| tool.order);
    let other_entries: Vec<(String, String)> = unpinned
        .iter()
        .map(|tool| (tool.name.clone(), tool.description.clone()))
        .collect();
    blocks.extend(other(&other_entries));
    for entry in entries {
        if let InvEntry::Namespace(namespace) = entry {
            namespace_blocks(namespace, &[], &mut blocks);
        }
    }
    Catalog {
        header: header().to_string(),
        blocks,
    }
}

// ---------------------------------------------------------------------------
// Legacy stored catalogs (pre-block `Summary` shape)

#[derive(Deserialize)]
struct LegacyEntry {
    path: String,
    line: String,
}

#[derive(Deserialize)]
struct LegacyNamespace {
    name: String,
    description: Option<String>,
    tools: Vec<String>,
    entries: Vec<LegacyEntry>,
}

#[derive(Deserialize)]
struct LegacyCatalog {
    total: usize,
    namespaces: Vec<LegacyNamespace>,
}

fn legacy_single(namespace: &LegacyNamespace) -> bool {
    namespace.tools.len() == 1 && namespace.tools[0] == namespace.name
}

fn legacy_tool_line(line: &str) -> String {
    line.split('\n')
        .map(|line| {
            if line.starts_with("  -") || line.starts_with("    //") {
                &line[2..]
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn legacy_namespace_entry_line(line: &str) -> String {
    let mut lines = line.split('\n');
    let first = lines.next().unwrap_or("").to_string();
    let rest = lines
        .map(|line| {
            if line.starts_with("    //") {
                line.to_string()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>();
    if rest.is_empty() {
        first
    } else {
        format!("{first}\n{}", rest.join("\n"))
    }
}

fn from_legacy(legacy: LegacyCatalog) -> Catalog {
    if legacy.total == 0 {
        return Catalog {
            header: header().to_string(),
            blocks: Vec::new(),
        };
    }
    let mut blocks: Vec<Block> = Vec::new();
    for namespace in legacy.namespaces.iter().filter(|ns| legacy_single(ns)) {
        for entry in &namespace.entries {
            blocks.push(Block::Tool {
                path: vec![entry.path.clone()],
                text: legacy_tool_line(&entry.line),
            });
        }
    }
    let other_entries: Vec<(String, String)> = legacy
        .namespaces
        .iter()
        .filter(|ns| legacy_single(ns) && ns.entries.is_empty())
        .map(|ns| (ns.name.clone(), ns.description.clone().unwrap_or_default()))
        .collect();
    blocks.extend(other(&other_entries));
    for namespace in legacy.namespaces.iter().filter(|ns| !legacy_single(ns)) {
        let any_pinned = namespace
            .tools
            .iter()
            .any(|tool| namespace.entries.iter().any(|entry| &entry.path == tool));
        let any_unpinned = namespace
            .tools
            .iter()
            .any(|tool| !namespace.entries.iter().any(|entry| &entry.path == tool));
        let suffix = if any_pinned && any_unpinned {
            " (more: search)"
        } else {
            ""
        };
        blocks.push(listing(
            BlockTag::Namespace,
            std::slice::from_ref(&namespace.name),
            &namespace.name,
            namespace.description.as_deref(),
            suffix,
        ));
        for entry in &namespace.entries {
            blocks.push(Block::Tool {
                path: entry.path.split('.').map(str::to_string).collect(),
                text: legacy_namespace_entry_line(&entry.line),
            });
        }
    }
    Catalog {
        header: header().to_string(),
        blocks,
    }
}

/// Decodes a stored instruction value: a current Catalog or a legacy
/// summary catalog converted through `fromLegacy`.
pub fn decode_value(value: &Value) -> Option<Catalog> {
    if let Ok(catalog) = serde_json::from_value::<Catalog>(value.clone()) {
        return Some(catalog);
    }
    serde_json::from_value::<LegacyCatalog>(value.clone())
        .ok()
        .map(from_legacy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, description: &str, signature: &str, pinned: bool) -> CatalogItem {
        CatalogItem {
            path: path.to_string(),
            description: description.to_string(),
            signature: signature.to_string(),
            pinned,
            namespace_description: None,
        }
    }

    #[test]
    fn top_level_tools_pinned_other_and_namespaces() {
        let items = vec![
            item(
                "read",
                "Read a file.\nSecond line.\nThird line.",
                "tools.read({\n  file_path: string,\n}): Promise<string | null>",
                true,
            ),
            item(
                "search",
                "Search ünïcode ✨ and a very long first line.",
                "tools.search({ query: string }): Promise<string | null>",
                false,
            ),
            item(
                "github.create_issue",
                "Create an issue.",
                "tools.github.create_issue({\n  title: string,\n}): Promise<string | null>",
                false,
            ),
            item(
                "github.get_issue",
                "Get an issue.",
                "tools.github.get_issue({\n  id: number,\n}): Promise<string | null>",
                false,
            ),
        ];
        let mut items = items;
        for entry in &mut items {
            if entry.path.starts_with("github.") {
                entry.namespace_description = Some("GitHub issues.".to_string());
            }
        }
        let catalog = build(&items);
        let text = super::super::instructions::render(&catalog);
        let fixture = include_str!("testdata/opencode_catalog.txt").replace("\r\n", "\n");
        assert_eq!(text, fixture.trim_end_matches('\n'));
        assert!(text.starts_with("# Code Mode\n\nThe tools and namespaces below"));
        assert!(text.contains("## Tools\n\n- tools.read({"), "{text}");
        assert!(
            text.contains("Other tools (look up the signature with `search(...)` before calling):"),
            "{text}"
        );
        assert!(
            text.contains("- tools.search // Search ünïcode ✨"),
            "{text}"
        );
        assert!(
            text.contains("## Namespaces\n\nA namespace is not a tool. Call `search({ namespace })` to find its tools.\n- github // GitHub issues."),
            "{text}"
        );
        assert!(
            !text.contains("tools.github.create_issue"),
            "unpinned namespace tools are not listed: {text}"
        );
    }

    #[test]
    fn pinned_namespace_tool_and_more_marker() {
        let items = vec![
            item(
                "github.get_issue",
                "Get an issue.\nSecond line.",
                "tools.github.get_issue({ id: number }): Promise<string | null>",
                true,
            ),
            item(
                "github.create_issue",
                "Create an issue.",
                "tools.github.create_issue({}): Promise<string | null>",
                false,
            ),
        ];
        let catalog = build(&items);
        let namespace = catalog
            .blocks
            .iter()
            .find(|block| matches!(block, Block::Namespace { .. }))
            .expect("namespace block");
        assert_eq!(namespace.path(), ["github"]);
        assert_eq!(namespace.text(), "- github (more: search)");
        let tool = catalog
            .blocks
            .iter()
            .find(|block| matches!(block, Block::Tool { .. }))
            .expect("pinned tool");
        assert_eq!(tool.path(), ["github", "get_issue"]);
        assert_eq!(
            tool.text(),
            "  - tools.github.get_issue({ id: number }): Promise<string | null> // Get an issue.\n    // Second line."
        );
    }

    #[test]
    fn budget_marks_more_without_counting() {
        let mut items = Vec::new();
        for index in 0..120 {
            items.push(item(
                &format!("tool_{index:02}"),
                "A long description sentence that spends the budget quickly.",
                "tools.tool(): Promise<string | null>",
                false,
            ));
        }
        let catalog = build(&items);
        assert!(
            catalog
                .blocks
                .iter()
                .any(|block| matches!(block, Block::Other { .. }))
        );
        assert!(
            catalog
                .blocks
                .iter()
                .any(|block| matches!(block, Block::More { .. }))
        );
        let shown = catalog
            .blocks
            .iter()
            .filter(|block| matches!(block, Block::Unlisted { .. }))
            .count();
        assert!(shown < items.len());
    }

    #[test]
    fn js_cost_uses_utf16_code_units_and_rounds() {
        assert_eq!(cost(""), 0);
        assert_eq!(cost("abcd"), 1);
        assert_eq!(cost("abcde"), 1);
        assert_eq!(cost("abcdef"), 2);
        assert_eq!(cost("😀"), 1);
        assert_eq!(cost("😀😀"), 1);
        assert_eq!(cost("ü✨"), 1);
        assert_eq!(cost("a😀"), 1);
        assert_eq!(js_cmp("😀", "�"), std::cmp::Ordering::Less);
    }

    #[test]
    fn legacy_catalog_decodes_and_renders() {
        let value = serde_json::json!({
            "total": 2,
            "namespaces": [
                {
                    "name": "read",
                    "tools": ["read"],
                    "entries": [{
                        "path": "read",
                        "line": "  - read: Promise<string | null> // Read"
                    }]
                },
                {
                    "name": "github",
                    "description": "GitHub.",
                    "tools": ["github.get"],
                    "entries": [{
                        "path": "github.get",
                        "line": "  - get(): Promise<string | null>\n  // Get"
                    }]
                }
            ]
        });
        let catalog = decode_value(&value).expect("legacy decodes");
        let tool = catalog
            .blocks
            .iter()
            .find(|block| matches!(block, Block::Tool { .. }))
            .expect("tool block");
        assert_eq!(tool.text(), "- read: Promise<string | null> // Read");
        let namespace = catalog
            .blocks
            .iter()
            .find(|block| matches!(block, Block::Namespace { .. }))
            .expect("namespace");
        assert_eq!(namespace.text(), "- github // GitHub.");
        let nested = catalog
            .blocks
            .iter()
            .filter(|block| matches!(block, Block::Tool { .. }))
            .nth(1)
            .expect("nested tool");
        assert_eq!(nested.path(), ["github", "get"]);
        assert_eq!(
            nested.text(),
            "  - get(): Promise<string | null>\n    // Get"
        );
    }
}
