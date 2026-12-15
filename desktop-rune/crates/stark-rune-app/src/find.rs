//! In-session find: a compact floating search bar over the active transcript.
//!
//! The surface is Rune's `FindBar` (query field, match count, previous/next,
//! close) on Stark's neutral kit tokens. The matching engine stays here: Ctrl+F
//! opens and selects its text, Escape closes, Enter/ArrowDown moves to the next
//! match, Shift+Enter or ArrowUp to the previous one. Matches are counted
//! across every occurrence in a row, and the active row is revealed through the
//! transcript's own virtual scroller.

use rune::El;

use crate::rune_transcript::RowData;

/// One occurrence of the query in a transcript row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindMatch {
    pub row: usize,
    pub key: String,
    pub occurrence: usize,
    pub preview: String,
}

/// The bar's state. It lives on the shell so switching tabs reuses the same
/// open bar and searches the newly active transcript.
#[derive(Debug, Clone, Default)]
pub struct FindState {
    pub open: bool,
    pub query: rune::TextEdit,
    /// Index into the current match list.
    pub active: usize,
    /// The row key for the active match, exposed for hosts that paint a
    /// match highlight. The shell currently reveals the row through the
    /// transcript's scroller without changing the row's paint.
    pub active_key: Option<String>,
    /// The query changed; the next poll scrolls to the first match.
    pub dirty: bool,
    /// Matches for `matches_query`, recomputed only when the query or the
    /// transcript's shape changes. The view reads this instead of rescanning
    /// the transcript every frame.
    pub matches: Vec<FindMatch>,
    pub matches_query: String,
    pub rows_signature: (usize, u64, u64),
}

impl FindState {
    pub fn open(&mut self) {
        self.open = true;
        self.query = rune::TextEdit::new("");
        self.query.focused = true;
        self.active = 0;
        self.active_key = None;
        self.dirty = true;
        self.matches.clear();
        self.matches_query.clear();
        self.rows_signature = (0, 0, 0);
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.focused = false;
        self.active_key = None;
        self.dirty = false;
        self.matches.clear();
        self.matches_query.clear();
        self.rows_signature = (0, 0, 0);
    }

    /// Focus the field and select its current text, as Ctrl+F does while the
    /// bar is already open.
    pub fn refocus(&mut self) {
        self.query.focused = true;
        self.query.anchor = 0;
        self.query.focus = self.query.text.len();
    }
}

/// The host boundary shared by the shell and test doubles.
pub trait FindHost: 'static {
    fn find(&self) -> &FindState;
    fn find_mut(&mut self) -> &mut FindState;
    fn find_rows(&self) -> &[RowData];
    /// Element key to reveal for a Stark row key (identity by default;
    /// the canonical timeline keys rows differently — see the shell impl).
    fn find_reveal_key(&self, key: &str) -> String {
        key.to_string()
    }
    /// Another modal owns the screen, so Ctrl+F must not open over it.
    fn find_blocked(&self) -> bool {
        false
    }
}

/// Every occurrence of `query` in the transcript, in row order.
pub fn find_matches(rows: &[RowData], query: &str) -> Vec<FindMatch> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    for (row_index, row) in rows.iter().enumerate() {
        let text = searchable_text(row);
        if text.is_empty() {
            continue;
        }
        let lower = text.to_lowercase();
        for (occurrence, (at, _)) in lower.match_indices(needle.as_str()).enumerate() {
            matches.push(FindMatch {
                row: row_index,
                key: row.key.clone(),
                occurrence,
                preview: preview(text, at, needle.len()),
            });
        }
    }
    matches
}

/// The text a row contributes to find. Assistant rows prefer their presented
/// answer; the raw body fills tool-only and user rows.
fn searchable_text(row: &RowData) -> &str {
    if !row.final_text.is_empty() {
        &row.final_text
    } else if !row.body.is_empty() {
        &row.body
    } else {
        &row.raw_body
    }
}

fn boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// A flat, bounded excerpt around one match. Byte offsets come from the
/// lowercased text; both ends are snapped to char boundaries so a non-ASCII
/// row never panics.
fn preview(text: &str, at: usize, len: usize) -> String {
    let start = boundary(text, at.saturating_sub(36));
    let end = boundary(text, at.saturating_add(len).saturating_add(48));
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(
        &text[start..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    );
    if end < text.len() {
        out.push('…');
    }
    let flat: String = out.chars().take(96).collect();
    if flat.chars().count() < out.chars().count() {
        format!("{flat}…")
    } else {
        flat
    }
}

fn selected(s: &FindState, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        s.active.min(len - 1)
    }
}

/// A cheap shape check for the transcript: row count, key sequence and the
/// total searchable length. Streaming text grows the last value; appends and
/// history replacements change the count or keys.
fn rows_signature(rows: &[RowData]) -> (usize, u64, u64) {
    let mut keys = 0xcbf2_9ce4_8422_2325u64;
    let mut text_len = 0u64;
    for row in rows {
        for byte in row.key.bytes() {
            keys ^= u64::from(byte);
            keys = keys.wrapping_mul(0x0000_0100_0000_01b3);
        }
        keys ^= 0xff;
        keys = keys.wrapping_mul(0x0000_0100_0000_01b3);
        text_len += searchable_text(row).len() as u64;
    }
    (rows.len(), keys, text_len)
}

/// Recompute matches when the query or transcript shape changed, then reveal
/// the first match of a new query. The result is cached on `FindState`, so the
/// bar's per-frame count is free while a long transcript streams.
pub fn sync<S: FindHost>(s: &mut S, tx: &mut rune::Tx) -> bool {
    if !s.find().open {
        return false;
    }
    let signature = rows_signature(s.find_rows());
    let query = s.find().query.text.trim().to_lowercase();
    let query_changed = query != s.find().matches_query;
    if !query_changed && signature == s.find().rows_signature && !s.find().dirty {
        return false;
    }

    let matches = if query.is_empty() {
        Vec::new()
    } else {
        find_matches(s.find_rows(), &query)
    };
    let previous_active = s.find().matches.get(s.find().active).cloned();
    let kept = previous_active.and_then(|old| {
        matches
            .iter()
            .position(|hit| hit.key == old.key && hit.occurrence == old.occurrence)
    });

    let find = s.find_mut();
    let active = if query_changed {
        0
    } else {
        kept.unwrap_or_else(|| find.active.min(matches.len().saturating_sub(1)))
    };
    let key = matches.get(active).map(|hit| hit.key.clone());
    let scroll = query_changed && key.is_some();

    find.dirty = false;
    find.matches = matches;
    find.matches_query = query;
    find.rows_signature = signature;
    find.active = active;
    find.active_key = key.clone();

    if scroll {
        if let Some(key) = key {
            tx.scroll_center(s.find_reveal_key(&key));
        }
    }
    true
}

/// Move the active match, wrapping at both ends.
pub fn move_match<S: FindHost>(s: &mut S, delta: isize, tx: &mut rune::Tx) {
    let normalized = s.find().query.text.trim().to_lowercase();
    if s.find().dirty || s.find().matches_query != normalized {
        sync(s, tx);
    }
    let len = s.find().matches.len();
    if len == 0 {
        return;
    }
    let current = selected(s.find(), len);
    let next = if delta >= 0 {
        (current + 1) % len
    } else if current == 0 {
        len - 1
    } else {
        current - 1
    };
    let key = s.find().matches[next].key.clone();
    let find = s.find_mut();
    find.active = next;
    find.active_key = Some(key.clone());
    tx.scroll_center(s.find_reveal_key(&key));
}

fn find_shortcut(key: &rune::KeyEvent) -> bool {
    key.is_command('f') && !key.mods.shift && !key.mods.alt
}

/// Global key entry, wired through the shell's `AppSpec::on_key`.
pub fn handle_key<S: FindHost>(s: &mut S, key: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if !s.find().open {
        if find_shortcut(key) && !s.find_blocked() {
            tx.blur();
            s.find_mut().open();
            return true;
        }
        return false;
    }

    if find_shortcut(key) {
        tx.blur();
        s.find_mut().refocus();
        return true;
    }

    match &key.key {
        rune::Key::Escape => {
            s.find_mut().close();
            true
        }
        rune::Key::Enter => {
            move_match(s, if key.mods.shift { -1 } else { 1 }, tx);
            true
        }
        rune::Key::Down => {
            move_match(s, 1, tx);
            true
        }
        rune::Key::Up => {
            move_match(s, -1, tx);
            true
        }
        _ => false,
    }
}

/// The floating bar at the transcript's trailing top edge.
pub fn find_bar<S: FindHost>(s: &S, x: f32, y: f32, width: f32) -> El {
    let state = s.find();
    if !state.open {
        return rune::el().key("find-bar-empty");
    }

    let count = state.matches.len();
    let active = selected(state, count);
    let bar_w = 300.0_f32.min((width - 32.0).max(0.0));
    let matches = (count > 0).then_some(active);

    let bar = crate::rune_transcript::with_kit(|kit| {
        rune_kit::FindBar::new(&state.query)
            .appearance(rune_kit::FindBarAppearance::Floating)
            .width(Some(bar_w))
            .matches(matches, count)
            .label("Find in chat")
            .placeholder("Find in chat…")
            .input_label("Find in chat")
            .input_key("find-query")
            .previous_shortcut("shift+enter")
            .next_shortcut("enter")
            .close_shortcut("escape")
            .on_edit(|s: &mut S| {
                let find = s.find_mut();
                find.active = 0;
                find.dirty = true;
                &mut find.query
            })
            .on_change(|s: &mut S, tx: &mut rune::Tx| {
                sync(s, tx);
            })
            .on_step(|s: &mut S, forward: bool, tx: &mut rune::Tx| {
                move_match(s, if forward { 1 } else { -1 }, tx);
            })
            // Enter is owned by the app-level `handle_key` so the same
            // shortcut works while focus is outside the field; the bar keeps
            // the button presses and Escape.
            .on_enter(|_s: &mut S, _forward: bool, _tx: &mut rune::Tx| false)
            .on_close(|s: &mut S, _tx: &mut rune::Tx| s.find_mut().close())
            .build(kit)
    });
    rune::el()
        .key("find-bar")
        .absolute(x, y)
        .w(bar_w)
        .child(bar)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Key, KeyEvent, Mods, Runtime, Tx};

    fn row(key: &str, body: &str) -> RowData {
        RowData {
            key: key.to_string(),
            body: body.to_string(),
            ..RowData::default()
        }
    }

    #[derive(Default)]
    struct Host {
        find: FindState,
        rows: Vec<RowData>,
        blocked: bool,
    }

    impl FindHost for Host {
        fn find(&self) -> &FindState {
            &self.find
        }
        fn find_mut(&mut self) -> &mut FindState {
            &mut self.find
        }
        fn find_rows(&self) -> &[RowData] {
            &self.rows
        }
        fn find_blocked(&self) -> bool {
            self.blocked
        }
    }

    fn host() -> Host {
        Host {
            find: FindState::default(),
            rows: vec![
                row("u1", "Ship the login fix today"),
                row("a1", "The login flow now keeps its redirect."),
                row("a2", "No other login changes."),
            ],
            blocked: false,
        }
    }

    fn view(s: &Host, _: &mut Cx<Host>) -> El {
        find_bar(s, 900.0, 60.0, 1280.0)
    }

    #[test]
    fn every_occurrence_is_counted_in_row_order() {
        let rows = &host().rows;
        let matches = find_matches(rows, "LOGIN");
        assert_eq!(matches.len(), 3);
        assert_eq!(matches[0].key, "u1");
        assert_eq!(matches[0].occurrence, 0);
        assert_eq!(matches[1].key, "a1");
        assert_eq!(matches[2].key, "a2");
        assert!(matches[0].preview.to_lowercase().contains("login"));
    }

    #[test]
    fn multiple_matches_in_one_row_keep_their_occurrence_index() {
        let rows = vec![row("a1", "login login login")];
        let matches = find_matches(&rows, "login");
        assert_eq!(matches.len(), 3);
        assert_eq!(
            matches.iter().map(|m| m.occurrence).collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }

    #[test]
    fn an_empty_query_has_no_matches() {
        assert!(find_matches(&host().rows, "").is_empty());
        assert!(find_matches(&host().rows, "   ").is_empty());
    }

    #[test]
    fn enter_and_arrows_move_the_active_match_and_escape_closes() {
        let mut s = host();
        s.find.open();
        s.find.query = rune::TextEdit::new("login");
        let mut tx = Tx::default();
        assert!(sync(&mut s, &mut tx));

        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Enter,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.find.active, 1);
        assert_eq!(s.find.active_key.as_deref(), Some("a1"));
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Down,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.find.active_key.as_deref(), Some("a2"));
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Enter,
                mods: Mods {
                    shift: true,
                    ..Mods::default()
                }
            },
            &mut tx
        ));
        assert_eq!(s.find.active_key.as_deref(), Some("a1"));
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Up,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.find.active_key.as_deref(), Some("u1"));
        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Up,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert_eq!(s.find.active_key.as_deref(), Some("a2"), "up wraps");

        assert!(handle_key(
            &mut s,
            &KeyEvent {
                key: Key::Escape,
                mods: Mods::default()
            },
            &mut tx
        ));
        assert!(!s.find.open);
    }

    #[test]
    fn ctrl_f_opens_selects_and_respects_a_blocking_modal() {
        let mut s = host();
        let mut tx = Tx::default();
        let open = KeyEvent {
            key: Key::Command('f'),
            mods: Mods {
                cmd: true,
                ctrl: true,
                ..Mods::default()
            },
        };
        assert!(handle_key(&mut s, &open, &mut tx));
        assert!(s.find.open);
        assert!(s.find.query.focused);

        s.find.query = rune::TextEdit::new("login");
        assert!(handle_key(&mut s, &open, &mut tx));
        assert_eq!(s.find.query.anchor, 0);
        assert_eq!(s.find.query.focus, 5);

        s.find.close();
        s.blocked = true;
        assert!(!handle_key(&mut s, &open, &mut tx));
        assert!(!s.find.open);
    }

    #[test]
    fn sync_caches_matches_until_the_query_or_rows_change() {
        let mut s = host();
        s.find.open();
        s.find.query = rune::TextEdit::new("login");
        let mut tx = Tx::default();
        assert!(sync(&mut s, &mut tx));
        assert_eq!(s.find.matches.len(), 3);
        assert_eq!(s.find.active_key.as_deref(), Some("u1"));

        // The same query and shape do no work on the next frame.
        assert!(!sync(&mut s, &mut tx));

        // Casing and surrounding whitespace keep the cached result.
        s.find.query = rune::TextEdit::new("  LOGIN  ");
        assert!(!sync(&mut s, &mut tx));
        assert_eq!(s.find.matches.len(), 3);

        // A new row changes the shape and brings the new occurrence in.
        s.rows.push(row("a3", "Another login note."));
        assert!(sync(&mut s, &mut tx));
        assert_eq!(s.find.matches.len(), 4);

        // A different query rescans and reveals its first match.
        s.find.query = rune::TextEdit::new("redirect");
        assert!(sync(&mut s, &mut tx));
        assert_eq!(s.find.matches.len(), 1);
        assert_eq!(s.find.active_key.as_deref(), Some("a1"));
    }

    #[test]
    fn the_bar_renders_count_buttons_and_no_results() {
        let mut s = host();
        s.find.open();
        s.find.query = rune::TextEdit::new("login");
        let mut tx = Tx::default();
        assert!(sync(&mut s, &mut tx));
        let mut rt = Runtime::new(s, view, (1280.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("find-bar").is_some());
        assert!(rt.find("find-query").is_some());
        assert!(rt.find("status").is_some());
        assert!(rt.find("prev").is_some());
        assert!(rt.find("next").is_some());
        assert!(rt.find("close").is_some());

        rt.update(|s, _| s.find.query = rune::TextEdit::new("nothing"));
        rt.update(|s, tx| {
            sync(s, tx);
        });
        rt.frame(0.0);
        assert!(rt.find("find-bar").is_some());
        assert_eq!(rt.state.find.matches.len(), 0);
    }
}
