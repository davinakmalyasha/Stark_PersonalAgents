//! Native spoken replies for the island's Live voice mode.
//!
//! The backend owns Pocket TTS. This module streams `/api/tts/stream` with
//! `format: "pcm16"`, decodes each SSE chunk, and pushes it to one Rune
//! `AudioOutput` so sentences stay gapless. Everything runs on a worker
//! thread; the Rune view only polls [`TtsPlayer::is_speaking`].

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;

use crate::tts_clean::clean_for_tts;

const TTS_PATH: &str = "/api/tts/stream";
const VOICE: &str = "jarvis";

#[derive(Clone)]
pub struct TtsPlayer {
    inner: Arc<Inner>,
}

struct Inner {
    generation: AtomicU64,
    speaking: AtomicBool,
    stop: AtomicBool,
    output: Mutex<Option<rune::AudioOutput>>,
    note: Mutex<Option<String>>,
}

impl Default for TtsPlayer {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                generation: AtomicU64::new(0),
                speaking: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                output: Mutex::new(None),
                note: Mutex::new(None),
            }),
        }
    }
}

impl std::fmt::Debug for TtsPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TtsPlayer")
            .field("speaking", &self.is_speaking())
            .finish()
    }
}

impl TtsPlayer {
    pub fn is_speaking(&self) -> bool {
        self.inner.speaking.load(Ordering::Relaxed)
    }

    /// Take one playback/synthesis failure for an inline error card.
    pub fn take_note(&self) -> Option<String> {
        self.inner.note.lock().ok().and_then(|mut note| note.take())
    }

    /// Stop local playback and cancel the server's current synthesis. Cheap
    /// and safe to call from the UI thread: the HTTP cancel runs on a worker.
    pub fn stop(&self) {
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.speaking.store(false, Ordering::SeqCst);
        if let Ok(mut output) = self.inner.output.lock() {
            if let Some(output) = output.take() {
                output.pause();
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let host = crate::rune_transcript::api_host();
            let port = crate::rune_transcript::api_port();
            std::thread::spawn(move || {
                let _ = crate::transport::post_json_status(
                    &host,
                    port,
                    "/api/tts/cancel",
                    &serde_json::json!({}),
                );
            });
        }
    }

    /// Speak one final assistant message. A new call replaces the current
    /// utterance, which is also the barge-in path when the mic opens.
    pub fn speak(&self, text: &str) {
        let clean = clean_for_tts(text);
        if clean.is_empty() {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = clean;
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.stop();
            let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
            self.inner.stop.store(false, Ordering::SeqCst);
            self.inner.speaking.store(true, Ordering::SeqCst);
            if let Ok(mut note) = self.inner.note.lock() {
                *note = None;
            }
            let player = self.clone();
            std::thread::Builder::new()
                .name("stark-tts".to_string())
                .spawn(move || player.run(generation, clean))
                .ok();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn run(&self, generation: u64, text: String) {
        if let Err(error) = self.stream(generation, &text) {
            if self.current(generation) {
                if let Ok(mut note) = self.inner.note.lock() {
                    *note = Some(error);
                }
            }
        }
        // Let the queued audio drain before the speaking state drops, so the
        // equalizer does not stop before the last syllable.
        let output = self
            .inner
            .output
            .lock()
            .ok()
            .and_then(|output| output.clone());
        if let Some(output) = output {
            output.finish();
            while self.current(generation) && !self.inner.stop.load(Ordering::SeqCst) {
                match output.state() {
                    rune::AudioOutputState::Draining | rune::AudioOutputState::Playing => {}
                    _ => break,
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        if self.current(generation) {
            self.inner.speaking.store(false, Ordering::SeqCst);
        }
    }

    fn current(&self, generation: u64) -> bool {
        self.inner.generation.load(Ordering::SeqCst) == generation
            && !self.inner.stop.load(Ordering::SeqCst)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stream(&self, generation: u64, text: &str) -> Result<(), String> {
        let host = crate::rune_transcript::api_host();
        let port = crate::rune_transcript::api_port();
        let url = format!("http://{host}:{port}{TTS_PATH}");
        let agent = ureq::AgentBuilder::new()
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(10))
            .build();
        let body = serde_json::json!({
            "text": text,
            "voice": VOICE,
            "format": "pcm16",
        })
        .to_string();
        let response = agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body)
            .map_err(|error| format!("TTS request failed: {error}"))?;
        let reader = BufReader::new(response.into_reader());
        let mut sample_rate = 24_000u32;
        for line in reader.lines() {
            if !self.current(generation) {
                return Ok(());
            }
            let line = line.map_err(|error| format!("TTS stream: {error}"))?;
            let Some(payload) = line.strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
                continue;
            };
            if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
                return Err(format!("TTS unavailable: {error}"));
            }
            if value.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Ok(());
            }
            if let Some(sr) = value.get("sr").and_then(|v| v.as_u64()) {
                sample_rate = sr as u32;
            }
            let Some(encoded) = value.get("pcm16").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
                continue;
            };
            let samples: Vec<f32> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| i16::from_le_bytes(*pair) as f32 / 32768.0)
                .collect();
            if samples.is_empty() {
                continue;
            }
            let mut output = self
                .inner
                .output
                .lock()
                .map_err(|_| "TTS output is unavailable".to_string())?;
            if output.is_none() {
                let spec = rune::AudioOutputSpec::new(
                    rune::SampleFormat::F32,
                    sample_rate.clamp(8_000, 192_000),
                    1,
                )
                .buffer_duration(Duration::from_millis(500));
                let opened = rune::AudioOutput::open(spec)
                    .map_err(|error| format!("No audio output device: {error}"))?;
                opened.play();
                *output = Some(opened);
            }
            let Some(output) = output.as_ref() else {
                return Err("TTS output is unavailable".to_string());
            };
            // Backpressure: the server can synthesize faster than real time,
            // so wait for ring capacity instead of dropping the tail.
            let mut sent = 0usize;
            while sent < samples.len() && self.current(generation) {
                match output.push_f32(&samples[sent..]) {
                    Ok(0) | Err(rune::AudioPushError::Full) => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Ok(accepted) => sent += accepted,
                    Err(error) => {
                        return Err(format!("TTS audio output: {error}"));
                    }
                }
            }
        }
        Ok(())
    }
}
