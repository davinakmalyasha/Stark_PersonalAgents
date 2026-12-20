//! `session_view::TimelineHost` implementations for Stark's app states.
//!
//! The canonical OpenCode timeline (`session-view`, byte-identical from the
//! pinned submodule) renders through this trait. Stark's only job is to
//! hand it state accessors (`ViewState` delegation), the bridged canonical
//! transcript per chat (`transcript_bridge`), and Stark actions (open a
//! subagent drill, switch chats, open links) through the canonical hooks.
//! Everything the timeline draws — row projection, labels, cards, motion —
//! is upstream code in the pinned submodule.

use std::hash::{Hash, Hasher};

use rune::{Tx, Waker};
use session_view::TimelineHost as SvTimelineHost;

use crate::rune_canvas::CanvasState;
use crate::rune_transcript::TranscriptHost as _;
use crate::rune_transcript::{open_subagent, RuneTranscriptState};
use crate::shell::ShellState;
use crate::transcript_bridge;

fn frame_clock_secs() -> f64 {
    crate::rune_transcript::frame_millis() as f64 / 1000.0
}

fn wall_now_ms() -> i64 {
    crate::clock::now_millis() as i64
}

/// Canonical timeline column width for a `timelineWidth` pref value,
/// clamped by the measured viewport on narrow windows (upstream
/// `settings.timeline_width.width().content()` + narrow clamp).
fn timeline_content_width(name: &str, measured: f32) -> f32 {
    let want = match name {
        "focused" => opencode_ui::style::Width::Focused,
        "wide" => opencode_ui::style::Width::Wide,
        _ => opencode_ui::style::Width::Comfortable,
    }
    .content();
    if measured > 200.0 {
        measured.min(want)
    } else {
        want
    }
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

/// Canonical waiting state for one thread: a pending permission reads as
/// Approval, a pending question batch as Answer (Desktop's pending kinds).
fn session_waiting_in(thread: &RuneTranscriptState) -> Option<session_view::working::Waiting> {
    if !thread.permission_pending.is_empty() {
        return Some(session_view::working::Waiting::Approval);
    }
    (!thread.ask.batches.is_empty()).then_some(session_view::working::Waiting::Answer)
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
        live_time: None,
        live_time_id: 0,
        result: None,
        error: None,
    }
}

/// "Forked from …" timeline data for a forked session's `SessionInfo`.
fn session_fork_for(
    info: &opencode_kit::model::SessionInfo,
    session: &str,
) -> Option<(i64, Option<usize>)> {
    if info.parent.is_some() {
        return None;
    }
    let source = info.fork_source()?;
    (source != session).then_some((info.created, None))
}

fn fork_source_for(
    info: &opencode_kit::model::SessionInfo,
    title_of: impl Fn(&str) -> Option<String>,
) -> Option<session_view::timeline::ForkSource> {
    if info.parent.is_some() {
        return None;
    }
    let id = info.fork_source()?;
    if id == info.id.as_str() {
        return None;
    }
    Some(match title_of(id) {
        Some(title) => session_view::timeline::ForkSource::Known {
            id: id.to_owned(),
            title,
        },
        None => session_view::timeline::ForkSource::Unloaded { id: id.to_owned() },
    })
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

/// Per-child `ModelRef` lookup over a host's thread maps (populated from canonical session
/// metadata by `poll_child_runs`), backing `TimelineHost::subagent_model_ref`.
fn child_model_ref<'a>(
    threads: impl IntoIterator<Item = &'a RuneTranscriptState>,
    child: &str,
) -> Option<&'a opencode_kit::model::ModelRef> {
    threads
        .into_iter()
        .find_map(|thread| thread.child_models.get(child))
        .filter(|model| !model.id.is_empty())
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
    fn render_tier(&self) -> Option<rune::RenderTier> {
        opencode_ui::style::render_tier()
    }
    fn reduced_motion(&self) -> bool {
        crate::motion::frame_reduced_motion()
    }
    fn smooth_timeline(&self) -> bool {
        self.settings
            .live
            .effective_smooth_timeline(<Self as SvTimelineHost>::is_settled_software(self))
            && !<Self as SvTimelineHost>::reduced_motion(self)
    }
    fn smooth_scroll(&self) -> bool {
        <Self as SvTimelineHost>::smooth_timeline(self)
    }
    fn now_ms(&self) -> i64 {
        wall_now_ms()
    }
    fn active_session_id(&self) -> Option<&str> {
        Some(self.chat_id.as_str())
    }
    fn content_width(&self) -> f32 {
        let w = self.scroll_place.viewport.get()[2];
        timeline_content_width(&self.settings.live.timeline_width, w)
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
    fn turn_diffs(&self) -> bool {
        self.settings.live.show_turn_diffs
    }
    fn sources_enabled(&self) -> bool {
        self.settings.live.sources
    }
    fn session_revert(&self, session: &str) -> Option<&str> {
        (session == self.chat_id.as_str())
            .then_some(self.rewind_staged.as_deref())
            .flatten()
    }
    fn session_fork(&self, session: &str) -> Option<(i64, Option<usize>)> {
        let info = self
            .fork_sessions
            .iter()
            .find(|info| info.id.as_str() == session)?;
        session_fork_for(info, session)
    }
    fn fork_source(&self, session: &str) -> Option<session_view::timeline::ForkSource> {
        let info = self
            .fork_sessions
            .iter()
            .find(|info| info.id.as_str() == session)?;
        fork_source_for(info, |id| {
            if id == self.chat_id.as_str() && !self.title.trim().is_empty() {
                return Some(self.title.clone());
            }
            self.fork_sessions
                .iter()
                .find(|info| info.id.as_str() == id)
                .map(|info| info.title.to_string())
        })
    }
    fn reveal_file(&mut self, path: &std::path::Path) -> bool {
        self.try_open_document_preview(path) || session_view::images::menu::reveal_with_system(path)
    }
    fn turn_diff(&self, session: &str, from: &str) -> session_view::turn_diff::State<'_> {
        if session == self.chat_id.as_str() {
            if let Some(files) = self.turn_diff_cache.get(from) {
                return session_view::turn_diff::State::Ready(files);
            }
        }
        session_view::turn_diff::State::Failed
    }
    fn find_row_version(&self, row_key: &str) -> u64 {
        self.canonical_find.row_version(row_key)
    }
    fn find_text_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<rune::TextHighlight> {
        self.canonical_find.text_highlights(p, row_key)
    }
    fn find_markdown_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<(&[std::ops::Range<usize>], rune_kit::Highlight)> {
        self.canonical_find.markdown_highlights(p, row_key)
    }
    fn find_row_hits(
        &self,
        row_key: &str,
    ) -> Option<(&[Vec<std::ops::Range<usize>>], Option<usize>)> {
        self.canonical_find.row_hits(row_key)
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
    fn subagent_model_ref(&self, child: &str) -> Option<&opencode_kit::model::ModelRef> {
        child_model_ref(std::iter::once(self), child)
    }
    fn user_actions(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        id: &str,
    ) -> Option<rune::El> {
        if session != self.chat_id.as_str() {
            return None;
        }
        user_actions_for(self, p, session, id)
    }
    fn user_actions_version(&self, session: &str, id: &str) -> u64 {
        if session != self.chat_id.as_str() {
            return 0;
        }
        user_actions_version_for(self, session, id)
    }
    fn user_menu_open_on(&self, id: &str) -> bool {
        self.popup.open_at(&format!("user-menu-{id}"))
    }
    fn context_menu(
        &mut self,
        at: session_view::images::menu::MenuAt,
        press: rune::PointerPress,
        tx: &mut Tx,
    ) {
        prompt_context_menu(self, at, press, tx);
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
        tx.focus("prompt", tx.by_keys());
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
    fn changed_file_actions(
        &self,
        p: &session_view::palette::Pal,
        _session: &str,
        file: session_view::ChangedFile,
        row: &str,
    ) -> Option<rune::El> {
        changed_file_actions_for::<RuneTranscriptState>(p, None, file, row)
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
    fn subagent_run(
        &self,
        _parent: &str,
        _call: &str,
        child: Option<&str>,
        status: &opencode_kit::model::ToolStatus,
    ) -> session_view::subagent_card::Run {
        subagent_run_in(self, child, status)
    }
    fn fullscreen_reply_video(
        &mut self,
        name: &str,
        clip: std::rc::Rc<dyn AsRef<rune::Player>>,
        tx: &mut Tx,
    ) {
        crate::video_fullscreen::enter_reply_fullscreen(self, name, clip, tx);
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
// Canonical dock (question / permission faces) — Stark transport adapter.
// Rendering + state machine are upstream `session_view::dock`; Stark
// translates its ask batches / permission list into canonical `Pending`
// values and sends replies over Stark endpoints (see `permission_prompt`,
// `ask`). The reference app's `DockHost` impl
// (`apps/desktop/src/shell/view/composer.rs`) is the model.
// ---------------------------------------------------------------------------

use opencode_kit::model::{Field, FieldKind, FieldOption, Pending};

impl RuneTranscriptState {
    /// The visible ask batch as a canonical question form. Canonical
    /// classic prompts render `description` (falling back to `title`), so
    /// the Stark question text goes in `description` and the optional
    /// detail in `title`; every Stark question is required and offers a
    /// custom answer, matching the old Stark panel's submit guard.
    pub fn ask_pending_form(&self) -> Option<Pending> {
        let batch = self.ask.visible_batch(&self.chat_id)?;
        let fields = batch
            .questions
            .iter()
            .map(|q| Field {
                key: q.id.clone(),
                title: q.detail.clone().unwrap_or_default(),
                description: q.question.clone(),
                kind: if q.multi {
                    FieldKind::Multi
                } else {
                    FieldKind::Text
                },
                options: q
                    .options
                    .iter()
                    .map(|o| FieldOption {
                        value: o.label.clone(),
                        label: o.label.clone(),
                        description: o.description.clone().unwrap_or_default(),
                    })
                    .collect(),
                custom: true,
                required: true,
                min_items: None,
                max_items: None,
            })
            .collect();
        Some(Pending::Form {
            id: batch.batch_id.clone(),
            session: self.chat_id.clone(),
            directory: None,
            title: String::new(),
            fields,
            secret: None,
            kind: Some("question".to_string()),
        })
    }

    /// This thread's canonical pending queue: permission asks (FIFO,
    /// already canonical `Pending`s from the backend list) plus the
    /// visible question batch as a form. `dock::face` picks precedence
    /// (question > permission); `permission::sync` pins the FIFO head.
    pub fn dock_pending_list(&self) -> Vec<Pending> {
        let mut out = self.permission_pending.clone();
        if let Some(form) = self.ask_pending_form() {
            out.push(form);
        }
        out
    }

    /// Stark ask answer body translated from canonical Dock answers
    /// (picks = option values = Stark labels, typed = custom text when
    /// the custom row is on).
    pub fn dock_question_body(&self, id: &str) -> Option<serde_json::Value> {
        let batch = self.ask.visible_batch(&self.chat_id)?;
        if batch.batch_id != id {
            return None;
        }
        let answers: Vec<serde_json::Value> = batch
            .questions
            .iter()
            .map(|q| {
                let k = format!("{id}/{}", q.id);
                let selected = self.dock.picks.get(&k).cloned().unwrap_or_default();
                let custom = if self.dock.custom_on(&k) {
                    self.dock
                        .typed
                        .get(&k)
                        .map(|t| t.text.trim().to_string())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                serde_json::json!({ "id": q.id, "selected": selected, "custom": custom })
            })
            .collect();
        Some(serde_json::json!({ "batch_id": id, "answers": answers }))
    }

    fn dock_thread_submit_form(&mut self, id: &str) {
        if self.ask.submitting {
            return;
        }
        let Some(batch) = self.ask.visible_batch(&self.chat_id).cloned() else {
            return;
        };
        let Some(body) = self.dock_question_body(id) else {
            return;
        };
        crate::ask::submit_prepared(self, &batch, body);
    }
}

impl RuneTranscriptState {
    /// Rebuild the owned bridged transcript `FindHost::transcript` hands
    /// out, when the bridge fingerprint moved since the last build.
    /// Called from polls/`prepare_full_transcript` (both `&mut`); views
    /// only read the owned copy.
    pub fn sync_find_transcript(&mut self) {
        let fp = transcript_bridge::fingerprint(self);
        if self.find_transcript.is_none() || self.find_transcript_fp != fp {
            self.find_transcript = Some((*transcript_bridge::canonical_transcript(self)).clone());
            self.find_transcript_fp = fp;
        }
    }

    fn find_thread_transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        (session == self.chat_id.as_str())
            .then_some(self.find_transcript.as_ref())
            .flatten()
    }

    /// Rebuild synthesized canonical turn-diff files from run artifacts
    /// (keyed by the run's first user message id, the `from` the timeline
    /// projects). Called from polls beside `sync_find_transcript`.
    pub fn sync_turn_diffs(&mut self) {
        let fp = transcript_bridge::fingerprint(self);
        if fp != 0 && self.turn_diff_fp == fp {
            return;
        }
        let mut raw: std::collections::HashMap<String, Vec<serde_json::Value>> =
            std::collections::HashMap::new();
        let mut last_user: Option<String> = None;
        for row in &self.rows {
            if row.role == "user" {
                last_user = Some(row.key.clone());
                continue;
            }
            let Some(artifacts) = &row.artifacts else {
                continue;
            };
            if artifacts.files.is_empty() {
                continue;
            }
            let from = last_user.clone().unwrap_or_else(|| row.key.clone());
            let entry = raw.entry(from).or_default();
            for file in &artifacts.files {
                entry.push(serde_json::json!({
                    "file": file.path,
                    "patch": file.diff,
                    "additions": file.additions,
                    "deletions": file.deletions,
                    "status": match file.status {
                        crate::chats::ArtifactStatus::Added => "added",
                        crate::chats::ArtifactStatus::Modified => "modified",
                        crate::chats::ArtifactStatus::Deleted => "deleted",
                    },
                }));
            }
        }
        let mut cache: std::collections::HashMap<
            String,
            Vec<session_view::turn_diff::TurnDiffFile>,
        > = std::collections::HashMap::new();
        for (from, files) in raw {
            let Ok(bytes) = serde_json::to_vec(&files) else {
                continue;
            };
            if let Ok(parsed) = session_view::turn_diff::TurnDiffFile::parse_json_bytes(&bytes) {
                cache.insert(from, parsed.into_vec());
            }
        }
        self.turn_diff_cache = cache;
        self.turn_diff_fp = fp;
    }
}

impl session_view::composer::ComposerHost for RuneTranscriptState {
    fn composer_edit(&self) -> &rune::TextEdit {
        &self.edit
    }
    fn composer_edit_mut(&mut self) -> &mut rune::TextEdit {
        &mut self.edit
    }
    fn composer_busy(&self) -> bool {
        self.live
    }
    fn composer_send(&mut self, _tx: &mut Tx) {
        if !self.commit_staged_revert(crate::rune_transcript::Thread::Main) {
            crate::rune_transcript::stage_send(self);
        }
    }
    fn composer_on_key(&mut self, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
        crate::rune_transcript::composer_on_key(self, ev, tx)
    }
    fn composer_stop(&mut self, _tx: &mut Tx) {
        crate::rune_transcript::stage_abort(self);
    }
    fn composer_face(&self, p: &session_view::palette::Pal) -> Option<Vec<rune::El>> {
        session_view::dock::face(self, p)
    }
    fn composer_face_bare(&self) -> bool {
        session_view::dock::bare(self)
    }
    fn composer_face_transition(&self) -> rune::Transition {
        session_view::dock::face_transition(self.knobs())
    }
    fn composer_attachments(&self) -> &[opencode_kit::model::Attachment] {
        &self.canonical_attachments
    }
    fn composer_path_attachments(&self) -> &[opencode_kit::client::PathAttachment] {
        &self.canonical_paths
    }
    fn composer_remove_attachment(&mut self, identity: &str) {
        self.remove_canonical_attachment(identity);
    }
    fn composer_remove_path_attachment(&mut self, path: &str) {
        self.draft_attachments.retain(|f| f.path != path);
    }
    fn composer_paste_attachment(&mut self, attachment: opencode_kit::model::Attachment) -> bool {
        self.paste_canonical_attachment(attachment)
    }
    fn composer_paste_files(&mut self, files: &[std::path::PathBuf]) -> bool {
        if files.is_empty() {
            return false;
        }
        crate::rune_transcript::drop_attachment_files(self, files);
        true
    }
    fn composer_pick_attachment(&mut self, tx: &mut Tx) {
        crate::rune_transcript::open_attachment_picker(
            self,
            crate::rune_transcript::Thread::Main,
            tx,
        );
    }
    fn composer_placeholder(&self) -> String {
        if !self.draft_attachments.is_empty() {
            "Add a note about these files…".to_string()
        } else {
            opencode_i18n::t!("ui.promptInput.placeholder.normal", slash = "/", at = "@")
        }
    }
    fn composer_ghost_text(&self) -> Option<(&str, &str)> {
        if self.voice.live {
            Some(("Listening…", "status"))
        } else if self.voice.armed {
            Some(("Live mode on — talk from the island", "hint"))
        } else {
            None
        }
    }
    fn composer_dictating(&self) -> bool {
        self.voice.live
    }
    fn composer_toolbar_items(
        &self,
        p: &session_view::palette::Pal,
        _scope: &str,
        _queues: bool,
    ) -> Vec<rune::El> {
        stark_toolbar_items(self, p, crate::rune_transcript::Thread::Main)
    }
    fn composer_before_editor(&self, _p: &session_view::palette::Pal) -> Option<rune::El> {
        // Upstream removed `composer_below_toolbar`; keep Stark's usage
        // popover and attachment errors in the composer body above the editor.
        stark_below_toolbar(self, crate::rune_transcript::Thread::Main)
    }
}

impl session_view::dock::DockHost for RuneTranscriptState {
    fn dock(&self) -> &session_view::dock::Dock {
        &self.dock
    }
    fn dock_mut(&mut self) -> &mut session_view::dock::Dock {
        &mut self.dock
    }
    fn dock_pending(&self, _id: &str) -> Vec<Pending> {
        self.dock_pending_list()
    }
    fn dock_parent(&self, _id: &str) -> Option<String> {
        // Per-thread adapter: this thread's queue only ever holds its own
        // session, so no lineage filtering applies.
        None
    }
    fn dock_pane_h(&self) -> Option<f32> {
        let (_, h) = crate::rune_transcript::transcript_window();
        (h > 0.0).then_some(h)
    }
    fn dock_auto_accept(&self, _session: &str) -> bool {
        self.settings.live.auto_accept_for(&self.workspace_id)
    }
    fn dock_permission_menu(&self, id: &str, trigger: rune::El) -> rune::El {
        dock_permission_menu_for(self, id, trigger)
    }
    fn dock_automation_schedule(&self, trigger: &opencode_kit::model::AutomationTrigger) -> String {
        automation_schedule_label(trigger)
    }
    fn dock_reply_permission(&mut self, id: &str, decision: &str) {
        crate::permission_prompt::reply_permission(self, id, decision);
    }
    fn dock_submit_form(&mut self, id: &str) {
        self.dock_thread_submit_form(id);
    }
    fn dock_dismiss_form(&mut self, id: &str) {
        // Stark ask semantics: dismiss is client-only (the batch stays
        // pending for voice/other surfaces), exactly as before.
        self.ask.dismiss(id);
        self.dock.forget(id);
    }
    fn dock_waiting(&self, id: &str) -> bool {
        self.dock_pending_list().iter().any(|p| p.id() == id)
    }
    fn dock_busy(&self, id: &str) -> bool {
        self.ask.submitting
            && self
                .ask
                .visible_batch(&self.chat_id)
                .is_some_and(|b| b.batch_id == id)
    }
}

fn shell_dock_thread(s: &ShellState) -> &RuneTranscriptState {
    s.canvas.sheet_thread().unwrap_or(&s.transcript)
}

fn shell_dock_thread_mut(s: &mut ShellState) -> &mut RuneTranscriptState {
    if s.canvas.sheet_thread().is_some() {
        s.canvas.sheet_thread_mut().expect("sheet thread checked")
    } else {
        &mut s.transcript
    }
}

impl session_view::composer::ComposerHost for ShellState {
    fn composer_edit(&self) -> &rune::TextEdit {
        &shell_dock_thread(self).edit
    }
    fn composer_edit_mut(&mut self) -> &mut rune::TextEdit {
        &mut shell_dock_thread_mut(self).edit
    }
    fn composer_busy(&self) -> bool {
        shell_dock_thread(self).live
    }
    fn composer_send(&mut self, _tx: &mut Tx) {
        if !self.commit_staged_revert(crate::rune_transcript::Thread::Open) {
            let follow_up = self.settings.live.follow_up;
            let thread = shell_dock_thread_mut(self);
            thread.settings.live.follow_up = follow_up;
            crate::rune_transcript::stage_send(thread);
        }
    }
    fn composer_on_key(&mut self, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
        let follow_up = self.settings.live.follow_up;
        let thread = shell_dock_thread_mut(self);
        thread.settings.live.follow_up = follow_up;
        crate::rune_transcript::composer_on_key_with_follow_up(thread, ev, tx, follow_up)
    }
    fn composer_stop(&mut self, _tx: &mut Tx) {
        crate::rune_transcript::stage_abort(shell_dock_thread_mut(self));
    }
    fn composer_face(&self, p: &session_view::palette::Pal) -> Option<Vec<rune::El>> {
        session_view::dock::face(self, p)
    }
    fn composer_face_bare(&self) -> bool {
        session_view::dock::bare(self)
    }
    fn composer_face_transition(&self) -> rune::Transition {
        session_view::dock::face_transition(self.knobs())
    }
    fn composer_attachments(&self) -> &[opencode_kit::model::Attachment] {
        &shell_dock_thread(self).canonical_attachments
    }
    fn composer_path_attachments(&self) -> &[opencode_kit::client::PathAttachment] {
        &shell_dock_thread(self).canonical_paths
    }
    fn composer_remove_attachment(&mut self, identity: &str) {
        shell_dock_thread_mut(self).remove_canonical_attachment(identity);
    }
    fn composer_remove_path_attachment(&mut self, path: &str) {
        shell_dock_thread_mut(self)
            .draft_attachments
            .retain(|f| f.path != path);
    }
    fn composer_paste_attachment(&mut self, attachment: opencode_kit::model::Attachment) -> bool {
        shell_dock_thread_mut(self).paste_canonical_attachment(attachment)
    }
    fn composer_paste_files(&mut self, files: &[std::path::PathBuf]) -> bool {
        if files.is_empty() {
            return false;
        }
        crate::rune_transcript::drop_attachment_files(shell_dock_thread_mut(self), files);
        true
    }
    fn composer_pick_attachment(&mut self, tx: &mut Tx) {
        crate::rune_transcript::open_attachment_picker(
            self,
            crate::rune_transcript::Thread::Open,
            tx,
        );
    }
    fn composer_placeholder(&self) -> String {
        let thread = shell_dock_thread(self);
        if !thread.draft_attachments.is_empty() {
            "Add a note about these files…".to_string()
        } else {
            opencode_i18n::t!("ui.promptInput.placeholder.normal", slash = "/", at = "@")
        }
    }
    fn composer_ghost_text(&self) -> Option<(&str, &str)> {
        let thread = shell_dock_thread(self);
        if thread.voice.live {
            Some(("Listening…", "status"))
        } else if thread.voice.armed {
            Some(("Live mode on — talk from the island", "hint"))
        } else {
            None
        }
    }
    fn composer_dictating(&self) -> bool {
        shell_dock_thread(self).voice.live
    }
    fn composer_toolbar_items(
        &self,
        p: &session_view::palette::Pal,
        _scope: &str,
        _queues: bool,
    ) -> Vec<rune::El> {
        stark_toolbar_items(self, p, crate::rune_transcript::Thread::Open)
    }
    fn composer_before_editor(&self, _p: &session_view::palette::Pal) -> Option<rune::El> {
        stark_below_toolbar(self, crate::rune_transcript::Thread::Open)
    }
}

impl session_view::dock::DockHost for ShellState {
    fn dock(&self) -> &session_view::dock::Dock {
        &shell_dock_thread(self).dock
    }
    fn dock_mut(&mut self) -> &mut session_view::dock::Dock {
        &mut shell_dock_thread_mut(self).dock
    }
    fn dock_pending(&self, _id: &str) -> Vec<Pending> {
        shell_dock_thread(self).dock_pending_list()
    }
    fn dock_parent(&self, _id: &str) -> Option<String> {
        None
    }
    fn dock_pane_h(&self) -> Option<f32> {
        let (_, h) = crate::rune_transcript::transcript_window();
        (h > 0.0).then_some(h)
    }
    fn dock_auto_accept(&self, _session: &str) -> bool {
        self.settings
            .live
            .auto_accept_for(&shell_dock_thread(self).workspace_id)
    }
    fn dock_permission_menu(&self, id: &str, trigger: rune::El) -> rune::El {
        dock_permission_menu_for(self, id, trigger)
    }
    fn dock_automation_schedule(&self, trigger: &opencode_kit::model::AutomationTrigger) -> String {
        automation_schedule_label(trigger)
    }
    fn dock_reply_permission(&mut self, id: &str, decision: &str) {
        crate::permission_prompt::reply_permission(shell_dock_thread_mut(self), id, decision);
    }
    fn dock_submit_form(&mut self, id: &str) {
        shell_dock_thread_mut(self).dock_thread_submit_form(id);
    }
    fn dock_dismiss_form(&mut self, id: &str) {
        let thread = shell_dock_thread_mut(self);
        thread.ask.dismiss(id);
        thread.dock.forget(id);
    }
    fn dock_waiting(&self, id: &str) -> bool {
        shell_dock_thread(self)
            .dock_pending_list()
            .iter()
            .any(|p| p.id() == id)
    }
    fn dock_busy(&self, id: &str) -> bool {
        let thread = shell_dock_thread(self);
        thread.ask.submitting
            && thread
                .ask
                .visible_batch(&thread.chat_id)
                .is_some_and(|b| b.batch_id == id)
    }
}

// ---------------------------------------------------------------------------
// Canonical session Find host (`opencode-feature-find`): bar, incremental
// index, and match highlights are upstream; Stark supplies the bridged
// transcript per thread and the thread's disclosure/end state.
// ---------------------------------------------------------------------------

impl opencode_kernel::AppEnv for RuneTranscriptState {
    fn active_session_id(&self) -> Option<&str> {
        SvTimelineHost::active_session_id(self)
    }
    fn clock(&self) -> f64 {
        SvTimelineHost::clock(self)
    }
    fn now_ms(&self) -> i64 {
        SvTimelineHost::now_ms(self)
    }
}

impl opencode_feature_find::FindHost for RuneTranscriptState {
    fn find(&self) -> &opencode_feature_find::Find {
        &self.canonical_find
    }
    fn find_mut(&mut self) -> &mut opencode_feature_find::Find {
        &mut self.canonical_find
    }
    fn transcript_source_id(&self) -> u64 {
        source_id_for(self)
    }
    fn session_revert(&self, session: &str) -> Option<&str> {
        (session == self.chat_id.as_str())
            .then_some(self.rewind_staged.as_deref())
            .flatten()
    }
    fn find_previews_enabled(&self) -> bool {
        self.settings.live.find_previews
    }
    fn surrounding_timeline_rows(
        &self,
        session: &str,
        accept: &dyn Fn(&str) -> bool,
    ) -> (Option<String>, Option<String>) {
        surrounding_rows_for(self, session, accept)
    }
    fn timeline_header_inset(&self, session: &str) -> f32 {
        SvTimelineHost::ends(self)
            .recall
            .marks(session)
            .header_inset()
    }
    fn timeline_view_drawn_rect(&self, session: &str) -> Option<[f32; 4]> {
        SvTimelineHost::ends(self)
            .recall
            .marks(session)
            .view_drawn_rect()
    }
    fn timeline_row_drawn_rect(&self, session: &str, row_key: &str) -> Option<[f32; 4]> {
        SvTimelineHost::ends(self)
            .recall
            .marks(session)
            .row_drawn_rect(row_key)
    }
    fn read_timeline_highlights(
        &mut self,
        session: &str,
        keys: Vec<String>,
        tx: &mut Tx,
        done: opencode_feature_find::HighlightBatchCallback,
    ) -> bool {
        tx.read_highlights_after_layout::<Self, String>(
            format!("scroll-{session}"),
            keys,
            move |s, batch, tx| done(s, batch, tx),
        );
        true
    }
    fn timeline_view_rect(&self) -> Option<[f32; 4]> {
        let r = self.scroll_place.viewport.get();
        (r[2] > 0.0 && r[3] > 0.0).then_some(r)
    }
    fn timeline_page_rect(&self) -> Option<[f32; 4]> {
        self.timeline_view_rect()
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.find_thread_transcript(session)
    }
    fn prepare_full_transcript(&mut self, session: &str) {
        if session == self.chat_id.as_str() {
            self.sync_find_transcript();
        }
    }
    fn transcript_version(&self, session: &str) -> u64 {
        if session == self.chat_id.as_str() {
            self.find_transcript_fp
        } else {
            0
        }
    }
    fn is_session_stopped(&self, session: &str) -> bool {
        session == self.chat_id.as_str() && self.aborting
    }
    fn expanded(&self) -> &session_view::disclosure::Disclosures {
        SvTimelineHost::expanded(self)
    }
    fn expanded_mut(&mut self) -> &mut session_view::disclosure::Disclosures {
        SvTimelineHost::expanded_mut(self)
    }
    fn composer_focused_mut(&mut self) -> &mut bool {
        &mut self.edit.focused
    }
    fn visible_timeline_rows(&self, session: &str) -> Vec<String> {
        SvTimelineHost::ends(self).recall.marks(session).visible()
    }
    fn settings_open(&self) -> bool {
        self.settings.open
    }
}

impl opencode_kernel::AppEnv for ShellState {
    fn active_session_id(&self) -> Option<&str> {
        SvTimelineHost::active_session_id(self)
    }
    fn clock(&self) -> f64 {
        SvTimelineHost::clock(self)
    }
    fn now_ms(&self) -> i64 {
        SvTimelineHost::now_ms(self)
    }
    fn waker(&self) -> Option<rune::Waker> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.presence.app.as_ref().map(|app| {
                let app = app.clone();
                std::sync::Arc::new(move || app.wake()) as rune::Waker
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }
}

impl opencode_feature_find::FindHost for ShellState {
    fn find(&self) -> &opencode_feature_find::Find {
        &self.canonical_find
    }
    fn find_mut(&mut self) -> &mut opencode_feature_find::Find {
        &mut self.canonical_find
    }
    fn transcript_source_id(&self) -> u64 {
        SvTimelineHost::transcript_source_id(self)
    }
    fn session_revert(&self, session: &str) -> Option<&str> {
        SvTimelineHost::session_revert(self, session)
    }
    fn find_previews_enabled(&self) -> bool {
        self.settings.live.find_previews
    }
    fn surrounding_timeline_rows(
        &self,
        session: &str,
        accept: &dyn Fn(&str) -> bool,
    ) -> (Option<String>, Option<String>) {
        surrounding_rows_for(self, session, accept)
    }
    fn timeline_header_inset(&self, session: &str) -> f32 {
        SvTimelineHost::ends(self)
            .recall
            .marks(session)
            .header_inset()
    }
    fn timeline_view_drawn_rect(&self, session: &str) -> Option<[f32; 4]> {
        SvTimelineHost::ends(self)
            .recall
            .marks(session)
            .view_drawn_rect()
    }
    fn timeline_row_drawn_rect(&self, session: &str, row_key: &str) -> Option<[f32; 4]> {
        SvTimelineHost::ends(self)
            .recall
            .marks(session)
            .row_drawn_rect(row_key)
    }
    fn read_timeline_highlights(
        &mut self,
        session: &str,
        keys: Vec<String>,
        tx: &mut Tx,
        done: opencode_feature_find::HighlightBatchCallback,
    ) -> bool {
        tx.read_highlights_after_layout::<Self, String>(
            format!("scroll-{session}"),
            keys,
            move |s, batch, tx| done(s, batch, tx),
        );
        true
    }
    fn timeline_view_rect(&self) -> Option<[f32; 4]> {
        let r = self
            .canvas
            .sheet_thread()
            .unwrap_or(&self.transcript)
            .scroll_place
            .viewport
            .get();
        (r[2] > 0.0 && r[3] > 0.0).then_some(r)
    }
    fn timeline_page_rect(&self) -> Option<[f32; 4]> {
        self.timeline_view_rect()
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.shell_thread(session)
            .and_then(|thread| thread.find_thread_transcript(session))
    }
    fn prepare_full_transcript(&mut self, session: &str) {
        if let Some(thread) = self.shell_thread_mut(session) {
            thread.sync_find_transcript();
        }
    }
    fn transcript_version(&self, session: &str) -> u64 {
        self.shell_thread(session)
            .map(|thread| thread.find_transcript_fp)
            .unwrap_or(0)
    }
    fn is_session_stopped(&self, session: &str) -> bool {
        self.shell_thread(session)
            .is_some_and(|thread| thread.aborting)
    }
    fn expanded(&self) -> &session_view::disclosure::Disclosures {
        SvTimelineHost::expanded(self)
    }
    fn expanded_mut(&mut self) -> &mut session_view::disclosure::Disclosures {
        SvTimelineHost::expanded_mut(self)
    }
    fn composer_focused_mut(&mut self) -> &mut bool {
        &mut shell_dock_thread_mut(self).edit.focused
    }
    fn visible_timeline_rows(&self, session: &str) -> Vec<String> {
        SvTimelineHost::ends(self).recall.marks(session).visible()
    }
    fn settings_open(&self) -> bool {
        // Stark's former find-blocked modals, preserved as the gate.
        self.settings.open
            || self.canvas.projects.dialog.open
            || self.canvas.projects.group.is_open()
            || self.canvas.agents.selected.is_some()
            || self.pairing.locked
            || self.palette.open
            || self.transcript.attachment_preview.is_some()
    }
}

// ---------------------------------------------------------------------------
// Canonical todos (`opencode-feature-timeline-extras::todos`): plan pill +
// panel over the bridged transcript; the timeline hides `todowrite` calls
// upstream, and the pill is where the plan lives.
// ---------------------------------------------------------------------------

impl opencode_feature_timeline_extras::TodosHost for RuneTranscriptState {
    fn server_scope(&self) -> &str {
        &self.api_host
    }
    fn is_session_running(&self, id: &str) -> bool {
        id == self.chat_id.as_str() && self.live
    }
    fn transcript(&self, id: &str) -> Option<&opencode_kit::model::Transcript> {
        self.find_thread_transcript(id)
    }
    fn transcript_version(&self, id: &str) -> u64 {
        if id == self.chat_id.as_str() {
            self.find_transcript_fp
        } else {
            0
        }
    }
    fn session_revert(&self, _id: &str) -> Option<&str> {
        None
    }
    fn knobs(&self) -> &rune_knobs::Knobs {
        SvTimelineHost::knobs(self)
    }
    fn todo_open(&self) -> bool {
        self.todo_open
    }
    fn set_todo_open(&mut self, open: bool) {
        self.todo_open = open;
    }
    fn todo_ticks(&self) -> &opencode_feature_timeline_extras::todos::Ticks {
        &self.todo_ticks
    }
    fn todo_ticks_mut(&mut self) -> &mut opencode_feature_timeline_extras::todos::Ticks {
        &mut self.todo_ticks
    }
}

impl opencode_feature_timeline_extras::TodosHost for ShellState {
    fn server_scope(&self) -> &str {
        &self.transcript.api_host
    }
    fn is_session_running(&self, id: &str) -> bool {
        self.shell_thread(id).is_some_and(|thread| thread.live)
    }
    fn transcript(&self, id: &str) -> Option<&opencode_kit::model::Transcript> {
        self.shell_thread(id)
            .and_then(|thread| thread.find_thread_transcript(id))
    }
    fn transcript_version(&self, id: &str) -> u64 {
        self.shell_thread(id)
            .map(|thread| thread.find_transcript_fp)
            .unwrap_or(0)
    }
    fn session_revert(&self, _id: &str) -> Option<&str> {
        None
    }
    fn knobs(&self) -> &rune_knobs::Knobs {
        SvTimelineHost::knobs(self)
    }
    fn todo_open(&self) -> bool {
        self.todo_open
    }
    fn set_todo_open(&mut self, open: bool) {
        self.todo_open = open;
    }
    fn todo_ticks(&self) -> &opencode_feature_timeline_extras::todos::Ticks {
        &self.todo_ticks
    }
    fn todo_ticks_mut(&mut self) -> &mut opencode_feature_timeline_extras::todos::Ticks {
        &mut self.todo_ticks
    }
}

// ---------------------------------------------------------------------------
// Stark toolbar controls inside the canonical composer: the editor,
// attachment chips, and submit cluster are upstream; run-target, usage,
// provider, model, and voice controls keep Stark's builders/handlers.
// ---------------------------------------------------------------------------

fn stark_toolbar_items<
    S: crate::rune_transcript::TranscriptHost + session_view::composer::ComposerHost + 'static,
>(
    host: &S,
    p: &session_view::palette::Pal,
    which: crate::rune_transcript::Thread,
) -> Vec<rune::El> {
    let t = host.thread(which);
    let chat_key = if t.chat_id.is_empty() {
        "composer".to_string()
    } else {
        t.chat_id.clone()
    };
    let provider_label = t.provider.label.clone();
    let provider_warn = t.provider.warn;
    let mut items = vec![
        session_view::composer::attach_button::<S>(p),
        crate::composer::target_toggle::<S>(
            &t.run_target,
            {
                let w = which;
                move |s: &mut S| s.thread_mut(w).run_target = "local".to_string()
            },
            {
                let w = which;
                move |s: &mut S| s.thread_mut(w).run_target = "cloud".to_string()
            },
        ),
        rune::spacer().key("room").h(28.0).min_w(0.0),
        crate::composer::usage_orb::<S>(&chat_key, &t.usage, {
            let w = which;
            move |s: &mut S| {
                let open = s.thread_mut(w).usage_open;
                s.thread_mut(w).usage_open = !open;
            }
        }),
    ];
    let config_press: crate::composer::Press<S> = std::rc::Rc::new({
        let w = which;
        move |s: &mut S| {
            let (host_, port) = {
                let th = s.thread(w);
                (th.api_host.clone(), th.api_port)
            };
            let th = s.thread_mut(w);
            th.agent_config.open = false;
            crate::provider_keys::open_provider_keys(&mut th.provider_keys, host_, port);
        }
    });
    items.push(crate::composer::provider_pill(
        &provider_label,
        provider_warn,
        config_press,
        &t.hover,
    ));
    if !t.models.is_empty() {
        let menu_press: crate::composer::Press<S> = std::rc::Rc::new({
            let w = which;
            move |s: &mut S| {
                let open = s.thread_mut(w).model_open;
                s.thread_mut(w).model_open = !open;
            }
        });
        let pick_press: crate::composer::Pick<S> = std::rc::Rc::new({
            let w = which;
            move |s: &mut S, id: String| {
                let th = s.thread_mut(w);
                th.model = id;
                th.model_open = false;
            }
        });
        items.push(crate::composer::model_dropup::<S>(
            &t.model,
            &t.models,
            t.model_open,
            menu_press,
            pick_press,
            &t.hover,
        ));
    }
    items.push(crate::composer::voice_button(&t.voice.meter(), {
        let w = which;
        move |s: &mut S| {
            #[cfg(target_arch = "wasm32")]
            {
                let bus = &mut s.thread_mut(w).voice;
                if bus.live {
                    bus.stop_capture();
                } else {
                    bus.start_capture();
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let bus = &mut s.thread_mut(w).voice;
                bus.set_armed(!bus.armed && !bus.live);
            }
        }
    }));
    items
}

fn stark_below_toolbar<S: crate::rune_transcript::TranscriptHost + 'static>(
    host: &S,
    which: crate::rune_transcript::Thread,
) -> Option<rune::El> {
    let t = host.thread(which);
    let mut col = rune::col().key("stark-composer-below").w_full();
    let mut any = false;
    if t.usage_open {
        let stats_press: crate::composer::Press<S> = std::rc::Rc::new({
            let w = which;
            move |s: &mut S| {
                let th = s.thread_mut(w);
                th.stats_open = true;
                th.usage_open = false;
            }
        });
        col = col.child(crate::composer::usage_popover::<S>(&t.usage, stats_press));
        any = true;
    }
    if let Some(error) = &t.attachments_error {
        col = col.child(
            rune::text(error.clone())
                .key("composer-attachments-error")
                .w_full()
                .px(16.0)
                .pb(8.0)
                .font(rune::tok::TextStyle::new(11.0, 400.0))
                .color(rune::color::hex("#a1a1aae6").unwrap_or(rune::Color::BLACK)),
        );
        any = true;
    }
    any.then_some(col)
}

// ---------------------------------------------------------------------------
// Canonical toasts (`opencode-ui::toast`): one stack per window host,
// mounted in the root views, polled with the shell/standalone polls.
// ---------------------------------------------------------------------------

/// Custom toast actions. `UndoRewind` is carried for the history slice
/// (staged revert, backend gap 11); nothing constructs it yet.
#[allow(dead_code)] // variant constructed by the future history adoption
#[derive(Clone, Debug)]
pub enum StarkToastAction {
    UndoRewind(opencode_feature_history::UndoRewind),
    /// Update Ready's Restart Now (upstream `UpdateButton::Restart`).
    UpdateRestart,
    /// Update Available's Download Stark (`UpdateButton::Download`).
    UpdateDownload,
    /// A failed check's Retry (`UpdateButton::Retry`).
    UpdateRetry,
    /// Dismiss a result toast (`UpdateButton::Later`).
    UpdateLater,
}

fn toast_action_meta(action: &StarkToastAction) -> opencode_ui::toast::ActionMeta {
    match action {
        StarkToastAction::UndoRewind(_) => opencode_ui::toast::ActionMeta {
            key: "toast-undo",
            label: opencode_i18n::t!("session.rewind.toast.undo").to_owned(),
            dedup: "undo".to_owned(),
        },
        StarkToastAction::UpdateRestart => opencode_ui::toast::ActionMeta {
            key: "toast-update-restart",
            label: "Restart Now".to_owned(),
            dedup: "update-restart".to_owned(),
        },
        StarkToastAction::UpdateDownload => opencode_ui::toast::ActionMeta {
            key: "toast-update-download",
            label: "Download Stark".to_owned(),
            dedup: "update-download".to_owned(),
        },
        StarkToastAction::UpdateRetry => opencode_ui::toast::ActionMeta {
            key: "toast-update-retry",
            label: "Retry".to_owned(),
            dedup: "update-retry".to_owned(),
        },
        StarkToastAction::UpdateLater => opencode_ui::toast::ActionMeta {
            key: "toast-update-later",
            label: "Later".to_owned(),
            dedup: "update-later".to_owned(),
        },
    }
}

impl opencode_ui::toast::ToastHost for RuneTranscriptState {
    type CustomAction = StarkToastAction;
    fn toast(&self) -> &opencode_ui::toast::StatusToast<StarkToastAction> {
        &self.toast_stack
    }
    fn toast_mut(&mut self) -> &mut opencode_ui::toast::StatusToast<StarkToastAction> {
        &mut self.toast_stack
    }
    fn clock(&self) -> f64 {
        SvTimelineHost::clock(self)
    }
    fn custom_action_meta(&self, action: &StarkToastAction) -> opencode_ui::toast::ActionMeta {
        toast_action_meta(action)
    }
    fn on_custom_action(&mut self, id: u64, action: StarkToastAction, tx: &mut Tx) {
        match action {
            StarkToastAction::UndoRewind(undo) => {
                opencode_ui::toast::dismiss_id(self, id);
                opencode_feature_history::rewind::undo_rewind(self, undo, tx);
            }
            StarkToastAction::UpdateRestart
            | StarkToastAction::UpdateDownload
            | StarkToastAction::UpdateRetry
            | StarkToastAction::UpdateLater => {
                opencode_ui::toast::dismiss_id(self, id);
            }
        }
    }
}

impl opencode_ui::toast::ToastHost for ShellState {
    type CustomAction = StarkToastAction;
    fn toast(&self) -> &opencode_ui::toast::StatusToast<StarkToastAction> {
        &self.toast_stack
    }
    fn toast_mut(&mut self) -> &mut opencode_ui::toast::StatusToast<StarkToastAction> {
        &mut self.toast_stack
    }
    fn clock(&self) -> f64 {
        SvTimelineHost::clock(self)
    }
    fn custom_action_meta(&self, action: &StarkToastAction) -> opencode_ui::toast::ActionMeta {
        toast_action_meta(action)
    }
    fn on_custom_action(&mut self, id: u64, action: StarkToastAction, tx: &mut Tx) {
        match action {
            StarkToastAction::UndoRewind(undo) => {
                opencode_ui::toast::dismiss_id(self, id);
                opencode_feature_history::rewind::undo_rewind(self, undo, tx);
            }
            StarkToastAction::UpdateRestart | StarkToastAction::UpdateDownload => {
                opencode_ui::toast::dismiss_id(self, id);
                crate::updater::install(self);
            }
            StarkToastAction::UpdateRetry => {
                opencode_ui::toast::dismiss_id(self, id);
                crate::updater::check_with_dialog(self, tx);
            }
            StarkToastAction::UpdateLater => {
                opencode_ui::toast::dismiss_id(self, id);
            }
        }
    }
    fn on_closed(&mut self, id: u64) {
        crate::updater::toast_closed(self, id);
    }
}

impl opencode_kernel::AppFeedback for RuneTranscriptState {
    fn toast_say(&mut self, title: String, description: String) {
        opencode_ui::toast::say(self, title, description);
    }
    fn toast_succeed(&mut self, title: String, description: String) {
        opencode_ui::toast::succeed(self, title, description);
    }
    fn toast_fail(&mut self, title: String, description: String) {
        opencode_ui::toast::fail(self, title, description);
    }
}

impl opencode_kernel::AppFeedback for ShellState {
    fn toast_say(&mut self, title: String, description: String) {
        opencode_ui::toast::say(self, title, description);
    }
    fn toast_succeed(&mut self, title: String, description: String) {
        opencode_ui::toast::succeed(self, title, description);
    }
    fn toast_fail(&mut self, title: String, description: String) {
        opencode_ui::toast::fail(self, title, description);
    }
}

// ---------------------------------------------------------------------------
// Canonical message navigation (`opencode-feature-history::message_nav`):
// prev/next prompt stepping + Jump-to-message dialog. Stark history loads
// in full, so the older-page fetch hooks keep their defaults.
// ---------------------------------------------------------------------------

// Overlay open/close notifications are no-ops for Stark hosts: the jump
// dialog mounts directly by `jump.is_open()` in the root views.
impl opencode_kernel::AppOverlays for RuneTranscriptState {}
impl opencode_kernel::AppOverlays for ShellState {}

impl opencode_feature_history::MessageNavHost for RuneTranscriptState {
    fn message_nav(&self) -> &opencode_feature_history::MessageNav {
        &self.message_nav
    }
    fn message_nav_mut(&mut self) -> &mut opencode_feature_history::MessageNav {
        &mut self.message_nav
    }
    fn jump(&self) -> &opencode_feature_history::message_nav::JumpState {
        &self.jump
    }
    fn jump_mut(&mut self) -> &mut opencode_feature_history::message_nav::JumpState {
        &mut self.jump
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.find_thread_transcript(session)
    }
    fn timeline_rows(
        &self,
        session: &str,
    ) -> Option<std::rc::Rc<session_view::timeline::Projection>> {
        self.find_thread_transcript(session)
            .map(|transcript| session_view::timeline::rows(self, transcript))
    }
    fn timeline_at_end(&self, session: &str) -> bool {
        SvTimelineHost::ends(self).at_end(session)
    }
    fn timeline_scroll_offset(&self, session: &str) -> f32 {
        SvTimelineHost::ends(self)
            .recall
            .scroll_offset(session)
            .unwrap_or(0.0)
    }
    fn before_jump_open(&mut self) -> bool {
        let focused = self.edit.focused;
        self.edit.focused = false;
        focused
    }
    fn restore_composer_focus(&mut self, focused: bool) {
        self.edit.focused = focused;
    }
}

impl opencode_feature_history::MessageNavHost for ShellState {
    fn message_nav(&self) -> &opencode_feature_history::MessageNav {
        &self.message_nav
    }
    fn message_nav_mut(&mut self) -> &mut opencode_feature_history::MessageNav {
        &mut self.message_nav
    }
    fn jump(&self) -> &opencode_feature_history::message_nav::JumpState {
        &self.jump
    }
    fn jump_mut(&mut self) -> &mut opencode_feature_history::message_nav::JumpState {
        &mut self.jump
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.shell_thread(session)
            .and_then(|thread| thread.find_thread_transcript(session))
    }
    fn timeline_rows(
        &self,
        session: &str,
    ) -> Option<std::rc::Rc<session_view::timeline::Projection>> {
        <ShellState as opencode_feature_history::MessageNavHost>::transcript(self, session)
            .map(|transcript| session_view::timeline::rows(self, transcript))
    }
    fn timeline_at_end(&self, session: &str) -> bool {
        SvTimelineHost::ends(self).at_end(session)
    }
    fn timeline_scroll_offset(&self, session: &str) -> f32 {
        SvTimelineHost::ends(self)
            .recall
            .scroll_offset(session)
            .unwrap_or(0.0)
    }
    fn before_jump_open(&mut self) -> bool {
        self.palette.close();
        crate::shell::close_canonical_find(self);
        let thread = shell_dock_thread_mut(self);
        let focused = thread.edit.focused;
        thread.edit.focused = false;
        focused
    }
    fn restore_composer_focus(&mut self, focused: bool) {
        shell_dock_thread_mut(self).edit.focused = focused;
    }
}

// ---------------------------------------------------------------------------
// Canonical fork (`opencode-feature-history::fork`): the upstream machine
// owns dialog/attempt state; Stark's fork endpoint does the server work
// through the legacy fork inbox plumbing, settled back into the machine
// from polls. Rewind settlements arrive over the revert HTTP channel
// (stage/clear/commit endpoints, ledger gap 11).
// ---------------------------------------------------------------------------

/// Deliver queued rewind settlements into the machine (host polls).
fn settle_rewind_pending<S: opencode_feature_history::RewindHost>(
    host: &mut S,
    items: Vec<(String, u32, Result<(), String>)>,
    tx: &mut Tx,
) -> bool {
    for (session, attempt, result) in items {
        let mapped = result.map_err(fork_error);
        opencode_feature_history::rewind::revert_settled(host, &session, attempt, mapped);
        let _ = tx;
    }
    true
}

/// One server-backed revert settlement `(session, attempt, result)`.
pub(crate) type RewindSettlement = (String, u32, Result<(), String>);

/// Lazily create a host's revert settlement channel and clone its sender.
fn rewind_sender(
    slot_tx: &mut Option<std::sync::mpsc::Sender<RewindSettlement>>,
    slot_rx: &mut Option<std::sync::mpsc::Receiver<RewindSettlement>>,
) -> std::sync::mpsc::Sender<RewindSettlement> {
    if slot_tx.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        *slot_tx = Some(tx);
        *slot_rx = Some(rx);
    }
    slot_tx.as_ref().expect("sender just stored").clone()
}

/// Move landed HTTP settlements into the pending queue the poll delivers.
fn drain_rewind_http(
    rx: &Option<std::sync::mpsc::Receiver<RewindSettlement>>,
    pending: &mut Vec<RewindSettlement>,
) {
    if let Some(rx) = rx {
        while let Ok(item) = rx.try_recv() {
            pending.push(item);
        }
    }
}

/// Fire one server-backed revert write (stage/clear/commit — ledger gap
/// 11 endpoints); the settlement lands on `tx` for the next poll drain.
/// `settle_first` runs upstream `revert_to`'s settle sequence before the
/// write (`POST /session/{id}/interrupt`, then
/// `POST /experimental/session/{id}/wait`), so a busy session stages
/// instead of answering the server's 409.
#[allow(clippy::too_many_arguments)]
fn spawn_rewind_http(
    tx: std::sync::mpsc::Sender<RewindSettlement>,
    host: String,
    port: u16,
    session: String,
    attempt: u32,
    method: &'static str,
    path: String,
    body: serde_json::Value,
    settle_first: bool,
) {
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || {
        let result = (|| -> Result<(), String> {
            if settle_first {
                crate::transport::send_json(
                    &host,
                    port,
                    "POST",
                    &format!("/api/session/{session}/interrupt"),
                    &serde_json::json!({}),
                )?;
                crate::transport::send_json(
                    &host,
                    port,
                    "POST",
                    &format!("/api/experimental/session/{session}/wait"),
                    &serde_json::json!({}),
                )?;
            }
            crate::transport::send_json(&host, port, method, &path, &body).map(|_| ())
        })();
        let _ = tx.send((session, attempt, result));
    });
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (&host, port);
        wasm_bindgen_futures::spawn_local(async move {
            let result = async {
                if settle_first {
                    crate::transport::fetch_send(
                        "POST",
                        &format!("/api/session/{session}/interrupt"),
                        Some(&serde_json::json!({})),
                    )
                    .await?;
                    crate::transport::fetch_send(
                        "POST",
                        &format!("/api/experimental/session/{session}/wait"),
                        Some(&serde_json::json!({})),
                    )
                    .await?;
                }
                crate::transport::fetch_send(method, &path, Some(&body))
                    .await
                    .map(|_| ())
            }
            .await;
            let _ = tx.send((session, attempt, result));
        });
    }
}

fn fork_error(msg: String) -> opencode_kit::wire_error::WireError {
    opencode_kit::wire_error::WireError::new(
        "POST",
        "/fork",
        opencode_kit::wire_error::WireKind::Other(msg),
    )
}

impl RuneTranscriptState {
    /// Open the document preview sheet for a previewable server
    /// attachment named by `path` (canonical attachment cards reveal by
    /// basename), if this thread carries one. Returns true when handled.
    pub fn try_open_document_preview(&mut self, path: &std::path::Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let file = self
            .rows
            .iter()
            .flat_map(|row| row.attachments.iter())
            .find(|f| {
                crate::document_preview::is_previewable(f)
                    && (f.name == name
                        || std::path::Path::new(&f.name)
                            .file_name()
                            .and_then(|n| n.to_str())
                            == Some(name))
            })
            .cloned();
        match file {
            Some(file) => {
                crate::document_preview::start(self, file);
                true
            }
            None => false,
        }
    }

    /// Fire one canonical inbox mutation (`PATCH` delivery / `DELETE`
    /// cancel) on the session inbox routes; optimistic local state is
    /// updated by callers and reconciled by the next inbox poll.
    fn inbox_mutate(&self, mid: &str, method: &str, body: Option<serde_json::Value>) {
        if self.chat_id.trim().is_empty() {
            return;
        }
        let path = format!("/api/session/{}/inbox/{}", self.chat_id, mid);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let host = self.api_host.clone();
            let port = self.api_port;
            let method = method.to_string();
            std::thread::spawn(move || {
                let _ = crate::transport::send_json(
                    &host,
                    port,
                    &method,
                    &path,
                    body.as_ref().unwrap_or(&serde_json::Value::Null),
                );
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            let method = method.to_string();
            wasm_bindgen_futures::spawn_local(async move {
                let _ = crate::transport::fetch_send(&method, &path, body.as_ref()).await;
            });
        }
    }

    /// Move a pending steer to the queue (upstream "Move to queue").
    pub fn queue_pending_item(&mut self, mid: &str) {
        if let Some(item) = self.queue.items.iter_mut().find(|i| i.id == mid) {
            item.delivery = "queue".to_string();
            item.kind = "follow_up".to_string();
        }
        self.inbox_mutate(
            mid,
            "PATCH",
            Some(serde_json::json!({ "delivery": "queue" })),
        );
    }

    /// Withdraw a pending prompt (upstream "Delete pending").
    pub fn withdraw_pending_item(&mut self, mid: &str) {
        self.queue.items.retain(|i| i.id != mid);
        self.inbox_mutate(mid, "DELETE", None);
    }

    /// Capture the composer draft in canonical form (text + caret; pills
    /// and file attachments ride Stark's draft state, which staging never
    /// touches, so restore only needs the words back).
    pub fn capture_draft_s(&self) -> opencode_feature_history::SavedDraft {
        opencode_feature_history::SavedDraft {
            entry: opencode_ui::prompt_history::Entry {
                text: self.edit.text.clone(),
                pills: Vec::new(),
            },
            caret: self.edit.focus,
            ..Default::default()
        }
    }

    /// Mirror a staged revert point onto this thread and its synthesized
    /// `SessionInfo` (the machine reads the boundary back via `session()`).
    pub fn set_rewind_staged(&mut self, revert: Option<String>) {
        self.rewind_staged = revert.clone();
        if self.chat_id.is_empty() {
            return;
        }
        let now = wall_now_ms();
        let info = opencode_kit::model::SessionInfo {
            id: self.chat_id.as_str().into(),
            title: self.title.clone().into_boxed_str(),
            created: now,
            updated: now,
            cold: opencode_kit::model::SessionCold::pack(
                revert.map(|s| s.into_boxed_str()),
                None,
                Default::default(),
                Default::default(),
            ),
            ..Default::default()
        };
        self.fork_sessions.retain(|i| i.id != info.id);
        self.fork_sessions.insert(0, info);
    }

    /// Begin committing a staged revert on this thread: truncate local
    /// rows at the boundary (mirroring upstream's local commit), stash a
    /// backup for failure restore, defer the composer's prompt until
    /// the server commit lands, and fire that commit now.
    /// Returns true when the prompt was deferred.
    pub fn begin_revert_commit(&mut self) -> bool {
        let Some(boundary) = self.rewind_staged.clone() else {
            return false;
        };
        let prompt = self.edit.text.clone();
        let attachments = self.draft_attachments.clone();
        if prompt.trim().is_empty() && attachments.is_empty() {
            return false;
        }
        let boundary_atts = self
            .rows
            .iter()
            .find(|r| r.key == boundary)
            .map(|r| r.attachments.clone())
            .unwrap_or_default();
        self.rewind_backup_rows = Some(self.rows.clone());
        if let Some(idx) = self.rows.iter().position(|r| r.key == boundary) {
            self.rows.truncate(idx);
        }
        self.queue.items.retain(|i| i.id < boundary);
        self.rewind_pending_prompt = Some((prompt, attachments));
        self.rewind_staged = None;
        crate::rune_transcript::commit_revert_row(self, &boundary, boundary_atts);
        true
    }

    /// Fire a server-backed revert stage (`POST /revert/stage`, gap 11);
    /// `settle` runs interrupt + wait first (upstream `revert_to`). The
    /// settlement lands via `rewind_http_rx` into the machine on poll.
    pub fn stage_revert_http(
        &mut self,
        session: String,
        attempt: u32,
        message: String,
        settle: bool,
    ) {
        if session != self.chat_id {
            self.rewind_settle_pending.push((session, attempt, Ok(())));
            return;
        }
        let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
        spawn_rewind_http(
            tx,
            self.api_host.clone(),
            self.api_port,
            session.clone(),
            attempt,
            "POST",
            format!("/api/session/{session}/revert/stage"),
            serde_json::json!({ "messageID": message }),
            settle,
        );
    }

    /// Fire a server-backed revert clear (`DELETE /revert`, gap 11).
    pub fn clear_revert_http(&mut self, session: String, attempt: u32) {
        if session != self.chat_id {
            self.rewind_settle_pending.push((session, attempt, Ok(())));
            return;
        }
        let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
        spawn_rewind_http(
            tx,
            self.api_host.clone(),
            self.api_port,
            session.clone(),
            attempt,
            "DELETE",
            format!("/api/session/{session}/revert"),
            serde_json::json!({}),
            false,
        );
    }

    /// Fire a server-backed revert commit (`POST /revert/commit`, gap 11).
    pub fn commit_revert_http(&mut self, session: String, attempt: u32) {
        if session != self.chat_id {
            self.rewind_settle_pending.push((session, attempt, Ok(())));
            return;
        }
        let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
        spawn_rewind_http(
            tx,
            self.api_host.clone(),
            self.api_port,
            session.clone(),
            attempt,
            "POST",
            format!("/api/session/{session}/revert/commit"),
            serde_json::json!({}),
            false,
        );
    }

    /// Deliver queued upstream rewind settlements into the machine.
    pub fn drain_rewind_settled(&mut self, tx: &mut Tx) -> bool {
        drain_rewind_http(&self.rewind_http_rx, &mut self.rewind_settle_pending);
        if self.rewind_settle_pending.is_empty() {
            return false;
        }
        let items = std::mem::take(&mut self.rewind_settle_pending);
        settle_rewind_pending(self, items, tx)
    }

    /// Rebuild the canonical-composer attachment cache from
    /// `draft_attachments` when it changed (locals → path attachments,
    /// uploaded → inline attachments with on-disk bytes when present).
    pub fn sync_canonical_attachments(&mut self) {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for f in &self.draft_attachments {
            for part in [&f.id, &f.name, &f.path] {
                for b in part.bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                h ^= 0xff;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h ^= f.size;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        if h == self.canonical_attach_sig && h != 0 {
            return;
        }
        self.canonical_attachments.clear();
        self.canonical_paths.clear();
        for f in &self.draft_attachments {
            if f.id.is_empty() {
                self.canonical_paths
                    .push(opencode_kit::client::PathAttachment {
                        path: f.path.clone(),
                        name: f.name.clone(),
                        mime: f.file_type.clone(),
                        mentions: Vec::new(),
                    });
            } else {
                let bytes: std::sync::Arc<[u8]> = if f.path.is_empty() {
                    std::sync::Arc::from(Vec::new())
                } else {
                    std::fs::read(&f.path)
                        .map(std::sync::Arc::from)
                        .unwrap_or_else(|_| std::sync::Arc::from(Vec::new()))
                };
                self.canonical_attachments
                    .push(opencode_kit::model::Attachment {
                        mime: f.file_type.clone(),
                        name: f.name.clone(),
                        bytes,
                        media: None,
                    });
            }
        }
        self.canonical_attach_sig = h;
    }

    /// Remove the draft attachment whose canonical identity matches a
    /// chip-remove callback. Upstream identities are pointer-based
    /// (`images::identity` hashes the bytes allocation), so match against
    /// the synced cache itself — a reconstructed attachment would carry a
    /// fresh allocation and never match — then map the cache ordinal back
    /// to the uploaded draft it came from.
    pub fn remove_canonical_attachment(&mut self, identity: &str) {
        let ordinal = self
            .canonical_attachments
            .iter()
            .position(|att| session_view::images::identity(att) == identity);
        let Some(ordinal) = ordinal else { return };
        let mut uploaded = -1isize;
        let at = self.draft_attachments.iter().position(|f| {
            if f.id.is_empty() {
                return false;
            }
            uploaded += 1;
            uploaded as usize == ordinal
        });
        if let Some(at) = at {
            self.draft_attachments.remove(at);
        }
    }

    /// Accept a pasted inline attachment: persist its bytes to a temp
    /// file so the existing upload-on-send path can carry it.
    pub fn paste_canonical_attachment(&mut self, att: opencode_kit::model::Attachment) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = att;
            false
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if att.bytes.is_empty() {
                return false;
            }
            let dir = std::env::temp_dir().join("stark-paste");
            if std::fs::create_dir_all(&dir).is_err() {
                return false;
            }
            let path = dir.join(&att.name);
            if std::fs::write(&path, &att.bytes).is_err() {
                return false;
            }
            self.draft_attachments.push(crate::chats::ChatAttachment {
                id: String::new(),
                name: att.name.clone(),
                file_type: att.mime.clone(),
                size: att.bytes.len() as u64,
                path: path.to_string_lossy().into_owned(),
                is_image: att.mime.starts_with("image/"),
                url: None,
            });
            true
        }
    }

    /// Start an upstream fork attempt on this thread via Stark's fork
    /// endpoint plumbing (shared with the legacy picker flow).
    pub fn fork_send_write(&mut self, attempt: u32, session: &str, before: Option<String>) -> bool {
        if session != self.chat_id.as_str() || self.fork_inbox.is_some() {
            return false;
        }
        let message_id = match before {
            Some(m) => m,
            None => match self.rows.iter().rev().find(|r| r.role == "user") {
                Some(r) => r.key.clone(),
                None => return false,
            },
        };
        crate::session_history::start_fork(self, message_id);
        if self.fork_inbox.is_none() {
            return false;
        }
        self.fork_attempt = Some(attempt);
        true
    }

    /// Take a settled upstream-fork outcome off this thread's fork inbox.
    /// On success the result also lands in `fork_open` for `open_session`
    /// to consume (the legacy Stark open path).
    pub fn take_fork_settlement(
        &mut self,
        tx: &mut Tx,
    ) -> Option<(u32, Result<crate::session_history::ForkOk, String>)> {
        let attempt = self.fork_attempt?;
        let rx = self.fork_inbox.take()?;
        match rx.try_recv() {
            Ok(result) => {
                self.fork_busy = None;
                self.fork_attempt = None;
                if let Ok(ok) = &result {
                    self.fork_open = Some(ok.clone());
                }
                Some((attempt, result))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.fork_inbox = Some(rx);
                tx.wake_after(std::time::Duration::from_millis(100));
                None
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.fork_busy = None;
                self.fork_attempt = None;
                Some((attempt, Err("fork request dropped".to_string())))
            }
        }
    }

    fn fork_settled_info(
        &self,
        ok: &crate::session_history::ForkOk,
    ) -> opencode_kit::model::SessionInfo {
        let now = wall_now_ms();
        opencode_kit::model::SessionInfo {
            id: ok.chat_id.as_str().into(),
            title: opencode_feature_history::fork::fork_title(&self.title).into_boxed_str(),
            created: now,
            updated: now,
            cold: opencode_kit::model::SessionCold::pack(
                None,
                None,
                Default::default(),
                opencode_kit::model::intern_parent(&ok.source_id),
            ),
            ..Default::default()
        }
    }

    /// Standalone-window drain: settle this thread's fork into its machine.
    pub fn drain_fork_settled(&mut self, tx: &mut Tx) -> bool {
        let Some((attempt, result)) = self.take_fork_settlement(tx) else {
            return false;
        };
        match result {
            Ok(ok) => {
                let info = self.fork_settled_info(&ok);
                opencode_feature_history::fork::settled(self, attempt, Ok(Some(info)), tx);
            }
            Err(msg) => {
                opencode_feature_history::fork::settled(self, attempt, Err(fork_error(msg)), tx);
            }
        }
        true
    }
}

/// Settle an extracted fork outcome into a host machine. The forking
/// thread's borrow has ended by now; `open_session` consumes the
/// `fork_open` payload left on that thread.
fn settle_fork_into<S: opencode_feature_history::ForkHost>(
    host: &mut S,
    done: (u32, Result<crate::session_history::ForkOk, String>),
    parent_title: &str,
    tx: &mut Tx,
) -> bool {
    let (attempt, result) = done;
    match result {
        Ok(ok) => {
            let now = wall_now_ms();
            let info = opencode_kit::model::SessionInfo {
                id: ok.chat_id.as_str().into(),
                title: opencode_feature_history::fork::fork_title(parent_title).into_boxed_str(),
                created: now,
                updated: now,
                cold: opencode_kit::model::SessionCold::pack(
                    None,
                    None,
                    Default::default(),
                    opencode_kit::model::intern_parent(&ok.source_id),
                ),
                ..Default::default()
            };
            opencode_feature_history::fork::settled(host, attempt, Ok(Some(info)), tx);
        }
        Err(msg) => {
            opencode_feature_history::fork::settled(host, attempt, Err(fork_error(msg)), tx);
        }
    }
    true
}

impl ShellState {
    /// Deliver queued upstream rewind settlements into the machine.
    pub fn drain_rewind_settled(&mut self, tx: &mut Tx) -> bool {
        drain_rewind_http(&self.rewind_http_rx, &mut self.rewind_settle_pending);
        if self.rewind_settle_pending.is_empty() {
            return false;
        }
        let items = std::mem::take(&mut self.rewind_settle_pending);
        settle_rewind_pending(self, items, tx)
    }

    /// Drain at most one settled upstream fork (main or any canvas
    /// thread) into the fork machine. Runs before the legacy fork
    /// collector in the shell poll so the machine's open path wins.
    pub fn drain_fork_settled(&mut self, tx: &mut Tx) -> bool {
        if self.transcript.fork_attempt.is_some() {
            let title = self.transcript.title.clone();
            if let Some(done) = self.transcript.take_fork_settlement(tx) {
                return settle_fork_into(self, done, &title, tx);
            }
            return false;
        }
        let mut extracted = None;
        for thread in self.canvas.sessions.threads.values_mut() {
            if thread.fork_attempt.is_some() {
                let title = thread.title.clone();
                extracted = thread.take_fork_settlement(tx).map(|done| (done, title));
                if extracted.is_some() {
                    break;
                }
            }
        }
        match extracted {
            Some((done, title)) => settle_fork_into(self, done, &title, tx),
            None => false,
        }
    }
}

impl CanvasState {
    fn canvas_fork_info(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| {
                thread
                    .fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
            .or_else(|| {
                self.fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
    }

    fn canvas_fork_title(&self, id: &str) -> Option<String> {
        if let Some(thread) = thread_by_chat_id(&self.sessions.threads, id) {
            if !thread.title.trim().is_empty() {
                return Some(thread.title.clone());
            }
        }
        self.fork_sessions
            .iter()
            .find(|info| info.id.as_str() == id)
            .map(|info| info.title.to_string())
    }

    /// Deliver queued upstream rewind settlements into the machine.
    pub fn drain_rewind_settled(&mut self, tx: &mut Tx) -> bool {
        drain_rewind_http(&self.rewind_http_rx, &mut self.rewind_settle_pending);
        if self.rewind_settle_pending.is_empty() {
            return false;
        }
        let items = std::mem::take(&mut self.rewind_settle_pending);
        settle_rewind_pending(self, items, tx)
    }

    /// Drain at most one settled upstream fork into the fork machine.
    pub fn drain_fork_settled(&mut self, tx: &mut Tx) -> bool {
        let mut extracted = None;
        for thread in self.sessions.threads.values_mut() {
            if thread.fork_attempt.is_some() {
                let title = thread.title.clone();
                extracted = thread.take_fork_settlement(tx).map(|done| (done, title));
                if extracted.is_some() {
                    break;
                }
            }
        }
        match extracted {
            Some((done, title)) => settle_fork_into(self, done, &title, tx),
            None => false,
        }
    }
}

impl opencode_feature_history::ForkHost for RuneTranscriptState {
    fn fork(&self) -> &opencode_feature_history::ForkState {
        &self.fork_state
    }
    fn fork_mut(&mut self) -> &mut opencode_feature_history::ForkState {
        &mut self.fork_state
    }
    fn session(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        self.fork_sessions
            .iter()
            .find(|info| info.id.as_str() == session)
    }
    fn upsert_session_front(&mut self, info: opencode_kit::model::SessionInfo) {
        self.fork_sessions.retain(|i| i.id != info.id);
        self.fork_sessions.insert(0, info);
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.find_thread_transcript(session)
    }
    fn insert_transcript(&mut self, session: String, transcript: opencode_kit::model::Transcript) {
        if session == self.chat_id {
            self.find_transcript = Some(transcript);
            self.find_transcript_fp = 0;
        }
    }
    fn open_session(&mut self, session: &str, _tx: &mut Tx) {
        if let Some(ok) = self.fork_open.take().filter(|ok| ok.chat_id == session) {
            self.workspace_id = ok.workspace_id.clone();
            self.chat_id = ok.chat_id.clone();
            self.title = ok.title.clone();
            self.rows.clear();
            self.edit = rune::TextEdit::new(&ok.prompt);
            self.draft_attachments = ok.attachments.clone();
            self.refresh_chat = Some((ok.workspace_id, ok.chat_id));
        }
    }
    fn apply_draft(&mut self, session: &str, draft: opencode_feature_history::SavedDraft) {
        if session == self.chat_id.as_str() {
            draft.entry.put(&mut self.edit, draft.caret);
        }
    }
    fn send_write(&mut self, write: opencode_kit::client::Write) -> bool {
        let opencode_kit::client::Write::Tracked { ticket, write } = &write else {
            return false;
        };
        let opencode_kit::client::Write::Fork { session, before } = &**write else {
            return false;
        };
        self.fork_send_write(ticket.attempt, session, before.clone())
    }
    fn before_fork_open(&mut self) -> bool {
        let focused = self.edit.focused;
        self.edit.focused = false;
        focused
    }
    fn restore_composer_focus(&mut self, focused: bool) {
        self.edit.focused = focused;
    }
}

impl opencode_feature_history::ForkHost for ShellState {
    fn fork(&self) -> &opencode_feature_history::ForkState {
        &self.fork_state
    }
    fn fork_mut(&mut self) -> &mut opencode_feature_history::ForkState {
        &mut self.fork_state
    }
    fn session(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        self.fork_sessions
            .iter()
            .find(|info| info.id.as_str() == session)
    }
    fn upsert_session_front(&mut self, info: opencode_kit::model::SessionInfo) {
        self.fork_sessions.retain(|i| i.id != info.id);
        self.fork_sessions.insert(0, info);
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        if let Some(transcript) = self.canvas.projects.group.canonical_for(session) {
            return Some(transcript);
        }
        self.shell_thread(session)
            .and_then(|thread| thread.find_thread_transcript(session))
    }
    fn insert_transcript(&mut self, session: String, transcript: opencode_kit::model::Transcript) {
        if let Some(thread) = self.shell_thread_mut(&session) {
            thread.find_transcript = Some(transcript);
            thread.find_transcript_fp = 0;
        }
    }
    fn open_session(&mut self, session: &str, _tx: &mut Tx) {
        let forked = [&self.transcript]
            .into_iter()
            .chain(self.canvas.sessions.threads.values())
            .find_map(|thread| thread.fork_open.clone())
            .filter(|ok| ok.chat_id == session);
        if let Some(ok) = forked {
            // Clear the consumed payload on its source thread, then open
            // through the legacy canvas path (creates + selects the chat).
            for thread in std::iter::once(&mut self.transcript)
                .chain(self.canvas.sessions.threads.values_mut())
            {
                if thread
                    .fork_open
                    .as_ref()
                    .is_some_and(|o| o.chat_id == session)
                {
                    thread.fork_open = None;
                }
            }
            self.canvas.open_forked_chat(&ok);
            return;
        }
        if let Some(key) = find_key(&self.canvas.sessions.threads, session) {
            self.canvas.select_card(&key);
        }
    }
    fn apply_draft(&mut self, session: &str, draft: opencode_feature_history::SavedDraft) {
        if let Some(thread) = self.shell_thread_mut(session) {
            draft.entry.put(&mut thread.edit, draft.caret);
        }
    }
    fn send_write(&mut self, write: opencode_kit::client::Write) -> bool {
        let opencode_kit::client::Write::Tracked { ticket, write } = &write else {
            return false;
        };
        let opencode_kit::client::Write::Fork { session, before } = &**write else {
            return false;
        };
        match self.shell_thread_mut(session) {
            Some(thread) => thread.fork_send_write(ticket.attempt, session, before.clone()),
            None => false,
        }
    }
    fn before_fork_open(&mut self) -> bool {
        self.palette.close();
        crate::shell::close_canonical_find(self);
        opencode_feature_history::message_nav::jump::close(self, false);
        let thread = shell_dock_thread_mut(self);
        let focused = thread.edit.focused;
        thread.edit.focused = false;
        focused
    }
    fn restore_composer_focus(&mut self, focused: bool) {
        shell_dock_thread_mut(self).edit.focused = focused;
    }
}

impl opencode_kernel::AppEnv for CanvasState {
    fn active_session_id(&self) -> Option<&str> {
        SvTimelineHost::active_session_id(self)
    }
    fn clock(&self) -> f64 {
        SvTimelineHost::clock(self)
    }
    fn now_ms(&self) -> i64 {
        SvTimelineHost::now_ms(self)
    }
}

impl opencode_kernel::AppOverlays for CanvasState {}

impl opencode_ui::toast::ToastHost for CanvasState {
    type CustomAction = StarkToastAction;
    fn toast(&self) -> &opencode_ui::toast::StatusToast<StarkToastAction> {
        &self.toast_stack
    }
    fn toast_mut(&mut self) -> &mut opencode_ui::toast::StatusToast<StarkToastAction> {
        &mut self.toast_stack
    }
    fn clock(&self) -> f64 {
        SvTimelineHost::clock(self)
    }
    fn custom_action_meta(&self, action: &StarkToastAction) -> opencode_ui::toast::ActionMeta {
        toast_action_meta(action)
    }
    fn on_custom_action(&mut self, id: u64, action: StarkToastAction, tx: &mut Tx) {
        match action {
            StarkToastAction::UndoRewind(undo) => {
                opencode_ui::toast::dismiss_id(self, id);
                opencode_feature_history::rewind::undo_rewind(self, undo, tx);
            }
            StarkToastAction::UpdateRestart
            | StarkToastAction::UpdateDownload
            | StarkToastAction::UpdateRetry
            | StarkToastAction::UpdateLater => {
                opencode_ui::toast::dismiss_id(self, id);
            }
        }
    }
}

impl opencode_kernel::AppFeedback for CanvasState {
    fn toast_say(&mut self, title: String, description: String) {
        opencode_ui::toast::say(self, title, description);
    }
    fn toast_succeed(&mut self, title: String, description: String) {
        opencode_ui::toast::succeed(self, title, description);
    }
    fn toast_fail(&mut self, title: String, description: String) {
        opencode_ui::toast::fail(self, title, description);
    }
}

impl opencode_feature_history::ForkHost for CanvasState {
    fn fork(&self) -> &opencode_feature_history::ForkState {
        &self.fork_state
    }
    fn fork_mut(&mut self) -> &mut opencode_feature_history::ForkState {
        &mut self.fork_state
    }
    fn session(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        self.fork_sessions
            .iter()
            .find(|info| info.id.as_str() == session)
    }
    fn upsert_session_front(&mut self, info: opencode_kit::model::SessionInfo) {
        self.fork_sessions.retain(|i| i.id != info.id);
        self.fork_sessions.insert(0, info);
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        if let Some(transcript) = self.projects.group.canonical_for(session) {
            return Some(transcript);
        }
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| thread.find_thread_transcript(session))
    }
    fn insert_transcript(&mut self, session: String, transcript: opencode_kit::model::Transcript) {
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, &session) {
            thread.find_transcript = Some(transcript);
            thread.find_transcript_fp = 0;
        }
    }
    fn open_session(&mut self, session: &str, _tx: &mut Tx) {
        let forked = self
            .sessions
            .threads
            .values()
            .find_map(|thread| thread.fork_open.clone())
            .filter(|ok| ok.chat_id == session);
        if let Some(ok) = forked {
            for thread in self.sessions.threads.values_mut() {
                if thread
                    .fork_open
                    .as_ref()
                    .is_some_and(|o| o.chat_id == session)
                {
                    thread.fork_open = None;
                }
            }
            self.open_forked_chat(&ok);
            return;
        }
        if let Some(key) = find_key(&self.sessions.threads, session) {
            self.select_card(&key);
        }
    }
    fn apply_draft(&mut self, session: &str, draft: opencode_feature_history::SavedDraft) {
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, session) {
            draft.entry.put(&mut thread.edit, draft.caret);
        }
    }
    fn send_write(&mut self, write: opencode_kit::client::Write) -> bool {
        let opencode_kit::client::Write::Tracked { ticket, write } = &write else {
            return false;
        };
        let opencode_kit::client::Write::Fork { session, before } = &**write else {
            return false;
        };
        match thread_mut_by_chat_id(&mut self.sessions.threads, session) {
            Some(thread) => thread.fork_send_write(ticket.attempt, session, before.clone()),
            None => false,
        }
    }
    fn before_fork_open(&mut self) -> bool {
        match self.sheet_thread_mut() {
            Some(thread) => {
                let focused = thread.edit.focused;
                thread.edit.focused = false;
                focused
            }
            None => false,
        }
    }
    fn restore_composer_focus(&mut self, focused: bool) {
        if let Some(thread) = self.sheet_thread_mut() {
            thread.edit.focused = focused;
        }
    }
}

// ---------------------------------------------------------------------------
// Canonical rewind host (`opencode-feature-history::rewind`): adopted for
// the upstream message menu (`message_items` + `run_message_item`); the
// revert item itself still dispatches to Stark's immediate rewind (the
// staged machine lands with backend gap 11). Draft capture/apply and the
// toast hooks are wired for that arrival.
// ---------------------------------------------------------------------------

fn toast_rewound_into<S: opencode_ui::toast::ToastHost<CustomAction = StarkToastAction>>(
    s: &mut S,
    undo: opencode_feature_history::UndoRewind,
) -> u64 {
    let entry = opencode_ui::toast::Entry {
        action: Some(opencode_ui::toast::ToastAction::Custom(
            StarkToastAction::UndoRewind(undo),
        )),
        ..opencode_ui::toast::Entry::new(
            opencode_i18n::t!("session.rewind.toast.title"),
            None,
            false,
        )
    };
    opencode_ui::toast::show(s, entry, Some(8.0))
}

fn dismiss_rewound_toast_in<S: opencode_ui::toast::ToastHost<CustomAction = StarkToastAction>>(
    s: &mut S,
    session: &str,
) {
    let ids: Vec<u64> = s
        .toast()
        .stack
        .entries()
        .iter()
        .filter_map(|e| match &e.options {
            opencode_ui::toast::Shown::Status(entry) => match &entry.action {
                Some(opencode_ui::toast::ToastAction::Custom(StarkToastAction::UndoRewind(
                    undo,
                ))) if undo.session == session => Some(e.id),
                _ => None,
            },
            _ => None,
        })
        .collect();
    for id in ids {
        opencode_ui::toast::dismiss_id(s, id);
    }
}

impl opencode_feature_history::RewindHost for RuneTranscriptState {
    fn rewind(&self) -> &opencode_feature_history::RewindState {
        &self.rewind_state
    }
    fn rewind_mut(&mut self) -> &mut opencode_feature_history::RewindState {
        &mut self.rewind_state
    }
    fn session(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        self.fork_sessions
            .iter()
            .find(|info| info.id.as_str() == session)
    }
    fn set_session_revert(&mut self, session: &str, revert: Option<String>) {
        if session == self.chat_id.as_str() {
            self.set_rewind_staged(revert);
        }
    }
    fn send_write(&mut self, write: opencode_kit::client::Write) -> bool {
        let opencode_kit::client::Write::Tracked { ticket, write } = &write else {
            return false;
        };
        match &**write {
            opencode_kit::client::Write::RevertStage {
                session,
                message,
                settle,
            } => {
                self.stage_revert_http(session.clone(), ticket.attempt, message.clone(), *settle);
                true
            }
            opencode_kit::client::Write::RevertClear(session) => {
                self.clear_revert_http(session.clone(), ticket.attempt);
                true
            }
            opencode_kit::client::Write::RevertCommit(session) => {
                self.commit_revert_http(session.clone(), ticket.attempt);
                true
            }
            opencode_kit::client::Write::Cancel { session, item } => {
                if session == &self.chat_id {
                    self.withdraw_pending_item(item);
                }
                self.rewind_settle_pending
                    .push((session.clone(), ticket.attempt, Ok(())));
                true
            }
            _ => false,
        }
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.find_thread_transcript(session)
    }
    fn truncate_transcript(&mut self, session: &str, keep: usize) {
        if session == self.chat_id.as_str() {
            if let Some(transcript) = self.find_transcript.as_mut() {
                if keep < transcript.messages.len() {
                    transcript.messages.truncate(keep);
                    transcript.bump_structural_rev();
                }
            }
        }
    }
    fn inbox(&self, session: &str) -> Option<&opencode_kit::model::Inbox> {
        if session == self.chat_id.as_str() {
            self.canonical_inbox.as_ref()
        } else {
            None
        }
    }
    fn inbox_mut(&mut self, session: &str) -> Option<&mut opencode_kit::model::Inbox> {
        if session == self.chat_id.as_str() {
            self.canonical_inbox.as_mut()
        } else {
            None
        }
    }
    fn rewind_server(&self) -> &str {
        &self.api_host
    }
    fn capture_draft(&self, _session: &str) -> opencode_feature_history::SavedDraft {
        self.capture_draft_s()
    }
    fn apply_draft(&mut self, session: &str, draft: opencode_feature_history::SavedDraft) {
        if session == self.chat_id.as_str() {
            draft.entry.put(&mut self.edit, draft.caret);
        }
    }
    fn toast_rewound(&mut self, undo: opencode_feature_history::UndoRewind) -> u64 {
        toast_rewound_into(self, undo)
    }
    fn toast_dismiss_id(&mut self, id: u64) {
        opencode_ui::toast::dismiss_id(self, id);
    }
    fn dismiss_rewound_toast(&mut self, session: &str) {
        dismiss_rewound_toast_in(self, session);
    }
    fn popup_open_at(&self, anchor: &str) -> bool {
        self.popup.open_at(anchor)
    }
    fn dismiss_popup(&mut self, tx: &mut Tx) {
        opencode_ui::popup::dismiss(self, tx);
    }
    fn queue_pending(&mut self, session: &str, mid: &str, _tx: &mut Tx) {
        if session == self.chat_id.as_str() {
            self.queue_pending_item(mid);
        }
    }
    fn withdraw_pending(&mut self, session: &str, mid: &str, _tx: &mut Tx) {
        if session == self.chat_id.as_str() {
            self.withdraw_pending_item(mid);
        }
    }
    fn fork_from_message(&mut self, session: &str, mid: &str, tx: &mut Tx) {
        if session.starts_with("gp:") {
            <Self as opencode_kernel::AppFeedback>::toast_say(
                self,
                "Fork isn't available in group chats.".to_string(),
                String::new(),
            );
            return;
        }
        opencode_feature_history::fork::fork_from(self, session, mid, tx);
    }
}

impl opencode_feature_history::RewindHost for ShellState {
    fn rewind(&self) -> &opencode_feature_history::RewindState {
        &self.rewind_state
    }
    fn rewind_mut(&mut self) -> &mut opencode_feature_history::RewindState {
        &mut self.rewind_state
    }
    fn session(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        self.shell_thread(session)
            .and_then(|thread| {
                thread
                    .fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
            .or_else(|| {
                self.fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
    }
    fn set_session_revert(&mut self, session: &str, revert: Option<String>) {
        if let Some(thread) = self.shell_thread_mut(session) {
            thread.set_rewind_staged(revert);
        }
    }
    fn send_write(&mut self, write: opencode_kit::client::Write) -> bool {
        let opencode_kit::client::Write::Tracked { ticket, write } = &write else {
            return false;
        };
        match &**write {
            opencode_kit::client::Write::RevertStage {
                session,
                message,
                settle,
            } => {
                let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
                match self.shell_thread_mut(session) {
                    Some(thread) => {
                        spawn_rewind_http(
                            tx,
                            thread.api_host.clone(),
                            thread.api_port,
                            session.clone(),
                            ticket.attempt,
                            "POST",
                            format!("/api/session/{session}/revert/stage"),
                            serde_json::json!({ "messageID": message }),
                            *settle,
                        );
                        true
                    }
                    None => {
                        self.rewind_settle_pending.push((
                            session.clone(),
                            ticket.attempt,
                            Err("session not found".to_string()),
                        ));
                        true
                    }
                }
            }
            opencode_kit::client::Write::RevertClear(session) => {
                let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
                match self.shell_thread_mut(session) {
                    Some(thread) => {
                        spawn_rewind_http(
                            tx,
                            thread.api_host.clone(),
                            thread.api_port,
                            session.clone(),
                            ticket.attempt,
                            "DELETE",
                            format!("/api/session/{session}/revert"),
                            serde_json::json!({}),
                            false,
                        );
                        true
                    }
                    None => {
                        self.rewind_settle_pending.push((
                            session.clone(),
                            ticket.attempt,
                            Err("session not found".to_string()),
                        ));
                        true
                    }
                }
            }
            opencode_kit::client::Write::RevertCommit(session) => {
                let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
                match self.shell_thread_mut(session) {
                    Some(thread) => {
                        spawn_rewind_http(
                            tx,
                            thread.api_host.clone(),
                            thread.api_port,
                            session.clone(),
                            ticket.attempt,
                            "POST",
                            format!("/api/session/{session}/revert/commit"),
                            serde_json::json!({}),
                            false,
                        );
                        true
                    }
                    None => {
                        self.rewind_settle_pending.push((
                            session.clone(),
                            ticket.attempt,
                            Err("session not found".to_string()),
                        ));
                        true
                    }
                }
            }
            opencode_kit::client::Write::Cancel { session, item } => {
                if let Some(thread) = self.shell_thread_mut(session) {
                    thread.withdraw_pending_item(item);
                }
                self.rewind_settle_pending
                    .push((session.clone(), ticket.attempt, Ok(())));
                true
            }
            _ => false,
        }
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        self.shell_thread(session)
            .and_then(|thread| thread.find_thread_transcript(session))
    }
    fn truncate_transcript(&mut self, session: &str, keep: usize) {
        if let Some(transcript) = self
            .shell_thread_mut(session)
            .and_then(|thread| thread.find_transcript.as_mut())
        {
            if keep < transcript.messages.len() {
                transcript.messages.truncate(keep);
                transcript.bump_structural_rev();
            }
        }
    }
    fn inbox(&self, session: &str) -> Option<&opencode_kit::model::Inbox> {
        self.shell_thread(session)
            .and_then(|thread| thread.canonical_inbox.as_ref())
    }
    fn inbox_mut(&mut self, session: &str) -> Option<&mut opencode_kit::model::Inbox> {
        self.shell_thread_mut(session)
            .and_then(|thread| thread.canonical_inbox.as_mut())
    }
    fn rewind_server(&self) -> &str {
        &shell_dock_thread(self).api_host
    }
    fn capture_draft(&self, session: &str) -> opencode_feature_history::SavedDraft {
        match self.shell_thread(session) {
            Some(thread) => thread.capture_draft_s(),
            None => opencode_feature_history::SavedDraft::default(),
        }
    }
    fn apply_draft(&mut self, session: &str, draft: opencode_feature_history::SavedDraft) {
        if let Some(thread) = self.shell_thread_mut(session) {
            draft.entry.put(&mut thread.edit, draft.caret);
        }
    }
    fn toast_rewound(&mut self, undo: opencode_feature_history::UndoRewind) -> u64 {
        toast_rewound_into(self, undo)
    }
    fn toast_dismiss_id(&mut self, id: u64) {
        opencode_ui::toast::dismiss_id(self, id);
    }
    fn dismiss_rewound_toast(&mut self, session: &str) {
        dismiss_rewound_toast_in(self, session);
    }
    fn popup_open_at(&self, anchor: &str) -> bool {
        self.popup.open_at(anchor)
    }
    fn dismiss_popup(&mut self, tx: &mut Tx) {
        opencode_ui::popup::dismiss(self, tx);
    }
    fn queue_pending(&mut self, session: &str, mid: &str, _tx: &mut Tx) {
        if let Some(thread) = self.shell_thread_mut(session) {
            thread.queue_pending_item(mid);
        }
    }
    fn withdraw_pending(&mut self, session: &str, mid: &str, _tx: &mut Tx) {
        if let Some(thread) = self.shell_thread_mut(session) {
            thread.withdraw_pending_item(mid);
        }
    }
    fn fork_from_message(&mut self, session: &str, mid: &str, tx: &mut Tx) {
        if session.starts_with("gp:") {
            <Self as opencode_kernel::AppFeedback>::toast_say(
                self,
                "Fork isn't available in group chats.".to_string(),
                String::new(),
            );
            return;
        }
        opencode_feature_history::fork::fork_from(self, session, mid, tx);
    }
}

impl opencode_feature_history::RewindHost for CanvasState {
    fn rewind(&self) -> &opencode_feature_history::RewindState {
        &self.rewind_state
    }
    fn rewind_mut(&mut self) -> &mut opencode_feature_history::RewindState {
        &mut self.rewind_state
    }
    fn session(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| {
                thread
                    .fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
            .or_else(|| {
                self.fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
    }
    fn set_session_revert(&mut self, session: &str, revert: Option<String>) {
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, session) {
            thread.set_rewind_staged(revert);
        }
    }
    fn send_write(&mut self, write: opencode_kit::client::Write) -> bool {
        let opencode_kit::client::Write::Tracked { ticket, write } = &write else {
            return false;
        };
        match &**write {
            opencode_kit::client::Write::RevertStage {
                session,
                message,
                settle,
            } => {
                let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
                match thread_mut_by_chat_id(&mut self.sessions.threads, session) {
                    Some(thread) => {
                        spawn_rewind_http(
                            tx,
                            thread.api_host.clone(),
                            thread.api_port,
                            session.clone(),
                            ticket.attempt,
                            "POST",
                            format!("/api/session/{session}/revert/stage"),
                            serde_json::json!({ "messageID": message }),
                            *settle,
                        );
                        true
                    }
                    None => {
                        self.rewind_settle_pending.push((
                            session.clone(),
                            ticket.attempt,
                            Err("session not found".to_string()),
                        ));
                        true
                    }
                }
            }
            opencode_kit::client::Write::RevertClear(session) => {
                let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
                match thread_mut_by_chat_id(&mut self.sessions.threads, session) {
                    Some(thread) => {
                        spawn_rewind_http(
                            tx,
                            thread.api_host.clone(),
                            thread.api_port,
                            session.clone(),
                            ticket.attempt,
                            "DELETE",
                            format!("/api/session/{session}/revert"),
                            serde_json::json!({}),
                            false,
                        );
                        true
                    }
                    None => {
                        self.rewind_settle_pending.push((
                            session.clone(),
                            ticket.attempt,
                            Err("session not found".to_string()),
                        ));
                        true
                    }
                }
            }
            opencode_kit::client::Write::RevertCommit(session) => {
                let tx = rewind_sender(&mut self.rewind_http_tx, &mut self.rewind_http_rx);
                match thread_mut_by_chat_id(&mut self.sessions.threads, session) {
                    Some(thread) => {
                        spawn_rewind_http(
                            tx,
                            thread.api_host.clone(),
                            thread.api_port,
                            session.clone(),
                            ticket.attempt,
                            "POST",
                            format!("/api/session/{session}/revert/commit"),
                            serde_json::json!({}),
                            false,
                        );
                        true
                    }
                    None => {
                        self.rewind_settle_pending.push((
                            session.clone(),
                            ticket.attempt,
                            Err("session not found".to_string()),
                        ));
                        true
                    }
                }
            }
            opencode_kit::client::Write::Cancel { session, item } => {
                if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, session) {
                    thread.withdraw_pending_item(item);
                }
                self.rewind_settle_pending
                    .push((session.clone(), ticket.attempt, Ok(())));
                true
            }
            _ => false,
        }
    }
    fn transcript(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| thread.find_thread_transcript(session))
    }
    fn truncate_transcript(&mut self, session: &str, keep: usize) {
        if let Some(transcript) = thread_mut_by_chat_id(&mut self.sessions.threads, session)
            .and_then(|thread| thread.find_transcript.as_mut())
        {
            if keep < transcript.messages.len() {
                transcript.messages.truncate(keep);
                transcript.bump_structural_rev();
            }
        }
    }
    fn inbox(&self, session: &str) -> Option<&opencode_kit::model::Inbox> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| thread.canonical_inbox.as_ref())
    }
    fn inbox_mut(&mut self, session: &str) -> Option<&mut opencode_kit::model::Inbox> {
        thread_mut_by_chat_id(&mut self.sessions.threads, session)
            .and_then(|thread| thread.canonical_inbox.as_mut())
    }
    fn rewind_server(&self) -> &str {
        match self.sheet_thread() {
            Some(thread) => &thread.api_host,
            None => "",
        }
    }
    fn capture_draft(&self, session: &str) -> opencode_feature_history::SavedDraft {
        match thread_by_chat_id(&self.sessions.threads, session) {
            Some(thread) => thread.capture_draft_s(),
            None => opencode_feature_history::SavedDraft::default(),
        }
    }
    fn apply_draft(&mut self, session: &str, draft: opencode_feature_history::SavedDraft) {
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, session) {
            draft.entry.put(&mut thread.edit, draft.caret);
        }
    }
    fn toast_rewound(&mut self, undo: opencode_feature_history::UndoRewind) -> u64 {
        toast_rewound_into(self, undo)
    }
    fn toast_dismiss_id(&mut self, id: u64) {
        opencode_ui::toast::dismiss_id(self, id);
    }
    fn dismiss_rewound_toast(&mut self, session: &str) {
        dismiss_rewound_toast_in(self, session);
    }
    fn popup_open_at(&self, anchor: &str) -> bool {
        self.popup.open_at(anchor)
    }
    fn dismiss_popup(&mut self, tx: &mut Tx) {
        opencode_ui::popup::dismiss(self, tx);
    }
    fn queue_pending(&mut self, session: &str, mid: &str, _tx: &mut Tx) {
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, session) {
            thread.queue_pending_item(mid);
        }
    }
    fn withdraw_pending(&mut self, session: &str, mid: &str, _tx: &mut Tx) {
        if let Some(thread) = thread_mut_by_chat_id(&mut self.sessions.threads, session) {
            thread.withdraw_pending_item(mid);
        }
    }
    fn fork_from_message(&mut self, session: &str, mid: &str, tx: &mut Tx) {
        if session.starts_with("gp:") {
            <Self as opencode_kernel::AppFeedback>::toast_say(
                self,
                "Fork isn't available in group chats.".to_string(),
                String::new(),
            );
            return;
        }
        opencode_feature_history::fork::fork_from(self, session, mid, tx);
    }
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
    fn render_tier(&self) -> Option<rune::RenderTier> {
        opencode_ui::style::render_tier()
    }
    fn reduced_motion(&self) -> bool {
        crate::motion::frame_reduced_motion()
    }
    fn smooth_timeline(&self) -> bool {
        self.settings
            .live
            .effective_smooth_timeline(<Self as SvTimelineHost>::is_settled_software(self))
            && !<Self as SvTimelineHost>::reduced_motion(self)
    }
    fn smooth_scroll(&self) -> bool {
        <Self as SvTimelineHost>::smooth_timeline(self)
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
        timeline_content_width(&self.settings.live.timeline_width, w)
    }
    fn with_transcript<R>(
        &self,
        session: &str,
        f: impl FnOnce(&opencode_kit::model::Transcript) -> R,
    ) -> Option<R> {
        if let Some(transcript) = self.canvas.projects.group.canonical_for(session) {
            return Some(f(transcript));
        }
        if let Some(thread) = self.shell_thread(session) {
            return with_thread_transcript(thread, session, f);
        }
        self.shell_drill_canonical(session)
            .map(|(transcript, _)| f(&transcript))
    }
    fn transcript_version(&self, session: &str) -> Option<u64> {
        let group = &self.canvas.projects.group;
        if group.canonical_for(session).is_some() {
            return Some(group.canonical_fp);
        }
        if let Some(thread) = self.shell_thread(session) {
            return Some(transcript_bridge::fingerprint(thread));
        }
        self.shell_drill_canonical(session).map(|(_, fp)| fp)
    }
    fn transcript_source_id(&self) -> u64 {
        source_id_for(&self.transcript)
    }
    fn turn_diffs(&self) -> bool {
        self.settings.live.show_turn_diffs
    }
    fn sources_enabled(&self) -> bool {
        self.settings.live.sources
    }
    fn session_revert(&self, session: &str) -> Option<&str> {
        self.shell_thread(session)
            .and_then(|thread| thread.rewind_staged.as_deref())
    }
    fn session_fork(&self, session: &str) -> Option<(i64, Option<usize>)> {
        let info = self.shell_fork_info(session)?;
        session_fork_for(info, session)
    }
    fn fork_source(&self, session: &str) -> Option<session_view::timeline::ForkSource> {
        let info = self.shell_fork_info(session)?;
        fork_source_for(info, |id| self.shell_fork_title(id))
    }
    fn reveal_file(&mut self, path: &std::path::Path) -> bool {
        shell_dock_thread_mut(self).try_open_document_preview(path)
            || session_view::images::menu::reveal_with_system(path)
    }
    fn turn_diff(&self, session: &str, from: &str) -> session_view::turn_diff::State<'_> {
        match self
            .shell_thread(session)
            .and_then(|thread| thread.turn_diff_cache.get(from))
        {
            Some(files) => session_view::turn_diff::State::Ready(files),
            None => session_view::turn_diff::State::Failed,
        }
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
    fn user_actions(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        id: &str,
    ) -> Option<rune::El> {
        if !session.starts_with("gp:") && self.shell_thread(session).is_none() {
            return None;
        }
        user_actions_for(self, p, session, id)
    }
    fn user_actions_version(&self, session: &str, id: &str) -> u64 {
        if !session.starts_with("gp:") && self.shell_thread(session).is_none() {
            return 0;
        }
        user_actions_version_for(self, session, id)
    }
    fn user_menu_open_on(&self, id: &str) -> bool {
        self.popup.open_at(&format!("user-menu-{id}"))
    }
    fn context_menu(
        &mut self,
        at: session_view::images::menu::MenuAt,
        press: rune::PointerPress,
        tx: &mut Tx,
    ) {
        prompt_context_menu(self, at, press, tx);
    }
    fn session_waiting(&self, session: &str) -> Option<session_view::working::Waiting> {
        self.shell_thread(session).and_then(session_waiting_in)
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
    fn subagent_model_ref(&self, child: &str) -> Option<&opencode_kit::model::ModelRef> {
        child_model_ref(
            std::iter::once(&self.transcript).chain(self.canvas.sessions.threads.values()),
            child,
        )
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
        tx.focus("prompt", tx.by_keys());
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
    fn changed_file_actions(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        file: session_view::ChangedFile,
        row: &str,
    ) -> Option<rune::El> {
        changed_file_actions_for::<ShellState>(p, self.session_directory(session), file, row)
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
        self.canonical_find.row_version(row_key)
    }
    fn find_text_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<rune::TextHighlight> {
        self.canonical_find.text_highlights(p, row_key)
    }
    fn find_markdown_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<(&[std::ops::Range<usize>], rune_kit::Highlight)> {
        self.canonical_find.markdown_highlights(p, row_key)
    }
    fn find_row_hits(
        &self,
        row_key: &str,
    ) -> Option<(&[Vec<std::ops::Range<usize>>], Option<usize>)> {
        self.canonical_find.row_hits(row_key)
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
    fn fullscreen_reply_video(
        &mut self,
        name: &str,
        clip: std::rc::Rc<dyn AsRef<rune::Player>>,
        tx: &mut Tx,
    ) {
        crate::video_fullscreen::enter_reply_fullscreen(self, name, clip, tx);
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
    fn shell_fork_info(&self, session: &str) -> Option<&opencode_kit::model::SessionInfo> {
        self.shell_thread(session)
            .and_then(|thread| {
                thread
                    .fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
            .or_else(|| {
                self.fork_sessions
                    .iter()
                    .find(|info| info.id.as_str() == session)
            })
    }

    fn shell_fork_title(&self, id: &str) -> Option<String> {
        if let Some(thread) = self.shell_thread(id) {
            if !thread.title.trim().is_empty() {
                return Some(thread.title.clone());
            }
        }
        if let Some(chat) = self.chats.snapshot.chats.iter().find(|c| c.id == id) {
            if !chat.title.trim().is_empty() {
                return Some(chat.title.clone());
            }
        }
        self.fork_sessions
            .iter()
            .find(|info| info.id.as_str() == id)
            .map(|info| info.title.to_string())
    }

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
    fn render_tier(&self) -> Option<rune::RenderTier> {
        opencode_ui::style::render_tier()
    }
    fn reduced_motion(&self) -> bool {
        crate::motion::frame_reduced_motion()
    }
    fn smooth_timeline(&self) -> bool {
        let settled = <Self as SvTimelineHost>::is_settled_software(self);
        let smooth = self
            .sheet_thread()
            .map(|thread| thread.settings.live.effective_smooth_timeline(settled))
            .unwrap_or(!settled);
        smooth && !<Self as SvTimelineHost>::reduced_motion(self)
    }
    fn smooth_scroll(&self) -> bool {
        <Self as SvTimelineHost>::smooth_timeline(self)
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
                timeline_content_width(&thread.settings.live.timeline_width, w)
            }
            None => opencode_ui::style::Width::Comfortable.content(),
        }
    }
    fn with_transcript<R>(
        &self,
        session: &str,
        f: impl FnOnce(&opencode_kit::model::Transcript) -> R,
    ) -> Option<R> {
        if let Some(transcript) = self.projects.group.canonical_for(session) {
            return Some(f(transcript));
        }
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
        let group = &self.projects.group;
        if group.canonical_for(session).is_some() {
            return Some(group.canonical_fp);
        }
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
    fn turn_diffs(&self) -> bool {
        self.sheet_thread()
            .is_some_and(|thread| thread.settings.live.show_turn_diffs)
    }
    fn sources_enabled(&self) -> bool {
        self.sheet_thread()
            .is_some_and(|thread| thread.settings.live.sources)
    }
    fn session_revert(&self, session: &str) -> Option<&str> {
        thread_by_chat_id(&self.sessions.threads, session)
            .and_then(|thread| thread.rewind_staged.as_deref())
    }
    fn session_fork(&self, session: &str) -> Option<(i64, Option<usize>)> {
        let info = self.canvas_fork_info(session)?;
        session_fork_for(info, session)
    }
    fn fork_source(&self, session: &str) -> Option<session_view::timeline::ForkSource> {
        let info = self.canvas_fork_info(session)?;
        fork_source_for(info, |id| self.canvas_fork_title(id))
    }
    fn reveal_file(&mut self, path: &std::path::Path) -> bool {
        let handled = self
            .sheet_thread_mut()
            .is_some_and(|thread| thread.try_open_document_preview(path));
        handled || session_view::images::menu::reveal_with_system(path)
    }
    fn turn_diff(&self, session: &str, from: &str) -> session_view::turn_diff::State<'_> {
        match self
            .sheet_thread()
            .filter(|thread| thread.chat_id == session)
            .and_then(|thread| thread.turn_diff_cache.get(from))
        {
            Some(files) => session_view::turn_diff::State::Ready(files),
            None => session_view::turn_diff::State::Failed,
        }
    }
    fn find_row_version(&self, row_key: &str) -> u64 {
        self.sheet_thread()
            .map_or(0, |thread| thread.canonical_find.row_version(row_key))
    }
    fn find_text_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<rune::TextHighlight> {
        self.sheet_thread().map_or_else(Vec::new, |thread| {
            thread.canonical_find.text_highlights(p, row_key)
        })
    }
    fn find_markdown_highlights(
        &self,
        p: &session_view::palette::Pal,
        row_key: &str,
    ) -> Vec<(&[std::ops::Range<usize>], rune_kit::Highlight)> {
        self.sheet_thread().map_or_else(Vec::new, |thread| {
            thread.canonical_find.markdown_highlights(p, row_key)
        })
    }
    fn find_row_hits(
        &self,
        row_key: &str,
    ) -> Option<(&[Vec<std::ops::Range<usize>>], Option<usize>)> {
        self.sheet_thread()
            .and_then(|thread| thread.canonical_find.row_hits(row_key))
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
    fn user_actions(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        id: &str,
    ) -> Option<rune::El> {
        if !session.starts_with("gp:")
            && thread_by_chat_id(&self.sessions.threads, session).is_none()
        {
            return None;
        }
        user_actions_for(self, p, session, id)
    }
    fn user_actions_version(&self, session: &str, id: &str) -> u64 {
        if !session.starts_with("gp:")
            && thread_by_chat_id(&self.sessions.threads, session).is_none()
        {
            return 0;
        }
        user_actions_version_for(self, session, id)
    }
    fn user_menu_open_on(&self, id: &str) -> bool {
        self.popup.open_at(&format!("user-menu-{id}"))
    }
    fn context_menu(
        &mut self,
        at: session_view::images::menu::MenuAt,
        press: rune::PointerPress,
        tx: &mut Tx,
    ) {
        prompt_context_menu(self, at, press, tx);
    }
    fn session_waiting(&self, session: &str) -> Option<session_view::working::Waiting> {
        thread_by_chat_id(&self.sessions.threads, session).and_then(session_waiting_in)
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
    fn subagent_model_ref(&self, child: &str) -> Option<&opencode_kit::model::ModelRef> {
        child_model_ref(self.sessions.threads.values(), child)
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
        tx.focus("prompt", tx.by_keys());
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
    fn changed_file_actions(
        &self,
        p: &session_view::palette::Pal,
        session: &str,
        file: session_view::ChangedFile,
        row: &str,
    ) -> Option<rune::El> {
        changed_file_actions_for::<CanvasState>(p, self.session_directory(session), file, row)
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
    fn fullscreen_reply_video(
        &mut self,
        name: &str,
        clip: std::rc::Rc<dyn AsRef<rune::Player>>,
        tx: &mut Tx,
    ) {
        crate::video_fullscreen::enter_reply_fullscreen(self, name, clip, tx);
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

fn surrounding_rows_for<S: SvTimelineHost>(
    host: &S,
    session: &str,
    accept: &dyn Fn(&str) -> bool,
) -> (Option<String>, Option<String>) {
    let marks = SvTimelineHost::ends(host).recall.marks(session);
    let Some((rows, shown)) = marks.drawn_rows() else {
        return (None, None);
    };
    let key = |i: usize| {
        rows.get(i)
            .filter(|r| accept(&r.key))
            .map(|r| r.key.clone())
    };
    (
        (0..shown.start).rev().find_map(key),
        (shown.end..rows.len()).find_map(key),
    )
}

/// The hover button beside an edit card's file row (canonical
/// `TimelineHost::changed_file_actions`): opens the touched file with
/// Stark's viewer path.
fn changed_file_actions_for<S>(
    p: &session_view::palette::Pal,
    directory: Option<&str>,
    file: session_view::ChangedFile,
    row: &str,
) -> Option<rune::El>
where
    S: SvTimelineHost + 'static,
{
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (p, directory, file, row);
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use session_view::ChangedFile;
        let raw_path = match file {
            ChangedFile::Edit { path, .. } | ChangedFile::Turn(path) => path,
        };
        if raw_path.trim().is_empty() {
            return None;
        }
        let path = std::path::Path::new(&raw_path);
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::path::Path::new(directory?).join(path)
        };
        if !resolved.is_file() {
            return None;
        }
        Some(
            rune::el()
                .key(format!("changed-open-{row}"))
                .role("button")
                .label("Open file")
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover(p.hover)
                .press(p.pressed)
                .on_press(move |s: &mut S, _tx: &mut Tx| {
                    s.open_file(resolved.clone());
                })
                .child(rune::el().size(14.0, 14.0).inert().shape(
                    crate::rune_transcript::activity::tool_icon(
                        crate::tool_labels::IconKind::File,
                        14.0,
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

/// Group-room extension of the canonical user menu: seed a composer reply
/// thread (the retired per-message Reply button's job). `gp:` sessions only
/// occur on the window hosts; the standalone thread has no group room.
pub(crate) trait GroupReplyHost {
    fn group_reply(&mut self, session: &str, mid: &str);
}

impl GroupReplyHost for RuneTranscriptState {
    fn group_reply(&mut self, _session: &str, _mid: &str) {}
}

impl GroupReplyHost for ShellState {
    fn group_reply(&mut self, session: &str, mid: &str) {
        if session.starts_with("gp:") {
            crate::group::bridge::apply_reply(&mut self.canvas.projects.group, mid);
        }
    }
}

impl GroupReplyHost for CanvasState {
    fn group_reply(&mut self, session: &str, mid: &str) {
        if session.starts_with("gp:") {
            crate::group::bridge::apply_reply(&mut self.projects.group, mid);
        }
    }
}

/// Prompt hover-footer actions (upstream `TimelineHost::user_actions`):
/// Fork / Undo-or-Revert buttons, or Reply for group rooms (`gp:`).
fn user_actions_for<S>(
    host: &S,
    p: &session_view::palette::Pal,
    session: &str,
    id: &str,
) -> Option<rune::El>
where
    S: opencode_feature_history::RewindHost + GroupReplyHost + 'static,
{
    if session.starts_with("gp:") {
        let (sid, mid) = (session.to_owned(), id.to_owned());
        let button =
            session_view::timeline::user_action_button(p, format!("group-reply-{id}"), "Reply")
                .child(
                    rune::text("Reply")
                        .font(rune::tok::TextStyle::new(12.0, 500.0))
                        .color(p.icon_muted),
                )
                .on_press(move |s: &mut S, _tx: &mut rune::Tx| {
                    s.group_reply(&sid, &mid);
                });
        return Some(
            rune::row()
                .key(format!("user-actions-{id}"))
                .gap(4.0)
                .center_y()
                .child(button),
        );
    }
    opencode_feature_history::rewind::user_actions(host, p, session, id)
}

fn user_actions_version_for<S>(host: &S, session: &str, id: &str) -> u64
where
    S: opencode_feature_history::RewindHost + 'static,
{
    if session.starts_with("gp:") {
        return 1;
    }
    opencode_feature_history::rewind::user_actions_version(host, session, id)
}

/// Right-click menu (upstream `TimelineHost::context_menu`): image items
/// when the pointer is on an image, then the prompt/reply items its
/// actions menu carries (`rewind::message_items`), with group rooms keeping
/// Reply and guarding fork/revert/queue/delete.
fn prompt_context_menu<S>(
    host: &mut S,
    at: session_view::images::menu::MenuAt,
    press: rune::PointerPress,
    tx: &mut Tx,
) where
    S: opencode_ui::popup::PopupHost
        + session_view::TimelineHost
        + opencode_feature_history::RewindHost
        + GroupReplyHost
        + opencode_kernel::AppFeedback
        + 'static,
{
    use opencode_ui::popup::{Item, Menu};
    let session = at
        .session
        .clone()
        .or_else(|| session_view::TimelineHost::active_session_id(host).map(str::to_owned));
    let mut menu = Menu::new(opencode_i18n::t!("ui.message.moreActions"))
        .align(opencode_ui::popup::Align::End)
        .min_width(160.0);
    let mut any = false;
    if at.image.is_some() {
        menu = menu.items(
            session_view::images::menu::items()
                .into_iter()
                .map(|(id, title)| Item::new(id, title)),
        );
        any = true;
    }
    if let (Some(sid), Some(mid)) = (session.as_deref(), at.message.as_deref()) {
        let mut base = menu;
        if any {
            base = base.separator();
        }
        let host_dyn: &dyn opencode_feature_history::RewindHost = host;
        if let Some(built) =
            opencode_feature_history::rewind::message_items(host_dyn, sid, mid, base.clone())
        {
            menu = built;
            any = true;
        } else {
            menu = base;
        }
        if sid.starts_with("gp:") {
            menu = menu.item(Item::new("group-reply", "Reply"));
            any = true;
        }
    }
    if !any {
        return;
    }
    tx.instant();
    let anchor: opencode_ui::popup::PopupAnchor = press.into();
    let session_owned = session;
    let image = at.image.clone();
    opencode_ui::popup::open(
        host,
        menu,
        anchor,
        tx,
        move |s: &mut S, picked: Option<&str>, tx: &mut Tx| {
            let Some(id) = picked else {
                return;
            };
            if let Some(d) = image.as_ref() {
                let ran = session_view::images::menu::run(s, d, id, tx);
                if ran {
                    return;
                }
            }
            let (Some(sid), Some(mid)) = (session_owned.as_deref(), at.message.as_deref()) else {
                return;
            };
            if sid.starts_with("gp:") {
                match id {
                    "group-reply" => {
                        s.group_reply(sid, mid);
                        return;
                    }
                    "fork" | "revert" | "queue" | "delete" => {
                        opencode_kernel::AppFeedback::toast_say(
                            s,
                            "That action isn't available in group chats.".to_string(),
                            String::new(),
                        );
                        return;
                    }
                    _ => {}
                }
            }
            let host_dyn: &mut dyn opencode_feature_history::RewindHost = s;
            opencode_feature_history::rewind::run_message_item(host_dyn, sid, mid, id, tx);
        },
    );
}

const PERMISSION_MENU_KEY: &str = "perm-options";

/// Split-button approval menu anchor (upstream `DockHost::dock_permission_menu`).
fn dock_permission_menu_for<S>(host: &S, id: &str, trigger: rune::El) -> rune::El
where
    S: opencode_ui::popup::PopupHost + session_view::dock::DockHost + 'static,
{
    use opencode_ui::popup::{Align, Item, Menu, MenuButton as _};
    let id = id.to_owned();
    let open = host.popup().open_at(PERMISSION_MENU_KEY);
    trigger.key(PERMISSION_MENU_KEY).expanded(open).menu_button(
        PERMISSION_MENU_KEY,
        move |s: &mut S, tx: &mut Tx| {
            let menu = Menu::new(opencode_i18n::t!("rune.permission.options"))
                .item(Item::new(
                    "once",
                    opencode_i18n::t!("ui.permission.allowOnce"),
                ))
                .above()
                .align(Align::End)
                .gap(6.0);
            let id = id.clone();
            opencode_ui::popup::open(
                s,
                menu,
                PERMISSION_MENU_KEY,
                tx,
                move |s: &mut S, picked: Option<&str>, tx: &mut Tx| {
                    if let Some(decision) = picked {
                        session_view::dock::permission::decide(s, &id, decision, tx);
                    }
                },
            );
        },
    )
}

/// Automation schedule label shown on the permission dock during approval
/// (upstream `DockHost::dock_automation_schedule`).
fn automation_schedule_label(trigger: &opencode_kit::model::AutomationTrigger) -> String {
    use opencode_kit::model::AutomationTrigger;
    match trigger {
        AutomationTrigger::At { at, tz } => {
            let date = match tz.as_deref().map(str::trim).filter(|tz| !tz.is_empty()) {
                Some(tz) => format!("{at} {tz}"),
                None => at.clone(),
            };
            opencode_i18n::t!("automations.trigger.at", date = date)
        }
        AutomationTrigger::Every { every, .. } => {
            let interval = every.strip_prefix("1 ").unwrap_or(every.as_str());
            opencode_i18n::t!("automations.trigger.every", interval = interval)
        }
        AutomationTrigger::Cron { cron, tz } => {
            let mut base = cron.clone();
            if let Some(tz) = tz.as_deref().map(str::trim).filter(|tz| !tz.is_empty()) {
                base.push(' ');
                base.push_str(tz);
            }
            base
        }
        AutomationTrigger::Event {
            server,
            event,
            args,
        } => {
            let label =
                opencode_i18n::t!("automations.trigger.event", event = event, server = server);
            match args.as_ref().filter(|args| !args.is_empty()) {
                Some(args) => {
                    let detail = args
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{label} ({detail})")
                }
                None => label,
            }
        }
    }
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
    opencode_feature_find::setup(s, waker.clone());
    s.canonical_view.setup(waker, rune::is_headless());
}

/// `AppSpec::setup` for the standalone transcript state.
pub fn setup_transcript(s: &mut RuneTranscriptState, waker: Waker) {
    crate::image_cache::install(waker.clone());
    opencode_feature_find::setup(s, waker.clone());
    s.settings.live = crate::prefs::load();
    s.canonical_view.setup(waker, rune::is_headless());
}

/// `AppSpec::setup` for the standalone canvas state.
pub fn setup_canvas(s: &mut CanvasState, waker: Waker) {
    crate::image_cache::install(waker.clone());
    s.canonical_view.setup(waker, rune::is_headless());
}

/// Advance canonical timeline animations/timers for one shell frame.
pub fn poll_shell(s: &mut ShellState, now: f64, tx: &mut Tx) -> bool {
    opencode_ui::popup::poll(s, tx)
        | session_view::poll(s, now, tx)
        | crate::video_fullscreen::poll(s, tx)
}

/// Advance canonical timeline animations/timers for one canvas frame.
pub fn poll_canvas(s: &mut CanvasState, now: f64, tx: &mut Tx) -> bool {
    s.drain_fork_settled(tx);
    s.drain_rewind_settled(tx);
    if let Some(thread) = s.sheet_thread_mut() {
        crate::rune_transcript::sync_canonical_inbox(thread);
        thread.sync_turn_diffs();
        thread.sync_canonical_attachments();
        crate::permission_prompt::poll_permission_ask(thread, now, tx);
        session_view::dock::permission::sync(thread);
    }
    opencode_feature_history::fork::poll(s, tx)
        | opencode_feature_history::rewind::revert_timeouts(s, tx)
        | opencode_ui::popup::poll(s, tx)
        | session_view::poll(s, now, tx)
        | crate::video_fullscreen::poll(s, tx)
}

/// Advance canonical timeline animations/timers for one transcript frame.
pub fn poll_transcript(s: &mut RuneTranscriptState, now: f64, tx: &mut Tx) -> bool {
    let shown_before = session_view::dock::shown(s);
    crate::rune_transcript::sync_canonical_inbox(s);
    s.drain_fork_settled(tx);
    s.drain_rewind_settled(tx);
    s.sync_find_transcript();
    s.sync_turn_diffs();
    s.sync_canonical_attachments();
    let auto_accept = s.settings.live.auto_accept_for(&s.workspace_id);
    crate::permission_prompt::answer_auto_accepted_with(s, auto_accept);
    opencode_feature_find::poll(s, tx);
    opencode_feature_timeline_extras::todos::sync(s, now, tx);
    opencode_feature_history::message_nav::poll(s, tx);
    opencode_feature_history::fork::poll(s, tx);
    opencode_feature_history::rewind::revert_timeouts(s, tx);
    opencode_ui::toast::poll(s, now, tx);
    crate::permission_prompt::poll_permission_ask(s, now, tx);
    session_view::dock::permission::sync(s);
    if session_view::dock::shown(s) != shown_before {
        session_view::dock::morph(s, tx);
    }
    opencode_ui::popup::poll(s, tx)
        | session_view::poll(s, now, tx)
        | crate::video_fullscreen::poll(s, tx)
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

    fn ask_state() -> RuneTranscriptState {
        let mut s = RuneTranscriptState::screenshot();
        s.chat_id = "chat-a".to_string();
        let batches = crate::ask::AskBatch::list_from_json(&serde_json::json!({
            "batches": [{
                "batch_id": "b1",
                "chat_id": "chat-a",
                "created": 42,
                "questions": [{
                    "id": "q1",
                    "question": "Which branch?",
                    "detail": "Pick one",
                    "options": ["main", {"label": "dev", "description": "integration"}],
                }, {
                    "id": "q2",
                    "question": "Which files?",
                    "multi_select": true,
                    "options": [{"label": "frontend"}, "backend"],
                }]
            }]
        }));
        s.ask.adopt(batches);
        assert!(s.ask.bind_visible("chat-a"));
        s
    }

    #[test]
    fn timeline_width_pref_maps_and_clamps() {
        let comfortable = opencode_ui::style::Width::Comfortable.content();
        // Unknown names fall back to Comfortable (upstream default).
        assert_eq!(timeline_content_width("bogus", 0.0), comfortable);
        assert_eq!(timeline_content_width("", 0.0), comfortable);
        // Wide windows cap at the pref; narrow windows clamp to measured.
        assert_eq!(timeline_content_width("comfortable", 1200.0), comfortable);
        assert_eq!(timeline_content_width("comfortable", 500.0), 500.0);
        assert_eq!(
            timeline_content_width("wide", 1200.0),
            opencode_ui::style::Width::Wide.content()
        );
        assert_eq!(
            timeline_content_width("focused", 1200.0),
            opencode_ui::style::Width::Focused.content()
        );
    }

    #[test]
    fn fork_from_message_opens_forked_chat() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let timeout = Some(std::time::Duration::from_secs(10));
            let _ = sock.set_read_timeout(timeout);
            let _ = sock.set_write_timeout(timeout);
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if raw.windows(4).position(|w| w == b"\r\n\r\n").is_some() {
                            let head = String::from_utf8_lossy(&raw).to_string();
                            let len = head
                                .lines()
                                .find_map(|line| line.strip_prefix("Content-Length: "))
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(0);
                            let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                            if raw.len() >= head_end + 4 + len {
                                break;
                            }
                        }
                    }
                }
            }
            let body = r#"{"id":"chat-forked","title":"Parent (fork #1)"}"#;
            let _ = sock.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        });
        let mut s = ShellState::default();
        s.transcript.chat_id = "chat-1".to_string();
        s.transcript.workspace_id = "ws-1".to_string();
        s.transcript.title = "Parent".to_string();
        s.transcript.api_host = "127.0.0.1".to_string();
        s.transcript.api_port = port;
        s.transcript.chat_ready = true;
        s.transcript.rows = vec![crate::rune_transcript::RowData {
            key: "u1".to_string(),
            role: "user",
            body: "hello fork".to_string(),
            raw_body: "hello fork".to_string(),
            ..crate::rune_transcript::RowData::default()
        }];
        s.transcript.sync_find_transcript();
        let mut tx = Tx::default();
        assert!(
            opencode_feature_history::fork::fork_from(&mut s, "chat-1", "u1", &mut tx),
            "fork starts"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let forked_open = loop {
            s.drain_fork_settled(&mut tx);
            opencode_feature_history::fork::poll(&mut s, &mut tx);
            let found = s
                .canvas
                .sessions
                .threads
                .values()
                .find(|t| t.chat_id == "chat-forked");
            if found.is_some() {
                break true;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fork never settled/opened"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(forked_open);
        let forked = s
            .canvas
            .sessions
            .threads
            .values()
            .find(|t| t.chat_id == "chat-forked")
            .expect("forked thread opened on canvas");
        assert_eq!(
            forked.edit.text, "hello fork",
            "forked message restored as the composer draft"
        );
    }

    #[test]
    fn fork_failure_toasts_and_closes() {
        let mut s = ShellState::default();
        s.transcript.chat_id = "chat-1".to_string();
        s.transcript.workspace_id = "ws-1".to_string();
        s.transcript.api_host = "127.0.0.1".to_string();
        s.transcript.api_port = 1; // closed: the fork POST never lands
        s.transcript.chat_ready = true;
        s.transcript.rows = vec![crate::rune_transcript::RowData {
            key: "u1".to_string(),
            role: "user",
            body: "hello fork".to_string(),
            raw_body: "hello fork".to_string(),
            ..crate::rune_transcript::RowData::default()
        }];
        s.transcript.sync_find_transcript();
        let mut tx = Tx::default();
        assert!(opencode_feature_history::fork::fork_from(
            &mut s, "chat-1", "u1", &mut tx
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while s.transcript.fork_attempt.is_some() {
            s.drain_fork_settled(&mut tx);
            opencode_feature_history::fork::poll(&mut s, &mut tx);
            assert!(std::time::Instant::now() < deadline, "fork never settled");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !s.toast_stack.stack.entries().is_empty(),
            "failure surfaced as a toast"
        );
    }

    #[test]
    fn toast_stack_says_and_succeeds() {
        use opencode_kernel::AppFeedback as _;
        let mut s = RuneTranscriptState::screenshot();
        assert!(s.toast_stack.current().is_none());
        opencode_ui::toast::say(&mut s, "Title", "Body");
        assert_eq!(s.toast_stack.stack.entries().len(), 1);
        let entry = s.toast_stack.current().expect("front toast");
        assert_eq!(entry.title, "Title");
        s.toast_succeed("Done".to_string(), String::new());
        assert_eq!(s.toast_stack.stack.entries().len(), 2);
        s.toast_fail("Nope".to_string(), String::new());
        assert_eq!(s.toast_stack.stack.entries().len(), 3);
    }

    #[test]
    fn jump_dialog_opens_and_navigate_selects_prompts() {
        let mut s = RuneTranscriptState::screenshot();
        s.chat_id = "chat-x".to_string();
        s.sync_find_transcript();
        let mut tx = Tx::default();
        assert!(
            opencode_feature_history::message_nav::jump::open(&mut s, &mut tx),
            "jump opens on a loaded session"
        );
        assert!(s.jump.open());
        let ids = opencode_feature_history::message_nav::prompt_ids(&s, "chat-x");
        assert!(
            ids.iter().any(|id| id == "msg-0"),
            "seeded user prompt listed: {ids:?}"
        );
        opencode_feature_history::message_nav::jump::close(&mut s, true);
        assert!(!s.jump.open(), "escape-path close dismisses");
        opencode_feature_history::message_nav::navigate(&mut s, -1, &mut tx);
        match &s.message_nav.cursor {
            opencode_feature_history::message_nav::Cursor::Selected { prompt, .. } => {
                assert_eq!(prompt, "msg-0", "stepping back lands on the prompt")
            }
            other => panic!("expected a selected cursor, got {other:?}"),
        }
    }

    #[test]
    fn auto_accept_answers_non_required_once_only() {
        use session_view::dock::DockHost as _;
        let mut s = RuneTranscriptState::screenshot();
        s.chat_id = "chat-a".to_string();
        s.api_port = 1; // closed: reply POSTs never land, removal is optimistic
        s.permission_pending = vec![
            opencode_kit::model::parse_permission(&serde_json::json!({
                "id": "perm-plain",
                "sessionID": "chat-a",
                "action": "edit",
                "resources": ["src/main.rs"],
            }))
            .expect("parse"),
            opencode_kit::model::parse_permission(&serde_json::json!({
                "id": "perm-required",
                "sessionID": "chat-a",
                "action": "shell",
                "resources": ["rm -rf /"],
                "metadata": { "required": true },
            }))
            .expect("parse"),
        ];
        assert!(!s.dock_auto_accept("chat-a"), "upstream default is off");
        crate::permission_prompt::answer_auto_accepted_with(&mut s, false);
        assert_eq!(s.permission_pending.len(), 2, "off: nothing answered");
        crate::permission_prompt::answer_auto_accepted_with(&mut s, true);
        let remaining: Vec<&str> = s.permission_pending.iter().map(|p| p.id()).collect();
        assert_eq!(
            remaining,
            vec!["perm-required"],
            "only the required ask survives auto-accept"
        );
        s.settings.live.auto_accept_permissions = true;
        assert!(s.dock_auto_accept("chat-a"), "dock hook reads the pref");
        // Per-workspace override: this thread's workspace opted out.
        s.workspace_id = "ws-a".to_string();
        s.settings
            .live
            .auto_accept_by_workspace
            .insert("ws-a".to_string(), false);
        assert!(
            !s.dock_auto_accept("chat-a"),
            "workspace override wins over the global default"
        );
        s.settings
            .live
            .auto_accept_by_workspace
            .insert("ws-a".to_string(), true);
        s.settings.live.auto_accept_permissions = false;
        assert!(
            s.dock_auto_accept("chat-a"),
            "workspace opt-in wins over a global off"
        );
    }

    #[test]
    fn ask_batch_maps_to_canonical_form() {
        use opencode_kit::model::{FieldKind, Pending};
        let s = ask_state();
        let Some(Pending::Form {
            id,
            session,
            fields,
            secret,
            ..
        }) = s.ask_pending_form()
        else {
            panic!("visible batch must map to a canonical form");
        };
        assert_eq!(id, "b1");
        assert_eq!(session, "chat-a");
        assert!(secret.is_none());
        assert_eq!(fields.len(), 2);
        // Canonical prompt renders `description` (upstream question fields:
        // description = the question, title = short detail/header).
        assert_eq!(fields[0].description, "Which branch?");
        assert_eq!(fields[0].title, "Pick one");
        assert_eq!(fields[0].kind, FieldKind::Text);
        assert!(fields[0].custom && fields[0].required);
        assert_eq!(fields[0].options.len(), 2);
        assert_eq!(fields[0].options[1].value, "dev");
        assert_eq!(fields[0].options[1].description, "integration");
        assert_eq!(fields[1].kind, FieldKind::Multi);
    }

    #[test]
    fn dock_answers_translate_to_stark_ask_body() {
        let mut s = ask_state();
        s.dock
            .picks
            .insert("b1/q1".to_string(), vec!["dev".to_string()]);
        s.dock
            .picks
            .insert("b1/q2".to_string(), vec!["backend".to_string()]);
        let body = s.dock_question_body("b1").expect("body");
        assert_eq!(body["batch_id"], "b1");
        assert_eq!(body["answers"][0]["id"], "q1");
        assert_eq!(body["answers"][0]["selected"], serde_json::json!(["dev"]));
        assert_eq!(body["answers"][0]["custom"], "");
        assert_eq!(
            body["answers"][1]["selected"],
            serde_json::json!(["backend"])
        );
        assert!(s.dock_question_body("other").is_none());
    }

    #[test]
    fn dock_dismiss_is_local_and_clears_answers() {
        use session_view::dock::DockHost;
        let mut s = ask_state();
        s.dock
            .picks
            .insert("b1/q1".to_string(), vec!["main".to_string()]);
        s.dock_dismiss_form("b1");
        assert!(
            s.ask.visible_batch("chat-a").is_none(),
            "dismissed batch hides locally"
        );
        assert!(
            s.dock.picks.is_empty(),
            "canonical dock answers cleared on dismiss"
        );
        assert!(
            s.ask_pending_form().is_none(),
            "dismissed batch leaves the canonical pending queue"
        );
    }

    #[test]
    fn child_model_parses_from_canonical_session_metadata() {
        let parsed = crate::rune_transcript::child_model_from_session_json(&serde_json::json!({
            "data": {
                "id": "child-1",
                "model": {
                    "providerID": "anthropic",
                    "id": "claude-sonnet-4-5",
                    "variant": "high",
                },
            },
        }));
        assert_eq!(
            parsed,
            Some(opencode_kit::model::ModelRef {
                id: "claude-sonnet-4-5".to_string(),
                provider: "anthropic".to_string(),
                variant: "high".to_string(),
            })
        );
        assert_eq!(
            crate::rune_transcript::child_model_from_session_json(
                &serde_json::json!({"data": {"id": "child-1", "model": {}}})
            ),
            None
        );
    }

    #[test]
    fn subagent_model_ref_reads_child_model_map_on_all_hosts() {
        let model = opencode_kit::model::ModelRef {
            id: "claude-sonnet-4-5".to_string(),
            provider: "anthropic".to_string(),
            variant: String::new(),
        };
        let mut thread = RuneTranscriptState::new_empty();
        thread
            .child_models
            .insert("child-1".to_string(), model.clone());
        thread.child_models.insert(
            "child-empty".to_string(),
            opencode_kit::model::ModelRef::default(),
        );
        assert_eq!(
            SvTimelineHost::subagent_model_ref(&thread, "child-1"),
            Some(&model)
        );
        assert_eq!(
            SvTimelineHost::subagent_model_ref(&thread, "child-empty"),
            None
        );
        assert_eq!(SvTimelineHost::subagent_model_ref(&thread, "missing"), None);

        let mut shell = ShellState::default();
        shell
            .transcript
            .child_models
            .insert("child-2".to_string(), model.clone());
        assert_eq!(
            SvTimelineHost::subagent_model_ref(&shell, "child-2"),
            Some(&model)
        );
        shell
            .canvas
            .thread_mut("chat:ws:parent")
            .child_models
            .insert("child-3".to_string(), model.clone());
        assert_eq!(
            SvTimelineHost::subagent_model_ref(&shell, "child-3"),
            Some(&model)
        );

        let mut canvas = CanvasState::new_empty();
        canvas
            .thread_mut("chat:ws:parent")
            .child_models
            .insert("child-4".to_string(), model.clone());
        assert_eq!(
            SvTimelineHost::subagent_model_ref(&canvas, "child-4"),
            Some(&model)
        );
    }
}
