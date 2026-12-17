//! Group transcript bridge: Stark group entries → canonical wire.
//!
//! The group room renders through upstream `session_view::timeline_area`
//! like every other chat surface. Mapping (Stark concepts preserved where
//! canonical rows have a home for them):
//!
//! - owner messages → canonical `user` rows (reply quotes register as
//!   canonical quote comments, so the quoted lift survives);
//! - member/supervisor messages → canonical `assistant` rows whose `agent`
//!   is the actor label (the canonical header names the speaker);
//! - activity log lines → canonical `system` notices;
//! - approval asks still awaiting a decision are *excluded* here — the
//!   functional approval cards render below the timeline instead;
//! - the optimistic pending send trails as a user row; live member drafts
//!   and typing runs trail as streaming assistant rows.
//!
//! Dropped in the move (ledger deviation 2): the per-message `to` chip and
//! work-item chip (canonical rows have no slot for them), the derived
//! `log` chip, and the 260 pt clamp with its expand toggle (canonical
//! markdown renders bodies in full).

use std::rc::Rc;

use serde_json::{json, Value};

use super::data::GroupDetail;
use super::ui::{
    actor_label, chat_entries, entry_visible, is_owner, is_supervisor, same_actor, ChatEntry,
};
use super::GroupState;

const SYNTHETIC_BASE: i64 = 1_700_000_000_000;

/// The canonical session id for one group project.
pub fn session_id(detail: &GroupDetail) -> String {
    format!("gp:{}", detail.id)
}

fn mix(h: &mut u64, v: u64) {
    *h ^= v.wrapping_add(0x9e37_79b9_7f4a_7c15);
    *h = h.wrapping_mul(0x0000_0100_0000_01b3);
}

fn mix_str(h: &mut u64, s: &str) {
    mix(h, s.len() as u64);
    let b = s.as_bytes();
    let take = b.len().min(8);
    for i in 0..take {
        mix(h, u64::from(b[i]) << (i * 8));
        mix(h, u64::from(b[b.len() - 1 - i]) << (i * 8));
    }
}

/// Cheap change fingerprint over everything the wire reads. Bodies mix
/// length + edge bytes, so streaming appends and settles change the hash
/// without hashing whole reports.
pub fn fingerprint(g: &GroupState) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let Some(detail) = g.detail.as_ref() else {
        return h;
    };
    mix_str(&mut h, &detail.id);
    mix_str(&mut h, &g.filter);
    let entries = chat_entries(Some(detail));
    mix(&mut h, entries.len() as u64);
    for e in &entries {
        mix_str(&mut h, &e.id);
        mix_str(&mut h, &e.kind);
        mix_str(&mut h, &e.from);
        mix_str(&mut h, &e.to);
        mix_str(&mut h, &e.body);
        mix_str(&mut h, e.error.as_deref().unwrap_or(""));
        mix_str(&mut h, e.item_id.as_deref().unwrap_or(""));
        mix(&mut h, e.reply_to.unwrap_or(i64::MIN) as u64);
        mix(&mut h, e.ts as u64);
    }
    if let Some(p) = &g.pending_send {
        mix(&mut h, 0xfeed);
        mix(&mut h, p.seq);
        mix_str(&mut h, &p.body);
        mix_str(&mut h, &p.to);
        for label in &p.to_labels {
            mix_str(&mut h, label);
        }
        mix(&mut h, p.ts as u64);
    }
    mix(&mut h, g.live.len() as u64);
    for live in g.live.values() {
        mix_str(&mut h, &live.chat_id);
        mix_str(&mut h, &live.label);
        mix_str(&mut h, &live.text);
        mix_str(&mut h, &live.reasoning);
        mix(&mut h, live.finished as u64);
        mix(&mut h, live.started_at.to_bits());
    }
    for run in detail.typing_runs() {
        mix_str(&mut h, run.chat_id.as_deref().unwrap_or(""));
        mix_str(&mut h, &run.kind);
        mix_str(&mut h, run.member.as_deref().unwrap_or(""));
        mix_str(&mut h, run.agent_key.as_deref().unwrap_or(""));
        mix(&mut h, run.started_at.unwrap_or(0.0).to_bits());
    }
    h
}

fn next_ms(ts_secs: i64, cursor: &mut i64) -> i64 {
    let created = ts_secs.saturating_mul(1000).max(*cursor);
    *cursor = created + 1;
    created
}

fn next_ms_f(secs: f64, cursor: &mut i64) -> i64 {
    let created = (secs * 1000.0) as i64;
    let created = created.max(*cursor);
    *cursor = created + 1;
    created
}

/// Register a reply quote as a canonical quote comment on user message
/// `wire_id` (the old renderer's quote block, in canonical dress).
fn register_reply_quote(detail: &GroupDetail, wire_id: &str, reply_to: i64) {
    let Some(parent) = detail.messages.iter().find(|m| m.seq as i64 == reply_to) else {
        return;
    };
    let text: String = parent.body.chars().take(160).collect();
    let who = actor_label(&parent.from);
    opencode_kit::model::set_user_comments(
        wire_id,
        vec![opencode_kit::model::PromptComment::Quote(
            opencode_kit::model::Quote {
                text,
                comment: None,
                source: Some(json!({ "label": who, "subject": who })),
            },
        )],
    );
}

fn assistant_message(
    id: &str,
    agent: &str,
    body: &str,
    created: i64,
    error: Option<&str>,
) -> Value {
    let mut parts: Vec<Value> = Vec::new();
    if !body.is_empty() {
        // Upstream assistant rows never print the agent name (one agent per
        // session upstream), so the speaker line rides the body itself —
        // the old room header's bold actor label, in markdown dress.
        let text = if agent.is_empty() {
            body.to_string()
        } else {
            format!("**{agent}**\n\n{body}")
        };
        parts.push(json!({ "type": "text", "text": text }));
    }
    let mut message = json!({
        "id": id,
        "type": "assistant",
        "content": parts,
        "time": { "created": created, "completed": created },
    });
    if !agent.is_empty() {
        message["agent"] = json!(agent);
    }
    if let Some(error) = error {
        message["error"] = json!({ "type": "error", "message": error });
    }
    message
}

/// Build the canonical wire messages for the group room as the participant
/// filter currently restrains them.
pub fn build_wire(g: &GroupState) -> Vec<Value> {
    let Some(detail) = g.detail.as_ref() else {
        return Vec::new();
    };
    let mut wire: Vec<Value> = Vec::new();
    let mut cursor: i64 = SYNTHETIC_BASE;
    let entries = chat_entries(Some(detail));
    for entry in &entries {
        if !entry_visible(&g.filter, entry) {
            continue;
        }
        let wire_id = format!("{}:{}", detail.id, entry.id);
        let created = next_ms(entry.ts, &mut cursor);
        match entry.kind.as_str() {
            "activity" => {
                wire.push(json!({
                    "id": wire_id,
                    "type": "system",
                    "text": entry.body,
                    "description": entry.body,
                    "time": { "created": created },
                }));
            }
            "approval" => {
                let awaiting = entry
                    .item_id
                    .as_deref()
                    .and_then(|id| detail.item(id))
                    .is_some_and(|item| item.awaiting_approval());
                if awaiting {
                    // The functional approval card renders below the
                    // timeline; repeating the ask as a row would duplicate it.
                    continue;
                }
                wire.push(entry_message(detail, entry, &wire_id, created));
            }
            _ => wire.push(entry_message(detail, entry, &wire_id, created)),
        }
    }
    // The optimistic pending send trails as a user row.
    let pending_visible = g
        .pending_send
        .as_ref()
        .is_some_and(|pending| match g.filter.as_str() {
            "everyone" | "you" => true,
            "orchestrator" => false,
            name => {
                same_actor(&pending.to, name)
                    || pending
                        .to_labels
                        .iter()
                        .any(|label| same_actor(label, name))
            }
        });
    if pending_visible {
        let pending = g.pending_send.as_ref().expect("checked above");
        let created = next_ms(pending.ts, &mut cursor);
        wire.push(json!({
            "id": format!("{}:gp-pending-send", detail.id),
            "type": "user",
            "text": pending.body,
            "time": { "created": created },
        }));
    }
    // Live member drafts trail as streaming assistant rows.
    let mut live_entries: Vec<_> = g.live.values().collect();
    live_entries.sort_by(|a, b| {
        a.started_at
            .partial_cmp(&b.started_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let live_chats: std::collections::HashSet<&str> =
        live_entries.iter().map(|l| l.chat_id.as_str()).collect();
    for live in &live_entries {
        let visible = match g.filter.as_str() {
            "everyone" => true,
            "you" => false,
            "orchestrator" => is_supervisor(&live.label),
            name => same_actor(&live.label, name),
        };
        if !visible {
            continue;
        }
        let created = next_ms_f(live.started_at, &mut cursor);
        let mut parts: Vec<Value> = Vec::new();
        if !live.reasoning.trim().is_empty() {
            parts.push(json!({
                "type": "reasoning",
                "text": live.reasoning,
                "time": { "created": created },
            }));
        }
        if !live.text.trim().is_empty() {
            let agent = actor_label(&live.label);
            let text = if agent.is_empty() {
                live_preview(&live.text)
            } else {
                format!("**{agent}**\n\n{}", live_preview(&live.text))
            };
            parts.push(json!({ "type": "text", "text": text }));
        }
        let mut message = json!({
            "id": format!("{}:gp-live-{}", detail.id, live.chat_id),
            "type": "assistant",
            "content": parts,
            "time": { "created": created },
        });
        let agent = actor_label(&live.label);
        if !agent.is_empty() {
            message["agent"] = json!(agent);
        }
        if live.finished {
            message["time"]["completed"] = json!(created);
        }
        wire.push(message);
    }
    // Typing runs with no live draft yet trail as working rows.
    for run in detail.typing_runs() {
        let Some(chat_id) = run.chat_id.as_deref() else {
            continue;
        };
        if live_chats.contains(chat_id) {
            continue;
        }
        let label = if matches!(run.kind.as_str(), "supervisor" | "standup") {
            "Orchestrator".to_string()
        } else {
            run.member
                .clone()
                .or_else(|| run.agent_key.clone())
                .unwrap_or_else(|| "Member".to_string())
        };
        let visible = match g.filter.as_str() {
            "everyone" => true,
            "you" => false,
            "orchestrator" => is_supervisor(&label),
            name => same_actor(&label, name),
        };
        if !visible {
            continue;
        }
        let created = next_ms_f(run.started_at.unwrap_or(0.0), &mut cursor);
        let mut message = json!({
            "id": format!("{}:gp-typing-{}", detail.id, chat_id),
            "type": "assistant",
            "content": [],
            "time": { "created": created },
        });
        let agent = actor_label(&label);
        if !agent.is_empty() {
            message["agent"] = json!(agent);
        }
        wire.push(message);
    }
    wire
}

fn entry_message(detail: &GroupDetail, entry: &ChatEntry, wire_id: &str, created: i64) -> Value {
    if is_owner(&entry.from) {
        if let Some(reply_to) = entry.reply_to {
            register_reply_quote(detail, wire_id, reply_to);
        }
        json!({
            "id": wire_id,
            "type": "user",
            "text": entry.body,
            "time": { "created": created },
        })
    } else {
        assistant_message(
            wire_id,
            &actor_label(&entry.from),
            &entry.body,
            created,
            entry.error.as_deref(),
        )
    }
}

fn live_preview(text: &str) -> String {
    const LIMIT: usize = 4_000;
    let count = text.chars().count();
    if count <= LIMIT {
        return text.to_string();
    }
    let tail: String = text.chars().skip(count - LIMIT).collect();
    format!("…{tail}")
}

/// Apply a canonical-menu Reply on group message `wire_id`
/// (`{project}:message-{seq}`): seed the composer's reply thread exactly
/// like the retired per-message Reply button did.
pub fn apply_reply(g: &mut GroupState, wire_id: &str) {
    let Some(detail) = g.detail.as_ref() else {
        return;
    };
    let Some(seq) = wire_id
        .rsplit("message-")
        .next()
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return;
    };
    let Some(message) = detail.messages.iter().find(|m| m.seq as i64 == seq) else {
        return;
    };
    let who = actor_label(&message.from);
    let body: String = message.body.chars().take(96).collect();
    g.reply_to = Some(seq);
    g.reply_preview = Some((who, body));
    g.draft.focused = true;
}

impl GroupState {
    /// The cached canonical transcript when `session` is this room's
    /// session id (`gp:{project}`), for `TimelineHost` lookups.
    pub fn canonical_for(&self, session: &str) -> Option<&opencode_kit::model::Transcript> {
        let detail = self.detail.as_ref()?;
        if session_id(detail) != session {
            return None;
        }
        self.canonical_transcript.as_deref()
    }
}

/// Build (or rebuild) the group's canonical transcript when its inputs
/// changed. Returns whether the cached transcript was replaced.
pub fn sync(g: &mut GroupState) -> bool {
    let fp = fingerprint(g);
    if fp == g.canonical_fp && g.canonical_transcript.is_some() {
        return false;
    }
    let session = g
        .detail
        .as_ref()
        .map(session_id)
        .unwrap_or_else(|| "gp:".to_string());
    let wire = build_wire(g);
    g.canonical_transcript = Some(Rc::new(opencode_kit::model::Transcript::new(
        session,
        opencode_kit::model::parse_messages(&json!({ "data": wire })),
    )));
    g.canonical_fp = fp;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::group::data::{GroupItem, GroupMessage};

    fn detail_with(messages: Vec<GroupMessage>) -> GroupDetail {
        GroupDetail {
            id: "proj-1".to_string(),
            messages,
            ..Default::default()
        }
    }

    fn msg(seq: u64, from: &str, to: &str, body: &str) -> GroupMessage {
        GroupMessage {
            seq,
            ts: 1_700_000_000 + seq as i64,
            from: from.to_string(),
            to: to.to_string(),
            body: body.to_string(),
            kind: "message".to_string(),
            ..Default::default()
        }
    }

    fn group_with(messages: Vec<GroupMessage>) -> GroupState {
        GroupState {
            detail: Some(detail_with(messages)),
            ..Default::default()
        }
    }

    #[test]
    fn owner_is_user_member_is_assistant_with_agent_name() {
        let g = group_with(vec![
            msg(1, "owner", "supervisor", "Please build the thing."),
            msg(2, "supervisor", "owner", "On it."),
            msg(3, "member:maya", "owner", "Report ready."),
        ]);
        let wire = build_wire(&g);
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["type"], "user");
        assert_eq!(wire[0]["text"], "Please build the thing.");
        assert_eq!(wire[1]["type"], "assistant");
        assert_eq!(wire[1]["agent"], "Orchestrator");
        assert_eq!(wire[1]["content"][0]["text"], "**Orchestrator**\n\nOn it.");
        assert_eq!(wire[2]["agent"], "Maya");
        // Wire ids are project-scoped so quote registries never collide
        // across group projects that reuse sequence numbers.
        assert_eq!(wire[0]["id"], "proj-1:message-1");
        let created: Vec<i64> = wire
            .iter()
            .map(|m| m["time"]["created"].as_i64().unwrap())
            .collect();
        assert!(
            created.windows(2).all(|w| w[0] < w[1]),
            "created rises: {created:?}"
        );
    }

    #[test]
    fn filter_tabs_restrain_the_wire() {
        let g = group_with(vec![
            msg(1, "owner", "supervisor", "mine to the boss"),
            msg(2, "member:maya", "owner", "theirs to me"),
        ]);
        let mut g = g;
        g.filter = "you".to_string();
        let wire = build_wire(&g);
        assert_eq!(wire.len(), 2, "owner-addressed rows pass the you filter");
        g.filter = "member:maya".to_string();
        let wire = build_wire(&g);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["agent"], "Maya");
    }

    #[test]
    fn awaiting_approval_is_excluded_resolved_approval_renders() {
        let item = GroupItem {
            id: "i1".to_string(),
            blocked_reason: Some("awaiting_approval".to_string()),
            ..Default::default()
        };
        let mut approval = msg(9, "supervisor", "owner", "Approve the plan?");
        approval.kind = "approval".to_string();
        approval.item_id = Some("i1".to_string());
        let mut detail = detail_with(vec![approval]);
        detail.items = vec![item];
        let mut g = GroupState {
            detail: Some(detail),
            ..Default::default()
        };
        assert!(
            build_wire(&g).is_empty(),
            "awaiting approval renders as a card, not a row"
        );
        // Once no longer blocked, the same entry renders as a row.
        g.detail.as_mut().unwrap().items[0].blocked_reason = None;
        let wire = build_wire(&g);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["agent"], "Orchestrator");
    }

    #[test]
    fn live_and_pending_trail_the_wire() {
        let mut g = group_with(vec![msg(1, "owner", "all", "first")]);
        g.pending_send = Some(msg(2, "owner", "all", "second (optimistic)"));
        g.live.insert(
            "chat-9".to_string(),
            crate::group::GroupLive {
                chat_id: "chat-9".to_string(),
                label: "member:maya".to_string(),
                started_at: 1_700_000_100.0,
                text: "streaming words".to_string(),
                ..Default::default()
            },
        );
        let wire = build_wire(&g);
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[1]["type"], "user");
        assert_eq!(wire[1]["text"], "second (optimistic)");
        assert_eq!(wire[2]["type"], "assistant");
        assert_eq!(wire[2]["agent"], "Maya");
        assert_eq!(wire[2]["content"][0]["text"], "**Maya**\n\nstreaming words");
        assert!(
            wire[2]["time"].get("completed").is_none(),
            "live rows stream"
        );
        // The you filter hides member liveness.
        g.filter = "you".to_string();
        let wire = build_wire(&g);
        assert!(wire.iter().all(|m| m["type"] == "user"), "{wire:?}");
    }

    #[test]
    fn sync_caches_and_only_rebuilds_on_change() {
        let mut g = group_with(vec![msg(1, "owner", "all", "hello")]);
        assert!(sync(&mut g), "first sync builds");
        let first = g.canonical_transcript.clone().unwrap();
        assert!(!sync(&mut g), "unchanged inputs keep the cache");
        assert!(Rc::ptr_eq(&first, g.canonical_transcript.as_ref().unwrap()));
        g.detail.as_mut().unwrap().messages[0].body = "edited".to_string();
        assert!(sync(&mut g), "body edits rebuild");
        assert!(!Rc::ptr_eq(
            &first,
            g.canonical_transcript.as_ref().unwrap()
        ));
    }

    #[test]
    fn reply_quote_registers_on_the_user_row() {
        let mut reply = msg(2, "owner", "supervisor", "sounds good");
        reply.reply_to = Some(1);
        let g = group_with(vec![
            msg(1, "member:maya", "owner", "the original report text"),
            reply,
        ]);
        let _ = build_wire(&g);
        let comments = opencode_kit::model::user_comments("proj-1:message-2");
        assert_eq!(comments.len(), 1, "quote registered: {comments:?}");
        match &comments[0] {
            opencode_kit::model::PromptComment::Quote(q) => {
                assert_eq!(q.text, "the original report text");
                assert_eq!(q.source_label(), Some("Maya"));
            }
            other => panic!("expected a quote comment, got {other:?}"),
        }
    }
}
