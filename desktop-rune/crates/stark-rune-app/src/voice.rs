//! Mic capture + level metering behind the voice toggle. Dictation prefers
//! The backend bridge ([`crate::voice_ws`]): captured 16 kHz mono PCM is
//! streamed to `stark-server`, whose VAD/STT answers with
//! [`VoiceMsg::Transcript`]. When no server is reachable capture degrades to
//! meter-only levels with an honest note; there is no on-device model.
//!
//! Native: cpal default input streams RMS blocks into an `mpsc` channel the
//! poll hook drains into `voice_level`. Web: `getUserMedia` binds later —
//! The toggle owns the affordance, and capture reports honestly when there
//! is no device. Pure math (`rms_f32`, `decay_level`, `lit_bars`) is tested;
//! hardware paths degrade to notes, never panics.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicU64;

#[cfg(not(target_arch = "wasm32"))]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Messages from the capture thread to the UI thread.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceMsg {
    Level(f32),
    /// Interim (`is_final: false`) or final (`true`) dictation text from the
    /// speech thread. The reference UI's overlay protocol is the reference: `transcript`
    /// events refresh the live bubble in place, `pipeline-start` swaps it for
    /// The single canonical user message. Produced by the backend bridge.
    #[allow(dead_code)]
    Transcript {
        text: String,
        is_final: bool,
    },
    /// The server's per-turn preview. The whole dictation is still open.
    #[allow(dead_code)]
    TurnFinal(String),
    /// The whole dictation, sent after `session.stop`. This is what the
    /// composer commits.
    SessionFinal(String),
    /// The server's gate found no speech in a turn (noise, a click). Clear
    /// the interim bubble but keep the capture running.
    Discarded,
    /// Non-fatal note (STT build limits, link problems): reported
    /// without stopping a live meter, unlike [`VoiceMsg::Error`].
    Note(String),
    Error(String),
}

/// All voice runtime state in one bus so every view (transcript, canvas,
/// personal) shares toggle/drain logic. `stop`/`rx` reset on clone: a copied
/// state never inherits a live microphone.
///
/// Live mode is armed per thread: the prompt-dock mic arms (warms the speech
/// models, shows the island idle) but never captures. Only the island's mic
/// (or Ctrl+Space while armed) starts capture. Stopping capture keeps the
/// models warm while any bus stays armed; the shell releases them once no
/// bus is armed or live.
pub struct VoiceBus {
    /// Live-mode armed: models warming/warm, island up, mic still off.
    /// Runtime-only, never persisted; the app always starts disarmed.
    pub armed: bool,
    pub live: bool,
    /// Capture stopped and the server is finishing the whole dictation.
    /// The mic is off, but the WebSocket stays open for `SessionFinal`.
    pub finishing: bool,
    /// Live mode commits each turn as it ends, as before; Dictate keeps the
    /// session open across pauses and commits the whole dictation on stop.
    pub live_mode: bool,
    pub level: f32,
    pub note: Option<String>,
    /// Latest interim dictation (`transcript` events overwrite it in place,
    /// like the reference UI's `voice-live-input` bubble content).
    pub live_text: String,
    /// Turns already finalized in this dictation, joined in order. The
    /// server keeps listening across pauses and sends one `SessionFinal`.
    session_text: String,
    /// Optional cleanup loaded with the capture.
    post: crate::prefs::PostProcessing,
    /// A finished utterance waiting for the poll hook to stage it into the
    /// composer draft (`take_final` consumes it once).
    pending_final: Option<String>,
    /// Monotonic count of finished utterances consumed by the transcript
    /// poll. The shell watches it to optionally auto-send the staged draft.
    pub final_seq: u64,
    pub stop: Option<Arc<AtomicBool>>,
    pub rx: Option<std::sync::mpsc::Receiver<VoiceMsg>>,
}

impl std::fmt::Debug for VoiceBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceBus")
            .field("live", &self.live)
            .field("armed", &self.armed)
            .field("finishing", &self.finishing)
            .field("live_mode", &self.live_mode)
            .field("level", &self.level)
            .field("note", &self.note)
            .field("live_text", &self.live_text)
            .field("session_text", &self.session_text)
            .field("pending_final", &self.pending_final.is_some())
            .field("final_seq", &self.final_seq)
            .field("capturing", &self.stop.is_some())
            .finish()
    }
}

impl Clone for VoiceBus {
    fn clone(&self) -> Self {
        Self {
            armed: self.armed,
            live: self.live,
            finishing: self.finishing,
            live_mode: self.live_mode,
            level: self.level,
            note: self.note.clone(),
            live_text: self.live_text.clone(),
            session_text: self.session_text.clone(),
            post: self.post.clone(),
            pending_final: self.pending_final.clone(),
            final_seq: self.final_seq,
            stop: None,
            rx: None,
        }
    }
}

impl Default for VoiceBus {
    fn default() -> Self {
        Self {
            armed: false,
            live: false,
            finishing: false,
            live_mode: false,
            level: 0.0,
            note: None,
            live_text: String::new(),
            session_text: String::new(),
            post: crate::prefs::PostProcessing::default(),
            pending_final: None,
            final_seq: 0,
            stop: None,
            rx: None,
        }
    }
}

impl VoiceBus {
    /// Arm or disarm live mode. Arming warms the backend TTS (idempotent,
    /// best effort) and never touches the microphone; disarming stops a
    /// running capture but leaves model release to the shell, which releases
    /// only once no bus is armed or live.
    pub fn set_armed(&mut self, on: bool) {
        if on {
            self.armed = true;
            self.note = None;
            Self::ensure_warmed();
            return;
        }
        self.cancel_capture();
        self.armed = false;
    }

    /// Tell the next capture whether its first turn is the whole utterance
    /// (Live, as before) or a Dictate session that survives pauses.
    pub fn set_live_mode(&mut self, live: bool) {
        self.live_mode = live;
    }

    /// Start the microphone. Returns true when a capture attempt started.
    /// Capture never warms or releases models — arming owns that.
    /// Hardware failures (no device, OS error) arrive asynchronously as
    /// [`VoiceMsg::Error`] notes via [`VoiceBus::drain`].
    pub fn start_capture(&mut self) -> bool {
        self.note = None;
        self.level = 0.0;
        self.live_text.clear();
        self.pending_final = None;
        self.session_text.clear();
        self.finishing = false;
        if self.rx.is_some() {
            self.cancel_capture();
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The browser owns capture: getUserMedia -> AudioContext ->
            // PCM16 over the same voice WebSocket. Permission is async, so
            // this starts optimistically and reports failure as VoiceMsg.
            let prefs = crate::prefs::load();
            self.post = prefs.post_processing.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            self.stop = Some(stop.clone());
            self.rx = Some(rx);
            self.live = true;
            if let Err(error) = crate::voice_web::start(tx, stop, prefs) {
                self.note = Some(format!("microphone unavailable: {error}"));
                self.live = false;
                self.rx = None;
                self.stop = None;
                return false;
            }
            true
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // The saved device is applied to this capture; a missing one
            // falls back to the system default instead of disabling the mic.
            let prefs = crate::prefs::load();
            self.post = prefs.post_processing.clone();
            let device = prefs.input_device.clone();
            // Fail fast without spawning: a doomed thread only adds latency.
            if selected_input(&device).is_none() {
                self.note = Some("no microphone found".to_string());
                self.live = false;
                return false;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            self.stop = Some(stop);
            self.rx = Some(rx);
            self.live = true;
            // Dictation is backend-owned: the app streams PCM to
            // `stark-server` (`/api/voice/ws`), which runs Parakeet Unified
            // English. There is no on-device model and no fallback producer;
            // without a reachable server capture degrades to meter-only
            // levels with an honest note.
            let (pcm_tx, pcm_rx) =
                std::sync::mpsc::sync_channel(crate::voice_audio::MAX_AUDIO_QUEUE);
            let host = crate::rune_transcript::DEFAULT_API_HOST;
            let port = crate::rune_transcript::api_port();
            // The server owns Parakeet, so the saved vocabulary travels with
            // this capture's session start; a saved edit applies to the next
            // dictation. Post-processing stays in the app.
            let started = match crate::voice_ws::try_open(
                host,
                port,
                &prefs.vocabulary,
                prefs.vocabulary_boost,
            ) {
                Ok(socket) => crate::voice_ws::spawn_with(socket, pcm_rx, tx.clone(), flag.clone())
                    .map_err(|error| Some(format!("dictation unavailable: {error}"))),
                Err(server) => {
                    drop(pcm_rx);
                    Err(Some(format!("dictation unavailable - server: {server}")))
                }
            };
            match started {
                Ok(()) => {
                    self.note = None;
                    let capture_device = device.clone();
                    std::thread::spawn(move || {
                        capture_loop(flag, tx, Some(pcm_tx), capture_device);
                    });
                }
                Err(note) => {
                    self.note = note;
                    std::thread::spawn(move || capture_loop(flag, tx, None, device));
                }
            }
            true
        }
    }

    /// Stop the microphone. Always succeeds; models stay warm while armed.
    /// Dropping back to armed-idle never releases — only disarming every bus
    /// (via the shell) releases.
    pub fn stop_capture(&mut self) {
        if let Some(stop) = self.stop.as_ref() {
            stop.store(true, Ordering::Relaxed);
        }
        self.live = false;
        self.level = 0.0;
        self.live_text = self.session_text.clone();
        self.finishing = self.rx.is_some();
        if !self.finishing {
            self.stop = None;
        }
    }

    /// Disarm/cancel: close the link without waiting for the final. Used when
    /// live mode is turned off or the thread changes, so a late final cannot
    /// land in another chat.
    pub fn cancel_capture(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.rx = None;
        self.live = false;
        self.finishing = false;
        self.level = 0.0;
        self.live_text.clear();
        self.session_text.clear();
    }

    /// Whether the whole dictation is still finishing after capture stopped.
    #[allow(dead_code)]
    pub fn is_finishing(&self) -> bool {
        self.finishing
    }
    pub fn drain(&mut self, dt: f32) -> bool {
        let mut changed = false;
        while let Some(msg) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match msg {
                VoiceMsg::Level(peak) => {
                    self.level = decay_level(self.level, peak, dt);
                    changed = true;
                }
                VoiceMsg::Transcript { text, is_final } => {
                    if is_final {
                        // Session end (`pipeline-start`): drop the live bubble,
                        // stop capture, and hand the canonical prompt to the
                        // poll hook for draft staging. Models stay warm: the
                        // bus is still armed, back to idle.
                        let text = crate::dictation_text::process(&text, &self.post);
                        self.pending_final = Some(text);
                        self.live_text.clear();
                        self.session_text.clear();
                        self.live = false;
                        self.finishing = false;
                        self.level = 0.0;
                        if let Some(stop) = self.stop.take() {
                            stop.store(true, Ordering::Relaxed);
                        }
                        self.rx = None;
                    } else {
                        self.live_text = preview_text(&self.session_text, &text);
                    }
                    changed = true;
                }
                VoiceMsg::TurnFinal(text) => {
                    if self.live_mode {
                        // Live keeps its old one-utterance-per-capture
                        // behaviour: the turn is the thing to send/speak now.
                        let text = crate::dictation_text::process(&text, &self.post);
                        let text = text.trim().to_string();
                        if !text.is_empty() {
                            self.pending_final = Some(text);
                        }
                        self.live_text.clear();
                        self.session_text.clear();
                        self.live = false;
                        self.finishing = false;
                        self.level = 0.0;
                        if let Some(stop) = self.stop.take() {
                            stop.store(true, Ordering::Relaxed);
                        }
                        self.rx = None;
                    } else {
                        append_turn(&mut self.session_text, &text);
                        self.live_text = self.session_text.clone();
                    }
                    changed = true;
                }
                VoiceMsg::SessionFinal(text) => {
                    let text = crate::dictation_text::process(&text, &self.post);
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        self.pending_final = Some(text);
                    }
                    self.live_text.clear();
                    self.session_text.clear();
                    self.live = false;
                    self.finishing = false;
                    self.level = 0.0;
                    self.stop = None;
                    self.rx = None;
                    changed = true;
                }
                VoiceMsg::Discarded => {
                    self.live_text = self.session_text.clone();
                    changed = true;
                }
                VoiceMsg::Note(note) => {
                    // Advisory only: the meter keeps running.
                    self.note = Some(note);
                    changed = true;
                }
                VoiceMsg::Error(note) => {
                    // Capture failed honestly; the bus stays armed so the
                    // island (and its retry) stay up. Models stay warm.
                    self.note = Some(note);
                    self.live = false;
                    self.finishing = false;
                    self.level = 0.0;
                    self.rx = None;
                    self.stop = None;
                    changed = true;
                }
            }
        }
        // Idle decay keeps the meter falling between blocks.
        if self.live && self.level > 0.0 {
            let next = decay_level(self.level, 0.0, dt);
            if (next - self.level).abs() > f32::EPSILON {
                self.level = next;
                changed = true;
            }
        }
        changed
    }

    /// Consume a finished utterance once (the poll hook stages it into the
    /// composer draft, like the reference UI's `voiceInputText` dock effect).
    pub fn take_final(&mut self) -> Option<String> {
        let final_text = self.pending_final.take();
        if final_text.is_some() {
            self.final_seq = self.final_seq.wrapping_add(1);
        }
        final_text
    }

    /// Arming live mode warms the backend TTS in the background, so the first
    /// spoken reply does not pay model load. (Parakeet loads on first
    /// `session.start`, locally on first producer spawn.) Best effort: a
    /// missing bundle or unreachable server only surfaces when TTS is used.
    /// Idempotent — arm every bus freely; one warm call is enough but repeats
    /// are harmless.
    pub fn ensure_warmed() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let host = crate::rune_transcript::DEFAULT_API_HOST.to_string();
            let port = crate::rune_transcript::api_port();
            std::thread::spawn(move || {
                let _ = crate::transport::post_json_status(
                    &host,
                    port,
                    "/api/voice/warm_tts",
                    &serde_json::json!({}),
                );
                let _ = crate::transport::post_json_status(
                    &host,
                    port,
                    "/api/voice/warm_stt",
                    &serde_json::json!({}),
                );
            });
        }
    }

    /// Disarming the last bus releases the models and asks the backend to
    /// release TTS/ASR, so an idle app holds no speech memory. The shell calls
    /// this only once no bus is armed or live. Every call is idempotent and
    /// best effort; release endpoints never fail.
    pub fn release_models() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let host = crate::rune_transcript::DEFAULT_API_HOST.to_string();
            let port = crate::rune_transcript::api_port();
            std::thread::spawn(move || {
                let _ = crate::transport::post_json_status(
                    &host,
                    port,
                    "/api/voice/release_tts",
                    &serde_json::json!({}),
                );
                let _ = crate::transport::post_json_status(
                    &host,
                    port,
                    "/api/voice/release_asr",
                    &serde_json::json!({}),
                );
            });
        }
    }

    /// Meter for the composer's live-mode button.
    pub fn meter(&self) -> VoiceMeter {
        VoiceMeter {
            live: self.live,
            armed: self.armed,
        }
    }
}

/// Read-only composer view of the voice bus. `armed` is live-mode (models
/// warm, island up, mic off); `live` is an active capture.
pub struct VoiceMeter {
    pub live: bool,
    pub armed: bool,
}

/// RMS loudness in 0..1 of an f32 sample block.
/// Join one finalized turn into the whole dictation.
fn append_turn(session: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !session.is_empty() && !session.chars().next_back().is_some_and(char::is_whitespace) {
        session.push(' ');
    }
    session.push_str(text);
}

/// Show the committed turns plus the current turn's partial in the live bubble.
fn preview_text(session: &str, partial: &str) -> String {
    let partial = partial.trim();
    if partial.is_empty() {
        return session.to_string();
    }
    if session.is_empty() {
        return partial.to_string();
    }
    format!("{session} {partial}")
}

pub fn rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    (sum / samples.len() as f32).sqrt().clamp(0.0, 1.0)
}

/// Meter dynamics: instant attack to a new peak, linear release otherwise.
pub fn decay_level(current: f32, peak: f32, dt: f32) -> f32 {
    if peak >= current {
        peak.clamp(0.0, 1.0)
    } else {
        (current - dt * 1.5).max(peak).max(0.0)
    }
}

/// How many of the 5 meter bars a level lights.
#[cfg(any(target_arch = "wasm32", test))]
pub fn lit_bars(level: f32) -> usize {
    if level <= 0.0 {
        return 0;
    }
    ((level.clamp(0.0, 1.0) * 5.0).ceil() as usize).min(5)
}

/// Default input device name, if the OS reports one.
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub fn probe_input() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|d| d.description().ok())
        .map(|d| d.name().to_string())
        .filter(|n| !n.trim().is_empty())
}

/// Every input device the OS reports, deduplicated by name in host order.
/// Settings shows this list; the saved choice applies to the next capture.
#[cfg(not(target_arch = "wasm32"))]
pub fn input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let mut names: Vec<String> = Vec::new();
    let Ok(devices) = host.input_devices() else {
        return names;
    };
    for device in devices {
        let Ok(description) = device.description() else {
            continue;
        };
        let name = description.name().trim().to_string();
        if name.is_empty() || names.iter().any(|kept| kept.eq_ignore_ascii_case(&name)) {
            continue;
        }
        names.push(name);
    }
    names
}

/// Resolve the saved device, falling back to the system default when it is
/// empty or no longer connected.
#[cfg(not(target_arch = "wasm32"))]
fn selected_input(name: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    let name = name.trim();
    if !name.is_empty() {
        if let Ok(devices) = host.input_devices() {
            for device in devices {
                let Ok(description) = device.description() else {
                    continue;
                };
                if description.name().trim() == name {
                    return Some(device);
                }
            }
        }
    }
    host.default_input_device()
}

/// 16 kHz capture mode for the STT frontend: the config plus whether the
/// mono mixdown applies (stereo fallback). Mono F32/I16/U16 first, then
/// stereo with downmix. When no exact mode exists the caller falls back to
/// The device default rate and the FFT resampler convert to 16 kHz.
#[cfg(not(target_arch = "wasm32"))]
fn prefer_16k(device: &cpal::Device) -> Option<(cpal::SupportedStreamConfig, bool)> {
    let mut best: Option<(u8, cpal::SupportedStreamConfig, bool)> = None;
    let Ok(ranges) = device.supported_input_configs() else {
        return None;
    };
    for range in ranges {
        let channels = range.channels();
        if channels != 1 && channels != 2 {
            continue;
        }
        if range.min_sample_rate() > crate::voice_audio::SAMPLE_RATE
            || range.max_sample_rate() < crate::voice_audio::SAMPLE_RATE
        {
            continue;
        }
        let rank = match (range.sample_format(), channels) {
            (cpal::SampleFormat::F32, 1) => 0,
            (cpal::SampleFormat::I16, 1) => 1,
            (cpal::SampleFormat::U16, 1) => 2,
            (cpal::SampleFormat::F32, _) => 3,
            (cpal::SampleFormat::I16, _) => 4,
            (cpal::SampleFormat::U16, _) => 5,
            _ => continue,
        };
        let better = best
            .as_ref()
            .is_none_or(|(best_rank, _, _)| rank < *best_rank);
        if better {
            best = Some((
                rank,
                range.with_sample_rate(crate::voice_audio::SAMPLE_RATE),
                channels == 2,
            ));
        }
    }
    best.map(|(_, config, stereo)| (config, stereo))
}

/// One capture block on its way to the server: pass-through when the device
/// already runs at 16 kHz, FFT-resampled otherwise.
#[cfg(not(target_arch = "wasm32"))]
struct PcmForward {
    tx: std::sync::mpsc::SyncSender<Vec<f32>>,
    resampler: Option<crate::voice_audio::FftResampler>,
    out: Vec<f32>,
}

#[cfg(not(target_arch = "wasm32"))]
impl PcmForward {
    fn new(tx: std::sync::mpsc::SyncSender<Vec<f32>>, rate: u32) -> Self {
        Self {
            tx,
            resampler: crate::voice_audio::FftResampler::new(rate, crate::voice_audio::SAMPLE_RATE),
            out: Vec::new(),
        }
    }

    fn push(&mut self, mono: Vec<f32>) {
        match self.resampler.as_mut() {
            Some(resampler) => {
                self.out.clear();
                resampler.process(&mono, &mut self.out);
                if !self.out.is_empty() {
                    let out = std::mem::take(&mut self.out);
                    let _ = self.tx.try_send(out);
                }
            }
            None => {
                let _ = self.tx.try_send(mono);
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for PcmForward {
    fn drop(&mut self) {
        if let Some(resampler) = self.resampler.as_mut() {
            self.out.clear();
            resampler.flush(&mut self.out);
            if !self.out.is_empty() {
                let out = std::mem::take(&mut self.out);
                let _ = self.tx.try_send(out);
            }
        }
    }
}

/// When `pcm` is `Some`, every block is downmixed to mono and forwarded to
/// the server at 16 kHz (dropped on overflow): an exact 16 kHz device mode is
/// used when offered, otherwise the captured rate is FFT-resampled - WASAPI
/// shared mode usually exposes only 48 kHz. Owns the cpal `Stream` (dropping
/// it stops the device). Never panics: failures arrive as [`VoiceMsg::Error`].
///
/// The loop reopens the saved device after a stream error or unplug, and warns
/// once when the device is delivering digital silence (muted or disabled).
#[cfg(not(target_arch = "wasm32"))]
pub fn capture_loop(
    stop: Arc<AtomicBool>,
    tx: std::sync::mpsc::Sender<VoiceMsg>,
    pcm: Option<std::sync::mpsc::SyncSender<Vec<f32>>>,
    device: String,
) {
    const SILENCE_NOTICE_MS: u64 = 3_000;
    const MAX_OPEN_FAILURES: u32 = 5;
    let (errors, errors_rx) = std::sync::mpsc::channel::<String>();
    let silence = Arc::new(AtomicU64::new(0));
    let mut silence_warned = false;
    let mut failures = 0u32;

    while !stop.load(Ordering::Relaxed) {
        let stream = match open_capture(&device, &tx, pcm.clone(), errors.clone(), silence.clone())
        {
            Ok(stream) => stream,
            Err(error) => {
                failures += 1;
                if failures == 1 {
                    let _ = tx.send(VoiceMsg::Note(format!(
                        "microphone unavailable ({error}); retrying"
                    )));
                }
                if failures >= MAX_OPEN_FAILURES {
                    let _ = tx.send(VoiceMsg::Error(format!("mic: {error}")));
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
        };
        failures = 0;
        while errors_rx.try_recv().is_ok() {}
        while !stop.load(Ordering::Relaxed) {
            if let Ok(error) = errors_rx.try_recv() {
                let _ = tx.send(VoiceMsg::Note(format!(
                    "microphone lost ({error}); reconnecting"
                )));
                break;
            }
            if silence.load(Ordering::Relaxed) >= SILENCE_NOTICE_MS {
                if !silence_warned {
                    silence_warned = true;
                    let _ = tx.send(VoiceMsg::Note(
                        "microphone is delivering silence; check the input device or mute switch"
                            .to_string(),
                    ));
                }
            } else {
                silence_warned = false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        drop(stream);
        silence.store(0, Ordering::Relaxed);
        if !stop.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
}

/// Open one input stream on the saved device (or the system default). The
/// callback owns cloned senders and a silence counter, so it is `'static`.
#[cfg(not(target_arch = "wasm32"))]
fn open_capture(
    device_name: &str,
    tx: &std::sync::mpsc::Sender<VoiceMsg>,
    pcm: Option<std::sync::mpsc::SyncSender<Vec<f32>>>,
    errors: std::sync::mpsc::Sender<String>,
    silence: Arc<AtomicU64>,
) -> Result<cpal::Stream, String> {
    let device = selected_input(device_name).ok_or_else(|| "no microphone found".to_string())?;
    // 16 kHz mono is the STT frontend's native rate: prefer an exact mode so
    // The common case ships no resampling. Any other rate still works — the
    // bridge resamples rather than disabling dictation (48 kHz-only mics are
    // The norm on Windows shared mode).
    let forward = pcm;
    let mut stereo = false;
    let config = if forward.is_none() {
        device
            .default_input_config()
            .map_err(|e| format!("mic config: {e}"))?
    } else {
        match prefer_16k(&device) {
            Some((picked, downmix)) => {
                stereo = downmix;
                picked
            }
            None => {
                let config = device
                    .default_input_config()
                    .map_err(|e| format!("mic config: {e}"))?;
                stereo = config.channels() >= 2;
                config
            }
        }
    };
    let rate = config.sample_rate().max(1);
    silence.store(0, Ordering::Relaxed);
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => {
            let dtx = tx.clone();
            let etx = errors;
            let mut ptx = forward.map(|tx| PcmForward::new(tx, rate));
            let silence = silence.clone();
            device.build_input_stream(
                config.into(),
                move |data: &[f32], _| {
                    let mono = if stereo {
                        crate::voice_audio::mono_mix(data, 2)
                    } else {
                        data.to_vec()
                    };
                    track_silence(&silence, &mono, rate);
                    let _ = dtx.send(VoiceMsg::Level(rms_f32(&mono)));
                    if let Some(fwd) = ptx.as_mut() {
                        fwd.push(mono);
                    }
                },
                move |e| {
                    let _ = etx.send(e.to_string());
                },
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let dtx = tx.clone();
            let etx = errors;
            let mut ptx = forward.map(|tx| PcmForward::new(tx, rate));
            let silence = silence.clone();
            device.build_input_stream(
                config.into(),
                move |data: &[i16], _| {
                    let mono = if stereo {
                        crate::voice_audio::mono_mix(
                            &data
                                .iter()
                                .map(|s| *s as f32 / i16::MAX as f32)
                                .collect::<Vec<_>>(),
                            2,
                        )
                    } else {
                        data.iter()
                            .map(|s| *s as f32 / i16::MAX as f32)
                            .collect::<Vec<_>>()
                    };
                    track_silence(&silence, &mono, rate);
                    let _ = dtx.send(VoiceMsg::Level(rms_f32(&mono)));
                    if let Some(fwd) = ptx.as_mut() {
                        fwd.push(mono);
                    }
                },
                move |e| {
                    let _ = etx.send(e.to_string());
                },
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let dtx = tx.clone();
            let etx = errors;
            let mut ptx = forward.map(|tx| PcmForward::new(tx, rate));
            let silence = silence.clone();
            device.build_input_stream(
                config.into(),
                move |data: &[u16], _| {
                    let mono = if stereo {
                        crate::voice_audio::mono_mix(
                            &data
                                .iter()
                                .map(|s| (*s as f32 / u16::MAX as f32) * 2.0 - 1.0)
                                .collect::<Vec<_>>(),
                            2,
                        )
                    } else {
                        data.iter()
                            .map(|s| (*s as f32 / u16::MAX as f32) * 2.0 - 1.0)
                            .collect::<Vec<_>>()
                    };
                    track_silence(&silence, &mono, rate);
                    let _ = dtx.send(VoiceMsg::Level(rms_f32(&mono)));
                    if let Some(fwd) = ptx.as_mut() {
                        fwd.push(mono);
                    }
                },
                move |e| {
                    let _ = etx.send(e.to_string());
                },
                None,
            )
        }
        fmt => return Err(format!("unsupported mic format: {fmt:?}")),
    }
    .map_err(|e| format!("mic open: {e}"))?;
    stream.play().map_err(|e| format!("mic play: {e}"))?;
    Ok(stream)
}

/// Track consecutive digital-silence milliseconds. Any real sample resets it.
#[cfg(not(target_arch = "wasm32"))]
fn track_silence(counter: &AtomicU64, samples: &[f32], rate: u32) {
    let silent = samples.iter().all(|sample| sample.abs() < 1e-7);
    if silent {
        let ms = (samples.len() as u64 * 1_000 / rate.max(1) as u64).max(1);
        let _ = counter.fetch_add(ms, Ordering::Relaxed);
    } else {
        counter.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rms_measures_loudness() {
        assert_eq!(rms_f32(&[]), 0.0);
        assert_eq!(rms_f32(&[0.0, 0.0]), 0.0);
        assert!((rms_f32(&[1.0, -1.0]) - 1.0).abs() < 1e-6);
        assert!((rms_f32(&[0.5, -0.5, 0.5, -0.5]) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn decay_attacks_instantly_releases_linearly() {
        assert_eq!(decay_level(0.2, 0.8, 0.016), 0.8);
        let next = decay_level(0.8, 0.1, 0.1);
        assert!((next - 0.65).abs() < 1e-6, "{next}");
        assert_eq!(decay_level(0.0, 0.0, 1.0), 0.0);
    }

    #[test]
    fn bars_light_by_threshold() {
        assert_eq!(lit_bars(0.0), 0);
        assert_eq!(lit_bars(0.01), 1);
        assert_eq!(lit_bars(0.5), 3);
        assert_eq!(lit_bars(1.0), 5);
        assert_eq!(lit_bars(2.0), 5);
    }

    #[test]
    fn note_reports_without_killing_live() {
        let mut bus = VoiceBus::default();
        let (tx, rx) = std::sync::mpsc::channel();
        bus.rx = Some(rx);
        bus.live = true;
        bus.level = 0.4;
        tx.send(VoiceMsg::Note(
            "dictation: Parakeet STT is not available in this build".to_string(),
        ))
        .expect("send note");
        assert!(bus.drain(1.0 / 60.0));
        assert_eq!(
            bus.note.as_deref(),
            Some("dictation: Parakeet STT is not available in this build")
        );
        assert!(bus.live, "advisory only");
        assert!(bus.level > 0.0, "meter keeps running");
    }

    /// Hardware-dependent by nature: asserts only that probing never panics
    /// and, when a device exists, names something non-empty.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn probe_never_panics() {
        if let Some(name) = probe_input() {
            assert!(!name.trim().is_empty());
        }
        for name in input_devices() {
            assert!(!name.trim().is_empty());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn digital_silence_accumulates_and_resets_on_signal() {
        let counter = AtomicU64::new(0);
        track_silence(&counter, &[0.0; 480], 48_000);
        assert_eq!(counter.load(Ordering::Relaxed), 10);
        track_silence(&counter, &[0.0; 480], 48_000);
        assert_eq!(counter.load(Ordering::Relaxed), 20);
        track_silence(&counter, &[0.0, 0.25, 0.0], 48_000);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn arming_warms_without_capturing() {
        let mut bus = VoiceBus::default();
        bus.set_armed(true);
        assert!(bus.armed, "the dock arms live mode");
        assert!(!bus.live, "arming never opens the mic");
        assert!(
            bus.stop.is_none() && bus.rx.is_none(),
            "no capture thread while idle"
        );
    }

    #[test]
    fn capture_stop_keeps_armed() {
        let mut bus = VoiceBus::default();
        bus.set_armed(true);
        bus.live = true;
        bus.stop_capture();
        assert!(!bus.live);
        assert!(bus.armed, "dropping back to idle keeps the models warm");
    }

    #[test]
    fn disarm_stops_capture_and_clears_armed() {
        let mut bus = VoiceBus::default();
        bus.set_armed(true);
        bus.live = true;
        bus.set_armed(false);
        assert!(!bus.live && !bus.armed);
    }

    #[test]
    fn interim_overwrites_and_final_stages_once() {
        let mut bus = VoiceBus::default();
        let (tx, rx) = std::sync::mpsc::channel();
        bus.rx = Some(rx);
        bus.live = true;
        tx.send(VoiceMsg::Transcript {
            text: "hello".to_string(),
            is_final: false,
        })
        .expect("send interim");
        tx.send(VoiceMsg::Transcript {
            text: "hello world".to_string(),
            is_final: false,
        })
        .expect("send interim");
        assert!(bus.drain(1.0 / 60.0));
        // Interim events overwrite in place (the reference UI's `voice-live-input`).
        assert_eq!(bus.live_text, "hello world");
        assert!(bus.live);
        tx.send(VoiceMsg::Transcript {
            text: "hello world".to_string(),
            is_final: true,
        })
        .expect("send final");
        assert!(bus.drain(1.0 / 60.0));
        // Final drops the bubble, ends the session, and hands the canonical
        // prompt over exactly once (`pipeline-start`).
        assert!(bus.live_text.is_empty());
        assert!(!bus.live);
        assert_eq!(bus.take_final().as_deref(), Some("hello world"));
        assert!(bus.take_final().is_none());
    }

    #[test]
    fn turns_join_and_session_final_stages_the_whole_dictation() {
        let mut bus = VoiceBus::default();
        let (tx, rx) = std::sync::mpsc::channel();
        bus.rx = Some(rx);
        bus.live = true;
        tx.send(VoiceMsg::TurnFinal("First sentence.".to_string()))
            .expect("first turn");
        tx.send(VoiceMsg::TurnFinal("Second sentence.".to_string()))
            .expect("second turn");
        assert!(bus.drain(1.0 / 60.0));
        assert_eq!(bus.live_text, "First sentence. Second sentence.");
        assert!(bus.live, "the dictation is still open across turns");

        tx.send(VoiceMsg::SessionFinal(
            "First sentence. Second sentence.".to_string(),
        ))
        .expect("session final");
        assert!(bus.drain(1.0 / 60.0));
        assert!(!bus.live && !bus.finishing);
        assert_eq!(
            bus.take_final().as_deref(),
            Some("First sentence. Second sentence.")
        );
        assert!(bus.take_final().is_none());
    }

    #[test]
    fn stopping_capture_keeps_the_link_open_for_the_session_final() {
        let mut bus = VoiceBus::default();
        let (_tx, rx) = std::sync::mpsc::channel();
        bus.rx = Some(rx);
        bus.live = true;
        bus.stop_capture();
        assert!(bus.finishing, "the server is still finalizing");
        assert!(bus.rx.is_some(), "the final still needs the socket");
        assert!(!bus.live);
    }

    #[test]
    fn live_mode_commits_the_first_turn_and_stops_capture() {
        let mut bus = VoiceBus::default();
        let (tx, rx) = std::sync::mpsc::channel();
        bus.rx = Some(rx);
        bus.live = true;
        bus.live_mode = true;
        tx.send(VoiceMsg::TurnFinal("hello".to_string()))
            .expect("turn");
        assert!(bus.drain(1.0 / 60.0));
        assert!(!bus.live, "Live sends one utterance per capture");
        assert!(bus.rx.is_none());
        assert_eq!(bus.take_final().as_deref(), Some("hello"));
    }
}
