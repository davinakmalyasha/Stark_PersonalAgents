//! OpenCode's turn projection for the home transcript.
//!
//! `fold_turn_runs` mirrors `session-view::turns::fold_with` with its default
//! Compact detail: thoughts and ordinary calls group, subagent calls stand
//! alone, and commentary/answers are separate text blocks. `TraceAccordion`
//! supplies the one Stark `Worked for …` header around the whole turn.

use rune::{col, row, text, Easing, El, TextStyle};

use super::{
    home_icon_copy, home_ink, home_rgba, md_render, RowData, Thread, TranscriptHost, TurnRun,
};
use crate::stream_accum::{
    LiveToolEvent, RetryNotice, RunStatusNotice, StreamSegment, ToolStatus, TraceStep,
};
use crate::tool_labels;

fn style(size: f32, weight: f32) -> TextStyle {
    let mut s = TextStyle::new(size, weight);
    s.line_height = size * 1.45;
    s
}

fn mono(size: f32, weight: f32) -> TextStyle {
    let mut s = TextStyle::new(size, weight).mono();
    s.line_height = size * 1.5;
    s
}

fn icon_box(size: f32, shape: rune::Shape) -> El {
    rune::el().size(size, size).inert().shape(shape)
}

/// Lucide `Loader2` as a three-quarter arc.
fn loader(size: f32, color: rune::Color) -> rune::Shape {
    const K: f32 = 4.971;
    let p = rune::Path::new()
        .move_to([12.0, 3.0])
        .cubic_to([12.0 + K, 3.0], [21.0, 12.0 - K], [21.0, 12.0])
        .cubic_to([21.0, 12.0 + K], [12.0 + K, 21.0], [12.0, 21.0])
        .cubic_to([12.0 - K, 21.0], [3.0, 12.0 + K], [3.0, 12.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

fn spinner(size: f32, color: rune::Color, period: f64) -> El {
    icon_box(size, loader(size, color)).looping(rune::LoopSpec::rotation(period))
}

fn check_circle(size: f32, color: rune::Color) -> rune::Shape {
    const K: f32 = 5.0;
    let circle = rune::Path::new()
        .move_to([12.0, 2.0])
        .cubic_to([12.0 + K, 2.0], [22.0, 12.0 - K], [22.0, 12.0])
        .cubic_to([22.0, 12.0 + K], [12.0 + K, 22.0], [12.0, 22.0])
        .cubic_to([12.0 - K, 22.0], [2.0, 12.0 + K], [2.0, 12.0])
        .cubic_to([2.0, 12.0 - K], [12.0 - K, 2.0], [12.0, 2.0])
        .close()
        .move_to([8.0, 12.0])
        .line_to([11.0, 15.0])
        .line_to([16.0, 9.0]);
    rune::Shape::new()
        .stroke_path(
            &circle,
            crate::lucide_stroke(size),
            rune::LineCap::Round,
            color,
        )
        .view_box(24.0, 24.0)
}

/// The disclosure triangle points right while shut and down while open,
/// matching opencode-rune's `Collapsible.Arrow`. It is one glyph rotated a
/// quarter turn, so opening and closing spring instead of swapping shapes.
fn rotating_chevron(size: f32, open: bool, color: rune::Color, hover: rune::Color) -> El {
    rune::el()
        .size(size, size)
        .inert()
        .rotate(if open {
            std::f32::consts::FRAC_PI_2
        } else {
            0.0
        })
        .rotate_motion(crate::motion::ROTATE)
        .child(crate::motion::hover_icon(
            size,
            chevron(size, false, color),
            chevron(size, false, hover),
        ))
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

pub(crate) fn tool_icon(kind: tool_labels::IconKind, size: f32, color: rune::Color) -> rune::Shape {
    // Lucide geometry per tool family, so the trace reads like the action
    // instead of a generic wrench for everything.
    let paths: &[&str] = match kind {
        tool_labels::IconKind::Terminal => &["m4 17 6-6-6-6", "M12 19h8"],
        tool_labels::IconKind::Search => &[
            "m21 21-4.34-4.34",
            "M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16z",
        ],
        tool_labels::IconKind::Folder => &[
            "M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z",
        ],
        tool_labels::IconKind::File => &[
            "M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z",
            "M14 2v4a2 2 0 0 0 2 2h4",
            "M16 13H8",
            "M16 17H8",
        ],
        tool_labels::IconKind::FileEdit => &[
            "M12.5 22H18a2 2 0 0 0 2-2v-7",
            "M18.4 2.6a2.1 2.1 0 0 1 3 3L9 17l-4 1 1-4Z",
        ],
        tool_labels::IconKind::Globe => &[
            "M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20z",
            "M2 12h20",
            "M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z",
        ],
        tool_labels::IconKind::Bot => &[
            "M12 8V4H8",
            "M4 8h16a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2Z",
            "M2 14h2",
            "M20 14h2",
            "M15 13v2",
            "M9 13v2",
        ],
        tool_labels::IconKind::Database => &[
            "M12 8c-4.97 0-9-1.34-9-3s4.03-3 9-3 9 1.34 9 3-4.03 3-9 3Z",
            "M3 5v14c0 1.66 4.03 3 9 3s9-1.34 9-3V5",
            "M3 12c0 1.66 4.03 3 9 3s9-1.34 9-3",
        ],
        tool_labels::IconKind::Clock => &[
            "M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20z",
            "M12 6v6l4 2",
        ],
        tool_labels::IconKind::Checklist => &[
            "m3 17 2 2 4-4",
            "m3 7 2 2 4-4",
            "M13 6h8",
            "M13 12h8",
            "M13 18h8",
        ],
        tool_labels::IconKind::GitBranch => &[
            "M6 3v12",
            "M18 9a3 3 0 1 0 0-6 3 3 0 0 0 0 6z",
            "M6 21a3 3 0 1 0 0-6 3 3 0 0 0 0 6z",
            "M18 9a9 9 0 0 1-9 9",
        ],
        tool_labels::IconKind::House => &[
            "M15 21v-8a1 1 0 0 0-1-1h-4a1 1 0 0 0-1 1v8",
            "M3 10a2 2 0 0 1 .709-1.528l7-5.999a2 2 0 0 1 2.582 0l7 5.999A2 2 0 0 1 21 10v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z",
        ],
        tool_labels::IconKind::Message => &[
            "M7.9 20A9 9 0 1 0 4 16.1L2 22Z",
            "M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3",
            "M12 17h.01",
        ],
        tool_labels::IconKind::Sparkles => &[
            "m12 3-1.9 5.8a2 2 0 0 1-1.287 1.288L3 12l5.8 1.9a2 2 0 0 1 1.288 1.287L12 21l1.9-5.8a2 2 0 0 1 1.287-1.288L21 12l-5.8-1.9a2 2 0 0 1-1.288-1.287Z",
        ],
        tool_labels::IconKind::Wrench => &[
            "M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z",
        ],
    };
    crate::icons::lucide(paths, size, 2.0, color)
}

fn toggle_tool<S: TranscriptHost + 'static>(
    s: &mut S,
    which: Thread,
    row_key: &str,
    item_key: &str,
    default_open: bool,
) {
    let thread = s.thread_mut(which);
    if let Some(row) = thread.rows.iter_mut().find(|row| row.key == row_key) {
        let open = row.tool_open.get(item_key).copied().unwrap_or(default_open);
        row.tool_open.insert(item_key.to_string(), !open);
        return;
    }
    // Drill rows own the same per-group open map (the drill renders through
    // The host, so its toggles resolve here too).
    if let Some(drill) = thread.active_subagent.as_mut() {
        if let Some(row) = drill.rows.iter_mut().find(|row| row.key == row_key) {
            let open = row.tool_open.get(item_key).copied().unwrap_or(default_open);
            row.tool_open.insert(item_key.to_string(), !open);
        }
    }
}

/// One step of an opencode-style turn. The turn projects these into
/// `BlockView`s exactly as `session-view::turns::fold_with` does with its
/// default Compact detail: thoughts and ordinary calls group, subagent calls
/// stand alone, and commentary/answers are text blocks.
enum StepView<'a> {
    Thought {
        text: &'a str,
        ms: Option<u64>,
        live: bool,
        index: usize,
    },
    Tool(&'a LiveToolEvent),
}

/// Follows `vendor/opencode/packages/desktop/crates/session-view/src/subagent_card.rs`.
/// Client-only derivation: server never writes `Steered`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubagentState {
    Running,
    Done,
    Failed,
    /// A later call to the same agent took over while this one's work was
    /// under way (`calls.rs:62-67`).
    Steered,
}

impl SubagentState {
    /// Fallback derivation (never yields `Steered`): `from_status`.
    pub(super) fn from_tool_status(status: crate::stream_accum::ToolStatus) -> Self {
        match status {
            crate::stream_accum::ToolStatus::Pending | crate::stream_accum::ToolStatus::Running => {
                SubagentState::Running
            }
            crate::stream_accum::ToolStatus::Error => SubagentState::Failed,
            crate::stream_accum::ToolStatus::Completed => SubagentState::Done,
        }
    }

    pub(super) fn word(self) -> &'static str {
        match self {
            SubagentState::Running => "Running",
            SubagentState::Done => "Completed",
            SubagentState::Failed => "Failed",
            SubagentState::Steered => "Steered",
        }
    }
}

enum BlockView<'a> {
    Group {
        key: String,
        steps: Vec<StepView<'a>>,
    },
    Text {
        key: String,
        text: &'a str,
    },
    Subagent {
        event: &'a LiveToolEvent,
        child: Option<&'a crate::stream_accum::ChildRef>,
        index: usize,
        /// True when a later call to the same child exists in this turn and
        /// this call is not the newest one for that child (`calls.rs`).
        steered: bool,
    },
}

impl<'a> BlockView<'a> {
    fn child_id(&self) -> String {
        match self {
            BlockView::Subagent { event, child, .. } => {
                if let Some(child) = child {
                    let id = child.chat_id.trim();
                    if !id.is_empty() {
                        return id.to_string();
                    }
                }
                event
                    .child_session
                    .clone()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            }
            _ => String::new(),
        }
    }
}

fn flush_group<'a>(
    out: &mut Vec<BlockView<'a>>,
    group: &mut Vec<StepView<'a>>,
    key: &mut Option<String>,
) {
    if group.is_empty() {
        *key = None;
        return;
    }
    let key = key.take().unwrap_or_else(|| "group".to_string());
    out.push(BlockView::Group {
        key,
        steps: std::mem::take(group),
    });
}

/// Project the runs of one user turn into opencode-rune's default timeline
/// blocks. Text that `present_stream` left in `activity` is commentary before
/// the run's last call; `final_text` is the run's answer. Commentary and
/// answers are separate text blocks; they are never relabelled as "Update".
fn fold_turn_runs<'a>(row_key: &str, runs: &'a [TurnRun], is_active: bool) -> Vec<BlockView<'a>> {
    let mut out = Vec::new();
    let mut group: Vec<StepView<'a>> = Vec::new();
    let mut group_key: Option<String> = None;
    let mut block_index = 0usize;
    let mut thought_index = 0usize;
    let last_run = runs.len().saturating_sub(1);
    for (run_index, run) in runs.iter().enumerate() {
        let owner = run_index == last_run;
        for (step_index, segment) in run.activity.iter().enumerate() {
            match segment {
                StreamSegment::Reasoning { text, ms, .. } => {
                    let live = is_active
                        && owner
                        && step_index + 1 == run.activity.len()
                        && run.final_text.trim().is_empty();
                    group.push(StepView::Thought {
                        text,
                        ms: *ms,
                        live,
                        index: thought_index,
                    });
                    thought_index += 1;
                }
                StreamSegment::Tool { ev } if tool_labels::is_delegation(&ev.name) => {
                    flush_group(&mut out, &mut group, &mut group_key);
                    if ev.children.is_empty() {
                        out.push(BlockView::Subagent {
                            event: ev,
                            child: None,
                            index: block_index,
                            steered: false,
                        });
                        block_index += 1;
                    } else {
                        for child in &ev.children {
                            out.push(BlockView::Subagent {
                                event: ev,
                                child: Some(child),
                                index: block_index,
                                steered: false,
                            });
                            block_index += 1;
                        }
                    }
                }
                StreamSegment::Tool { ev } => {
                    if group_key.is_none() {
                        group_key = Some(format!("tools-{}", ev.id));
                    }
                    group.push(StepView::Tool(ev));
                }
                StreamSegment::Text { text, .. } => {
                    flush_group(&mut out, &mut group, &mut group_key);
                    out.push(BlockView::Text {
                        key: format!("{row_key}-text-{block_index}"),
                        text,
                    });
                    block_index += 1;
                }
            }
        }
        // The owner's answer is the turn's final response and stays outside
        // this trace. Earlier runs keep their own answer, exactly like
        // opencode-rune's `Entry::Idle` runs.
        if !owner && !run.final_text.trim().is_empty() {
            flush_group(&mut out, &mut group, &mut group_key);
            out.push(BlockView::Text {
                key: format!("{row_key}-text-{block_index}"),
                text: run.final_text.as_str(),
            });
            block_index += 1;
        }
    }
    flush_group(&mut out, &mut group, &mut group_key);
    // Steered derivation (client-only, `calls.rs`): a subagent block is
    // superseded when a later call in this turn names the same child and
    // this call's own tool status is not `Error` (an error ended it; the
    // end-time window check upstream decides Done/Failed when the child
    // observably ended first, which needs live end logs this fold lacks —
    // the child-truth check in `subagent_row` still wins at render time).
    let child_ids: Vec<String> = out.iter().map(|block| block.child_id()).collect();
    for i in 0..out.len() {
        if child_ids[i].is_empty() {
            continue;
        }
        let mut steered = false;
        for j in (i + 1)..out.len() {
            if child_ids[j] == child_ids[i] {
                if let BlockView::Subagent { event, .. } = &out[i] {
                    if event.status != crate::stream_accum::ToolStatus::Error {
                        steered = true;
                    }
                }
                break;
            }
        }
        if steered {
            if let BlockView::Subagent { steered, .. } = &mut out[i] {
                *steered = true;
            }
        }
    }
    out
}

fn all_thoughts(steps: &[StepView<'_>]) -> bool {
    !steps.is_empty()
        && steps
            .iter()
            .all(|step| matches!(step, StepView::Thought { .. }))
}

/// "4s", "1m 5s": the thought row's own duration, like opencode-rune's
/// `turns::elapsed` for the turn header.
fn thought_duration(ms: u64) -> String {
    let secs = ((ms as f64) / 1000.0).round().max(1.0) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

#[allow(clippy::too_many_arguments)]
fn thought_row<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    row_key: &str,
    body: &str,
    ms: Option<u64>,
    live: bool,
    index: usize,
    data: &RowData,
) -> El {
    let key = format!("{row_key}-reasoning-{index}");
    let default_open = live;
    let open = data.tool_open.get(&key).copied().unwrap_or(default_open);
    let header_key = format!("{key}-label");
    let label = if live {
        "Thinking".to_string()
    } else if let Some(ms) = ms {
        format!("Thought for {}", thought_duration(ms))
    } else {
        "Thought".to_string()
    };
    let label_style = TextStyle::new(13.0, 500.0).lh(20.0);
    let mut header = row()
        .key(header_key.clone())
        .role("button")
        .focusable(true)
        .expanded(open)
        .label(label.clone())
        .focus_ring(1.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
        .w_full()
        .min_w(0.0)
        .h(28.0)
        .items_center()
        .gap(6.0)
        .radius(4.0)
        .hover(home_rgba(255.0, 255.0, 255.0, 0.045))
        .hover_group()
        .on_press({
            let row_key = row_key.to_string();
            let item_key = key.clone();
            move |s: &mut S, tx: &mut rune::Tx| {
                toggle_tool(s, which, &row_key, &item_key, default_open);
                tx.keep_on_screen(header_key.clone());
            }
        });
    header = if live {
        header.child(shimmer_label(
            &format!("{key}-thinking"),
            "Thinking",
            label_style,
        ))
    } else {
        header.child(
            text(label)
                .font(label_style)
                .color(home_ink("#b9bcc4"))
                .group_color(home_ink("#e4e4e7")),
        )
    };
    header = header.child(rotating_chevron(
        13.0,
        open,
        home_ink("#6f727b"),
        home_ink("#c9cbd2"),
    ));
    let mut thought = col()
        .key(format!("{row_key}-reasoning-{index}"))
        .w_full()
        .max_w(820.0)
        .transition(crate::motion::fade_in(crate::motion::FADE))
        .py(3.0)
        .child(header);
    if open {
        thought = thought.child(
            col()
                .key(format!("{row_key}-reasoning-{index}-body"))
                .mt(2.0)
                .pb(4.0)
                .child(md_render::render_body_compact::<S>(
                    s,
                    which,
                    &format!("{row_key}-reasoning-{index}"),
                    body,
                    "#a1a1aa",
                    12.5,
                )),
        );
    }
    thought
}

fn thoughts_block<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    row_key: &str,
    steps: &[StepView<'_>],
    data: &RowData,
) -> El {
    let mut parts = Vec::new();
    let mut ms = 0u64;
    let mut timed = true;
    let mut live = false;
    let mut first = 0usize;
    for step in steps {
        let StepView::Thought {
            text,
            ms: took,
            live: streaming,
            index: thought_index,
        } = step
        else {
            continue;
        };
        if parts.is_empty() {
            first = *thought_index;
        }
        parts.push(*text);
        match took {
            Some(took) => ms = ms.saturating_add(*took),
            None => timed = false,
        }
        live |= *streaming;
    }
    let body = parts.join("\n\n");
    thought_row(
        s,
        which,
        row_key,
        &body,
        timed.then_some(ms),
        live,
        first,
        data,
    )
}

fn text_block<S: TranscriptHost + 'static>(s: &S, which: Thread, key: &str, text: &str) -> El {
    col()
        .key(key.to_string())
        .w_full()
        .max_w(820.0)
        .py(4.0)
        .child(md_render::render_body_compact::<S>(
            s, which, key, text, "#c9cbd2", 13.0,
        ))
}

#[allow(clippy::too_many_arguments)]
fn tool_group<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    row_key: &str,
    group_key: &str,
    steps: &[StepView<'_>],
    data: &RowData,
    is_active: bool,
) -> El {
    let tools: Vec<&LiveToolEvent> = steps
        .iter()
        .filter_map(|step| match step {
            StepView::Tool(event) => Some(*event),
            _ => None,
        })
        .collect();
    let names: Vec<&str> = tools.iter().map(|event| event.name.as_str()).collect();
    let title = tool_labels::group_title(&names);
    let title = if title.trim().is_empty() {
        "Activity".to_string()
    } else {
        title
    };
    let default_open = is_active;
    let open = data
        .tool_open
        .get(group_key)
        .copied()
        .unwrap_or(default_open);
    let header_key = format!("{row_key}-{group_key}-head");
    let mut header = row()
        .key(header_key.clone())
        .role("button")
        .focusable(true)
        .label(format!("{title} details"))
        .focus_ring(1.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
        .w_full()
        .items_center()
        .gap(7.0)
        .px(7.0)
        .py(7.0)
        .radius(7.0)
        .hover(home_rgba(255.0, 255.0, 255.0, 0.045))
        .hover_group()
        .on_press({
            let row_key = row_key.to_string();
            let item_key = group_key.to_string();
            let header_key = header_key.clone();
            move |s: &mut S, tx: &mut rune::Tx| {
                toggle_tool(s, which, &row_key, &item_key, default_open);
                tx.keep_on_screen(header_key.clone());
            }
        })
        .child(icon_box(
            13.0,
            tool_icon(tool_labels::IconKind::Wrench, 13.0, home_ink("#aeb1b9")),
        ))
        .child(
            text(title)
                .key(format!("{row_key}-{group_key}-title"))
                .font(style(15.0, 600.0))
                .color(home_ink("#d3d4d9"))
                .group_color(home_ink("#e2e2e5"))
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    if tools.len() > 1 {
        header = header.child(
            text(format!("{} actions", tools.len()))
                .font(style(11.0, 400.0))
                .color(home_ink("#777b85")),
        );
    }
    let any_running = tools.iter().any(|event| event.status.is_running());
    let any_failed = tools.iter().any(|event| event.ok == Some(false));
    let (state, state_ink) = if any_running {
        ("Running", home_ink("#b8bdc4"))
    } else if any_failed {
        ("Failed", home_ink("#fca5a5"))
    } else {
        ("Completed", home_ink("#747781"))
    };
    header = header.child(
        text(state.to_string())
            .key(format!("{row_key}-{group_key}-state"))
            .font(style(11.0, 400.0))
            .color(state_ink),
    );
    header = header.child(rotating_chevron(
        14.0,
        open,
        home_ink("#747781"),
        home_ink("#c9cbd2"),
    ));
    if open {
        header = header.sticky_top(0.0).fill(super::bg());
    }
    let mut group = col()
        .key(format!("{row_key}-{group_key}"))
        .min_w(0.0)
        .transition(crate::motion::trace_group_enter())
        .child(header);
    if open {
        let mut body = col()
            .key(format!("{row_key}-{group_key}-body"))
            .gap(2.0)
            .mt(1.0)
            .mb(5.0)
            .ml(13.0)
            .pl(14.0)
            .py(2.0);
        for step in steps {
            match step {
                StepView::Thought {
                    text,
                    ms,
                    live,
                    index: thought_index,
                } => {
                    body = body.child(thought_row(
                        s,
                        which,
                        row_key,
                        text,
                        *ms,
                        *live,
                        *thought_index,
                        data,
                    ));
                }
                StepView::Tool(event) => {
                    body = body.child(tool_event_detail::<S>(
                        s,
                        which,
                        row_key,
                        event,
                        &data.tool_open,
                        is_active,
                    ));
                }
            }
        }
        group = group.child(body);
    }
    group
}

/// The turn timeline: one projection of every run between two user prompts,
/// following opencode-rune's default Compact detail. The caller owns the one
/// `Worked for …` header.
pub(super) fn turn_timeline<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    row_key: &str,
    runs: &[TurnRun],
    is_active: bool,
    data: &RowData,
) -> El {
    let blocks = fold_turn_runs(row_key, runs, is_active);
    if blocks.is_empty() {
        return col().key(format!("{row_key}-activity-empty"));
    }
    let mut list = col()
        .key(format!("{row_key}-activity"))
        .w_full()
        .max_w(820.0)
        .gap(5.0)
        .mb(11.0);
    for block in &blocks {
        match block {
            BlockView::Group { steps, .. } if all_thoughts(steps) => {
                list = list.child(thoughts_block::<S>(s, which, row_key, steps, data));
            }
            BlockView::Group { key, steps } => {
                list = list.child(tool_group::<S>(
                    s, which, row_key, key, steps, data, is_active,
                ));
            }
            BlockView::Text { key, text } => {
                list = list.child(text_block::<S>(s, which, key, text));
            }
            BlockView::Subagent {
                event,
                child,
                index,
                steered,
            } => {
                list = list.child(subagent_row_steered::<S>(
                    s, which, event, *child, is_active, *index, *steered,
                ));
            }
        }
    }
    list
}

fn tool_event_detail<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    row_key: &str,
    event: &LiveToolEvent,
    open_map: &std::collections::HashMap<String, bool>,
    is_active: bool,
) -> El {
    if tool_labels::is_delegation(&event.name) {
        if event.children.is_empty() {
            return subagent_row::<S>(s, which, event, None, is_active, 0);
        }
        let mut cards = col()
            .key(format!("{row_key}-{}", event.id))
            .gap(2.0)
            .w_full();
        for (index, child) in event.children.iter().enumerate() {
            cards = cards.child(subagent_row::<S>(
                s,
                which,
                event,
                Some(child),
                is_active,
                index,
            ));
        }
        return cards;
    }
    let subject = tool_labels::primary_arg(event.args.as_deref());
    let verb = tool_labels::verb(&event.name);
    let status_label = if event.status.is_running() {
        "Running"
    } else if event.ok == Some(false) {
        "Failed"
    } else {
        "Completed"
    };
    let item_key = format!("call-{}", event.id);
    let open = open_map.get(&item_key).copied().unwrap_or(false);
    let has_details = event.args.is_some() || event.preview.is_some() || event.status.is_running();
    let mut title = row()
        .key(format!("{row_key}-{item_key}-row"))
        .role("button")
        .focusable(true)
        .label(format!(
            "{verb}{}{}",
            if subject.is_empty() { "" } else { " " },
            subject
        ))
        .focus_ring(1.0, 1.0, home_rgba(255.0, 255.0, 255.0, 0.65))
        .w_full()
        .items_center()
        .gap(7.0)
        .px(5.0)
        .py(4.0)
        .min_h(31.0)
        .radius(7.0)
        .hover(home_rgba(255.0, 255.0, 255.0, 0.045))
        .hover_group()
        .on_press({
            let row_key = row_key.to_string();
            let item_key = item_key.clone();
            move |s: &mut S| toggle_tool(s, which, &row_key, &item_key, false)
        })
        .child(icon_box(
            13.0,
            tool_icon(
                tool_labels::icon_kind(&event.name),
                13.0,
                home_ink("#8f949e"),
            ),
        ))
        .child(
            text(verb.to_string())
                .font(style(15.0, 500.0))
                .color(home_ink("#bfc1c8"))
                .group_color(home_ink("#ededf0")),
        );
    if !subject.is_empty() {
        title = title.child(
            text(subject)
                .font(mono(13.0, 500.0))
                .color(home_ink("#969aa4"))
                .group_color(home_ink("#ededf0"))
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }
    let status_icon = if event.status.is_running() {
        icon_box(13.0, loader(13.0, home_ink("#b8bdc4"))).looping(rune::LoopSpec::rotation(1.0))
    } else if event.ok == Some(false) {
        icon_box(13.0, crate::lucide_x(13.0, 2.0, home_ink("#a1a1aa")))
    } else {
        icon_box(13.0, check_circle(13.0, home_ink("#b8bdc4")))
    };
    title = title.child(status_icon);
    let status_ink = if event.status.is_running() {
        home_ink("#b8bdc4")
    } else if event.ok == Some(false) {
        home_ink("#fca5a5")
    } else {
        home_ink("#747781")
    };
    title = title.child(
        text(status_label.to_string())
            .font(style(11.0, 400.0))
            .color(status_ink),
    );
    if !event.status.is_running() && event.ms.is_some_and(|ms| ms > 0) {
        let ms = event.ms.unwrap_or(0);
        title = title.child(
            text(if ms >= 1000 {
                format!("{:.1}s", ms as f64 / 1000.0)
            } else {
                format!("{ms}ms")
            })
            .font(mono(11.0, 400.0))
            .color(home_ink("#747781")),
        );
    }
    if has_details {
        title = title.child(rotating_chevron(
            13.0,
            open,
            home_ink("#6f727b"),
            home_ink("#c9cbd2"),
        ));
    }
    let mut call = col()
        .key(format!("{row_key}-{item_key}"))
        .min_w(0.0)
        .radius(8.0);
    if open {
        call = call.fill(home_rgba(255.0, 255.0, 255.0, 0.017));
    }
    call = call.child(title);
    if open {
        call = call.child(tool_panel::<S>(
            s,
            which,
            &format!("{row_key}-{item_key}-panel"),
            event,
            status_label,
        ));
    }
    call
}

fn text_field(args: Option<&serde_json::Value>, keys: &[&str]) -> String {
    let Some(serde_json::Value::Object(map)) = args else {
        return String::new();
    };
    for key in keys {
        if let Some(value) = map.get(*key).and_then(|v| v.as_str()) {
            if !value.trim().is_empty() {
                return value.to_string();
            }
        }
    }
    String::new()
}

fn pretty_input(event: &LiveToolEvent) -> String {
    let Some(args) = event.args.as_deref() else {
        return String::new();
    };
    match serde_json::from_str::<serde_json::Value>(args) {
        Ok(value @ serde_json::Value::Object(_)) => {
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| args.to_string())
        }
        _ => args.trim().to_string(),
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: consume until a final byte in @..~
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: consume until BEL or ESC '\'.
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\u{7}' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\u{1b}';
                    }
                }
                _ => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn edit_diff(args: Option<&serde_json::Value>, tool: &str) -> Option<(String, String)> {
    let path = text_field(args, &["file_path", "path", "file"]);
    let filename = if path.is_empty() {
        "file".to_string()
    } else {
        path
    };
    if tool == "edit" || tool == "edit_file" {
        let old = text_field(args, &["old_string", "oldText", "old"]);
        let new = text_field(args, &["new_string", "newText", "new"]);
        if old.is_empty() && new.is_empty() {
            return None;
        }
        let old_lines: Vec<&str> = old.split('\n').collect();
        let new_lines: Vec<&str> = new.split('\n').collect();
        let mut lines = vec![
            format!("--- a/{filename}"),
            format!("+++ b/{filename}"),
            format!(
                "@@ -1,{} +1,{} @@",
                old_lines.len().max(1),
                new_lines.len().max(1)
            ),
        ];
        lines.extend(old_lines.iter().map(|line| format!("-{line}")));
        lines.extend(new_lines.iter().map(|line| format!("+{line}")));
        return Some((filename, lines.join("\n")));
    }
    if tool == "write" || tool == "write_file" {
        let content = text_field(args, &["content", "text", "body"]);
        if content.is_empty() {
            return None;
        }
        let lines: Vec<&str> = content.split('\n').collect();
        let mut out = vec![
            "--- /dev/null".to_string(),
            format!("+++ b/{filename}"),
            format!("@@ -0,0 +1,{} @@", lines.len()),
        ];
        out.extend(lines.iter().map(|line| format!("+{line}")));
        return Some((filename, out.join("\n")));
    }
    if tool == "apply_patch" || tool == "patch" {
        let patch = text_field(args, &["patch", "input", "diff"]);
        if patch.is_empty() || (!patch.contains("@@") && !patch.contains("---")) {
            return None;
        }
        return Some((filename, patch));
    }
    None
}

fn tool_panel<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    event: &LiveToolEvent,
    status: &str,
) -> El {
    let args_value = event
        .args
        .as_deref()
        .and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok());
    let args = args_value.as_ref();
    let output = strip_ansi(event.preview.as_deref().unwrap_or(""));
    let running = event.status.is_running();
    let diff = edit_diff(args, &event.name);
    let command = text_field(args, &["command", "cmd", "script"]);
    let path = text_field(args, &["file_path", "path", "file"]);

    let mut head = row()
        .key(format!("{key}-head"))
        .items_center()
        .gap(7.0)
        .min_h(29.0)
        .px(9.0)
        .py(5.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.07))
        .border_layout()
        .fill(home_rgba(255.0, 255.0, 255.0, 0.025))
        .child(
            text(event.name.clone())
                .font(mono(13.0, 500.0))
                .color(home_ink("#c9cbd2"))
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            text(status.to_uppercase())
                .font({
                    let mut st = TextStyle::new(10.5, 650.0);
                    st.line_height = 15.0;
                    st.tracking = 0.4;
                    st
                })
                .color(if event.ok == Some(false) {
                    home_ink("#a1a1aa")
                } else {
                    home_ink("#898d96")
                }),
        );
    let copy_text = if let Some((filename, diff)) = &diff {
        format!("{filename}\n\n{diff}")
    } else {
        [command.clone(), output.clone()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let copy_text = if copy_text.is_empty() {
        pretty_input(event)
    } else {
        copy_text
    };
    head = head.child(
        rune::el()
            .key(format!("{key}-copy"))
            .role("button")
            .focusable(true)
            .label("Copy tool details")
            .size(22.0, 22.0)
            .radius(5.0)
            .center()
            .hover(home_rgba(255.0, 255.0, 255.0, 0.07))
            .on_press(move |_: &mut S, tx: &mut rune::Tx| {
                tx.copy(copy_text.clone());
            })
            .child(icon_box(11.0, home_icon_copy(11.0, home_ink("#777b85")))),
    );
    // The copy control is keyboard/pointer inert in the headless shell only
    // when the app cannot reach a clipboard; in the real app the runtime
    // handles it through `on_press`. Keep the visual shape identical.
    let mut panel = col()
        .key(key)
        .w_full()
        .ml(19.0)
        .mt(2.0)
        .mb(7.0)
        .transition(crate::motion::tool_panel_enter())
        .radius(9.0)
        .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.09))
        .border_layout()
        .fill(home_ink("#0b0b0e"))
        .child(head);
    if let Some((filename, diff)) = diff {
        let mut body = col()
            .key(format!("{key}-diff"))
            .px(8.0)
            .py(8.0)
            .child(md_render::render_diff::<S>(s, which, key, &diff));
        if !output.trim().is_empty() {
            body = body.child(
                text(output)
                    .font(mono(13.0, 400.0))
                    .color(home_ink("#9b9ea7"))
                    .mt(6.0)
                    .px(8.0)
                    .py(7.0)
                    .radius(7.0)
                    .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.06))
                    .border_layout()
                    .fill(home_rgba(255.0, 255.0, 255.0, 0.018)),
            );
        }
        panel = panel.child(body);
        let _ = filename;
    } else if tool_labels::is_terminal(&event.name) {
        let mut body = col().key(format!("{key}-command-wrap")).gap(0.0).child(
            row()
                .items_start()
                .gap(7.0)
                .px(10.0)
                .py(8.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], home_rgba(255.0, 255.0, 255.0, 0.06))
                .border_layout()
                .fill(home_rgba(255.0, 255.0, 255.0, 0.018))
                .child(
                    text("$".to_string())
                        .font(mono(11.0, 500.0))
                        .color(home_ink("#6f727b")),
                )
                .child(
                    text(if command.is_empty() {
                        let desc = text_field(args, &["description"]);
                        if desc.is_empty() {
                            event.name.clone()
                        } else {
                            desc
                        }
                    } else {
                        command.clone()
                    })
                    .font(mono(13.0, 500.0))
                    .color(home_ink("#dfe0e4"))
                    .grow(1.0)
                    .min_w(0.0),
                ),
        );
        if event.args.is_some() && command.is_empty() {
            body = body.child(
                text(pretty_input(event))
                    .font(mono(13.0, 400.0))
                    .color(home_ink("#aeb1b8"))
                    .px(10.0)
                    .pt(7.0)
                    .pb(9.0),
            );
        }
        body = body.child(tool_output(&format!("{key}-output"), &output, running));
        panel = panel.child(body);
    } else {
        let mut body = col().key(format!("{key}-sections"));
        body = body.child(
            col()
                .child(
                    text("Input".to_string())
                        .font({
                            let mut st = TextStyle::new(9.0, 700.0);
                            st.line_height = 13.0;
                            st.tracking = 0.72;
                            st
                        })
                        .color(home_ink("#777b85"))
                        .px(10.0)
                        .pt(7.0),
                )
                .child(
                    text({
                        let pretty = pretty_input(event);
                        if pretty.is_empty() {
                            "—".to_string()
                        } else {
                            pretty
                        }
                    })
                    .font(mono(13.0, 400.0))
                    .color(home_ink("#aeb1b8"))
                    .px(10.0)
                    .pt(7.0)
                    .pb(9.0),
                ),
        );
        body = body.child(
            col()
                .child(
                    text(if path.is_empty() {
                        "Output".to_string()
                    } else {
                        format!("Output · {path}")
                    })
                    .font({
                        let mut st = TextStyle::new(9.0, 700.0);
                        st.line_height = 13.0;
                        st.tracking = 0.72;
                        st
                    })
                    .color(home_ink("#777b85"))
                    .px(10.0)
                    .pt(7.0),
                )
                .child(tool_output(&format!("{key}-output"), &output, running)),
        );
        panel = panel.child(body);
    }
    panel
}

fn tool_output(key: &str, output: &str, running: bool) -> El {
    if output.trim().is_empty() {
        return row()
            .items_center()
            .gap(6.0)
            .px(10.0)
            .py(9.0)
            .child(if running {
                spinner(12.0, home_ink("#747781"), 1.6)
            } else {
                rune::el()
            })
            .child(
                text(if running {
                    "Waiting for output…"
                } else {
                    "No output captured."
                })
                .font(style(11.5, 400.0))
                .color(home_ink("#747781")),
            );
    }
    col()
        .key(key)
        .max_h(300.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text(output.to_string())
                .font(mono(13.0, 400.0))
                .color(home_ink("#b9bcc4"))
                .px(10.0)
                .py(9.0),
        )
}

/// One subagent event, exactly as opencode-rune's `event_row::subagent` draws it:
/// a 28 pt line with a 3×10 status bar, the status word in the state's colour,
/// the agent name in muted text, and the task when one is named. It is not a
/// bordered card. A clickable row opens the child session.
fn subagent_state_for(
    event: &LiveToolEvent,
    background: bool,
    child_running: bool,
    child_failed: bool,
    child_ended_ok: bool,
    is_active: bool,
) -> SubagentState {
    // Client-only derivation, following `agent_rows::agent_run`:
    // Running while the child execution runs; the background tool part
    // completing ("running") never counts as Done. `Steered` is decided at
    // fold time (later call to the same child) and threaded via `BlockView`;
    // the row itself only applies priority Running > Failed > Done over
    // `Run::from_status` fallback.
    if child_running || background {
        return SubagentState::Running;
    }
    if child_failed
        || event.status == crate::stream_accum::ToolStatus::Error
        || event.ok == Some(false)
    {
        return SubagentState::Failed;
    }
    if child_ended_ok && is_active {
        return SubagentState::Running;
    }
    SubagentState::from_tool_status(event.status)
}

fn subagent_row<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    event: &LiveToolEvent,
    child: Option<&crate::stream_accum::ChildRef>,
    is_active: bool,
    index: usize,
) -> El {
    subagent_row_steered(s, which, event, child, is_active, index, false)
}

#[allow(clippy::too_many_arguments)]
fn subagent_row_steered<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    event: &LiveToolEvent,
    child: Option<&crate::stream_accum::ChildRef>,
    is_active: bool,
    index: usize,
    steered: bool,
) -> El {
    let (agent, title) = if let Some(child) = child {
        (
            child
                .agent_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "Agent".to_string()),
            child
                .label
                .clone()
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_default(),
        )
    } else {
        let (agent, task) = tool_labels::delegation_target(event.args.as_deref());
        let agent = if agent.trim().is_empty() {
            "Agent".to_string()
        } else {
            agent
        };
        let title = if task.trim().is_empty() {
            tool_labels::primary_arg(event.args.as_deref())
        } else {
            task
        };
        (agent, title)
    };
    let name = if agent.trim().eq_ignore_ascii_case("agent") {
        "Agent".to_string()
    } else {
        format!("{} Agent", agent.trim())
    };
    // opencode-rune `subagent_card::State`: Running while the child session
    // runs, not just while the tool call is active. Stark maps that to the
    // parent's `child_runs` (agent store + active run) plus an open drill.
    // Priority follows `agent_rows`: child liveness wins; the tool part's
    // own status only seeds the fallback (`FromStatus`).
    let child_id = child
        .map(|c| c.chat_id.as_str())
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
        .or_else(|| event.child_session.clone())
        .unwrap_or_default()
        .trim()
        .to_string();
    let (child_running, child_status) = if child_id.is_empty() {
        (false, String::new())
    } else {
        s.thread(which)
            .child_runs
            .get(&child_id)
            .cloned()
            .unwrap_or((false, String::new()))
    };
    let drill_running = s
        .thread(which)
        .active_subagent
        .as_ref()
        .is_some_and(|d| d.child_id.trim() == child_id && (d.child_running || d.loading));
    // A background subagent tool part completes with `metadata.status ==
    // "running"` while the child execution continues (`subagent.ts:190-194`,
    // `events.rs:65-76`): that is `Started`, never `Done`.
    let background = event.background_status.as_deref() == Some("running");
    let child_failed = child_status == "failed" || child_status == "cancelled";
    let child_ended_ok =
        !child_id.is_empty() && !child_running && !child_status.is_empty() && !child_failed;
    // Steered: a later call to the same child took over. Derived at fold
    // time (see `fold_turn_runs`); here we only honour it when the caller
    // marked this block (`steered` is threaded through `BlockView` below).
    // Steered wins over the fallback when the fold marked this block and
    // the child observably did not end failed/ok first (`calls.rs:62-67`):
    // a failed child stays Failed even when a later call superseded it.
    let state = if steered && !child_failed {
        SubagentState::Steered
    } else {
        subagent_state_for(
            event,
            background,
            child_running || drill_running,
            child_failed,
            child_ended_ok,
            is_active,
        )
    };
    let (status, ink) = match state {
        SubagentState::Failed => ("Failed", home_ink("#fca5a5")),
        SubagentState::Running => ("Running", home_ink("#8b8e97")),
        SubagentState::Done => ("Completed", home_ink("#86efac")),
        SubagentState::Steered => ("Steered", home_ink("#fbbf24")),
    };
    let _ = state.word();
    let said = [status, name.as_str(), title.as_str()]
        .iter()
        .filter(|word| !word.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let mut line = row()
        .key(format!("{}-delegation-{index}", event.id))
        .h(28.0)
        .gap(8.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .label(said)
        .child(
            row()
                .key("status")
                .gap(6.0)
                .center_y()
                .child(rune::el().key("bar").size(3.0, 10.0).radius(1.5).fill(ink))
                .child(
                    text(status.to_string())
                        .key("word")
                        .font(style(12.0, 500.0))
                        .color(ink),
                ),
        )
        .child(
            text(name.clone())
                .key("subagent-agent")
                .font(style(13.0, 400.0))
                .color(home_ink("#a1a1aa")),
        );
    if !title.trim().is_empty() {
        line = line.child(
            text(title.clone())
                .key("title")
                .font(style(13.0, 400.0))
                .color(home_ink("#e4e4e7"))
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }
    if let Some(child) = child.filter(|child| !child.chat_id.trim().is_empty()) {
        let child_id = child.chat_id.clone();
        let label = if title.trim().is_empty() {
            name.clone()
        } else {
            title.clone()
        };
        let workspace = child.workspace_id.clone();
        line = line
            .role("link")
            .focusable(true)
            .radius(4.0)
            .focus_ring(1.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.65))
            .on_press(move |s: &mut S| {
                super::open_subagent(s.thread_mut(which), &child_id, &label, workspace.as_deref());
            });
    } else {
        line = line.role("group");
    }
    row().w_full().child(line)
}

/// Completed trace accordion. Live rows render no completed shell.
pub(super) fn trace_accordion<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    r: &RowData,
) -> El {
    let duration = if r.duration.is_empty() || r.duration == "active" {
        "Worked for a few seconds".to_string()
    } else if let Ok(seconds) = r.duration.trim_end_matches('s').parse::<u64>() {
        format!("Worked for {seconds}s")
    } else {
        format!("Worked for {}", r.duration)
    };
    let open = r.trace_open;
    // `.trace-collapsible` opacity is `.18s ease` in both directions. Rune
    // paints presence exits outside ancestor clips, so this body never uses
    // presence: the frame clock drives one normal opacity value for open and
    // close, and the closing body collapses inside its own clip.
    let now = crate::rune_transcript::frame_millis();
    let anim_t = r
        .trace_anim_at
        .map(|at| {
            let t = (now.saturating_sub(at) as f32 / 180.0).clamp(0.0, 1.0);
            Easing::cubic(0.25, 0.1, 0.25, 1.0).eval(t)
        })
        .unwrap_or(1.0);
    let closing = !open && r.trace_anim_at.is_some() && anim_t < 1.0;
    let body_opacity = if open { anim_t } else { 1.0 - anim_t };
    let close_t = anim_t;
    let header = row()
        .key(format!("{}-trace-head", r.key))
        .role("button")
        .focusable(true)
        .label(format!("{duration} activity details"))
        .focus_ring(1.0, 2.0, home_rgba(255.0, 255.0, 255.0, 0.7))
        .w_full()
        .h(42.0)
        .items_center()
        .gap(7.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], home_ink("#ffffff16"))
        .border_layout()
        .hover(home_rgba(255.0, 255.0, 255.0, 0.04))
        .hover_group()
        .on_press({
            let key = r.key.clone();
            move |s: &mut S| {
                let now = crate::rune_transcript::frame_millis();
                let thread = s.thread_mut(which);
                if let Some(row) = thread.rows.iter_mut().find(|row| row.key == key) {
                    if row.trace_open {
                        row.trace_open = false;
                        row.trace_anim_at = Some(now);
                    } else {
                        row.trace_open = true;
                        row.trace_anim_at = Some(now);
                    }
                }
            }
        })
        .child(
            text(duration)
                .font({
                    let mut style = TextStyle::new(13.0, 500.0);
                    style.line_height = 19.5;
                    style.tracking = 0.065;
                    style
                })
                .color(home_ink("#a4a4ad"))
                .group_color(home_ink("#d5d5da")),
        )
        .child(rotating_chevron(
            14.0,
            open,
            home_ink("#71717a"),
            home_ink("#d5d5da"),
        ));
    let mut shell = col()
        .key(format!("{}-trace", r.key))
        .w_full()
        .mt(8.0)
        .mb(22.0)
        .transition(crate::motion::trace_enter())
        .child(header);
    // Header inline margin (14 open / 0 closed) + collapsible top 9. While
    // closing, the margin rides the same eased clock as the body so the two
    // cannot drift; on open it keeps the 180 ms layout spring.
    if closing {
        shell = shell.child(
            rune::el()
                .h(23.0 - 14.0 * close_t)
                .motion(rune::Spring::NONE),
        );
    } else {
        shell = shell.child(
            rune::el()
                .h(if open { 23.0 } else { 9.0 })
                .motion(crate::motion::TRACE_BODY),
        );
    }
    if open || closing {
        let runs = super::turn_runs_of(r);
        let has_details = runs.iter().enumerate().any(|(index, run)| {
            !run.activity.is_empty()
                || (index + 1 < runs.len() && !run.final_text.trim().is_empty())
        });
        // `.trace-collapsible { opacity:0; transition: opacity .18s }`.
        // The parent growth stack supplies the height glide; this wrapper
        // supplies the child fade so the body does not pop in at full ink.
        // A one-row growth stack is the Rune equivalent of the CSS
        // `.trace-collapsible` grid row: the row mounts at 0 and grows to its
        // content (or folds back to 0), and the stack's mask clips it while it
        // moves. Its opacity is driven by the same frame clock, so opening and
        // closing both land without a presence layer.
        let mut body = col()
            .key(format!("{}-trace-body", r.key))
            .w_full()
            .opacity(body_opacity)
            .opacity_motion(rune::Anim::INSTANT)
            .clip_rounded(0.0)
            .transition(rune::Transition::none())
            .fold_glide(crate::motion::TRACE_FOLD);
        if has_details {
            body = body.child(turn_timeline::<S>(s, which, &r.key, &runs, false, r));
        } else {
            // The header is the affordance; never open onto an unexplained
            // blank. Older rows and text-only runs can have a duration but no
            // recorded timeline.
            body = body.child(
                text("No activity details were recorded for this run.".to_string())
                    .key(format!("{}-trace-empty", r.key))
                    .font(style(11.5, 400.0))
                    .color(home_ink("#8d8d96"))
                    .px(13.0)
                    .py(8.0),
            );
        }
        let timeline: Vec<StreamSegment> = runs
            .iter()
            .flat_map(|run| run.activity.iter().cloned())
            .collect();
        let cards = delegation_fallback(&r.steps, &timeline);
        if !cards.is_empty() {
            let mut list = col()
                .key(format!("{}-delegations", r.key))
                .gap(6.0)
                .max_w(620.0)
                .my(4.0);
            for step in cards {
                list = list.child(delegation_step_card::<S>(
                    s,
                    which,
                    step,
                    &s.thread(which).hover,
                ));
            }
            body = body.child(list);
        }
        if closing {
            // `.trace-collapsible > div { overflow:hidden }`: the row keeps
            // its content and folds its height to 0 on the disclosure spring,
            // clipped by the stack mask while the header margin slides 23→9.
            body = body.h(0.0).min_h(0.0);
        }
        shell = shell.child(
            col()
                .w_full()
                .growth(rune::GrowthSpec::default())
                .child(body),
        );
    }
    shell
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

fn delegation_fallback<'a>(
    steps: &'a [TraceStep],
    timeline: &[StreamSegment],
) -> Vec<&'a TraceStep> {
    let mut claimed = std::collections::HashSet::new();
    for segment in timeline {
        if let StreamSegment::Tool { ev } = segment {
            for child in &ev.children {
                claimed.insert(child.chat_id.clone());
            }
        }
    }
    steps
        .iter()
        .filter(|step| {
            step.child_id
                .as_ref()
                .is_some_and(|child| !claimed.contains(child))
        })
        .collect()
}

fn delegation_step_card<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    step: &TraceStep,
    _hover: &crate::motion::HoverSet,
) -> El {
    let child_id = step
        .child_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let child = child_id
        .as_ref()
        .map(|chat_id| crate::stream_accum::ChildRef {
            chat_id: chat_id.clone(),
            agent_name: step.child_name.clone(),
            label: step
                .label
                .clone()
                .or_else(|| Some(step.title.clone()))
                .filter(|label| !label.trim().is_empty()),
            workspace_id: step.child_workspace.clone(),
            ..crate::stream_accum::ChildRef::default()
        });
    let event = LiveToolEvent {
        id: if step.id.is_empty() {
            "delegation-step".to_string()
        } else {
            step.id.clone()
        },
        name: "delegate".to_string(),
        args: None,
        status: ToolStatus::Completed,
        ok: Some(!step.is_error),
        ms: None,
        preview: None,
        agent: None,
        children: child.iter().cloned().collect(),
        child_session: None,
        background_status: None,
        metadata: None,
    };
    subagent_row::<S>(s, which, &event, child.as_ref(), false, 0)
}

/// Live `TraceAccordion` fallback: only unclaimed child sessions, rendered
/// after the chronological activity feed. Returns `None` when the stream
/// already has an inline delegation tool event.
pub(super) fn live_delegation_cards<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    r: &RowData,
    timeline: &[StreamSegment],
    hover: &crate::motion::HoverSet,
) -> Option<El> {
    if timeline.iter().any(|segment| {
        matches!(segment, StreamSegment::Tool { ev } if tool_labels::is_delegation(&ev.name))
    }) {
        return None;
    }
    let cards = delegation_fallback(&r.steps, timeline);
    if cards.is_empty() {
        return None;
    }
    let mut list = col()
        .key(format!("{}-live-delegations", r.key))
        .gap(6.0)
        .max_w(620.0)
        .my(4.0);
    for step in cards {
        list = list.child(delegation_step_card::<S>(s, which, step, hover));
    }
    Some(list)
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

/// The live turn's status lane: radar + the run's current words, with a
/// paint-only shimmer sweep. Mirrors opencode-rune's `working.rs`; the words
/// change without rebuilding the row, and the sweep never wakes the app.
pub(super) fn live_status_lane(r: &RowData) -> El {
    row()
        .key(format!("{}-status-lane", r.key))
        .w_full()
        .items_center()
        .gap(8.0)
        .mt(7.0)
        .mb(3.0)
        .child(radar(14.0))
        .child(shimmer_words(live_words(r)))
}

/// What the run is doing now, from the stream accumulator. The order is the
/// one the user reads: a retry or compaction is the whole state; a running
/// delegation is the work; a running call is waiting on output; otherwise
/// the last segment says whether the model is thinking or writing.
fn live_words(r: &RowData) -> &'static str {
    let Some(acc) = &r.accum else {
        return "Working";
    };
    if acc.retry.is_some() {
        return "Retrying";
    }
    if acc.status.is_some() {
        return "Compacting";
    }
    if acc.segments.iter().any(|segment| {
        matches!(
            segment,
            StreamSegment::Tool { ev }
                if ev.status.is_running() && tool_labels::is_delegation(&ev.name)
        )
    }) {
        return "Delegating agent";
    }
    if acc.segments.iter().any(|segment| {
        matches!(
            segment,
            StreamSegment::Tool { ev } if ev.status.is_running()
        )
    }) {
        return "Waiting for output";
    }
    match acc.segments.last() {
        Some(StreamSegment::Reasoning { .. }) => "Thinking",
        Some(StreamSegment::Text { .. }) => "Working",
        _ if !acc.reasoning.trim().is_empty() && acc.text.trim().is_empty() => "Thinking",
        _ => "Working",
    }
}

/// The 14pt Soft Radar spinner, the same 5×5 grid upstream uses.
fn radar(size: f32) -> El {
    super::with_kit(|kit| {
        rune_kit::Spinner::new()
            .size(size)
            .color(home_ink("#989da5"))
            .build(kit)
    })
}

/// A shimmer sweep over the status words: a soft band of lit text travels the
/// label on a `LoopSpec`, clipped at its own edges. Paint-only, so a status
/// change or a frame never rebuilds the transcript.
fn shimmer_words(words: &str) -> El {
    let font = {
        let mut style = TextStyle::new(13.0, 440.0);
        style.line_height = 16.0;
        style
    };
    shimmer_label("status-words", words, font)
}

/// The same sweep for one labelled thought row, keeping its own key so two
/// live rows never share animation nodes.
fn shimmer_label(key: &str, words: &str, font: TextStyle) -> El {
    let weak = home_ink("#8b8e97");
    let strong = home_ink("#e7e8eb");
    let w = rune::text::measure(words, &[], font, None).0.max(1.0);
    let band = 34.0f32.min(w.max(18.0));
    let x0 = -band;
    let x1 = w;
    let period = 1.8;
    let spec = |a: f32, c: f32| rune::LoopSpec {
        delay: 0.0,
        ..rune::LoopSpec::slide(period, [a, 0.0], [c, 0.0]).easing(Easing::LINEAR)
    };
    // The lit copy slides against the band so the words stay on the label
    // while only the band's soft window travels.
    let lit = rune::el()
        .key("lit")
        .absolute(0.0, 0.0)
        .w(w)
        .h_full()
        .looping(spec(-x0 / w, -x1 / w))
        .child(
            text(words.to_string())
                .font(font)
                .color(strong)
                .absolute(0.0, 0.0),
        );
    let sheen = rune::el()
        .key("sheen")
        .absolute(0.0, 0.0)
        .w(band)
        .h_full()
        .clip_fade(7.0, 0.0, 7.0, 0.0)
        .looping(spec(x0 / band, x1 / band))
        .child(lit);
    row()
        .key(key)
        .items_center()
        .h(16.0)
        .child(text(words.to_string()).font(font).color(weak))
        .child(sheen)
}

/// `RetryStatus`.
pub(super) fn retry_status(key: &str, retry: &RetryNotice) -> El {
    let total = retry.max.max(1);
    let attempt = retry.attempt.clamp(1, total);
    let mut track = row().gap(3.0).w_full().max_w(150.0);
    for index in 0..total {
        let filled = index < attempt;
        let mut segment = rune::el()
            .key(format!("{key}-retry-seg-{index}"))
            .grow(1.0)
            .h(2.0)
            .radius(1.0);
        if filled {
            segment = segment
                .fill(home_rgba(255.0, 255.0, 255.0, 0.72))
                .looping(rune::LoopSpec::opacity(1.4, 0.0, 0.35, 1.0));
        } else {
            segment = segment.fill(home_rgba(255.0, 255.0, 255.0, 0.10));
        }
        track = track.child(segment);
    }
    row()
        .key(format!("{key}-retry"))
        .role("status")
        .live_region(rune::LiveRegion::Polite)
        .w_full()
        .max_w(520.0)
        .transition(crate::motion::retry_enter())
        .mb(10.0)
        .items_center()
        .gap(10.0)
        .px(11.0)
        .py(8.0)
        .radius(10.0)
        .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.085))
        .border_layout()
        .linear_gradient(
            0.0,
            [
                (0.0, home_rgba(255.0, 255.0, 255.0, 0.05)),
                (1.0, home_rgba(255.0, 255.0, 255.0, 0.018)),
            ],
        )
        .child(
            rune::el()
                .size(22.0, 22.0)
                .radius(7.0)
                .border(1.0, home_rgba(255.0, 255.0, 255.0, 0.1))
                .border_layout()
                .fill(home_rgba(255.0, 255.0, 255.0, 0.045))
                .center()
                .child(spinner(12.0, home_ink("#c7c9d0"), 1.6)),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(
                    row()
                        .items_center()
                        .gap(7.0)
                        .child(
                            text("Reconnecting".to_string())
                                .font(style(12.0, 600.0))
                                .color(home_ink("#e7e7eb")),
                        )
                        .child(
                            text(format!("{attempt}/{total}"))
                                .font(mono(10.5, 600.0))
                                .color(home_ink("#ffffff")),
                        )
                        .child(
                            text("provider hiccup — retrying".to_string())
                                .font(style(10.0, 400.0))
                                .color(home_ink("#7f828b"))
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        ),
                )
                .child(track),
        )
}

/// `LiveCompactionStatus`: upstream quiet-compaction labels — running
/// reads "Compacting", completed "Compacted" with the usage line, failed
/// names how it ended and shows the error when there is one to show.
pub(super) fn live_compaction_status(key: &str, status: &RunStatusNotice) -> El {
    let failed = status.kind == "compaction_failed";
    let completed = status.kind == "compaction_completed";
    let label = if failed {
        match status.error_type.as_deref() {
            Some("aborted") => "Session compaction cancelled",
            Some("compaction.interrupted") => "Session compaction interrupted",
            _ => "Session compaction failed",
        }
    } else if completed {
        "Compacted"
    } else {
        "Compacting"
    };
    let line = || {
        rune::el().grow(1.0).h(1.0).linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, home_rgba(255.0, 255.0, 255.0, 0.0)),
                (0.5, home_rgba(255.0, 255.0, 255.0, 0.09)),
                (1.0, home_rgba(255.0, 255.0, 255.0, 0.0)),
            ],
        )
    };
    let mut main = row().items_center().gap(6.0).child(
        rune::el()
            .size(18.0, 18.0)
            .radius(6.0)
            .border(
                1.0,
                home_rgba(255.0, 255.0, 255.0, if failed { 0.2 } else { 0.08 }),
            )
            .border_layout()
            .fill(if failed {
                home_rgba(251.0, 113.0, 133.0, 0.06)
            } else {
                home_rgba(255.0, 255.0, 255.0, 0.035)
            })
            .center()
            .child(if completed {
                icon_box(11.0, crate::lucide_check(11.0, 2.0, home_ink("#9b9ba5")))
            } else if failed {
                icon_box(11.0, home_ink_alert(11.0))
            } else {
                spinner(11.0, home_ink("#d6d6dc"), 1.0)
            }),
    );
    main = main.child(
        text(label.to_string())
            .font({
                let mut st = TextStyle::new(10.5, 600.0);
                st.line_height = 15.0;
                st.tracking = 0.1;
                st
            })
            .color(if failed {
                home_ink("#f0a6b1")
            } else {
                home_ink("#a1a1a9")
            }),
    );
    if completed && (status.input_tokens.unwrap_or(0) > 0 || status.output_tokens.unwrap_or(0) > 0)
    {
        main = main.child(
            text(format!(
                "{} in · {} out",
                crate::token_stats::compact(status.input_tokens.unwrap_or(0)),
                crate::token_stats::compact(status.output_tokens.unwrap_or(0))
            ))
            .font(mono(9.5, 400.0))
            .color(home_ink("#5f5f68")),
        );
    } else if !completed && !failed {
        main = main.child(
            text("summarizing older context…".to_string())
                .font(mono(9.5, 400.0))
                .color(home_ink("#5f5f68")),
        );
    } else if failed {
        let show_error = status
            .error_message
            .as_deref()
            .filter(|text| !text.is_empty())
            .is_some()
            && !matches!(
                status.error_type.as_deref(),
                Some("aborted" | "compaction.interrupted")
            );
        if show_error {
            main = main.child(
                text(status.error_message.clone().unwrap_or_default())
                    .font(mono(9.5, 400.0))
                    .color(home_ink("#f0a6b1")),
            );
        }
    }
    row()
        .key(format!("{key}-compaction"))
        .role("status")
        .live_region(rune::LiveRegion::Polite)
        .w_full()
        .items_center()
        .gap(10.0)
        .my(10.0)
        .mb(16.0)
        .child(line())
        .child(main)
        .child(line())
}

fn home_ink_alert(size: f32) -> rune::Shape {
    const K: f32 = 5.0;
    let circle = rune::Path::new()
        .move_to([12.0, 2.0])
        .cubic_to([12.0 + K, 2.0], [22.0, 12.0 - K], [22.0, 12.0])
        .cubic_to([22.0, 12.0 + K], [12.0 + K, 22.0], [12.0, 22.0])
        .cubic_to([12.0 - K, 22.0], [2.0, 12.0 + K], [2.0, 12.0])
        .cubic_to([2.0, 12.0 - K], [12.0 - K, 2.0], [12.0, 2.0])
        .close()
        .move_to([12.0, 8.0])
        .line_to([12.0, 12.0])
        .move_to([12.0, 16.0])
        .line_to([12.01, 16.0]);
    rune::Shape::new()
        .stroke_path(
            &circle,
            crate::lucide_stroke(size),
            rune::LineCap::Round,
            home_ink("#fda4af"),
        )
        .view_box(24.0, 24.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str, name: &str) -> StreamSegment {
        StreamSegment::Tool {
            ev: Box::new(LiveToolEvent {
                id: id.to_string(),
                name: name.to_string(),
                args: None,
                status: ToolStatus::Completed,
                ok: Some(true),
                ms: Some(1),
                preview: None,
                agent: None,
                children: Vec::new(),
                child_session: None,
                background_status: None,
                metadata: None,
            }),
        }
    }

    fn reasoning(text: &str, ms: Option<u64>) -> StreamSegment {
        StreamSegment::Reasoning {
            text: text.to_string(),
            agent: None,
            ms,
        }
    }

    fn run(activity: Vec<StreamSegment>, final_text: &str) -> TurnRun {
        TurnRun {
            activity,
            final_text: final_text.to_string(),
            ..TurnRun::default()
        }
    }

    #[test]
    fn commentary_is_a_separate_text_block_never_update() {
        let runs = vec![run(
            vec![
                tool("a", "grep"),
                StreamSegment::Text {
                    text: "checking the delegation id".to_string(),
                    agent: None,
                },
                tool("b", "read"),
            ],
            "answer",
        )];
        let blocks = fold_turn_runs("r", &runs, false);
        assert_eq!(blocks.len(), 3, "group, commentary, group");
        assert!(matches!(blocks[0], BlockView::Group { .. }));
        match &blocks[1] {
            BlockView::Text { text, .. } => assert_eq!(*text, "checking the delegation id"),
            _ => panic!("commentary is a text block, not a group child"),
        }
        assert!(matches!(blocks[2], BlockView::Group { .. }));
    }

    #[test]
    fn the_owner_answer_stays_outside_the_trace_but_earlier_answers_do_not() {
        let runs = vec![
            run(vec![tool("a", "grep")], "queued"),
            run(vec![reasoning("Relay.", Some(900))], "answer"),
        ];
        let blocks = fold_turn_runs("r", &runs, false);
        assert_eq!(
            blocks.len(),
            3,
            "group, earlier answer, owner thought group"
        );
        assert!(matches!(&blocks[1], BlockView::Text { text, .. } if *text == "queued"));
        assert!(
            blocks
                .iter()
                .all(|block| !matches!(block, BlockView::Text { text, .. } if *text == "answer")),
            "the owner's answer is the turn's final response, not a trace block"
        );
    }

    #[test]
    fn every_tool_across_runs_stays_in_the_turn_projection() {
        let runs = vec![
            run(
                vec![
                    reasoning("first", Some(300)),
                    tool("delegate-1", "delegate"),
                    reasoning("status one", Some(300)),
                    tool("status-1", "delegation_status"),
                    reasoning("status two", Some(300)),
                    tool("status-2", "delegation_status"),
                ],
                "dispatched",
            ),
            run(vec![], "final"),
        ];
        let blocks = fold_turn_runs("r", &runs, false);
        let mut tools = Vec::new();
        let mut subagents = 0;
        for block in &blocks {
            match block {
                BlockView::Group { steps, .. } => {
                    tools.extend(steps.iter().filter_map(|step| match step {
                        StepView::Tool(event) => Some(event.id.as_str()),
                        _ => None,
                    }));
                }
                BlockView::Subagent { .. } => subagents += 1,
                _ => {}
            }
        }
        assert_eq!(subagents, 1, "delegate is a subagent row");
        assert_eq!(
            tools,
            vec!["status-1", "status-2"],
            "no parent tool is dropped"
        );
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use crate::rune_transcript::RowData;
    use crate::stream_accum::{RetryNotice, StreamAccum, StreamSegment, ToolStatus};

    fn row(acc: StreamAccum) -> RowData {
        RowData {
            accum: Some(acc),
            ..RowData::default()
        }
    }

    #[test]
    fn status_words_follow_reasoning_tools_and_retry() {
        let mut acc = StreamAccum {
            reasoning: "thinking".to_string(),
            ..StreamAccum::default()
        };
        assert_eq!(live_words(&row(acc.clone())), "Thinking");

        acc.segments.push(StreamSegment::Tool {
            ev: Box::new(LiveToolEvent {
                id: "t".to_string(),
                name: "bash".to_string(),
                args: None,
                status: ToolStatus::Running,
                ok: None,
                ms: None,
                preview: None,
                agent: None,
                children: Vec::new(),
                child_session: None,
                background_status: None,
                metadata: None,
            }),
        });
        assert_eq!(live_words(&row(acc.clone())), "Waiting for output");

        acc.retry = Some(RetryNotice {
            attempt: 1,
            max: 3,
            at: 0,
        });
        assert_eq!(live_words(&row(acc)), "Retrying");
    }

    #[test]
    fn status_words_use_text_when_the_model_is_writing() {
        let mut acc = StreamAccum {
            text: "answer".to_string(),
            ..StreamAccum::default()
        };
        acc.segments.push(StreamSegment::Text {
            text: "answer".to_string(),
            agent: None,
        });
        assert_eq!(live_words(&row(acc)), "Working");
    }
}
