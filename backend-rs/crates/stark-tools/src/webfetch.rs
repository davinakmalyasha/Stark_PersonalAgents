//! `webfetch` tool — a port of upstream
//! `packages/core/src/tool/plugin/webfetch.ts` and
//! `packages/core/src/tool/html-markdown.ts` (MIT, OpenCode authors).
//!
//! DIVERGES FROM vendor/opencode:
//! - HTML parsing is a small dependency-free HTML tokenizer tailored to the
//!   converter's element subset instead of htmlparser2. It handles void
//!   elements, implied closes (`<p>`/`<li>`/table rows), comments/doctype,
//!   raw `<script>`/`<style>` bodies, attribute quoting, and common HTML
//!   entities.
//! - Permission assertions ride Stark's permission gate / asker, including
//!   `Permission.site` save patterns for `webfetch` rules.
//! - Fetch failures return the underlying error text directly (Stark's
//!   `ToolOutcome` has a single error message; upstream unwraps its
//!   `Unable to fetch <url>` wrapper to the cause message).

use std::time::Duration;

use serde_json::{Value, json};

use crate::{ToolContext, ToolErrorClass, ToolOutcome};

pub const MAX_MARKDOWN_BYTES: usize = 5 * 1024 * 1024;
const CONTENT_BYTES: usize = MAX_MARKDOWN_BYTES - 64 * 1024;
pub const MAX_RESPONSE_BYTES: usize = MAX_MARKDOWN_BYTES;
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 30.0;
pub const MAX_TIMEOUT_SECONDS: f64 = 120.0;
pub const MAX_REDIRECTS: usize = 10;

pub const DESCRIPTION: &str = "Fetch content from an HTTP or HTTPS URL and return it as text, markdown, or HTML. Markdown is the default.\n\nUse a more targeted tool when one is available. This tool is read-only. Large text results may be replaced with a preview while the complete output is retained in managed storage.";

const OPENCODE_USER_AGENT: &str = "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; OpenCode-User/1.0; +https://opencode.ai";
const HONEST_USER_AGENT: &str = "opencode";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Text,
    Markdown,
    Html,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Markdown => "markdown",
            Self::Html => "html",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(Self::Text),
            "markdown" => Some(Self::Markdown),
            "html" => Some(Self::Html),
            _ => None,
        }
    }

    fn accept_header(self) -> &'static str {
        match self {
            Self::Markdown => {
                "text/markdown;q=1.0, text/x-markdown;q=0.9, text/plain;q=0.8, text/html;q=0.7, */*;q=0.1"
            }
            Self::Text => "text/plain;q=1.0, text/markdown;q=0.9, text/html;q=0.8, */*;q=0.1",
            Self::Html => {
                "text/html;q=1.0, application/xhtml+xml;q=0.9, text/plain;q=0.8, text/markdown;q=0.7, */*;q=0.1"
            }
        }
    }
}

/// Upstream `assertHttpUrl`.
pub fn assert_http_url(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("URL must use http:// or https://".to_string());
    }
    // Rules match the URL, so `https://user@evil.com` would slip past a rule for
    // `https://evil.com/*`.
    if !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty()) {
        return Err("URL must not include credentials".to_string());
    }
    Ok(())
}

/// Upstream `Mime.essence`.
fn mime_essence(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Upstream `Mime.isTextual`.
fn is_textual(mime: &str) -> bool {
    mime.is_empty()
        || mime.starts_with("text/")
        || mime == "application/json"
        || mime.ends_with("+json")
        || mime == "application/xml"
        || mime.ends_with("+xml")
        || mime == "application/javascript"
        || mime == "application/x-javascript"
}

/// Upstream `isImageAttachment`.
fn is_image_attachment(mime: &str) -> bool {
    mime.starts_with("image/") && mime != "image/svg+xml" && mime != "image/vnd.fastbidsheet"
}

fn parse_timeout(args: &Value) -> Result<f64, String> {
    let Some(value) = args.get("timeout").filter(|value| !value.is_null()) else {
        return Ok(DEFAULT_TIMEOUT_SECONDS);
    };
    let Some(timeout) = value.as_f64() else {
        return Err("Error: webfetch.timeout must be a number of seconds".to_string());
    };
    if !timeout.is_finite() || timeout <= 0.0 || timeout > MAX_TIMEOUT_SECONDS {
        return Err(format!(
            "Error: webfetch.timeout must be greater than 0 and at most {MAX_TIMEOUT_SECONDS} seconds"
        ));
    }
    Ok(timeout)
}

fn parse_format(args: &Value) -> Result<Format, String> {
    let Some(value) = args.get("format").filter(|value| !value.is_null()) else {
        return Ok(Format::Markdown);
    };
    let Some(text) = value.as_str() else {
        return Err("Error: webfetch.format must be one of text, markdown, html".to_string());
    };
    Format::parse(text).ok_or_else(|| {
        format!("Error: webfetch.format must be one of text, markdown, html (got {text:?})")
    })
}

/// `<button>`-style element stack used by the streaming tokenizer.
trait HtmlHandler {
    fn open_tag(&mut self, name: &str, attrs: &[(String, String)]);
    fn close_tag(&mut self, name: &str);
    fn text(&mut self, value: &str);
}

fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "basefont"
            | "br"
            | "col"
            | "command"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "isindex"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Subset of htmlparser2's `openImpliesClose` table.
fn implied_close_set(name: &str) -> &'static [&'static str] {
    match name {
        "tr" => &["tr", "th", "td"],
        "th" => &["th"],
        "td" => &["th", "td"],
        "body" => &["head", "link", "script"],
        "li" => &["li"],
        "p" => &["p"],
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => &["p"],
        "select" | "input" | "output" | "button" | "datalist" | "textarea" => &[
            "input", "option", "optgroup", "select", "button", "datalist", "textarea",
        ],
        "option" => &["option"],
        "optgroup" => &["optgroup", "option"],
        "dd" | "dt" => &["dd", "dt"],
        "rt" | "rp" => &["rt", "rp"],
        "address" | "article" | "aside" | "blockquote" | "details" | "div" | "dl" | "fieldset"
        | "figcaption" | "figure" | "footer" | "form" | "header" | "hr" | "main" | "nav" | "ol"
        | "pre" | "section" | "table" | "ul" => &["p"],
        _ => &[],
    }
}

impl HtmlHandler for () {
    fn open_tag(&mut self, _name: &str, _attrs: &[(String, String)]) {}
    fn close_tag(&mut self, _name: &str) {}
    fn text(&mut self, _value: &str) {}
}

fn emit_text<H: HtmlHandler + ?Sized>(handler: &mut H, raw: &str) {
    if raw.is_empty() {
        return;
    }
    if raw.contains('&') {
        let decoded = decode_entities(raw);
        handler.text(&decoded);
    } else {
        handler.text(raw);
    }
}

fn parse_tag_name(bytes: &[u8], mut index: usize) -> (String, usize) {
    let start = index;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() || byte == b'>' || byte == b'/' {
            break;
        }
        index += 1;
    }
    let name = String::from_utf8_lossy(&bytes[start..index]).to_ascii_lowercase();
    (name, index)
}

fn parse_attributes(bytes: &[u8], mut index: usize) -> (Vec<(String, String)>, usize, bool) {
    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        if bytes[index] == b'>' {
            index += 1;
            break;
        }
        if bytes[index] == b'/' {
            if bytes.get(index + 1) == Some(&b'>') {
                self_closing = true;
                index += 2;
                break;
            }
            index += 1;
            continue;
        }
        let name_start = index;
        while index < bytes.len() {
            let byte = bytes[index];
            if byte.is_ascii_whitespace() || byte == b'=' || byte == b'>' || byte == b'/' {
                break;
            }
            index += 1;
        }
        if index == name_start {
            index += 1;
            continue;
        }
        let name = String::from_utf8_lossy(&bytes[name_start..index]).to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if bytes.get(index) == Some(&b'=') {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if let Some(&quote) = bytes.get(index)
                && (quote == b'"' || quote == b'\'')
            {
                index += 1;
                let value_start = index;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
                let raw = &bytes[value_start..index];
                value = decode_entities(&String::from_utf8_lossy(raw));
                if index < bytes.len() {
                    index += 1;
                }
            } else {
                let value_start = index;
                while index < bytes.len() {
                    let byte = bytes[index];
                    if byte.is_ascii_whitespace()
                        || byte == b'>'
                        || (byte == b'/' && bytes.get(index + 1) == Some(&b'>'))
                    {
                        break;
                    }
                    index += 1;
                }
                let raw = &bytes[value_start..index];
                value = decode_entities(&String::from_utf8_lossy(raw));
            }
        }
        attrs.push((name, value));
    }
    (attrs, index, self_closing)
}

fn find_case_insensitive(haystack: &str, start: usize, needle: &str) -> Option<usize> {
    let needle = needle.as_bytes();
    let bytes = haystack.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return None;
    }
    let last = bytes.len() - needle.len();
    (start..=last).find(|&index| {
        bytes[index..index + needle.len()]
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

/// Streams HTML tags/text into a handler. Mirrors the forgiving tag/close
/// balancing of htmlparser2's HTML mode for the constructs the markdown
/// converter and text extractor need.
fn parse_html<H: HtmlHandler + ?Sized>(html: &str, handler: &mut H) {
    let bytes = html.as_bytes();
    let mut stack: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            let start = index;
            while index < bytes.len() && bytes[index] != b'<' {
                index += 1;
            }
            emit_text(handler, &html[start..index]);
            continue;
        }
        if html[index..].starts_with("<!--") {
            index = html[index + 4..]
                .find("-->")
                .map(|offset| index + 4 + offset + 3)
                .unwrap_or(bytes.len());
            continue;
        }
        if html[index..].starts_with("<![CDATA[") {
            let body_start = index + 9;
            let end = html[body_start..]
                .find("]]>")
                .map(|offset| body_start + offset)
                .unwrap_or(bytes.len());
            emit_text(handler, &html[body_start..end]);
            index = if end < bytes.len() {
                end + 3
            } else {
                bytes.len()
            };
            continue;
        }
        if html[index..].starts_with("<!") || html[index..].starts_with("<?") {
            index = html[index..]
                .find('>')
                .map(|offset| index + offset + 1)
                .unwrap_or(bytes.len());
            continue;
        }
        if bytes.get(index + 1) == Some(&b'/') {
            let mut cursor = index + 2;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let (name, cursor) = parse_tag_name(bytes, cursor);
            index = html[cursor..]
                .find('>')
                .map(|offset| cursor + offset + 1)
                .unwrap_or(bytes.len());
            if name.is_empty() || is_void_element(&name) {
                continue;
            }
            if let Some(position) = stack.iter().rposition(|open| open == &name) {
                while stack.len() > position {
                    if let Some(closed) = stack.pop() {
                        handler.close_tag(&closed);
                    }
                }
            }
            continue;
        }
        let next = bytes.get(index + 1).copied().unwrap_or(0);
        if !next.is_ascii_alphabetic() {
            emit_text(handler, "<");
            index += 1;
            continue;
        }
        let (name, cursor) = parse_tag_name(bytes, index + 1);
        let (attrs, cursor, self_closing) = parse_attributes(bytes, cursor);
        index = cursor;
        if name.is_empty() {
            continue;
        }
        let close_set = implied_close_set(&name);
        if !close_set.is_empty() {
            while stack
                .last()
                .is_some_and(|top| close_set.contains(&top.as_str()))
            {
                if let Some(closed) = stack.pop() {
                    handler.close_tag(&closed);
                }
            }
        }
        handler.open_tag(&name, &attrs);
        if self_closing || is_void_element(&name) {
            handler.close_tag(&name);
            continue;
        }
        stack.push(name.clone());
        // Script/style contents are raw text; the converter and text
        // extractor both suppress them, so skip to the closing tag.
        if name == "script" || name == "style" {
            let needle = format!("</{name}");
            match find_case_insensitive(html, index, &needle) {
                Some(position) => index = position,
                None => index = bytes.len(),
            }
        }
    }
}

fn decode_entities(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let mut output = String::with_capacity(value.len());
    let mut index = 0usize;
    while index < value.len() {
        let rest = &value[index..];
        let Some(amp) = rest.find('&') else {
            output.push_str(rest);
            break;
        };
        output.push_str(&rest[..amp]);
        let entity_start = index + amp;
        let after = entity_start + 1;
        let Some(semicolon_offset) = value[after..].find(';') else {
            output.push_str(&value[entity_start..]);
            break;
        };
        let entity = &value[after..after + semicolon_offset];
        let decoded = if entity.len() <= 32 {
            decode_entity(entity)
        } else {
            None
        };
        if let Some(text) = decoded {
            output.push_str(&text);
            index = after + semicolon_offset + 1;
        } else {
            output.push('&');
            index = after;
        }
    }
    output
}

fn decode_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code).map(|character| character.to_string());
    }
    if let Some(decimal) = entity.strip_prefix('#') {
        let code = decimal.parse::<u32>().ok()?;
        return char::from_u32(code).map(|character| character.to_string());
    }
    let character = match entity {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "copy" | "COPY" => '©',
        "reg" | "REG" => '®',
        "trade" => '™',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "middot" => '·',
        "bull" => '•',
        "times" => '×',
        "divide" => '÷',
        "deg" => '°',
        "plusmn" => '±',
        "micro" => 'µ',
        "para" => '¶',
        "sect" => '§',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "eacute" => 'é',
        "egrave" => 'è',
        "ecirc" => 'ê',
        "euml" => 'ë',
        "Eacute" => 'É',
        "Egrave" => 'È',
        "Ecirc" => 'Ê',
        "Euml" => 'Ë',
        "agrave" => 'à',
        "aacute" => 'á',
        "acirc" => 'â',
        "auml" => 'ä',
        "aring" => 'å',
        "aelig" => 'æ',
        "ccedil" => 'ç',
        "Agrave" => 'À',
        "Aacute" => 'Á',
        "Acirc" => 'Â',
        "Auml" => 'Ä',
        "Ccedil" => 'Ç',
        "iacute" => 'í',
        "igrave" => 'ì',
        "icirc" => 'î',
        "iuml" => 'ï',
        "ntilde" => 'ñ',
        "Ntilde" => 'Ñ',
        "oacute" => 'ó',
        "ograve" => 'ò',
        "ocirc" => 'ô',
        "ouml" => 'ö',
        "otilde" => 'õ',
        "oslash" => 'ø',
        "Oacute" => 'Ó',
        "Ouml" => 'Ö',
        "uacute" => 'ú',
        "ugrave" => 'ù',
        "ucirc" => 'û',
        "uuml" => 'ü',
        "Uuml" => 'Ü',
        "yacute" => 'ý',
        "yuml" => 'ÿ',
        "szlig" => 'ß',
        _ => return None,
    };
    Some(character.to_string())
}

// ---------------------------------------------------------------------------
// HTML -> Markdown converter (port of html-markdown.ts)

const OMITTED: &[&str] = &[
    "script", "style", "noscript", "iframe", "object", "embed", "meta", "link", "template",
];

const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "details",
    "dialog",
    "div",
    "dl",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "header",
    "main",
    "nav",
    "p",
    "section",
    "summary",
];

#[derive(Clone, Debug)]
enum Chunk {
    Text(String),
    Raw(String),
}

impl Chunk {
    fn text(&self) -> &str {
        match self {
            Self::Text(value) | Self::Raw(value) => value,
        }
    }
}

struct Output {
    chunks: Vec<Chunk>,
    bytes: usize,
    last: Option<char>,
}

impl Output {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            bytes: 0,
            last: None,
        }
    }

    fn append(&mut self, value: &str, content: bool) {
        let limit = if content {
            CONTENT_BYTES
        } else {
            MAX_MARKDOWN_BYTES
        };
        if value.is_empty() || self.bytes >= limit {
            return;
        }
        let remaining = limit - self.bytes;
        if value.len() <= remaining {
            self.chunks.push(Chunk::Text(value.to_string()));
            self.bytes += value.len();
            self.last = value.chars().last().or(self.last);
            return;
        }
        let next = slice_bytes(value, remaining);
        self.chunks.push(Chunk::Text(next.to_string()));
        self.bytes += next.len();
        self.last = next.chars().last().or(self.last);
    }

    fn append_raw(&mut self, value: &str) {
        let before = self.chunks.len();
        self.append(value, false);
        if self.chunks.len() > before
            && let Some(Chunk::Text(text)) = self.chunks.last_mut()
        {
            let raw = std::mem::take(text);
            *self.chunks.last_mut().unwrap() = Chunk::Raw(raw);
        }
    }

    fn take(&mut self, start: usize) -> String {
        if start >= self.chunks.len() {
            return String::new();
        }
        let chunks: Vec<Chunk> = self.chunks.drain(start..).collect();
        let mut value = String::new();
        for chunk in chunks {
            value.push_str(chunk.text());
        }
        self.bytes = self.bytes.saturating_sub(value.len());
        value
    }
}

fn slice_bytes(value: &str, bytes: usize) -> &str {
    if bytes == 0 {
        return "";
    }
    if value.len() <= bytes {
        return value;
    }
    let mut end = 0usize;
    for (offset, character) in value.char_indices() {
        let next = offset + character.len_utf8();
        if next > bytes {
            break;
        }
        end = next;
    }
    &value[..end]
}

#[derive(Clone, Default)]
struct CodeState {
    inline: bool,
    text: String,
    language: Option<String>,
}

#[derive(Clone)]
struct LinkState {
    href: String,
    title: Option<String>,
}

#[derive(Clone)]
struct MarkerState {
    index: usize,
    block: usize,
    leading_space: bool,
    previous: Option<usize>,
}

struct ListState {
    ordered: bool,
    next: i64,
    previous: Option<usize>,
}

struct ItemState {
    indent: String,
    previous: Option<usize>,
}

#[derive(Default)]
struct TableState {
    start: usize,
    rows: Vec<Vec<String>>,
    row: Option<Vec<String>>,
    caption: Option<String>,
    fallback: bool,
    previous: Option<usize>,
}

struct DetailsState {
    open: bool,
    summary: bool,
}

#[derive(Default)]
struct Frame {
    suppressed: bool,
    link: Option<usize>,
    suspended_link: Option<usize>,
    marker: Option<usize>,
    code: Option<usize>,
    list: Option<usize>,
    item: Option<usize>,
    table: Option<usize>,
    cell: Option<usize>,
    caption: Option<usize>,
    details: Option<DetailsState>,
}

struct MarkdownConverter {
    out: Output,
    frames: Vec<Frame>,
    stack: Vec<usize>,
    links: Vec<LinkState>,
    codes: Vec<CodeState>,
    markers: Vec<MarkerState>,
    lists: Vec<ListState>,
    items: Vec<ItemState>,
    tables: Vec<TableState>,
    pending_space: bool,
    pending_indent: String,
    quote_depth: usize,
    needs_quote_prefix: bool,
    block_count: usize,
    depth: usize,
    stopped: bool,
    active_code: Option<usize>,
    active_link: Option<usize>,
    link_open: bool,
    active_marker: Option<usize>,
    active_list: Option<usize>,
    active_item: Option<usize>,
    active_table: Option<usize>,
    active_cell: bool,
    table_depth: usize,
    fallback_suppressed_depth: usize,
    fallback_omitted_depth: usize,
    details_stack: Vec<usize>,
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn inline_marker(name: &str) -> Option<&'static str> {
    match name {
        "strong" | "b" => Some("**"),
        "em" | "i" => Some("*"),
        "s" | "strike" | "del" => Some("~~"),
        _ => None,
    }
}

fn parse_int_prefix(value: &str) -> Option<i64> {
    let trimmed = value.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut index = 0usize;
    let mut sign = 1i64;
    if bytes[0] == b'-' {
        sign = -1;
        index = 1;
    } else if bytes[0] == b'+' {
        index = 1;
    }
    let start = index;
    let mut number = 0i64;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        number = number
            .saturating_mul(10)
            .saturating_add(i64::from(bytes[index] - b'0'));
        index += 1;
    }
    if index == start {
        return None;
    }
    Some(number.saturating_mul(sign))
}

fn html_language(class: &str) -> Option<String> {
    let mut best: Option<usize> = None;
    for prefix in ["language-", "lang-"] {
        if let Some(position) = class.find(prefix)
            && best.is_none_or(|current| position < current)
        {
            best = Some(position);
        }
    }
    let start = best?;
    let mut rest = &class[start..];
    if let Some(stripped) = rest.strip_prefix("language-") {
        rest = stripped;
    } else if let Some(stripped) = rest.strip_prefix("lang-") {
        rest = stripped;
    }
    let end = rest
        .char_indices()
        .find(|(_, character)| character.is_whitespace())
        .map(|(index, _)| index)
        .unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_string())
}

fn escape_prose(part: &str) -> String {
    let mut escaped = String::with_capacity(part.len() + 4);
    for character in part.chars() {
        if matches!(
            character,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|'
        ) {
            escaped.push('\\');
            escaped.push(character);
        } else if character == '~' {
            escaped.push('\\');
            escaped.push('~');
        } else {
            escaped.push(character);
        }
    }
    if escaped.starts_with('#') || escaped.starts_with('+') || escaped.starts_with('-') {
        escaped.insert(0, '\\');
    }
    let bytes = escaped.as_bytes();
    let digits = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits > 0 && bytes.get(digits) == Some(&b'.') {
        escaped.insert(digits, '\\');
    }
    escaped
}

fn link_destination(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '(' | ')') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    let mut output = String::with_capacity(escaped.len());
    let mut in_space = false;
    for character in escaped.chars() {
        if matches!(character, '\t' | '\n' | '\r' | ' ') {
            if !in_space {
                output.push_str("%20");
                in_space = true;
            }
        } else {
            output.push(character);
            in_space = false;
        }
    }
    output
}

fn link_title(value: Option<&str>) -> String {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return String::new();
    };
    let mut normalized = String::with_capacity(value.len());
    let mut in_space = false;
    for character in value.chars() {
        if matches!(character, '\t' | '\n' | '\r' | ' ') {
            if !in_space {
                normalized.push(' ');
                in_space = true;
            }
        } else {
            normalized.push(character);
            in_space = false;
        }
    }
    let trimmed = normalized.trim();
    let mut escaped = String::with_capacity(trimmed.len());
    for character in trimmed.chars() {
        if matches!(character, '\\' | '"') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    format!(" \"{escaped}\"")
}

fn normalize_spaces(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut in_space = false;
    for character in value.chars() {
        if matches!(character, '\t' | '\r' | '\n' | ' ') {
            if !in_space {
                output.push(' ');
                in_space = true;
            }
        } else {
            output.push(character);
            in_space = false;
        }
    }
    output.trim().to_string()
}

fn normalize_table_cell(value: &str) -> String {
    let normalized = normalize_spaces(value);
    let mut output = String::with_capacity(normalized.len());
    let mut previous = None;
    for character in normalized.chars() {
        if character == '|' && previous != Some('\\') {
            output.push('\\');
        }
        output.push(character);
        previous = Some(character);
    }
    output
}

impl MarkdownConverter {
    fn new() -> Self {
        Self {
            out: Output::new(),
            frames: Vec::new(),
            stack: Vec::new(),
            links: Vec::new(),
            codes: Vec::new(),
            markers: Vec::new(),
            lists: Vec::new(),
            items: Vec::new(),
            tables: Vec::new(),
            pending_space: false,
            pending_indent: String::new(),
            quote_depth: 0,
            needs_quote_prefix: false,
            block_count: 0,
            depth: 0,
            stopped: false,
            active_code: None,
            active_link: None,
            link_open: false,
            active_marker: None,
            active_list: None,
            active_item: None,
            active_table: None,
            active_cell: false,
            table_depth: 0,
            fallback_suppressed_depth: 0,
            fallback_omitted_depth: 0,
            details_stack: Vec::new(),
        }
    }

    fn quote_prefix(&self) -> String {
        "> ".repeat(self.quote_depth.min(8))
    }

    fn prefix_quote(&mut self) {
        if !self.needs_quote_prefix || self.quote_depth == 0 || self.active_cell {
            return;
        }
        let prefix = self.quote_prefix();
        self.out.append(&prefix, false);
        self.needs_quote_prefix = false;
    }

    fn flush_space(&mut self) {
        if !self.pending_space {
            return;
        }
        if let Some(marker_id) = self.active_marker
            && self.out.chunks.len() == self.markers[marker_id].index + 1
            && self.out.last != Some(' ')
            && self.out.last != Some('\n')
        {
            let index = self.markers[marker_id].index;
            if let Some(Chunk::Text(value)) = self.out.chunks.get_mut(index) {
                let mut prefixed = String::with_capacity(value.len() + 1);
                prefixed.push(' ');
                prefixed.push_str(value);
                *value = prefixed;
                self.out.bytes += 1;
                self.markers[marker_id].leading_space = true;
                self.pending_space = false;
                return;
            }
        }
        if let Some(last) = self.out.last
            && last != '\n'
            && last != ' '
        {
            self.out.append(" ", false);
        }
        self.pending_space = false;
    }

    fn inline(&mut self, value: &str, open: bool, content: bool) {
        if open {
            self.flush_space();
        }
        self.prefix_quote();
        if !self.pending_indent.is_empty() {
            let indent = std::mem::take(&mut self.pending_indent);
            self.out.append(&indent, false);
        }
        if self.active_link.is_some() && !self.link_open {
            self.out.append("[", false);
            self.link_open = true;
        }
        self.out.append(value, content);
    }

    fn close_link(&mut self, link_id: usize) {
        let href = self.links[link_id].href.clone();
        let title = self.links[link_id].title.clone();
        let close = format!(
            "]({}{})",
            link_destination(&href),
            link_title(title.as_deref())
        );
        self.out.append(&close, false);
    }

    fn block(&mut self) {
        if let Some(link_id) = self.active_link
            && self.link_open
        {
            self.close_link(link_id);
            self.link_open = false;
        }
        self.pending_space = false;
        self.out.append("\n\n", false);
        self.block_count += 1;
        self.needs_quote_prefix = self.quote_depth > 0;
        self.pending_indent = self
            .active_item
            .and_then(|id| self.items.get(id))
            .map(|item| item.indent.clone())
            .unwrap_or_default();
    }

    fn suspend_link(&mut self, frame_id: usize) {
        if let Some(link_id) = self.active_link {
            self.frames[frame_id].suspended_link = Some(link_id);
            self.block();
            self.active_link = None;
            self.link_open = false;
        }
    }

    fn text(&mut self, value: &str) {
        if let Some(code_id) = self.active_code {
            self.codes[code_id].text.push_str(value);
            return;
        }
        let mut index = 0usize;
        while index < value.len() {
            let character = value[index..].chars().next().unwrap();
            if matches!(character, '\t' | '\n' | '\u{c}' | '\r' | ' ') {
                self.pending_space = true;
                index += character.len_utf8();
                continue;
            }
            let start = index;
            while index < value.len() {
                let next = value[index..].chars().next().unwrap();
                if matches!(next, '\t' | '\n' | '\u{c}' | '\r' | ' ') {
                    break;
                }
                index += next.len_utf8();
            }
            let escaped = escape_prose(&value[start..index]);
            self.inline(&escaped, true, true);
        }
    }

    fn finish_code(&mut self, code_id: usize) {
        let code = std::mem::take(&mut self.codes[code_id]);
        if code.inline && code.text.is_empty() {
            return;
        }
        let mut backticks = 0usize;
        let mut tildes = 0usize;
        let mut current_backticks = 0usize;
        let mut current_tildes = 0usize;
        for character in code.text.chars() {
            current_backticks = if character == '`' {
                current_backticks + 1
            } else {
                0
            };
            current_tildes = if character == '~' {
                current_tildes + 1
            } else {
                0
            };
            backticks = backticks.max(current_backticks);
            tildes = tildes.max(current_tildes);
        }
        if code.inline {
            let fence = "`".repeat(backticks.saturating_add(1).max(1));
            self.flush_space();
            self.prefix_quote();
            let available = CONTENT_BYTES.saturating_sub(self.out.bytes + fence.len() * 2);
            let mut payload = slice_bytes(&code.text, available).to_string();
            while !payload.is_empty() {
                let padding = if (payload.starts_with(' ')
                    || payload.starts_with('`')
                    || payload.ends_with(' ')
                    || payload.ends_with('`'))
                    && !payload.chars().all(|character| character == ' ')
                {
                    " "
                } else {
                    ""
                };
                let bytes = payload.len();
                if bytes + padding.len() * 2 <= available {
                    self.out
                        .append_raw(&format!("{fence}{padding}{payload}{padding}{fence}"));
                    return;
                }
                payload = slice_bytes(&payload, bytes.saturating_sub(1)).to_string();
            }
            return;
        }
        if self.active_cell {
            self.text(&code.text);
            return;
        }
        let marker = if backticks <= tildes { '`' } else { '~' };
        let length = if marker == '`' {
            backticks.saturating_add(1)
        } else {
            tildes.saturating_add(1)
        }
        .max(3);
        let fence = marker.to_string().repeat(length);
        self.block();
        let prefix = format!("{fence}{}\n", code.language.as_deref().unwrap_or(""));
        let quote = if self.quote_depth > 0 {
            self.quote_prefix()
        } else {
            String::new()
        };
        let mut payload = code.text;
        loop {
            let candidate = format!(
                "{prefix}{payload}{}{fence}",
                if payload.ends_with('\n') { "" } else { "\n" }
            );
            let value = if quote.is_empty() {
                candidate
            } else {
                candidate
                    .split('\n')
                    .map(|line| format!("{quote}{line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let remaining = CONTENT_BYTES.saturating_sub(self.out.bytes);
            if value.len() <= remaining {
                self.out.append_raw(&value);
                self.block();
                return;
            }
            if payload.is_empty() {
                return;
            }
            let excess = value.len().saturating_sub(remaining);
            payload = slice_bytes(&payload, payload.len().saturating_sub(excess)).to_string();
        }
    }

    fn take_output(&mut self, start: usize) -> String {
        self.out.take(start)
    }

    fn active_details(&self) -> Option<&DetailsState> {
        self.details_stack
            .last()
            .and_then(|frame_id| self.frames.get(*frame_id))
            .and_then(|frame| frame.details.as_ref())
    }

    fn close_frame(&mut self, frame_id: usize, name: &str) {
        let frame = std::mem::take(&mut self.frames[frame_id]);
        if frame.suppressed {
            return;
        }
        if let Some(code_id) = self.active_code
            && !self.codes[code_id].inline
            && frame.code.is_none()
        {
            self.frames[frame_id] = frame;
            return;
        }
        if let Some(code_id) = frame.code {
            self.active_code = None;
            self.finish_code(code_id);
            if let Some(link_id) = frame.suspended_link {
                self.active_link = Some(link_id);
            }
            self.frames[frame_id] = frame;
            return;
        }
        if name == "summary" {
            if let Some(details_id) = self.details_stack.last().copied()
                && let Some(details) = self.frames[details_id].details.as_mut()
            {
                details.summary = false;
            }
            self.frames[frame_id] = frame;
            self.block();
            return;
        }
        if name == "details" {
            if frame.details.is_some() {
                self.details_stack.pop();
            }
            self.frames[frame_id] = frame;
            self.block();
            return;
        }
        if name == "dt" {
            self.inline("**", false, false);
            self.frames[frame_id] = frame;
            return;
        }
        if name == "dd" {
            self.frames[frame_id] = frame;
            self.block();
            return;
        }
        if let Some(marker_text) = inline_marker(name) {
            let trailing_space = self.pending_space;
            self.pending_space = false;
            if let Some(marker_id) = frame.marker {
                self.active_marker = self.markers[marker_id].previous;
            }
            if let Some(marker_id) = frame.marker {
                let marker = self.markers[marker_id].clone();
                if marker.block != self.block_count || self.out.chunks.len() == marker.index + 1 {
                    if let Some(chunk) = self.out.chunks.get_mut(marker.index)
                        && matches!(chunk, Chunk::Text(_))
                    {
                        *chunk = Chunk::Text(String::new());
                    }
                    self.pending_space = trailing_space || marker.leading_space;
                    self.frames[frame_id] = frame;
                    return;
                }
                self.inline(marker_text, false, false);
                self.pending_space = trailing_space || marker.leading_space;
                self.frames[frame_id] = frame;
                return;
            }
            self.inline(marker_text, false, false);
            self.pending_space = trailing_space;
            self.frames[frame_id] = frame;
            return;
        }
        if name == "a" {
            if let Some(link_id) = frame.link
                && (self.active_link == Some(link_id) || self.active_link.is_none())
            {
                self.active_link = Some(link_id);
                if self.link_open || self.out.last.is_some_and(|character| character != '\n') {
                    self.close_link(link_id);
                }
                self.link_open = false;
                self.active_link = None;
            }
            self.frames[frame_id] = frame;
            return;
        }
        if is_heading(name) || BLOCKS.contains(&name) {
            self.block();
            if let Some(link_id) = frame.suspended_link {
                self.active_link = Some(link_id);
            }
            self.frames[frame_id] = frame;
            return;
        }
        if name == "blockquote" {
            self.quote_depth = self.quote_depth.saturating_sub(1);
            self.block();
            if let Some(link_id) = frame.suspended_link {
                self.active_link = Some(link_id);
            }
            self.frames[frame_id] = frame;
            return;
        }
        if name == "li" {
            self.active_item = frame
                .item
                .and_then(|item_id| self.items.get(item_id))
                .and_then(|item| item.previous);
            self.frames[frame_id] = frame;
            self.block();
            return;
        }
        if name == "ul" || name == "ol" {
            self.active_list = frame
                .list
                .and_then(|list_id| self.lists.get(list_id))
                .and_then(|list| list.previous);
            self.block();
            if let Some(link_id) = frame.suspended_link {
                self.active_link = Some(link_id);
            }
            self.frames[frame_id] = frame;
            return;
        }
        if (name == "th" || name == "td") && self.table_depth == 1 {
            self.active_cell = false;
            if let Some(start) = frame.cell {
                let raw = self.take_output(start);
                let value = normalize_table_cell(&raw);
                if let Some(table_id) = self.active_table
                    && let Some(row) = self.tables[table_id].row.as_mut()
                {
                    row.push(value);
                }
            }
            self.frames[frame_id] = frame;
            return;
        }
        if name == "tr" {
            if self.table_depth != 1 {
                self.frames[frame_id] = frame;
                return;
            }
            if let Some(table_id) = self.active_table
                && let Some(row) = self.tables[table_id].row.take()
            {
                self.tables[table_id].rows.push(row);
            }
            self.pending_space = true;
            self.frames[frame_id] = frame;
            return;
        }
        if name == "caption"
            && let Some(start) = frame.caption
            && self.active_table.is_some()
        {
            let value = normalize_spaces(&self.take_output(start));
            if let Some(table_id) = self.active_table {
                self.tables[table_id].caption = Some(value);
            }
            self.frames[frame_id] = frame;
            return;
        }
        if name == "table" {
            self.table_depth = self.table_depth.saturating_sub(1);
            if self.table_depth == 0 {
                let table_id = frame.table;
                self.active_table = table_id
                    .and_then(|id| self.tables.get(id))
                    .and_then(|table| table.previous);
                if let Some(table_id) = table_id {
                    let table = std::mem::take(&mut self.tables[table_id]);
                    let loose = normalize_spaces(&self.take_output(table.start));
                    let width = table.rows.first().map(Vec::len).unwrap_or(0);
                    let rectangular = width > 0 && table.rows.iter().all(|row| row.len() == width);
                    if !loose.is_empty() {
                        self.out.append(&loose, false);
                        self.block();
                    }
                    if let Some(caption) = table.caption {
                        self.out.append(&caption, false);
                        self.block();
                    }
                    if !table.fallback && rectangular {
                        let prefix = format!(
                            "{}{}",
                            if self.quote_depth > 0 {
                                self.quote_prefix()
                            } else {
                                String::new()
                            },
                            std::mem::take(&mut self.pending_indent)
                        );
                        self.out.append(
                            &format!(
                                "{prefix}| {} |\n{prefix}|{}",
                                table.rows[0].join(" | "),
                                " --- |".repeat(width)
                            ),
                            false,
                        );
                        for row in table.rows.iter().skip(1) {
                            self.out
                                .append(&format!("\n{prefix}| {} |", row.join(" | ")), false);
                        }
                    } else {
                        for (index, row) in table.rows.iter().enumerate() {
                            if index > 0 {
                                self.block();
                            }
                            self.out.append(&row.join(" | "), false);
                        }
                    }
                }
                self.block();
                if let Some(link_id) = frame.suspended_link {
                    self.active_link = Some(link_id);
                }
            } else {
                self.pending_space = true;
            }
            self.frames[frame_id] = frame;
            return;
        }
        self.frames[frame_id] = frame;
    }
}

impl HtmlHandler for MarkdownConverter {
    fn open_tag(&mut self, name: &str, attrs: &[(String, String)]) {
        self.depth += 1;
        if self.depth > 10_000 {
            if self
                .stack
                .last()
                .and_then(|frame_id| self.frames.get(*frame_id))
                .is_some_and(|frame| frame.suppressed)
            {
                let visible_parent = self
                    .stack
                    .iter()
                    .rposition(|frame_id| !self.frames[*frame_id].suppressed);
                self.fallback_suppressed_depth = visible_parent.map(|index| index + 2).unwrap_or(1);
            }
            self.active_code = None;
            self.stopped = true;
        }
        if self.stopped {
            if OMITTED.contains(&name) {
                self.fallback_omitted_depth += 1;
            } else {
                self.pending_space = true;
            }
            return;
        }
        let parent_suppressed = self
            .stack
            .last()
            .and_then(|frame_id| self.frames.get(*frame_id))
            .is_some_and(|frame| frame.suppressed);
        let mut suppressed = parent_suppressed || OMITTED.contains(&name);
        let hidden = attr(attrs, "hidden").is_some()
            || attr(attrs, "aria-hidden").is_some_and(|value| value.eq_ignore_ascii_case("true"))
            || name == "head";
        let details_hidden = self
            .active_details()
            .is_some_and(|details| !details.open && !details.summary && name != "summary");
        if hidden || details_hidden {
            suppressed = true;
        }
        let frame_id = self.frames.len();
        self.frames.push(Frame {
            suppressed,
            ..Frame::default()
        });
        self.stack.push(frame_id);
        if suppressed {
            return;
        }
        if let Some(code_id) = self.active_code
            && !self.codes[code_id].inline
        {
            if name == "br" {
                self.codes[code_id].text.push('\n');
            }
            if name == "code"
                && let Some(class) = attr(attrs, "class")
                && let Some(language) = html_language(class)
            {
                self.codes[code_id].language = Some(language);
            }
            return;
        }
        if name == "details" {
            let open = attr(attrs, "open").is_some();
            self.frames[frame_id].details = Some(DetailsState {
                open,
                summary: false,
            });
            self.details_stack.push(frame_id);
            self.block();
            return;
        }
        if name == "summary" {
            let details_parent = self.details_stack.last().copied();
            if let Some(details_id) = details_parent
                && let Some(details) = self.frames[details_id].details.as_mut()
            {
                details.summary = true;
            }
            self.block();
            return;
        }
        if name == "pre" {
            self.suspend_link(frame_id);
            let code_id = self.codes.len();
            self.codes.push(CodeState {
                inline: false,
                text: String::new(),
                language: None,
            });
            self.frames[frame_id].code = Some(code_id);
            self.active_code = Some(code_id);
            return;
        }
        if name == "code" {
            if let Some(code_id) = self.active_code
                && self.codes[code_id].inline
            {
                return;
            }
            let code_id = self.codes.len();
            self.codes.push(CodeState {
                inline: true,
                text: String::new(),
                language: None,
            });
            self.frames[frame_id].code = Some(code_id);
            self.active_code = Some(code_id);
            return;
        }
        if is_heading(name) {
            self.block();
            let level = name.as_bytes()[1] as usize - b'0' as usize;
            self.inline(&format!("{} ", "#".repeat(level)), false, false);
            return;
        }
        if BLOCKS.contains(&name) {
            self.suspend_link(frame_id);
            if name == "p" && self.out.last == Some(' ') {
                return;
            }
            self.block();
            return;
        }
        if name == "br" {
            self.pending_space = false;
            self.inline("  \n", false, false);
            self.needs_quote_prefix = self.quote_depth > 0;
            return;
        }
        if name == "hr" {
            self.block();
            self.inline("---", false, false);
            self.block();
            return;
        }
        if let Some(marker_text) = inline_marker(name) {
            self.inline(marker_text, true, false);
            let marker_id = self.markers.len();
            self.markers.push(MarkerState {
                index: self.out.chunks.len().saturating_sub(1),
                block: self.block_count,
                leading_space: false,
                previous: self.active_marker,
            });
            self.active_marker = Some(marker_id);
            self.frames[frame_id].marker = Some(marker_id);
            return;
        }
        if name == "a" {
            if let Some(old_link) = self.active_link {
                if self.link_open {
                    self.close_link(old_link);
                    self.link_open = false;
                }
                for open_frame in self.stack.iter().rev() {
                    if self.frames[*open_frame].link == Some(old_link) {
                        self.frames[*open_frame].link = None;
                        break;
                    }
                }
            }
            let link_id = self.links.len();
            self.links.push(LinkState {
                href: attr(attrs, "href").unwrap_or("").to_string(),
                title: attr(attrs, "title").map(str::to_string),
            });
            self.frames[frame_id].link = Some(link_id);
            self.active_link = Some(link_id);
            self.link_open = true;
            self.inline("[", true, false);
            return;
        }
        if name == "img" {
            let alt = attr(attrs, "alt").unwrap_or("").to_string();
            let mut escaped_alt = String::with_capacity(alt.len());
            for character in alt.chars() {
                if matches!(character, '\\' | ']') {
                    escaped_alt.push('\\');
                }
                escaped_alt.push(character);
            }
            let close = format!(
                "]({}{})",
                link_destination(attr(attrs, "src").unwrap_or("")),
                link_title(attr(attrs, "title"))
            );
            let open = "![";
            let available = CONTENT_BYTES
                .saturating_sub(self.out.bytes)
                .saturating_sub(open.len() + close.len());
            self.inline(
                &format!("{open}{}{close}", slice_bytes(&escaped_alt, available)),
                true,
                false,
            );
            return;
        }
        if name == "blockquote" {
            self.suspend_link(frame_id);
            self.block();
            self.quote_depth += 1;
            self.needs_quote_prefix = true;
            return;
        }
        if name == "ul" || name == "ol" {
            self.suspend_link(frame_id);
            let start = attr(attrs, "start").and_then(parse_int_prefix).unwrap_or(1);
            let list_id = self.lists.len();
            self.lists.push(ListState {
                ordered: name == "ol",
                next: start,
                previous: self.active_list,
            });
            self.frames[frame_id].list = Some(list_id);
            self.active_list = Some(list_id);
            self.block();
            return;
        }
        if name == "li" {
            self.block();
            let value = attr(attrs, "value").and_then(parse_int_prefix);
            if let Some(list_id) = self.active_list
                && self.lists[list_id].ordered
                && let Some(value) = value
            {
                self.lists[list_id].next = value;
            }
            let marker = if let Some(list_id) = self.active_list
                && self.lists[list_id].ordered
            {
                let next = self.lists[list_id].next;
                self.lists[list_id].next += 1;
                format!("{next}.")
            } else {
                "-".to_string()
            };
            let parent_indent = self
                .active_item
                .and_then(|id| self.items.get(id))
                .map(|item| item.indent.chars().take(24).collect::<String>())
                .unwrap_or_default();
            let prefix = format!("{parent_indent}{marker} ");
            let item_id = self.items.len();
            self.items.push(ItemState {
                indent: " ".repeat(prefix.chars().count()),
                previous: self.active_item,
            });
            self.frames[frame_id].item = Some(item_id);
            self.active_item = Some(item_id);
            self.pending_indent.clear();
            self.inline(&prefix, false, false);
            return;
        }
        if name == "table" {
            self.suspend_link(frame_id);
            self.table_depth += 1;
            if self.table_depth == 1 {
                self.block();
                let table_id = self.tables.len();
                self.tables.push(TableState {
                    start: self.out.chunks.len(),
                    previous: self.active_table,
                    ..TableState::default()
                });
                self.frames[frame_id].table = Some(table_id);
                self.active_table = Some(table_id);
            } else {
                self.pending_space = true;
            }
            return;
        }
        if name == "tr" {
            if self.table_depth != 1 {
                self.pending_space = true;
                return;
            }
            if let Some(table_id) = self.active_table {
                self.tables[table_id].row = Some(Vec::new());
            }
            return;
        }
        if name == "th" || name == "td" {
            if self.table_depth != 1 {
                self.pending_space = true;
                return;
            }
            if (attr(attrs, "colspan").is_some() || attr(attrs, "rowspan").is_some())
                && let Some(table_id) = self.active_table
            {
                self.tables[table_id].fallback = true;
            }
            self.frames[frame_id].cell = Some(self.out.chunks.len());
            self.active_cell = true;
            return;
        }
        if name == "caption" {
            self.frames[frame_id].caption = Some(self.out.chunks.len());
            return;
        }
        if name == "dt" {
            self.block();
            self.inline("**", false, false);
            return;
        }
        if name == "dd" {
            self.inline("\n: ", false, false);
        }
    }

    fn close_tag(&mut self, name: &str) {
        self.depth = self.depth.saturating_sub(1);
        if self.stopped {
            if self.fallback_omitted_depth > 0 && OMITTED.contains(&name) {
                self.fallback_omitted_depth -= 1;
            }
            if self.fallback_suppressed_depth > 0 && self.depth < self.fallback_suppressed_depth {
                self.fallback_suppressed_depth = 0;
            }
            return;
        }
        let Some(frame_id) = self.stack.pop() else {
            return;
        };
        self.close_frame(frame_id, name);
    }

    fn text(&mut self, value: &str) {
        if self.stopped {
            if self.fallback_suppressed_depth == 0 && self.fallback_omitted_depth == 0 {
                MarkdownConverter::text(self, value);
            }
            return;
        }
        if self
            .stack
            .last()
            .and_then(|frame_id| self.frames.get(*frame_id))
            .is_some_and(|frame| frame.suppressed)
        {
            return;
        }
        MarkdownConverter::text(self, value);
    }
}

fn normalize_lines(value: &str) -> String {
    // `.replace(/[ \t]+\n/g, space => space.startsWith("  ") ? "  \n" : "\n")`
    let mut trimmed = String::with_capacity(value.len());
    let mut pending = String::new();
    for character in value.chars() {
        if character == '\n' {
            if pending.starts_with("  ") {
                trimmed.push_str("  \n");
            } else {
                trimmed.push('\n');
            }
            pending.clear();
        } else if character == ' ' || character == '\t' {
            pending.push(character);
        } else {
            if !pending.is_empty() {
                trimmed.push_str(&pending);
                pending.clear();
            }
            trimmed.push(character);
        }
    }
    if !pending.is_empty() {
        trimmed.push_str(&pending);
    }
    // `.replace(/\n{3,}/g, "\n\n")`
    let mut collapsed = String::with_capacity(trimmed.len());
    let mut newlines = 0usize;
    for character in trimmed.chars() {
        if character == '\n' {
            newlines += 1;
            if newlines <= 2 {
                collapsed.push('\n');
            }
        } else {
            newlines = 0;
            collapsed.push(character);
        }
    }
    // Quote separator lines: fill empty lines between quote depths with the
    // shallower prefix (upstream normalization).
    let lines: Vec<&str> = collapsed.split('\n').collect();
    let mut output_lines = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        if !line.is_empty() {
            output_lines.push((*line).to_string());
            continue;
        }
        let quote_depth = |line: &str| {
            let mut depth = 0usize;
            let mut rest = line;
            while let Some(stripped) = rest.strip_prefix("> ") {
                depth += 1;
                rest = stripped;
            }
            depth
        };
        let before = index
            .checked_sub(1)
            .map(|i| quote_depth(lines[i]))
            .unwrap_or(0);
        let after = lines
            .get(index + 1)
            .map(|line| quote_depth(line))
            .unwrap_or(0);
        if before == 0 || after == 0 || before == after {
            output_lines.push(String::new());
        } else {
            output_lines.push("> ".repeat(before.min(after)).trim_end().to_string());
        }
    }
    output_lines.join("\n")
}

pub fn convert_html_to_markdown(html: &str) -> String {
    let mut converter = MarkdownConverter::new();
    parse_html(html, &mut converter);
    let mut normalized = String::new();
    let mut pending_text = String::new();
    let flush_text = |pending: &mut String, normalized: &mut String| {
        if pending.is_empty() {
            return;
        }
        normalized.push_str(&normalize_lines(pending));
        pending.clear();
    };
    for chunk in &converter.out.chunks {
        match chunk {
            Chunk::Text(text) => pending_text.push_str(text),
            Chunk::Raw(raw) => {
                flush_text(&mut pending_text, &mut normalized);
                normalized.push_str(raw);
            }
        }
    }
    flush_text(&mut pending_text, &mut normalized);
    let trimmed = normalized.trim();
    slice_bytes(trimmed, MAX_MARKDOWN_BYTES).to_string()
}

struct TextExtractor {
    text: String,
    skip_depth: usize,
}

impl HtmlHandler for TextExtractor {
    fn open_tag(&mut self, name: &str, _attrs: &[(String, String)]) {
        if self.skip_depth > 0
            || matches!(
                name,
                "script" | "style" | "noscript" | "iframe" | "object" | "embed"
            )
        {
            self.skip_depth += 1;
        }
    }

    fn close_tag(&mut self, _name: &str) {
        if self.skip_depth > 0 {
            self.skip_depth -= 1;
        }
    }

    fn text(&mut self, value: &str) {
        if self.skip_depth == 0 {
            self.text.push_str(value);
        }
    }
}

/// Upstream `extractTextFromHTML`.
pub fn extract_text_from_html(html: &str) -> String {
    let mut extractor = TextExtractor {
        text: String::new(),
        skip_depth: 0,
    };
    parse_html(html, &mut extractor);
    extractor.text.trim().to_string()
}

fn convert(content: String, content_type: &str, format: Format) -> String {
    if !content_type.contains("text/html") {
        return content;
    }
    match format {
        Format::Markdown => convert_html_to_markdown(&content),
        Format::Text => extract_text_from_html(&content),
        Format::Html => content,
    }
}

// ---------------------------------------------------------------------------
// Fetching

enum FetchError {
    Cloudflare { url: String },
    Blocked(Box<ToolOutcome>),
    Message(String),
}

fn status_error(status: u16, url: &str) -> String {
    format!("StatusCode: non 2xx status code ({status} GET {url})")
}

fn fetch_error_outcome(error: FetchError) -> ToolOutcome {
    match error {
        FetchError::Blocked(outcome) => *outcome,
        FetchError::Message(message) => ToolOutcome::err(message),
        FetchError::Cloudflare { url } => ToolOutcome::err(status_error(403, &url)),
    }
}

fn too_large_error() -> String {
    format!("Response too large (exceeds {MAX_RESPONSE_BYTES} byte limit)")
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn is_cloudflare_challenge(response: &reqwest::Response) -> bool {
    response.status().as_u16() == 403
        && response
            .headers()
            .get("cf-mitigated")
            .and_then(|value| value.to_str().ok())
            == Some("challenge")
}

async fn fetch_chain(
    ctx: &ToolContext,
    client: &reqwest::Client,
    url: &str,
    format: Format,
    metadata: &Value,
    user_agent: &str,
) -> Result<reqwest::Response, FetchError> {
    let mut current = url.to_string();
    let mut redirects = 0usize;
    loop {
        let response = client
            .get(&current)
            .header(reqwest::header::USER_AGENT, user_agent)
            .header(reqwest::header::ACCEPT, format.accept_header())
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .send()
            .await
            .map_err(|error| FetchError::Message(error.to_string()))?;
        let status = response.status().as_u16();
        let location = if is_redirect_status(status) {
            response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        if let Some(location) = location {
            if redirects >= MAX_REDIRECTS {
                return Err(FetchError::Message(format!(
                    "Too many redirects (more than {MAX_REDIRECTS})"
                )));
            }
            let base = reqwest::Url::parse(&current)
                .map_err(|error| FetchError::Message(format!("Invalid URL: {error}")))?;
            let mut target = base
                .join(&location)
                .map_err(|error| FetchError::Message(format!("Invalid URL: {error}")))?;
            if let Err(message) = assert_http_url(&target) {
                return Err(FetchError::Message(message));
            }
            target.set_fragment(None);
            let next = target.to_string();
            let mut next_metadata = metadata.clone();
            if let Some(object) = next_metadata.as_object_mut() {
                object.insert("url".to_string(), json!(next));
            }
            if let Some(blocked) = crate::permissions::assert_not_denied(
                ctx,
                "webfetch",
                std::slice::from_ref(&next),
                &next,
                Some(next_metadata),
            )
            .await
            {
                return Err(FetchError::Blocked(Box::new(blocked)));
            }
            current = next;
            redirects += 1;
            continue;
        }
        if response.status().is_success() {
            return Ok(response);
        }
        if is_cloudflare_challenge(&response) {
            return Err(FetchError::Cloudflare { url: current });
        }
        return Err(FetchError::Message(status_error(status, &current)));
    }
}

async fn collect_bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    let declared = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_int_prefix)
        .filter(|size| *size >= 0)
        .map(|size| size as usize);
    if let Some(declared) = declared
        && declared > MAX_RESPONSE_BYTES
    {
        return Err(too_large_error());
    }
    let capacity = declared.unwrap_or(64 * 1024).min(MAX_RESPONSE_BYTES);
    let mut body: Vec<u8> = Vec::with_capacity(capacity.min(64 * 1024));
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if chunk.is_empty() {
            continue;
        }
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(too_large_error());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn decode_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
}

async fn fetch_and_convert(
    ctx: &ToolContext,
    url: &str,
    format: Format,
    metadata: &Value,
) -> ToolOutcome {
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => return ToolOutcome::err(error.to_string()),
    };
    let response = match fetch_chain(ctx, &client, url, format, metadata, OPENCODE_USER_AGENT).await
    {
        Ok(response) => response,
        Err(FetchError::Cloudflare { .. }) => {
            match fetch_chain(ctx, &client, url, format, metadata, HONEST_USER_AGENT).await {
                Ok(response) => response,
                Err(error) => return fetch_error_outcome(error),
            }
        }
        Err(error) => return fetch_error_outcome(error),
    };
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mime = mime_essence(&content_type);
    if is_image_attachment(&mime) {
        return ToolOutcome::err(format!("Unsupported fetched image content type: {mime}"));
    }
    if !is_textual(&mime) {
        return ToolOutcome::err(format!("Unsupported fetched file content type: {mime}"));
    }
    let body = match collect_bounded_body(response).await {
        Ok(body) => body,
        Err(message) => return ToolOutcome::err(message),
    };
    let content = decode_body(&body);
    let output = convert(content, &content_type, format);
    ToolOutcome::ok(output).with_metadata(json!({"contentType": content_type}))
}

pub async fn webfetch(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let Some(raw_url) = args.get("url").and_then(Value::as_str) else {
        return ToolOutcome::err_class(
            ToolErrorClass::Args,
            "Error: webfetch requires 'url' (string).",
        );
    };
    let format = match parse_format(args) {
        Ok(format) => format,
        Err(message) => return ToolOutcome::err_class(ToolErrorClass::Args, message),
    };
    let timeout = match parse_timeout(args) {
        Ok(timeout) => timeout,
        Err(message) => return ToolOutcome::err_class(ToolErrorClass::Args, message),
    };
    // Rules match the URL as written. The fragment is never sent, and would
    // keep a rule for the exact URL from matching.
    let url = raw_url.split('#').next().unwrap_or("");
    let parsed = match reqwest::Url::parse(url) {
        Ok(parsed) => parsed,
        Err(error) => {
            return ToolOutcome::err_class(ToolErrorClass::Args, format!("Invalid URL: {error}"));
        }
    };
    if let Err(message) = assert_http_url(&parsed) {
        return ToolOutcome::err_class(ToolErrorClass::Args, message);
    }
    let mut metadata = json!({
        "url": raw_url,
        "format": format.as_str(),
    });
    if let Some(timeout_value) = args.get("timeout").filter(|value| !value.is_null())
        && let Some(object) = metadata.as_object_mut()
    {
        object.insert("timeout".to_string(), timeout_value.clone());
    }
    let label = format!("GET {url}");
    if let Some(blocked) = crate::permissions::gate_with_metadata(
        ctx,
        "webfetch",
        &[url.to_string()],
        &label,
        Some(metadata.clone()),
    )
    .await
    {
        return blocked;
    }
    match tokio::time::timeout(
        Duration::from_secs_f64(timeout),
        fetch_and_convert(ctx, url, format, &metadata),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => ToolOutcome::err_class(ToolErrorClass::Timeout, "Request timed out"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::{
        PermissionAskError, PermissionAskInput, PermissionAsker, QuestionBroker, dispatch,
    };

    #[test]
    fn url_validation_matches_upstream_messages() {
        let http = reqwest::Url::parse("http://example.com/a").unwrap();
        assert!(assert_http_url(&http).is_ok());
        let https = reqwest::Url::parse("https://Example.com#top").unwrap();
        assert!(assert_http_url(&https).is_ok());
        let file = reqwest::Url::parse("file:///etc/passwd").unwrap();
        assert_eq!(
            assert_http_url(&file).unwrap_err(),
            "URL must use http:// or https://"
        );
        let ftp = reqwest::Url::parse("ftp://example.com/").unwrap();
        assert_eq!(
            assert_http_url(&ftp).unwrap_err(),
            "URL must use http:// or https://"
        );
        let creds = reqwest::Url::parse("https://user@example.com/").unwrap();
        assert_eq!(
            assert_http_url(&creds).unwrap_err(),
            "URL must not include credentials"
        );
        let password = reqwest::Url::parse("https://user:secret@example.com/").unwrap();
        assert_eq!(
            assert_http_url(&password).unwrap_err(),
            "URL must not include credentials"
        );
    }

    #[test]
    fn input_schema_defaults_and_bounds() {
        assert_eq!(parse_format(&json!({})).unwrap(), Format::Markdown);
        assert_eq!(
            parse_format(&json!({"format": "text"})).unwrap(),
            Format::Text
        );
        assert_eq!(
            parse_format(&json!({"format": "html"})).unwrap(),
            Format::Html
        );
        assert!(parse_format(&json!({"format": "pdf"})).is_err());
        assert!(parse_format(&json!({"format": 1})).is_err());
        assert_eq!(parse_timeout(&json!({})).unwrap(), DEFAULT_TIMEOUT_SECONDS);
        assert_eq!(parse_timeout(&json!({"timeout": 1})).unwrap(), 1.0);
        assert_eq!(
            parse_timeout(&json!({"timeout": MAX_TIMEOUT_SECONDS})).unwrap(),
            MAX_TIMEOUT_SECONDS
        );
        assert!(parse_timeout(&json!({"timeout": 0})).is_err());
        assert!(parse_timeout(&json!({"timeout": -1})).is_err());
        assert!(parse_timeout(&json!({"timeout": MAX_TIMEOUT_SECONDS + 1.0})).is_err());
        assert!(parse_timeout(&json!({"timeout": "30"})).is_err());
        assert_eq!(
            Format::Markdown.accept_header(),
            "text/markdown;q=1.0, text/x-markdown;q=0.9, text/plain;q=0.8, text/html;q=0.7, */*;q=0.1"
        );
        assert_eq!(
            Format::Text.accept_header(),
            "text/plain;q=1.0, text/markdown;q=0.9, text/html;q=0.8, */*;q=0.1"
        );
        assert_eq!(
            Format::Html.accept_header(),
            "text/html;q=1.0, application/xhtml+xml;q=0.9, text/plain;q=0.8, text/markdown;q=0.7, */*;q=0.1"
        );
    }

    #[test]
    fn html_text_and_markdown_conversion() {
        let html = "<h1>Hello</h1><script>bad()</script><p>world <strong>wide</strong> <product-name>today</product-name></p><style>.bad {}</style>";
        assert_eq!(extract_text_from_html(html), "Helloworld wide today");
        assert_eq!(
            convert_html_to_markdown(html),
            "# Hello\n\nworld **wide** today"
        );
    }

    #[test]
    fn renders_headings_inline_links_images_breaks_and_rules() {
        let html = r#"<h2>Read <em>this</em></h2><p><a href="https://example.com/a (b)" title="Example">docs</a><br><img src="diagram.png" alt="a ] b"></p><hr><p><del>old</del></p>"#;
        assert_eq!(
            convert_html_to_markdown(html),
            "## Read *this*\n\n[docs](https://example.com/a%20\\(b\\) \"Example\")  \n![a \\] b](diagram.png)\n\n---\n\n~~old~~"
        );
    }

    #[test]
    fn renders_inline_and_fenced_code_safely() {
        let html = "<p>Use <code>say(`hello`)</code> now.</p><pre><code class=\"language-ts\">const fence = ```\n&amp; stays decoded</code></pre>";
        assert_eq!(
            convert_html_to_markdown(html),
            "Use ``say(`hello`)`` now.\n\n~~~ts\nconst fence = ```\n& stays decoded\n~~~"
        );
    }

    #[test]
    fn renders_nested_lists_blockquotes_and_tables() {
        let lists = r#"<ol start="3"><li>alpha<ul><li>nested <strong>item</strong></li></ul></li><li><p>beta first</p><p>beta second</p></li></ol>"#;
        assert_eq!(
            convert_html_to_markdown(lists),
            "3. alpha\n\n   - nested **item**\n\n4. beta first\n\n   beta second"
        );
        let quote_table = r#"<blockquote><p>quoted <em>text</em></p><ul><li>point</li></ul></blockquote><table><thead><tr><th>Name</th><th>Value</th></tr></thead><tbody><tr><td>one</td><td><code>1</code></td></tr></tbody></table>"#;
        assert_eq!(
            convert_html_to_markdown(quote_table),
            "> quoted *text*\n\n> - point\n\n| Name | Value |\n| --- | --- |\n| one | `1` |"
        );
        let table_cells = r#"<table><tr><td>x<br>y</td><td><code>a|b</code></td><td><p>first</p><p>second</p></td></tr></table>"#;
        assert_eq!(
            convert_html_to_markdown(table_cells),
            "| x y | `a\\|b` | first second |\n| --- | --- | --- |"
        );
        let spans = r#"<table><tr><th colspan="2">Group</th></tr><tr><td>A</td><td rowspan="2">Shared</td></tr><tr><td>B</td></tr></table>"#;
        assert_eq!(convert_html_to_markdown(spans), "Group\n\nA | Shared\n\nB");
    }

    #[test]
    fn decodes_entities_and_omits_active_hidden_and_closed_details_content() {
        let html = "<p>alpha\n  <span>&amp; beta</span> <unknown>caf&eacute;</unknown>&nbsp;gamma 😀</p><p>delta</p>";
        assert_eq!(
            convert_html_to_markdown(html),
            "alpha & beta café\u{a0}gamma 😀\n\ndelta"
        );
        let omitted = "<p>before <script><b>bad</b></script><style>bad</style><noscript>bad</noscript><iframe>bad</iframe><object>bad</object><embed src=\"bad\"><meta content=\"bad\"><link href=\"bad\"><template>bad</template> after</p>";
        assert_eq!(convert_html_to_markdown(omitted), "before after");
        let hidden = "<head><title>noise</title></head><body><p>visible</p><div hidden>hidden</div><div aria-hidden=\"true\">aria</div><div aria-hidden=\"false\">shown</div></body>";
        assert_eq!(convert_html_to_markdown(hidden), "visible\n\nshown");
        let details = "<details><summary>Closed</summary><p>secret</p></details><details open><summary>Open</summary><p>visible</p></details>";
        assert_eq!(
            convert_html_to_markdown(details),
            "Closed\n\nOpen\n\nvisible"
        );
    }

    #[test]
    fn escapes_markdown_structure_and_bounds_output() {
        let escaped =
            convert_html_to_markdown("<p># heading</p><p>1. item</p><p>---</p><p>a | b</p>");
        assert_eq!(escaped, "\\# heading\n\n1\\. item\n\n\\---\n\na \\| b");
        let output = convert_html_to_markdown(&"x".repeat(MAX_RESPONSE_BYTES));
        assert_eq!(output.len(), MAX_MARKDOWN_BYTES - 64 * 1024);
        let budget = MAX_MARKDOWN_BYTES - 64 * 1024;
        let fitting = format!("aa{}", "😀".repeat((budget - 2) / 4));
        assert_eq!(convert_html_to_markdown(&fitting), fitting);
        let truncated = convert_html_to_markdown(&format!("{fitting}😀"));
        assert_eq!(truncated, fitting);
    }

    #[test]
    fn webfetch_site_patterns_match_upstream() {
        assert_eq!(
            crate::permissions::webfetch_site("https://example.com/a/b?x=1#top"),
            vec![
                "https://example.com".to_string(),
                "https://example.com/*".to_string()
            ]
        );
        assert_eq!(
            crate::permissions::webfetch_site("http://localhost:3000/private"),
            vec![
                "http://localhost:3000".to_string(),
                "http://localhost:3000/*".to_string()
            ]
        );
        assert!(crate::permissions::webfetch_site("https://*").is_empty());
    }

    #[derive(Clone, Debug, PartialEq)]
    struct PermCall {
        action: String,
        resources: Vec<String>,
        save: Option<Vec<String>>,
        metadata: Option<Value>,
    }

    #[derive(Default)]
    struct PermissionLog {
        asserted: Mutex<Vec<PermCall>>,
        checked: Mutex<Vec<PermCall>>,
        denied: Mutex<HashSet<String>>,
    }

    impl PermissionLog {
        fn call(input: &PermissionAskInput) -> PermCall {
            PermCall {
                action: input.action.clone(),
                resources: input.resources.clone(),
                save: input.save.clone(),
                metadata: input.metadata.clone(),
            }
        }

        fn assert_count(&self) -> usize {
            self.asserted.lock().unwrap().len()
        }

        fn check_count(&self) -> usize {
            self.checked.lock().unwrap().len()
        }
    }

    struct FakeAsker {
        log: Arc<PermissionLog>,
    }

    impl PermissionAsker for FakeAsker {
        fn assert_permission<'a>(
            &'a self,
            input: PermissionAskInput,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>,
        > {
            let denied = input
                .resources
                .iter()
                .any(|resource| self.log.denied.lock().unwrap().contains(resource));
            let action = input.action.clone();
            let resources = input.resources.clone();
            self.log
                .asserted
                .lock()
                .unwrap()
                .push(PermissionLog::call(&input));
            Box::pin(async move {
                if denied {
                    Err(PermissionAskError::Blocked {
                        message: format!("Permission denied: {action}"),
                        rules: Vec::new(),
                        permission: action,
                        resources,
                    })
                } else {
                    Ok(())
                }
            })
        }

        fn assert_not_denied<'a>(
            &'a self,
            input: PermissionAskInput,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), PermissionAskError>> + Send + 'a>,
        > {
            let denied = input
                .resources
                .iter()
                .any(|resource| self.log.denied.lock().unwrap().contains(resource));
            let action = input.action.clone();
            let resources = input.resources.clone();
            self.log
                .checked
                .lock()
                .unwrap()
                .push(PermissionLog::call(&input));
            Box::pin(async move {
                if denied {
                    Err(PermissionAskError::Blocked {
                        message: format!("Permission denied: {action}"),
                        rules: Vec::new(),
                        permission: action,
                        resources,
                    })
                } else {
                    Ok(())
                }
            })
        }

        fn is_action_denied<'a>(
            &'a self,
            _session_id: &'a str,
            _agent: Option<String>,
            _action: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, PermissionAskError>> + Send + 'a>,
        > {
            Box::pin(async { Ok(false) })
        }
    }

    fn fetch_context(workspace: &std::path::Path, log: Arc<PermissionLog>) -> ToolContext {
        ToolContext::new(workspace, "webfetch-chat", Arc::new(QuestionBroker::new()))
            .with_scope("developer")
            .with_permission_asker(Some(Arc::new(FakeAsker { log })))
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        path: String,
        headers: HashMap<String, String>,
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        omit_content_length: bool,
        delay_ms: Option<u64>,
    }

    impl MockResponse {
        fn text(body: &str) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: body.as_bytes().to_vec(),
                omit_content_length: false,
                delay_ms: None,
            }
        }

        fn html(body: &str) -> Self {
            Self {
                status: 200,
                headers: vec![(
                    "Content-Type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                )],
                body: body.as_bytes().to_vec(),
                omit_content_length: false,
                delay_ms: None,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: Vec::new(),
                omit_content_length: false,
                delay_ms: None,
            }
        }

        fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }

        fn body_bytes(mut self, body: Vec<u8>) -> Self {
            self.body = body;
            self
        }

        fn without_content_length(mut self) -> Self {
            self.omit_content_length = true;
            self
        }

        fn delay(mut self, delay_ms: u64) -> Self {
            self.delay_ms = Some(delay_ms);
            self
        }
    }

    struct MockServer {
        url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl MockServer {
        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn find_header_end(buffer: &[u8]) -> Option<usize> {
        buffer.windows(4).position(|window| window == b"\r\n\r\n")
    }

    async fn spawn_mock_server<F>(handler: F) -> MockServer
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let request_log = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = request_log.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 16 * 1024];
                    let mut read = 0usize;
                    let header_end = loop {
                        if let Some(position) = find_header_end(&buffer[..read]) {
                            break position;
                        }
                        if read >= buffer.len() {
                            return;
                        }
                        match stream.read(&mut buffer[read..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(count) => read += count,
                        }
                    };
                    let request_text = String::from_utf8_lossy(&buffer[..header_end]);
                    let mut lines = request_text.split("\r\n");
                    let path = lines
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((key, value)) = line.split_once(':') {
                            headers
                                .insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
                        }
                    }
                    let request = RecordedRequest { path, headers };
                    requests.lock().unwrap().push(request.clone());
                    let response = handler(&request);
                    if let Some(delay) = response.delay_ms {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    let reason = match response.status {
                        200 => "OK",
                        301 => "Moved Permanently",
                        302 => "Found",
                        307 => "Temporary Redirect",
                        308 => "Permanent Redirect",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Status",
                    };
                    let mut raw = format!(
                        "HTTP/1.1 {} {}\r\nConnection: close\r\n",
                        response.status, reason
                    );
                    let has_content_length = response
                        .headers
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
                    if !response.omit_content_length && !has_content_length {
                        raw.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
                    }
                    for (name, value) in &response.headers {
                        raw.push_str(&format!("{name}: {value}\r\n"));
                    }
                    raw.push_str("\r\n");
                    let mut bytes = raw.into_bytes();
                    bytes.extend_from_slice(&response.body);
                    let _ = stream.write_all(&bytes).await;
                    let _ = stream.flush().await;
                });
            }
        });
        MockServer {
            url: format!("http://{addr}"),
            requests,
            task,
        }
    }

    #[tokio::test]
    async fn dispatch_default_markdown_text_and_html_formats() {
        let server = spawn_mock_server(|request| match request.path.as_str() {
            "/markdown" => MockResponse::html("<h1>Hello</h1><p>world</p><script>bad()</script>"),
            "/text" => MockResponse::html("<h1>Hello</h1><p>world</p><script>bad()</script>"),
            "/html" => MockResponse::html("<h1>Hello</h1>"),
            _ => MockResponse::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());

        let markdown = dispatch(
            "webfetch",
            &json!({"url": format!("{}/markdown#section", server.url)}),
            &ctx,
        )
        .await;
        assert!(!markdown.is_error, "{}", markdown.content);
        assert_eq!(markdown.content, "# Hello\n\nworld");
        assert_eq!(
            markdown.metadata.as_ref().unwrap()["contentType"],
            "text/html; charset=utf-8"
        );

        let text = dispatch(
            "webfetch",
            &json!({"url": format!("{}/text", server.url), "format": "text", "timeout": 4}),
            &ctx,
        )
        .await;
        assert!(!text.is_error, "{}", text.content);
        assert_eq!(text.content, "Helloworld");

        let html = dispatch(
            "webfetch",
            &json!({"url": format!("{}/html", server.url), "format": "html"}),
            &ctx,
        )
        .await;
        assert!(!html.is_error, "{}", html.content);
        assert_eq!(html.content, "<h1>Hello</h1>");

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0].headers.get("accept").map(String::as_str),
            Some(Format::Markdown.accept_header())
        );
        assert_eq!(
            requests[1].headers.get("accept").map(String::as_str),
            Some(Format::Text.accept_header())
        );
        assert_eq!(
            requests[2].headers.get("accept").map(String::as_str),
            Some(Format::Html.accept_header())
        );
        for request in &requests {
            assert_eq!(
                request.headers.get("user-agent").map(String::as_str),
                Some(OPENCODE_USER_AGENT)
            );
            assert_eq!(
                request.headers.get("accept-language").map(String::as_str),
                Some("en-US,en;q=0.9")
            );
            assert!(!request.headers.contains_key("sec-fetch-mode"));
        }
        let asserted = log.asserted.lock().unwrap().clone();
        assert_eq!(asserted.len(), 3);
        assert_eq!(
            asserted[0].resources,
            vec![format!("{}/markdown", server.url)]
        );
        let origin = server.url.clone();
        assert_eq!(
            asserted[0].save,
            Some(vec![origin.clone(), format!("{origin}/*")])
        );
        assert_eq!(
            asserted[0].metadata,
            Some(json!({"url": format!("{}/markdown#section", server.url), "format": "markdown"}))
        );
        assert_eq!(
            asserted[1].metadata,
            Some(json!({"url": format!("{}/text", server.url), "format": "text", "timeout": 4}))
        );
    }

    #[tokio::test]
    async fn dispatch_follows_redirects_and_checks_each_hop() {
        let server = spawn_mock_server(|request| match request.path.as_str() {
            "/redirect" => MockResponse::status(302).header("Location", "/target"),
            "/target" => MockResponse::text("redirected"),
            _ => MockResponse::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());
        let start = format!("{}/redirect", server.url);
        let target = format!("{}/target", server.url);

        let outcome = dispatch("webfetch", &json!({"url": start}), &ctx).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.content, "redirected");
        assert_eq!(server.request_count(), 2);
        let asserted = log.asserted.lock().unwrap().clone();
        assert_eq!(asserted.len(), 1);
        assert_eq!(asserted[0].resources, vec![start.clone()]);
        let checked = log.checked.lock().unwrap().clone();
        assert_eq!(checked.len(), 1);
        assert_eq!(checked[0].action, "webfetch");
        assert_eq!(checked[0].resources, vec![target.clone()]);
        assert_eq!(
            checked[0].metadata,
            Some(json!({"url": target, "format": "markdown"}))
        );
    }

    #[tokio::test]
    async fn dispatch_stops_redirect_when_target_is_denied() {
        let server = spawn_mock_server(|request| match request.path.as_str() {
            "/start" => MockResponse::status(302)
                .header("Location", "http://169.254.169.254/latest/meta-data"),
            _ => MockResponse::text("should not run"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        log.denied
            .lock()
            .unwrap()
            .insert("http://169.254.169.254/latest/meta-data".to_string());
        let ctx = fetch_context(dir.path(), log.clone());
        let outcome = dispatch(
            "webfetch",
            &json!({"url": format!("{}/start", server.url), "format": "text"}),
            &ctx,
        )
        .await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("Permission denied: webfetch"),
            "{}",
            outcome.content
        );
        assert_eq!(server.request_count(), 1);
        assert_eq!(log.assert_count(), 1);
        assert_eq!(
            log.checked.lock().unwrap()[0].resources,
            vec!["http://169.254.169.254/latest/meta-data".to_string()]
        );
    }

    #[tokio::test]
    async fn dispatch_rejects_redirect_loops_and_bad_schemes() {
        let server = spawn_mock_server(|request| match request.path.as_str() {
            "/loop" => MockResponse::status(307).header("Location", "/loop"),
            "/bad" => MockResponse::status(301).header("Location", "file:///etc/passwd"),
            _ => MockResponse::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());

        let loop_outcome = dispatch(
            "webfetch",
            &json!({"url": format!("{}/loop", server.url), "format": "text"}),
            &ctx,
        )
        .await;
        assert!(loop_outcome.is_error, "{}", loop_outcome.content);
        assert_eq!(loop_outcome.content, "Too many redirects (more than 10)");
        assert_eq!(server.request_count(), 11);
        assert_eq!(log.check_count(), 10);

        let before = server.request_count();
        let checks_before = log.check_count();
        let bad = dispatch(
            "webfetch",
            &json!({"url": format!("{}/bad", server.url), "format": "text"}),
            &ctx,
        )
        .await;
        assert!(bad.is_error, "{}", bad.content);
        assert_eq!(bad.content, "URL must use http:// or https://");
        assert_eq!(server.request_count(), before + 1);
        assert_eq!(log.check_count(), checks_before);
    }

    #[tokio::test]
    async fn dispatch_rejects_credentials_and_non_http_before_network() {
        let server = spawn_mock_server(|_| MockResponse::text("ok")).await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());

        let outcome = dispatch(
            "webfetch",
            &json!({"url": format!("{}/x", server.url), "format": "text"}),
            &ctx,
        )
        .await;
        assert!(!outcome.is_error, "{}", outcome.content);
        let request_count = server.request_count();
        log.asserted.lock().unwrap().clear();

        let creds_url = server.url.replacen("http://", "http://user:pass@", 1) + "/creds";
        let creds = dispatch(
            "webfetch",
            &json!({"url": creds_url, "format": "text"}),
            &ctx,
        )
        .await;
        assert!(creds.is_error, "{}", creds.content);
        assert_eq!(creds.content, "URL must not include credentials");

        let file = dispatch(
            "webfetch",
            &json!({"url": "file:///etc/passwd", "format": "text"}),
            &ctx,
        )
        .await;
        assert!(file.is_error, "{}", file.content);
        assert_eq!(file.content, "URL must use http:// or https://");

        let bad_format = dispatch(
            "webfetch",
            &json!({"url": format!("{}/x", server.url), "format": "pdf"}),
            &ctx,
        )
        .await;
        assert!(bad_format.is_error, "{}", bad_format.content);
        assert!(bad_format.content.contains("format"));

        let zero_timeout = dispatch(
            "webfetch",
            &json!({"url": format!("{}/x", server.url), "timeout": 0}),
            &ctx,
        )
        .await;
        assert!(zero_timeout.is_error, "{}", zero_timeout.content);
        assert!(zero_timeout.content.contains("timeout"));

        assert_eq!(server.request_count(), request_count);
        assert_eq!(log.assert_count(), 0);
        assert_eq!(log.check_count(), 0);
    }

    #[tokio::test]
    async fn dispatch_handles_cloudflare_challenge_and_status_errors() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let server = spawn_mock_server({
            let attempts = attempts.clone();
            move |request| match request.path.as_str() {
                "/cf" => {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        MockResponse::status(403)
                            .header("cf-mitigated", "challenge")
                            .body_bytes(b"challenge".to_vec())
                    } else {
                        MockResponse::text("ok")
                    }
                }
                "/forbidden" => MockResponse::status(403).body_bytes(b"forbidden".to_vec()),
                _ => MockResponse::status(404),
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());

        let cf = dispatch(
            "webfetch",
            &json!({"url": format!("{}/cf", server.url), "format": "text"}),
            &ctx,
        )
        .await;
        assert!(!cf.is_error, "{}", cf.content);
        assert_eq!(cf.content, "ok");
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers.get("user-agent").map(String::as_str),
            Some(OPENCODE_USER_AGENT)
        );
        assert_eq!(
            requests[1].headers.get("user-agent").map(String::as_str),
            Some("opencode")
        );

        let url = format!("{}/forbidden", server.url);
        let forbidden = dispatch("webfetch", &json!({"url": url}), &ctx).await;
        assert!(forbidden.is_error, "{}", forbidden.content);
        assert_eq!(
            forbidden.content,
            format!("StatusCode: non 2xx status code (403 GET {url})")
        );
        assert_eq!(server.request_count(), 3);
    }

    #[tokio::test]
    async fn dispatch_rejects_unsupported_content_types_and_oversized_bodies() {
        let oversized = format!("x{}", "x".repeat(MAX_RESPONSE_BYTES));
        let server = spawn_mock_server(move |request| match request.path.as_str() {
            "/image" => MockResponse::status(200)
                .header("Content-Type", "image/png")
                .body_bytes(b"png".to_vec()),
            "/pdf" => MockResponse::status(200)
                .header("Content-Type", "application/pdf")
                .body_bytes(b"pdf".to_vec()),
            "/declared" => MockResponse::status(200)
                .header("Content-Type", "text/plain")
                .header("Content-Length", &(MAX_RESPONSE_BYTES + 1).to_string())
                .body_bytes(b"small".to_vec()),
            "/streamed" => MockResponse::text(&oversized).without_content_length(),
            _ => MockResponse::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());

        let image = dispatch(
            "webfetch",
            &json!({"url": format!("{}/image", server.url)}),
            &ctx,
        )
        .await;
        assert!(image.is_error, "{}", image.content);
        assert_eq!(
            image.content,
            "Unsupported fetched image content type: image/png"
        );

        let pdf = dispatch(
            "webfetch",
            &json!({"url": format!("{}/pdf", server.url)}),
            &ctx,
        )
        .await;
        assert!(pdf.is_error, "{}", pdf.content);
        assert_eq!(
            pdf.content,
            "Unsupported fetched file content type: application/pdf"
        );

        let too_large = format!(
            "Response too large (exceeds {} byte limit)",
            MAX_RESPONSE_BYTES
        );
        let declared = dispatch(
            "webfetch",
            &json!({"url": format!("{}/declared", server.url)}),
            &ctx,
        )
        .await;
        assert!(declared.is_error, "{}", declared.content);
        assert_eq!(declared.content, too_large);

        let streamed = dispatch(
            "webfetch",
            &json!({"url": format!("{}/streamed", server.url)}),
            &ctx,
        )
        .await;
        assert!(streamed.is_error, "{}", streamed.content);
        assert_eq!(streamed.content, too_large);
    }

    #[tokio::test]
    async fn dispatch_times_out_stalled_requests() {
        let server = spawn_mock_server(|request| match request.path.as_str() {
            "/slow" => MockResponse::text("late").delay(2_000),
            _ => MockResponse::status(404),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(PermissionLog::default());
        let ctx = fetch_context(dir.path(), log.clone());
        let started = std::time::Instant::now();
        let outcome = dispatch(
            "webfetch",
            &json!({
                "url": format!("{}/slow", server.url),
                "format": "text",
                "timeout": 0.15
            }),
            &ctx,
        )
        .await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.content, "Request timed out");
        assert_eq!(outcome.class, Some(ToolErrorClass::Timeout));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(server.request_count(), 1);
    }
}
