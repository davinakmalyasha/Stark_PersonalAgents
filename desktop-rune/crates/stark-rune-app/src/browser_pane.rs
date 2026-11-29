//! Browser preview pane.
//!
//! The page is captured by the same `agent-browser` CLI the browser tool
//! drives, so the pane shows the real browser the agent sees. Stark does not
//! embed a web view; the screenshot is the native surface, with a URL bar and
//! a refresh action.

use rune::{col, row, text, text_input, El, TextStyle};

use crate::keys::EnterPress;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BrowserPreview {
    pub url: String,
    pub title: String,
    pub path: String,
}

pub struct BrowserState {
    pub open: bool,
    pub url: rune::TextEdit,
    pub loading: bool,
    pub error: Option<String>,
    pub preview: Option<BrowserPreview>,
    host: String,
    port: u16,
    inbox: Option<std::sync::mpsc::Receiver<Result<BrowserPreview, String>>>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self {
            open: false,
            url: rune::TextEdit::new(""),
            loading: false,
            error: None,
            preview: None,
            host: crate::rune_transcript::DEFAULT_API_HOST.to_string(),
            port: crate::rune_transcript::api_port(),
            inbox: None,
        }
    }
}

impl std::fmt::Debug for BrowserState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserState")
            .field("open", &self.open)
            .field("url", &self.url.text)
            .field("loading", &self.loading)
            .field("preview", &self.preview)
            .field("error", &self.error)
            .finish()
    }
}

impl Clone for BrowserState {
    fn clone(&self) -> Self {
        Self {
            open: self.open,
            url: self.url.clone(),
            loading: self.loading,
            error: self.error.clone(),
            preview: self.preview.clone(),
            host: self.host.clone(),
            port: self.port,
            inbox: None,
        }
    }
}

pub trait BrowserHost: 'static {
    fn browser(&self) -> &BrowserState;
    fn browser_mut(&mut self) -> &mut BrowserState;
}

pub fn open_browser(state: &mut BrowserState, host: &str, port: u16) {
    state.open = true;
    state.host = host.to_string();
    state.port = port;
    state.url.focused = true;
    if state.url.text.is_empty() {
        state.url = rune::TextEdit::new("https://");
        state.url.focus = state.url.text.len();
        state.url.focused = true;
    }
}

#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn capture(state: &mut BrowserState) {
    if state.loading || state.inbox.is_some() {
        return;
    }
    let url = state.url.text.trim().to_string();
    if url.is_empty() {
        state.error = Some("Enter a URL to open.".to_string());
        return;
    }
    state.loading = true;
    state.error = None;
    let (tx, rx) = std::sync::mpsc::channel();
    state.inbox = Some(rx);
    let (host, port) = (state.host.clone(), state.port);
    let body = serde_json::json!({"url": url});
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result =
            crate::transport::send_json(&host, port, "POST", "/api/browser/preview", &body)
                .and_then(parse_preview);
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (host, port);
        state.loading = false;
        state.inbox = None;
        state.error = Some("Browser preview is available in the desktop app.".to_string());
    }
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn parse_preview(value: serde_json::Value) -> Result<BrowserPreview, String> {
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(error.to_string());
    }
    let path = value
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    if path.is_empty() {
        return Err("The browser did not return a screenshot.".to_string());
    }
    Ok(BrowserPreview {
        url: value
            .get("url")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        title: value
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        path,
    })
}

pub fn poll(state: &mut BrowserState, tx: &mut rune::Tx) -> bool {
    let Some(rx) = state.inbox.as_ref() else {
        return false;
    };
    match rx.try_recv() {
        Ok(result) => {
            state.inbox = None;
            state.loading = false;
            match result {
                Ok(preview) => {
                    state.url = rune::TextEdit::new(&preview.url);
                    state.url.focus = preview.url.len();
                    state.error = None;
                    state.preview = Some(preview);
                }
                Err(message) => state.error = Some(message),
            }
            true
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            tx.wake_after(std::time::Duration::from_millis(100));
            false
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            state.inbox = None;
            state.loading = false;
            state.error = Some("The browser preview stopped.".to_string());
            true
        }
    }
}

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    rune::Color { r, g, b, a }
}

fn style(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
}

pub fn overlay<S: BrowserHost>(s: &S, width: f32, height: f32) -> El {
    let state = s.browser();
    if !state.open {
        return rune::el().key("browser-empty");
    }
    let card_w = 900.0_f32.min((width - 32.0).max(0.0));
    let card_h = 620.0_f32.min((height - 40.0).max(0.0));
    let subtitle = state
        .preview
        .as_ref()
        .map(|preview| {
            if preview.title.trim().is_empty() {
                preview.url.clone()
            } else {
                preview.title.clone()
            }
        })
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Live screenshot from the agent browser".to_string());
    let head = row()
        .key("browser-head")
        .w_full()
        .items_center()
        .gap(11.0)
        .px(16.0)
        .py(12.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            rune::el()
                .key("browser-icon-box")
                .size(32.0, 32.0)
                .center()
                .radius(8.0)
                .fill(rgba(1.0, 1.0, 1.0, 0.04))
                .border(1.0, rgba(1.0, 1.0, 1.0, 0.09))
                .border_layout()
                .child(
                    rune::el()
                        .size(16.0, 16.0)
                        .inert()
                        .shape(crate::icons::globe(16.0, ink("#d4d4d8"))),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("Browser".to_string())
                        .key("browser-title")
                        .font(style(13.5, 550.0))
                        .color(ink("#f4f4f5")),
                )
                .child(
                    text(subtitle)
                        .key("browser-subtitle")
                        .w_full()
                        .truncate()
                        .font(style(10.5, 400.0))
                        .color(ink("#71717a")),
                ),
        )
        .child({
            let mut stack = rune::el().size(16.0, 16.0).inert().child(
                rune::el().size(16.0, 16.0).inert().shape(crate::lucide_x(
                    16.0,
                    2.0,
                    ink("#a1a1aa"),
                )),
            );
            stack = stack.child(
                rune::el()
                    .size(16.0, 16.0)
                    .absolute(0.0, 0.0)
                    .inert()
                    .group_opacity(0.0, 1.0)
                    .shape(crate::lucide_x(16.0, 2.0, ink("#e4e4e7"))),
            );
            rune::el()
                .key("browser-close")
                .role("button")
                .focusable(true)
                .label("Close browser")
                .size(28.0, 28.0)
                .center()
                .radius(6.0)
                .hover(rgba(1.0, 1.0, 1.0, 0.05))
                .hover_group()
                .on_press_enter(|s: &mut S| s.browser_mut().open = false)
                .child(stack)
        });

    let mut body = col().key("browser-body").w_full().grow(1.0).min_h(0.0);
    body = body.child(
        row()
            .key("browser-url-row")
            .w_full()
            .items_center()
            .gap(8.0)
            .px(14.0)
            .py(10.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.06))
            .border_layout()
            .child(
                text_input(&state.url, style(12.0, 400.0))
                    .key("browser-url")
                    .single_line()
                    .grow(1.0)
                    .min_w(0.0)
                    .h(22.0)
                    .px(9.0)
                    .radius(7.0)
                    .fill(rgba(1.0, 1.0, 1.0, 0.035))
                    .placeholder("https://…", ink("#52525b"))
                    .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                    .on_edit(|s: &mut S| &mut s.browser_mut().url)
                    .on_submit(|s: &mut S, _tx: &mut rune::Tx| capture(s.browser_mut())),
            )
            .child(
                text(if state.loading { "Opening…" } else { "Open" }.to_string())
                    .key("browser-open")
                    .role("button")
                    .focusable(true)
                    .label("Open URL")
                    .h(26.0)
                    .px(11.0)
                    .radius(7.0)
                    .center()
                    .fill(ink("#f4f4f5"))
                    .disabled(state.loading)
                    .opacity(if state.loading { 0.6 } else { 1.0 })
                    .on_press_enter(|s: &mut S| capture(s.browser_mut()))
                    .font(style(10.0, 600.0))
                    .color(ink("#0a0a0d")),
            )
            .child(
                text("Refresh".to_string())
                    .key("browser-refresh")
                    .role("button")
                    .focusable(true)
                    .label("Refresh screenshot")
                    .h(26.0)
                    .px(9.0)
                    .radius(7.0)
                    .center()
                    .border(1.0, rgba(1.0, 1.0, 1.0, 0.10))
                    .border_layout()
                    .fill(rgba(1.0, 1.0, 1.0, 0.035))
                    .hover(rgba(1.0, 1.0, 1.0, 0.09))
                    .disabled(state.loading)
                    .on_press_enter(|s: &mut S| capture(s.browser_mut()))
                    .font(style(10.0, 500.0))
                    .color(ink("#d4d4d8")),
            ),
    );
    if let Some(error) = &state.error {
        body = body.child(
            text(error.clone())
                .key("browser-error")
                .w_full()
                .px(18.0)
                .py(8.0)
                .wrap()
                .font(style(11.0, 400.0))
                .color(ink("#fca5a5")),
        );
    }
    body = body.child(browser_image::<S>(state));
    let card = col()
        .key("browser-card")
        .w(card_w)
        .h(card_h)
        .radius(16.0)
        .fill(ink("#09090b"))
        .border(1.0, ink("#262626"))
        .border_layout()
        .clip_rounded(16.0)
        .box_shadow(rune::Shadow {
            x: 0.0,
            y: 25.0,
            blur: 50.0,
            spread: -12.0,
            color: rgba(0.0, 0.0, 0.0, 0.5),
            inset: false,
        })
        .hover_motion_within(crate::motion::HOVER, crate::motion::HOVER)
        .modal(true, |s: &mut S| s.browser_mut().open = false)
        .transition(crate::motion::modal_enter())
        .child(head)
        .child(body);
    let backdrop = rune::el()
        .key("browser-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.70))
        .backdrop_blur(12.0)
        .transition(crate::motion::backdrop_enter());
    rune::el()
        .key("browser-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(backdrop)
        .child(card)
}

fn browser_image<S: 'static>(state: &BrowserState) -> El {
    if state.loading && state.preview.is_none() {
        return col()
            .key("browser-loading")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_center()
            .justify_center()
            .child(
                text("Opening the page…".to_string())
                    .font(style(12.0, 400.0))
                    .color(ink("#71717a")),
            );
    }
    let Some(preview) = &state.preview else {
        return col()
            .key("browser-empty-state")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_center()
            .justify_center()
            .gap(10.0)
            .px(28.0)
            .child(
                rune::el()
                    .size(26.0, 26.0)
                    .inert()
                    .shape(crate::icons::globe(26.0, ink("#3f3f46"))),
            )
            .child(
                text(
                    "Type a URL and press Open. The pane captures the browser the agent uses."
                        .to_string(),
                )
                .wrap()
                .max_w(420.0)
                .font(style(11.5, 400.0))
                .color(ink("#52525b")),
            );
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Some(image) = crate::image_cache::file(&preview.path, 860.0) {
            return col()
                .key("browser-shot")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .center()
                .px(12.0)
                .py(12.0)
                .child(
                    rune::el()
                        .w_full()
                        .h_full()
                        .clip_rounded(8.0)
                        .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
                );
        }
    }
    let _ = std::marker::PhantomData::<S>;
    col()
        .key("browser-shot-path")
        .w_full()
        .grow(1.0)
        .items_center()
        .justify_center()
        .child(
            text(format!("Screenshot ready: {}", preview.path))
                .wrap()
                .font(style(11.0, 400.0).mono())
                .color(ink("#71717a")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};

    struct Host {
        browser: BrowserState,
    }

    impl BrowserHost for Host {
        fn browser(&self) -> &BrowserState {
            &self.browser
        }
        fn browser_mut(&mut self) -> &mut BrowserState {
            &mut self.browser
        }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        overlay::<Host>(s, 1280.0, 900.0)
    }

    #[test]
    fn parses_and_mounts_an_empty_browser_pane() {
        let mut host = Host {
            browser: BrowserState::default(),
        };
        host.browser.open = true;
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(host, view, (1280.0, 900.0), env);
        rt.frame(0.0);
        assert!(rt.find("browser-card").is_some());
        assert!(rt.find("browser-url").is_some());
        assert!(rt.find("browser-open").is_some());
        assert!(rt.find("browser-empty-state").is_some());
        let (x, y) = rt.find("browser-close").expect("close");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.browser.open);
    }

    #[test]
    fn preview_payload_requires_a_screenshot_path() {
        assert!(parse_preview(serde_json::json!({"error": "bad url"})).is_err());
        assert!(parse_preview(serde_json::json!({"url": "https://x"})).is_err());
        let preview = parse_preview(serde_json::json!({
            "url": "https://example.com",
            "title": "Example",
            "path": "C:/tmp/shot.png"
        }))
        .unwrap();
        assert_eq!(preview.title, "Example");
    }
}
