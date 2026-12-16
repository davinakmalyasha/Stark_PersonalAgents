use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::truncate::{MAX_TOOL_BYTES, spill_full_output, truncate_with_spill};
use crate::{ToolContext, ToolErrorClass, ToolOutcome};

const MAX_SNAPSHOT_CHARS: usize = MAX_TOOL_BYTES;
const DEFAULT_WAIT_MS: u64 = 5_000;

/// Failure from the attached desktop-browser request path (`experimental.browser`
/// command/result). `not_attached` means no live desktop attachment for the
/// session, so `browser_act` falls back to the native CLI browser.
#[derive(Debug, Clone)]
pub struct BrowserDesktopError {
    pub not_attached: bool,
    pub message: String,
    pub code: Option<String>,
}

impl BrowserDesktopError {
    pub fn not_attached() -> Self {
        Self {
            not_attached: true,
            message: "No desktop browser is attached to this session.".to_string(),
            code: None,
        }
    }

    pub fn failed(message: impl Into<String>, code: Option<String>) -> Self {
        Self {
            not_attached: false,
            message: message.into(),
            code,
        }
    }
}

/// Bridge from the `browser_act` tool to the server's attached desktop
/// browser request state machine (`experimental.browser` RPC). Implemented by
/// the server; tests may inject one on [`ToolContext`].
pub trait BrowserDesktopBridge: Send + Sync {
    /// Whether the session currently has an attached desktop connection.
    fn attached<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

    /// Issues one `Browser.Command` on the attached desktop and settles with
    /// the `Browser.Result` JSON (`{ value, files }`).
    fn request<'a>(
        &'a self,
        session_id: &'a str,
        command: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, BrowserDesktopError>> + Send + 'a>>;
}

fn global_bridge_slot() -> &'static Mutex<Option<Arc<dyn BrowserDesktopBridge>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<dyn BrowserDesktopBridge>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn set_browser_desktop_bridge(bridge: Option<Arc<dyn BrowserDesktopBridge>>) {
    *global_bridge_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = bridge;
}

fn desktop_bridge(ctx: &ToolContext) -> Option<Arc<dyn BrowserDesktopBridge>> {
    if let Some(bridge) = &ctx.browser_desktop {
        return Some(bridge.clone());
    }
    global_bridge_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn desktop_error_outcome(error: BrowserDesktopError) -> ToolOutcome {
    let class = match error.code.as_deref() {
        Some("timeout") => ToolErrorClass::Timeout,
        Some("disconnected") => ToolErrorClass::Transport,
        _ => ToolErrorClass::Tool,
    };
    ToolOutcome::err_class(class, error.message)
}

#[allow(clippy::result_large_err)]
async fn desktop_request(
    bridge: &Arc<dyn BrowserDesktopBridge>,
    ctx: &ToolContext,
    command: Value,
) -> Result<Value, ToolOutcome> {
    match bridge.request(&ctx.chat_id, command).await {
        Ok(result) => Ok(result.get("value").cloned().unwrap_or(Value::Null)),
        Err(error) => Err(desktop_error_outcome(error)),
    }
}

#[allow(clippy::result_large_err)]
async fn desktop_request_full(
    bridge: &Arc<dyn BrowserDesktopBridge>,
    ctx: &ToolContext,
    command: Value,
) -> Result<Value, ToolOutcome> {
    bridge
        .request(&ctx.chat_id, command)
        .await
        .map_err(desktop_error_outcome)
}

#[allow(clippy::result_large_err)]
async fn desktop_tab_id(
    bridge: &Arc<dyn BrowserDesktopBridge>,
    ctx: &ToolContext,
) -> Result<String, ToolOutcome> {
    let state = desktop_request(bridge, ctx, json!({"type": "tabs.list"})).await?;
    if let Some(focused) = state
        .get("focusedTabID")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Ok(focused.to_string());
    }
    if let Some(id) = state
        .get("tabs")
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|tab| tab.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Ok(id.to_string());
    }
    let opened = desktop_request(bridge, ctx, json!({"type": "tabs.open"})).await?;
    opened
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            ToolOutcome::err_class(
                ToolErrorClass::Tool,
                "Desktop browser did not return a tab ID.",
            )
        })
}

fn is_ref_selector(selector: &str) -> bool {
    let trimmed = selector.trim().strip_prefix('@').unwrap_or(selector.trim());
    let mut chars = trimmed.chars();
    if chars.next() != Some('e') {
        return false;
    }
    let rest: String = chars.collect();
    !rest.is_empty() && !rest.starts_with('0') && rest.chars().all(|ch| ch.is_ascii_digit())
}

fn selector_literal(selector: &str) -> String {
    serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string())
}

#[allow(clippy::result_large_err)]
async fn desktop_evaluate(
    bridge: &Arc<dyn BrowserDesktopBridge>,
    ctx: &ToolContext,
    tab_id: &str,
    selector: Option<&str>,
    ref_script: impl Fn(&str) -> String,
    page_script: impl Fn(&str) -> String,
) -> Result<Value, ToolOutcome> {
    if let Some(selector) = selector.filter(|selector| is_ref_selector(selector)) {
        desktop_request(
            bridge,
            ctx,
            json!({
                "type": "evaluate",
                "tabID": tab_id,
                "ref": selector,
                "script": ref_script(selector),
            }),
        )
        .await
    } else {
        let script = page_script(selector.unwrap_or(""));
        desktop_request(
            bridge,
            ctx,
            json!({
                "type": "evaluate",
                "tabID": tab_id,
                "script": script,
            }),
        )
        .await
    }
}

async fn desktop_action(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    action: &str,
    args: &Value,
) -> Option<ToolOutcome> {
    match action {
        "navigate" => Some(desktop_navigate(ctx, bridge, args).await),
        "click" => Some(desktop_click(ctx, bridge, args).await),
        "fill" => Some(desktop_fill(ctx, bridge, args).await),
        "type" => Some(desktop_type(ctx, bridge, args).await),
        "press" => Some(desktop_press(ctx, bridge, args).await),
        "extract" => desktop_extract(ctx, bridge, args).await,
        "screenshot" => Some(desktop_screenshot(ctx, bridge, args).await),
        "close" => Some(desktop_close(ctx, bridge).await),
        _ => None,
    }
}

async fn desktop_navigate(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> ToolOutcome {
    let raw_url = required(args, "url");
    if raw_url.trim().is_empty() {
        return ToolOutcome::err("Error: browser_act navigate requires url");
    }
    let url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.to_string()
    } else {
        format!("https://{raw_url}")
    };
    if let Err(error) = crate::ds_web::validate_public_url(&url).await {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let tab = match desktop_request(bridge, ctx, json!({"type": "tabs.open", "url": url})).await {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let Some(tab_id) = tab.get("id").and_then(Value::as_str) else {
        return ToolOutcome::err_class(
            ToolErrorClass::Tool,
            "Desktop browser did not return a tab ID.",
        );
    };
    let snapshot = match desktop_request(
        bridge,
        ctx,
        json!({
            "type": "snapshot",
            "tabID": tab_id,
            "interactive": true,
            "maxChars": MAX_SNAPSHOT_CHARS,
        }),
    )
    .await
    {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let title = snapshot
        .get("tab")
        .and_then(|tab| tab.get("title"))
        .or_else(|| tab.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let content: String = snapshot
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(MAX_SNAPSHOT_CHARS)
        .collect();
    ToolOutcome::ok(format!(
        "[BROWSER] {url}\nTitle: {title}\n\nAccessibility Tree:\n{content}"
    ))
}

async fn desktop_click(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> ToolOutcome {
    let selector = required(args, "selector");
    let tab_id = match desktop_tab_id(bridge, ctx).await {
        Ok(id) => id,
        Err(outcome) => return outcome,
    };
    let result = if is_ref_selector(selector) {
        desktop_request(
            bridge,
            ctx,
            json!({"type": "click", "tabID": tab_id, "ref": selector}),
        )
        .await
    } else {
        let literal = selector_literal(selector);
        desktop_request(
            bridge,
            ctx,
            json!({
                "type": "evaluate",
                "tabID": tab_id,
                "script": format!(
                    "(() => {{ const el = document.querySelector({literal}); if (!el) return false; el.click(); return true; }})()"
                ),
            }),
        )
        .await
    };
    match result {
        Ok(Value::Bool(false)) => ToolOutcome::err_class(
            ToolErrorClass::Tool,
            format!("No element matches selector {selector}."),
        ),
        Ok(_) => ToolOutcome::ok(format!("Clicked {selector}")),
        Err(outcome) => outcome,
    }
}

async fn desktop_fill(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> ToolOutcome {
    let selector = required(args, "selector");
    let text = required(args, "text");
    let tab_id = match desktop_tab_id(bridge, ctx).await {
        Ok(id) => id,
        Err(outcome) => return outcome,
    };
    let result = if is_ref_selector(selector) {
        desktop_request(
            bridge,
            ctx,
            json!({"type": "fill", "tabID": tab_id, "ref": selector, "text": text}),
        )
        .await
    } else {
        let literal = selector_literal(selector);
        let text_literal = selector_literal(text);
        desktop_request(
            bridge,
            ctx,
            json!({
                "type": "evaluate",
                "tabID": tab_id,
                "script": format!(
                    "(() => {{ const el = document.querySelector({literal}); if (!el) return false; el.focus(); el.value = {text_literal}; el.dispatchEvent(new Event(\"input\", {{bubbles: true}})); el.dispatchEvent(new Event(\"change\", {{bubbles: true}})); return true; }})()"
                ),
            }),
        )
        .await
    };
    match result {
        Ok(Value::Bool(false)) => ToolOutcome::err_class(
            ToolErrorClass::Tool,
            format!("No element matches selector {selector}."),
        ),
        Ok(_) => ToolOutcome::ok(format!("Filled {selector}")),
        Err(outcome) => outcome,
    }
}

async fn desktop_type(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> ToolOutcome {
    let selector = required(args, "selector");
    let text = required(args, "text");
    let tab_id = match desktop_tab_id(bridge, ctx).await {
        Ok(id) => id,
        Err(outcome) => return outcome,
    };
    let text_literal = selector_literal(text);
    let result = desktop_evaluate(
        bridge,
        ctx,
        &tab_id,
        if selector.trim().is_empty() { None } else { Some(selector) },
        |_| {
            format!(
                "(element) => {{ element.focus(); element.value = (element.value ?? \"\") + {text_literal}; element.dispatchEvent(new Event(\"input\", {{bubbles: true}})); return true; }}"
            )
        },
        |selector| {
            let lookup = if selector.is_empty() {
                "document.activeElement".to_string()
            } else {
                format!("document.querySelector({})", selector_literal(selector))
            };
            format!(
                "(() => {{ const el = {lookup}; if (!el) return false; el.focus(); el.value = (el.value ?? \"\") + {text_literal}; el.dispatchEvent(new Event(\"input\", {{bubbles: true}})); return true; }})()"
            )
        },
    )
    .await;
    match result {
        Ok(Value::Bool(false)) => ToolOutcome::err_class(
            ToolErrorClass::Tool,
            format!("No element matches selector {selector}."),
        ),
        Ok(_) => ToolOutcome::ok(format!("Typed into {selector}")),
        Err(outcome) => outcome,
    }
}

async fn desktop_press(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> ToolOutcome {
    let key = required(args, "key");
    let tab_id = match desktop_tab_id(bridge, ctx).await {
        Ok(id) => id,
        Err(outcome) => return outcome,
    };
    match desktop_request(
        bridge,
        ctx,
        json!({"type": "press", "tabID": tab_id, "key": key}),
    )
    .await
    {
        Ok(_) => ToolOutcome::ok(format!("Pressed {key}")),
        Err(outcome) => outcome,
    }
}

async fn desktop_extract(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> Option<ToolOutcome> {
    let what = args
        .get("what")
        .and_then(Value::as_str)
        .unwrap_or("text")
        .trim()
        .to_lowercase();
    if !matches!(what.as_str(), "text" | "html" | "value" | "title" | "url") {
        return None;
    }
    let selector = args
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if matches!(what.as_str(), "title" | "url") {
        let state = match desktop_request(bridge, ctx, json!({"type": "tabs.list"})).await {
            Ok(value) => value,
            Err(outcome) => return Some(outcome),
        };
        let tabs = state.get("tabs").and_then(Value::as_array);
        let focused = state
            .get("focusedTabID")
            .and_then(Value::as_str)
            .and_then(|id| {
                tabs.and_then(|tabs| {
                    tabs.iter()
                        .find(|tab| tab.get("id").and_then(Value::as_str) == Some(id))
                })
            })
            .or_else(|| tabs.and_then(|tabs| tabs.first()));
        let value = focused
            .and_then(|tab| tab.get(&what))
            .and_then(Value::as_str)
            .unwrap_or("");
        return Some(ToolOutcome::ok(value));
    }
    let tab_id = match desktop_tab_id(bridge, ctx).await {
        Ok(id) => id,
        Err(outcome) => return Some(outcome),
    };
    let result = desktop_evaluate(
        bridge,
        ctx,
        &tab_id,
        if selector.is_empty() { None } else { Some(selector) },
        |_| match what.as_str() {
            "html" => "(element) => element ? element.outerHTML : \"\"".to_string(),
            "value" => "(element) => element ? (element.value ?? \"\") : \"\"".to_string(),
            _ => "(element) => element ? (element.innerText ?? \"\") : \"\"".to_string(),
        },
        |_selector| {
            let lookup = if selector.is_empty() {
                "document.body".to_string()
            } else {
                format!("document.querySelector({})", selector_literal(selector))
            };
            match what.as_str() {
                "html" => format!(
                    "(() => {{ const el = {lookup}; return el ? el.outerHTML : \"\"; }})()"
                ),
                "value" => format!(
                    "(() => {{ const el = {lookup}; return el ? (el.value ?? \"\") : \"\"; }})()"
                ),
                _ => format!(
                    "(() => {{ const el = {lookup}; return el ? (el.innerText ?? \"\") : \"\"; }})()"
                ),
            }
        },
    )
    .await;
    Some(match result {
        Ok(Value::String(text)) => ToolOutcome::ok(text),
        Ok(Value::Null) => ToolOutcome::ok(""),
        Ok(other) => ToolOutcome::ok(other.to_string()),
        Err(outcome) => outcome,
    })
}

async fn desktop_screenshot(
    ctx: &ToolContext,
    bridge: &Arc<dyn BrowserDesktopBridge>,
    args: &Value,
) -> ToolOutcome {
    let path = match screenshot_path(ctx, args) {
        Ok(path) => path,
        Err(outcome) => return outcome,
    };
    let tab_id = match desktop_tab_id(bridge, ctx).await {
        Ok(id) => id,
        Err(outcome) => return outcome,
    };
    let result = match desktop_request_full(
        bridge,
        ctx,
        json!({"type": "screenshot", "tabID": tab_id, "fullPage": true}),
    )
    .await
    {
        Ok(value) => value,
        Err(outcome) => return outcome,
    };
    let file = result
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| files.first())
        .cloned();
    let Some(file) = file else {
        return ToolOutcome::err_class(
            ToolErrorClass::Tool,
            "Desktop browser returned no screenshot data.",
        );
    };
    let Some(data) = file.get("data").and_then(Value::as_str) else {
        return ToolOutcome::err_class(
            ToolErrorClass::Tool,
            "Desktop browser returned no screenshot data.",
        );
    };
    let bytes = match base64::engine::general_purpose::STANDARD
        .decode(data)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(data))
    {
        Ok(bytes) => bytes,
        Err(error) => {
            return ToolOutcome::err_class(
                ToolErrorClass::Tool,
                format!("Invalid screenshot data: {error}"),
            );
        }
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    if let Err(error) = std::fs::write(&path, &bytes) {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let path_text = path.to_string_lossy().to_string();
    ToolOutcome::ok(format!(
        "[SCREENSHOT] Saved to {path_text} ({} bytes)",
        bytes.len()
    ))
}

async fn desktop_close(ctx: &ToolContext, bridge: &Arc<dyn BrowserDesktopBridge>) -> ToolOutcome {
    let state = match desktop_request(bridge, ctx, json!({"type": "tabs.list"})).await {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    let ids: Vec<String> = state
        .get("tabs")
        .and_then(Value::as_array)
        .map(|tabs| {
            tabs.iter()
                .filter_map(|tab| tab.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    for id in ids {
        if let Err(outcome) =
            desktop_request(bridge, ctx, json!({"type": "tabs.close", "tabID": id})).await
        {
            return outcome;
        }
    }
    ToolOutcome::ok("Browser closed.")
}

/// Open a URL in the agent's browser and capture the visible page for the UI
/// pane. This is the same CLI the `browser_act` tool drives, so the screenshot
/// is the real browser state an agent would see. Local UI use allows loopback
/// previews; the tool's own SSRF guard still applies to model-driven actions.
pub async fn browser_preview(harness_root: &Path, url: &str) -> Result<Value, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Enter a URL to open.".to_string());
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("Only http:// and https:// URLs can be previewed.".to_string());
    }
    let open = raw_command(&["open", url], Duration::from_secs(30)).await;
    if let Some(error) = command_message(&open) {
        return Err(error);
    }
    // Give the page a beat to paint after the CLI reports the navigation.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let directory = harness_root.join(".deep_agents").join("scratch");
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let path = directory.join(format!(
        "browser_{}.png",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let shot = raw_command(
        &["screenshot", "--full", path.to_string_lossy().as_ref()],
        Duration::from_secs(20),
    )
    .await;
    if let Some(error) = command_message(&shot) {
        return Err(error);
    }
    if !path.is_file() {
        return Err("The browser did not produce a screenshot.".to_string());
    }
    let title = raw_command(&["get", "title"], Duration::from_secs(5)).await;
    let title = if command_message(&title).is_some()
        || title.to_lowercase().contains("empty")
        || title.to_lowercase().contains("error")
    {
        String::new()
    } else {
        title
    };
    let bytes = std::fs::metadata(&path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    Ok(serde_json::json!({
        "url": url,
        "title": title,
        "path": path.to_string_lossy(),
        "bytes": bytes,
    }))
}

fn command_message(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with("(timed out") || raw.starts_with("(error") {
        Some(raw.to_string())
    } else {
        None
    }
}

pub async fn browser_act(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("extract")
        .trim()
        .to_lowercase();
    if let Some(bridge) = desktop_bridge(ctx)
        && bridge.attached(&ctx.chat_id).await
        && let Some(outcome) = desktop_action(ctx, &bridge, action.as_str(), args).await
    {
        return outcome;
    }
    match action.as_str() {
        "navigate" => navigate(args).await,
        "click" => {
            command(
                &["click", required(args, "selector")],
                Duration::from_secs(15),
            )
            .await
        }
        "fill" => {
            command(
                &["fill", required(args, "selector"), required(args, "text")],
                Duration::from_secs(15),
            )
            .await
        }
        "type" => {
            command(
                &["type", required(args, "selector"), required(args, "text")],
                Duration::from_secs(15),
            )
            .await
        }
        "press" => command(&["press", required(args, "key")], Duration::from_secs(15)).await,
        "extract" => extract(args).await,
        "read" => read(ctx, args).await,
        "a11y" => a11y(ctx, args).await,
        "record" => record(ctx, args).await,
        "network" => network(ctx, args).await,
        "screenshot" => screenshot(ctx, args).await,
        "close" => {
            let _ = raw_command(&["close", "--all"], Duration::from_secs(10)).await;
            ToolOutcome::ok("Browser closed.")
        }
        other => ToolOutcome::err_class(
            ToolErrorClass::Args,
            format!(
                "Error: unknown browser_act action '{other}'. Valid: navigate, click, fill, type, press, extract, read, a11y, record, network, screenshot, close"
            ),
        ),
    }
}

async fn navigate(args: &Value) -> ToolOutcome {
    let url = required(args, "url");
    if url.trim().is_empty() {
        return ToolOutcome::err("Error: browser_act navigate requires url");
    }
    let url = if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        format!("https://{url}")
    };
    if let Err(error) = crate::ds_web::validate_public_url(&url).await {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let open = raw_command(&["open", &url], Duration::from_secs(30)).await;
    if open.starts_with("(timed out") {
        return ToolOutcome::err_class(ToolErrorClass::Timeout, open);
    }
    if open.starts_with("(error") {
        return ToolOutcome::err_class(ToolErrorClass::Transport, open);
    }
    let wait_ms = args
        .get("wait_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_WAIT_MS)
        .min(3_000);
    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    let snapshot = raw_command(
        &["snapshot", "-i", "--max-output", "51200"],
        Duration::from_secs(20),
    )
    .await;
    let title = raw_command(&["get", "title"], Duration::from_secs(5)).await;
    let title = if title.to_lowercase().contains("empty") || title.to_lowercase().contains("error")
    {
        String::new()
    } else {
        title
    };
    let snapshot: String = snapshot.chars().take(MAX_SNAPSHOT_CHARS).collect();
    ToolOutcome::ok(format!(
        "[BROWSER] {url}\nTitle: {title}\n\nAccessibility Tree:\n{snapshot}"
    ))
}

async fn extract(args: &Value) -> ToolOutcome {
    let what = args
        .get("what")
        .and_then(Value::as_str)
        .unwrap_or("text")
        .trim()
        .to_lowercase();
    if !matches!(
        what.as_str(),
        "text" | "html" | "value" | "title" | "url" | "attr"
    ) {
        return ToolOutcome::err(format!(
            "(invalid: '{what}'. Valid: attr, html, text, title, url, value)"
        ));
    }
    let selector = args.get("selector").and_then(Value::as_str).unwrap_or("");
    if matches!(what.as_str(), "title" | "url") {
        return command(&["get", &what], Duration::from_secs(5)).await;
    }
    let selector = if selector.trim().is_empty() {
        "body"
    } else {
        selector
    };
    command(&["get", &what, selector], Duration::from_secs(15)).await
}

async fn read(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    if let Some(url) = arg_str(args, "url")
        && let Err(error) = crate::ds_web::validate_public_url(url).await
    {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let mut payload = serde_json::Map::new();
    copy_str(args, &mut payload, "url");
    copy_str(args, &mut payload, "filter");
    copy_str(args, &mut payload, "llms");
    copy_bool(args, &mut payload, "outline");
    copy_bool(args, &mut payload, "raw");
    mcp_call(
        ctx,
        "agent_browser_read",
        Value::Object(payload),
        Duration::from_secs(90),
    )
    .await
}

async fn a11y(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    if let Some(url) = arg_str(args, "url")
        && let Err(error) = crate::ds_web::validate_public_url(url).await
    {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let mut payload = serde_json::Map::new();
    copy_str(args, &mut payload, "url");
    copy_str(args, &mut payload, "selector");
    copy_str(args, &mut payload, "tags");
    mcp_call(
        ctx,
        "agent_browser_a11y",
        Value::Object(payload),
        Duration::from_secs(90),
    )
    .await
}

async fn record(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let action = arg_str(args, "record_action")
        .unwrap_or("start")
        .to_ascii_lowercase();
    if action == "stop" {
        return mcp_call(
            ctx,
            "agent_browser_record_stop",
            Value::Object(serde_json::Map::new()),
            Duration::from_secs(30),
        )
        .await;
    }
    if !matches!(action.as_str(), "start" | "restart") {
        return ToolOutcome::err(format!(
            "Error: invalid record_action '{action}'. Use start, stop, or restart."
        ));
    }
    let Some(path) = arg_str(args, "path") else {
        return ToolOutcome::err("Error: record needs path (for example recordings/demo.webm)");
    };
    if path.trim().is_empty() {
        return ToolOutcome::err("Error: record needs a non-empty path");
    }
    let path = match crate::paths::resolve_workspace_path(&ctx.workspace, path) {
        Ok(path) => path,
        Err(error) => return ToolOutcome::err(format!("Error: {error}")),
    };
    let path_text = path.to_string_lossy().to_string();
    if let Some(url) = arg_str(args, "url")
        && let Err(error) = crate::ds_web::validate_public_url(url).await
    {
        return ToolOutcome::err(format!("Error: {error}"));
    }
    let mut payload = serde_json::Map::new();
    payload.insert("path".to_string(), Value::String(path_text));
    copy_str(args, &mut payload, "url");
    copy_bool(args, &mut payload, "cursor");
    copy_as(args, &mut payload, "contact_sheet", "contactSheet");
    copy_u64(args, &mut payload, "fps");
    let tool = if action == "restart" {
        "agent_browser_record_restart"
    } else {
        "agent_browser_record_start"
    };
    mcp_call(ctx, tool, Value::Object(payload), Duration::from_secs(30)).await
}

async fn network(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let action = arg_str(args, "network_action")
        .unwrap_or("requests")
        .to_ascii_lowercase();
    let mut payload = serde_json::Map::new();
    let tool = match action.as_str() {
        "requests" => {
            copy_str(args, &mut payload, "filter");
            copy_str(args, &mut payload, "method");
            copy_str(args, &mut payload, "status");
            copy_as(args, &mut payload, "resource_type", "type");
            "agent_browser_network_requests"
        }
        "request" => {
            let Some(request_id) = arg_str(args, "request_id") else {
                return ToolOutcome::err(
                    "Error: network_action=request needs request_id (from network_action=requests)",
                );
            };
            payload.insert(
                "requestId".to_string(),
                Value::String(request_id.to_string()),
            );
            "agent_browser_network_request"
        }
        "har_start" => "agent_browser_network_har_start",
        "har_stop" => {
            if let Some(path) = arg_str(args, "path") {
                match crate::paths::resolve_workspace_path(&ctx.workspace, path) {
                    Ok(path) => {
                        payload.insert(
                            "path".to_string(),
                            Value::String(path.to_string_lossy().to_string()),
                        );
                    }
                    Err(error) => return ToolOutcome::err(format!("Error: {error}")),
                }
            }
            "agent_browser_network_har_stop"
        }
        "route" => {
            let Some(url) = arg_str(args, "url") else {
                return ToolOutcome::err("Error: network_action=route needs url");
            };
            payload.insert("url".to_string(), Value::String(url.to_string()));
            copy_str(args, &mut payload, "body");
            copy_as(args, &mut payload, "resource_type", "resourceType");
            copy_as(args, &mut payload, "allow_origin", "allowOrigin");
            copy_bool(args, &mut payload, "abort");
            "agent_browser_network_route"
        }
        "unroute" => {
            copy_str(args, &mut payload, "url");
            "agent_browser_network_unroute"
        }
        other => {
            return ToolOutcome::err(format!(
                "Error: invalid network_action '{other}'. Use requests, request, har_start, har_stop, route, or unroute."
            ));
        }
    };
    mcp_call(ctx, tool, Value::Object(payload), Duration::from_secs(60)).await
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn copy_str(args: &Value, payload: &mut serde_json::Map<String, Value>, key: &str) {
    copy_as(args, payload, key, key);
}

fn copy_as(args: &Value, payload: &mut serde_json::Map<String, Value>, key: &str, dest: &str) {
    if let Some(value) = arg_str(args, key) {
        payload.insert(dest.to_string(), Value::String(value.to_string()));
    }
}

fn copy_bool(args: &Value, payload: &mut serde_json::Map<String, Value>, key: &str) {
    if let Some(value) = args.get(key).and_then(Value::as_bool) {
        payload.insert(key.to_string(), Value::Bool(value));
    }
}

fn copy_u64(args: &Value, payload: &mut serde_json::Map<String, Value>, key: &str) {
    if let Some(value) = args.get(key).and_then(Value::as_u64) {
        payload.insert(key.to_string(), Value::from(value));
    }
}

/// Run one MCP tool without a persistent stdio session and render its text
/// content. This is what makes 0.41's `mcp call` useful here: `browser_act`
/// already spawns one short process per action, so no daemon lifecycle changes.
/// Large outputs use Pi-class truncation (50KB / 2000 lines, head + tail with
/// counts) and the full output is spilled to scratch so the marker can point
/// the agent at it instead of hiding data.
async fn mcp_call(ctx: &ToolContext, tool: &str, args: Value, timeout: Duration) -> ToolOutcome {
    let json = args.to_string();
    let raw = raw_command(&["mcp", "call", tool, json.as_str()], timeout).await;
    render_mcp_result(&ctx.harness_root, tool, &raw)
}

/// `raw_command` reports process failures as plain strings. Classify them
/// before the JSON/MCP fallback, otherwise a timed-out browser action looks
/// like a successful page response.
fn command_failure(raw: &str) -> Option<ToolOutcome> {
    let raw = raw.trim();
    if raw.starts_with("(timed out") {
        return Some(ToolOutcome::err_class(ToolErrorClass::Timeout, raw));
    }
    if raw.starts_with("(error") {
        return Some(ToolOutcome::err_class(ToolErrorClass::Transport, raw));
    }
    None
}

fn render_mcp_result(harness_root: &Path, tool: &str, raw: &str) -> ToolOutcome {
    if let Some(outcome) = command_failure(raw) {
        return outcome;
    }
    let trimmed = raw.trim();
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return truncated_ok(harness_root, tool, trimmed);
    };
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(trimmed);
        return ToolOutcome::err_class(ToolErrorClass::Tool, format!("Error: {message}"));
    }
    if let Some(items) = value.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_string());
            }
        }
        if !parts.is_empty() {
            let joined = parts.join("\n");
            return truncated_ok(harness_root, tool, joined.trim());
        }
    }
    truncated_ok(harness_root, tool, trimmed)
}

fn truncated_ok(harness_root: &Path, tool: &str, text: &str) -> ToolOutcome {
    if text.is_empty() {
        return ToolOutcome::ok("(empty)");
    }
    let spilled = if text.len() > MAX_TOOL_BYTES {
        spill_full_output(harness_root, tool, text)
    } else {
        None
    };
    let out = truncate_with_spill(text, spilled.as_deref());
    ToolOutcome::ok(out.text)
}

#[allow(clippy::result_large_err)]
fn screenshot_path(ctx: &ToolContext, args: &Value) -> Result<PathBuf, ToolOutcome> {
    let requested = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    if let Some(raw) = requested {
        if ctx.access == "read" {
            // Screenshots are harness artifacts, never workspace writes, for
            // a read-only agent. Ignore a model-supplied path and use scratch.
            Ok(scratch_screenshot(ctx))
        } else {
            crate::paths::resolve_workspace_path(&ctx.workspace, raw)
                .map_err(|error| ToolOutcome::err(format!("Error: {error}")))
        }
    } else {
        Ok(scratch_screenshot(ctx))
    }
}

async fn screenshot(ctx: &ToolContext, args: &Value) -> ToolOutcome {
    let path = match screenshot_path(ctx, args) {
        Ok(path) => path,
        Err(outcome) => return outcome,
    };
    let path_text = path.to_string_lossy().to_string();
    let result = raw_command(
        &["screenshot", "--full", &path_text],
        Duration::from_secs(20),
    )
    .await;
    if let Some(outcome) = command_failure(&result) {
        return outcome;
    }
    if path.is_file() {
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        ToolOutcome::ok(format!("[SCREENSHOT] Saved to {path_text} ({size} bytes)"))
    } else {
        ToolOutcome::err_class(
            ToolErrorClass::Transport,
            format!("[SCREENSHOT FAILED] {result}"),
        )
    }
}

fn scratch_screenshot(ctx: &ToolContext) -> PathBuf {
    let directory = ctx.harness_root.join(".deep_agents").join("scratch");
    let _ = std::fs::create_dir_all(&directory);
    directory.join(format!(
        "screenshot_{}.png",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ))
}

async fn command(args: &[&str], timeout: Duration) -> ToolOutcome {
    let out = raw_command(args, timeout).await;
    // The CLI answers failures as `(error: ..)` / `(timed out after Ns)`;
    // surface those as typed failures instead of page content.
    if let Some(outcome) = command_failure(&out) {
        return outcome;
    }
    ToolOutcome::ok(out)
}

async fn raw_command(args: &[&str], timeout: Duration) -> String {
    let mut command = browser_command();
    command.args(args);
    command.kill_on_drop(true);
    // Browser automation never needs provider keys.
    stark_sandbox::secrets::scrub_tokio_command(&mut command);
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !output.status.success() {
                let detail = if !stderr.is_empty() {
                    stderr
                } else if !stdout.is_empty() {
                    stdout
                } else {
                    format!("exit status {}", output.status)
                };
                return format!("(error: {detail})");
            }
            if !stdout.is_empty() {
                return stdout;
            }
            if stderr.is_empty() {
                "(empty)".to_string()
            } else {
                format!("(error: {stderr})")
            }
        }
        Ok(Err(error)) => format!("(error: {error})"),
        Err(_) => format!("(timed out after {}s)", timeout.as_secs()),
    }
}

fn browser_command() -> Command {
    if let Some(path) = windows_npm_binary() {
        return Command::new(path);
    }
    Command::new("agent-browser")
}

fn windows_npm_binary() -> Option<PathBuf> {
    let app_data = std::env::var_os("APPDATA")?;
    let path = Path::new(&app_data).join("npm").join("agent-browser.cmd");
    path.is_file().then_some(path)
}

fn required<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{QuestionBroker, ToolContext};
    use std::sync::Arc;

    #[tokio::test]
    async fn rejects_unknown_actions() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "chat", Arc::new(QuestionBroker::new()));
        let outcome = browser_act(&ctx, &serde_json::json!({"action": "dance"})).await;
        assert!(outcome.is_error);
        assert!(outcome.content.contains("unknown browser_act action"));
    }

    #[tokio::test]
    async fn record_requires_a_path_and_valid_action() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "chat", Arc::new(QuestionBroker::new()));
        let missing = browser_act(&ctx, &serde_json::json!({"action": "record"})).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("needs path"));
        let invalid = browser_act(
            &ctx,
            &serde_json::json!({"action": "record", "record_action": "pause", "path": "a.webm"}),
        )
        .await;
        assert!(invalid.is_error);
        assert!(invalid.content.contains("invalid record_action"));
    }

    #[tokio::test]
    async fn preview_rejects_empty_and_non_http_urls_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        assert!(browser_preview(dir.path(), "").await.is_err());
        assert!(
            browser_preview(dir.path(), "file:///etc/passwd")
                .await
                .is_err()
        );
        assert!(
            browser_preview(dir.path(), "javascript:alert(1)")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn network_validates_actions_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "chat", Arc::new(QuestionBroker::new()));
        let unknown = browser_act(
            &ctx,
            &serde_json::json!({"action": "network", "network_action": "proxy"}),
        )
        .await;
        assert!(unknown.is_error);
        assert!(unknown.content.contains("invalid network_action"));
        let missing_id = browser_act(
            &ctx,
            &serde_json::json!({"action": "network", "network_action": "request"}),
        )
        .await;
        assert!(missing_id.is_error);
        assert!(missing_id.content.contains("request_id"));
        let missing_url = browser_act(
            &ctx,
            &serde_json::json!({"action": "network", "network_action": "route"}),
        )
        .await;
        assert!(missing_url.is_error);
        assert!(missing_url.content.contains("needs url"));
    }

    #[test]
    fn renders_mcp_content_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ok = render_mcp_result(
            root,
            "agent_browser_read",
            r#"{"_meta":{"agentBrowserVersion":"0.41.2"},"content":[{"type":"text","text":"hello"},{"type":"text","text":"world"}]}"#,
        );
        assert!(!ok.is_error);
        assert_eq!(ok.content, "hello\nworld");
        let err = render_mcp_result(
            root,
            "agent_browser_read",
            r#"{"_meta":{"agentBrowserVersion":"0.41.2"},"error":{"code":-32602,"message":"Unknown tool: read"}}"#,
        );
        assert!(err.is_error);
        assert!(err.content.contains("Unknown tool"));
        let timed_out = render_mcp_result(root, "agent_browser_click", "(timed out after 30s)");
        assert!(timed_out.is_error);
        assert_eq!(timed_out.class, Some(ToolErrorClass::Timeout));
        let cli_error = render_mcp_result(root, "agent_browser_click", "(error: browser gone)");
        assert!(cli_error.is_error);
        assert_eq!(cli_error.class, Some(ToolErrorClass::Transport));
        let big = "x".repeat(MAX_TOOL_BYTES + 10);
        let partial = render_mcp_result(root, "agent_browser_read", &big);
        assert!(partial.content.contains("omitted"), "{}", partial.content);
        assert!(
            partial.content.contains(".deep_agents"),
            "{}",
            partial.content
        );
    }

    #[tokio::test]
    async fn navigate_rejects_private_destinations_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), "chat", Arc::new(QuestionBroker::new()));
        let outcome = browser_act(
            &ctx,
            &serde_json::json!({"action": "navigate", "url": "http://127.0.0.1:8080"}),
        )
        .await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("blocked private destination")
                || outcome.content.contains("localhost"),
            "{}",
            outcome.content
        );
    }

    #[test]
    fn locates_the_windows_npm_shim_when_present() {
        if let Some(path) = windows_npm_binary() {
            assert!(path.ends_with("agent-browser.cmd"));
        }
    }

    struct FakeDesktopBridge {
        commands: Arc<Mutex<Vec<Value>>>,
    }

    impl FakeDesktopBridge {
        fn new() -> Self {
            Self {
                commands: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn commands(&self) -> Vec<Value> {
            self.commands.lock().unwrap().clone()
        }
    }

    impl BrowserDesktopBridge for FakeDesktopBridge {
        fn attached<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async { true })
        }

        fn request<'a>(
            &'a self,
            _session_id: &'a str,
            command: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, BrowserDesktopError>> + Send + 'a>> {
            let commands = self.commands.clone();
            Box::pin(async move {
                commands.lock().unwrap().push(command.clone());
                let kind = command["type"].as_str().unwrap_or("");
                let value = match kind {
                    "tabs.open" => {
                        json!({"id": "tab_1", "url": command["url"], "title": "Example"})
                    }
                    "snapshot" => json!({
                        "tab": {"id": "tab_1", "title": "Example"},
                        "content": "- heading \"Example\"",
                        "truncated": false,
                    }),
                    "tabs.list" => json!({
                        "tabs": [{"id": "tab_1", "url": "https://example.com/", "title": "Example"}],
                        "focusedTabID": "tab_1",
                    }),
                    "click" | "fill" | "press" | "tabs.close" => json!({"id": "tab_1"}),
                    "evaluate" => {
                        let script = command["script"].as_str().unwrap_or("");
                        if script.contains("innerText") {
                            json!("Hello page")
                        } else {
                            json!(true)
                        }
                    }
                    "screenshot" => {
                        return Ok(json!({
                            "value": {
                                "tab": {"id": "tab_1"},
                                "files": [{"id": "file_1", "name": "shot.png", "mime": "image/png", "bytes": 3, "path": "shot.png"}],
                            },
                            "files": [{
                                "id": "file_1",
                                "name": "shot.png",
                                "mime": "image/png",
                                "data": "YWJj",
                            }],
                        }));
                    }
                    _ => Value::Null,
                };
                Ok(json!({"value": value, "files": []}))
            })
        }
    }

    #[tokio::test]
    async fn desktop_bridge_drives_request_state_machine_for_browser_act() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = Arc::new(FakeDesktopBridge::new());
        let ctx = ToolContext::new(dir.path(), "desktop-chat", Arc::new(QuestionBroker::new()))
            .with_browser_desktop(Some(bridge.clone()));

        let navigate = browser_act(
            &ctx,
            &json!({"action": "navigate", "url": "http://93.184.216.34/"}),
        )
        .await;
        assert!(!navigate.is_error, "{}", navigate.content);
        assert_eq!(
            navigate.content,
            "[BROWSER] http://93.184.216.34/\nTitle: Example\n\nAccessibility Tree:\n- heading \"Example\""
        );
        let commands = bridge.commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["type"], "tabs.open");
        assert_eq!(commands[0]["url"], "http://93.184.216.34/");
        assert_eq!(commands[1]["type"], "snapshot");
        assert_eq!(commands[1]["tabID"], "tab_1");

        bridge.commands.lock().unwrap().clear();
        let click = browser_act(&ctx, &json!({"action": "click", "selector": "@e1"})).await;
        assert!(!click.is_error, "{}", click.content);
        let commands = bridge.commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["type"], "tabs.list");
        assert_eq!(commands[1]["type"], "click");
        assert_eq!(commands[1]["ref"], "@e1");

        bridge.commands.lock().unwrap().clear();
        let fill = browser_act(
            &ctx,
            &json!({"action": "fill", "selector": "#name", "text": "Ada"}),
        )
        .await;
        assert!(!fill.is_error, "{}", fill.content);
        let commands = bridge.commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1]["type"], "evaluate");
        let script = commands[1]["script"].as_str().unwrap();
        assert!(
            script.contains("document.querySelector(\"#name\")"),
            "{script}"
        );
        assert!(script.contains("\"Ada\""), "{script}");

        bridge.commands.lock().unwrap().clear();
        let extract = browser_act(&ctx, &json!({"action": "extract", "what": "text"})).await;
        assert!(!extract.is_error, "{}", extract.content);
        assert_eq!(extract.content, "Hello page");
        let commands = bridge.commands();
        assert_eq!(commands[0]["type"], "tabs.list");
        assert_eq!(commands[1]["type"], "evaluate");

        bridge.commands.lock().unwrap().clear();
        let shot_path = dir.path().join("shot.png");
        let screenshot = browser_act(
            &ctx,
            &json!({"action": "screenshot", "path": shot_path.to_string_lossy()}),
        )
        .await;
        assert!(!screenshot.is_error, "{}", screenshot.content);
        assert!(screenshot.content.starts_with("[SCREENSHOT] Saved to "));
        assert_eq!(std::fs::read(&shot_path).unwrap(), b"abc");

        bridge.commands.lock().unwrap().clear();
        let closed = browser_act(&ctx, &json!({"action": "close"})).await;
        assert!(!closed.is_error, "{}", closed.content);
        assert_eq!(closed.content, "Browser closed.");
        let commands = bridge.commands();
        assert_eq!(commands[0]["type"], "tabs.list");
        assert_eq!(commands[1]["type"], "tabs.close");
        assert_eq!(commands[1]["tabID"], "tab_1");
    }
}
