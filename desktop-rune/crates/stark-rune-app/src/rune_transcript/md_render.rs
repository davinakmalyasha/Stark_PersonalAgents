//! Markdown rendering for transcript rows — a direct port of
//! The original design `Markdown` and `DiffView` components.
//!
//! `stark-kit::markdown` parses GFM; this module owns every visual value:
//! Reference margins, line boxes, one-dark code colours, the code header and
//! copy button, the 800-line diff collapse, tables and task lists. It reuses
//! rune-kit's syntax scanners (the OpenCode component crate) without its
//! theme or block layout.

use rune::{col, row, text, El, ScrollSpec, TextStyle};

use super::{home_icon_copy, Thread, TranscriptHost};

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

/// `rgba()` in sRGB, stored as Rune's linear RGB.
fn rgba(r: f32, g: f32, b: f32, a: f32) -> rune::Color {
    fn linear(c: f32) -> f32 {
        let c = c / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    rune::Color {
        r: linear(r),
        g: linear(g),
        b: linear(b),
        a,
    }
}

/// Prism `one-dark` token colours, mapped onto rune-kit's scanner kinds.
fn syntax_theme() -> rune_kit::syntax::SyntaxTheme {
    use rune_kit::syntax::{Syntax, SyntaxTheme};
    SyntaxTheme::neutral(true)
        .with(Syntax::Keyword, ink("#a1a1aa"))
        .with(Syntax::String, ink("#98c379"))
        .with(Syntax::Number, ink("#a1a1aa"))
        .with(Syntax::Comment, ink("#5c6370"))
        .with(Syntax::Type, ink("#a1a1aa"))
        .with(Syntax::Function, ink("#a1a1aa"))
        .with(Syntax::Property, ink("#e06c75"))
        .with(Syntax::Punctuation, ink("#a1a1aa"))
        .with(Syntax::Inserted, ink("#98c379"))
        .with(Syntax::Deleted, ink("#e06c75"))
        .with(Syntax::Parameter, ink("#a1a1aa"))
}

/// Inline runs flattened to `rich` text + spans + link/strike maps.
#[derive(Default)]
struct Runs {
    text: String,
    spans: Vec<rune::Span>,
    links: Vec<rune::Link>,
    strikes: Vec<(usize, usize, Option<rune::Color>)>,
    /// Byte ranges of inline-code runs: each carries a 6px pad and 1px border
    /// in the reference UI, which `content_widths` alone cannot see.
    codes: Vec<(usize, usize)>,
    /// Paint-only boxes for the inline-code runs (fill + 1px inset ring),
    /// emitted into `rich` via `text_highlights`.
    highlights: Vec<rune::TextHighlight>,
}

const INLINE_CODE_SIZE: f32 = 13.5;

/// Leading space for task items: GFM markdown renders `<input> text`,
/// keeping the source space in the DOM, so the first glyph starts one
/// space width right of the content box. Plain items have no space.
fn prepend_space(blocks: &[stark_kit::markdown::Block]) -> Vec<stark_kit::markdown::Block> {
    let mut out = blocks.to_vec();
    if let Some(stark_kit::markdown::Block::Para(first)) = out.first_mut() {
        first.insert(0, stark_kit::markdown::Inline::Text(" ".to_string()));
    }
    out
}
/// Inline code: 13.5pt mono indigo-300 on a zinc-800/80 well with the
/// `border-zinc-700/50` 1px ring (the reference UI `code` component:
/// The original design `Markdown` component
/// `bg-zinc-800/80 px-1.5 py-0.5 ... border border-zinc-700/50`).
/// Horizontal chrome is exact: `pad(6.0)` == `px-1.5`, plus the 1px ring
/// (table width fudge `+14.0` per code span). Vertical chrome is
/// framework-controlled: `TextHighlight` paints `base - asc - 1px` to
/// `base + desc + 1px` (`decorations.rs:226-227`), with no `pad_y` API —
/// The reference UI's `py-0.5` (2px top/bottom) has no native equivalent without forking
/// The pinned Rune rev, so the well stays horizontally exact and vertically
/// short. The well comes from a paint-only highlight so the border rides
/// The same rounded rect.
fn inline_code_span(start: usize, end: usize) -> (rune::Span, rune::TextHighlight) {
    (
        rune::Span::new(start, end)
            .mono()
            .size(INLINE_CODE_SIZE)
            .color(ink("#a1a1aa")),
        rune::TextHighlight::new(start..end, rgba(39.0, 39.0, 42.0, 0.8))
            .ring(rgba(63.0, 63.0, 70.0, 0.5), 1.0)
            .pad(6.0),
    )
}

/// Inline code needs real advance around it: the well's paint-only 6px pad
/// otherwise covers the neighbouring space and reads as `is`+`General`
/// glued together. EN spaces are inserted into the display text (copy still
/// uses the raw markdown), one when the neighbour is whitespace, two when
/// the code butts against a word.
const CODE_SPACE: char = '\u{2002}';

fn inline_edge(inline: &stark_kit::markdown::Inline, first: bool) -> Option<char> {
    use stark_kit::markdown::Inline;
    let pick = |text: &str| {
        if first {
            text.chars().next()
        } else {
            text.chars().last()
        }
    };
    match inline {
        Inline::Text(t) | Inline::Code(t) => pick(t),
        Inline::Bold(items) | Inline::Italic(items) | Inline::Strike(items) => {
            let item = if first { items.first() } else { items.last() }?;
            inline_edge(item, first)
        }
        Inline::Link { text, .. } => {
            let item = if first { text.first() } else { text.last() }?;
            inline_edge(item, first)
        }
        Inline::Image { alt, .. } => pick(alt),
        Inline::Break => Some('\n'),
    }
}

fn inlines(runs: &mut Runs, list: &[stark_kit::markdown::Inline], italic: bool) {
    use stark_kit::markdown::Inline;
    for (index, inline) in list.iter().enumerate() {
        match inline {
            Inline::Text(t) => {
                let start = runs.text.len();
                runs.text.push_str(t);
                if italic {
                    runs.spans
                        .push(rune::Span::new(start, runs.text.len()).italic());
                }
            }
            Inline::Break => runs.text.push('\n'),
            Inline::Code(t) => {
                // Breathing room around the well (see `CODE_SPACE`).
                let prev = runs.text.chars().last();
                let next = list.get(index + 1).and_then(|item| inline_edge(item, true));
                match prev {
                    None => {}
                    Some(c) if c.is_whitespace() => runs.text.push(CODE_SPACE),
                    Some(_) => {
                        runs.text.push(CODE_SPACE);
                        runs.text.push(CODE_SPACE);
                    }
                }
                let start = runs.text.len();
                runs.text.push_str(t);
                let (span, highlight) = inline_code_span(start, runs.text.len());
                runs.spans.push(span);
                runs.highlights.push(highlight);
                runs.codes.push((start, runs.text.len()));
                match next {
                    None => {}
                    Some(c) if c.is_whitespace() => runs.text.push(CODE_SPACE),
                    Some(_) => {
                        runs.text.push(CODE_SPACE);
                        runs.text.push(CODE_SPACE);
                    }
                }
            }
            Inline::Bold(inner) => {
                let start = runs.text.len();
                let at = runs.spans.len();
                runs.spans.push(
                    rune::Span::new(start, start)
                        .weight(600.0)
                        .color(ink("#fafafa")),
                );
                inlines(runs, inner, italic);
                if runs.text.len() > start {
                    runs.spans[at].start = start as u32;
                    runs.spans[at].end = runs.text.len() as u32;
                } else {
                    runs.spans.remove(at);
                }
            }
            Inline::Italic(inner) => inlines(runs, inner, true),
            Inline::Strike(inner) => {
                let start = runs.text.len();
                inlines(runs, inner, italic);
                if runs.text.len() > start {
                    runs.strikes
                        .push((start, runs.text.len(), Some(ink("#71717a"))));
                }
            }
            Inline::Link { href, text } => {
                let start = runs.text.len();
                let at = runs.spans.len();
                runs.spans.push(
                    rune::Span::new(start, start)
                        .color(ink("#a1a1aa"))
                        .underline(rgba(59.0, 130.0, 246.0, 0.4)),
                );
                inlines(runs, text, italic);
                if runs.text.len() > start {
                    runs.spans[at].start = start as u32;
                    runs.spans[at].end = runs.text.len() as u32;
                    runs.links.push(
                        rune::Link::new(start..runs.text.len(), href.clone()).hover(
                            rune::LinkPaint::new()
                                .color(ink("#a1a1aa"))
                                .underline(ink("#a1a1aa")),
                        ),
                    );
                } else {
                    runs.spans.remove(at);
                }
            }
            Inline::Image { alt, .. } => {
                let start = runs.text.len();
                runs.text
                    .push_str(if alt.is_empty() { "image" } else { alt });
                if runs.text.len() > start {
                    runs.spans.push(
                        rune::Span::new(start, runs.text.len())
                            .color(ink("#a1a1aa"))
                            .italic(),
                    );
                }
            }
        }
    }
}

fn rich<S: TranscriptHost + 'static>(
    key: String,
    runs: Runs,
    style: TextStyle,
    color: rune::Color,
) -> El {
    let mut e = rune::rich(runs.text, runs.spans)
        .key(key)
        .font(style)
        .color(color)
        .exact_lines()
        .selectable(true)
        .selection_color(crate::motion::TEXT_SELECTION);
    for (start, end, c) in runs.strikes {
        e = e.strike(start, end, c);
    }
    if !runs.highlights.is_empty() {
        e = e.text_highlights(runs.highlights);
    }
    let has_links = !runs.links.is_empty();
    for link in runs.links {
        e = e.link(link);
    }
    if has_links {
        e = e.on_link(|_: &mut S, id: &str, tx: &mut rune::Tx| {
            let _ = tx.open_url(id);
        });
    }
    e
}

/// The reference block margins (`my-*`, collapsed like CSS).
fn margins(block: &stark_kit::markdown::Block) -> (f32, f32) {
    use stark_kit::markdown::Block;
    match block {
        Block::Para(_) => (12.0, 12.0),
        Block::Heading { level: 1, .. } => (24.0, 12.0),
        Block::Heading { level: 2, .. } => (20.0, 10.0),
        Block::Heading { level: 3, .. } => (16.0, 8.0),
        Block::Heading { .. } => (12.0, 6.0),
        Block::Code { .. } | Block::Table { .. } => (20.0, 20.0),
        Block::List { .. } => (10.0, 10.0),
        Block::Quote(_) => (16.0, 16.0),
        Block::Rule => (24.0, 24.0),
        Block::Image { .. } => (8.0, 8.0),
    }
}

/// `.markdown-compact` overrides (activity notes): 4pt paragraphs/lists and
/// tighter headings; code/table keep the base block spacing.
fn margins_compact(block: &stark_kit::markdown::Block, compact: bool) -> (f32, f32) {
    use stark_kit::markdown::Block;
    if !compact {
        return margins(block);
    }
    match block {
        Block::Para(_) => (4.0, 4.0),
        Block::Heading { .. } => (8.0, 4.0),
        Block::List { .. } => (4.0, 4.0),
        other => margins(other),
    }
}

/// Bottom margin the reference UI keeps inside an agent response after its final block
/// (`Markdown.tsx` block `mb-*`); the response box ends there, not at the
/// last glyph.
pub(super) fn last_margin(body: &str) -> f32 {
    parse_cached(body)
        .last()
        .map(|block| margins(block).1)
        .unwrap_or(0.0)
}

fn heading_style(level: u8) -> TextStyle {
    let (size, weight) = match level {
        1 => (21.0, 600.0),
        2 => (17.5, 600.0),
        3 => (15.0, 500.0),
        4 => (14.5, 500.0),
        5 => (12.9, 600.0),
        _ => (10.4, 600.0),
    };
    let mut style = TextStyle::new(size, weight);
    style.line_height = size * 1.85;
    style
}

fn heading_color(level: u8) -> rune::Color {
    match level {
        1 => ink("#f4f4f5"),
        2 => ink("#e4e4e7"),
        _ => ink("#d4d4d8"),
    }
}

#[allow(clippy::too_many_arguments)]
fn block<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    block: &stark_kit::markdown::Block,
    body: TextStyle,
    depth: usize,
    compact: bool,
    body_color: rune::Color,
) -> El {
    use stark_kit::markdown::Block;
    match block {
        Block::Para(list) => {
            let mut runs = Runs::default();
            inlines(&mut runs, list, false);
            rich::<S>(format!("{key}-p"), runs, body, body_color)
        }
        Block::Heading { level, text: list } => {
            let mut runs = Runs::default();
            inlines(&mut runs, list, false);
            let style = if compact {
                let mut style = TextStyle::new(13.0, 600.0);
                style.line_height = 13.0 * 1.7;
                style
            } else {
                heading_style(*level)
            };
            let mut e = rich::<S>(format!("{key}-h"), runs, style, heading_color(*level));
            if *level == 2 {
                e = e
                    .pb(6.0)
                    .border_sides([0.0, 0.0, 1.0, 0.0], rgba(39.0, 39.0, 42.0, 0.4))
                    .border_layout();
            }
            e
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            let mut list =
                col()
                    .key(format!("{key}-list"))
                    .w_full()
                    .gap(if *ordered { 6.0 } else { 4.0 });
            for (i, item) in items.iter().enumerate() {
                // Task items render `<input> text` with a real space between
                // (GFM markdown keeps the source space in the DOM); plain
                // items have none. Without it every task glyph sits ~4px
                // left of the reference UI's.
                let owned;
                let blocks: &[stark_kit::markdown::Block] = if item.checked.is_some() {
                    owned = prepend_space(&item.blocks);
                    &owned
                } else {
                    &item.blocks
                };
                let content = blocks_inner::<S>(
                    s,
                    which,
                    &format!("{key}-li-{i}"),
                    blocks,
                    body,
                    depth + 1,
                    true,
                    compact,
                    body_color,
                    false,
                    item.tight,
                )
                .grow(1.0)
                .min_w(0.0);
                let marker = list_marker(*ordered, i, *start, body, body_color);
                let mut row = row()
                    .key(format!("{key}-li-{i}"))
                    .w_full()
                    .items_start()
                    .pl(8.0);
                if let Some(checked) = item.checked {
                    // `li` carries `pl-0.5` (2px) inside the marker margin;
                    // it sits before the checkbox, so both box and text move.
                    let boxed = rune::row()
                        .items_start()
                        .pl(2.0)
                        .gap(6.0)
                        .child(checkbox(checked, body.line_height))
                        .child(content);
                    row = row.gap(10.0).child(marker).child(boxed);
                } else {
                    row = row
                        .gap(if *ordered { 8.0 } else { 10.0 })
                        .child(marker)
                        // Same `li` pad for plain items (before the text).
                        .child(content.pl(2.0));
                }
                list = list.child(row);
            }
            list
        }
        Block::Code { lang, text: code } => code_block::<S>(s, which, key, lang, code),
        Block::Table {
            headers,
            rows,
            align: _,
        } => table::<S>(key, headers, rows, body),
        Block::Quote(list) => {
            // The reference UI's blockquote is fully italic (`italic` class on the
            // container); the base style carries it so nested spans inherit.
            // Padded well (`py-8`): child margins cannot collapse out, so
            // The first block keeps its full top and the last block's bottom
            // margin lands as an explicit spacer (like `last_margin`).
            let inner = blocks_inner::<S>(
                s,
                which,
                &format!("{key}-quote"),
                list,
                body.italic(),
                depth + 1,
                false,
                compact,
                body_color,
                true,
                false,
            );
            let bottom = list
                .last()
                .map(|b| margins_compact(b, compact).1)
                .unwrap_or(0.0);
            // The trailing margin hangs below the border (it collapses out
            // of the unpadded blockquote), so it sits outside the fill.
            col()
                .key(format!("{key}-quote-wrap"))
                .w_full()
                .child(
                    row()
                        .key(format!("{key}-quote"))
                        .w_full()
                        .items_start()
                        .pl(16.0)
                        .py(8.0)
                        // `rounded-r-lg`: right corners only; the bar side
                        // stays square like the reference UI's.
                        .corners([0.0, 8.0, 8.0, 0.0])
                        .fill(rgba(99.0, 102.0, 241.0, 0.05))
                        // `border-l-2`: Rune's sides are CSS-ordered
                        // [top, right, bottom, left].
                        .border_sides([0.0, 0.0, 0.0, 2.0], rgba(99.0, 102.0, 241.0, 0.5))
                        .border_layout()
                        .child(inner.grow(1.0).min_w(0.0)),
                )
                .child(
                    rune::el()
                        .key(format!("{key}-quote-pad"))
                        .h(bottom)
                        .w_full(),
                )
        }
        Block::Rule => rune::el()
            .key(format!("{key}-rule"))
            .w_full()
            .h(1.0)
            .fill(ink("#27272a")),
        Block::Image { src, alt } => col()
            .key(format!("{key}-img"))
            .w_full()
            .max_h(320.0)
            .radius(8.0)
            .border(1.0, ink("#3f3f46"))
            .fill(ink("#18181b"))
            .center()
            .py(24.0)
            .child(
                text(if alt.is_empty() {
                    src.clone()
                } else {
                    alt.clone()
                })
                .font(TextStyle::new(12.5, 400.0))
                .color(ink("#a1a1aa")),
            ),
    }
}

/// A block sequence with CSS-style collapsed margins.
///
/// `pad_parent` is set when the parent carries its own vertical padding
/// (the quote well's `py-8`): child margins cannot collapse out through
/// padding, so the first block keeps its full top margin and the caller
/// appends the last block's bottom margin (see the Quote arm). The
/// unpadded response instead relies on its own 12pt top pad, keeping only
/// The remainder above the first block.
/// `tight_item` marks a tight list item: the reference UI renders no `<p>` wrapper,
/// so phantom paragraphs carry no margins and a nested list keeps its own
/// `my-2.5` instead of collapsing with paragraph margins.
#[allow(clippy::too_many_arguments)]
fn blocks_inner<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    list: &[stark_kit::markdown::Block],
    body: TextStyle,
    depth: usize,
    in_item: bool,
    compact: bool,
    body_color: rune::Color,
    pad_parent: bool,
    tight_item: bool,
) -> El {
    let _ = depth;
    let mut stack = col().key(format!("{key}-blocks")).w_full();
    let mut prev_mb = 0.0f32;
    for (i, b) in list.iter().enumerate() {
        let (mt, mb) = if in_item {
            match b {
                stark_kit::markdown::Block::Para(_) => {
                    if tight_item && !compact {
                        (0.0, 0.0)
                    } else if compact {
                        (if i == 0 { 0.0 } else { 4.0 }, 4.0)
                    } else {
                        (if i == 0 { 0.0 } else { 12.0 }, 12.0)
                    }
                }
                stark_kit::markdown::Block::List { .. } => {
                    if compact {
                        (4.0, 4.0)
                    } else {
                        // Nested `ul` keeps `my-2.5`; with a tight item there
                        // is no paragraph margin to collapse with.
                        margins_compact(b, compact)
                    }
                }
                other => margins_compact(other, compact),
            }
        } else {
            margins_compact(b, compact)
        };
        // Adjacent vertical margins collapse to the larger one (CSS rule),
        // whether or not a heading is involved.
        let top = if i == 0 {
            if pad_parent {
                mt
            } else {
                // First block under the unpadded response: its margin
                // collapses out, and the response's own 12pt top pad covers
                // The remainder (para/h4/lists stay 0, h1 keeps 12).
                (mt - 12.0).max(0.0)
            }
        } else {
            mt.max(prev_mb)
        };
        let e = block::<S>(
            s,
            which,
            &format!("{key}-b{i}"),
            b,
            body,
            depth + 1,
            compact,
            body_color,
        );
        stack = stack.child(e.mt(top));
        prev_mb = mb;
    }
    stack
}

/// Render a message body as markdown blocks.
pub(super) fn render_body<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    body: &str,
    body_ink: &'static str,
) -> El {
    render_body_styled(s, which, key, body, body_ink, TextStyle::new(12.5, 400.0))
}

/// Markdown renderer at a caller-chosen type scale (home rows are 15.5pt,
/// The sheet keeps 12.5pt).
pub(super) fn render_body_styled<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    body: &str,
    _body_ink: &'static str,
    body_style: TextStyle,
) -> El {
    // A message body is the expensive subtree: markdown parse, syntax spans,
    // text shaping and dozens of handlers. Memoize it per row and rebuild only
    // when its source, style, or code-copy/diff UI state changes. Theme and
    // scale are part of Rune's memo environment already.
    // The memo id becomes the root key (Rune reuses the subtree by it), so
    // use the key the block column already had. Style and copy/diff state are
    // in the version; the memo scope separates home, sheet and drill trees.
    let id = format!("{key}-blocks");
    let version = (body, _body_ink, body_style, s.thread(which).body_rev);
    rune::memo(id, version, || {
        let blocks = parse_cached(body);
        if blocks.is_empty() {
            return col().key(format!("{key}-md"));
        }
        let body_color = ink(_body_ink);
        // Selection belongs to the transcript's virtual list, not the row:
        // Rune's virtual selection needs one group around the list so a drag
        // can cross messages and pin rows that scroll out (a browser selects
        // The whole message stream the same way).
        blocks_inner::<S>(
            s, which, key, &blocks, body_style, 0, false, false, body_color, false, false,
        )
    })
}

/// Standalone markdown for surfaces outside the transcript (group chat and
/// board item reports). Code copy still works; its feedback lives on a
/// throwaway thread because these surfaces have no message row.
fn standalone_blocks(key: &str, body: &str, body_ink: &'static str, style: TextStyle) -> El {
    let host = super::RuneTranscriptState::empty_home();
    let blocks = parse_cached(body);
    if blocks.is_empty() {
        return col().key(format!("{key}-md"));
    }
    blocks_inner::<super::RuneTranscriptState>(
        &host,
        Thread::Main,
        key,
        &blocks,
        style,
        0,
        false,
        false,
        ink(body_ink),
        false,
        false,
    )
}

/// A standalone body that is its own selection island (a board item report).
pub(crate) fn render_body_standalone(
    key: &str,
    body: &str,
    body_ink: &'static str,
    style: TextStyle,
) -> El {
    standalone_blocks(key, body, body_ink, style).selection_group(true)
}

/// A standalone body inside a larger list that owns the selection group
/// (group chat: one drag across messages, like the DOM).
pub(crate) fn render_body_standalone_open(
    key: &str,
    body: &str,
    body_ink: &'static str,
    style: TextStyle,
) -> El {
    standalone_blocks(key, body, body_ink, style)
}

/// `.markdown-compact`: activity notes (12.5pt / 1.7, 4pt paragraphs).
pub(super) fn render_body_compact<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    body: &str,
    _body_ink: &'static str,
    size: f32,
) -> El {
    let blocks = parse_cached(body);
    if blocks.is_empty() {
        return col().key(format!("{key}-md"));
    }
    let mut style = TextStyle::new(size, 400.0);
    style.line_height = size * 1.7;
    let body_color = ink(_body_ink);
    blocks_inner::<S>(
        s, which, key, &blocks, style, 0, false, true, body_color, false, false,
    )
}

/// `StreamingMarkdown` from `MessageBubble.tsx`: parse the stable prefix,
/// keep an unfinished fence as a real code card, and drop a dangling inline
/// opener so it cannot swallow the rest of the message.
pub(super) fn render_body_streaming<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    body: &str,
    body_ink: &'static str,
    body_style: TextStyle,
) -> El {
    if body.is_empty() {
        return col().key(format!("{key}-stream"));
    }
    let split = stream_split(body);
    let stable = &body[..split];
    let trailing = &body[split..];
    if trailing.is_empty() {
        return render_body_styled(s, which, key, stable, body_ink, body_style);
    }
    let mut out = col().key(format!("{key}-stream")).w_full();
    if !stable.is_empty() {
        out = out.child(render_body_styled::<S>(
            s, which, key, stable, body_ink, body_style,
        ));
    }
    if let Some((lang, code)) = parse_open_fence(trailing) {
        out = out.child(open_fence_card(key, &lang, &code));
        return out;
    }
    // Unclosed inline code / bold: drop the dangling opener when the stable
    // prefix already opened one.
    let safe_trailing = strip_dangling_marker(trailing, stable);
    out.child(
        text(safe_trailing)
            .key(format!("{key}-stream-tail"))
            .font(body_style)
            .color(ink(body_ink)),
    )
}

/// Index where the stable prefix ends (the reference UI's `StreamingMarkdown` split).
fn stream_split(body: &str) -> usize {
    let fences: Vec<usize> = body.match_indices("```").map(|(at, _)| at).collect();
    if fences.len() % 2 == 1 {
        let open = *fences.last().unwrap_or(&0);
        body[..open].rfind('\n').map_or(open, |at| at + 1)
    } else {
        body.len()
    }
}

/// Drop a trailing `**`/`~~`/`` ` `` opener only when the stable prefix has
/// already opened that construct.
fn strip_dangling_marker(trailing: &str, stable: &str) -> String {
    let mut safe = trailing.to_string();
    for marker in ["**", "~~", "`"] {
        let trimmed = safe.trim_end();
        if trimmed.ends_with(marker) && stable.contains(marker) {
            let end = trimmed.len() - marker.len();
            safe = safe[..end].to_string();
            break;
        }
    }
    safe
}

fn parse_open_fence(trailing: &str) -> Option<(String, String)> {
    let rest = trailing.strip_prefix("```")?;
    let newline = rest.find('\n')?;
    let lang = &rest[..newline];
    if !lang
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '+' || c == '-')
    {
        return None;
    }
    Some((lang.to_string(), rest[newline + 1..].to_string()))
}

fn open_fence_card(key: &str, lang: &str, code: &str) -> El {
    let mut header = row()
        .key(format!("{key}-stream-head"))
        .items_center()
        .px(12.0)
        .py(4.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(39.0, 39.0, 42.0, 0.6))
        .border_layout()
        .fill(rgba(24.0, 24.0, 27.0, 0.7));
    header = header.child(
        text(if lang.is_empty() { "text" } else { lang })
            .font({
                let mut style = TextStyle::new(10.0, 400.0).mono();
                style.line_height = 15.0;
                style.tracking = 0.5;
                style
            })
            .color(ink("#71717a")),
    );
    col()
        .key(format!("{key}-stream-fence"))
        .w_full()
        .my(16.0)
        .radius(12.0)
        .border(1.0, rgba(39.0, 39.0, 42.0, 0.6))
        .border_layout()
        .fill(ink("#09090b"))
        .child(header)
        .child(
            text(code.to_string())
                .key(format!("{key}-stream-code"))
                .font({
                    let mut style = TextStyle::new(13.0, 400.0).mono();
                    style.line_height = 19.5;
                    style
                })
                .color(ink("#d4d4d8"))
                .px(16.0)
                .py(16.0),
        )
}

/// Bounded parse cache for unchanged markdown (completed rows and repeated
/// frames). Live rows change every delta and fall out naturally.
fn parse_cached(body: &str) -> std::rc::Rc<Vec<stark_kit::markdown::Block>> {
    use std::cell::RefCell;
    use std::rc::Rc;
    thread_local! {
        static CACHE: RefCell<Vec<(String, Rc<Vec<stark_kit::markdown::Block>>)>> =
            const { RefCell::new(Vec::new()) };
    }
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((_, blocks)) = cache.iter().find(|(text, _)| text == body) {
            return blocks.clone();
        }
        let blocks = Rc::new(stark_kit::markdown::parse(body));
        if body.len() <= 32_768 {
            cache.push((body.to_string(), blocks.clone()));
            if cache.len() > 8 {
                cache.remove(0);
            }
        }
        blocks
    })
}

/// A list marker: `•` in a 6pt box or `1.` right-aligned in 12pt.
fn list_marker(
    ordered: bool,
    index: usize,
    start: u64,
    body: TextStyle,
    body_color: rune::Color,
) -> El {
    if ordered {
        row()
            .w(12.0)
            .h(body.line_height)
            .justify_end()
            .items_center()
            .child(
                text(format!("{}.", start + index as u64))
                    .font(body)
                    .color(body_color),
            )
    } else {
        row()
            .w(6.0)
            .h(body.line_height)
            .center()
            .child(rune::el().size(4.0, 4.0).radius(2.0).fill(body_color))
    }
}

/// GFM task checkbox (`input[type=checkbox]`, 13pt, indigo accent).
/// GFM task checkbox (`input[type=checkbox]`, 13pt). The Markdown renderer
/// hardcodes `disabled`, and disabled controls render fully grayed out:
/// checked is a gray `#9a9a9b` fill with a white 2px check, and unchecked
/// is NOT hollow — the browser paints the same gray `#a9a9aa` fill with a
/// darker `#868687` 1px border (verified pixel-by-pixel against captures).
/// Vertical centering follows `align-middle`.
fn checkbox(checked: bool, line_height: f32) -> El {
    let mut e = rune::el()
        .size(13.0, 13.0)
        .mt(((line_height - 13.0) / 2.0).max(0.0))
        .radius(2.0)
        .border(1.0, ink("#868687"))
        .fill(if checked {
            ink("#9a9a9b")
        } else {
            ink("#a9a9aa")
        });
    if checked {
        let p = rune::Path::new()
            .move_to([3.2, 7.0])
            .line_to([5.6, 9.4])
            .line_to([9.9, 4.2]);
        e = e.child(
            rune::el().size(13.0, 13.0).inert().shape(
                rune::Shape::new()
                    .stroke_path(&p, 2.0, rune::LineCap::Round, ink("#ffffff"))
                    .view_box(13.0, 13.0),
            ),
        );
    }
    e
}

fn icon_check(size: f32, color: rune::Color) -> rune::Shape {
    let p = rune::Path::new()
        .move_to([20.0, 6.0])
        .line_to([9.0, 17.0])
        .line_to([4.0, 12.0]);
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

fn icon_chevron(down: bool, size: f32, color: rune::Color) -> rune::Shape {
    let p = if down {
        rune::Path::new()
            .move_to([6.0, 9.0])
            .line_to([12.0, 15.0])
            .line_to([18.0, 9.0])
    } else {
        rune::Path::new()
            .move_to([9.0, 6.0])
            .line_to([15.0, 12.0])
            .line_to([9.0, 18.0])
    };
    rune::Shape::new()
        .stroke_path(&p, crate::lucide_stroke(size), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

fn code_body_style() -> TextStyle {
    let mut style = TextStyle::new(13.5, 400.0).mono();
    style.line_height = 21.6;
    style
}

fn looks_like_diff(lang: &str, text: &str) -> bool {
    lang == "diff"
        || lang == "patch"
        || text.starts_with("diff --git")
        || text.starts_with("--- ")
        || text.contains("\n@@ ")
}

/// The primitive types Prism's Rust grammar colours as keywords.
fn is_rust_primitive(text: &str) -> bool {
    matches!(
        text,
        "bool"
            | "char"
            | "str"
            | "f32"
            | "f64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
    )
}

/// Prism's Rust `operator` pattern, minus `->`, which stays punctuation.
fn rust_operator(code: &str, start: usize, end: usize) -> bool {
    let text = &code[start..end];
    if text.len() != 1 {
        return false;
    }
    let ch = text.as_bytes()[0];
    if ch == b'-' && code[end..].starts_with('>') {
        return false;
    }
    if ch == b'>' && code[..start].ends_with('-') {
        return false;
    }
    matches!(
        ch,
        b'-' | b'+'
            | b'*'
            | b'/'
            | b'%'
            | b'!'
            | b'^'
            | b'='
            | b'&'
            | b'|'
            | b'<'
            | b'>'
            | b'@'
            | b'?'
    )
}

/// The reference UI's code block: header (language + copy), then a horizontal code well.
/// Native Mermaid fences. The diagram is drawn by `rune-mermaid` with the
/// transcript's own surface and line colours; unsupported diagrams and the
/// partial source of an unclosed fence fall back to the ordinary code card.
fn mermaid_block(key: &str, code: &str) -> Option<El> {
    if !rune_mermaid::may_draw(code) {
        return None;
    }

    let mut style = rune_mermaid::DiagramStyle::neutral(true);
    style.text = ink("#e4e4e7");
    style.muted = ink("#71717a");
    style.surface = ink("#09090b");
    style.surface_border = rgba(39.0, 39.0, 42.0, 0.6);
    style.node_fill = ink("#18181b");
    style.node_border = ink("#3f3f46");
    style.line = ink("#52525b");
    style.cluster_fill = rgba(255.0, 255.0, 255.0, 0.03);
    style.note_fill = ink("#1c1c1f");
    style.note_border = ink("#3f3f46");
    style.font = {
        let mut font = TextStyle::new(13.0, 400.0);
        font.line_height = 18.0;
        font
    };
    style.max_width = 680.0;
    let style = style.min_scale(0.6);

    let diagram = rune_mermaid::render_streamed(
        code,
        &style,
        // Hovering a node lights its edges and the nodes they reach, as the
        // transcript's diagrams do in the reference app.
        rune_mermaid::Hover::Neighbours,
        ink("#d4d4d8"),
    )?;
    // The renderer keys its internal nodes `title`/`fit`/`diagram`; the
    // unique parent keeps several diagrams in one transcript apart.
    Some(col().key(format!("{key}-mermaid")).w_full().child(diagram))
}

fn code_block<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    lang: &str,
    code: &str,
) -> El {
    if lang.eq_ignore_ascii_case("mermaid") {
        if let Some(diagram) = mermaid_block(key, code) {
            return diagram;
        }
    }
    if looks_like_diff(lang, code) {
        return diff::<S>(s, which, key, code);
    }
    let highlighted = !lang.is_empty() && code.chars().count() <= 40_000;
    // The reference UI's `code` renderer does `String(children).replace(/\n$/, '')`; the
    // markdown parser keeps that newline, and Rune would lay out an empty
    // sixteenth line for it.
    let code = code.strip_suffix('\n').unwrap_or(code);
    let base = if highlighted {
        ink("#a1a1aa")
    } else {
        ink("#d4d4d8")
    };
    let label = if lang.is_empty() {
        "text".to_string()
    } else {
        lang.to_uppercase()
    };
    let label_style = {
        let mut style = TextStyle::new(10.0, 400.0).mono();
        style.line_height = 18.5;
        style.tracking = 0.5;
        style
    };
    let header = row()
        .key(format!("{key}-code-head"))
        .w_full()
        .items_center()
        .px(12.0)
        .py(4.0)
        .corners([12.0, 12.0, 0.0, 0.0])
        .fill(rgba(24.0, 24.0, 27.0, 0.7))
        // `.border-b-0`: the body's own top border is the separator.
        .border_sides([1.0, 1.0, 0.0, 1.0], rgba(39.0, 39.0, 42.0, 0.6))
        .border_layout()
        .child(text(label).font(label_style).color(ink("#71717a")));
    let mut spans = Vec::new();
    if highlighted {
        use rune_kit::syntax::{Paint, Syntax};
        let theme = syntax_theme();
        let rust = matches!(lang.to_ascii_lowercase().as_str(), "rust" | "rs");
        for (range, paint) in rune_kit::syntax::Highlighter::builtin()
            .highlight(Some(lang), code)
            .iter()
        {
            let mut paint = *paint;
            if rust {
                // Prism's Rust grammar folds primitive types into `keyword`, paints
                // operators with the function blue and macros with the property rose.
                let text = &code[range.clone()];
                if paint == Paint::Kind(Syntax::Punctuation) {
                    // The scanner groups adjacent separators (`&[`, `])`); Prism
                    // splits operators from punctuation, so emit one span per char.
                    let mut at = range.start;
                    for ch in text.chars() {
                        let end = at + ch.len_utf8();
                        let kind = if rust_operator(code, at, end) {
                            Syntax::Function
                        } else {
                            Syntax::Punctuation
                        };
                        spans.push(rune::Span::new(at, end).color(theme.color(kind)));
                        at = end;
                    }
                    continue;
                }
                paint = match paint {
                    Paint::Kind(Syntax::Type) if is_rust_primitive(text) => {
                        Paint::Kind(Syntax::Keyword)
                    }
                    Paint::Kind(Syntax::Function) if text.ends_with('!') => {
                        Paint::Kind(Syntax::Property)
                    }
                    other => other,
                };
            }
            let color = match paint {
                Paint::Kind(kind) => theme.color(kind),
                Paint::Color(c) => c,
            };
            let mut span = rune::Span::new(range.start, range.end).color(color);
            if paint == Paint::Kind(Syntax::Comment) {
                span = span.italic();
            }
            spans.push(span);
        }
    }
    let code_text = rune::rich(code.to_string(), spans)
        .key(format!("{key}-code-body"))
        .font(code_body_style())
        .color(base)
        .exact_lines()
        .selectable(true)
        .selection_color(crate::motion::TEXT_SELECTION)
        .w_full();
    let body = rune::el()
        .key(format!("{key}-code-well"))
        .w_full()
        .scroll_x()
        .fill(ink("#09090b"))
        .border(1.0, rgba(39.0, 39.0, 42.0, 0.6))
        .border_layout()
        .corners([0.0, 0.0, 12.0, 12.0])
        .child(col().px(16.0).pt(17.0).pb(15.0).child(code_text));
    let code_owned = code.to_string();
    let copy_key = format!("{key}-copy");
    let copied = s.thread(which).copied_code.as_deref() == Some(copy_key.as_str());
    let icon = if copied {
        rune::el()
            .size(13.0, 13.0)
            .inert()
            .shape(icon_check(13.0, ink("#34d399")))
    } else {
        crate::motion::hover_icon(
            13.0,
            home_icon_copy(13.0, ink("#a1a1aa")),
            home_icon_copy(13.0, ink("#e4e4e7")),
        )
    };
    let copy = rune::el()
        .key(copy_key.clone())
        .role("button")
        .label("Copy code")
        .help("Copy code")
        .focusable(true)
        .focus_ring(2.0, 2.0, ink("#ffffffb3"))
        .size(25.0, 25.0)
        .radius(6.0)
        .center()
        .fill(rgba(39.0, 39.0, 42.0, 0.8))
        .hover(rgba(63.0, 63.0, 70.0, 0.9))
        .hover_group()
        .pin(None, Some(8.0), Some(8.0), None)
        .child(icon)
        .on_press(move |s: &mut S, tx: &mut rune::Tx| {
            let t = s.thread_mut(which);
            t.copied_code = Some(copy_key.clone());
            t.copied_at = Some(crate::clock::now_millis());
            t.body_rev = t.body_rev.wrapping_add(1);
            tx.copy(code_owned.clone());
            tx.wake_after(std::time::Duration::from_millis(1800));
        });
    col()
        .key(format!("{key}-code"))
        .w_full()
        .child(header)
        .child(body)
        .child(copy)
}

/// One row of a parsed patch: a file header, a hunk header, or a line.
enum DiffRow<'a> {
    File {
        path: &'a str,
        add: usize,
        del: usize,
    },
    Hunk {
        text: String,
    },
    Line {
        line: &'a rune_kit::diff::Line,
        lang: Option<&'a str>,
    },
}

/// Flatten `rune-kit`'s parsed files into the rows the transcript draws.
/// `rune_kit::diff::parse` keeps word-change ranges on each `Line`; the old
/// hand parser threw them away and painted every line flat.
fn diff_rows<'a>(files: &'a [rune_kit::diff::FileDiff]) -> Vec<DiffRow<'a>> {
    let mut rows = Vec::new();
    for file in files {
        let path = file
            .new_path
            .as_deref()
            .or(file.old_path.as_deref())
            .unwrap_or("diff");
        let (mut add, mut del) = (0usize, 0usize);
        for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
            match line.kind {
                rune_kit::diff::LineKind::Added => add += 1,
                rune_kit::diff::LineKind::Removed => del += 1,
                rune_kit::diff::LineKind::Context => {}
            }
        }
        rows.push(DiffRow::File { path, add, del });
        let lang = rune_kit::syntax::lang_for_path(path);
        for hunk in &file.hunks {
            rows.push(DiffRow::Hunk {
                text: hunk.header(),
            });
            for line in &hunk.lines {
                rows.push(DiffRow::Line { line, lang });
            }
        }
    }
    rows
}

fn diff_totals(files: &[rune_kit::diff::FileDiff]) -> (usize, usize) {
    let mut add = 0usize;
    let mut del = 0usize;
    for line in files
        .iter()
        .flat_map(|file| &file.hunks)
        .flat_map(|hunk| &hunk.lines)
    {
        match line.kind {
            rune_kit::diff::LineKind::Added => add += 1,
            rune_kit::diff::LineKind::Removed => del += 1,
            rune_kit::diff::LineKind::Context => {}
        }
    }
    (add, del)
}

/// The fill and ink of a change line. Context lines stay transparent; added
/// and removed lines get the transcript's green/red wash.
fn line_look(kind: rune_kit::diff::LineKind) -> (rune::Color, rune::Color, Option<rune::Color>) {
    match kind {
        rune_kit::diff::LineKind::Added => (
            rgba(16.0, 185.0, 129.0, 0.08),
            rgba(209.0, 250.0, 229.0, 0.96),
            Some(ink("#34d399")),
        ),
        rune_kit::diff::LineKind::Removed => (
            rgba(239.0, 68.0, 68.0, 0.08),
            rgba(254.0, 202.0, 202.0, 0.96),
            Some(ink("#f87171")),
        ),
        rune_kit::diff::LineKind::Context => (rune::Color::TRANSPARENT, ink("#a1a1aa"), None),
    }
}

/// Syntax spans for one line, and the word-change ranges `rune-kit` computed
/// against the line it pairs with. The word spans are painted last so a
/// changed word keeps its stronger tint over the syntax colour.
fn diff_spans(line: &rune_kit::diff::Line, lang: Option<&str>) -> Vec<rune::Span> {
    use rune_kit::syntax::{Paint, Syntax};
    let mut spans = Vec::new();
    if let Some(lang) = lang.filter(|lang| rune_kit::syntax::known(lang)) {
        let theme = syntax_theme();
        for (range, paint) in rune_kit::syntax::Highlighter::builtin()
            .highlight(Some(lang), &line.text)
            .iter()
        {
            let color = match *paint {
                Paint::Kind(kind) => theme.color(kind),
                Paint::Color(color) => color,
            };
            let mut span = rune::Span::new(range.start, range.end).color(color);
            if *paint == Paint::Kind(Syntax::Comment) {
                span = span.italic();
            }
            spans.push(span);
        }
    }
    let (word_bg, word_ink) = match line.kind {
        rune_kit::diff::LineKind::Added => (
            rgba(16.0, 185.0, 129.0, 0.26),
            rgba(236.0, 253.0, 245.0, 1.0),
        ),
        rune_kit::diff::LineKind::Removed => (
            rgba(239.0, 68.0, 68.0, 0.26),
            rgba(254.0, 242.0, 242.0, 1.0),
        ),
        rune_kit::diff::LineKind::Context => (rune::Color::TRANSPARENT, ink("#a1a1aa")),
    };
    for range in &line.changes {
        spans.push(
            rune::Span::new(range.start, range.end)
                .bg(word_bg, 0.0)
                .color(word_ink),
        );
    }
    spans
}

/// Render a raw unified diff with the same `DiffView` parity as a fenced
/// `diff` code block (used by the activity tool panel).
pub(super) fn render_diff<S: TranscriptHost + 'static>(
    s: &S,
    which: Thread,
    key: &str,
    raw: &str,
) -> El {
    diff(s, which, key, raw)
}

/// Port of `DiffView.tsx`: header, numbered lines, 800-line collapse.
fn diff<S: TranscriptHost + 'static>(s: &S, which: Thread, key: &str, raw: &str) -> El {
    const MAX_VISIBLE: usize = 800;
    let files = rune_kit::diff::parse(raw);
    if files.is_empty() {
        return text("No text diff available for this file.")
            .font(TextStyle::new(12.5, 400.0))
            .color(ink("#52525b"));
    }
    let (add, del) = diff_totals(&files);
    let rows = diff_rows(&files);
    let toggle_key = format!("{key}-diff-all");
    let expanded = s.thread(which).expanded_diffs.contains(&toggle_key);
    let truncated = rows.len() > MAX_VISIBLE && !expanded;
    let visible = if truncated {
        &rows[..MAX_VISIBLE]
    } else {
        &rows[..]
    };
    let mono = {
        let mut style = TextStyle::new(12.0, 400.0).mono();
        style.line_height = 18.6;
        style
    };
    // The header inherits `.markdown-body`'s 1.85 line-height rather than the
    // table's 1.55, so its filename and stat rows are taller than the rows.
    let head_name = {
        let mut style = TextStyle::new(12.0, 400.0).mono();
        style.line_height = 12.0 * 1.85;
        style
    };
    let head_stats = {
        let mut style = TextStyle::new(11.0, 600.0).mono();
        style.line_height = 11.0 * 1.85;
        style
    };
    let line_no = |n: Option<u32>| {
        row()
            .w(42.0)
            .justify_end()
            .px(10.0)
            .border_sides([0.0, 1.0, 0.0, 0.0], rgba(39.0, 39.0, 42.0, 0.5))
            .border_layout()
            .child(
                text(n.map(|n| n.to_string()).unwrap_or_default())
                    .font(mono)
                    .color(ink("#52525b"))
                    // The browser sits the glyphs one device pixel lower in this line
                    // box than Rune; shift the paint, not the row.
                    .offset(0.0, 1.0),
            )
    };
    let mut body = col().key(format!("{key}-diff-lines")).w_full();
    for (i, row_spec) in visible.iter().enumerate() {
        match row_spec {
            DiffRow::File { path, add, del } => {
                body = body.child(
                    row()
                        .key(format!("{key}-diff-file-{i}"))
                        .w_full()
                        .items_center()
                        .justify_between()
                        .px(12.0)
                        .py(7.0)
                        .fill(rgba(24.0, 24.0, 27.0, 0.5))
                        .border_sides([0.0, 0.0, 1.0, 0.0], ink("#27272a"))
                        .border_layout()
                        .child(
                            text((*path).to_string())
                                .font(head_name)
                                .color(ink("#d4d4d8"))
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(
                            row()
                                .items_center()
                                .gap(8.0)
                                .child(
                                    text(format!("+{add}"))
                                        .font(head_stats)
                                        .color(ink("#34d399")),
                                )
                                .child(
                                    text(format!("-{del}"))
                                        .font(head_stats)
                                        .color(ink("#f87171")),
                                ),
                        ),
                );
            }
            DiffRow::Hunk { text: hunk, .. } => {
                body = body.child(
                    row()
                        .key(format!("{key}-diff-hunk-{i}"))
                        .w_full()
                        .px(12.0)
                        .py(5.0)
                        .fill(rgba(99.0, 102.0, 241.0, 0.06))
                        .border_sides([0.0, 0.0, 1.0, 0.0], rgba(39.0, 39.0, 42.0, 0.5))
                        .border_layout()
                        .child(
                            text(hunk.clone())
                                .font(mono)
                                .color(rgba(165.0, 180.0, 252.0, 0.9))
                                .wrap_anywhere(),
                        ),
                );
            }
            DiffRow::Line { line, lang } => {
                let (bg, fg, bar) = line_look(line.kind);
                let spans = diff_spans(line, *lang);
                let content = if spans.is_empty() {
                    text(if line.text.is_empty() {
                        " ".to_string()
                    } else {
                        line.text.clone()
                    })
                    .font(mono)
                    .color(fg)
                } else {
                    rune::rich(line.text.clone(), spans).font(mono).color(fg)
                }
                .pl(10.0)
                .pr(10.0)
                .grow(1.0)
                .min_w(0.0)
                .wrap_anywhere()
                .offset(0.0, 1.0);
                let mut row_el = row()
                    .key(format!("{key}-diff-{i}"))
                    .w_full()
                    .items_start()
                    .fill(bg)
                    .child(line_no(line.old))
                    .child(line_no(line.new))
                    .child(content);
                if let Some(bar) = bar {
                    row_el = row_el.child(
                        rune::el()
                            .key("bar")
                            .absolute(0.0, 0.0)
                            .w(2.0)
                            .h_full()
                            .fill(bar),
                    );
                }
                body = body.child(row_el);
            }
        }
    }
    let head = row()
        .key(format!("{key}-diff-head"))
        .w_full()
        .items_center()
        .justify_between()
        .px(12.0)
        .py(8.0)
        .fill(rgba(24.0, 24.0, 27.0, 0.5))
        .border_sides([0.0, 0.0, 1.0, 0.0], ink("#27272a"))
        .border_layout()
        .child(
            text(if files.len() == 1 {
                files[0]
                    .new_path
                    .as_deref()
                    .or(files[0].old_path.as_deref())
                    .unwrap_or("diff")
                    .to_string()
            } else {
                format!("{} files", files.len())
            })
            .font(head_name)
            .color(ink("#d4d4d8"))
            .truncate(),
        )
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(
                    text(format!("+{add}"))
                        .font(head_stats)
                        .color(ink("#34d399")),
                )
                .child(
                    text(format!("-{del}"))
                        .font(head_stats)
                        .color(ink("#f87171")),
                ),
        );
    let mut scroll = col()
        .key(format!("{key}-diff-scroll"))
        .w_full()
        .max_h(420.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(body);
    if rows.len() > MAX_VISIBLE {
        let label = if expanded {
            "Collapse".to_string()
        } else {
            format!("Show all {} lines", rows.len())
        };
        let label_style = {
            let mut style = TextStyle::new(11.5, 600.0);
            style.line_height = 11.5 * 1.85;
            style
        };
        // The reference UI keeps the expander inside the 420px scroller, below the table.
        scroll = scroll.child(
            row()
                .key(toggle_key.clone())
                .role("button")
                .label(label.clone())
                .focusable(true)
                .focus_ring(2.0, 2.0, ink("#ffffffb3"))
                .w_full()
                .items_center()
                .justify_center()
                .gap(6.0)
                .py(8.0)
                .fill(rgba(24.0, 24.0, 27.0, 0.4))
                .border_sides([1.0, 0.0, 0.0, 0.0], ink("#27272a"))
                .border_layout()
                .child(rune::el().size(13.0, 13.0).inert().shape(icon_chevron(
                    expanded,
                    13.0,
                    ink("#6ee7b7"),
                )))
                .child(text(label).font(label_style).color(ink("#6ee7b7")))
                .on_press(move |s: &mut S| {
                    let t = s.thread_mut(which);
                    let expanded = &mut t.expanded_diffs;
                    if !expanded.remove(&toggle_key) {
                        expanded.insert(toggle_key.clone());
                    }
                    t.body_rev = t.body_rev.wrapping_add(1);
                }),
        );
    }
    let card = col()
        .key(format!("{key}-diff-card"))
        .w_full()
        .radius(8.0)
        .border(1.0, ink("#27272a"))
        .fill(rgba(9.0, 9.0, 11.0, 0.6))
        .clip_rounded(8.0)
        .border_layout()
        .child(head)
        .child(scroll);
    // `CodeBlock` wraps `DiffView` in a second, softer rounded border.
    col()
        .key(format!("{key}-diff"))
        .w_full()
        .radius(12.0)
        .border(1.0, rgba(39.0, 39.0, 42.0, 0.6))
        .clip_rounded(12.0)
        .border_layout()
        .child(card)
}

/// The reference UI's table: rounded well, uppercase 600 header, hairline row rules.
fn table<S: TranscriptHost + 'static>(
    key: &str,
    headers: &[Vec<stark_kit::markdown::Inline>],
    rows: &[Vec<Vec<stark_kit::markdown::Inline>>],
    body: TextStyle,
) -> El {
    let _ = body;
    let head_style = {
        let mut style = TextStyle::new(13.0, 600.0);
        // The table's `leading-relaxed` (1.625), inherited by the header.
        style.line_height = 13.0 * 1.625;
        // `tracking-wider`.
        style.tracking = 0.65;
        style
    };
    let cell_style = {
        let mut style = TextStyle::new(14.5, 400.0);
        style.line_height = 14.5 * 1.625;
        style
    };
    let cols = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if cols == 0 {
        return col().key(format!("{key}-table"));
    }
    // Inline code is a padded, bordered inline box in the reference UI; `content_widths`
    // measures the glyphs alone, so add the 6px pad + 1px border on each side.
    let measure = |list: &[stark_kit::markdown::Inline], style: TextStyle| {
        let mut runs = Runs::default();
        inlines(&mut runs, list, false);
        let (_min, max) = rune::text::content_widths(&runs.text, &runs.spans, style);
        max + 14.0 * runs.codes.len() as f32
    };
    let mut max = vec![0.0f32; cols];
    for (j, cell) in headers.iter().enumerate() {
        let mut runs = Runs::default();
        inlines(&mut runs, cell, false);
        let upper = runs.text.to_uppercase();
        let (_min, ma) = rune::text::content_widths(&upper, &runs.spans, head_style);
        max[j] = max[j].max(ma + 14.0 * runs.codes.len() as f32);
    }
    for row_cells in rows {
        for (j, cell) in row_cells.iter().enumerate().take(cols) {
            max[j] = max[j].max(measure(cell, cell_style));
        }
    }
    let wanted: Vec<f32> = (0..cols).map(|j| (max[j] + 40.0).max(40.0)).collect();
    let total: f32 = wanted.iter().sum();
    let frac: Vec<f32> = wanted.iter().map(|w| w / total).collect();
    let mut head = row()
        .key(format!("{key}-thead"))
        .w_full()
        .fill(rgba(24.0, 24.0, 27.0, 0.4));
    for (j, frac) in frac.iter().enumerate() {
        let cell = headers.get(j).map(Vec::as_slice).unwrap_or(&[]);
        let mut runs = Runs::default();
        inlines(&mut runs, cell, false);
        runs.text = runs.text.to_uppercase();
        let e = rich::<S>(format!("{key}-th-{j}"), runs, head_style, ink("#d4d4d8"))
            .w_frac(*frac)
            .px(20.0)
            .pt(14.0)
            // Rune snaps a 0.5pt border to one device pixel; take the half
            // point out of padding so the header lands on the reference UI's 49.625.
            .pb(13.5)
            .border_sides([0.0, 0.0, 1.0, 0.0], rgba(255.0, 255.0, 255.0, 0.15))
            .border_layout();
        head = head.child(e);
    }
    let mut table = col().key(format!("{key}-table")).w_full().child(head);
    for (r, cells) in rows.iter().enumerate() {
        let mut tr = row()
            .key(format!("{key}-tr-{r}"))
            .w_full()
            .hover(rgba(255.0, 255.0, 255.0, 0.02));
        for (j, frac) in frac.iter().enumerate() {
            let cell = cells.get(j).map(Vec::as_slice).unwrap_or(&[]);
            let mut runs = Runs::default();
            inlines(&mut runs, cell, false);
            let code_cell = !runs.codes.is_empty();
            let e = rich::<S>(
                format!("{key}-td-{r}-{j}"),
                runs,
                cell_style,
                ink("#d4d4d8"),
            )
            .w_frac(*frac)
            .px(20.0)
            .pt(14.0)
            // The mono line box runs 1.375pt taller than the 23.5625 line;
            // The reference UI's inline box adds only 0.375, so take 1pt off the bottom.
            .pb(if code_cell { 13.0 } else { 14.0 })
            .border_sides([0.0, 0.0, 1.0, 0.0], rgba(255.0, 255.0, 255.0, 0.08))
            .border_layout();
            tr = tr.child(e);
        }
        table = table.child(tr);
    }
    col()
        .key(format!("{key}-table-wrap"))
        .w_full()
        .radius(12.0)
        .border(1.0, rgba(255.0, 255.0, 255.0, 0.12))
        .border_layout()
        .fill(rgba(9.0, 9.0, 11.0, 0.2))
        .clip_rounded(12.0)
        // The reference UI's collapsed last-row border leaves half a point below the rows.
        .pb(0.5)
        .child(table)
}

#[cfg(test)]
mod streaming_tests {
    use super::*;

    #[test]
    fn mermaid_fences_render_supported_diagrams_and_fall_back() {
        assert!(mermaid_block("m1", "flowchart LR\n  A[Start] --> B[Done]").is_some());
        assert!(mermaid_block("m2", "kanban\n  todo").is_none());
        assert!(mermaid_block("m3", "sequenceDiagram\n  Alice->>Bob: Hi").is_some());
    }

    #[test]
    fn two_mermaid_diagrams_mount_under_their_own_keys() {
        struct Empty;
        fn view(_: &Empty, _: &mut rune::Cx<Empty>) -> El {
            col()
                .key("two-mermaid")
                .child(mermaid_block("m1", "flowchart LR\n  A --> B").unwrap())
                .child(mermaid_block("m2", "flowchart LR\n  C --> D").unwrap())
        }
        let mut rt = rune::Runtime::new(Empty, view, (800.0, 600.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("m1-mermaid").is_some());
        assert!(rt.find("m2-mermaid").is_some());
    }

    #[test]
    fn task_items_keep_the_source_space_plain_ones_do_not() {
        use stark_kit::markdown::{Block, Inline};
        let blocks = vec![Block::Para(vec![Inline::Text("hi".into())])];
        let spaced = prepend_space(&blocks);
        assert_eq!(
            spaced,
            vec![Block::Para(vec![
                Inline::Text(" ".into()),
                Inline::Text("hi".into())
            ])]
        );
        // Empty items and non-para first blocks pass through untouched.
        assert!(prepend_space(&[]).is_empty());
    }

    #[test]
    fn inline_code_gets_breathing_room() {
        use stark_kit::markdown::Inline;
        let mut runs = Runs::default();
        inlines(
            &mut runs,
            &[
                Inline::Text("is ".into()),
                Inline::Code("General".into()),
                Inline::Text(" (the".into()),
            ],
            false,
        );
        assert!(
            runs.text.starts_with("is \u{2002}General\u{2002} "),
            "spaces stay around the code well: {:?}",
            runs.text
        );
        // Word-adjacent code gets two EN spaces so the 6px pad cannot overlap.
        let mut tight = Runs::default();
        inlines(
            &mut tight,
            &[Inline::Text("foo".into()), Inline::Code("bar".into())],
            false,
        );
        assert!(tight.text.starts_with("foo\u{2002}\u{2002}bar"));
    }

    #[test]
    fn inline_code_carries_bordered_well() {
        use stark_kit::markdown::Inline;
        let mut runs = Runs::default();
        inlines(
            &mut runs,
            &[Inline::Code("code".into()), Inline::Text(" and ".into())],
            false,
        );
        assert_eq!(runs.codes, vec![(0, 4)]);
        // Exactly one paint-only well at the code bytes (fill + 1px ring are
        // set at construction; the border itself is verified on pixels).
        assert_eq!(runs.highlights.len(), 1);
        assert_eq!(runs.highlights[0].range(), 0..4);
    }

    #[test]
    fn short_hunk_without_counts_starts_at_one() {
        // The reference UI's hunk regex makes the `,count` optional; rune-kit
        // parses the same short form and keeps word-change ranges.
        let files = rune_kit::diff::parse(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n",
        );
        assert_eq!(files.len(), 1);
        let lines = &files[0].hunks[0].lines;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].old, Some(1));
        assert_eq!(lines[0].new, None);
        assert_eq!(lines[0].kind, rune_kit::diff::LineKind::Removed);
        assert_eq!(lines[1].old, None);
        assert_eq!(lines[1].new, Some(1));
        assert_eq!(lines[1].kind, rune_kit::diff::LineKind::Added);
    }

    #[test]
    fn syntax_feature_colors_code() {
        assert!(
            rune_kit::syntax::known("rust"),
            "the rune-kit syntax feature must be on for code fences"
        );
        assert!(
            !rune_kit::syntax::Highlighter::builtin()
                .highlight(Some("rust"), "fn main() {}")
                .is_empty(),
            "the built-in Rust lexer must paint tokens"
        );
    }

    #[test]
    fn parsed_diff_keeps_word_changes() {
        let files = rune_kit::diff::parse(
            "diff --git a/x b/x
--- a/x
+++ b/x
@@ -1 +1 @@
-let value = 1;
+let value = 2;
",
        );
        let rows = diff_rows(&files);
        assert!(rows.iter().any(|row| matches!(
            row,
            DiffRow::Line { line, .. } if !line.changes.is_empty()
        )));
    }

    #[test]
    fn unclosed_fence_splits_at_its_line_start() {
        let body = "Intro\n\n```rust\nfn main() {\n";
        let split = stream_split(body);
        assert_eq!(&body[..split], "Intro\n\n");
        assert_eq!(&body[split..], "```rust\nfn main() {\n");
        assert_eq!(
            parse_open_fence(&body[split..]),
            Some(("rust".to_string(), "fn main() {\n".to_string()))
        );
    }

    #[test]
    fn closed_fences_stay_whole() {
        let body = "```rust\nfn main() {}\n```\n\nafter";
        assert_eq!(stream_split(body), body.len());
    }

    #[test]
    fn fence_without_a_language_or_newline_is_not_a_card() {
        assert_eq!(parse_open_fence("```"), None);
        assert_eq!(parse_open_fence("```   \ncode"), None);
        assert_eq!(
            parse_open_fence("```text\ncode"),
            Some(("text".to_string(), "code".to_string()))
        );
    }

    #[test]
    fn dangling_marker_drops_only_when_the_prefix_opened_it() {
        assert_eq!(strip_dangling_marker("and **", "an **open** bold"), "and ");
        assert_eq!(strip_dangling_marker("and **", "plain text"), "and **");
        assert_eq!(strip_dangling_marker("code `", "an `open` span"), "code ");
        assert_eq!(strip_dangling_marker("tilde ~~", "a ~~strike"), "tilde ");
    }
}
