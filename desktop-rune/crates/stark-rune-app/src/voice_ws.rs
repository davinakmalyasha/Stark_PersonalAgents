//! Backend-assisted dictation — "the bridge": capture stays local, speech
//! recognition runs in `stark-server`.
//!
//! The app streams 16 kHz mono PCM (`i16` little-endian) over the backend's
//! existing `/api/voice/ws` endpoint (`screen_routes::voice_ws_handler`) and
//! maps the server's events onto [`VoiceMsg::Transcript`], so the overlay,
//! live-bubble and draft-staging path is unchanged from the older producer.
//! The server owns VAD, pre-roll, endpointing and decoding, so no speech
//! model — and therefore no MSVC prebuilt — is linked into the app. That is
//! the same split the pre-rewrite shell used (`7b5810b`: browser PCM, server
//! VAD/STT, turn commit).
//!
//! Wire protocol (server side is authoritative):
//! * app → server: `{"type":"session.start"}`, binary PCM16 frames,
//!   `{"type":"session.stop"}`;
//! * server → app: `session.ready`, `transcript` (interim), `turn_final`,
//!   `session.error`, `session.stopped` (`live_event_json`).

#[cfg(not(target_arch = "wasm32"))]
use std::io::ErrorKind;
#[cfg(not(target_arch = "wasm32"))]
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

#[cfg(not(target_arch = "wasm32"))]
use tungstenite::error::Error as WsError;
#[cfg(not(target_arch = "wasm32"))]
use tungstenite::Message;

#[cfg(not(target_arch = "wasm32"))]
use crate::voice::VoiceMsg;

/// Endpoint mounted by `stark-server` (`main.rs` route table).
pub const VOICE_WS_PATH: &str = "/api/voice/ws";

/// Localhost connect budget: a refused connection fails instantly; this only
/// guards against a wedged listener so the mic toggle never hangs the UI.
#[cfg(not(target_arch = "wasm32"))]
const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
#[cfg(not(target_arch = "wasm32"))]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Session read poll. Tungstenite buffers partial frames, so a timed-out
/// read is the normal idle case; the short gap keeps audio frames flowing
/// from the capture channel while we wait for transcript events.
#[cfg(not(target_arch = "wasm32"))]
const READ_POLL: Duration = Duration::from_millis(120);
/// How long the app waits for the server's whole-dictation final after the
/// key comes up. It is longer than the server's own 10 s session deadline, so
/// a stalled turn still delivers `session.final` before this fires.
#[cfg(not(target_arch = "wasm32"))]
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(not(target_arch = "wasm32"))]
type Ws = tungstenite::WebSocket<TcpStream>;

/// The server events we act on (`live_event_json`); everything else
/// (`speech_started`, `pong`, unknown types) is ignored.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerEvent {
    Ready,
    Partial(String),
    Final(String),
    SessionFinal(String),
    Discarded,
    Warning(String),
    Error(String),
    Stopped,
    Ignore,
}

/// Parse one server text frame. Malformed JSON and unknown types are
/// ignored rather than fatal: the link stays usable.
#[cfg(not(target_arch = "wasm32"))]
pub fn parse_event(json: &str) -> ServerEvent {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return ServerEvent::Ignore;
    };
    let text_of = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("session.ready") => ServerEvent::Ready,
        Some("transcript") => ServerEvent::Partial(text_of("text")),
        Some("turn_final") => ServerEvent::Final(text_of("text")),
        Some("session.final") => ServerEvent::SessionFinal(text_of("text")),
        Some("turn_discarded") => ServerEvent::Discarded,
        Some("session.warning") => ServerEvent::Warning(text_of("warning")),
        Some("session.error") => ServerEvent::Error(text_of("error")),
        Some("session.stopped") => ServerEvent::Stopped,
        _ => ServerEvent::Ignore,
    }
}

/// Convert captured `f32` samples (`-1.0..=1.0`) to interleaved-free mono
/// `i16` little-endian bytes, which `LiveSession::feed_pcm16` reads back as
/// `i16` pairs. NaN maps to silence and out-of-range values clamp.
#[cfg(not(target_arch = "wasm32"))]
pub fn pcm16le(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        let value = if sample.is_nan() {
            0.0
        } else {
            sample.clamp(-1.0, 1.0)
        };
        let pcm = (value * i16::MAX as f32).round() as i16;
        bytes.extend_from_slice(&pcm.to_le_bytes());
    }
    bytes
}

/// The `session.start` frame: the vocabulary is read by the bundled server,
/// which owns Parakeet, and applies to this capture's turns.
#[cfg(not(target_arch = "wasm32"))]
pub fn session_start(
    vocabulary: &[crate::prefs::VocabularyEntry],
    boost: crate::prefs::VocabularyBoost,
) -> String {
    serde_json::json!({
        "type": "session.start",
        "vocabulary": vocabulary,
        "vocabulary_boost": boost,
    })
    .to_string()
}

/// Connect + handshake + `session.start`. Returns the open socket on
/// success; every failure is a one-line reason the caller can fall back on.
#[cfg(not(target_arch = "wasm32"))]
pub fn try_open(
    host: &str,
    port: u16,
    vocabulary: &[crate::prefs::VocabularyEntry],
    boost: crate::prefs::VocabularyBoost,
) -> Result<Ws, String> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("voice link {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("voice link {host}:{port}: no address"))?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("voice link {host}:{port}: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
    let url = format!("ws://{host}:{port}{VOICE_WS_PATH}");
    let (mut socket, _response) = tungstenite::client::client(url.as_str(), stream)
        .map_err(|e| format!("voice link {host}:{port}: {e}"))?;
    // Dialogue mode: short polls instead of one blocking read.
    let _ = socket.get_ref().set_read_timeout(Some(READ_POLL));
    socket
        .send(Message::text(session_start(vocabulary, boost)))
        .map_err(|e| format!("voice link {host}:{port}: {e}"))?;
    Ok(socket)
}

/// Run the session on its own worker: forward captured PCM, surface server
/// transcripts, honour the stop flag. The socket is already open, so this
/// only fails when the OS refuses to start the thread.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn_with(
    socket: Ws,
    pcm_rx: Receiver<Vec<f32>>,
    tx: Sender<VoiceMsg>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("stark-voice-ws".to_string())
        .spawn(move || run_session(socket, pcm_rx, tx, stop))
        .map(|_| ())
        .map_err(|e| format!("voice worker: {e}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn run_session(
    mut socket: Ws,
    pcm_rx: Receiver<Vec<f32>>,
    tx: Sender<VoiceMsg>,
    stop: Arc<AtomicBool>,
) {
    let mut ready = false;
    // The server may still be loading Parakeet when it accepts the socket.
    // Keep a few seconds of the first utterance instead of dropping it.
    let mut pending: Vec<Vec<f32>> = Vec::new();
    let mut stopping = false;
    let mut stop_sent: Option<Instant> = None;
    // Per-turn finals already received in this dictation. If the socket dies
    // or the final times out, these are the words worth keeping.
    let mut preview = String::new();
    let mut finalized = false;
    'session: loop {
        if stop.load(Ordering::Relaxed) && !stopping {
            if let Err(error) = socket.send(Message::text(r#"{"type":"session.stop"}"#)) {
                let _ = tx.send(VoiceMsg::Note(format!("voice link lost: {error}")));
                break;
            }
            stopping = true;
            stop_sent = Some(Instant::now());
        }
        if stopping && stop_sent.is_some_and(|at| at.elapsed() >= FINALIZE_TIMEOUT) {
            let _ = tx.send(VoiceMsg::Note(
                "dictation finish timed out; the words heard so far were kept".to_string(),
            ));
            break;
        }
        match socket.read() {
            Ok(Message::Text(text)) => match parse_event(text.as_str()) {
                ServerEvent::Ready => {
                    ready = true;
                    for frame in pending.drain(..) {
                        if let Err(e) = socket.send(Message::binary(pcm16le(&frame))) {
                            let _ = tx.send(VoiceMsg::Note(format!("voice link lost: {e}")));
                            break 'session;
                        }
                    }
                }
                ServerEvent::Partial(text) => {
                    let _ = tx.send(VoiceMsg::Transcript {
                        text,
                        is_final: false,
                    });
                }
                // One reply per pause. It is a live preview: the app keeps
                // capturing and the whole dictation arrives as `SessionFinal`
                // after the key comes up.
                ServerEvent::Final(text) => {
                    remember_turn(&mut preview, &text);
                    let _ = tx.send(VoiceMsg::TurnFinal(text));
                }
                ServerEvent::SessionFinal(text) => {
                    let _ = tx.send(VoiceMsg::SessionFinal(text));
                    finalized = true;
                    break;
                }
                ServerEvent::Discarded => {
                    let _ = tx.send(VoiceMsg::Discarded);
                }
                ServerEvent::Warning(message) => {
                    let _ = tx.send(VoiceMsg::Note(format!("dictation: {message}")));
                }
                ServerEvent::Error(message) => {
                    // Honest note (e.g. a server built without Parakeet); the
                    // meter keeps running, matching the capture failure mode.
                    let _ = tx.send(VoiceMsg::Note(format!("dictation: {message}")));
                    break;
                }
                ServerEvent::Stopped => break,
                ServerEvent::Ignore => {}
            },
            Ok(Message::Close(_)) => break,
            // Ping/Pong are answered by tungstenite; other frames are noise.
            Ok(_) => {}
            Err(WsError::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => {
                let _ = tx.send(VoiceMsg::Note(format!("voice link closed: {e}")));
                break;
            }
        }
        // Drain the bounded capture queue. Before `session.ready`, keep a
        // short pre-roll instead of discarding the first words of a cold
        // `session.start` (the model load can take seconds). After the stop
        // is sent, keep reading for the session final but drop new audio.
        loop {
            match pcm_rx.try_recv() {
                Ok(frame) => {
                    if stopping {
                        continue;
                    }
                    if !ready {
                        if pending.len() < 3_000 {
                            pending.push(frame);
                        }
                        continue;
                    }
                    if let Err(e) = socket.send(Message::binary(pcm16le(&frame))) {
                        let _ = tx.send(VoiceMsg::Note(format!("voice link lost: {e}")));
                        break 'session;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !stopping {
                        break 'session;
                    }
                    break;
                }
            }
        }
    }
    // Every exit from a stopped capture must be terminal for the app.
    // Without this, a dropped link or an early `session.error` leaves the
    // meter in "finishing" forever. Empty text still clears the state.
    if stopping && !finalized {
        let _ = tx.send(VoiceMsg::SessionFinal(std::mem::take(&mut preview)));
    }
    let _ = socket.close(None);
}

/// Join one received turn into the fallback preview with a single space.
#[cfg(not(target_arch = "wasm32"))]
fn remember_turn(preview: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !preview.is_empty() && !preview.chars().next_back().is_some_and(char::is_whitespace) {
        preview.push(' ');
    }
    preview.push_str(text);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn pcm16le_clamps_nan_and_roundtrips() {
        let bytes = pcm16le(&[0.0, 1.0, -1.0, 0.5, f32::NAN, 2.0]);
        assert_eq!(bytes.len(), 12, "two bytes per sample");
        assert_eq!(&bytes[0..2], &[0, 0], "silence");
        assert_eq!(&bytes[2..4], &[0xff, 0x7f], "+1.0 is i16::MAX");
        assert_eq!(&bytes[4..6], &[0x01, 0x80], "-1.0 is -i16::MAX");
        assert_eq!(&bytes[6..8], &[0x00, 0x40], "0.5 is half scale");
        assert_eq!(&bytes[8..10], &[0, 0], "NaN is silence");
        assert_eq!(&bytes[10..12], &[0xff, 0x7f], "out of range clamps");
    }

    #[test]
    fn session_start_carries_terms_spellings_and_boost() {
        let entries = [crate::prefs::VocabularyEntry {
            term: "OpenCode".into(),
            sounds_like: vec!["open code".into()],
        }];
        let text = session_start(&entries, crate::prefs::VocabularyBoost::Strong);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["type"], "session.start");
        assert_eq!(value["vocabulary"][0]["term"], "OpenCode");
        assert_eq!(value["vocabulary"][0]["sounds_like"][0], "open code");
        assert_eq!(value["vocabulary_boost"], "strong");
    }

    #[test]
    fn server_events_map_to_the_voice_protocol() {
        assert_eq!(
            parse_event(r#"{"type":"session.ready","model":"parakeet-unified-en-0.6b"}"#),
            ServerEvent::Ready
        );
        assert_eq!(
            parse_event(r#"{"type":"transcript","turn_id":"t1","text":"hel","final":false}"#),
            ServerEvent::Partial("hel".to_string())
        );
        assert_eq!(
            parse_event(r#"{"type":"turn_final","turn_id":"t1","text":"hello","duration_ms":900}"#),
            ServerEvent::Final("hello".to_string())
        );
        assert_eq!(
            parse_event(r#"{"type":"session.final","text":"hello there","duration_ms":1200}"#),
            ServerEvent::SessionFinal("hello there".to_string())
        );
        assert_eq!(
            parse_event(r#"{"type":"session.error","error":"Parakeet STT is not available"}"#),
            ServerEvent::Error("Parakeet STT is not available".to_string())
        );
        assert_eq!(
            parse_event(r#"{"type":"turn_discarded","turn_id":"t1"}"#),
            ServerEvent::Discarded
        );
        assert_eq!(
            parse_event(
                r#"{"type":"session.warning","warning":"a dictation turn took too long"}"#
            ),
            ServerEvent::Warning("a dictation turn took too long".to_string())
        );
        assert_eq!(
            parse_event(r#"{"type":"session.stopped"}"#),
            ServerEvent::Stopped
        );
        assert_eq!(
            parse_event(r#"{"type":"speech_started","level":0.4}"#),
            ServerEvent::Ignore
        );
        assert_eq!(parse_event("not json"), ServerEvent::Ignore);
    }

    #[test]
    fn the_timeout_preview_joins_turns_like_the_server_does() {
        let mut preview = String::new();
        remember_turn(&mut preview, "first.");
        remember_turn(&mut preview, "  second. ");
        remember_turn(&mut preview, "");
        assert_eq!(preview, "first. second.");
    }

    /// End-to-end against a real tungstenite server: start handshake, PCM
    /// frames as binary `i16`, partial then final mapped onto `VoiceMsg`.
    #[test]
    fn streams_pcm_and_maps_server_transcripts() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let mut socket = tungstenite::accept(stream).expect("ws handshake");
            let start = socket.read().expect("session.start");
            let Message::Text(start) = start else {
                panic!("expected session.start, got {start:?}");
            };
            let start: serde_json::Value = serde_json::from_str(start.as_str()).unwrap();
            assert_eq!(start["type"], "session.start");
            assert_eq!(start["vocabulary"][0]["term"], "Stark");
            assert_eq!(start["vocabulary_boost"], "normal");
            socket
                .send(Message::text(r#"{"type":"session.ready","model":"test"}"#))
                .expect("ready");
            let audio_bytes = loop {
                match socket.read().expect("audio") {
                    Message::Binary(bytes) => break bytes.len(),
                    Message::Ping(_) | Message::Pong(_) => {}
                    other => panic!("expected binary PCM, got {other:?}"),
                }
            };
            socket
                .send(Message::text(
                    r#"{"type":"transcript","turn_id":"t1","text":"hello","final":false}"#,
                ))
                .expect("partial");
            socket
                .send(Message::text(
                    r#"{"type":"turn_final","turn_id":"t1","text":"hello world","duration_ms":900}"#,
                ))
                .expect("turn final");
            socket
                .send(Message::text(
                    r#"{"type":"session.final","text":"hello world","duration_ms":1200}"#,
                ))
                .expect("session final");
            // Keep the link up until the client acknowledges the stop, so
            // the final event is never lost to a close race.
            loop {
                match socket.read() {
                    Ok(Message::Text(text)) if text.as_str().contains("session.stop") => break,
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            audio_bytes
        });

        let (pcm_tx, pcm_rx) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let prefs = crate::prefs::LivePrefs::default();
        let socket = try_open("127.0.0.1", port, &prefs.vocabulary, prefs.vocabulary_boost)
            .expect("open voice link");
        spawn_with(socket, pcm_rx, tx, stop).expect("spawn worker");
        // The server answers a single frame, so later sends may race the
        // worker's exit (final receipt stops the session): only the first
        // frame must reach it.
        for _ in 0..20 {
            if pcm_tx.send(vec![0.25f32; 160]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut partial = None;
        let mut turn_text = None;
        let mut final_text = None;
        for _ in 0..100 {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(VoiceMsg::Transcript {
                    text,
                    is_final: false,
                }) => partial = Some(text),
                Ok(VoiceMsg::TurnFinal(text)) => turn_text = Some(text),
                Ok(VoiceMsg::SessionFinal(text)) => {
                    final_text = Some(text);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert_eq!(partial.as_deref(), Some("hello"));
        assert_eq!(turn_text.as_deref(), Some("hello world"));
        assert_eq!(final_text.as_deref(), Some("hello world"));
        let audio_bytes = server.join().expect("server thread");
        assert_eq!(audio_bytes, 160 * 2, "one captured frame as i16 LE");
    }

    #[test]
    fn unreachable_server_returns_a_reason() {
        // Port 1 is never a Stark server on this box; the failure must be a
        // string (the caller falls back), not a panic.
        let err = try_open(
            "127.0.0.1",
            1,
            &crate::prefs::LivePrefs::default().vocabulary,
            crate::prefs::VocabularyBoost::Normal,
        )
        .expect_err("must fail");
        assert!(err.starts_with("voice link 127.0.0.1:1"), "got: {err}");
    }
}
