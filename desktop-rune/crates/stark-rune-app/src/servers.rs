//! Saved Stark backends and the server switcher.
//!
//! One backend is active at a time; switching updates the process-wide API
//! endpoint and resets the session surfaces so the next snapshot describes the
//! selected server. Profiles are local preferences (`servers.json`), never
//! exported with chats.

use rune::{col, row, text, text_input, El, TextStyle};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerProfile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Pairing token for a remote backend. Local profiles leave this empty.
    /// The file is local-only and never part of chat exports.
    #[serde(default)]
    pub token: String,
}

fn default_port() -> u16 {
    crate::rune_transcript::DEFAULT_API_PORT
}

impl Default for ServerProfile {
    fn default() -> Self {
        Self {
            id: "local".to_string(),
            name: "Local".to_string(),
            host: crate::rune_transcript::api_host(),
            port: crate::rune_transcript::api_port(),
            token: String::new(),
        }
    }
}

impl ServerProfile {
    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn local(&self) -> bool {
        self.id == "local"
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ServerFile {
    profiles: Vec<ServerProfile>,
    active: String,
}

fn servers_path() -> Option<std::path::PathBuf> {
    #[cfg(any(test, target_arch = "wasm32"))]
    {
        None
    }
    #[cfg(all(not(test), not(target_arch = "wasm32")))]
    {
        let root = std::env::var("STARK_HARNESS_ROOT")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var("LOCALAPPDATA").ok().map(|value| {
                    std::path::PathBuf::from(value)
                        .join("StarkRune")
                        .join("data")
                })
            })?;
        Some(root.join(".deep_agents").join("servers.json"))
    }
}

fn read_file() -> ServerFile {
    let mut file = servers_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<ServerFile>(&text).ok())
        .unwrap_or_default();
    if !file.profiles.iter().any(ServerProfile::local) {
        file.profiles.insert(0, ServerProfile::default());
    }
    if !file
        .profiles
        .iter()
        .any(|profile| profile.id == file.active)
    {
        file.active = file.profiles[0].id.clone();
    }
    file
}

fn write_file(profiles: &[ServerProfile], active: &str) {
    let Some(path) = servers_path() else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let file = ServerFile {
        profiles: profiles.to_vec(),
        active: active.to_string(),
    };
    let Ok(text) = serde_json::to_vec_pretty(&file) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

/// The saved active server. Called once by `init_shell` before thread state is
/// built, so every default endpoint uses the selected backend.
pub fn active_profile() -> ServerProfile {
    let file = read_file();
    file.profiles
        .iter()
        .find(|profile| profile.id == file.active)
        .cloned()
        .unwrap_or_default()
}

pub struct ServersState {
    pub open: bool,
    pub profiles: Vec<ServerProfile>,
    pub active: String,
    pub name: rune::TextEdit,
    pub host: rune::TextEdit,
    pub port: rune::TextEdit,
    pub token: rune::TextEdit,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub testing: Option<String>,
    test_inbox: Option<std::sync::mpsc::Receiver<Result<ServerProfile, String>>>,
    pending_apply: Option<ServerProfile>,
}

impl ServersState {
    pub fn refresh_from_disk(&mut self) {
        let file = read_file();
        self.profiles = file.profiles;
        self.active = file.active;
    }
}

impl Default for ServersState {
    fn default() -> Self {
        Self {
            open: false,
            profiles: vec![ServerProfile::default()],
            active: "local".to_string(),
            name: rune::TextEdit::new(""),
            host: rune::TextEdit::new(""),
            port: rune::TextEdit::new(crate::rune_transcript::DEFAULT_API_PORT.to_string()),
            token: rune::TextEdit::new(""),
            error: None,
            notice: None,
            testing: None,
            test_inbox: None,
            pending_apply: None,
        }
    }
}

impl std::fmt::Debug for ServersState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServersState")
            .field("open", &self.open)
            .field("profiles", &self.profiles.len())
            .field("active", &self.active)
            .field("testing", &self.testing)
            .finish()
    }
}

impl Clone for ServersState {
    fn clone(&self) -> Self {
        Self {
            open: self.open,
            profiles: self.profiles.clone(),
            active: self.active.clone(),
            name: self.name.clone(),
            host: self.host.clone(),
            port: self.port.clone(),
            token: self.token.clone(),
            error: self.error.clone(),
            notice: self.notice.clone(),
            testing: self.testing.clone(),
            test_inbox: None,
            pending_apply: self.pending_apply.clone(),
        }
    }
}

pub trait ServersHost: 'static {
    fn servers(&self) -> &ServersState;
    fn servers_mut(&mut self) -> &mut ServersState;
}

pub fn open_servers(state: &mut ServersState) {
    state.open = true;
    state.error = None;
    state.notice = None;
    state.refresh_from_disk();
    state.name = rune::TextEdit::new("");
    state.host = rune::TextEdit::new("");
    state.token = rune::TextEdit::new("");
    let port = state
        .profiles
        .iter()
        .find(|profile| profile.id == state.active)
        .or_else(|| state.profiles.first())
        .map_or(crate::rune_transcript::DEFAULT_API_PORT, |profile| {
            profile.port
        });
    state.port = rune::TextEdit::new(port.to_string());
}

pub fn close_servers(state: &mut ServersState) {
    state.open = false;
    state.testing = None;
    state.test_inbox = None;
}

pub fn add_profile(state: &mut ServersState) {
    let host = state.host.text.trim().to_string();
    let name = state.name.text.trim().to_string();
    let port = match state.port.text.trim().parse::<u16>() {
        Ok(port) if port > 0 => port,
        _ => {
            state.error = Some("Enter a valid port (1–65535).".to_string());
            return;
        }
    };
    if host.is_empty() {
        state.error = Some("Enter a server host.".to_string());
        return;
    }
    if state
        .profiles
        .iter()
        .any(|profile| profile.host.eq_ignore_ascii_case(&host) && profile.port == port)
    {
        state.error = Some("That server is already in the list.".to_string());
        return;
    }
    let name = if name.is_empty() { host.clone() } else { name };
    let token = state.token.text.trim().to_string();
    state.profiles.push(ServerProfile {
        id: crate::notes::mint_id("srv"),
        name,
        host,
        port,
        token,
    });
    write_file(&state.profiles, &state.active);
    state.name = rune::TextEdit::new("");
    state.host = rune::TextEdit::new("");
    state.token = rune::TextEdit::new("");
    state.error = None;
    state.notice = Some("Server added.".to_string());
}

/// Add or update a remote backend by address. Returns its profile id so the
/// caller can wait for the health check and switch.
pub fn upsert_remote(
    state: &mut ServersState,
    name: &str,
    host: &str,
    port: u16,
    token: &str,
) -> String {
    state.refresh_from_disk();
    if let Some(profile) = state
        .profiles
        .iter_mut()
        .find(|profile| profile.host.eq_ignore_ascii_case(host) && profile.port == port)
    {
        profile.name = name.to_string();
        if !token.trim().is_empty() {
            profile.token = token.trim().to_string();
        }
        let id = profile.id.clone();
        write_file(&state.profiles, &state.active);
        return id;
    }
    let id = crate::notes::mint_id("srv");
    state.profiles.push(ServerProfile {
        id: id.clone(),
        name: name.to_string(),
        host: host.to_string(),
        port,
        token: token.trim().to_string(),
    });
    write_file(&state.profiles, &state.active);
    id
}

pub fn remove_profile(state: &mut ServersState, id: &str) {
    if id == "local" || id == state.active {
        return;
    }
    state.profiles.retain(|profile| profile.id != id);
    write_file(&state.profiles, &state.active);
    state.notice = Some("Server removed.".to_string());
}

#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
pub fn use_profile(state: &mut ServersState, id: &str) {
    if state.testing.is_some() {
        return;
    }
    let Some(profile) = state
        .profiles
        .iter()
        .find(|profile| profile.id == id)
        .cloned()
    else {
        return;
    };
    if profile.id == state.active {
        state.open = false;
        return;
    }
    state.error = None;
    state.notice = None;
    #[cfg(target_arch = "wasm32")]
    {
        state.error = Some("Server switching is available in the desktop app.".to_string());
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        state.testing = Some(profile.id.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        state.test_inbox = Some(rx);
        let host = profile.host.clone();
        let port = profile.port;
        std::thread::spawn(move || {
            let result = crate::transport::get_json(&host, port, "/api/health").and_then(|value| {
                if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
                    Ok(profile)
                } else {
                    Err("That server did not answer as Stark.".to_string())
                }
            });
            let _ = tx.send(result);
        });
    }
}

pub fn poll(state: &mut ServersState, tx: &mut rune::Tx) -> bool {
    let received = state.test_inbox.as_ref().map(|rx| rx.try_recv());
    match received {
        Some(Ok(Ok(profile))) => {
            state.test_inbox = None;
            state.testing = None;
            state.active = profile.id.clone();
            write_file(&state.profiles, &state.active);
            state.notice = Some(format!("Connected to {}.", profile.name));
            state.pending_apply = Some(profile);
            state.error = None;
            true
        }
        Some(Ok(Err(message))) => {
            state.test_inbox = None;
            state.testing = None;
            state.error = Some(if message.contains("401") {
                "The remote server rejected the pairing token.".to_string()
            } else {
                format!("Could not connect: {message}")
            });
            true
        }
        Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
            state.test_inbox = None;
            state.testing = None;
            state.error = Some("The connection test stopped.".to_string());
            true
        }
        Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {
            if state.test_inbox.is_some() {
                tx.wake_after(std::time::Duration::from_millis(100));
            }
            false
        }
    }
}

pub fn take_pending_apply(state: &mut ServersState) -> Option<ServerProfile> {
    state.pending_apply.take()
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

pub fn overlay<S: ServersHost>(s: &S, width: f32, height: f32) -> El {
    let state = s.servers();
    if !state.open {
        return rune::el().key("servers-empty");
    }
    let card_w = 520.0_f32.min((width - 32.0).max(0.0));
    let card_h = (308.0 + state.profiles.len() as f32 * 52.0)
        .clamp(360.0, 520.0)
        .min((height - 40.0).max(0.0));
    let head = row()
        .key("servers-head")
        .w_full()
        .items_center()
        .gap(11.0)
        .px(18.0)
        .py(14.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            rune::el()
                .key("servers-icon")
                .size(34.0, 34.0)
                .center()
                .radius(8.0)
                .fill(rgba(1.0, 1.0, 1.0, 0.04))
                .border(1.0, rgba(1.0, 1.0, 1.0, 0.09))
                .border_layout()
                .child(
                    rune::el()
                        .size(17.0, 17.0)
                        .inert()
                        .shape(crate::icons::globe(17.0, ink("#d4d4d8"))),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("Servers".to_string())
                        .key("servers-title")
                        .font(style(13.5, 550.0))
                        .color(ink("#f4f4f5")),
                )
                .child(
                    text("Switch between Stark backends".to_string())
                        .mt(1.0)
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
                .key("servers-close")
                .role("button")
                .focusable(true)
                .label("Close servers")
                .size(28.0, 28.0)
                .center()
                .radius(6.0)
                .hover(rgba(1.0, 1.0, 1.0, 0.05))
                .hover_group()
                .on_press(|s: &mut S| close_servers(s.servers_mut()))
                .child(stack)
        });

    let mut body = col()
        .key("servers-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .px(14.0)
        .pt(10.0)
        .pb(14.0)
        .gap(4.0);
    for profile in &state.profiles {
        let active = profile.id == state.active;
        let testing = state.testing.as_deref() == Some(profile.id.as_str());
        let id = profile.id.clone();
        let remove_id = profile.id.clone();
        let mut item = row()
            .key(format!("server-row-{}", profile.id))
            .w_full()
            .h(48.0)
            .items_center()
            .gap(10.0)
            .px(10.0)
            .radius(9.0)
            .border(1.0, ink(if active { "#ffffff1f" } else { "#00000000" }))
            .fill(rgba(1.0, 1.0, 1.0, if active { 0.045 } else { 0.0 }))
            .hover(rgba(1.0, 1.0, 1.0, 0.04))
            .hover_group();
        item = item
            .child(
                rune::el()
                    .key(format!("server-dot-{}", profile.id))
                    .size(7.0, 7.0)
                    .radius(3.5)
                    .fill(ink(if active { "#34d399" } else { "#3f3f46" })),
            )
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        text(profile.name.clone())
                            .key(format!("server-name-{}", profile.id))
                            .font(style(12.0, 500.0))
                            .color(ink("#e4e4e7")),
                    )
                    .child(
                        text(if profile.token.trim().is_empty() {
                            profile.address()
                        } else {
                            format!("{} · token saved", profile.address())
                        })
                        .key(format!("server-address-{}", profile.id))
                        .font(style(10.0, 400.0).mono())
                        .color(ink("#71717a")),
                    ),
            );
        if testing {
            item = item.child(
                text("Connecting…".to_string())
                    .key(format!("server-testing-{}", profile.id))
                    .font(style(10.0, 500.0))
                    .color(ink("#a1a1aa")),
            );
        } else if !active {
            item = item.child(
                text("Use".to_string())
                    .key(format!("server-use-{}", profile.id))
                    .role("button")
                    .focusable(true)
                    .label(format!("Use {}", profile.name))
                    .h(24.0)
                    .px(9.0)
                    .radius(6.0)
                    .center()
                    .border(1.0, rgba(1.0, 1.0, 1.0, 0.10))
                    .border_layout()
                    .fill(rgba(1.0, 1.0, 1.0, 0.035))
                    .hover(rgba(1.0, 1.0, 1.0, 0.09))
                    .on_press(move |s: &mut S| use_profile(s.servers_mut(), &id))
                    .font(style(10.0, 550.0))
                    .color(ink("#d4d4d8")),
            );
        }
        if !active && !profile.local() {
            item = item.child(
                text("Remove".to_string())
                    .key(format!("server-remove-{}", profile.id))
                    .role("button")
                    .focusable(true)
                    .label(format!("Remove {}", profile.name))
                    .h(24.0)
                    .px(7.0)
                    .radius(6.0)
                    .center()
                    .hover(rgba(239.0 / 255.0, 68.0 / 255.0, 68.0 / 255.0, 0.1))
                    .on_press(move |s: &mut S| remove_profile(s.servers_mut(), &remove_id))
                    .font(style(10.0, 500.0))
                    .color(ink("#a1a1aa")),
            );
        }
        body = body.child(item);
    }

    body = body.child(
        col()
            .key("servers-add")
            .w_full()
            .mt(10.0)
            .pt(10.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], rgba(1.0, 1.0, 1.0, 0.06))
            .border_layout()
            .gap(6.0)
            .child(
                text("ADD A SERVER".to_string())
                    .font({
                        let mut style = style(9.0, 550.0);
                        style.tracking = 0.5;
                        style
                    })
                    .color(ink("#52525b")),
            )
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text_input(&state.name, style(11.5, 400.0))
                            .key("servers-name")
                            .label("Server name")
                            .single_line()
                            .w(110.0)
                            .h(28.0)
                            .px(8.0)
                            .radius(7.0)
                            .fill(rgba(1.0, 1.0, 1.0, 0.035))
                            .placeholder("Name", ink("#52525b"))
                            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                            .on_edit(|s: &mut S| &mut s.servers_mut().name),
                    )
                    .child(
                        text_input(&state.host, style(11.5, 400.0))
                            .key("servers-host")
                            .label("Server host")
                            .single_line()
                            .grow(1.0)
                            .min_w(0.0)
                            .h(28.0)
                            .px(8.0)
                            .radius(7.0)
                            .fill(rgba(1.0, 1.0, 1.0, 0.035))
                            .placeholder("Host", ink("#52525b"))
                            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                            .on_edit(|s: &mut S| &mut s.servers_mut().host),
                    )
                    .child(
                        text_input(&state.port, style(11.5, 400.0))
                            .key("servers-port")
                            .label("Server port")
                            .single_line()
                            .w(64.0)
                            .h(28.0)
                            .px(8.0)
                            .radius(7.0)
                            .fill(rgba(1.0, 1.0, 1.0, 0.035))
                            .placeholder("Port", ink("#52525b"))
                            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                            .on_edit(|s: &mut S| &mut s.servers_mut().port),
                    )
                    .child(
                        text("Add".to_string())
                            .key("servers-add-button")
                            .role("button")
                            .focusable(true)
                            .label("Add server")
                            .h(28.0)
                            .px(10.0)
                            .radius(7.0)
                            .center()
                            .fill(ink("#f4f4f5"))
                            .on_press(|s: &mut S| add_profile(s.servers_mut()))
                            .font(style(10.0, 600.0))
                            .color(ink("#0a0a0d")),
                    ),
            )
            .child(
                row()
                    .key("servers-token-row")
                    .w_full()
                    .items_center()
                    .gap(6.0)
                    .child(
                        text("Token".to_string())
                            .w(42.0)
                            .font(style(9.5, 550.0))
                            .color(ink("#52525b")),
                    )
                    .child(
                        text_input(&state.token, style(11.0, 400.0))
                            .key("servers-token")
                            .label("Remote pairing token")
                            .single_line()
                            .grow(1.0)
                            .min_w(0.0)
                            .h(28.0)
                            .px(8.0)
                            .radius(7.0)
                            .fill(rgba(1.0, 1.0, 1.0, 0.035))
                            .placeholder("Remote pairing token (blank for local)", ink("#52525b"))
                            .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                            .on_edit(|s: &mut S| &mut s.servers_mut().token),
                    )
                    .child(
                        text("Stored locally".to_string())
                            .font(style(9.0, 400.0))
                            .color(ink("#52525b")),
                    ),
            ),
    );
    if let Some(error) = &state.error {
        body = body.child(
            text(error.clone())
                .key("servers-error")
                .w_full()
                .mt(4.0)
                .wrap()
                .font(style(10.5, 400.0))
                .color(ink("#fca5a5")),
        );
    }
    if let Some(notice) = &state.notice {
        body = body.child(
            text(notice.clone())
                .key("servers-notice")
                .w_full()
                .mt(4.0)
                .wrap()
                .font(style(10.5, 400.0))
                .color(ink("#a1a1aa")),
        );
    }

    let card = col()
        .key("servers-card")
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
        .modal(true, |s: &mut S| close_servers(s.servers_mut()))
        .transition(crate::motion::modal_enter())
        .child(head)
        .child(body);
    let backdrop = rune::el()
        .key("servers-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.70))
        .backdrop_blur(12.0)
        .transition(crate::motion::backdrop_enter());
    rune::el()
        .key("servers-overlay")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .px(16.0)
        .py(16.0)
        .child(backdrop)
        .child(card)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};

    struct Host {
        servers: ServersState,
    }

    impl ServersHost for Host {
        fn servers(&self) -> &ServersState {
            &self.servers
        }
        fn servers_mut(&mut self) -> &mut ServersState {
            &mut self.servers
        }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        overlay::<Host>(s, 1280.0, 900.0)
    }

    #[test]
    fn adding_a_profile_validates_and_deduplicates() {
        let mut state = ServersState {
            profiles: vec![ServerProfile::default()],
            active: "local".to_string(),
            ..Default::default()
        };
        state.host = rune::TextEdit::new("10.0.0.5");
        state.port = rune::TextEdit::new("8124");
        add_profile(&mut state);
        assert_eq!(state.profiles.len(), 2);
        assert!(state.error.is_none());
        assert_eq!(state.profiles[1].address(), "10.0.0.5:8124");

        state.host = rune::TextEdit::new("10.0.0.5");
        state.port = rune::TextEdit::new("8124");
        add_profile(&mut state);
        assert!(state.error.as_deref().unwrap().contains("already"));

        state.host = rune::TextEdit::new("host");
        state.port = rune::TextEdit::new("no");
        add_profile(&mut state);
        assert!(state.error.as_deref().unwrap().contains("port"));
    }

    #[test]
    fn local_and_active_profiles_cannot_be_removed() {
        let mut state = ServersState {
            profiles: vec![ServerProfile::default()],
            active: "local".to_string(),
            ..Default::default()
        };
        remove_profile(&mut state, "local");
        assert_eq!(state.profiles.len(), 1);
    }

    #[test]
    fn sheet_mounts_profiles_and_the_add_form() {
        let host = Host {
            servers: ServersState {
                open: true,
                profiles: vec![
                    ServerProfile::default(),
                    ServerProfile {
                        id: "srv-2".to_string(),
                        name: "VPS".to_string(),
                        host: "10.0.0.5".to_string(),
                        port: 8124,
                        token: String::new(),
                    },
                ],
                ..Default::default()
            },
        };
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(host, view, (1280.0, 900.0), env);
        rt.frame(0.0);
        assert!(rt.find("servers-card").is_some());
        assert!(rt.find("server-row-local").is_some());
        assert!(rt.find("server-row-srv-2").is_some());
        assert!(rt.find("server-use-srv-2").is_some());
        assert!(rt.find("servers-add-button").is_some());
    }
}
