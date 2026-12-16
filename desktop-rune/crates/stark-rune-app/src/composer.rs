//! Shared composer card — the `.premium-surface` prompt dock.
//!
//! Used docked in the transcript view and floating over the canvas map.
//! Voice button and live `text_input` binding arrive next; the input is static
//! text for now.

use rune::{col, row, text, El};

fn ink(hex: &'static str) -> rune::Color {
    rune::color::hex(hex).unwrap_or(rune::Color::BLACK)
}

/// The live-mode orbit: one dash travelling around the button's rounded square.
///
/// Drawn as an animated SVG icon so Rune's icon renderer advances the dash
/// itself (`stroke-dashoffset` SMIL), in the glyph atlas. Paint-only: no app
/// rebuild per frame, no `LoopSpec` workaround, and the stroke follows the
/// exact rounded-rect path. `pathLength` keeps the old 32/71 period (≈103 pt)
/// regardless of the 0.8 pt inset that keeps the 1.6 pt stroke inside the box.
static VOICE_ORBIT: rune::Icon = rune::Icon {
    name: "stark-voice-orbit",
    view: 30.0,
    body: r##"<rect x="0.8" y="0.8" width="28.4" height="28.4" rx="9.2" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="butt" stroke-dasharray="32 71" pathLength="103"><animate attributeName="stroke-dashoffset" from="0" to="-103" dur="1.6s" repeatCount="indefinite"/></rect>"##,
};

#[cfg(test)]
mod orbit_tests {
    #[test]
    fn voice_orbit_icon_has_ink() {
        let coverage = rune::text::icon_coverage(&super::VOICE_ORBIT, 30);
        assert!(
            coverage.iter().any(|&v| v > 0),
            "the orbit icon must rasterise a stroke"
        );
    }
}

/// Boxed press handler (keeps the card signature small).
pub type Press<S> = std::rc::Rc<dyn Fn(&mut S)>;
/// Boxed pick handler (model rows carry their id).
pub type Pick<S> = std::rc::Rc<dyn Fn(&mut S, String)>;

/// Lucide `AudioLines` (16pt) inside the voice toggle.
fn voice_icon(color: rune::Color) -> rune::Shape {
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
        .stroke_path(&p, crate::lucide_stroke(16.0), rune::LineCap::Round, color)
        .view_box(24.0, 24.0)
}

/// Live-mode toggle. The dock only arms: white disc + black equalizer bars
/// while armed, calm grey while off. Capture itself starts only from the
/// island's mic (or Ctrl+Space while armed). `S` is the owning view's state
/// type.
///
/// While armed, one dash of an inner border ring orbits the button and the
/// bars shimmer. Both are paint-only loops: no shell wake, no rebuild. The
/// ring follows the button's rounded square, not a separate circle.
pub(crate) fn voice_button<S: 'static>(
    voice: &crate::voice::VoiceMeter,
    on_voice: impl Fn(&mut S) + 'static,
) -> El {
    let active = voice.armed || voice.live;
    let mut button = rune::el()
        .key("composer-voice")
        .role("button")
        .focusable(true)
        .label(if active {
            "Live mode on — press to turn off"
        } else {
            "Turn live mode on"
        })
        .size(32.0, 32.0)
        .radius(11.0)
        .center()
        .on_press(on_voice)
        .press_scale(0.96);
    if active {
        // Five bars on staggered opacity loops, so the mark itself reads as
        // live audio instead of a static glyph.
        let mut bars = rune::row()
            .key("composer-voice-bars")
            .h(16.0)
            .items_center()
            .justify_center()
            .gap(2.0)
            .inert();
        const BAR_H: [f32; 5] = [6.0, 11.0, 16.0, 9.0, 13.0];
        for (i, h) in BAR_H.iter().enumerate() {
            bars = bars.child(
                rune::el()
                    .key(format!("composer-voice-bar-{i}"))
                    .w(2.0)
                    .h(*h)
                    .radius(1.0)
                    .fill(ink("#111113"))
                    .looping(rune::LoopSpec::opacity(1.2, i as f64 * 0.13, 0.35, 1.0))
                    .inert(),
            );
        }
        // One long dash on a ring just inside the disc, fully over the white
        // fill (an element's own border draws at the outer edge and half of
        // it would blend into the dark dock). The gaps show white, so the
        // visible line is a border segment travelling around the rounded
        // square rather than a separate ring or dots.
        //
        // The travel is Rune's own animated-icon support: an SVG
        // `<animate attributeName="stroke-dashoffset">` rasterised in the icon
        // atlas, so the renderer advances it without rebuilding the app and
        // the segment follows the exact rounded-square path. Display-rate
        // sampling keeps the orbit smooth at 60/120 Hz instead of the icon
        // default 30 Hz, still skipping atlas writes when coverage is unchanged.
        let orbit = rune::icon(&VOICE_ORBIT, 30.0)
            .key("composer-voice-border")
            .absolute(1.0, 1.0)
            .color(ink("#111113"))
            .icon_anim_fps(0.0)
            .inert();
        button = button.fill(ink("#ffffff")).child(bars).child(orbit);
    } else {
        button = button
            .fill(ink("#303035"))
            // `.prompt-voice-button:hover` replaces the fill and lifts the
            // icon; both are opaque, so the overlay replaces them exactly.
            .hover(ink("#404047"))
            .hover_group()
            .child(
                rune::el()
                    .key("composer-voice-dot")
                    .size(16.0, 16.0)
                    .inert()
                    .child(crate::motion::hover_icon(
                        16.0,
                        voice_icon(ink("#b6b6be")),
                        voice_icon(ink("#f5f5f6")),
                    )),
            );
    }
    button
}

/// Run-target toggle (`radiogroup`): Local active is zinc-on-zinc-800,
/// Cloud active is sky with a pulsing cloud; inactive sides are dim zinc.
/// Sending from Cloud hands the chat to the VPS and switches the backend.
/// Once the app is on a cloud backend the toggle becomes a static badge so a
/// prompt cannot be handed to the same machine again.
/// Lucide `CloudOff` / `Cloud` at a 12pt box for the run-target toggle.
fn cloud_icon(off: bool, color: rune::Color) -> rune::Shape {
    if off {
        crate::icons::cloud_off(12.0, color)
    } else {
        crate::icons::cloud(12.0, color)
    }
}

pub(crate) fn target_toggle<S: 'static>(
    target: &str,
    on_local: impl Fn(&mut S) + 'static,
    on_cloud: impl Fn(&mut S) + 'static,
) -> El {
    if crate::transport::is_remote_backend() {
        return row()
            .key("composer-target-cloud-backend")
            .items_center()
            .gap(4.0)
            .px(8.0)
            .py(6.0)
            .radius(8.0)
            .fill(ink("#0c4a6e55"))
            .border(1.0, ink("#0ea5e955"))
            .border_layout()
            .child(
                rune::el()
                    .size(12.0, 12.0)
                    .inert()
                    .shape(crate::icons::cloud(12.0, ink("#bae6fd"))),
            )
            .child(
                text("Cloud backend".to_string())
                    .font(rune::tok::TextStyle::new(10.5, 550.0))
                    .color(ink("#bae6fd")),
            );
    }
    let cloud_active = target == "cloud";
    let mut cloud = rune::el()
        .key("composer-target-cloud-icon")
        .size(12.0, 12.0)
        .inert()
        .shape(cloud_icon(
            !cloud_active,
            ink(if cloud_active { "#e4e4e7" } else { "#71717a" }),
        ));
    if cloud_active {
        // The reference UI pulses the cloud icon (`animate-pulse`); same rhythm here.
        cloud = cloud.looping(rune::LoopSpec::opacity(2.0, 0.0, 0.4, 1.0));
    }
    row()
        .key("composer-target")
        .items_center()
        .radius(8.0)
        .fill(ink("#00000000"))
        .border(1.0, ink("#27272a"))
        .border_layout()
        .child(
            text("Local".to_string())
                .key("composer-target-local")
                .role("button")
                .focusable(true)
                .label("Run on Local — click to target Cloud (VPS)")
                .font({
                    // `text-[11px]` at the reference 1.5 line-height.
                    let mut style = rune::tok::TextStyle::new(11.0, 500.0);
                    style.line_height = 16.5;
                    style
                })
                .px(8.0)
                .py(6.0)
                .radius(6.0)
                .fill(ink(if cloud_active { "#00000000" } else { "#27272a" }))
                .color(ink(if cloud_active { "#71717a" } else { "#f4f4f5" }))
                .on_press(on_local),
        )
        .child(
            row()
                .key("composer-target-cloud")
                .items_center()
                .gap(4.0)
                .role("button")
                .focusable(true)
                .label("Run on Cloud (VPS) — preference saved per chat")
                .px(8.0)
                .py(6.0)
                .radius(6.0)
                .fill(ink(if cloud_active {
                    "#a1a1aa66"
                } else {
                    "#00000000"
                }))
                .hover_group()
                .on_press(on_cloud)
                .child(cloud)
                .child({
                    let mut label = text("Cloud".to_string())
                        .font({
                            let mut style = rune::tok::TextStyle::new(11.0, 500.0);
                            style.line_height = 16.5;
                            style
                        })
                        .color(ink(if cloud_active { "#e4e4e7" } else { "#71717a" }));
                    if !cloud_active {
                        label = label.group_color(ink("#d4d4d8"));
                    }
                    label
                }),
        )
}

/// While `running` the send circle becomes the Stop square
/// (`index.css .send-button.stop`: white circle, dark square, "Stop
/// execution") and presses `on_cancel` — the reference UI's `isRunning && empty → Stop`
/// simplified: a live run always stops first, a second prompt waits its turn.
/// A smooth circle as four cubic arcs (Rune has no arc primitive; the usage
/// ring is a scaled SVG circle, so a tessellated track shows as dots).
fn circle_path(cx: f32, cy: f32, r: f32) -> rune::Path {
    const K: f32 = 0.552_284_8;
    let k = r * K;
    rune::Path::new()
        .move_to([cx, cy - r])
        .cubic_to([cx + k, cy - r], [cx + r, cy - k], [cx + r, cy])
        .cubic_to([cx + r, cy + k], [cx + k, cy + r], [cx, cy + r])
        .cubic_to([cx - k, cy + r], [cx - r, cy + k], [cx - r, cy])
        .cubic_to([cx - r, cy - k], [cx - k, cy - r], [cx, cy - r])
        .close()
}

/// A translucent annulus as a single fill: Rune blends translucent strokes
/// twice wherever neighbouring segments meet, which brightens a stroked ring
/// (~13% track renders at ~24%). Outer ring clockwise, inner reversed, with
/// The slit tucked under the 12 o'clock progress cap.
fn ring_fill(cx: f32, cy: f32, r_in: f32, r_out: f32) -> Vec<[f32; 2]> {
    const N: usize = 96;
    let mut pts = Vec::with_capacity(N * 2);
    let at = |i: usize, r: f32| {
        let a = -std::f32::consts::FRAC_PI_2 + (i as f32 / N as f32) * 2.0 * std::f32::consts::PI;
        [cx + r * a.cos(), cy + r * a.sin()]
    };
    for i in 0..N {
        pts.push(at(i, r_out));
    }
    for i in (0..N).rev() {
        pts.push(at(i, r_in));
    }
    pts
}

/// Usage orb (`usage-orb`): 31px circle, tabular number = context percent,
/// ring track underneath. The reference UI scales a 40-unit SVG circle (r16, stroke 3)
/// into a 29pt box inset 1pt, so the drawn radius is 11.6 and the stroke
/// 2.175. The progress arc is tessellated (round caps, 3px-equivalent).
pub(crate) fn usage_orb<S: 'static>(
    key: &str,
    usage: &super::rune_transcript::UsageTotals,
    on_usage: impl Fn(&mut S) + 'static,
) -> El {
    const RADIUS: f32 = 11.6;
    const WIDTH: f32 = 2.175;
    let pct = usage.context_percent();
    let ring_ink = if pct >= 95.0 {
        "#f87171"
    } else if pct >= 85.0 {
        "#a1a1aa"
    } else {
        "#e5e5e8"
    };
    let number_ink = if pct >= 95.0 {
        "#f87171"
    } else if pct >= 85.0 {
        "#a1a1aa"
    } else {
        "#dadade"
    };
    // Tessellated arc from 12 o'clock, clockwise, over `pct` of the circle.
    let mut pts = Vec::new();
    let steps = 64usize;
    let frac = (pct / 100.0).clamp(0.0, 1.0);
    let n = (frac * steps as f64).round() as usize;
    for i in 0..=n.min(steps) {
        let a =
            -std::f32::consts::FRAC_PI_2 + (i as f32 / steps as f32) * 2.0 * std::f32::consts::PI;
        pts.push([15.5 + RADIUS * a.cos(), 15.5 + RADIUS * a.sin()]);
    }
    let mut orb = rune::el()
        .key("composer-usage")
        .role("button")
        .focusable(true)
        .label(format!("Context {:.0}% of 1M", pct))
        .size(31.0, 31.0)
        .radius(15.5)
        .center()
        .hover(ink("#ffffff0e"))
        .hover_group()
        .on_press(move |s: &mut S| on_usage(s))
        .child(
            rune::el()
                .group_color(ink("#ffffff"))
                .child(crate::rune_transcript::with_kit(|kit| {
                    // A rolling number, not a static text node: a context
                    // change rolls only the digits that changed, as the
                    // SwiftUI odometer upstream does.
                    rune_kit::RollingText::new(format!("{key}-usage-value"), format!("{:.0}", pct))
                        .value(pct)
                        .font(crate::motion::tabular(rune::tok::TextStyle::new(
                            9.0, 400.0,
                        )))
                        .color(ink(number_ink))
                        .build(kit)
                })),
        );
    // Track ring (`.usage-ring-track`): always visible, even at 0%.
    orb = orb.child(
        rune::el()
            .key("composer-usage-track")
            .absolute(0.0, 0.0)
            .size(31.0, 31.0)
            .inert()
            .shape(rune::Shape::new().fill(
                ring_fill(15.5, 15.5, RADIUS - WIDTH / 2.0, RADIUS + WIDTH / 2.0),
                ink("#ffffff21"),
            )),
    );
    if n == 0 && frac <= 0.0 {
        // `strokeDasharray: "0 100"` with a round cap paints a single dot.
        orb = orb.child(
            rune::el()
                .key("composer-usage-ring")
                .absolute(0.0, 0.0)
                .size(31.0, 31.0)
                .inert()
                .shape(rune::Shape::new().fill_path(
                    &circle_path(15.5, 15.5 - RADIUS, WIDTH / 2.0),
                    ink(ring_ink),
                )),
        );
    } else if !pts.is_empty() {
        orb = orb.child(
            rune::el()
                .key("composer-usage-ring")
                .absolute(0.0, 0.0)
                .size(31.0, 31.0)
                .inert()
                .shape(rune::Shape::new().stroke_with(
                    pts,
                    false,
                    WIDTH,
                    rune::LineCap::Round,
                    ink(ring_ink),
                )),
        );
    }
    orb
}

/// Usage popover: Cost / Tokens / Context / Cache rows + View details.
/// The reference UI portals it above the orb (or below when the window is short); the
/// anchored overlay reproduces that placement and flips at the edges.
pub(crate) fn usage_popover<S: 'static>(
    usage: &super::rune_transcript::UsageTotals,
    on_stats: Press<S>,
) -> El {
    let line = |key: &str, label: &str, value: String| {
        row()
            .key(format!("composer-usage-{key}"))
            .w_full()
            .items_center()
            .child(
                text(label.to_string())
                    .grow(1.0)
                    .font(rune::tok::TextStyle::new(11.0, 400.0))
                    .color(ink("#a2a2aa")),
            )
            .child(
                text(value)
                    .font(crate::motion::tabular(rune::tok::TextStyle::new(
                        11.0, 500.0,
                    )))
                    .color(ink("#e8e8eb")),
            )
    };
    let cache_rate = if usage.input > 0 {
        (usage.cache_hit as f64 / usage.input as f64) * 100.0
    } else {
        0.0
    };
    col()
        .key("composer-usage-popover")
        .anchored_fit("composer-usage", rune::Side::Top, rune::Align::End, 9.0)
        .anchored_round()
        .w(190.0)
        .gap(3.0)
        .transition(crate::motion::popover_enter())
        .radius(12.0)
        .fill(ink("#252529"))
        .border(1.0, ink("#ffffff1f"))
        .px(10.0)
        .py(8.0)
        .child(
            text("Usage".to_string())
                .font(rune::tok::TextStyle::new(12.0, 600.0))
                .color(ink("#f0f0f2")),
        )
        .child(line("cost", "Cost", format!("${:.5}", usage.cost)))
        .child(line(
            "tokens",
            "Tokens",
            (usage.input + usage.output).to_string(),
        ))
        .child(line("context", "Context", usage.active.to_string()))
        .child(line("cache", "Cache", format!("{cache_rate:.1}%")))
        .child(
            text("View details".to_string())
                .key("composer-usage-details")
                .role("button")
                .focusable(true)
                .label("Open usage details")
                .font(rune::tok::TextStyle::new(11.0, 400.0))
                .w_full()
                .py(8.0)
                .color(ink("#e8e8eb"))
                .on_press(move |s: &mut S| on_stats(s)),
        )
}

/// A small provider mark: the gateway's initial in its family colour. Upstream
/// draws brand SVGs from `provider_icons`; Stark keeps a compact tablet mark so
/// the pill stays legible at 11pt and no extra icon crate is pulled in.
fn provider_mark(label: &str) -> El {
    let lower = label.to_ascii_lowercase();
    let (bg, fg) = if lower.contains("anthropic") || lower.contains("claude") {
        ("#3b2a20", "#f0b37e")
    } else if lower.contains("openai") || lower.contains("gpt") {
        ("#0f2b24", "#7ee0b5")
    } else if lower.contains("google") || lower.contains("gemini") {
        ("#1b243b", "#8fb4ff")
    } else if lower.contains("openrouter") {
        ("#2a1f3b", "#c4a7ff")
    } else if lower.contains("local") || lower.contains("ollama") {
        ("#222226", "#c9c9d1")
    } else {
        ("#1f2a24", "#9ad7b4")
    };
    let initial = label
        .trim()
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('P');
    rune::el()
        .key(format!("composer-provider-mark-{label}"))
        .size(14.0, 14.0)
        .radius(4.0)
        .fill(ink(bg))
        .center()
        .child(
            text(initial.to_string())
                .font(rune::tok::TextStyle::new(8.5, 700.0))
                .color(ink(fg)),
        )
}

/// Provider pill (`provider-trigger`): live gateway label, amber when the
/// key is missing or the provider reports an error. Opens the agents &
/// providers modal, like the reference UI.
pub(crate) fn provider_pill<S: 'static>(
    label: &str,
    warn: bool,
    on_config: Press<S>,
    hover: &crate::motion::HoverSet,
) -> El {
    let border = hover.border("composer-provider-border", ink("#ffffff12"));
    let set_border = border.clone();
    row()
        .key("composer-provider")
        .role("button")
        .focusable(true)
        .label("Configure agents and providers")
        .items_center()
        .gap(6.0)
        .px(8.0)
        .py(7.0)
        .radius(9.0)
        .fill(rune::Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 0.04,
        })
        .border(1.0, ink("#ffffff12"))
        .border_layout()
        // `.provider-trigger:hover` replaces the 4% wash with 8% over the
        // dock. Rune's hover overlay composites over the pill's own fill, so
        // use the opaque result of 8% white over the dock instead.
        .hover(crate::motion::hover_replace(
            rune::Color {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.04,
            },
            rune::Color {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.08,
            },
            ink("#101013"),
        ))
        .live_border(border.smooth(crate::motion::HOVER_SPRING))
        .hover_group()
        .on_hover_change(move |_s: &mut S, inside, tx| {
            set_border.set(if inside {
                ink("#ffffff1f")
            } else {
                ink("#ffffff12")
            });
            tx.live_only();
        })
        .on_press(move |s: &mut S| on_config(s))
        .child(provider_mark(label))
        .child(
            text(if label.is_empty() {
                "Provider".to_string()
            } else {
                label.to_string()
            })
            .font({
                // `.provider-trigger`: font-size 11px, line-height 1.
                let mut style = rune::tok::TextStyle::new(11.0, 400.0);
                style.line_height = 11.0;
                style
            })
            .color(ink(if warn { "#a1a1aa" } else { "#c9c9d1" }))
            .group_color(ink("#ededf1")),
        )
}

/// Model dropup (`provider-dropup`): trigger with the current model +
/// chevron, menu with Automatic Fallback head row + one row per model, check
/// on the selected. Only mounted when options exist.
pub(crate) fn model_dropup<S: 'static>(
    model: &str,
    models: &[super::rune_transcript::ModelOption],
    open: bool,
    menu: Press<S>,
    pick: Pick<S>,
    hover: &crate::motion::HoverSet,
) -> El {
    let border = hover.border("composer-model-border", ink("#ffffff12"));
    let set_border = border.clone();
    let close = menu.clone();
    let mut wrap = col().key("composer-model").gap(4.0);
    let current = if model.is_empty() {
        "Automatic Fallback".to_string()
    } else {
        models
            .iter()
            .find(|m| m.id == model)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| model.to_string())
    };
    wrap = wrap.child(
        row()
            .key("composer-model-trigger")
            .items_center()
            .gap(4.0)
            .role("button")
            .focusable(true)
            .label("Model")
            .px(8.0)
            .py(7.0)
            .radius(9.0)
            .fill(rune::Color {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.04,
            })
            .border(1.0, ink("#ffffff12"))
            .hover(crate::motion::hover_replace(
                rune::Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 0.04,
                },
                rune::Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 0.08,
                },
                ink("#101013"),
            ))
            .live_border(border.smooth(crate::motion::HOVER_SPRING))
            .hover_group()
            .on_hover_change(move |_s: &mut S, inside, tx| {
                set_border.set(if inside {
                    ink("#ffffff1f")
                } else {
                    ink("#ffffff12")
                });
                tx.live_only();
            })
            .on_press(move |s: &mut S| menu(s))
            .child(
                text(current)
                    .font(rune::tok::TextStyle::new(11.0, 400.0))
                    .color(ink("#c9c9d1"))
                    .group_color(ink("#ededf1")),
            )
            .child({
                let chevron =
                    |color: rune::Color| crate::icons::lucide(&["m6 9 6 6 6-6"], 10.0, 2.0, color);
                rune::el()
                    .size(10.0, 10.0)
                    .inert()
                    .rotate(if open { std::f32::consts::PI } else { 0.0 })
                    .rotate_motion(crate::motion::ROTATE)
                    .child(crate::motion::hover_icon(
                        10.0,
                        chevron(ink("#71717a")),
                        chevron(ink("#e4e4e7")),
                    ))
            }),
    );
    if open {
        let mut menu_col = col()
            .key("composer-model-menu")
            .role("menu")
            .label("Model")
            .focus_group()
            .focus_return("composer-model-trigger")
            // The reference UI `.model-menu`: width 264, max-height 280, absolute above
            // The trigger with an 8 pt gap. `anchored_fit` flips it below and
            // bounds it at small window heights.
            .anchored_fit(
                "composer-model-trigger",
                rune::Side::Top,
                rune::Align::Start,
                8.0,
            )
            .w(264.0)
            .max_h(280.0)
            .gap(2.0)
            .transition(crate::motion::menu_enter())
            .radius(9.0)
            .fill(ink("#17171b"))
            .border(1.0, ink("#ffffff14"))
            .px(6.0)
            .py(4.0)
            .modal(true, move |s: &mut S| close(s));
        let head_selected = model.is_empty() || model == "Automatic Fallback";
        menu_col = menu_col.child(model_row::<S>(
            "Automatic Fallback",
            "Automatic Fallback",
            head_selected,
            pick.clone(),
        ));
        for m in models {
            menu_col = menu_col.child(model_row::<S>(&m.id, &m.name, m.id == model, pick.clone()));
        }
        wrap = wrap.child(menu_col);
    }
    wrap
}

/// One model menu row with a check on the selected (`provider-item`).
fn model_row<S: 'static>(id: &str, name: &str, selected: bool, pick: Pick<S>) -> El {
    let target = id.to_string();
    let mut el = row()
        .key(format!("composer-model-{target}"))
        .w_full()
        .items_center()
        .gap(6.0)
        .px(8.0)
        .py(6.0)
        .radius(6.0)
        .fill(if selected {
            ink("#a1a1aa24")
        } else {
            ink("#00000000")
        })
        .role("menuitem")
        .label(format!("Use {name}"))
        .focusable(true)
        .focus_selected(selected)
        // `.model-menu button:hover` is the same violet wash as `.selected`;
        // one highlight serves pointer and arrow keys, as NSMenu does.
        .focus_highlight(ink("#a1a1aa24"));
    if !selected {
        el = el.hover(ink("#a1a1aa24")).hover_group();
    }
    el.on_press(move |s: &mut S| pick(s, target.clone()))
        .child(
            text(name.to_string())
                .grow(1.0)
                .font(rune::tok::TextStyle::new(11.0, 400.0))
                .color(ink(if selected { "#f4f4f5" } else { "#d4d4d8" }))
                .group_color(ink("#f4f4f5")),
        )
        .child(
            text(if selected { "✓" } else { "" }.to_string())
                .font(rune::tok::TextStyle::new(11.0, 600.0))
                .color(ink("#f4f4f5")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Cx, Env, Runtime};
    use std::rc::Rc;

    fn models() -> Vec<super::super::rune_transcript::ModelOption> {
        vec![
            super::super::rune_transcript::ModelOption {
                id: "fast".to_string(),
                name: "Fast".to_string(),
                context: 0,
            },
            super::super::rune_transcript::ModelOption {
                id: "deep".to_string(),
                name: "Deep".to_string(),
                context: 0,
            },
        ]
    }

    fn view_model_menu(top: &f32, _: &mut Cx<f32>) -> El {
        let models = models();
        let hover = crate::motion::HoverSet::default();
        col()
            .w_full()
            .h_full()
            .pt(*top)
            .pl(40.0)
            .child(model_dropup::<f32>(
                "",
                &models,
                true,
                Rc::new(|_: &mut f32| {}),
                Rc::new(|_: &mut f32, _: String| {}),
                &hover,
            ))
    }

    #[test]
    fn anchored_model_menu_does_not_grow_the_dock_and_flips() {
        let env = Env::new(true, 1.0);
        let mut rt = Runtime::new(250.0, view_model_menu, (600.0, 400.0), env);
        rt.frame(0.0);
        let (menu, _) = rt.presented("composer-model-menu").expect("menu mounted");
        let (trigger, _) = rt
            .presented("composer-model-trigger")
            .expect("trigger mounted");
        let (dock, _) = rt.presented("composer-model").expect("dock mounted");
        assert!((menu[2] - 264.0).abs() < 0.51, "menu width {}", menu[2]);
        assert!(
            (menu[0] - trigger[0]).abs() < 0.51,
            "start-aligned: menu {} trigger {}",
            menu[0],
            trigger[0]
        );
        assert!(
            menu[1] + menu[3] <= trigger[1] - 7.5,
            "8 pt above the trigger: menu {}..{} trigger {}",
            menu[1],
            menu[1] + menu[3],
            trigger[1]
        );
        assert!(
            (dock[3] - trigger[3]).abs() < 0.51,
            "absolute menu must not grow the wrapper: dock {} trigger {}",
            dock[3],
            trigger[3]
        );

        let mut rt = Runtime::new(20.0, view_model_menu, (600.0, 400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (menu, _) = rt.presented("composer-model-menu").expect("menu mounted");
        let (trigger, _) = rt
            .presented("composer-model-trigger")
            .expect("trigger mounted");
        assert!(
            menu[1] >= trigger[1] + trigger[3] + 7.5,
            "flips below at the top edge: menu {} trigger bottom {}",
            menu[1],
            trigger[1] + trigger[3]
        );
    }
}
