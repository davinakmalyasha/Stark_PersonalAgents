//! Native terminal pane.
//!
//! The server owns real PTY sessions (upstream `Pty` service); this module
//! attaches by byte cursor (first poll replays the retained buffer), writes
//! lines back, and draws the shell in Stark's modal language. Escape
//! sequences are stripped because Rune text is not a terminal emulator; the
//! pane is for reading and running commands, not for reproducing
//! cursor-addressed TUI frames.

use rune::{col, row, text, text_input, El, GrowthSpec, ScrollSpec, TextStyle};

const POLL_MS: f64 = 0.25;
const MAX_OUTPUT: usize = 240 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalStart {
    pub id: String,
    pub pid: u32,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalPoll {
    pub output: String,
    pub cursor: i64,
    pub running: bool,
}

pub struct TerminalState {
    pub open: bool,
    pub id: String,
    pub command: String,
    /// Absolute byte cursor into the server's retained output; `None`
    /// until the first poll (attach replays from the buffer start).
    pub cursor: Option<i64>,
    pub pid: u32,
    pub output: String,
    pub input: rune::TextEdit,
    pub running: bool,
    pub starting: bool,
    pub error: Option<String>,
    pub last_poll: f64,
    host: String,
    port: u16,
    workspace_id: String,
    start_inbox: Option<std::sync::mpsc::Receiver<Result<TerminalStart, String>>>,
    poll_inbox: Option<std::sync::mpsc::Receiver<Result<TerminalPoll, String>>>,
    input_inbox: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
}

impl Default for TerminalState {
    fn default() -> Self {
        Self {
            open: false,
            id: String::new(),
            command: String::new(),
            cursor: None,
            pid: 0,
            output: String::new(),
            input: rune::TextEdit::new(""),
            running: false,
            starting: false,
            error: None,
            last_poll: 0.0,
            host: crate::rune_transcript::api_host(),
            port: crate::rune_transcript::api_port(),
            workspace_id: String::new(),
            start_inbox: None,
            poll_inbox: None,
            input_inbox: None,
        }
    }
}

impl std::fmt::Debug for TerminalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalState")
            .field("open", &self.open)
            .field("id", &self.id)
            .field("running", &self.running)
            .field("starting", &self.starting)
            .field("output_len", &self.output.len())
            .field("error", &self.error)
            .finish()
    }
}

impl Clone for TerminalState {
    fn clone(&self) -> Self {
        Self {
            open: self.open,
            id: self.id.clone(),
            command: self.command.clone(),
            cursor: self.cursor,
            pid: self.pid,
            output: self.output.clone(),
            input: self.input.clone(),
            running: self.running,
            starting: self.starting,
            error: self.error.clone(),
            last_poll: self.last_poll,
            host: self.host.clone(),
            port: self.port,
            workspace_id: self.workspace_id.clone(),
            start_inbox: None,
            poll_inbox: None,
            input_inbox: None,
        }
    }
}

/// The shell opens or focuses the one terminal pane.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn open_terminal(state: &mut TerminalState, host: &str, port: u16, workspace_id: &str) {
    if state.open && !state.id.is_empty() {
        state.open = true;
        return;
    }
    state.open = true;
    state.error = None;
    state.host = host.to_string();
    state.port = port;
    state.workspace_id = workspace_id.to_string();
    if state.start_inbox.is_some() {
        return;
    }
    if workspace_id.trim().is_empty() {
        state.error = Some("Open a workspace before starting a terminal.".to_string());
        return;
    }
    state.starting = true;
    let (tx, rx) = std::sync::mpsc::channel();
    state.start_inbox = Some(rx);
    let body = serde_json::json!({"workspace_id": workspace_id});
    let (host, port) = (host.to_string(), port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(&host, port, "POST", "/api/pty", &body)
            .and_then(parse_start);
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_send("POST", "/api/pty", Some(&body))
            .await
            .and_then(parse_start);
        let _ = tx.send(result);
    });
}

fn parse_start(value: serde_json::Value) -> Result<TerminalStart, String> {
    if let Some(error) = value
        .get("error")
        .or_else(|| value.get("message"))
        .and_then(serde_json::Value::as_str)
    {
        return Err(error.to_string());
    }
    // Upstream Location.response wraps the PTY as `{location, data}`; keep
    // accepting the pre-envelope bare record.
    let data = value.get("data").unwrap_or(&value);
    let id = data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    if id.is_empty() {
        return Err("The terminal did not start.".to_string());
    }
    Ok(TerminalStart {
        id,
        pid: data
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as u32,
        command: data
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// Close the pane and stop its PTY. Safe to call twice.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn close_terminal(state: &mut TerminalState) {
    let name = std::mem::take(&mut state.id);
    state.cursor = None;
    state.command.clear();
    state.open = false;
    state.running = false;
    state.starting = false;
    state.error = None;
    state.start_inbox = None;
    state.poll_inbox = None;
    state.input_inbox = None;
    if name.is_empty() {
        return;
    }
    let (host, port) = (state.host.clone(), state.port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = crate::transport::send_json(
            &host,
            port,
            "DELETE",
            &format!("/api/pty/{name}"),
            &serde_json::json!({}),
        );
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let _ = crate::transport::fetch_send(
            "DELETE",
            &format!("/api/pty/{name}"),
            Some(&serde_json::json!({})),
        )
        .await;
    });
}

/// Send the composer line (or a literal key) to the PTY.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn send_input(state: &mut TerminalState, input: &str) {
    if state.id.is_empty() || state.input_inbox.is_some() {
        return;
    }
    let body = serde_json::json!({"data": input});
    let path = format!("/api/pty/{}/write", state.id);
    let (tx, rx) = std::sync::mpsc::channel();
    state.input_inbox = Some(rx);
    let (host, port) = (state.host.clone(), state.port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = crate::transport::send_json(&host, port, "POST", &path, &body).map(|_| ());
        let _ = tx.send(result);
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let result = crate::transport::fetch_send("POST", &path, Some(&body))
            .await
            .map(|_| ());
        let _ = tx.send(result);
    });
}

fn submit_line(state: &mut TerminalState) {
    let line = state.input.text.clone();
    state.input = rune::TextEdit::new("");
    let mut payload = line;
    payload.push('\n');
    send_input(state, &payload);
}

fn interrupt(state: &mut TerminalState) {
    send_input(state, "\u{3}");
}

/// Poll the PTY while the pane is open. Output is appended and the view is
/// asked to stick to the bottom.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn poll(state: &mut TerminalState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if let Some(result) = state.start_inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        state.start_inbox = None;
        state.starting = false;
        match result {
            Ok(start) => {
                state.id = start.id;
                state.command = start.command;
                state.cursor = None;
                state.pid = start.pid;
                state.running = true;
                state.error = None;
                state.last_poll = 0.0;
                send_initial_size(state);
            }
            Err(message) => state.error = Some(message),
        }
        changed = true;
    }
    if let Some(result) = state.poll_inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        state.poll_inbox = None;
        state.last_poll = clock;
        match result {
            Ok(poll) => {
                state.cursor = Some(poll.cursor);
                if !poll.output.is_empty() {
                    append_output(&mut state.output, &clean_terminal(&poll.output));
                    tx.scroll_to_bottom("terminal-output");
                    changed = true;
                }
                if state.running != poll.running {
                    state.running = poll.running;
                    changed = true;
                }
            }
            Err(message) => {
                state.error = Some(message);
                changed = true;
            }
        }
    }
    if let Some(result) = state.input_inbox.as_ref().and_then(|rx| rx.try_recv().ok()) {
        state.input_inbox = None;
        if let Err(message) = result {
            state.error = Some(message);
        }
        changed = true;
    }
    if state.open
        && state.running
        && state.poll_inbox.is_none()
        && !state.id.is_empty()
        && clock - state.last_poll >= POLL_MS
    {
        state.last_poll = clock;
        let path = match state.cursor {
            Some(cursor) => format!("/api/pty/{}/output?cursor={cursor}", state.id),
            None => format!("/api/pty/{}/output", state.id),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        state.poll_inbox = Some(rx);
        let (host, port) = (state.host.clone(), state.port);
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(move || {
            let result = crate::transport::get_json(&host, port, &path).and_then(parse_poll);
            let _ = tx.send(result);
        });
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::transport::fetch_json(&path)
                .await
                .and_then(parse_poll);
            let _ = tx.send(result);
        });
    }
    if state.start_inbox.is_some() || state.poll_inbox.is_some() || state.input_inbox.is_some() {
        tx.wake_after(std::time::Duration::from_millis(100));
    }
    changed
}

fn parse_poll(value: serde_json::Value) -> Result<TerminalPoll, String> {
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(error.to_string());
    }
    Ok(TerminalPoll {
        output: value
            .get("output")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        cursor: value
            .get("cursor")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        running: value.get("status").and_then(serde_json::Value::as_str) == Some("running"),
    })
}

/// Tell the PTY the pane's approximate cell size (820×540 card at 11.5px
/// mono). Sent once per session; the poll transport has no resize stream.
fn send_initial_size(state: &TerminalState) {
    if state.id.is_empty() {
        return;
    }
    let path = format!("/api/pty/{}", state.id);
    let body = serde_json::json!({"size": {"cols": 110, "rows": 30}});
    #[cfg(not(target_arch = "wasm32"))]
    let (host, port) = (state.host.clone(), state.port);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let _ = crate::transport::send_json(&host, port, "PUT", &path, &body);
    });
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        let _ = crate::transport::fetch_send("PUT", &path, Some(&body)).await;
    });
}

fn append_output(output: &mut String, chunk: &str) {
    output.push_str(chunk);
    if output.len() > MAX_OUTPUT {
        let cut = output.len() - MAX_OUTPUT;
        if let Some(index) = output[cut..].find('\n') {
            output.drain(..cut + index + 1);
        } else {
            output.drain(..cut);
        }
    }
}

/// Remove cursor/colour sequences and CR progress redraws. Rune has one text
/// style per run; keeping escape bytes would render them as literal glyphs.
pub fn clean_terminal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\u{8}' => {
                if !out.ends_with('\n') {
                    out.pop();
                }
            }
            '\u{7}' => {}
            '\n' | '\t' => out.push(character),
            other if other.is_control() => {}
            other => out.push(other),
        }
    }
    out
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

pub trait TerminalHost: 'static {
    fn terminal(&self) -> &TerminalState;
    fn terminal_mut(&mut self) -> &mut TerminalState;
}

/// The one terminal pane.
pub fn overlay<S: TerminalHost>(s: &S, width: f32, height: f32) -> El {
    let state = s.terminal();
    if !state.open {
        return rune::el().key("terminal-empty");
    }
    let card_w = 820.0_f32.min((width - 32.0).max(0.0));
    let card_h = 540.0_f32.min((height - 40.0).max(0.0));
    let status = if state.starting {
        "starting"
    } else if state.running {
        "running"
    } else if state.error.is_some() {
        "failed"
    } else {
        "exited"
    };
    let head = row()
        .key("terminal-head")
        .w_full()
        .items_center()
        .gap(11.0)
        .px(16.0)
        .py(12.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            rune::el()
                .key("terminal-icon-box")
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
                        .shape(crate::icons::terminal(16.0, ink("#d4d4d8"))),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("Terminal".to_string())
                        .key("terminal-title")
                        .font(style(13.5, 550.0))
                        .color(ink("#f4f4f5")),
                )
                .child(
                    text(format!(
                        "{} · {status}{}",
                        if state.command.is_empty() {
                            "shell".to_string()
                        } else {
                            state.command.clone()
                        },
                        if state.pid > 0 {
                            format!(" · pid {}", state.pid)
                        } else {
                            String::new()
                        }
                    ))
                    .key("terminal-status")
                    .mt(1.0)
                    .font(style(10.5, 400.0))
                    .color(ink(if state.running || state.starting {
                        "#71717a"
                    } else {
                        "#a1a1aa"
                    })),
                ),
        )
        .child(
            text("Ctrl+C".to_string())
                .key("terminal-interrupt")
                .role("button")
                .focusable(true)
                .label("Send interrupt")
                .h(24.0)
                .px(8.0)
                .radius(6.0)
                .center()
                .border(1.0, rgba(1.0, 1.0, 1.0, 0.10))
                .border_layout()
                .fill(rgba(1.0, 1.0, 1.0, 0.035))
                .hover(rgba(1.0, 1.0, 1.0, 0.09))
                .disabled(!state.running)
                .opacity(if state.running { 1.0 } else { 0.4 })
                .on_press(|s: &mut S| interrupt(s.terminal_mut()))
                .font(style(10.0, 550.0))
                .color(ink("#d4d4d8")),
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
                .key("terminal-close")
                .role("button")
                .focusable(true)
                .label("Close terminal")
                .size(28.0, 28.0)
                .center()
                .radius(6.0)
                .hover(rgba(1.0, 1.0, 1.0, 0.05))
                .hover_group()
                .on_press(|s: &mut S| close_terminal(s.terminal_mut()))
                .child(stack)
        });

    let body = if state.starting {
        col()
            .key("terminal-starting")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_center()
            .justify_center()
            .child(
                text("Starting terminal…".to_string())
                    .font(style(12.0, 400.0))
                    .color(ink("#71717a")),
            )
    } else {
        terminal_output::<S>(&state.output)
    };

    let mut footer = row()
        .key("terminal-footer")
        .w_full()
        .items_center()
        .gap(8.0)
        .px(12.0)
        .py(9.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            text("$".to_string())
                .font({
                    let mut style = style(12.0, 500.0).mono();
                    style.line_height = 20.0;
                    style
                })
                .color(ink("#52525b")),
        )
        .child(
            text_input(&state.input, {
                let mut style = style(12.0, 400.0).mono();
                style.line_height = 20.0;
                style
            })
            .key("terminal-input")
            .label("Terminal command")
            .single_line()
            .grow(1.0)
            .min_w(0.0)
            .h(20.0)
            .placeholder("Run a command…", ink("#52525b"))
            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
            .on_edit(|s: &mut S| &mut s.terminal_mut().input)
            .on_submit(|s: &mut S, _tx: &mut rune::Tx| submit_line(s.terminal_mut())),
        )
        .child(
            text("Run".to_string())
                .key("terminal-run")
                .role("button")
                .focusable(true)
                .label("Run command")
                .h(26.0)
                .px(10.0)
                .radius(7.0)
                .center()
                .fill(ink("#f4f4f5"))
                .disabled(!state.running)
                .opacity(if state.running { 1.0 } else { 0.4 })
                .on_press(|s: &mut S| submit_line(s.terminal_mut()))
                .font(style(10.0, 600.0))
                .color(ink("#0a0a0d")),
        );
    if let Some(error) = &state.error {
        footer = footer.child(
            text(error.clone())
                .key("terminal-error")
                .max_w(300.0)
                .truncate()
                .help_when_truncated(error.clone())
                .font(style(10.5, 400.0))
                .color(ink("#fca5a5")),
        );
    }

    let card = col()
        .key("terminal-card")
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
        .modal(true, |s: &mut S| close_terminal(s.terminal_mut()))
        .transition(crate::motion::modal_enter())
        .child(head)
        .child(body)
        .child(footer);

    let backdrop = rune::el()
        .key("terminal-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.70))
        .backdrop_blur(12.0)
        .transition(crate::motion::backdrop_enter());

    rune::el()
        .key("terminal-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(backdrop)
        .child(card)
}

fn terminal_output<S: 'static>(output: &str) -> El {
    let lines: std::rc::Rc<Vec<String>> = std::rc::Rc::new(
        output
            .lines()
            .map(str::to_string)
            .chain(std::iter::once(String::new()))
            .collect(),
    );
    let count = lines.len().max(1);
    let build = lines.clone();
    let stack = col()
        .key("terminal-output-stack")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            17.0,
            move |_s: &S, index| std::borrow::Cow::Owned(format!("terminal-line-{index}")),
            move |_s: &S, index| {
                let line = build.get(index).cloned().unwrap_or_default();
                row()
                    .key(format!("terminal-line-{index}"))
                    .w_full()
                    .min_h(17.0)
                    .items_start()
                    .px(14.0)
                    .child(
                        text(if line.is_empty() {
                            " ".to_string()
                        } else {
                            line
                        })
                        .w_full()
                        .truncate()
                        .font({
                            let mut style = TextStyle::new(11.5, 400.0).mono();
                            style.line_height = 17.0;
                            style
                        })
                        .color(ink("#d4d4d8")),
                    )
            },
        );
    col()
        .key("terminal-output")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(ink("#0b0b0e"))
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_edge_fade(12.0)
        .py(10.0)
        .child(stack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};

    struct Host {
        terminal: TerminalState,
    }

    impl TerminalHost for Host {
        fn terminal(&self) -> &TerminalState {
            &self.terminal
        }
        fn terminal_mut(&mut self) -> &mut TerminalState {
            &mut self.terminal
        }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        overlay::<Host>(s, 1280.0, 900.0)
    }

    #[test]
    fn strips_colour_cursor_and_progress_sequences() {
        assert_eq!(
            clean_terminal("\u{1b}[31mred\u{1b}[0m\r\nnext\u{1b}]0;title\u{7}"),
            "red\nnext"
        );
        assert_eq!(clean_terminal("50%\r100%\n"), "50%\n100%\n");
        assert_eq!(clean_terminal("a\u{8}bc"), "bc");
    }

    #[test]
    fn output_is_capped_to_the_tail() {
        let mut output = String::new();
        append_output(&mut output, &"x".repeat(MAX_OUTPUT + 20));
        assert!(output.len() <= MAX_OUTPUT);
        append_output(&mut output, "\nlast\n");
        assert!(output.ends_with("last\n"));
    }

    #[test]
    fn terminal_mounts_output_and_input() {
        let mut host = Host {
            terminal: TerminalState::default(),
        };
        host.terminal.open = true;
        host.terminal.running = true;
        host.terminal.id = "pty_test".to_string();
        host.terminal.output = "$ echo hi\nhi\n$ ".to_string();
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(host, view, (1280.0, 900.0), env);
        rt.frame(0.0);
        assert!(rt.find("terminal-card").is_some());
        assert!(rt.find("terminal-output").is_some());
        assert!(rt.find("terminal-input").is_some());
        assert!(rt.find("terminal-run").is_some());
        assert!(rt.find("terminal-line-0").is_some());

        let (x, y) = rt.find("terminal-close").expect("close");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(!rt.state.terminal.open);
    }
}
