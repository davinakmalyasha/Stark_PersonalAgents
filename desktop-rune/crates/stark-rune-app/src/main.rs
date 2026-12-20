//! `stark-rune`: Stark's native and browser UI on Rune.
//!
//! The UI talks to the Rust backend over the HTTP API (`stark-server` on
//! `127.0.0.1:8124`) and uses in-process `stark-*` crates for shared models.
//! This crate is the UI.
//!
//! Rune mapping (1:1 when the real `rune` dep is enabled):
//! - `El` below mirrors `rune`'s element (`key/role/label/checked/focusable`).
//! - `view()` mirrors `fn view(s:&State)->El` (`col/row/text/el`).
//! - Headless mirrors Rune's `render PNG + dump element tree + scripted input`.
//!   Here PNG is an SVG golden (no GPU needed in CI); element-tree dump and
//!   scripted input are byte-stable and agent-checkable.

// The wasm entry (`main` → shell) exercises a subset of this binary: CLI
// flags, headless specs, and test-only helpers are intentionally unused there.
// Host builds keep full `-D warnings` teeth; see CI.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use stark_kit::{draft_id, Role};
use stark_theme::{color, layout};

/// See the matching module in `lib.rs`: MinGW needs `.ctors` to register
/// Rune's host/paint hooks before tests or headless scenes build a standalone
/// `rune::Runtime::new` (upstream uses `.init_array` on non-MSVC Windows).
#[cfg(all(feature = "rune-real", target_os = "windows", target_env = "gnu"))]
#[allow(dead_code)]
mod rune_host_hooks_ctor {
    extern "C" fn init() {
        rune::ensure_el_hooks();
    }

    #[used]
    #[link_section = ".ctors"]
    static INIT: extern "C" fn() = init;
}

#[cfg(feature = "rune-real")]
mod agent_config;
#[cfg(feature = "rune-real")]
mod agents;
#[cfg(feature = "rune-real")]
mod ask;
#[cfg(feature = "rune-real")]
mod audio;
#[cfg(feature = "rune-real")]
mod browser_pane;
#[cfg(feature = "rune-real")]
mod canonical_host;
#[cfg(feature = "rune-real")]
mod chats;
#[cfg(feature = "rune-real")]
mod clock;
#[cfg(feature = "rune-real")]
mod cloud;
#[cfg(feature = "rune-real")]
mod command_palette;
#[cfg(feature = "rune-real")]
mod composer;
#[cfg(feature = "rune-real")]
#[cfg(feature = "rune-real")]
#[path = "dictation_text.rs"]
mod dictation_text;
#[cfg(feature = "rune-real")]
mod document_preview;
#[cfg(feature = "rune-real")]
#[path = "group/mod.rs"]
mod group;
#[cfg(feature = "rune-real")]
#[path = "icons.rs"]
mod icons;
#[cfg(feature = "rune-real")]
#[path = "image_cache.rs"]
mod image_cache;
#[cfg(all(feature = "rune-real", not(target_arch = "wasm32")))]
#[path = "island.rs"]
mod island;
#[cfg(feature = "rune-real")]
mod motion;
#[cfg(feature = "rune-real")]
mod notes;
#[cfg(feature = "rune-real")]
mod permission_prompt;
#[cfg(feature = "rune-real")]
#[path = "prefs.rs"]
mod prefs;
#[cfg(all(feature = "rune-real", not(target_arch = "wasm32")))]
#[path = "presence.rs"]
mod presence;
#[cfg(all(feature = "rune-real", target_arch = "wasm32"))]
#[path = "presence_web.rs"]
mod presence;
#[cfg(feature = "rune-real")]
mod projects;
#[cfg(feature = "rune-real")]
mod provider_keys;
#[cfg(feature = "rune-real")]
mod run_driver;
#[cfg(feature = "rune-real")]
mod rune_canvas;
#[cfg(feature = "rune-real")]
mod rune_transcript;
#[cfg(feature = "rune-real")]
mod screen;
#[cfg(feature = "rune-real")]
mod servers;
#[cfg(feature = "rune-real")]
mod session_history;
#[cfg(feature = "rune-real")]
mod settings;
#[cfg(feature = "rune-real")]
mod shell;
#[cfg(feature = "rune-real")]
mod startup;
#[cfg(feature = "rune-real")]
mod stream;
#[cfg(feature = "rune-real")]
mod stream_accum;
#[cfg(feature = "rune-real")]
mod stream_presentation;
#[cfg(feature = "rune-real")]
mod terminal;
#[cfg(feature = "rune-real")]
mod token_stats;
#[cfg(feature = "rune-real")]
mod tool_labels;
#[cfg(feature = "rune-real")]
mod transcript_bridge;
#[cfg(feature = "rune-real")]
mod transport;
#[cfg(all(feature = "rune-real", not(target_arch = "wasm32")))]
#[path = "tray.rs"]
mod tray;
#[cfg(feature = "rune-real")]
mod tts;
#[cfg(feature = "rune-real")]
mod tts_clean;
#[cfg(feature = "rune-real")]
mod updater;
#[cfg(feature = "rune-real")]
mod video_fullscreen;
#[cfg(feature = "rune-real")]
mod voice;
#[cfg(feature = "rune-real")]
mod voice_audio;
#[cfg(feature = "rune-real")]
mod voice_ws;
#[cfg(feature = "rune-real")]
#[path = "zoom.rs"]
mod zoom;

// ---------------------------------------------------------------------------
// Backend contract (chat command/events/log and the JSON endpoints below).
// ---------------------------------------------------------------------------

/// Lucide draws its 2-unit stroke at a 24-unit viewBox and scales it with the
/// icon. Rune's `view_box` leaves stroke widths in points, so callers pass the
/// icon's point size here to keep the drawn weight identical to the reference UI.
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_stroke(size: f32) -> f32 {
    size * (2.0 / 24.0)
}

/// Lucide `ArrowUp` (`m5 12 7-7 7 7` + `M12 19V5`) at `size` points.
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_arrow_up(size: f32, stroke_units: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([5.0, 12.0])
        .line_to([12.0, 5.0])
        .line_to([19.0, 12.0])
        .move_to([12.0, 19.0])
        .line_to([12.0, 5.0]);
    rune::Shape::new()
        .stroke_path(
            &p,
            size * (stroke_units / 24.0),
            rune::LineCap::Round,
            color,
        )
        .view_box(24.0, 24.0)
}

/// Lucide `X` (`M18 6 6 18` + `m6 6 12 12`) at `size` points.
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_x(size: f32, stroke_units: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([18.0, 6.0])
        .line_to([6.0, 18.0])
        .move_to([6.0, 6.0])
        .line_to([18.0, 18.0]);
    rune::Shape::new()
        .stroke_path(
            &p,
            size * (stroke_units / 24.0),
            rune::LineCap::Round,
            color,
        )
        .view_box(24.0, 24.0)
}

/// Lucide `Check` (`M20 6 9 17l-5-5`) at `size` points.
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_check(size: f32, stroke_units: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([20.0, 6.0])
        .line_to([9.0, 17.0])
        .line_to([4.0, 12.0]);
    rune::Shape::new()
        .stroke_path(
            &p,
            size * (stroke_units / 24.0),
            rune::LineCap::Round,
            color,
        )
        .view_box(24.0, 24.0)
}

/// Lucide `Square` as a filled shape (18-unit rounded rect in a 24-unit box).
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_square_filled(size: f32, color: rune::Color) -> rune::El {
    rune::el()
        .size(size * (18.0 / 24.0), size * (18.0 / 24.0))
        .radius(size * (2.0 / 24.0))
        .fill(color)
}

/// Lucide `FileText` (document outline + three rule lines).
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_file_text(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([15.0, 2.0])
        .line_to([6.0, 2.0])
        .cubic_to([4.9, 2.0], [4.0, 2.9], [4.0, 4.0])
        .line_to([4.0, 20.0])
        .cubic_to([4.0, 21.1], [4.9, 22.0], [6.0, 22.0])
        .line_to([18.0, 22.0])
        .cubic_to([19.1, 22.0], [20.0, 21.1], [20.0, 20.0])
        .line_to([20.0, 7.0])
        .close()
        .move_to([14.0, 2.0])
        .line_to([14.0, 6.0])
        .cubic_to([14.0, 7.1], [14.9, 8.0], [16.0, 8.0])
        .line_to([20.0, 8.0])
        .move_to([16.0, 13.0])
        .line_to([8.0, 13.0])
        .move_to([16.0, 17.0])
        .line_to([8.0, 17.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Lucide `Image` (rounded frame, sun, mountain).
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_image(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([5.0, 3.0])
        .line_to([19.0, 3.0])
        .cubic_to([20.1, 3.0], [21.0, 3.9], [21.0, 5.0])
        .line_to([21.0, 19.0])
        .cubic_to([21.0, 20.1], [20.1, 21.0], [19.0, 21.0])
        .line_to([5.0, 21.0])
        .cubic_to([3.9, 21.0], [3.0, 20.1], [3.0, 19.0])
        .line_to([3.0, 5.0])
        .cubic_to([3.0, 3.9], [3.9, 3.0], [5.0, 3.0])
        .close()
        .move_to([11.0, 9.0])
        .cubic_to([11.0, 10.1], [10.1, 11.0], [9.0, 11.0])
        .cubic_to([7.9, 11.0], [7.0, 10.1], [7.0, 9.0])
        .cubic_to([7.0, 7.9], [7.9, 7.0], [9.0, 7.0])
        .cubic_to([10.1, 7.0], [11.0, 7.9], [11.0, 9.0])
        .close()
        .move_to([21.0, 15.0])
        .line_to([17.9, 11.9])
        .cubic_to([17.1, 11.1], [15.8, 11.1], [15.0, 11.9])
        .line_to([6.0, 21.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Lucide `AudioLines` (the dock's voice glyph, reused by file chips).
#[cfg(feature = "rune-real")]
pub(crate) fn lucide_audio_lines(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([2.0, 10.0])
        .line_to([2.0, 13.0])
        .move_to([6.0, 6.0])
        .line_to([6.0, 17.0])
        .move_to([10.0, 3.0])
        .line_to([10.0, 21.0])
        .move_to([14.0, 8.0])
        .line_to([14.0, 15.0])
        .move_to([18.0, 5.0])
        .line_to([18.0, 18.0])
        .move_to([22.0, 10.0])
        .line_to([22.0, 13.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Base path. Desktop talks to `127.0.0.1:8124`; the browser build proxies
/// `/api` from its own origin.
pub const API_BASE: &str = "/api";
/// Resolved dev default for the Rust server.
pub const DEV_API_ORIGIN: &str = "http://127.0.0.1:8124";

/// Frozen route table (subset the Rune UI needs first: transcript/canvas).
pub const ROUTES: &[(&str, &str)] = &[
    ("POST", "/api/chats/{chat_id}/run"),
    ("GET", "/api/chats/{chat_id}/events"),
    ("GET", "/api/chats/{chat_id}/log"),
    ("POST", "/api/abort"),
    ("GET", "/api/runs/active"),
    ("POST", "/api/steer"),
    ("GET", "/api/state"),
    ("GET", "/api/history"),
    ("GET", "/api/workspaces"),
    ("GET", "/api/workspaces/{id}/chats"),
    ("POST", "/api/workspaces/{id}/chats"),
    ("GET", "/api/ui/state"),
    ("PUT", "/api/ui/state"),
];

/// SSE event names in the command/live/durable contract.
pub const SSE_EVENTS: &[&str] = &[
    "server.connected",
    "log.synced",
    "state",
    "delta",
    "done",
    "error",
    "warning",
    "item_started",
    "item_completed",
    "turn_started",
    "turn_complete",
    "turn_aborted",
];

// ---------------------------------------------------------------------------
// Minimal Rune-like element tree (swap for `rune::El` when online)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct El {
    pub key: String,
    pub role: String,
    pub label: String,
    pub text: String,
    pub children: Vec<El>,
}

impl El {
    pub fn new(key: &str, role: &str, label: &str) -> Self {
        Self {
            key: key.to_string(),
            role: role.to_string(),
            label: label.to_string(),
            text: String::new(),
            children: Vec::new(),
        }
    }

    pub fn with_text(mut self, text: &str) -> Self {
        self.text = text.to_string();
        self
    }

    pub fn child(mut self, el: El) -> Self {
        self.children.push(el);
        self
    }

    pub fn count(&self) -> usize {
        1 + self.children.iter().map(El::count).sum::<usize>()
    }

    pub fn dump(&self, indent: usize, out: &mut String) {
        let pad = "  ".repeat(indent);
        out.push_str(&format!(
            "{pad}{} role={} label={:?}",
            self.key, self.role, self.label
        ));
        if !self.text.is_empty() {
            let short: String = self.text.chars().take(60).collect();
            out.push_str(&format!(" text={short:?}"));
        }
        out.push('\n');
        for c in &self.children {
            c.dump(indent + 1, out);
        }
    }

    pub fn dump_string(&self) -> String {
        let mut s = String::new();
        self.dump(0, &mut s);
        s
    }
}

// ---------------------------------------------------------------------------
// App state (mirrors the screenshot + `House.tsx`/`CanvasStage.tsx`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ChatCard {
    pub workspace_id: String,
    pub chat_id: String,
    pub title: String,
    pub subtitle: String,
    pub x: f32,
    pub y: f32,
    pub compact: bool,
    pub running: bool,
    pub messages: Vec<(Role, String)>,
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub sidebar_filter: String,
    pub chats: Vec<(String, String)>, // (title, age)
    pub cards: Vec<ChatCard>,
    pub composer_text: String,
    pub composer_mode: String, // "Local" | "Cloud"
}

impl Default for AppState {
    /// Exact scene from the target screenshot.
    fn default() -> Self {
        Self {
            sidebar_filter: "General".to_string(),
            chats: vec![
                ("New Chat".to_string(), "45m".to_string()),
                ("Use personal_os action=…".to_string(), "58m".to_string()),
            ],
            cards: vec![
                ChatCard {
                    workspace_id: "ws-general".to_string(),
                    chat_id: "chat-1".to_string(),
                    title: "New Conversation".to_string(),
                    subtitle: "Orchestrator".to_string(),
                    x: 420.0,
                    y: 110.0,
                    compact: false,
                    running: false,
                    messages: vec![
                        (Role::User, "hey how much 452/5".to_string()),
                        (
                            Role::Agent,
                            "452 ÷ 5 = 90.4 (exactly 90 remainder 2). Want me to have Dev confirm that one out?"
                                .to_string(),
                        ),
                    ],
                },
                ChatCard {
                    workspace_id: "ws-general".to_string(),
                    chat_id: "chat-2".to_string(),
                    title: "New Conversation".to_string(),
                    subtitle: "Orchestrator".to_string(),
                    x: 830.0,
                    y: 130.0,
                    compact: false,
                    running: false,
                    messages: vec![],
                },
                ChatCard {
                    workspace_id: "ws-general".to_string(),
                    chat_id: "chat-3".to_string(),
                    title: "arithmetic 329+3823".to_string(),
                    subtitle: "Orchestrator".to_string(),
                    x: 430.0,
                    y: 380.0,
                    compact: true,
                    running: false,
                    messages: vec![
                        (Role::User, "hi davin".to_string()),
                        (
                            Role::Agent,
                            "Good to meet you, Davin. I'm your orchestrator — ask work to the right specialist."
                                .to_string(),
                        ),
                    ],
                },
                ChatCard {
                    workspace_id: "ws-general".to_string(),
                    chat_id: "chat-4".to_string(),
                    title: "New Chat".to_string(),
                    subtitle: "Orchestrator".to_string(),
                    x: 830.0,
                    y: 370.0,
                    compact: true,
                    running: true,
                    messages: vec![
                        (
                            Role::User,
                            "can you use a music api or smth, makes green green real, playing now in your tab, something like that, and play that in current youtube"
                                .to_string(),
                        ),
                        (
                            Role::Agent,
                            "Playing now in your YouTube tab: massive green day — Cinnamon Girl (8yr-old). A 20s pre-roll ad played first — I skipped it, and the actual track is running (04:48)."
                                .to_string(),
                        ),
                    ],
                },
            ],
            composer_text: String::new(),
            composer_mode: "Local".to_string(),
        }
    }
}

/// Scripted input for headless agent checks (mirrors Rune's scripted input).
#[derive(Debug, Clone)]
pub enum ScriptInput {
    TypeComposer(String),
    SwitchMode(String),
    ToggleRunning(String),
}

pub fn apply_input(state: &mut AppState, input: &ScriptInput) {
    match input {
        ScriptInput::TypeComposer(t) => state.composer_text = t.clone(),
        ScriptInput::SwitchMode(m) => state.composer_mode = m.clone(),
        ScriptInput::ToggleRunning(chat_id) => {
            if let Some(c) = state.cards.iter_mut().find(|c| &c.chat_id == chat_id) {
                c.running = !c.running;
            }
        }
    }
}

/// Build the Rune view tree. When the real `rune` dep lands, each node maps to
/// `col()/row()/text()/el()` with `Kit` tokens; structure stays identical.
pub fn view(s: &AppState) -> El {
    let mut root = El::new("stark-root", "window", "Stark");
    let mut sidebar = El::new("sidebar", "nav", &s.sidebar_filter).child(El::new(
        "search",
        "search",
        "Search chats...",
    ));
    for (i, (title, age)) in s.chats.iter().enumerate() {
        sidebar = sidebar.child(El::new(&format!("chat-row-{i}"), "row", title).with_text(age));
    }
    root = root.child(sidebar);

    let mut canvas = El::new("canvas", "canvas", "Agent canvas");
    for card in &s.cards {
        let id = draft_id("chat", &card.workspace_id, &card.chat_id);
        let mut el = El::new(&id, "card", &card.title).child(El::new(
            &format!("{id}-subtitle"),
            "label",
            &card.subtitle,
        ));
        for (j, (role, text)) in card.messages.iter().enumerate() {
            el = el
                .child(El::new(&format!("{id}-msg-{j}"), "bubble", role.as_str()).with_text(text));
        }
        if card.running {
            el = el.child(El::new(&format!("{id}-live"), "status", "Running"));
        }
        canvas = canvas.child(el);
    }
    root = root.child(canvas);

    let composer = El::new("composer", "composer", "Ask anything")
        .child(El::new(
            "composer-mode",
            "segment",
            &format!("mode={}", s.composer_mode),
        ))
        .child(El::new("composer-send", "button", "Send"));
    root.child(composer)
}

/// Write a byte-stable SVG golden approximating the layout with exact tokens.
/// SVG (not PNG) keeps CI GPU-free; the real Rune headless PNG replaces this
/// file 1:1 once `wgpu` rendering lands.
pub fn write_svg_golden(s: &AppState, path: &str) -> std::io::Result<()> {
    let w = 1280.0;
    let h = 720.0;
    let mut svg = String::new();
    svg.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\n"
    ));
    svg.push_str(&format!(
        "<rect width=\"100%\" height=\"100%\" fill=\"{}\"/>\n",
        color::HOUSE_ROOT
    ));
    // Sidebar
    svg.push_str(&format!(
        "<rect x=\"0\" y=\"0\" width=\"{}\" height=\"{h}\" fill=\"{}\"/>\n",
        layout::SIDEBAR_W,
        color::SIDEBAR_BG
    ));
    svg.push_str(&format!(
        "<text x=\"16\" y=\"52\" fill=\"{}\" font-family=\"Inter\" font-size=\"15\" font-weight=\"600\">{}</text>\n",
        color::TEXT_PRIMARY,
        xml_escape(&s.sidebar_filter)
    ));
    for (i, (title, age)) in s.chats.iter().enumerate() {
        let y = 120.0 + i as f32 * 40.0;
        svg.push_str(&format!(
            "<text x=\"16\" y=\"{y}\" fill=\"{}\" font-family=\"Inter\" font-size=\"12\">{}</text>\n",
            color::TEXT_SECONDARY,
            xml_escape(title)
        ));
        svg.push_str(&format!(
            "<text x=\"200\" y=\"{y}\" fill=\"#555555\" font-family=\"Inter\" font-size=\"10\">{}</text>\n",
            xml_escape(age)
        ));
    }
    // Canvas dot grid (map spacing, faint white)
    let step = layout::GRID_MAP;
    let mut dots = String::new();
    let mut gx = step;
    while gx < w {
        let mut gy = 70.0;
        while gy < h - 130.0 {
            if gx > layout::SIDEBAR_W + 8.0 {
                dots.push_str(&format!(
                    "<circle cx=\"{gx}\" cy=\"{gy}\" r=\"1\" fill=\"rgba(255,255,255,0.075)\"/>\n"
                ));
            }
            gy += step;
        }
        gx += step;
    }
    svg.push_str(&dots);
    // Cards
    for card in &s.cards {
        let (cw, ch) = if card.compact {
            (layout::CARD_COMPACT_W, layout::CARD_COMPACT_H)
        } else {
            (layout::CARD_W, layout::CARD_H)
        };
        let r = if card.compact {
            layout::CARD_RADIUS_COMPACT
        } else {
            layout::CARD_RADIUS
        };
        let border = if card.running {
            "#ffffff"
        } else {
            "rgba(255,255,255,0.085)"
        };
        svg.push_str(&format!(
            "<rect x=\"{}\" y=\"{}\" width=\"{cw}\" height=\"{ch}\" rx=\"{r}\" fill=\"#0b0b0e\" stroke=\"{border}\" stroke-width=\"1\"/>\n",
            card.x, card.y
        ));
        svg.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" fill=\"{}\" font-family=\"Inter\" font-size=\"{}\" font-weight=\"600\">{}</text>\n",
            card.x + 16.0,
            card.y + 30.0,
            color::TEXT_PRIMARY,
            if card.compact { 13.5 } else { 15.0 },
            xml_escape(&card.title)
        ));
        svg.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" fill=\"{}\" font-family=\"Inter\" font-size=\"11\">{}</text>\n",
            card.x + 16.0,
            card.y + 48.0,
            color::TEXT_SECONDARY,
            xml_escape(&card.subtitle)
        ));
    }
    // Composer
    svg.push_str(&format!(
        "<rect x=\"360\" y=\"600\" width=\"640\" height=\"96\" rx=\"18\" fill=\"rgba(16,16,19,0.95)\" stroke=\"{}\" stroke-width=\"1\"/>\n",
        color::HAIRLINE
    ));
    svg.push_str(
        "<text x=\"380\" y=\"630\" fill=\"#74747d\" font-family=\"Inter\" font-size=\"15\">Ask anything</text>\n",
    );
    svg.push_str(&format!(
        "<circle cx=\"1140\" cy=\"664\" r=\"17\" fill=\"{}\"/>\n",
        color::SEND_BG
    ));
    svg.push_str("</svg>\n");
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, svg)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Pinned Rune revision and app version, stamped into release builds.
/// Tracks the single Rune rev in `vendor/VENDOR.md` (lockstep rule:
/// every `[patch.crates-io]` rev in `desktop-rune/Cargo.toml` and the
/// reference `vendor/opencode/packages/desktop/Cargo.toml` equals this value).
pub const RUNE_REV: &str = "295c17c77be13f6477935de0b390af7b1debc760";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_usage() {
    eprintln!(
        "stark-rune  (no arguments: opens the native shell window; requires --features rune-real)"
    );
    eprintln!("stark-rune --headless [--dump-tree <file>] [--golden <file>] [--script <type:<text>|mode:<Local|Cloud>|toggle:<chat_id>>]");
    eprintln!("stark-rune --rune-snap <png> [--rune-scene <screenshot|stress|settings|voice|attachments|ask>] [--rune-scale <n>]  (requires --features rune-real; real wgpu PNG)");
    eprintln!("stark-rune --rune-canvas-snap <png>  (1280x900 canvas map PNG)");
    eprintln!("stark-rune --rune-shell-snap <png> [--rune-route <home|stream|trace|cloud|memory|attachments|attachments-lightbox|ask|voice|group|group-loading|settings|palette|find|mermaid|history-fork|history-checkpoints|queue|document-preview|terminal|servers>]  (single-page shell PNG; all scenes land on the one page)");
    eprintln!("  shell keys: Ctrl+K palette, Ctrl+F find, Ctrl+Tab next session");
    eprintln!("stark-rune --replay-sse <file> [--prompt <text>]  (replay recorded SSE into transcript rows)");
    eprintln!("stark-rune --api-get <path> [--api-port <n>]  (live GET against stark-server)");
    eprintln!("stark-rune --background  (start in the system tray with only the Stark Island)");
    eprintln!("stark-rune --version  (app version + release channel)");
}

fn main() {
    // Web entry: no CLI in the browser — open the unified shell directly.
    // The shell adapts via `Cx::system_dark` / `Cx::safe_area` on device.
    #[cfg(all(target_arch = "wasm32", feature = "rune-real"))]
    {
        shell::run_shell_headless(vec![]);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        run_cli();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_cli() {
    // Before anything else: a `--apply-update` helper exits here before any
    // runtime init (upstream `updater::apply::run_if_asked`), and the updater
    // configuration is registered once for the process.
    #[cfg(feature = "rune-real")]
    {
        crate::updater::init();
        crate::updater::apply_run_if_asked();
    }
    // Stable taskbar identity shared with the installed shortcuts. Without
    // this Windows groups the Rune window separately from its pinned icon.
    #[cfg(windows)]
    unsafe {
        let app_id: Vec<u16> = "com.stark.rune\0".encode_utf16().collect();
        windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(app_id.as_ptr());
    }
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| a == "--version") {
        #[cfg(feature = "rune-real")]
        println!("{}", crate::updater::version_banner());
        #[cfg(not(feature = "rune-real"))]
        println!("stark-rune {APP_VERSION} (local)");
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--api-get") {
        #[cfg(not(feature = "rune-real"))]
        {
            let _ = pos;
            eprintln!("--api-get needs --features rune-real.");
            std::process::exit(2);
        }
        #[cfg(feature = "rune-real")]
        {
            let path = args.get(pos + 1).cloned().unwrap_or_else(|| {
                eprintln!("--api-get <path> is required");
                std::process::exit(2);
            });
            let mut port = 8124u16;
            let mut k = 0;
            while k < args.len() {
                if args[k] == "--api-port" && k + 1 < args.len() {
                    port = args[k + 1].parse().unwrap_or(port);
                    k += 2;
                    continue;
                }
                k += 1;
            }
            match transport::get_json("127.0.0.1", port, &path) {
                Ok(v) => println!("{v}"),
                Err(e) => {
                    eprintln!("GET {path}: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
    }
    if let Some(pos) = args.iter().position(|a| a == "--replay-sse") {
        #[cfg(not(feature = "rune-real"))]
        {
            let _ = pos;
            eprintln!("--replay-sse needs --features rune-real.");
            std::process::exit(2);
        }
        #[cfg(feature = "rune-real")]
        {
            let file = args.get(pos + 1).cloned().unwrap_or_else(|| {
                eprintln!("--replay-sse <file> is required");
                std::process::exit(2);
            });
            let mut prompt = String::from("hello");
            let mut k = 0;
            while k < args.len() {
                if args[k] == "--prompt" && k + 1 < args.len() {
                    prompt = args[k + 1].clone();
                    k += 2;
                    continue;
                }
                k += 1;
            }
            let bytes = std::fs::read_to_string(&file).unwrap_or_else(|e| {
                eprintln!("cannot read {file}: {e}");
                std::process::exit(1);
            });
            // Show the exact POST body a live run would send, then replay the
            // recorded stream into transcript rows for agent inspection.
            let req = stream::RunRequest {
                prompt,
                model: "Automatic Fallback".to_string(),
                temperature: 0.7,
                workspace_path: String::new(),
                workspace_id: crate::chats::HARNESS_WORKSPACE_ID.to_string(),
                attachments: Vec::new(),
                command_id: stream::next_command_id(),
                id: stream::next_message_id(),
                delivery: "steer".to_string(),
            };
            println!("request: {}", req.to_json());
            let mut state = rune_transcript::RuneTranscriptState::new_empty();
            let statuses = stream::replay(&mut state, &bytes);
            println!("frames: {}", statuses.len());
            println!("live: {}", state.live);
            for row in &state.rows {
                println!("{} [{}] {}", row.key, row.role, row.body);
            }
            return;
        }
    }
    if let Some(pos) = args.iter().position(|a| a == "--rune-canvas-snap") {
        #[cfg(not(feature = "rune-real"))]
        {
            let _ = pos;
            eprintln!("--rune-canvas-snap needs --features rune-real.");
            std::process::exit(2);
        }
        #[cfg(feature = "rune-real")]
        {
            let png = args.get(pos + 1).cloned().unwrap_or_else(|| {
                eprintln!("--rune-canvas-snap <png> is required");
                std::process::exit(2);
            });
            let mut run_args = vec![
                "--snap".to_string(),
                png,
                "--scale".to_string(),
                "1".to_string(),
            ];
            if let Some(at) = args.iter().position(|a| a == "--at") {
                if let Some(value) = args.get(at + 1) {
                    run_args.push("--at".to_string());
                    run_args.push(value.clone());
                }
            }
            rune_canvas::run_canvas_headless(run_args);
            return;
        }
    }
    if let Some(pos) = args.iter().position(|a| a == "--rune-shell-snap") {
        #[cfg(not(feature = "rune-real"))]
        {
            let _ = pos;
            eprintln!("--rune-shell-snap needs --features rune-real.");
            std::process::exit(2);
        }
        #[cfg(feature = "rune-real")]
        {
            let png = args.get(pos + 1).cloned().unwrap_or_else(|| {
                eprintln!("--rune-shell-snap <png> is required");
                std::process::exit(2);
            });
            let mut scene = String::from("home");
            let mut extra = Vec::new();
            let mut k = 0;
            while k < args.len() {
                if args[k] == "--rune-route" && k + 1 < args.len() {
                    scene = args[k + 1].clone();
                    k += 2;
                    continue;
                }
                // Pass Rune's own headless flags through (`--tree`, `--at`,
                // `--size`) so agent screenshots and rect dumps agree.
                if matches!(
                    args[k].as_str(),
                    "--tree" | "--at" | "--size" | "--frames" | "--script" | "--start"
                ) && k + 1 < args.len()
                {
                    extra.push(args[k].clone());
                    extra.push(args[k + 1].clone());
                    k += 2;
                    continue;
                }
                k += 1;
            }
            let mut run_args = vec![
                "--snap".to_string(),
                png,
                "--scene".to_string(),
                scene,
                "--scale".to_string(),
                "1".to_string(),
            ];
            run_args.extend(extra);
            shell::run_shell_headless(run_args);
            return;
        }
    }
    if let Some(pos) = args.iter().position(|a| a == "--rune-snap") {
        #[cfg(not(feature = "rune-real"))]
        {
            let _ = pos;
            eprintln!("--rune-snap needs --features rune-real (pinned rune checkout + GPU).");
            std::process::exit(2);
        }
        #[cfg(feature = "rune-real")]
        {
            let png = args.get(pos + 1).cloned().unwrap_or_else(|| {
                eprintln!("--rune-snap <png> is required");
                std::process::exit(2);
            });
            let mut scene = String::from("screenshot");
            let mut scale = String::from("2");
            let mut k = 0;
            while k < args.len() {
                if args[k] == "--rune-scene" && k + 1 < args.len() {
                    scene = args[k + 1].clone();
                    k += 2;
                    continue;
                }
                if args[k] == "--rune-scale" && k + 1 < args.len() {
                    scale = args[k + 1].clone();
                    k += 2;
                    continue;
                }
                k += 1;
            }
            rune_transcript::run_headless_or_windowed(vec![
                "--snap".to_string(),
                png,
                "--scene".to_string(),
                scene,
                "--scale".to_string(),
                scale,
            ]);
            return;
        }
    }
    // Start hidden with only the island + tray. The launcher passes this
    // through `STARK_BACKGROUND` on update restarts; direct launches use the
    // flag so a Start-with-Windows shortcut can opt in without a wrapper.
    if args.iter().any(|arg| arg == "--background") {
        #[cfg(feature = "rune-real")]
        {
            std::env::set_var("STARK_BACKGROUND", "1");
            shell::run_shell_headless(vec![]);
            return;
        }
        #[cfg(not(feature = "rune-real"))]
        {
            eprintln!("--background needs --features rune-real.");
            std::process::exit(2);
        }
    }

    // Double-click / plain invocation: open the native shell directly, the
    // same entry the browser build uses. A recognized CLI flag still runs
    // its command; unknown arguments fall through to the usage text.
    if args.len() == 1 {
        #[cfg(feature = "rune-real")]
        {
            shell::run_shell_headless(vec![]);
            return;
        }
        #[cfg(not(feature = "rune-real"))]
        {
            eprintln!("Opening the shell needs --features rune-real (pinned rune checkout + GPU).");
            std::process::exit(2);
        }
    }
    if !args.iter().any(|a| a == "--headless") {
        eprintln!("Stark Rune UI. Run with --headless or launch the app.");
        print_usage();
        std::process::exit(2);
    }
    let mut state = AppState::default();
    // Minimal script parser for agent-driven checks.
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--script" && i + 1 < args.len() {
            let spec = &args[i + 1];
            if let Some(text) = spec.strip_prefix("type:") {
                apply_input(&mut state, &ScriptInput::TypeComposer(text.to_string()));
            } else if let Some(mode) = spec.strip_prefix("mode:") {
                apply_input(&mut state, &ScriptInput::SwitchMode(mode.to_string()));
            } else if let Some(id) = spec.strip_prefix("toggle:") {
                apply_input(&mut state, &ScriptInput::ToggleRunning(id.to_string()));
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    let tree = view(&state);
    let mut dump = String::new();
    dump.push_str(&format!(
        "# stark-rune headless tree nodes={} routes={} sse={}\n",
        tree.count(),
        ROUTES.len(),
        SSE_EVENTS.len()
    ));
    dump.push_str(&tree.dump_string());
    let mut dump_path: Option<String> = None;
    let mut golden_path: Option<String> = None;
    let mut j = 0;
    while j < args.len() {
        if args[j] == "--dump-tree" && j + 1 < args.len() {
            dump_path = Some(args[j + 1].clone());
            j += 2;
            continue;
        }
        if args[j] == "--golden" && j + 1 < args.len() {
            golden_path = Some(args[j + 1].clone());
            j += 2;
            continue;
        }
        j += 1;
    }
    match dump_path {
        Some(p) => {
            if let Some(parent) = std::path::Path::new(&p).parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        eprintln!("dump-tree mkdir failed: {e}");
                        std::process::exit(1);
                    }
                }
            }
            if let Err(e) = std::fs::write(&p, &dump) {
                eprintln!("dump-tree write failed: {e}");
                std::process::exit(1);
            }
            println!("wrote {p}");
        }
        None => print!("{dump}"),
    }
    if let Some(g) = golden_path {
        if let Err(e) = write_svg_golden(&state, &g) {
            eprintln!("golden write failed: {e}");
            std::process::exit(1);
        }
        println!("wrote {g}");
    }
    let _ = print_usage;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_matches_screenshot_scene() {
        let s = AppState::default();
        assert_eq!(s.chats.len(), 2);
        assert_eq!(s.cards.len(), 4);
        let tree = view(&s);
        let dump = tree.dump_string();
        assert!(dump.contains("New Conversation"));
        assert!(dump.contains("arithmetic 329+3823"));
        assert!(dump.contains("composer"));
        // 1 root + 1 sidebar + search + 2 rows + 1 canvas + 4 cards + subtitles/messages/status + composer(3)
        assert!(tree.count() >= 20);
    }

    #[test]
    fn script_input_is_deterministic() {
        let mut s = AppState::default();
        apply_input(&mut s, &ScriptInput::TypeComposer("hello".into()));
        apply_input(&mut s, &ScriptInput::SwitchMode("Cloud".into()));
        apply_input(&mut s, &ScriptInput::ToggleRunning("chat-1".into()));
        assert_eq!(s.composer_text, "hello");
        assert_eq!(s.composer_mode, "Cloud");
        assert!(
            s.cards
                .iter()
                .find(|c| c.chat_id == "chat-1")
                .unwrap()
                .running
        );
        let dump = view(&s).dump_string();
        assert!(dump.contains("mode=Cloud"));
    }

    #[test]
    fn routes_cover_transcript_contract() {
        let routes: Vec<String> = ROUTES.iter().map(|(m, p)| format!("{m} {p}")).collect();
        for need in [
            "POST /api/chats/{chat_id}/run",
            "GET /api/chats/{chat_id}/events",
            "GET /api/chats/{chat_id}/log",
            "POST /api/steer",
            "GET /api/runs/active",
        ] {
            assert!(routes.iter().any(|r| r == need), "missing {need}");
        }
        assert_eq!(ROUTES.len(), 13, "route table drifted");
        for ev in ["server.connected", "log.synced", "state", "delta", "done"] {
            assert!(SSE_EVENTS.contains(&ev));
        }
    }
}
