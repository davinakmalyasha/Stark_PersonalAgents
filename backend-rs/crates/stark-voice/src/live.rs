//! One live dictation session: PCM in, adaptive VAD, turn commit, Parakeet.
//!
//! The browser/app owns the microphone and sends 16 kHz mono PCM16 over the
//! voice WebSocket. This worker detects a turn with the same adaptive frame
//! classifier Hex uses, keeps a 450 ms pre-roll, and hands the complete turn
//! to a Parakeet turn worker. The turn worker streams when the model runs on a
//! GPU and otherwise decodes the complete clip offline.

#![cfg_attr(not(feature = "stt"), allow(dead_code, unused_imports))]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

#[cfg(feature = "stt")]
use crate::stt::{SpeechFrames, TurnHandle, TurnOutcome};
use crate::stt::{SttService, Vocabulary};

pub const LIVE_SAMPLE_RATE: u32 = 16_000;
const POLL_INTERVAL: Duration = Duration::from_millis(60);
/// A 30 s turn is 3,000 ten-millisecond frames. Keeping the whole turn means a
/// slow CPU or a busy websocket can fall back to the complete clip instead of
/// silently losing words.
const MAX_AUDIO_QUEUE: usize = 3_000;
/// 450 ms, Hex's hotkey pre-roll.
const PRE_ROLL_FRAMES: usize = 45;
const MIN_SPEECH_MS: u64 = 160;
const ENDPOINT_MS: u64 = 1_200;
const MAX_TURN_MS: u64 = 30_000;
/// A turn that has been handed to Parakeet with its complete clip should
/// answer well inside this. When it does not, the dictation keeps going and
/// the turn is written off instead of blocking every later turn.
const TURN_FINAL_DEADLINE: Duration = Duration::from_secs(20);
/// After `session.stop`, only this long is spent waiting for outstanding
/// turns. The app's own finalize timeout is longer, so it still receives
/// `session.final` with whatever was heard rather than timing out first.
const SESSION_FINAL_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub enum LiveEvent {
    SpeechStarted {
        turn_id: String,
        level: f32,
    },
    Partial {
        turn_id: String,
        text: String,
    },
    TurnFinal {
        turn_id: String,
        text: String,
        duration_ms: u64,
    },
    /// The whole dictation, after `session.stop`. `TurnFinal` events are
    /// per-turn previews; this is the text the app commits.
    SessionFinal {
        text: String,
        duration_ms: u64,
    },
    /// The turn ended with no speech worth transcribing (level gate, Silero).
    /// The client clears its interim bubble but keeps the capture running.
    TurnDiscarded {
        turn_id: String,
    },
    /// Non-fatal: the session continues, but the client should surface it.
    Warning {
        message: String,
    },
    Error {
        message: String,
    },
}

#[cfg(not(feature = "stt"))]
pub struct LiveSession {
    model: String,
}

#[cfg(not(feature = "stt"))]
impl LiveSession {
    pub fn start(
        _stt: Arc<SttService>,
        _events: UnboundedSender<LiveEvent>,
        _vocabulary: Vocabulary,
    ) -> Result<Self> {
        anyhow::bail!("Parakeet STT is not available in this build")
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn feed_pcm16(&self, _bytes: &[u8]) {}

    pub fn stop(&mut self) {}
}

#[cfg(feature = "stt")]
enum Command {
    Audio(Vec<f32>),
    Stop,
}

#[cfg(feature = "stt")]
pub struct LiveSession {
    audio_tx: SyncSender<Command>,
    worker: Option<JoinHandle<()>>,
    model: String,
    stop: Arc<AtomicBool>,
}

#[cfg(feature = "stt")]
impl LiveSession {
    pub fn start(
        stt: Arc<SttService>,
        events: UnboundedSender<LiveEvent>,
        vocabulary: Vocabulary,
    ) -> Result<Self> {
        let (audio_tx, audio_rx) = mpsc::sync_channel::<Command>(MAX_AUDIO_QUEUE);
        let (outcomes_tx, outcomes_rx) = mpsc::channel();
        let model = stt.model_name().to_string();
        let vocabulary = vocabulary.sanitized();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("stark-live-parakeet".to_string())
            .spawn(move || {
                run_session(
                    stt,
                    audio_rx,
                    events,
                    vocabulary,
                    outcomes_tx,
                    outcomes_rx,
                    worker_stop,
                )
            })
            .context("failed to spawn live STT worker")?;
        Ok(Self {
            audio_tx,
            worker: Some(worker),
            model,
            stop,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn feed_pcm16(&self, bytes: &[u8]) {
        if bytes.len() < 2 {
            return;
        }
        let mut pcm = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.as_chunks::<2>().0 {
            pcm.push(i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32_768.0);
        }
        match self.audio_tx.try_send(Command::Audio(pcm)) {
            Ok(()) | Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    pub fn stop(&mut self) {
        // The flag is honoured even when the audio queue is full, so `stop`
        // can never miss its command and join forever.
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.audio_tx.try_send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(feature = "stt")]
impl Drop for LiveSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(feature = "stt")]
struct ActiveTurn {
    handle: TurnHandle,
    pcm: Vec<f32>,
    speech_ms: u64,
    silence_ms: u64,
    total_ms: u64,
    queue_full_warned: bool,
}

#[cfg(feature = "stt")]
fn run_session(
    stt: Arc<SttService>,
    audio_rx: mpsc::Receiver<Command>,
    events: UnboundedSender<LiveEvent>,
    vocabulary: Vocabulary,
    outcomes_tx: mpsc::Sender<TurnOutcome>,
    outcomes_rx: mpsc::Receiver<TurnOutcome>,
    stop: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let mut session_text = String::new();
    let mut speech = SpeechFrames::default();
    let mut pre_roll: VecDeque<Vec<f32>> = VecDeque::new();
    let mut turn: Option<ActiveTurn> = None;
    // Turns handed to Parakeet whose text has not come back yet. The value is
    // the instant the turn is considered stalled, so one wedged decode cannot
    // hold the whole dictation hostage.
    let mut pending: HashMap<String, Instant> = HashMap::new();
    // Stalled turns whose late text must be dropped instead of appended after
    // a later turn (or after `session.final`).
    let mut abandoned: HashSet<String> = HashSet::new();

    loop {
        drain_outcomes(
            &outcomes_rx,
            &mut session_text,
            &mut pending,
            &mut abandoned,
        );
        expire_stalled(&mut pending, &mut abandoned, &events);
        if stop.load(Ordering::Relaxed) {
            finalize_session(
                &stt,
                &events,
                &outcomes_rx,
                started,
                &mut turn,
                &mut session_text,
                &mut pending,
                &mut abandoned,
            );
            break;
        }
        match audio_rx.recv_timeout(POLL_INTERVAL) {
            Ok(Command::Stop) => {
                finalize_session(
                    &stt,
                    &events,
                    &outcomes_rx,
                    started,
                    &mut turn,
                    &mut session_text,
                    &mut pending,
                    &mut abandoned,
                );
                break;
            }
            Ok(Command::Audio(frame)) => {
                if frame.is_empty() {
                    continue;
                }
                let frame_ms = (frame.len() as u64 * 1_000 / LIVE_SAMPLE_RATE as u64).max(1);
                let level = speech.classify(&frame);
                let voiced = level.speech;
                if let Some(active) = turn.as_mut() {
                    active.pcm.extend_from_slice(&frame);
                    active.total_ms += frame_ms;
                    if voiced {
                        active.speech_ms += frame_ms;
                        active.silence_ms = 0;
                    } else {
                        active.silence_ms += frame_ms;
                    }
                    if !active.handle.feed(frame.clone()) && !active.queue_full_warned {
                        active.queue_full_warned = true;
                        let _ = events.send(LiveEvent::Warning {
                            message:
                                "Parakeet turn queue is full; the final will use the full clip"
                                    .to_string(),
                        });
                    }
                    let endpoint =
                        active.silence_ms >= ENDPOINT_MS && active.speech_ms >= MIN_SPEECH_MS;
                    if endpoint || active.total_ms >= MAX_TURN_MS {
                        let active = turn.take().unwrap();
                        if let Some(turn_id) = finish_turn(active, &stt, &events) {
                            pending.insert(turn_id, Instant::now() + TURN_FINAL_DEADLINE);
                        }
                        // The pre-roll belongs to the next utterance, not the
                        // tail of the one that just ended. Queued audio after
                        // the endpoint refills it with silence.
                        pre_roll.clear();
                    }
                } else if voiced {
                    let turn_id = Uuid::new_v4().to_string();
                    let handle = match stt.start_turn(
                        events.clone(),
                        outcomes_tx.clone(),
                        turn_id.clone(),
                        vocabulary.clone(),
                    ) {
                        Ok(handle) => handle,
                        Err(error) => {
                            let _ = events.send(LiveEvent::Warning {
                                message: format!("cannot start Parakeet turn: {error:#}"),
                            });
                            continue;
                        }
                    };
                    let mut pcm = Vec::new();
                    let mut speech_ms = 0;
                    let mut total_ms = 0;
                    for buffered in pre_roll.drain(..) {
                        let buffered_ms =
                            (buffered.len() as u64 * 1_000 / LIVE_SAMPLE_RATE as u64).max(1);
                        pcm.extend_from_slice(&buffered);
                        let _ = handle.feed(buffered);
                        total_ms += buffered_ms;
                    }
                    pcm.extend_from_slice(&frame);
                    if !handle.feed(frame.clone()) {
                        let _ = events.send(LiveEvent::Warning {
                            message: "Parakeet turn queue is full".to_string(),
                        });
                    }
                    speech_ms += frame_ms;
                    total_ms += frame_ms;
                    let _ = events.send(LiveEvent::SpeechStarted {
                        turn_id,
                        level: rms(&frame),
                    });
                    turn = Some(ActiveTurn {
                        handle,
                        pcm,
                        speech_ms,
                        silence_ms: 0,
                        total_ms,
                        queue_full_warned: false,
                    });
                } else {
                    pre_roll.push_back(frame);
                    while pre_roll.len() > PRE_ROLL_FRAMES {
                        pre_roll.pop_front();
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                finalize_session(
                    &stt,
                    &events,
                    &outcomes_rx,
                    started,
                    &mut turn,
                    &mut session_text,
                    &mut pending,
                    &mut abandoned,
                );
                break;
            }
        }
    }
}

/// Finish the open turn, wait a bounded time for every outstanding turn, then
/// emit the one final the app commits. A slow CPU still gets its text; a
/// wedged GPU gets a warning and the words already heard.
#[cfg(feature = "stt")]
#[allow(clippy::too_many_arguments)]
fn finalize_session(
    stt: &Arc<SttService>,
    events: &UnboundedSender<LiveEvent>,
    outcomes_rx: &mpsc::Receiver<TurnOutcome>,
    started: Instant,
    turn: &mut Option<ActiveTurn>,
    session_text: &mut String,
    pending: &mut HashMap<String, Instant>,
    abandoned: &mut HashSet<String>,
) {
    if let Some(active) = turn.take()
        && let Some(turn_id) = finish_turn(active, stt, events)
    {
        pending.insert(turn_id, Instant::now() + TURN_FINAL_DEADLINE);
    }
    let deadline = Instant::now() + SESSION_FINAL_DEADLINE;
    loop {
        drain_outcomes(outcomes_rx, session_text, pending, abandoned);
        expire_stalled(pending, abandoned, events);
        if pending.is_empty() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = events.send(LiveEvent::Warning {
                message: "dictation finish timed out; keeping the words heard so far".to_string(),
            });
            break;
        }
        match outcomes_rx.recv_timeout((deadline - now).min(POLL_INTERVAL)) {
            Ok(outcome) => accept_outcome(outcome, session_text, pending, abandoned),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = events.send(LiveEvent::SessionFinal {
        text: std::mem::take(session_text),
        duration_ms: started.elapsed().as_millis() as u64,
    });
}

/// Write off turns that have not answered within [`TURN_FINAL_DEADLINE`].
/// Their late outcomes are ignored, so the joined dictation stays in order.
#[cfg(feature = "stt")]
fn expire_stalled(
    pending: &mut HashMap<String, Instant>,
    abandoned: &mut HashSet<String>,
    events: &UnboundedSender<LiveEvent>,
) {
    let now = Instant::now();
    let stalled: Vec<String> = pending
        .iter()
        .filter(|(_, deadline)| **deadline <= now)
        .map(|(turn_id, _)| turn_id.clone())
        .collect();
    for turn_id in stalled {
        pending.remove(&turn_id);
        abandoned.insert(turn_id);
        let _ = events.send(LiveEvent::Warning {
            message: "a dictation turn took too long; continuing without it".to_string(),
        });
    }
}

#[cfg(feature = "stt")]
fn finish_turn(
    active: ActiveTurn,
    stt: &Arc<SttService>,
    events: &UnboundedSender<LiveEvent>,
) -> Option<String> {
    let ActiveTurn { handle, pcm, .. } = active;
    let turn_id = handle.turn_id().to_string();
    if !stt.accepts_speech(&pcm) {
        // Stop any stream already running on this turn before the client
        // clears the interim bubble, so a late partial cannot resurrect it.
        handle.cancel();
        let _ = events.send(LiveEvent::TurnDiscarded { turn_id });
        return None;
    }
    handle.finish(pcm);
    Some(turn_id)
}

#[cfg(feature = "stt")]
fn drain_outcomes(
    rx: &mpsc::Receiver<TurnOutcome>,
    session: &mut String,
    pending: &mut HashMap<String, Instant>,
    abandoned: &mut HashSet<String>,
) {
    while let Ok(outcome) = rx.try_recv() {
        accept_outcome(outcome, session, pending, abandoned);
    }
}

#[cfg(feature = "stt")]
fn accept_outcome(
    outcome: TurnOutcome,
    session: &mut String,
    pending: &mut HashMap<String, Instant>,
    abandoned: &mut HashSet<String>,
) {
    pending.remove(&outcome.turn_id);
    if abandoned.remove(&outcome.turn_id) {
        return;
    }
    append_turn(session, &outcome.text);
}

/// Join one turn into the dictation. Hex commits one transcript for the whole
/// hold; Stark used to stop at the first turn, so a pause or the 30 s turn cap
/// dropped everything after it.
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

#[cfg(feature = "stt")]
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32)
        .sqrt()
        .clamp(0.0, 1.0)
}

#[cfg(all(test, feature = "stt"))]
mod tests {
    use super::{LiveEvent, accept_outcome, append_turn, expire_stalled};
    use crate::stt::TurnOutcome;
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    #[test]
    fn turns_join_with_one_space_and_keep_punctuation() {
        let mut session = String::new();
        append_turn(&mut session, "So basically we got to go.");
        append_turn(&mut session, "  do some work.  ");
        append_turn(&mut session, "");
        assert_eq!(session, "So basically we got to go. do some work.");
    }

    #[test]
    fn a_new_session_starts_without_a_leading_space() {
        let mut session = String::new();
        append_turn(&mut session, "Hello");
        assert_eq!(session, "Hello");
    }

    #[test]
    fn stalled_turns_expire_only_after_their_deadline() {
        let now = Instant::now();
        let mut pending = HashMap::from([
            (
                "late".to_string(),
                now.checked_sub(Duration::from_millis(1)).unwrap_or(now),
            ),
            ("fresh".to_string(), now + Duration::from_secs(30)),
        ]);
        let mut abandoned = HashSet::new();
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        expire_stalled(&mut pending, &mut abandoned, &events);
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key("fresh"));
        assert!(abandoned.contains("late"));
        assert!(matches!(
            rx.try_recv(),
            Ok(LiveEvent::Warning { message }) if message.contains("took too long")
        ));
    }

    #[test]
    fn late_text_from_a_stalled_turn_is_dropped() {
        let mut session = String::new();
        let mut pending = HashMap::from([("late".to_string(), Instant::now())]);
        let mut abandoned = HashSet::from(["late".to_string()]);
        accept_outcome(
            TurnOutcome {
                turn_id: "late".to_string(),
                text: "ghost".to_string(),
            },
            &mut session,
            &mut pending,
            &mut abandoned,
        );
        assert!(session.is_empty(), "a written-off turn cannot come back");
        accept_outcome(
            TurnOutcome {
                turn_id: "next".to_string(),
                text: "hello".to_string(),
            },
            &mut session,
            &mut pending,
            &mut abandoned,
        );
        assert_eq!(session, "hello");
    }
}
