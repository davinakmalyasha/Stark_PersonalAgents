//! OpenCode's turn projection for the home transcript.
//!
//! `fold_turn_runs` mirrors `session-view::turns::fold_with` with its default
//! Compact detail: thoughts and ordinary calls group, subagent calls stand
//! alone, and commentary/answers are separate text blocks. `TraceAccordion`
//! supplies the one Stark `Worked for …` header around the whole turn.

use rune::{row, text, El, TextStyle};

use super::home_ink;
use crate::stream_accum::{LiveToolEvent, StreamSegment, ToolStatus, TraceStep};
use crate::tool_labels;

fn style(size: f32, weight: f32) -> TextStyle {
    let mut s = TextStyle::new(size, weight);
    s.line_height = size * 1.45;
    s
}

pub(crate) fn chevron(size: f32, down: bool, color: rune::Color) -> rune::Shape {
    let p = if down {
        rune::Path::new()
            .move_to([6.0, 9.0])
            .line_to([12.0, 15.0])
            .line_to([18.0, 9.0])
    } else {
        rune::Path::new()
            .move_to([9.0, 18.0])
            .line_to([15.0, 12.0])
            .line_to([9.0, 6.0])
    };
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

#[allow(dead_code)] // native code-link row icon; the wasm branch returns early
pub(crate) fn tool_icon(kind: tool_labels::IconKind, size: f32, color: rune::Color) -> rune::Shape {
    // Only the file glyph is still constructed (canonical tool rows); the
    // per-family lucide set retired with the legacy trace renderer.
    let paths: &[&str] = match kind {
        tool_labels::IconKind::File => &[
            "M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z",
            "M14 2v4a2 2 0 0 0 2 2h4",
            "M16 13H8",
            "M16 17H8",
        ],
    };
    crate::icons::lucide(paths, size, 2.0, color)
}

pub(super) fn project_steps(steps: &[TraceStep]) -> Vec<StreamSegment> {
    let mut out = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if step.child_id.is_some() {
            continue;
        }
        if matches!(step.kind.as_str(), "tool" | "command") {
            out.push(StreamSegment::Tool {
                ev: Box::new(LiveToolEvent {
                    id: if step.id.is_empty() {
                        format!("step-{index}")
                    } else {
                        step.id.clone()
                    },
                    name: if step.tool_name.is_empty() {
                        step.title.clone()
                    } else {
                        step.tool_name.clone()
                    },
                    args: None,
                    status: ToolStatus::Completed,
                    ok: Some(!step.is_error),
                    ms: None,
                    preview: Some(step.content.clone()).filter(|s| !s.trim().is_empty()),
                    agent: Some(step.agent.clone()).filter(|s| !s.is_empty()),
                    children: Vec::new(),
                    child_session: None,
                    background_status: None,
                    metadata: None,
                }),
            });
        } else if !step.content.trim().is_empty() {
            out.push(StreamSegment::Text {
                text: step.content.clone(),
                agent: None,
            });
        }
    }
    out
}

/// The reference UI `ThinkingPlaceholder`. Kept for hosts/tests that still
/// mount a standalone placeholder; the live transcript now uses
/// [`live_status_lane`].
#[allow(dead_code)]
pub(super) fn thinking_placeholder(key: &str) -> El {
    let mut dots = row().items_center().gap(2.0).ml(2.0);
    for (n, delay) in [0.0, 0.14, 0.28].into_iter().enumerate() {
        dots = dots.child(
            rune::el()
                .key(format!("{key}-think-dot-{n}"))
                .size(4.0, 4.0)
                .radius(2.0)
                .fill(home_ink("#71717a"))
                .looping(rune::LoopSpec::opacity(1.1, delay, 0.28, 1.0)),
        );
    }
    row()
        .key(format!("{key}-thinking"))
        .items_center()
        .gap(8.0)
        .transition(crate::motion::fade_in(crate::motion::FADE))
        .mb(8.0)
        .child(
            rune::el()
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(home_ink("#a1a1aa"))
                .looping(rune::LoopSpec::opacity(1.3, 0.0, 0.25, 1.0)),
        )
        .child(
            text("Thinking".to_string())
                .font(style(13.0, 400.0))
                .color(home_ink("#71717a")),
        )
        .child(dots)
}
