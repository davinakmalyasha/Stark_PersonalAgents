//! `session_view::TimelineHost` implementations for Stark's app states.
//!
//! The canonical OpenCode timeline (`session-view`, byte-identical from the
//! pinned submodule) renders through this trait. Stark's only job is to
//! hand it state accessors (`ViewState` delegation), the bridged canonical
//! transcript per chat (`transcript_bridge`), and Stark actions (open a
//! subagent drill, switch chats, open links) through the canonical hooks.
//! Everything the timeline draws — row projection, labels, cards, motion —
//! is upstream code. See `docs/ui-parity-ledger.md`.

use std::hash::{Hash, Hasher};

use rune::{Tx, Waker};
use session_view::TimelineHost as SvTimelineHost;

use crate::rune_canvas::CanvasState;
use crate::rune_transcript::{open_subagent, RuneTranscriptState};
use crate::shell::ShellState;
use crate::transcript_bridge;

fn frame_clock_secs() -> f64 {
    crate::rune_transcript::frame_millis() as f64 / 1000.0
}

fn wall_now_ms() -> i64 {
    crate::clock::now_millis() as i64
}

fn source_id_for(thread: &RuneTranscriptState) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    thread.api_host.hash(&mut hasher);
    thread.api_port.hash(&mut hasher);
    thread.chat_id.hash(&mut hasher);
    hasher.finish()
}

fn open_link_shared(url: &str, _tx: &mut Tx) {
    let _ = _tx.open_url(url);
}

fn subagent_waiting_in(thread: &RuneTranscriptState) -> bool {
    !thread.ask.batches.is_empty()
}

/// Canonical waiting state for one thread: a pending question batch reads
/// as Answer (Desktop's form pending); permission asks ride Stark's ask
/// panel too, so they surface here until the canonical dock lands (A7).
fn session_waiting_in(thread: &RuneTranscriptState) -> Option<session_view::working::Waiting> {
    (!thread.ask.batches.is_empty()).then_some(session_view::working::Waiting::Answer)
}

/// Subagents alone keeping the session live, once its own run is over
/// (Desktop's `subagents_awaited`).
fn subagents_awaited_in(thread: &RuneTranscriptState) -> usize {
    if thread.live {
        return 0;
    }
    thread
        .child_runs
        .values()
        .filter(|(running, _)| *running)
        .count()
}

/// Child-truth run state for a subagent call card: Stark polls child runs
/// (`child_runs`: running flag + backend status), so a background child
/// still running after its call completed reads Running, not Done.
fn subagent_run_in(
    thread: &RuneTranscriptState,
    child: Option<&str>,
    status: &opencode_kit::model::ToolStatus,
) -> session_view::subagent_card::Run {
    let Some(child_id) = child else {
        return session_view::subagent_card::Run::from_status(status);
    };
    let Some((running, status_text)) = thread.child_runs.get(child_id) else {
        return session_view::subagent_card::Run::from_status(status);
    };
    let state = if *running {
        session_view::subagent_card::State::Running
    } else {
        match status_text.as_str() {
            "failed" | "error" => session_view::subagent_card::State::Failed,
            "stopped" | "cancelled" | "canceled" | "interrupted" => {
                session_view::subagent_card::State::Stopped
            }
            _ => session_view::subagent_card::State::Done,
        }
    };
    session_view::subagent_card::Run {
        state,
        steps: Vec::new(),
        taken: 0,
        ms: None,
        result: None,
        error: None,
    }
}

/// Canonical transcript lookup for one thread (shared by all hosts).
fn with_thread_transcript<R>(
    thread: &RuneTranscriptState,
    session: &str,
    f: impl FnOnce(&opencode_kit::model::Transcript) -> R,
) -> Option<R> {
    if session != thread.chat_id.as_str() {
        return None;
    }
    let transcript = transcript_bridge::canonical_transcript(thread);
    Some(f(&transcript))
}

fn find_key(
    threads: &std::collections::HashMap<String, RuneTranscriptState>,
    session: &str,
) -> Option<String> {
    threads
        .iter()
        .find(|(_, thread)| thread.chat_id == session)
        .map(|(key, _)| key.clone())
}

fn thread_by_chat_id<'a>(
    threads: &'a std::collections::HashMap<String, RuneTranscriptState>,
    session: &str,
) -> Option<&'a RuneTranscriptState> {
    find_key(threads, session).and_then(|key| threads.get(&key))
}

fn thread_mut_by_chat_id<'a>(
    threads: &'a mut std::collections::HashMap<String, RuneTranscriptState>,
    session: &str,
) -> Option<&'a mut RuneTranscriptState> {
    let key = find_key(threads, session)?;
    threads.get_mut(&key)
}

/// Stark's run-artifacts panel (file summary, Review, Undo) rendered through
/// the canonical per-turn footer hook — the sanctioned host extension point
/// upstream plugins use for `session.message.footer` slots.
fn artifacts_footer<S>(
    host: &S,
    p: &session_view::palette::Pal,
    which: crate::rune_transcript::Thread,
    thread: &RuneTranscriptState,
    message_id: &str,
) -> Vec<rune::El>
where
    S: crate::rune_transcript::TranscriptHost + 'static,
{
    let Some((index, row)) = thread
        .rows
        .iter()
        .enumerate()
        .find(|(_, r)| r.key == message_id)
    else {
        return Vec::new();
    };
    let mut footer: Vec<rune::El> = Vec::new();
    let artifacts = row
        .accum
        .as_ref()
        .and_then(|acc| acc.artifacts.as_ref())
        .and_then(crate::chats::RunArtifacts::from_json)
        .or_else(|| row.artifacts.clone());
    if let Some(art) = artifacts.filter(|art| !art.is_empty()) {
        footer.push(crate::rune_transcript::artifact_panel::<S>(
            host, which, &row.key, &art,
        ));
    }
    // Error rows keep Stark's one-tap retry (replay the last prompt)
    // through the same footer hook — canonical error cards have no retry.
    if row.role == "error" {
        if let Some(prompt) = thread.rows[..index]
            .iter()
            .rev()
            .find(|r| r.role == "user")
            .map(|r| {
                let text = if !r.body.trim().is_empty() {
                    r.body.clone()
                } else {
                    r.raw_body.clone()
                };
                text
            })
            .filter(|text| !text.trim().is_empty())
        {
            let retry_key = row.key.clone();
            footer.push(
                rune::row()
                    .key(format!("{retry_key}-retry"))
                    .role("button")
                    .focusable(true)
                    .label("Retry")
                    .items_center()
                    .gap(6.0)
                    .px(12.0)
                    .py(6.0)
                    .radius(999.0)
                    .fill(p.layer1)
                    .hover(p.hover)
                    .press(p.pressed)
                    .on_press(move |s: &mut S, _tx: &mut Tx| {
                        crate::rune_transcript::stage_send_prompt(
                            s.thread_mut(which),
                            prompt.clone(),
                        );
                    })
                    .child(
                        rune::text("Retry")
                            .font(rune::TextStyle::new(11.5, 600.0))
                            .color(p.text),
                    ),
            );
        }
    }
    footer
}

fn artifacts_version(thread: &RuneTranscriptState) -> u64 {
    let mut version = thread.rows.len() as u64;
    for row in &thread.rows {
        if let Some(art) = &row.artifacts {
            version = version.wrapping_add(art.run_id.len() as u64);
            version = version.wrapping_add(art.files.len() as u64);
        }
        if thread.expanded_artifacts.contains(&row.key) {
            version = version.wrapping_add(1_000_003);
        }
        if let Some(undo) = thread.artifact_undo.get(&row.key) {
            version = version.wrapping_add(match undo {
                crate::rune_transcript::ArtifactUndo::Working => 2_000_003,
                crate::rune_transcript::ArtifactUndo::Undone => 3_000_003,
                crate::rune_transcript::ArtifactUndo::Conflict => 4_000_003,
                crate::rune_transcript::ArtifactUndo::Failed => 5_000_003,
            });
        }
    }
    if thread.artifact_review.is_some() {
        version = version.wrapping_add(7_000_003);
    }
    version
}

fn label_for(title: &str, agent: &str) -> String {
    if !title.trim().is_empty() {
        title.to_string()
    } else if !agent.trim().is_empty() {
        agent.to_string()
    } else {
        "Subagent".to_string()
    }
}

// ---------------------------------------------------------------------------
// Standalone transcript state (headless scenes + transcript window)
// ---------------------------------------------------------------------------

impl SvTimelineHost for RuneTranscriptState {
    fn knobs(&self) -> &rune_knobs::Knobs {
        &self.canonical_knobs
    }
    fn clock(&self) -> f64 {
        frame_clock_secs()
    }
    fn now_ms(&self) -> i64 {
        wall_now_ms()
    }
    fn active_session_id(&self) -> Option<&str> {
        Some(self.chat_id.as_str())
    }
    fn content_width(&self) -> f32 {
        let w = self.scroll_place.viewport.get()[2];
        if w > 200.0 {
            w
        } else {
            696.0
        }
    }
    fn with_transcript<R>(
        &self,
        session: &str,
        f: impl FnOnce(&opencode_kit::model::Transcript) -> R,
    ) -> Option<R> {
        if session == self.chat_id.as_str() {
            return with_thread_transcript(self, session, f);
        }
        self.drill_canonical(session)
            .map(|(transcript, _)| f(&transcript))
    }
    fn transcript_version(&self, session: &str) -> Option<u64> {
        if session == self.chat_id.as_str() {
            Some(transcript_bridge::fingerprint(self))
        } else {
            self.drill_canonical(session).map(|(_, fp)| fp)
        }
    }
    fn transcript_source_id(&self) -> u64 {
        source_id_for(self)
    }
    fn is_session_live(&self, session: &str) -> bool {
        session == self.chat_id.as_str() && self.live
    }
    fn is_session_stopped(&self, session: &str) -> bool {
        session == self.chat_id.as_str() && self.aborting
    }
    fn session_title(&self, session: &str) -> Option<String> {
        (session == self.chat_id.as_str() && !self.title.trim().is_empty())
            .then(|| self.title.clone())
    }
    fn can_open_subagent(&self) -> bool {
        true
    }
    fn open_subagent(
        &mut self,
        _parent: &str,
        child: &str,
        title: &str,
        agent: &str,
        _tx: &mut Tx,
    ) {
        let label = label_for(title, agent);
        open_subagent(self, child, &label, None);
    }
    fn subagent_waiting(&self, child: &str) -> bool {
        child == self.chat_id.as_str() && subagent_waiting_in(self)
    }
    fn user_menu(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        id: &str,
        body: &str,
        pending: bool,
    ) -> Option<rune::El> {
        if session != self.chat_id.as_str() {
            return session_view::timeline::default_user_menu(self, p, id, body);
        }
        user_menu_impl(
            self,
            p,
            UserMenuRequest {
                session,
                id,
                body,
                pending,
                latest: latest_user_is(self, id),
                fork_enabled: fork_enabled_in(self),
            },
            MenuActions {
                fork: |s: &mut RuneTranscriptState, _sid, mid| {
                    crate::session_history::start_fork(s, mid.to_string());
                },
                rewind: |s: &mut RuneTranscriptState, _sid, mid| {
                    rewind_thread(s, mid);
                },
            },
        )
    }
    fn user_menu_open_on(&self, id: &str) -> bool {
        self.popup.open_at(&format!("user-menu-{id}"))
    }
    fn session_waiting(&self, session: &str) -> Option<session_view::working::Waiting> {
        if session == self.chat_id.as_str() {
            session_waiting_in(self)
        } else {
            None
        }
    }
    fn can_switch_model(&self) -> bool {
        true
    }
    fn switch_model(&mut self, _tx: &mut Tx) {
        self.model_open = true;
    }
    fn focus_composer(&mut self, tx: &mut Tx) {
        self.edit.focused = true;
        tx.focus("composer-input", tx.by_keys());
    }
    fn model_name(&self, model: &opencode_kit::model::ModelRef) -> String {
        self.models
            .iter()
            .find(|m| m.id == model.id && !m.name.trim().is_empty())
            .map(|m| m.name.clone())
            .unwrap_or_else(|| model.display())
    }
    fn tool_row_action(
        &self,
        p: &session_view::palette::Pal,
        _session: &str,
        call: &session_view::tools::Call<'_>,
    ) -> Option<rune::El> {
        tool_row_action_for::<RuneTranscriptState>(p, call, None)
    }
    fn code_links(
        &self,
        _session: &str,
        _body: &str,
        _live: bool,
    ) -> Option<std::rc::Rc<std::collections::HashMap<String, Option<String>>>> {
        None // standalone host has no session directory to resolve against
    }
    fn full_codemode(&self, session: &str) -> bool {
        (session == self.chat_id.as_str())
            .then_some(self.full_codemode)
            .flatten()
            .unwrap_or(false)
    }
    fn shell_output(&self, shell: &str) -> Option<&str> {
        self.shell_follow.get(shell).map(|f| f.output.as_str())
    }
    fn shell_output_version(&self) -> u64 {
        self.shell_follow.values().map(|f| f.cursor).sum()
    }
    fn shell_running(&self, shell: &str) -> bool {
        self.shell_follow.get(shell).is_some_and(|f| f.running)
    }
    fn shell_job_running(&self, job: &str) -> bool {
        self.shell_running(job)
    }
    fn subagents_awaited(&self, session: &str) -> usize {
        if session == self.chat_id.as_str() {
            subagents_awaited_in(self)
        } else {
            0
        }
    }
    fn subagent_run(
        &self,
        _parent: &str,
        _call: &str,
        child: Option<&str>,
        status: &opencode_kit::model::ToolStatus,
    ) -> session_view::subagent_card::Run {
        subagent_run_in(self, child, status)
    }
    fn open_link(&mut self, url: &str, tx: &mut Tx) {
        open_link_shared(url, tx);
    }
    fn message_footer(
        &self,
        p: &session_view::palette::Pal,
        info: &session_view::timeline::MessageFooterInfo<'_>,
    ) -> Vec<rune::El> {
        artifacts_footer::<RuneTranscriptState>(
            self,
            p,
            crate::rune_transcript::Thread::Main,
            self,
            info.message_id,
        )
    }
    fn message_footer_version(&self) -> u64 {
        artifacts_version(self)
    }
    fn inbox_for(&self, session: &str) -> Option<&opencode_kit::model::Inbox> {
        (session == self.chat_id.as_str())
            .then_some(self.canonical_inbox.as_ref())
            .flatten()
    }
    session_view::delegate_view_state!(canonical_view);
}

// ---------------------------------------------------------------------------
// Shell state (the real app window: home thread + canvas card threads)
// ---------------------------------------------------------------------------

impl SvTimelineHost for ShellState {
    fn knobs(&self) -> &rune_knobs::Knobs {
        &self.canonical_knobs
    }
    fn clock(&self) -> f64 {
        frame_clock_secs()
    }
    fn now_ms(&self) -> i64 {
        wall_now_ms()
    }
    fn active_session_id(&self) -> Option<&str> {
        if let Some(thread) = self.canvas.sheet_thread() {
            return Some(thread.chat_id.as_str());
        }
        Some(self.transcript.chat_id.as_str())
    }
    fn content_width(&self) -> f32 {
        let thread = self.canvas.sheet_thread().unwrap_or(&self.transcript);
        let w = thread.scroll_place.viewport.get()[2];
        if w > 200.0 {
            w
        } else {
            696.0
        }
    }
    fn with_transcript<R>(
        &self,
        session: &str,
        f: impl FnOnce(&opencode_kit::model::Transcript) -> R,
    ) -> Option<R> {
        if let Some(thread) = self.shell_thread(session) {
            return with_thread_transcript(thread, session, f);
        }
        self.shell_drill_canonical(session)
            .map(|(transcript, _)| f(&transcript))
    }
    fn transcript_version(&self, session: &str) -> Option<u64> {
        if let Some(thread) = self.shell_thread(session) {
            return Some(transcript_bridge::fingerprint(thread));
        }
        self.shell_drill_canonical(session).map(|(_, fp)| fp)
    }
    fn transcript_source_id(&self) -> u64 {
        source_id_for(&self.transcript)
    }
    fn is_session_live(&self, session: &str) -> bool {
        self.shell_thread(session).is_some_and(|t| t.live)
    }
    fn is_session_stopped(&self, session: &str) -> bool {
        self.shell_thread(session).is_some_and(|t| t.aborting)
    }
    fn session_title(&self, session: &str) -> Option<String> {
        self.shell_thread(session)
            .and_then(|t| (!t.title.trim().is_empty()).then(|| t.title.clone()))
    }
    fn can_open_subagent(&self) -> bool {
        true
    }
    fn open_subagent(&mut self, parent: &str, child: &str, title: &str, agent: &str, _tx: &mut Tx) {
        let label = label_for(title, agent);
        if let Some(thread) = thread_mut_by_chat_id(&mut self.canvas.sessions.threads, parent) {
            open_subagent(thread, child, &label, None);
        } else if parent == self.transcript.chat_id.as_str() {
            open_subagent(&mut self.transcript, child, &label, None);
        }
    }
    fn can_open_session(&self) -> bool {
        true
    }
    fn open_session(&mut self, id: &str, tx: &mut Tx) {
        if let Some(key) = find_key(&self.canvas.sessions.threads, id) {
            self.canvas.sessions.sheet = Some(key);
            self.canvas.active_id = id.to_string();
            tx.instant();
        }
    }
    fn subagent_waiting(&self, child: &str) -> bool {
        self.shell_thread(child).is_some_and(subagent_waiting_in)
    }
    fn user_menu(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        id: &str,
        body: &str,
        pending: bool,
    ) -> Option<rune::El> {
        let Some(thread) = self.shell_thread(session) else {
            return session_view::timeline::default_user_menu(self, p, id, body);
        };
        user_menu_impl(
            self,
            p,
            UserMenuRequest {
                session,
                id,
                body,
                pending,
                latest: latest_user_is(thread, id),
                fork_enabled: fork_enabled_in(thread),
            },
            MenuActions {
                fork: |s: &mut ShellState, sid, mid| {
                    if let Some(t) = s.shell_thread_mut(sid) {
                        crate::session_history::start_fork(t, mid.to_string());
                    }
                },
                rewind: |s: &mut ShellState, sid, mid| {
                    if let Some(t) = s.shell_thread_mut(sid) {
                        rewind_thread(t, mid);
                    }
                },
            },
        )
    }
    fn user_menu_open_on(&self, id: &str) -> bool {
        self.popup.open_at(&format!("user-menu-{id}"))
    }
    fn session_waiting(&self, session: &str) -> Option<session_view::working::Waiting> {
        self.shell_thread(session).and_then(session_waiting_in)
    }
    fn subagents_awaited(&self, session: &str) -> usize {
        self.shell_thread(session)
            .map(subagents_awaited_in)
            .unwrap_or(0)
    }
    fn subagent_run(
        &self,
        parent: &str,
        _call: &str,
        child: Option<&str>,
        status: &opencode_kit::model::ToolStatus,
    ) -> session_view::subagent_card::Run {
        match self.shell_thread(parent) {
            Some(thread) => subagent_run_in(thread, child, status),
            None => session_view::subagent_card::Run::from_status(status),
        }
    }
    fn session_directory(&self, session: &str) -> Option<&str> {
        let thread = self.shell_thread(session)?;
        self.chats
            .snapshot
            .workspaces
            .iter()
            .find(|w| w.id == thread.workspace_id)
            .or_else(|| {
                self.canvas
                    .workspaces
                    .iter()
                    .find(|w| w.id == thread.workspace_id)
            })
            .map(|w| w.path.as_str())
    }
    fn can_switch_model(&self) -> bool {
        // Error-card Switch-model hides while a drill drives the child.
        self.canvas
            .sheet_thread()
            .map(|t| t.active_subagent.is_none())
            .unwrap_or(true)
    }
    fn switch_model(&mut self, _tx: &mut Tx) {
        let thread = self
            .canvas
            .sheet_thread_mut()
            .unwrap_or(&mut self.transcript);
        thread.model_open = true;
    }
    fn focus_composer(&mut self, tx: &mut Tx) {
        let thread = self
            .canvas
            .sheet_thread_mut()
            .unwrap_or(&mut self.transcript);
        thread.edit.focused = true;
        tx.focus("composer-input", tx.by_keys());
    }
    fn model_name(&self, model: &opencode_kit::model::ModelRef) -> String {
        let thread = self.canvas.sheet_thread().unwrap_or(&self.transcript);
        thread
            .models
            .iter()
            .find(|m| m.id == model.id && !m.name.trim().is_empty())
            .map(|m| m.name.clone())
            .unwrap_or_else(|| model.display())
    }
    fn tool_row_action(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        call: &session_view::tools::Call<'_>,
    ) -> Option<rune::El> {
        tool_row_action_for::<ShellState>(p, call, self.session_directory(session))
    }
    fn code_links(
        &self,
        session: &str,
        body: &str,
        live: bool,
    ) -> Option<std::rc::Rc<std::collections::HashMap<String, Option<String>>>> {
        code_links_for(self.session_directory(session), body, live)
    }
    fn find_row_version(&self, row_key: &str) -> u64 {
        if !self.find.open {
            return 0;
        }
        let Some(id) = row_key.strip_prefix("u-") else {
            return 0;
        };
        let hits = self.find.matches.iter().filter(|m| m.key == id).count();
        if hits == 0 {
            return 0;
        }
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in self.find.matches_query.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h = h.wrapping_add(hits as u64 * 131);
        if let Some(active) = self.find.matches.get(
            self.find
                .active
                .min(self.find.matches.len().saturating_sub(1)),
        ) {
            if active.key == id {
                h = h.wrapping_add(999_983);
            }
        }
        h
    }
    fn find_text_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<rune::TextHighlight> {
        if !self.find.open {
            return Vec::new();
        }
        let Some(id) = row_key.strip_prefix("u-") else {
            return Vec::new();
        };
        let query = self.find.query.text.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let thread = self.canvas.sheet_thread().unwrap_or(&self.transcript);
        let Some(row) = thread.rows.iter().find(|r| r.key == id) else {
            return Vec::new();
        };
        let active = (!self.find.matches.is_empty()).then(|| {
            self.find
                .matches
                .get(self.find.active.min(self.find.matches.len() - 1))
        });
        let lower = row.body.to_lowercase();
        lower
            .match_indices(query.as_str())
            .enumerate()
            .map(|(i, (at, _))| {
                let is_active =
                    active.is_some_and(|m| m.is_some_and(|m| m.key == id && m.occurrence == i));
                opencode_ui::style::text_mark(p, at..at + query.len(), i, is_active)
            })
            .collect()
    }
    fn for_each_tracked_session(&self, mut f: impl FnMut(&str)) {
        f(&self.transcript.chat_id);
        for thread in self.canvas.sessions.threads.values() {
            if thread.chat_id != self.transcript.chat_id {
                f(&thread.chat_id);
            }
        }
    }
    fn full_codemode(&self, session: &str) -> bool {
        self.shell_thread(session)
            .and_then(|thread| thread.full_codemode)
            .unwrap_or(false)
    }
    fn shell_output(&self, shell: &str) -> Option<&str> {
        if let Some(out) = self.transcript.shell_follow.get(shell) {
            return Some(out.output.as_str());
        }
        self.canvas
            .sessions
            .threads
            .values()
            .find_map(|t| t.shell_follow.get(shell))
            .map(|f| f.output.as_str())
    }
    fn shell_output_version(&self) -> u64 {
        self.transcript
            .shell_follow
            .values()
            .map(|f| f.cursor)
            .sum::<u64>()
            + self
                .canvas
                .sessions
                .threads
                .values()
                .flat_map(|t| t.shell_follow.values())
                .map(|f| f.cursor)
                .sum::<u64>()
    }
    fn shell_running(&self, shell: &str) -> bool {
        self.transcript
            .shell_follow
            .get(shell)
            .is_some_and(|f| f.running)
            || self
                .canvas
                .sessions
                .threads
                .values()
                .any(|t| t.shell_follow.get(shell).is_some_and(|f| f.running))
    }
    fn shell_job_running(&self, job: &str) -> bool {
        self.shell_running(job)
    }
    fn open_link(&mut self, url: &str, tx: &mut Tx) {
        open_link_shared(url, tx);
    }
    fn message_footer(
        &self,
        p: &session_view::palette::Pal,
        info: &session_view::timeline::MessageFooterInfo<'_>,
    ) -> Vec<rune::El> {
        match self.shell_thread_and_which(info.session_id) {
            Some((thread, which)) => {
                artifacts_footer::<ShellState>(self, p, which, thread, info.message_id)
            }
            None => Vec::new(),
        }
    }
    fn message_footer_version(&self) -> u64 {
        let mut version = artifacts_version(&self.transcript);
        if let Some(thread) = self.canvas.sheet_thread() {
            version = version.wrapping_add(artifacts_version(thread));
        }
        version
    }
    fn inbox_for(&self, session: &str) -> Option<&opencode_kit::model::Inbox> {
        self.shell_thread(session)
            .and_then(|thread| thread.canonical_inbox.as_ref())
    }
    fn reply_media_sources(
        &self,
        session: &str,
        files: &[(&str, Option<&str>)],
        lookup: bool,
    ) -> Vec<Option<String>> {
        reply_media_sources_for(self.session_directory(session), files, lookup)
    }
    fn reply_media_version(&self, session: &str) -> u64 {
        reply_media_version_for(self.session_directory(session))
    }
    fn load_reply_media(
        &mut self,
        _kind: session_view::media::ClipKind,
        _key: &session_view::media::ClipKey,
        _token: u64,
        path: &str,
        folder: Option<&str>,
        _lookup: bool,
        _tx: &mut Tx,
    ) -> session_view::media::ReplyMediaLoad {
        let directory = self
            .active_session_id()
            .and_then(|session| self.session_directory(session));
        match resolve_reply_media(directory, path, folder) {
            Some(resolved) => session_view::media::ReplyMediaLoad::Ready(resolved),
            None => session_view::media::ReplyMediaLoad::Failed,
        }
    }
    session_view::delegate_view_state!(canonical_view);
}

impl ShellState {
    fn shell_thread(&self, session: &str) -> Option<&RuneTranscriptState> {
        if session == self.transcript.chat_id.as_str() {
            return Some(&self.transcript);
        }
        thread_by_chat_id(&self.canvas.sessions.threads, session)
    }

    fn shell_thread_mut(&mut self, session: &str) -> Option<&mut RuneTranscriptState> {
        if session == self.transcript.chat_id.as_str() {
            return Some(&mut self.transcript);
        }
        thread_mut_by_chat_id(&mut self.canvas.sessions.threads, session)
    }

    fn shell_drill_canonical(
        &self,
        session: &str,
    ) -> Option<(std::rc::Rc<opencode_kit::model::Transcript>, u64)> {
        if let Some(found) = self.transcript.drill_canonical(session) {
            return Some(found);
        }
        self.canvas
            .sessions
            .threads
            .values()
            .find_map(|thread| thread.drill_canonical(session))
    }

    fn shell_thread_and_which(
        &self,
        session: &str,
    ) -> Option<(&RuneTranscriptState, crate::rune_transcript::Thread)> {
        use crate::rune_transcript::Thread;
        if self
            .canvas
            .sheet_thread()
            .is_some_and(|t| t.chat_id == session)
        {
            return self.canvas.sheet_thread().map(|t| (t, Thread::Open));
        }
        if session == self.transcript.chat_id.as_str() {
            return Some((&self.transcript, Thread::Main));
        }
        let key = find_key(&self.canvas.sessions.threads, session)?;
        let thread = self.canvas.sessions.threads.get(&key)?;
        let which = self
            .canvas
            .sessions
            .order
            .iter()
            .position(|id| id == &key)
            .map_or(Thread::Main, Thread::Card);
        Some((thread, which))
    }
}

// ---------------------------------------------------------------------------
// Standalone canvas state (canvas app window host)
// ---------------------------------------------------------------------------

impl SvTimelineHost for CanvasState {
    fn knobs(&self) -> &rune_knobs::Knobs {
        &self.canonical_knobs
    }
    fn clock(&self) -> f64 {
        frame_clock_secs()
    }
    fn now_ms(&self) -> i64 {
        wall_now_ms()
    }
    fn active_session_id(&self) -> Option<&str> {
        self.sheet_thread().map(|t| t.chat_id.as_str())
    }
    fn content_width(&self) -> f32 {
        match self.sheet_thread() {
            Some(thread) => {
                let w = thread.scroll_place.viewport.get()[2];
                if w > 200.0 {
                    w
                } else {
                    696.0
                }
            }
            None => 696.0,
        }
    }
    fn with_transcript<R>(
        &self,
        session: &str,
        f: impl FnOnce(&opencode_kit::model::Transcript) -> R,
    ) -> Option<R> {
        if let Some(thread) = thread_by_chat_id(&self.sessions.threads, session) {
            return with_thread_transcript(thread, session, f);
        }
        self.sessions
            .threads
            .values()
            .find_map(|thread| thread.drill_canonical(session))
            .map(|(transcript, _)| f(&transcript))
    }
    fn transcript_version(&self, session: &str) -> Option<u64> {
        match thread_by_chat_id(&self.sessions.threads, session) {
            Some(thread) => Some(transcript_bridge::fingerprint(thread)),
            None => self
                .sessions
                .threads
                .values()
                .find_map(|thread| thread.drill_canonical(session))
                .map(|(_, fp)| fp),
        }
    }
    fn transcript_source_id(&self) -> u64 {
        self.sheet_thread().map(source_id_for).unwrap_or(0)
    }
    fn is_session_live(&self, session: &str) -> bool {
        thread_by_chat_id(&self.sessions.threads, session).is_some_and(|t| t.live)
    }
    fn is_session_stopped(&self, session: &str) -> bool {
        thread_by_chat_id(&self.sessions.threads, session).is_some_and(|t| t.aborting)
    }
    fn session_title(&self, session: &str) -> Option<String> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|t| (!t.title.trim().is_empty()).then(|| t.title.clone()))
    }
    fn can_open_subagent(&self) -> bool {
        true
    }
    fn open_subagent(&mut self, parent: &str, child: &str, title: &str, agent: &str, _tx: &mut Tx) {
        let label = label_for(title, agent);
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, parent) {
            open_subagent(thread, child, &label, None);
        }
    }
    fn can_open_session(&self) -> bool {
        true
    }
    fn open_session(&mut self, id: &str, tx: &mut Tx) {
        if let Some(key) = find_key(&self.sessions.threads, id) {
            self.sessions.sheet = Some(key);
            self.active_id = id.to_string();
            tx.instant();
        }
    }
    fn subagent_waiting(&self, child: &str) -> bool {
        thread_by_chat_id(&self.sessions.threads, child).is_some_and(subagent_waiting_in)
    }
    fn user_menu(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        id: &str,
        body: &str,
        pending: bool,
    ) -> Option<rune::El> {
        let Some(thread) = thread_by_chat_id(&self.sessions.threads, session) else {
            return session_view::timeline::default_user_menu(self, p, id, body);
        };
        user_menu_impl(
            self,
            p,
            UserMenuRequest {
                session,
                id,
                body,
                pending,
                latest: latest_user_is(thread, id),
                fork_enabled: fork_enabled_in(thread),
            },
            MenuActions {
                fork: |s: &mut CanvasState, sid, mid| {
                    if let Some(t) = thread_mut_by_chat_id(&mut s.sessions.threads, sid) {
                        crate::session_history::start_fork(t, mid.to_string());
                    }
                },
                rewind: |s: &mut CanvasState, sid, mid| {
                    if let Some(t) = thread_mut_by_chat_id(&mut s.sessions.threads, sid) {
                        rewind_thread(t, mid);
                    }
                },
            },
        )
    }
    fn user_menu_open_on(&self, id: &str) -> bool {
        self.popup.open_at(&format!("user-menu-{id}"))
    }
    fn session_waiting(&self, session: &str) -> Option<session_view::working::Waiting> {
        thread_by_chat_id(&self.sessions.threads, session).and_then(session_waiting_in)
    }
    fn subagents_awaited(&self, session: &str) -> usize {
        thread_by_chat_id(&self.sessions.threads, session)
            .map(subagents_awaited_in)
            .unwrap_or(0)
    }
    fn subagent_run(
        &self,
        parent: &str,
        _call: &str,
        child: Option<&str>,
        status: &opencode_kit::model::ToolStatus,
    ) -> session_view::subagent_card::Run {
        match thread_by_chat_id(&self.sessions.threads, parent) {
            Some(thread) => subagent_run_in(thread, child, status),
            None => session_view::subagent_card::Run::from_status(status),
        }
    }
    fn session_directory(&self, session: &str) -> Option<&str> {
        let thread = thread_by_chat_id(&self.sessions.threads, session)?;
        self.workspaces
            .iter()
            .find(|w| w.id == thread.workspace_id)
            .map(|w| w.path.as_str())
    }
    fn can_switch_model(&self) -> bool {
        self.sheet_thread()
            .map(|t| t.active_subagent.is_none())
            .unwrap_or(true)
    }
    fn switch_model(&mut self, _tx: &mut Tx) {
        if let Some(thread) = self.sheet_thread_mut() {
            thread.model_open = true;
        }
    }
    fn focus_composer(&mut self, tx: &mut Tx) {
        if let Some(thread) = self.sheet_thread_mut() {
            thread.edit.focused = true;
        }
        tx.focus("composer-input", tx.by_keys());
    }
    fn model_name(&self, model: &opencode_kit::model::ModelRef) -> String {
        self.sheet_thread()
            .and_then(|thread| {
                thread
                    .models
                    .iter()
                    .find(|m| m.id == model.id && !m.name.trim().is_empty())
                    .map(|m| m.name.clone())
            })
            .unwrap_or_else(|| model.display())
    }
    fn tool_row_action(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        call: &session_view::tools::Call<'_>,
    ) -> Option<rune::El> {
        tool_row_action_for::<CanvasState>(p, call, self.session_directory(session))
    }
    fn code_links(
        &self,
        session: &str,
        body: &str,
        live: bool,
    ) -> Option<std::rc::Rc<std::collections::HashMap<String, Option<String>>>> {
        code_links_for(self.session_directory(session), body, live)
    }
    fn for_each_tracked_session(&self, mut f: impl FnMut(&str)) {
        for thread in self.sessions.threads.values() {
            f(&thread.chat_id);
        }
    }
    fn full_codemode(&self, session: &str) -> bool {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| thread.full_codemode)
            .unwrap_or(false)
    }
    fn shell_output(&self, shell: &str) -> Option<&str> {
        self.sessions
            .threads
            .values()
            .find_map(|t| t.shell_follow.get(shell))
            .map(|f| f.output.as_str())
    }
    fn shell_output_version(&self) -> u64 {
        self.sessions
            .threads
            .values()
            .flat_map(|t| t.shell_follow.values())
            .map(|f| f.cursor)
            .sum()
    }
    fn shell_running(&self, shell: &str) -> bool {
        self.sessions
            .threads
            .values()
            .any(|t| t.shell_follow.get(shell).is_some_and(|f| f.running))
    }
    fn shell_job_running(&self, job: &str) -> bool {
        self.shell_running(job)
    }
    fn open_link(&mut self, url: &str, tx: &mut Tx) {
        open_link_shared(url, tx);
    }
    fn message_footer(
        &self,
        p: &session_view::palette::Pal,
        info: &session_view::timeline::MessageFooterInfo<'_>,
    ) -> Vec<rune::El> {
        use crate::rune_transcript::Thread;
        let Some(key) = find_key(&self.sessions.threads, info.session_id) else {
            return Vec::new();
        };
        let Some(thread) = self.sessions.threads.get(&key) else {
            return Vec::new();
        };
        let which = self
            .sessions
            .order
            .iter()
            .position(|id| id == &key)
            .map_or(Thread::Main, Thread::Card);
        artifacts_footer::<CanvasState>(self, p, which, thread, info.message_id)
    }
    fn message_footer_version(&self) -> u64 {
        self.sessions
            .threads
            .values()
            .fold(0u64, |acc, t| acc.wrapping_add(artifacts_version(t)))
    }
    fn inbox_for(&self, session: &str) -> Option<&opencode_kit::model::Inbox> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| thread.canonical_inbox.as_ref())
    }
    fn reply_media_sources(
        &self,
        session: &str,
        files: &[(&str, Option<&str>)],
        lookup: bool,
    ) -> Vec<Option<String>> {
        reply_media_sources_for(self.session_directory(session), files, lookup)
    }
    fn reply_media_version(&self, session: &str) -> u64 {
        reply_media_version_for(self.session_directory(session))
    }
    fn load_reply_media(
        &mut self,
        _kind: session_view::media::ClipKind,
        _key: &session_view::media::ClipKey,
        _token: u64,
        path: &str,
        folder: Option<&str>,
        _lookup: bool,
        _tx: &mut Tx,
    ) -> session_view::media::ReplyMediaLoad {
        let directory = self
            .active_session_id()
            .and_then(|session| self.session_directory(session));
        match resolve_reply_media(directory, path, folder) {
            Some(resolved) => session_view::media::ReplyMediaLoad::Ready(resolved),
            None => session_view::media::ReplyMediaLoad::Failed,
        }
    }
    session_view::delegate_view_state!(canonical_view);
}

// ---------------------------------------------------------------------------
// User-message menu (Copy / Fork / Revert), following Desktop's rewind menu
// (`features/history/src/rewind`): corner chevron button opening a drawn
// popup menu whose items run Stark's existing fork/rewind flows.
// ---------------------------------------------------------------------------

/// The hover button beside a file-touching tool row: opens the touched
/// file (Stark's viewer path is the system open via the canonical
/// `open_file` hook; Desktop opens its sidebar Changes/Files instead —
/// ledgered adaptation, same affordance).
#[allow(unreachable_code)] // wasm32 returns None above the native body
fn tool_row_action_for<S>(
    p: &session_view::palette::Pal,
    call: &session_view::tools::Call<'_>,
    directory: Option<&str>,
) -> Option<rune::El>
where
    S: SvTimelineHost + 'static,
{
    if !matches!(call.name, "read" | "write" | "edit" | "patch") {
        return None;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (p, directory);
        return None;
    }
    let summary = call.payload.summary();
    let input = call.payload.input();
    let raw_path = input["filePath"]
        .as_str()
        .or_else(|| input["path"].as_str())
        .map(str::to_string)
        .or_else(|| summary.files().first().map(|f| f.file.to_string()))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let resolved = {
            let path = std::path::Path::new(&raw_path);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::path::Path::new(directory?).join(path)
            }
        };
        if !resolved.exists() {
            return None;
        }
        Some(
            rune::el()
                .key(format!("tool-open-{}", call.id))
                .role("button")
                .label("Open file")
                .size(22.0, 22.0)
                .radius(6.0)
                .center()
                .hover(p.hover)
                .press(p.pressed)
                .group_opacity(0.0, 1.0)
                .on_press(move |s: &mut S, _tx: &mut Tx| {
                    s.open_file(resolved.clone());
                })
                .child(rune::el().size(13.0, 13.0).inert().shape(
                    crate::rune_transcript::activity::tool_icon(
                        crate::tool_labels::IconKind::File,
                        13.0,
                        p.icon_muted,
                    ),
                )),
        )
    }
}

/// Inline-code spans in `body` that resolve to existing files under the
/// session directory, mapped to a differing tooltip (canonical
/// `code_links`: `markInlineCode` hrefs).
fn code_links_for(
    directory: Option<&str>,
    body: &str,
    live: bool,
) -> Option<std::rc::Rc<std::collections::HashMap<String, Option<String>>>> {
    if live {
        return None;
    }
    let directory = directory?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (directory, body);
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut map: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        let mut span = String::new();
        let mut in_span = false;
        for ch in body.chars() {
            if ch == '`' {
                if in_span {
                    let candidate = span.trim();
                    if !candidate.is_empty()
                        && candidate.len() <= 300
                        && !candidate.contains("://")
                        && !candidate.contains('\n')
                        && !map.contains_key(candidate)
                    {
                        let resolved = {
                            let path = std::path::Path::new(candidate);
                            if path.is_absolute() {
                                path.to_path_buf()
                            } else {
                                std::path::Path::new(directory).join(path)
                            }
                        };
                        if resolved.exists() {
                            let tip = resolved
                                .strip_prefix(directory)
                                .ok()
                                .map(|rel| rel.to_string_lossy().into_owned())
                                .filter(|rel| rel != candidate);
                            map.insert(candidate.to_string(), tip);
                        }
                    }
                    span.clear();
                }
                in_span = !in_span;
            } else if in_span {
                span.push(ch);
            }
        }
        (!map.is_empty()).then(|| std::rc::Rc::new(map))
    }
}

/// Resolve one reply-media reference to a verified local path inside the
/// session directory (native only; the browser build has no local files).
fn resolve_reply_media(
    directory: Option<&str>,
    path: &str,
    folder: Option<&str>,
) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (directory, path, folder);
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let raw = std::path::Path::new(path);
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if raw.is_absolute() {
            candidates.push(raw.to_path_buf());
        } else {
            if let Some(folder) = folder {
                let folder_path = std::path::Path::new(folder);
                candidates.push(if folder_path.is_absolute() {
                    folder_path.join(raw)
                } else if let Some(dir) = directory {
                    std::path::Path::new(dir).join(folder_path).join(raw)
                } else {
                    folder_path.join(raw)
                });
            }
            if let Some(dir) = directory {
                candidates.push(std::path::Path::new(dir).join(raw));
            }
            candidates.push(raw.to_path_buf());
        }
        let root = directory
            .map(std::path::Path::new)
            .and_then(|dir| std::fs::canonicalize(dir).ok());
        for candidate in candidates {
            let Ok(resolved) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if let Some(root) = &root {
                if !resolved.starts_with(root) {
                    continue;
                }
            }
            if resolved.is_file() {
                return Some(resolved.to_string_lossy().into_owned());
            }
        }
        None
    }
}

fn reply_media_sources_for(
    directory: Option<&str>,
    files: &[(&str, Option<&str>)],
    _lookup: bool,
) -> Vec<Option<String>> {
    files
        .iter()
        .map(|(path, folder)| resolve_reply_media(directory, path, *folder))
        .collect()
}

fn reply_media_version_for(directory: Option<&str>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    directory.hash(&mut hasher);
    hasher.finish()
}

struct MenuActions<S> {
    fork: fn(&mut S, &str, &str),
    rewind: fn(&mut S, &str, &str),
}

struct UserMenuRequest<'a> {
    session: &'a str,
    id: &'a str,
    body: &'a str,
    pending: bool,
    latest: bool,
    fork_enabled: bool,
}

fn user_menu_impl<S>(
    host: &S,
    p: &session_view::palette::Pal,
    req: UserMenuRequest<'_>,
    actions: MenuActions<S>,
) -> Option<rune::El>
where
    S: opencode_ui::popup::PopupHost + 'static,
{
    let UserMenuRequest {
        session,
        id,
        body,
        pending,
        latest,
        fork_enabled,
    } = req;
    use opencode_ui::popup::MenuButton as _;
    let key = format!("user-menu-{id}");
    let open = host.popup().open_at(&key);
    let glyph_color = if open { p.icon } else { p.icon_muted };
    let button = session_view::timeline::user_menu_button(
        p,
        key.clone(),
        opencode_i18n::t!("ui.message.moreActions"),
        open,
    )
    .expanded(open)
    .child(rune::el().size(16.0, 16.0).inert().shape(
        crate::rune_transcript::activity::chevron(16.0, true, glyph_color),
    ));
    let (sid, mid, body_owned) = (session.to_string(), id.to_string(), body.to_string());
    let fork = actions.fork;
    let rewind = actions.rewind;
    Some(
        button.menu_button(key.clone(), move |s: &mut S, tx: &mut Tx| {
            if s.popup().open_at(&key) {
                opencode_ui::popup::dismiss(s, tx);
                return;
            }
            let mut menu =
                opencode_ui::popup::Menu::new(opencode_i18n::t!("ui.message.moreActions"))
                    .above()
                    .align(opencode_ui::popup::Align::End)
                    .min_width(160.0);
            menu = menu.item(
                opencode_ui::popup::Item::new("copy", opencode_i18n::t!("ui.message.copyMessage"))
                    .enabled(!body_owned.trim().is_empty()),
            );
            if !pending {
                menu = menu.item(
                    opencode_ui::popup::Item::new(
                        "fork",
                        opencode_i18n::t!("ui.message.forkMessage"),
                    )
                    .enabled(fork_enabled),
                );
                let revert = if latest {
                    opencode_ui::popup::Item::new(
                        "revert",
                        opencode_i18n::t!("ui.message.undoMessage"),
                    )
                } else {
                    opencode_ui::popup::Item::new(
                        "revert",
                        opencode_i18n::t!("ui.message.revertMessage"),
                    )
                };
                menu = menu.separator().item(revert);
            }
            let (sid, mid, body_owned) = (sid.clone(), mid.clone(), body_owned.clone());
            opencode_ui::popup::open(
                s,
                menu,
                key.clone(),
                tx,
                move |s: &mut S, picked: Option<&str>, tx: &mut Tx| match picked {
                    Some("copy") => {
                        tx.copy(body_owned.clone());
                    }
                    Some("fork") => fork(s, &sid, &mid),
                    Some("revert") => rewind(s, &sid, &mid),
                    _ => {}
                },
            );
        }),
    )
}

fn latest_user_is(thread: &RuneTranscriptState, id: &str) -> bool {
    thread
        .rows
        .iter()
        .rev()
        .find(|r| r.role == "user")
        .is_some_and(|r| r.key == id)
}

fn fork_enabled_in(thread: &RuneTranscriptState) -> bool {
    thread.chat_ready && thread.fork_inbox.is_none() && thread.fork_busy.is_none()
}

fn rewind_thread(thread: &mut RuneTranscriptState, mid: &str) {
    let attachments = thread
        .rows
        .iter()
        .find(|r| r.key == mid)
        .map(|r| r.attachments.clone())
        .unwrap_or_default();
    crate::rune_transcript::rewind_row(thread, mid, attachments);
}

impl opencode_ui::popup::PopupHost for RuneTranscriptState {
    fn popup(&self) -> &opencode_ui::popup::Popup<Self> {
        &self.popup
    }
    fn popup_mut(&mut self) -> &mut opencode_ui::popup::Popup<Self> {
        &mut self.popup
    }
    fn knobs(&self) -> &rune_knobs::Knobs {
        &self.canonical_knobs
    }
    fn clock(&self) -> f64 {
        frame_clock_secs()
    }
}

impl opencode_ui::popup::PopupHost for ShellState {
    fn popup(&self) -> &opencode_ui::popup::Popup<Self> {
        &self.popup
    }
    fn popup_mut(&mut self) -> &mut opencode_ui::popup::Popup<Self> {
        &mut self.popup
    }
    fn knobs(&self) -> &rune_knobs::Knobs {
        &self.canonical_knobs
    }
    fn clock(&self) -> f64 {
        frame_clock_secs()
    }
}

impl opencode_ui::popup::PopupHost for CanvasState {
    fn popup(&self) -> &opencode_ui::popup::Popup<Self> {
        &self.popup
    }
    fn popup_mut(&mut self) -> &mut opencode_ui::popup::Popup<Self> {
        &mut self.popup
    }
    fn knobs(&self) -> &rune_knobs::Knobs {
        &self.canonical_knobs
    }
    fn clock(&self) -> f64 {
        frame_clock_secs()
    }
}

// ---------------------------------------------------------------------------
// Wiring helpers (AppSpec setup + per-frame poll)
// ---------------------------------------------------------------------------

/// `AppSpec::setup` for the shell: image cache (existing) + canonical
/// timeline media/math wakers.
pub fn setup_shell(s: &mut ShellState, waker: Waker) {
    crate::image_cache::install(waker.clone());
    s.canonical_view.setup(waker, rune::is_headless());
}

/// `AppSpec::setup` for the standalone transcript state.
pub fn setup_transcript(s: &mut RuneTranscriptState, waker: Waker) {
    crate::image_cache::install(waker.clone());
    s.canonical_view.setup(waker, rune::is_headless());
}

/// `AppSpec::setup` for the standalone canvas state.
pub fn setup_canvas(s: &mut CanvasState, waker: Waker) {
    crate::image_cache::install(waker.clone());
    s.canonical_view.setup(waker, rune::is_headless());
}

/// Advance canonical timeline animations/timers for one shell frame.
pub fn poll_shell(s: &mut ShellState, now: f64, tx: &mut Tx) -> bool {
    opencode_ui::popup::poll(s, tx) | session_view::poll(s, now, tx)
}

/// Advance canonical timeline animations/timers for one canvas frame.
pub fn poll_canvas(s: &mut CanvasState, now: f64, tx: &mut Tx) -> bool {
    if let Some(thread) = s.sheet_thread_mut() {
        crate::rune_transcript::sync_canonical_inbox(thread);
        crate::permission_prompt::poll_permission_ask(thread, now, tx);
    }
    opencode_ui::popup::poll(s, tx) | session_view::poll(s, now, tx)
}

/// Advance canonical timeline animations/timers for one transcript frame.
pub fn poll_transcript(s: &mut RuneTranscriptState, now: f64, tx: &mut Tx) -> bool {
    crate::rune_transcript::sync_canonical_inbox(s);
    crate::permission_prompt::poll_permission_ask(s, now, tx);
    opencode_ui::popup::poll(s, tx) | session_view::poll(s, now, tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_reply_media_verifies_inside_session_dir() {
        #[cfg(target_arch = "wasm32")]
        {
            assert!(resolve_reply_media(None, "x.png", None).is_none());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let dir = std::env::temp_dir()
                .join(format!("stark-reply-media-{}", crate::clock::now_millis()));
            std::fs::create_dir_all(dir.join("shots")).expect("temp dir");
            let inside = dir.join("shots").join("a.png");
            std::fs::write(&inside, b"png").expect("write fixture");
            let dir_str = dir.to_string_lossy().into_owned();
            // Relative to session dir, and via a folder hint.
            assert!(resolve_reply_media(Some(&dir_str), "shots/a.png", None).is_some());
            assert!(
                resolve_reply_media(Some(&dir_str), "a.png", Some("shots")).is_some(),
                "folder hint resolves inside the session dir"
            );
            // Missing files and escapes outside the session dir refuse.
            assert!(resolve_reply_media(Some(&dir_str), "shots/missing.png", None).is_none());
            assert!(resolve_reply_media(Some(&dir_str), "../escape.png", None).is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
