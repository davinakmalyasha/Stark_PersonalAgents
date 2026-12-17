//! Full-screen reply-video overlay (Stark host port of upstream
//! `opencode-feature-files` `video::{enter_reply_fullscreen, fullscreen_overlay,
//! fullscreen_key, poll}` reply path).
//!
//! Upstream owns this surface inside the Files split panes; Stark keeps its
//! own shell and mounts the same overlay at the transcript/shell/canvas roots,
//! driven through `TimelineHost::fullscreen_reply_video`. Controls, timers and
//! the visibility machine are `opencode_ui::video_overlay` with the canonical
//! Chromium-style fullscreen chrome.

use std::cell::Cell;
use std::rc::Rc;

use opencode_ui::palette::{kit, Pal};
use opencode_ui::video_overlay::{self, speed, Effect, Event as OverlayEvent, Overlay};
use rune::{
    el, icon, row, text, Anim, Color, Curve, Cx, Drag, Easing, El, Family, Icon, Key, KeyEvent,
    Phase, Player, PlayerState, SurfaceFit, TextStyle, Tx,
};

use crate::rune_canvas::CanvasState;
use crate::rune_transcript::RuneTranscriptState;
use crate::shell::ShellState;

/// Chromium's controls: 48 pt buttons over a 24 pt timeline, a 112 pt scrim under them.
const BUTTON: f32 = 48.0;
const TIMELINE: f32 = 24.0;
const SCRIM: f32 = 112.0;
/// The timeline's track: 4 pt thick.
const TRACK: f32 = 4.0;
/// `--internal-media-controls-button-hover-background`: a 36 pt disc.
const HOVER_DISC: f32 = 36.0;
/// The timeline's track: 16 pt in from each side.
const TRACK_INSET: f32 = 16.0;
/// How often a playing clip's time and timeline move: Chromium's `timeupdate`.
const TICK: f64 = 0.25;
/// The time: Roboto at 14 px, white, on the buttons' 48 pt line.
const TIME: TextStyle = TextStyle::new(14.0, 400.0)
    .family(Family::Named("Roboto-Regular, Roboto, Arial"))
    .lh(48.0);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Presentation {
    state: std::mem::Discriminant<PlayerState>,
    loading: bool,
    shown: bool,
    scrub_bits: Option<u64>,
    playing: bool,
    muted: bool,
    speed: speed::State,
    rate_bits: u32,
    has_sound: Option<bool>,
    size: Option<(u32, u32)>,
    duration_bits: Option<u64>,
    tick: Option<u64>,
}

/// Explicit timer machine for Chromium's 0.25 s `timeupdate` cadence while controls are visible.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum TimeUpdate {
    #[default]
    Idle,
    Scheduled {
        due: f64,
    },
}

#[derive(Clone, Copy, Debug)]
enum TimeUpdateEvent {
    Active { now: f64 },
    Inactive,
}

#[derive(Clone, Copy, Debug, Default)]
struct TimeUpdateEffect {
    wake_at: Option<f64>,
    redraw: bool,
}

fn step_time_update(state: &mut TimeUpdate, event: TimeUpdateEvent) -> TimeUpdateEffect {
    match (*state, event) {
        (TimeUpdate::Idle, TimeUpdateEvent::Active { now }) => {
            let due = now + TICK;
            *state = TimeUpdate::Scheduled { due };
            TimeUpdateEffect {
                wake_at: Some(due),
                redraw: false,
            }
        }
        (TimeUpdate::Scheduled { due }, TimeUpdateEvent::Active { now }) if now >= due => {
            let next = now + TICK;
            *state = TimeUpdate::Scheduled { due: next };
            TimeUpdateEffect {
                wake_at: Some(next),
                redraw: true,
            }
        }
        (TimeUpdate::Scheduled { due }, TimeUpdateEvent::Active { .. }) => TimeUpdateEffect {
            wake_at: Some(due),
            redraw: false,
        },
        (_, TimeUpdateEvent::Inactive) => {
            *state = TimeUpdate::Idle;
            TimeUpdateEffect::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PreviewSeek {
    Sent(f64),
    Pending(f64),
}

impl PreviewSeek {
    fn at(self) -> f64 {
        match self {
            Self::Sent(t) | Self::Pending(t) => t,
        }
    }
}

/// The timeline's drag (Chromium's range input): where it points, where it started (for cancel),
/// and whether the clip played when it started, so it plays on once let go.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Scrub {
    #[default]
    Idle,
    Dragging {
        preview: PreviewSeek,
        origin: f64,
        resume: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum ScrubEvent {
    Down { at: f64, origin: f64, playing: bool },
    Move { at: f64 },
    Frame,
    Up { at: f64, cancelled: bool },
}

#[derive(Clone, Copy, Debug, Default)]
struct ScrubEffects {
    pause: bool,
    play: bool,
    seek: Option<f64>,
}

fn step_scrub(state: &mut Scrub, event: ScrubEvent) -> ScrubEffects {
    match (*state, event) {
        (
            Scrub::Idle,
            ScrubEvent::Down {
                at,
                origin,
                playing,
            },
        ) => {
            *state = Scrub::Dragging {
                preview: PreviewSeek::Sent(at),
                origin,
                resume: playing,
            };
            ScrubEffects {
                pause: playing,
                play: false,
                seek: Some(at),
            }
        }
        (
            Scrub::Dragging {
                preview,
                origin,
                resume,
            },
            ScrubEvent::Down { at, .. } | ScrubEvent::Move { at },
        ) => {
            if at != preview.at() {
                *state = Scrub::Dragging {
                    preview: PreviewSeek::Pending(at),
                    origin,
                    resume,
                };
            }
            ScrubEffects::default()
        }
        (
            Scrub::Dragging {
                preview: PreviewSeek::Pending(at),
                origin,
                resume,
            },
            ScrubEvent::Frame,
        ) => {
            *state = Scrub::Dragging {
                preview: PreviewSeek::Sent(at),
                origin,
                resume,
            };
            ScrubEffects {
                pause: false,
                play: false,
                seek: Some(at),
            }
        }
        (
            Scrub::Dragging {
                preview,
                origin,
                resume,
            },
            ScrubEvent::Up { at, cancelled },
        ) => {
            let target = if cancelled { origin } else { at };
            *state = Scrub::Idle;
            let already_sent = matches!(preview, PreviewSeek::Sent(t) if t == target);
            ScrubEffects {
                pause: false,
                play: resume,
                seek: (!already_sent).then_some(target),
            }
        }
        _ => ScrubEffects::default(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Window {
    OverlayOnly,
    Entering,
    Owned,
    AlreadyFullscreen,
    Exited,
}

impl Window {
    fn owned(self) -> bool {
        matches!(self, Self::Entering | Self::Owned)
    }

    fn observed(self, full_screen: bool) -> Self {
        match (self, full_screen) {
            (Self::Entering, true) => Self::Owned,
            (Self::OverlayOnly, true) => Self::AlreadyFullscreen,
            (Self::Owned | Self::AlreadyFullscreen, false) => Self::Exited,
            _ => self,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The test runtime's media backend reports every clip failed (unless the
    /// native decoder feature is enabled); tests exercising the overlay state
    /// machine mark their fixture player ready.
    static FORCE_PLAYER_READY: Cell<bool> = const { Cell::new(false) };
}

fn player_failed(player: &Player) -> bool {
    #[cfg(test)]
    if FORCE_PLAYER_READY.with(Cell::get) {
        return false;
    }
    matches!(player.state(), PlayerState::Failed(_))
}

struct FullscreenVideo {
    sid: String,
    name: String,
    player: Player,
    /// Keeps the timeline clip alive while the overlay plays its shared player.
    _clip: Rc<dyn AsRef<Player>>,
    overlay: Cell<Overlay>,
    speed: Cell<speed::State>,
    time_update: Cell<TimeUpdate>,
    reported: Cell<Option<Presentation>>,
    scrub: Cell<Scrub>,
    window: Cell<Window>,
}

impl FullscreenVideo {
    fn failed(&self) -> bool {
        player_failed(&self.player)
    }

    fn is_loading(&self) -> bool {
        self.overlay.get() == Overlay::Loading
    }

    fn scrub(&self) -> Scrub {
        self.scrub.get()
    }

    fn controls_shown(&self) -> bool {
        self.speed.get() == speed::State::Choosing
            || self.overlay.get().shown()
            || self.scrub.get() != Scrub::Idle
    }

    fn visible(&self) -> bool {
        self.window.get() != Window::Exited && !self.failed()
    }

    fn presentation(&self) -> Presentation {
        let p = &self.player;
        let shown = self.controls_shown();
        let scrub_bits = match self.scrub.get() {
            Scrub::Idle => None,
            Scrub::Dragging { preview, .. } => Some(preview.at().to_bits()),
        };
        Presentation {
            state: std::mem::discriminant(&p.state()),
            loading: self.is_loading(),
            shown,
            scrub_bits,
            playing: p.is_playing(),
            muted: p.muted(),
            speed: self.speed.get(),
            rate_bits: p.rate().to_bits(),
            has_sound: p.has_sound(),
            size: p.natural_size(),
            duration_bits: p.duration().map(f64::to_bits),
            tick: shown.then(|| (p.time() * 4.0) as u64),
        }
    }

    fn presentation_changed(&self) -> bool {
        let next = self.presentation();
        self.reported.replace(Some(next)) != Some(next)
    }

    fn step_overlay(&self, event: OverlayEvent, tx: &mut Tx) -> bool {
        let mut state = self.overlay.get();
        let was_shown = state.shown();
        let was_loading = state == Overlay::Loading;
        if let Some(Effect::WakeAt(due)) = video_overlay::step(&mut state, event) {
            tx.wake_at(due);
        }
        self.overlay.set(state);
        was_shown != state.shown() || was_loading != (state == Overlay::Loading)
    }

    fn observe(&self, event: OverlayEvent, tx: &mut Tx) -> bool {
        self.step_overlay(event, tx)
    }

    fn sync_time_update(&self, now: f64, tx: &mut Tx) -> bool {
        let mut state = self.time_update.get();
        let event = if self.player.is_playing() && self.controls_shown() {
            TimeUpdateEvent::Active { now }
        } else {
            TimeUpdateEvent::Inactive
        };
        let eff = step_time_update(&mut state, event);
        self.time_update.set(state);
        if let Some(due) = eff.wake_at {
            tx.wake_at(due);
        }
        eff.redraw
    }

    fn flush_pending_seek(&self) {
        let mut scrub = self.scrub.get();
        if matches!(
            scrub,
            Scrub::Dragging {
                preview: PreviewSeek::Pending(_),
                ..
            }
        ) {
            let effects = step_scrub(&mut scrub, ScrubEvent::Frame);
            self.scrub.set(scrub);
            if let Some(to) = effects.seek {
                self.player.seek(to);
            }
        }
    }

    fn speed_event(&self, event: speed::Event) {
        let mut state = self.speed.get();
        if let Some(rate) = speed::step(&mut state, event) {
            self.player.set_rate(rate);
        }
        self.speed.set(state);
    }
}

/// Per-window reply-video fullscreen state (one active fullscreen clip per host root).
#[derive(Default)]
pub struct FullscreenState {
    video: Option<FullscreenVideo>,
    window_full_screen: Cell<bool>,
}

impl std::fmt::Debug for FullscreenState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FullscreenState")
            .field("open", &self.video.is_some())
            .field("window_full_screen", &self.window_full_screen.get())
            .finish()
    }
}

impl FullscreenState {
    pub fn is_open(&self) -> bool {
        self.video.is_some()
    }

    fn observe_window_full_screen(&self, full_screen: bool) {
        self.window_full_screen.set(full_screen);
        let Some(fs) = &self.video else {
            return;
        };
        let next = fs.window.get().observed(full_screen);
        fs.window.set(next);
    }
}

/// Host-state hooks the fullscreen overlay needs (implemented by the three Stark hosts).
pub trait FullscreenHost: Sized + 'static {
    fn fullscreen_state(&self) -> &FullscreenState;
    fn fullscreen_state_mut(&mut self) -> &mut FullscreenState;
    /// Session the host is currently presenting (`TimelineHost::active_session_id`).
    fn fullscreen_session(&self) -> Option<&str>;
    /// Competing full-page modal open: video fullscreen dismisses rather than occluding it.
    fn fullscreen_blocked(&self) -> bool {
        false
    }
    /// Whether entering video full-screen may also put the OS/browser window in full screen.
    fn can_toggle_window_full_screen(&self) -> bool {
        true
    }
}

impl FullscreenHost for RuneTranscriptState {
    fn fullscreen_state(&self) -> &FullscreenState {
        &self.fullscreen_video
    }
    fn fullscreen_state_mut(&mut self) -> &mut FullscreenState {
        &mut self.fullscreen_video
    }
    fn fullscreen_session(&self) -> Option<&str> {
        Some(self.chat_id.as_str())
    }
    fn fullscreen_blocked(&self) -> bool {
        self.settings.open
            || self.agent_config.open
            || self.provider_keys.open
            || self.stats_open
            || self.attachment_preview.is_some()
            || self.document.is_open()
    }
}

impl FullscreenHost for ShellState {
    fn fullscreen_state(&self) -> &FullscreenState {
        &self.fullscreen_video
    }
    fn fullscreen_state_mut(&mut self) -> &mut FullscreenState {
        &mut self.fullscreen_video
    }
    fn fullscreen_session(&self) -> Option<&str> {
        if let Some(thread) = self.canvas.sheet_thread() {
            return Some(thread.chat_id.as_str());
        }
        Some(self.transcript.chat_id.as_str())
    }
    fn fullscreen_blocked(&self) -> bool {
        self.settings.open
            || self.palette.open
            || self.history.open
            || self.terminal.open
            || self.browser.open
            || self.servers.open
            || self.pairing.locked
            || self.canvas.projects.dialog.open
            || self.canvas.projects.show_trash
            || self.canvas.projects.group.is_open()
            || self.cloud.settings_open
            || self.cloud.activity_open
            || self.cloud.picker_open
            || self.canvas.agents.selected.is_some()
    }
}

impl FullscreenHost for CanvasState {
    fn fullscreen_state(&self) -> &FullscreenState {
        &self.fullscreen_video
    }
    fn fullscreen_state_mut(&mut self) -> &mut FullscreenState {
        &mut self.fullscreen_video
    }
    fn fullscreen_session(&self) -> Option<&str> {
        self.sheet_thread().map(|thread| thread.chat_id.as_str())
    }
}

fn video_alive<H: FullscreenHost>(host: &H, fs: &FullscreenVideo) -> bool {
    !host.fullscreen_blocked() && fs.visible() && host.fullscreen_session() == Some(fs.sid.as_str())
}

fn active<H: FullscreenHost>(host: &H) -> Option<&FullscreenVideo> {
    host.fullscreen_state()
        .video
        .as_ref()
        .filter(|fs| video_alive(host, fs))
}

fn fullscreen_session_matches<H: FullscreenHost>(host: &H) -> bool {
    active(host).is_some()
}

/// Reflect the host window's OS/browser full-screen state into the active video (and record it
/// for the next `enter_reply_fullscreen` call). Call from each host root view with
/// `cx.is_full_screen()`.
pub fn observe_window_full_screen<H: FullscreenHost>(host: &H, full_screen: bool) {
    host.fullscreen_state()
        .observe_window_full_screen(full_screen);
}

/// Enter full-screen presentation for the reply clip `clip` (`TimelineHost::fullscreen_reply_video`).
pub fn enter_reply_fullscreen<H: FullscreenHost>(
    host: &mut H,
    name: &str,
    clip: Rc<dyn AsRef<Player>>,
    tx: &mut Tx,
) {
    let Some(sid) = host.fullscreen_session().map(str::to_owned) else {
        return;
    };
    if host.fullscreen_state().video.is_some() {
        return;
    }
    let player = AsRef::<Player>::as_ref(&*clip).clone();
    if player_failed(&player) {
        return;
    }
    let window = if host.fullscreen_state().window_full_screen.get() {
        Window::AlreadyFullscreen
    } else if host.can_toggle_window_full_screen() {
        Window::Entering
    } else {
        Window::OverlayOnly
    };
    let state = host.fullscreen_state_mut();
    state.video = Some(FullscreenVideo {
        sid,
        name: name.to_owned(),
        player,
        _clip: clip,
        overlay: Cell::default(),
        speed: Cell::default(),
        time_update: Cell::default(),
        reported: Cell::default(),
        scrub: Cell::new(Scrub::Idle),
        window: Cell::new(window),
    });
    if let Some(v) = state.video.as_ref() {
        let now = tx.clock();
        v.observe(OverlayEvent::Moved { now }, tx);
        v.sync_time_update(now, tx);
        v.presentation_changed();
    }
    if window == Window::Entering {
        tx.set_full_screen(true);
    }
    tx.instant();
}

/// Exit full-screen presentation and restore the host window if entering full screen toggled it.
pub fn exit_fullscreen<H: FullscreenHost>(host: &mut H, tx: &mut Tx) -> bool {
    let Some(fs) = host.fullscreen_state_mut().video.take() else {
        return false;
    };
    if fs.window.get().owned() {
        tx.set_full_screen(false);
    }
    tx.instant();
    true
}

fn reconcile_fullscreen<H: FullscreenHost>(host: &mut H, tx: &mut Tx) -> bool {
    let should_exit = host
        .fullscreen_state()
        .video
        .as_ref()
        .is_some_and(|fs| !video_alive(host, fs));
    if should_exit {
        exit_fullscreen(host, tx)
    } else {
        false
    }
}

/// Keyboard controls while a video is presented full screen: Esc or `f` exits full screen, Space
/// toggles play/pause, `m` toggles mute, and Left/Right seek by 5 seconds. Blocks other shortcuts
/// so switchers, command palettes, and modals never open invisibly behind the full-screen video
/// overlay while allowing window full-screen and close accelerators through.
pub fn key<H: FullscreenHost>(host: &mut H, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !fullscreen_session_matches(host) {
        return false;
    }
    if matches!(ev.key, Key::Modifier { .. })
        || opencode_ui::keymap::Bind::WindowFullScreen.matches_tx(ev, tx)
        || opencode_ui::keymap::Bind::WindowClose.matches_tx(ev, tx)
    {
        return false;
    }
    let plain = !(ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.logo);
    match &ev.key {
        Key::Escape => {
            let _ = exit_fullscreen(host, tx);
        }
        Key::Text(t) if plain && t == " " => {
            let _ = toggle_play(host, tx);
        }
        Key::Text(t) if plain && t.eq_ignore_ascii_case("f") => {
            let _ = exit_fullscreen(host, tx);
        }
        Key::Text(t) if plain && t.eq_ignore_ascii_case("m") => {
            let _ = toggle_mute(host, tx);
        }
        Key::Left if plain => {
            let _ = seek_by(host, -5.0, tx);
        }
        Key::Right if plain => {
            let _ = seek_by(host, 5.0, tx);
        }
        _ => return true,
    }
    true
}

/// Folds the fullscreen clip's playback into its overlay, moves a playing one's time on, and
/// exits when the host session switches or a competing overlay opens.
pub fn poll<H: FullscreenHost>(host: &mut H, tx: &mut Tx) -> bool {
    let fs_changed = reconcile_fullscreen(host, tx);
    let Some(v) = host.fullscreen_state().video.as_ref() else {
        return fs_changed;
    };
    let now = tx.clock();
    let mut overlay_changed = false;
    let mut state_changed = false;
    v.flush_pending_seek();
    let paused = !v.player.is_playing();
    let event = match (v.overlay.get(), v.player.state()) {
        (Overlay::Loading, PlayerState::Loading) => None,
        (Overlay::Loading, _) => Some(OverlayEvent::Loaded { paused, now }),
        _ => Some(OverlayEvent::Playback { paused, now }),
    };
    if let Some(event) = event {
        overlay_changed |= v.step_overlay(event, tx);
    }
    overlay_changed |= v.step_overlay(OverlayEvent::Tick { now }, tx);
    state_changed |= v.sync_time_update(now, tx);
    state_changed |= v.presentation_changed();
    if overlay_changed || state_changed {
        if !fs_changed {
            tx.animated();
        }
        true
    } else {
        fs_changed
    }
}

fn commit_video_interaction(v: &FullscreenVideo, now: f64, vis_changed: bool, tx: &mut Tx) {
    v.sync_time_update(now, tx);
    v.presentation_changed();
    if vis_changed {
        tx.animated();
    } else {
        tx.instant();
    }
}

fn toggle_play<H: FullscreenHost>(host: &H, tx: &mut Tx) -> bool {
    let Some(v) = active(host) else {
        return false;
    };
    if v.player.is_playing() {
        v.player.pause();
    } else {
        v.player.play();
    }
    let now = tx.clock();
    let vis_changed = v.step_overlay(
        OverlayEvent::Playback {
            paused: !v.player.is_playing(),
            now,
        },
        tx,
    );
    commit_video_interaction(v, now, vis_changed, tx);
    true
}

fn toggle_mute<H: FullscreenHost>(host: &H, tx: &mut Tx) -> bool {
    let Some(v) = active(host).filter(|v| !v.failed()) else {
        return false;
    };
    if v.player.has_sound() == Some(false) {
        return true;
    }
    v.player.set_muted(!v.player.muted());
    let now = tx.clock();
    let vis_changed = v.step_overlay(OverlayEvent::Moved { now }, tx);
    commit_video_interaction(v, now, vis_changed, tx);
    true
}

fn seek_by<H: FullscreenHost>(host: &H, delta: f64, tx: &mut Tx) -> bool {
    let Some(v) = active(host).filter(|v| !v.failed()) else {
        return false;
    };
    let duration = v.player.duration().unwrap_or(0.0);
    if !duration.is_finite() || duration <= 0.0 {
        return true;
    }
    let to = (v.player.time() + delta).clamp(0.0, duration);
    v.player.seek(to);
    let now = tx.clock();
    let vis_changed = v.step_overlay(OverlayEvent::Moved { now }, tx);
    commit_video_interaction(v, now, vis_changed, tx);
    true
}

fn speed_event<H: FullscreenHost>(host: &H, event: speed::Event, tx: &mut Tx) {
    let Some(v) = active(host) else {
        return;
    };
    v.speed_event(event);
    let now = tx.clock();
    v.observe(OverlayEvent::Moved { now }, tx);
    commit_video_interaction(v, now, false, tx);
}

fn cancel_speed<H: FullscreenHost>(host: &H, tx: &mut Tx) -> bool {
    if active(host).is_none_or(|v| v.speed.get() != speed::State::Choosing) {
        return false;
    }
    speed_event(host, speed::Event::Cancel, tx);
    true
}

fn step_stage_overlay<H: FullscreenHost>(host: &H, event: OverlayEvent, tx: &mut Tx) {
    if let Some(v) = active(host) {
        if v.step_overlay(event, tx) {
            commit_video_interaction(v, tx.clock(), true, tx);
        } else {
            tx.live_only();
        }
    } else {
        tx.live_only();
    }
}

fn on_stage_press<H: FullscreenHost>(host: &H, tx: &mut Tx) {
    if !cancel_speed(host, tx) {
        let _ = toggle_play(host, tx);
    }
}

fn on_stage_pointer_move<H: FullscreenHost>(host: &H, tx: &mut Tx) {
    let now = tx.clock();
    step_stage_overlay(host, OverlayEvent::Moved { now }, tx);
}

fn on_stage_hover_change<H: FullscreenHost>(host: &H, inside: bool, tx: &mut Tx) {
    if inside {
        tx.live_only();
    } else if cancel_speed(host, tx) {
        tx.instant();
    } else {
        step_stage_overlay(host, OverlayEvent::Left, tx);
    }
}

fn on_button_press<H: FullscreenHost>(host: &H, press: fn(&FullscreenVideo), tx: &mut Tx) {
    let Some(v) = active(host) else {
        return;
    };
    let was_playing = v.player.is_playing();
    press(v);
    let now = tx.clock();
    let paused = !v.player.is_playing();
    let mut vis_changed = v.step_overlay(OverlayEvent::Playback { paused, now }, tx);
    if was_playing && !paused {
        vis_changed |= v.step_overlay(OverlayEvent::Moved { now }, tx);
    }
    commit_video_interaction(v, now, vis_changed, tx);
}

fn on_timeline_drag<H: FullscreenHost>(host: &H, d: &Drag, tx: &mut Tx) {
    let Some(v) = active(host) else {
        return;
    };
    let duration = v.player.duration().unwrap_or(0.0);
    if !duration.is_finite() || duration <= 0.0 {
        tx.live_only();
        return;
    }
    let track = (d.w - 2.0 * TRACK_INSET).max(1.0);
    let at = ((d.x - TRACK_INSET) / track).clamp(0.0, 1.0) as f64 * duration;
    let event = match d.phase {
        Phase::Down => ScrubEvent::Down {
            at,
            origin: v.player.time(),
            playing: v.player.is_playing(),
        },
        Phase::Move => ScrubEvent::Move { at },
        Phase::Up => ScrubEvent::Up {
            at,
            cancelled: d.cancelled(),
        },
    };
    let mut scrub = v.scrub.get();
    let effects = step_scrub(&mut scrub, event);
    v.scrub.set(scrub);
    if effects.pause {
        v.player.pause();
    }
    if let Some(to) = effects.seek {
        v.player.seek(to);
    }
    if effects.play {
        v.player.play();
    }
    let now = tx.clock();
    if d.phase == Phase::Move {
        tx.wake_at(now);
    }
    if d.phase == Phase::Up {
        let paused = !v.player.is_playing();
        v.step_overlay(OverlayEvent::Playback { paused, now }, tx);
        if !paused {
            v.step_overlay(OverlayEvent::Moved { now }, tx);
        }
    }
    commit_video_interaction(v, now, false, tx);
}

/// Full-screen presentation of the active reply video, filling the host window over solid black
/// with playback controls and an exit-fullscreen button in the player's control bar.
pub fn overlay<H: FullscreenHost>(host: &H, p: &Pal, cx: &Cx<H>) -> Option<El> {
    let v = active(host)?;
    let (window_w, window_h) = cx.window_size();
    let [win_w, win_h] = cx
        .layout_size("artifact-video-fullscreen-stage")
        .or_else(|| cx.layout_size("zoomed"))
        .or_else(|| cx.layout_size("window"))
        .unwrap_or([window_w, window_h]);
    let (shown, loading) = (v.controls_shown(), v.is_loading());
    let controls_el = (!loading).then(|| controls::<H>(v, win_w, win_h, shown, true));
    let picture = fullscreen_picture_face(v, controls_el)
        .on_press(|s: &mut H, tx: &mut Tx| on_stage_press(s, tx))
        .on_double_press(|s: &mut H, tx: &mut Tx| {
            exit_fullscreen(s, tx);
        });
    let stage = fullscreen_stage_shell(p, &v.name, picture, loading)
        .modal_tx(false, |s: &mut H, tx: &mut Tx| {
            exit_fullscreen(s, tx);
        })
        .on_key_preview(|s: &mut H, ev, tx| key(s, ev, tx))
        .key_layer(|s: &mut H, ev, tx| key(s, ev, tx))
        .on_pointer_move_local(|s: &mut H, _, tx| on_stage_pointer_move(s, tx))
        .on_hover_change(|s: &mut H, inside, tx| on_stage_hover_change(s, inside, tx));
    Some(stage)
}

#[inline(never)]
fn loading_overlay(p: &Pal) -> El {
    // `MediaLoading`: Desktop's Loader at 16 pt in `text-weak`, over the stage.
    el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .inert()
        .child(rune_kit::Loader::new().size(16.0).build(&kit(p)))
}

#[inline(never)]
fn fullscreen_picture_face(v: &FullscreenVideo, controls: Option<El>) -> El {
    el().key("artifact-video-fullscreen-media")
        .w_full()
        .h_full()
        .fill(Color::BLACK)
        .video(&v.player, SurfaceFit::Fit)
        .children(controls)
}

#[inline(never)]
fn fullscreen_stage_shell(p: &Pal, name: &str, picture: El, loading: bool) -> El {
    el().key("artifact-video-fullscreen-stage")
        .role("dialog")
        .label(opencode_kit::path::basename(name).to_owned())
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(Color::BLACK)
        .child(picture)
        .children(loading.then(|| loading_overlay(p)))
}

struct ControlsFrame {
    h: f32,
    shown: bool,
    time: f64,
    duration: f64,
    play_btn: El,
    mute_btn: El,
    fullscreen_slot: El,
    speed: El,
    mode: speed::State,
    timeline_el: El,
}

#[inline(never)]
fn controls_shell(c: ControlsFrame) -> El {
    let fade = if c.shown {
        Curve::tween(0.25, Easing::EASE)
    } else {
        Curve::tween(1.0, Easing::EASE)
    };
    let scrim = el()
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(SCRIM.min(c.h))
        .inert()
        .linear_gradient(
            std::f32::consts::PI,
            SCRIM_STOPS.map(|(at, a)| (at, Color::BLACK.alpha(a))),
        );
    let buttons = row()
        .key("media-buttons")
        .instant_changes()
        .pin(Some(0.0), None, Some(0.0), Some(TIMELINE))
        .h(BUTTON)
        .center_y();
    let buttons = if c.mode == speed::State::Choosing {
        buttons.justify_center().child(c.speed)
    } else {
        buttons
            .child(c.play_btn)
            .child(text(clock(c.time)).font(TIME).color(Color::WHITE))
            .child(
                rune::el::text_fmt(format_args!("/ {}", clock(c.duration)))
                    .font(TIME)
                    .color(Color::WHITE)
                    .ml(4.0),
            )
            .child(el().grow(1.0))
            .child(c.mute_btn)
            .child(c.fullscreen_slot)
            .child(c.speed)
    };
    let bar = el()
        .key("media-controls")
        .w_full()
        .h(SCRIM.min(c.h))
        .group_opacity(if c.shown { 1.0 } else { 0.0 }, 1.0)
        .opacity_motion(Anim::new(fade))
        .child(scrim)
        .child(buttons)
        .child(c.timeline_el);
    el().key("media-controls-group")
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(SCRIM.min(c.h))
        .hover_group_focus()
        .hover_motion(
            Anim::new(Curve::tween(0.25, Easing::EASE)),
            Anim::new(Curve::tween(1.0, Easing::EASE)),
        )
        .child(bar)
}

/// Chromium's controls over a `w` x `h` clip: the scrim, the button row and the timeline.
fn controls<H: FullscreenHost>(
    v: &FullscreenVideo,
    w: f32,
    h: f32,
    shown: bool,
    fullscreen: bool,
) -> El {
    let player = &v.player;
    let duration = player.duration().unwrap_or(0.0);
    let time = match v.scrub() {
        Scrub::Dragging { preview, .. } => preview.at(),
        Scrub::Idle => player.time(),
    };
    let playing = player.is_playing();
    let play_btn = button::<H>(
        "media-play",
        if playing { &PAUSE } else { &PLAY },
        if playing { "Pause" } else { "Play" },
        |v| {
            if v.player.is_playing() {
                v.player.pause();
            } else {
                v.player.play();
            }
        },
    );
    // A clip with no sound track greys its mute button, as Chromium disables it.
    let mute_btn = match player.has_sound() {
        Some(false) => disabled_button("media-mute", &SOUND, "Mute"),
        _ => button::<H>(
            "media-mute",
            if player.muted() { &MUTED } else { &SOUND },
            if player.muted() { "Unmute" } else { "Mute" },
            |v| v.player.set_muted(!v.player.muted()),
        ),
    };
    // In the side panel, Desktop's expand button lies over this slot; in full screen, the
    // exit-fullscreen button sits directly in the bar so it fades and scales with the controls.
    let fullscreen_slot = if fullscreen {
        exit_fullscreen_button::<H>()
    } else {
        el().w(BUTTON).h(BUTTON)
    };
    let mode = v.speed.get();
    let speed = speed::control::<H>(mode, player.rate(), move |s: &mut H, event, tx| {
        speed_event(s, event, tx);
    })
    .mr(2.0);
    let timeline_el = timeline::<H>(v, w, time, duration);
    controls_shell(ControlsFrame {
        h,
        shown,
        time,
        duration,
        play_btn,
        mute_btn,
        fullscreen_slot,
        speed,
        mode,
        timeline_el,
    })
}

/// The scrim's stops, bottom (1) to top (0): Chromium's eased black.
const SCRIM_STOPS: [(f32, f32); 16] = [
    (0.0, 0.0),
    (0.081, 0.01),
    (0.155, 0.047),
    (0.225, 0.106),
    (0.29, 0.176),
    (0.353, 0.26),
    (0.412, 0.353),
    (0.471, 0.45),
    (0.529, 0.55),
    (0.588, 0.647),
    (0.647, 0.74),
    (0.71, 0.824),
    (0.775, 0.894),
    (0.845, 0.953),
    (0.919, 0.99),
    (1.0, 1.0),
];

/// The hover disc's `rgba(32, 33, 36, 0.71)`.
fn hover() -> Color {
    rune::color::hex("#202124")
        .unwrap_or(Color::BLACK)
        .alpha(0.71)
}

/// `m:ss`, or `h:mm:ss` from an hour, as Chromium writes media times.
fn clock(seconds: f64) -> String {
    let t = if seconds.is_finite() {
        seconds.max(0.0) as u64
    } else {
        0
    };
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[inline(never)]
fn button_shell(key: &'static str, glyph: &'static Icon, label: &'static str) -> El {
    el().key(key)
        .size(BUTTON, BUTTON)
        .center()
        .role("button")
        .label(label)
        .child(
            el().size(HOVER_DISC, HOVER_DISC)
                .radius(HOVER_DISC / 2.0)
                .hover(hover())
                .hover_motion(
                    Anim::new(Curve::tween(0.25, Easing::EASE)),
                    Anim::new(Curve::tween(0.25, Easing::EASE)),
                )
                .center()
                .child(icon(glyph, 20.0).color(Color::WHITE)),
        )
}

/// A 48 pt control with its 20 pt glyph, white, and the hover disc behind it.
fn button<H: FullscreenHost>(
    key: &'static str,
    glyph: &'static Icon,
    label: &'static str,
    press: fn(&FullscreenVideo),
) -> El {
    button_shell(key, glyph, label)
        .on_press(move |s: &mut H, tx: &mut Tx| on_button_press(s, press, tx))
}

/// A control Chromium disables (`:disabled`): its glyph at 40 % opacity, no hover disc, no press.
/// Rune composites a light glyph on dark brighter than Chromium's opacity does, so 0.32 here lands
/// on Chromium's pixels (158 against 161 on the scrim at 1.5x).
fn disabled_button(key: &'static str, glyph: &'static Icon, label: &'static str) -> El {
    el().key(key)
        .size(BUTTON, BUTTON)
        .center()
        .role("button")
        .label(label)
        .child(icon(glyph, 20.0).color(Color::WHITE).opacity(0.32))
}

#[inline(never)]
fn timeline_shell(track: f32, played: f32, scrubbing: bool) -> El {
    el().key("media-timeline")
        .instant_changes()
        .pin(Some(0.0), None, Some(0.0), Some(0.0))
        .h(TIMELINE)
        .role("slider")
        .label("Video time scrubber")
        .child(
            el().absolute(TRACK_INSET, 0.0)
                .w(track)
                .h(TRACK)
                .fill(Color::WHITE.alpha(0.3))
                .child(
                    el().absolute(0.0, 0.0)
                        .w(track)
                        .h(TRACK)
                        .fill(Color::WHITE.alpha(0.54)),
                )
                .child(
                    el().absolute(0.0, 0.0)
                        .w(played)
                        .h(TRACK)
                        .fill(Color::WHITE),
                )
                .child(
                    el().absolute(played - 6.0, -4.0)
                        .size(12.0, 12.0)
                        .radius(6.0)
                        .fill(Color::WHITE)
                        .opacity(if scrubbing { 1.0 } else { 0.0 }),
                ),
        )
}

/// The timeline: the track 16 pt in from each side along the top of the bottom 24 pt, white
/// where it played, 54 % white what's loaded (all of it, from a file), 30 % white the rest.
/// A drag scrubs, and the clip plays on from where it's let go if it was playing.
fn timeline<H: FullscreenHost>(v: &FullscreenVideo, w: f32, time: f64, duration: f64) -> El {
    let track = (w - 2.0 * TRACK_INSET).max(0.0);
    let played = if duration > 0.0 {
        (time / duration).clamp(0.0, 1.0) as f32 * track
    } else {
        0.0
    };
    let scrubbing = v.scrub() != Scrub::Idle;
    timeline_shell(track, played, scrubbing)
        .focusable(true)
        .on_drag(|s: &mut H, d, tx: &mut Tx| on_timeline_drag(s, d, tx))
        .on_key(|s: &mut H, key: &KeyEvent, tx: &mut Tx| {
            key.mods == rune::Mods::default()
                && matches!(&key.key, Key::Text(t) if t == " ")
                && toggle_play(s, tx)
        })
}

#[inline(never)]
fn exit_fullscreen_button_face() -> El {
    el().key("artifact-video-exit-fullscreen")
        .size(BUTTON, BUTTON)
        .center()
        .role("button")
        .label_static(opencode_i18n::t!("rune.files.video.exitFullscreen"))
        .help(opencode_i18n::t!("rune.files.video.exitFullscreen").to_owned())
        .child(
            el().size(HOVER_DISC, HOVER_DISC)
                .radius(HOVER_DISC / 2.0)
                .hover(hover())
                .hover_motion(
                    Anim::new(Curve::tween(0.25, Easing::EASE)),
                    Anim::new(Curve::tween(0.25, Easing::EASE)),
                )
                .center()
                .child(icon(&EXIT_FULLSCREEN, 20.0).color(Color::WHITE)),
        )
}

/// Exit full-screen control sitting in the fullscreen slot between mute and the speed control.
fn exit_fullscreen_button<H: FullscreenHost>() -> El {
    exit_fullscreen_button_face().on_press(|s: &mut H, tx: &mut Tx| {
        exit_fullscreen(s, tx);
    })
}

static EXIT_FULLSCREEN: Icon = Icon {
    name: "media-exit-fullscreen",
    view: 16.0,
    body: r#"<path d="M7.5 13V8.75C7.5 8.61193 7.38807 8.5 7.25 8.5H3" stroke-linecap="round" stroke="currentColor"/><path d="M8.5 3V7.25C8.5 7.38807 8.61193 7.5 8.75 7.5H13" stroke-linecap="round" stroke="currentColor"/>"#,
};

static PLAY: Icon = Icon {
    name: "media-play",
    view: 24.0,
    body: r#"<path d="M8 5v14l11-7z" fill="currentColor"/>"#,
};
static PAUSE: Icon = Icon {
    name: "media-pause",
    view: 24.0,
    body: r#"<path d="M6 19h4V5H6v14zm8-14v14h4V5h-4z" fill="currentColor"/>"#,
};
static SOUND: Icon = Icon {
    name: "media-sound",
    view: 24.0,
    body: r#"<path d="M3 9v6h4l5 5V4L7 9H3zm13.5 3c0-1.77-1.02-3.29-2.5-4.03v8.05c1.48-.73 2.5-2.25 2.5-4.02zM14 3.23v2.06c2.89.86 5 3.54 5 6.71s-2.11 5.85-5 6.71v2.06c4.01-.91 7-4.49 7-8.77s-2.99-7.86-7-8.77z" fill="currentColor"/>"#,
};
static MUTED: Icon = Icon {
    name: "media-muted",
    view: 24.0,
    body: r#"<path d="M16.5 12c0-1.77-1.02-3.29-2.5-4.03v2.21l2.45 2.45c.03-.2.05-.41.05-.63zm2.5 0c0 .94-.2 1.82-.54 2.64l1.51 1.51C20.63 14.91 21 13.5 21 12c0-4.28-2.99-7.86-7-8.77v2.06c2.89.86 5 3.54 5 6.71zM4.27 3L3 4.27 7.73 9H3v6h4l5 5v-6.73l4.25 4.25c-.67.52-1.42.93-2.25 1.18v2.06c1.38-.31 2.63-.95 3.69-1.81L19.73 21 21 19.73l-9-9L4.27 3zM12 4L9.91 6.09 12 8.18V4z" fill="currentColor"/>"#,
};

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use session_view::TimelineHost as _;

    struct TestClip(Player);

    impl AsRef<Player> for TestClip {
        fn as_ref(&self) -> &Player {
            &self.0
        }
    }

    struct ForcePlayerReady;

    impl ForcePlayerReady {
        fn new() -> Self {
            FORCE_PLAYER_READY.with(|ready| ready.set(true));
            Self
        }
    }

    impl Drop for ForcePlayerReady {
        fn drop(&mut self) {
            FORCE_PLAYER_READY.with(|ready| ready.set(false));
        }
    }

    fn test_clip() -> (Rc<dyn AsRef<Player>>, Player) {
        let player = Player::url("https://example.invalid/clip.mp4");
        let probe = player.clone();
        (Rc::new(TestClip(player)) as Rc<dyn AsRef<Player>>, probe)
    }

    #[test]
    fn fullscreen_overlay_mounts_handles_keys_and_exits() {
        let _ready = ForcePlayerReady::new();
        let mut init = RuneTranscriptState::new_empty();
        init.chat_id = "chat-1".to_string();
        let (clip, probe) = test_clip();
        let mut rt = Runtime::new(
            init,
            crate::rune_transcript::transcript_view,
            (900.0, 700.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.update(|s, tx| {
            s.fullscreen_reply_video("clip.mp4", clip, tx);
        });
        rt.frame(0.0);
        assert!(
            rt.state.fullscreen_video.is_open(),
            "entering opens the overlay"
        );
        assert!(
            rt.find("artifact-video-fullscreen-stage").is_some(),
            "fullscreen stage mounts at the transcript root"
        );

        // One poll settles the Loading overlay into Paused and mounts the
        // Chromium-style control bar (play/pause, mute, exit, timeline).
        rt.update(|s, tx| {
            crate::video_fullscreen::poll(s, tx);
        });
        rt.frame(0.0);
        for key in [
            "media-play",
            "media-mute",
            "artifact-video-exit-fullscreen",
            "media-timeline",
        ] {
            assert!(
                rt.find(key).is_some(),
                "{key} mounts in fullscreen controls"
            );
        }

        rt.key(KeyEvent {
            key: Key::Text(" ".to_string()),
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(rt.state.fullscreen_video.is_open(), "Space is consumed");

        rt.key(KeyEvent {
            key: Key::Text("m".to_string()),
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(!probe.muted(), "m toggles mute");

        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(
            !rt.state.fullscreen_video.is_open(),
            "Escape exits fullscreen"
        );
        assert!(
            rt.find("artifact-video-fullscreen-stage").is_none(),
            "fullscreen stage unmounts after exit"
        );
    }

    #[test]
    fn shell_root_hosts_fullscreen_overlay() {
        let _ready = ForcePlayerReady::new();
        let (clip, _probe) = test_clip();
        let mut shell = ShellState::default();
        shell.chats.auto = false;
        let mut rt = Runtime::new(
            shell,
            crate::shell::shell_view,
            (1280.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.update(|s, tx| {
            s.fullscreen_reply_video("clip.mp4", clip, tx);
        });
        rt.frame(0.0);
        assert!(rt.state.fullscreen_video.is_open());
        assert!(
            rt.find("artifact-video-fullscreen-stage").is_some(),
            "fullscreen stage mounts at the shell root"
        );
        rt.key(KeyEvent {
            key: Key::Text("f".to_string()),
            mods: Mods::default(),
        });
        rt.frame(0.0);
        assert!(!rt.state.fullscreen_video.is_open(), "f exits fullscreen");
        assert!(rt.find("artifact-video-fullscreen-stage").is_none());
    }

    #[test]
    fn fullscreen_overlay_exits_when_session_switches() {
        let _ready = ForcePlayerReady::new();
        let mut init = RuneTranscriptState::new_empty();
        init.chat_id = "chat-1".to_string();
        let (clip, _probe) = test_clip();
        let mut rt = Runtime::new(
            init,
            crate::rune_transcript::transcript_view,
            (900.0, 700.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.update(|s, tx| {
            s.fullscreen_reply_video("clip.mp4", clip, tx);
        });
        rt.frame(0.0);
        assert!(rt.state.fullscreen_video.is_open());
        rt.update(|s, tx| {
            s.chat_id = "chat-2".to_string();
            assert!(
                crate::video_fullscreen::poll(s, tx),
                "reconcile exits on switch"
            );
        });
        rt.frame(0.0);
        assert!(!rt.state.fullscreen_video.is_open());
        assert!(rt.find("artifact-video-fullscreen-stage").is_none());
    }
}
