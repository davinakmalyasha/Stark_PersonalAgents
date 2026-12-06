//! Command palette: a Stark-native search surface over shell actions and
//! sessions.
//!
//! The palette adds no new visual language: it reuses the settings sheet's
//! backdrop, radius, hairline and shadow, the sidebar's row and group-header
//! typography, and the titlebar's session glyphs. The pure matching lives in
//! `stark_kit::palette` so the same ordering can be tested without a renderer.

use rune::{col, row, text, text_input, El, ScrollSpec, TextStyle};

use crate::rune_canvas::RailTab;

/// The palette's search field and result rows use the same 13.5/13/10.5
/// sizes as the rest of the shell.
const QUERY_SIZE: f32 = 13.5;
const TITLE_SIZE: f32 = 12.5;
const META_SIZE: f32 = 10.5;
const GROUP_SIZE: f32 = 10.0;
const ROW_H: f32 = 38.0;
const CARD_W: f32 = 560.0;
const CARD_H: f32 = 440.0;
const HEAD_H: f32 = 52.0;

/// A command or session the palette can run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    NewChat,
    OpenSettings,
    OpenProviderKeys,
    OpenNotes,
    OpenStats,
    OpenRail(RailTab),
    TogglePanel,
    ForkSession,
    RestoreCheckpoint,
    OpenTerminal,
    OpenBrowser,
    SwitchServer,
    SendChatToCloud,
    NextSession,
    PreviousSession,
    CloseSession,
    SelectCard(String),
    OpenSession {
        workspace_id: String,
        chat_id: String,
    },
}

/// The glyph shown before a row's title. Kept as an enum so the view stays
/// free of app-specific icon constructors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteIcon {
    Plus,
    Settings,
    Chat,
    Code,
    Bot,
    Users,
    FolderKanban,
    Cloud,
    Memory,
    House,
    Notes,
    Stats,
    Panel,
    Shield,
    Fork,
    History,
    Terminal,
    Globe,
    Close,
}

/// One searchable row.
#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub id: String,
    pub title: String,
    /// The muted second line: a workspace + time for sessions, a hint for
    /// actions.
    pub subtitle: String,
    /// The section header; actions and sessions use stable names.
    pub group: &'static str,
    pub keywords: String,
    pub icon: PaletteIcon,
    /// A keycap shown at the trailing edge, when the action has one.
    pub shortcut: Option<&'static str>,
    pub action: PaletteAction,
    /// An open session draws the same quiet marker the titlebar's tab uses.
    pub open: bool,
    /// Preformatted relative time for session rows.
    pub stamp: String,
}

impl PaletteEntry {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        group: &'static str,
        icon: PaletteIcon,
        action: PaletteAction,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: String::new(),
            group,
            keywords: String::new(),
            icon,
            shortcut: None,
            action,
            open: false,
            stamp: String::new(),
        }
    }

    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = subtitle.into();
        self
    }

    pub fn keywords(mut self, keywords: impl Into<String>) -> Self {
        self.keywords = keywords.into();
        self
    }

    pub fn shortcut(mut self, shortcut: &'static str) -> Self {
        self.shortcut = Some(shortcut);
        self
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    pub fn stamp(mut self, stamp: impl Into<String>) -> Self {
        self.stamp = stamp.into();
        self
    }
}

/// The app state the palette owns. The query is a real `TextEdit` so the
/// runtime's focus, caret, selection and IME work exactly as in every other
/// Stark field.
#[derive(Debug, Clone, Default)]
pub struct CommandPaletteState {
    pub open: bool,
    pub query: rune::TextEdit,
    pub selected: usize,
}

impl CommandPaletteState {
    pub fn open(&mut self) {
        self.open = true;
        self.query = rune::TextEdit::new("");
        self.query.focused = true;
        self.selected = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.focused = false;
    }

    /// Open with a prefilled query, as a future keybind may.
    pub fn open_with(&mut self, query: &str) {
        self.open();
        self.query = rune::TextEdit::new(query);
        self.query.focus = query.len();
        self.query.focused = true;
    }
}

/// The host boundary shared by the shell and test doubles.
pub trait PaletteHost: 'static {
    fn palette(&self) -> &CommandPaletteState;
    fn palette_mut(&mut self) -> &mut CommandPaletteState;
    fn palette_entries(&self) -> Vec<PaletteEntry>;
    fn palette_run(&mut self, action: PaletteAction, tx: &mut rune::Tx);
    /// A blocking modal owns the screen; the palette must not open above it.
    fn palette_blocked(&self) -> bool {
        false
    }
}

/// The rows that match `query`, in palette order.
///
/// Commands stay before sessions, matching the reference palette; inside a
/// group a closer title match leads, then an open session, then the incoming
/// order (which the shell already sorts newest-first).
pub fn filtered_entries(entries: Vec<PaletteEntry>, query: &str) -> Vec<PaletteEntry> {
    let needle = query.trim();
    if needle.is_empty() {
        return entries;
    }

    let mut scored: Vec<(i32, usize, PaletteEntry)> = entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let extras = [entry.subtitle.as_str(), entry.keywords.as_str()];
            stark_kit::palette::score(needle, &entry.title, &extras)
                .map(|score| (score, index, entry))
        })
        .collect();

    scored.sort_by(|a, b| {
        let group = group_rank(&a.2).cmp(&group_rank(&b.2));
        group
            .then_with(|| {
                if group_rank(&a.2) == 1 {
                    b.2.open.cmp(&a.2.open)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| a.1.cmp(&b.1))
    });

    scored.into_iter().map(|(_, _, entry)| entry).collect()
}

fn group_rank(entry: &PaletteEntry) -> u8 {
    u8::from(entry.group != "Actions")
}

fn selected_index(state: &CommandPaletteState, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        state.selected.min(len - 1)
    }
}

/// Move the highlight, wrapping at both ends like the reference list.
pub fn move_selection<S: PaletteHost>(s: &mut S, delta: i32, tx: &mut rune::Tx) {
    let entries = filtered_entries(s.palette_entries(), &s.palette().query.text);
    if entries.is_empty() {
        return;
    }
    let len = entries.len();
    let current = selected_index(s.palette(), len);
    let next = if delta >= 0 {
        (current + 1) % len
    } else if current == 0 {
        len - 1
    } else {
        current - 1
    };
    s.palette_mut().selected = next;
    tx.scroll_into_view(format!("command-palette-row-{}", entries[next].id));
}

fn first_or_last<S: PaletteHost>(s: &mut S, last: bool, tx: &mut rune::Tx) {
    let entries = filtered_entries(s.palette_entries(), &s.palette().query.text);
    let Some(entry) = (if last {
        entries.last()
    } else {
        entries.first()
    }) else {
        return;
    };
    let index = if last { entries.len() - 1 } else { 0 };
    let key = format!("command-palette-row-{}", entry.id);
    s.palette_mut().selected = index;
    tx.scroll_into_view(key);
}

pub fn run_selected<S: PaletteHost>(s: &mut S, tx: &mut rune::Tx) {
    let entries = filtered_entries(s.palette_entries(), &s.palette().query.text);
    if entries.is_empty() {
        return;
    }
    let entry = entries[selected_index(s.palette(), entries.len())].clone();
    s.palette_mut().close();
    s.palette_run(entry.action, tx);
}

fn palette_shortcut(key: &rune::KeyEvent) -> bool {
    if key.mods.alt {
        return false;
    }
    if key.is_command('k') {
        return !key.mods.shift;
    }
    key.is_command('p') && key.mods.shift
}

/// Global key entry. Wired through `AppSpec::on_key`, so it runs before a
/// focused text field's editor and can claim Ctrl+K from the composer.
pub fn handle_key<S: PaletteHost>(s: &mut S, key: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if !s.palette().open {
        if palette_shortcut(key) && !s.palette_blocked() {
            tx.blur();
            s.palette_mut().open();
            return true;
        }
        return false;
    }

    match &key.key {
        rune::Key::Escape => {
            s.palette_mut().close();
            true
        }
        rune::Key::Up => {
            move_selection(s, -1, tx);
            true
        }
        rune::Key::Down => {
            move_selection(s, 1, tx);
            true
        }
        rune::Key::Home => {
            first_or_last(s, false, tx);
            true
        }
        rune::Key::End => {
            first_or_last(s, true, tx);
            true
        }
        rune::Key::Enter if !key.mods.shift => {
            run_selected(s, tx);
            true
        }
        _ if palette_shortcut(key) => {
            s.palette_mut().close();
            true
        }
        _ => false,
    }
}

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    rune::Color { r, g, b, a }
}

fn style(size: f32, weight: u16) -> TextStyle {
    TextStyle::new(size, weight as f32)
}

fn icon_shape(icon: PaletteIcon, size: f32, color: rune::Color) -> rune::Shape {
    match icon {
        PaletteIcon::Plus => crate::icons::plus(size, color),
        PaletteIcon::Settings => crate::icons::settings(size, color),
        PaletteIcon::Chat => crate::shell::tab_chat_icon(size, color),
        PaletteIcon::Code => crate::shell::tab_code_icon(size, color),
        PaletteIcon::Bot => crate::rune_canvas::bot_icon(size, color),
        PaletteIcon::Users => crate::icons::users(size, color),
        PaletteIcon::FolderKanban => crate::icons::folder_kanban(size, color),
        PaletteIcon::Cloud => crate::icons::cloud(size, color),
        PaletteIcon::Memory => crate::icons::sticky_note(size, color),
        PaletteIcon::House => crate::shell::icon_home(size, color),
        PaletteIcon::Notes => crate::icons::sticky_note(size, color),
        PaletteIcon::Stats => crate::icons::clock(size, color),
        PaletteIcon::Panel => crate::icons::panel_right_open(size, color),
        PaletteIcon::Shield => crate::icons::shield(size, color),
        PaletteIcon::Fork => crate::icons::git_branch(size, color),
        PaletteIcon::History => crate::icons::history(size, color),
        PaletteIcon::Terminal => crate::icons::terminal(size, color),
        PaletteIcon::Globe => crate::icons::globe(size, color),
        PaletteIcon::Close => crate::icons::x(size, color),
    }
}

fn keycap(prefix: &str, label: &str) -> El {
    rune::el()
        .key(format!("palette-keycap-{prefix}-{label}"))
        .h(18.0)
        .min_w(18.0)
        .px(5.0)
        .radius(5.0)
        .center()
        .fill(rgba(1.0, 1.0, 1.0, 0.04))
        .border(1.0, rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .inert()
        .child(
            text(label.to_uppercase())
                .font(style(9.5, 500))
                .color(ink("#71717a")),
        )
}

fn group_header(label: &'static str, first: bool) -> El {
    let mut header = text(label.to_uppercase())
        .key(format!("palette-group-{label}"))
        .w_full()
        .px(8.0)
        .pt(if first { 4.0 } else { 10.0 })
        .pb(4.0)
        .font({
            let mut style = style(GROUP_SIZE, 600);
            style.tracking = 1.0;
            style
        })
        .color(ink("#52525b"));
    if !first {
        header = header.mt(2.0);
    }
    header
}

fn palette_row<S: PaletteHost>(entry: &PaletteEntry, selected: bool) -> El {
    let fg = if selected { "#e4e4e7" } else { "#a1a1aa" };
    let title_color = if selected { "#fafafa" } else { "#e4e4e7" };
    let icon_color = if selected { "#d4d4d8" } else { "#71717a" };

    let mut item = row()
        .key(format!("command-palette-row-{}", entry.id))
        .role("option")
        .label(format!("{} {}", entry.group, entry.title))
        .help(entry.title.clone())
        .w_full()
        .min_h(ROW_H)
        .items_center()
        .gap(10.0)
        .pl(10.0)
        .pr(8.0)
        .py(6.0)
        .radius(8.0)
        .fill(if selected {
            rgba(1.0, 1.0, 1.0, 0.09)
        } else {
            rgba(0.0, 0.0, 0.0, 0.0)
        })
        .hover(rgba(1.0, 1.0, 1.0, 0.05))
        .hover_group();

    // An open session keeps the quiet two-point marker the reference palette
    // puts before the project avatar; the spacer keeps every title aligned.
    if entry.open {
        item = item.child(
            rune::el()
                .key(format!("palette-open-{}", entry.id))
                .w(2.0)
                .h(12.0)
                .radius(1.0)
                .inert()
                .fill(rgba(1.0, 1.0, 1.0, 0.14)),
        );
    } else {
        item = item.child(rune::el().w(2.0).h(12.0).inert());
    }

    item = item.child(
        rune::el()
            .key(format!("palette-icon-{}", entry.id))
            .size(14.0, 14.0)
            .inert()
            .shape(icon_shape(entry.icon, 14.0, ink(icon_color))),
    );

    let mut copy = col()
        .key(format!("palette-copy-{}", entry.id))
        .grow(1.0)
        .min_w(0.0);
    copy = copy.child(
        text(entry.title.clone())
            .key(format!("palette-title-{}", entry.id))
            .w_full()
            .truncate()
            .help_when_truncated(entry.title.clone())
            .font(style(TITLE_SIZE, 400))
            .color(ink(title_color)),
    );
    if !entry.subtitle.is_empty() {
        copy = copy.child(
            text(entry.subtitle.clone())
                .key(format!("palette-subtitle-{}", entry.id))
                .w_full()
                .truncate()
                .font(style(META_SIZE, 400))
                .color(ink(fg)),
        );
    }
    item = item.child(copy);

    if !entry.stamp.is_empty() {
        item = item.child(
            text(entry.stamp.clone())
                .key(format!("palette-stamp-{}", entry.id))
                .font(crate::motion::tabular(style(META_SIZE, 400)))
                .color(ink("#52525b")),
        );
    }
    if let Some(shortcut) = entry.shortcut {
        let mut chips = row()
            .key(format!("palette-shortcut-{}", entry.id))
            .items_center()
            .gap(2.0);
        for part in shortcut.split('+') {
            chips = chips.child(keycap(entry.id.as_str(), part));
        }
        item = item.child(chips);
    }

    let action = entry.action.clone();
    item.on_press_tx(move |s: &mut S, tx: &mut rune::Tx| {
        s.palette_mut().close();
        s.palette_run(action.clone(), tx);
    })
}

/// The overlay. It mounts at the shell root, above the transcript and below a
/// pairing gate, exactly like the settings sheet.
pub fn palette_overlay<S: PaletteHost>(s: &S, width: f32, height: f32) -> El {
    let state = s.palette();
    if !state.open {
        return rune::el().key("command-palette-empty");
    }

    let entries = filtered_entries(s.palette_entries(), &state.query.text);
    let selected = selected_index(state, entries.len());
    let card_w = CARD_W.min((width - 32.0).max(0.0));
    let card_h = CARD_H.min((height - 40.0).max(0.0)).max(180.0);

    let head = row()
        .key("command-palette-head")
        .w_full()
        .h(HEAD_H)
        .items_center()
        .gap(10.0)
        .px(14.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(1.0, 1.0, 1.0, 0.08))
        .border_layout()
        .child(
            rune::el()
                .key("command-palette-search-icon")
                .size(13.0, 13.0)
                .inert()
                .shape(crate::rune_canvas::search_icon(ink("#71717a"))),
        )
        .child(
            text_input(&state.query, style(QUERY_SIZE, 400))
                .key("command-palette-query")
                .label("Search chats and commands")
                .single_line()
                .grow(1.0)
                .min_w(0.0)
                .h(20.0)
                .placeholder("Search chats and commands…", ink("#52525b"))
                .caret(ink("#f2f2f4"), crate::motion::TEXT_SELECTION)
                .on_edit(|s: &mut S| {
                    let p = s.palette_mut();
                    p.selected = 0;
                    &mut p.query
                })
                // A new query starts at the top. The field keeps its own editor
                // for text and caret movement; the palette's navigation runs
                // before it so ↑/↓/Enter never move the caret or focus.
                .on_input_key(|s: &mut S, key: &rune::KeyEvent, tx: &mut rune::Tx| {
                    if handle_key(s, key, tx) {
                        return true;
                    }
                    if matches!(
                        key.key,
                        rune::Key::Text(_) | rune::Key::Backspace | rune::Key::Delete
                    ) {
                        tx.scroll_to_y("command-palette-list", 0.0);
                    }
                    false
                }),
        )
        .child(keycap("head", "Esc"));

    let mut list = col()
        .key("command-palette-list")
        .w_full()
        .max_h(card_h - HEAD_H)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(18.0)
        .px(6.0)
        .py(6.0)
        .gap(1.0);

    if entries.is_empty() {
        list = list.child(
            row()
                .key("command-palette-no-results")
                .w_full()
                .justify_center()
                .py(36.0)
                .child(
                    text("No matches".to_string())
                        .font(style(12.5, 400))
                        .color(ink("#52525b")),
                ),
        );
    } else {
        let mut group = "";
        for (index, entry) in entries.iter().enumerate() {
            if entry.group != group {
                list = list.child(group_header(entry.group, group.is_empty()));
                group = entry.group;
            }
            list = list.child(palette_row::<S>(entry, index == selected));
        }
    }

    let card = col()
        .key("command-palette")
        .w(card_w)
        .max_h(card_h)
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
        .modal(true, |s: &mut S| s.palette_mut().close())
        .transition(crate::motion::modal_enter())
        .child(head)
        .child(list);

    let backdrop = rune::el()
        .key("command-palette-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(rgba(0.0, 0.0, 0.0, 0.70))
        .backdrop_blur(12.0)
        .transition(crate::motion::backdrop_enter());

    rune::el()
        .key("command-palette-overlay")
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
    use rune::{Cx, Env, Key, KeyEvent, Mods, Runtime, Tx};

    #[derive(Default)]
    struct Host {
        palette: CommandPaletteState,
        entries: Vec<PaletteEntry>,
        ran: Vec<PaletteAction>,
        blocked: bool,
    }

    impl PaletteHost for Host {
        fn palette(&self) -> &CommandPaletteState {
            &self.palette
        }
        fn palette_mut(&mut self) -> &mut CommandPaletteState {
            &mut self.palette
        }
        fn palette_entries(&self) -> Vec<PaletteEntry> {
            self.entries.clone()
        }
        fn palette_run(&mut self, action: PaletteAction, _tx: &mut Tx) {
            self.ran.push(action);
        }
        fn palette_blocked(&self) -> bool {
            self.blocked
        }
    }

    fn host() -> Host {
        Host {
            entries: vec![
                PaletteEntry::new(
                    "command:new",
                    "New chat",
                    "Actions",
                    PaletteIcon::Plus,
                    PaletteAction::NewChat,
                )
                .keywords("create session"),
                PaletteEntry::new(
                    "command:settings",
                    "Open settings",
                    "Actions",
                    PaletteIcon::Settings,
                    PaletteAction::OpenSettings,
                )
                .subtitle("Preferences, providers, updates"),
                PaletteEntry::new(
                    "session:ws:one",
                    "Fix the login flow",
                    "Sessions",
                    PaletteIcon::Chat,
                    PaletteAction::OpenSession {
                        workspace_id: "ws".into(),
                        chat_id: "one".into(),
                    },
                )
                .subtitle("General · 2h")
                .open(true)
                .stamp("2h"),
            ],
            ..Host::default()
        }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        palette_overlay(s, 1280.0, 900.0)
    }

    #[test]
    fn filtered_commands_lead_and_open_sessions_lead_their_group() {
        let host = host();
        let rows = filtered_entries(host.entries.clone(), "");
        assert_eq!(rows[0].title, "New chat");

        let rows = filtered_entries(host.entries, "o");
        let groups: Vec<&str> = rows.iter().map(|row| row.group).collect();
        assert!(groups
            .windows(2)
            .all(|pair| pair[0] == "Actions" || pair[1] == "Sessions"));
    }

    #[test]
    fn a_query_narrows_to_case_insensitive_matches() {
        let host = host();
        let rows = filtered_entries(host.entries.clone(), "LOGIN");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Fix the login flow");

        assert!(filtered_entries(host.entries, "nothing").is_empty());
    }

    #[test]
    fn the_overlay_renders_rows_and_the_no_match_state() {
        let mut rt = Runtime::new(host(), view, (1280.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("command-palette").is_none(), "closed by default");
        rt.update(|s, _| s.palette.open_with(""));
        rt.frame(0.0);
        assert!(rt.find("command-palette").is_some());
        assert!(rt.find("command-palette-query").is_some());
        assert!(rt.find("command-palette-row-command:new").is_some());
        assert!(rt.find("command-palette-row-session:ws:one").is_some());

        rt.update(|s, _| s.palette.query = rune::TextEdit::new("zzz"));
        rt.frame(0.0);
        assert!(rt.find("command-palette-no-results").is_some());
    }

    #[test]
    fn keyboard_navigation_wraps_and_enter_runs_the_selected_row() {
        let mut s = host();
        s.palette.open();
        let mut tx = Tx::default();
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Down,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.palette.selected, 1);
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Down,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.palette.selected, 2);
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Down,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.palette.selected, 0, "down wraps");
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Up,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.palette.selected, 2, "up wraps");

        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Home,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.palette.selected, 0);
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::End,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.palette.selected, 2);

        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Enter,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert!(!s.palette.open);
        assert_eq!(
            s.ran,
            [PaletteAction::OpenSession {
                workspace_id: "ws".into(),
                chat_id: "one".into()
            }]
        );
    }

    #[test]
    fn ctrl_k_opens_and_escape_closes_and_a_blocked_modal_wins() {
        let mut s = host();
        let mut tx = Tx::default();
        let open = KeyEvent {
            key: Key::Command('k'),
            mods: Mods {
                cmd: true,
                ctrl: true,
                ..Mods::default()
            },
        };
        assert!(handle_key(&mut s, &open, &mut tx));
        assert!(s.palette.open);
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Escape,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert!(!s.palette.open);

        s.blocked = true;
        assert!(!handle_key(&mut s, &open, &mut tx));
        assert!(!s.palette.open);
    }

    #[test]
    fn typing_resets_the_selection_and_filters_the_view() {
        let mut s = host();
        s.palette.open();
        s.palette.selected = 2;
        let mut rt = Runtime::new(s, view, (1280.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);

        rt.key(KeyEvent {
            key: Key::Text("s".into()),
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert_eq!(rt.state.palette.query.text, "s");
        assert_eq!(
            rt.state.palette.selected, 0,
            "a new query starts at the top"
        );
        assert!(rt.find("command-palette-row-command:settings").is_some());
        assert!(rt.find("command-palette-row-session:ws:one").is_none());
    }

    #[test]
    fn backdrop_press_dismisses_the_palette() {
        // Upstream's modal scope changed in `3592b1e`: a press behind a
        // full-screen overlay is matched by geometry, not just focus. The
        // palette keeps its card as the modal root with the scrim as a
        // sibling; clicking the scrim's corner must still dismiss.
        let mut s = host();
        s.palette.open();
        let mut rt = Runtime::new(s, view, (1280.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("command-palette").is_some(), "palette mounted");
        rt.pointer_down(8.0, 8.0);
        rt.pointer_up(8.0, 8.0);
        rt.frame(0.0);
        assert!(!rt.state.palette.open, "backdrop press closes the palette");
    }
}
