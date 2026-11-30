//! Browser half of the backend voice bridge.
//!
//! `getUserMedia` feeds a `ScriptProcessorNode`; the samples are resampled to
//! 16 kHz with the same FFT resampler native capture uses and sent as PCM16
//! over the same `/api/voice/ws` protocol. An async pump owns the session,
//! drains socket events into [`VoiceMsg`], and enforces the same finalize
//! deadline as the native worker. All JS callbacks hold a `Weak` reference to
//! that state, so dropping the session does not leave a callback cycle.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

use crate::prefs::LivePrefs;
use crate::voice::VoiceMsg;
use crate::voice_audio::FftResampler;
use crate::voice_ws::{
    parse_event, pcm16le, remember_turn, session_start, ServerEvent, VOICE_WS_PATH,
};

const PUMP_MS: i32 = 50;
const FINALIZE_MS: f64 = 15_000.0;
const MAX_PENDING_FRAMES: usize = 3_000;

/// Start the browser capture and voice link. Microphone permission is
/// asynchronous; failures arrive as [`VoiceMsg::Error`] like native capture.
pub fn start(tx: Sender<VoiceMsg>, stop: Arc<AtomicBool>, prefs: LivePrefs) -> Result<(), String> {
    let Some(window) = web_sys::window() else {
        return Err("no browser window".to_string());
    };
    let media = window
        .navigator()
        .media_devices()
        .map_err(|_| "microphone is unavailable; use HTTPS or localhost".to_string())?;
    spawn_local(async move {
        if let Err(error) = run(media, tx.clone(), stop, prefs).await {
            let _ = tx.send(VoiceMsg::Error(format!("mic: {error}")));
        }
    });
    Ok(())
}

async fn run(
    media: web_sys::MediaDevices,
    tx: Sender<VoiceMsg>,
    stop: Arc<AtomicBool>,
    prefs: LivePrefs,
) -> Result<(), String> {
    let state = Rc::new(RefCell::new(WebVoice::new(tx, stop)));
    let result = run_inner(&state, media, prefs).await;
    state.borrow_mut().cleanup();
    result
}

async fn run_inner(
    state: &Rc<RefCell<WebVoice>>,
    media: web_sys::MediaDevices,
    prefs: LivePrefs,
) -> Result<(), String> {
    let url = voice_ws_url()?;
    let socket =
        web_sys::WebSocket::new(&url).map_err(|error| format!("voice link: {}", js(&error)))?;
    socket.set_binary_type(web_sys::BinaryType::Arraybuffer);
    install_socket_handlers(state, &socket, &prefs);
    state.borrow_mut().socket = Some(socket);

    let stream = get_stream(media, &prefs).await?;
    state.borrow_mut().stream = Some(stream.clone());
    setup_audio(state, &stream)?;

    while !pump(state) {
        sleep_ms(PUMP_MS).await;
    }
    Ok(())
}

fn install_socket_handlers(
    state: &Rc<RefCell<WebVoice>>,
    socket: &web_sys::WebSocket,
    prefs: &LivePrefs,
) {
    let start = session_start(&prefs.vocabulary, prefs.vocabulary_boost);

    let open_state = Rc::downgrade(state);
    let onopen = Closure::wrap(Box::new(move || {
        if let Some(state) = open_state.upgrade() {
            let mut voice = state.borrow_mut();
            voice.open = true;
            if let Some(socket) = voice.socket.as_ref() {
                let _ = socket.send_with_str(&start);
            }
            voice.flush();
        }
    }) as Box<dyn FnMut()>);
    socket.set_onopen(Some(onopen.into_js_value().unchecked_ref()));

    let message_state = Rc::downgrade(state);
    let onmessage = Closure::wrap(Box::new(move |event: web_sys::MessageEvent| {
        if let Some(state) = message_state.upgrade() {
            let mut voice = state.borrow_mut();
            if let Some(text) = event.data().as_string() {
                voice.incoming.push_back(parse_event(&text));
            }
        }
    }) as Box<dyn FnMut(web_sys::MessageEvent)>);
    socket.set_onmessage(Some(onmessage.into_js_value().unchecked_ref()));

    let error_state = Rc::downgrade(state);
    let onerror = Closure::wrap(Box::new(move |_event: web_sys::Event| {
        if let Some(state) = error_state.upgrade() {
            state.borrow_mut().closed = Some("voice link error".to_string());
        }
    }) as Box<dyn FnMut(web_sys::Event)>);
    socket.set_onerror(Some(onerror.into_js_value().unchecked_ref()));

    let close_state = Rc::downgrade(state);
    let onclose = Closure::wrap(Box::new(move |_event: web_sys::CloseEvent| {
        if let Some(state) = close_state.upgrade() {
            state.borrow_mut().closed = Some("voice link closed".to_string());
        }
    }) as Box<dyn FnMut(web_sys::CloseEvent)>);
    socket.set_onclose(Some(onclose.into_js_value().unchecked_ref()));
}

async fn get_stream(
    media: web_sys::MediaDevices,
    prefs: &LivePrefs,
) -> Result<web_sys::MediaStream, String> {
    let audio = js_sys::Object::new();
    set(&audio, "echoCancellation", &JsValue::TRUE)?;
    set(&audio, "noiseSuppression", &JsValue::TRUE)?;
    set(&audio, "autoGainControl", &JsValue::TRUE)?;
    if !prefs.input_device.trim().is_empty() {
        let device = js_sys::Object::new();
        set(
            &device,
            "exact",
            &JsValue::from_str(prefs.input_device.trim()),
        )?;
        set(&audio, "deviceId", &device.into())?;
    }
    let constraints = js_sys::Object::new();
    set(&constraints, "audio", &audio.into())?;
    set(&constraints, "video", &JsValue::FALSE)?;
    let constraints: web_sys::MediaStreamConstraints = constraints.unchecked_into();
    let promise = media
        .get_user_media_with_constraints(&constraints)
        .map_err(|error| format!("microphone request: {}", js(&error)))?;
    let value = JsFuture::from(promise)
        .await
        .map_err(|error| format!("microphone permission: {}", js(&error)))?;
    value
        .dyn_into::<web_sys::MediaStream>()
        .map_err(|_| "microphone stream missing".to_string())
}

fn setup_audio(state: &Rc<RefCell<WebVoice>>, stream: &web_sys::MediaStream) -> Result<(), String> {
    let context = web_sys::AudioContext::new().map_err(|error| js(&error))?;
    // The mic click is a user gesture; resume is best-effort for browsers
    // that still create the context suspended.
    let _ = context.resume();
    let source = context
        .create_media_stream_source(stream)
        .map_err(|error| js(&error))?;
    let processor = context
        .create_script_processor_with_buffer_size(4096)
        .map_err(|error| js(&error))?;
    let gain = context.create_gain().map_err(|error| js(&error))?;
    gain.gain().set_value(0.0);
    source
        .connect_with_audio_node(&processor)
        .map_err(|error| js(&error))?;
    processor
        .connect_with_audio_node(&gain)
        .map_err(|error| js(&error))?;
    gain.connect_with_audio_node(&context.destination())
        .map_err(|error| js(&error))?;

    let rate = context.sample_rate().max(1.0) as u32;
    let mut resampler = FftResampler::new(rate, crate::voice_audio::SAMPLE_RATE);
    let mut resampled = Vec::new();
    let audio_state = Rc::downgrade(state);
    let onprocess = Closure::wrap(Box::new(move |event: web_sys::AudioProcessingEvent| {
        let Some(state) = audio_state.upgrade() else {
            return;
        };
        let Ok(input) = event.input_buffer() else {
            return;
        };
        let channels = input.number_of_channels().max(1);
        let frames = input.length() as usize;
        let mut mono = vec![0.0f32; frames];
        for channel in 0..channels {
            let Ok(data) = input.get_channel_data(channel) else {
                continue;
            };
            for (index, sample) in data.iter().take(frames).enumerate() {
                mono[index] += *sample / channels as f32;
            }
        }
        resampled.clear();
        match resampler.as_mut() {
            Some(resampler) => resampler.process(&mono, &mut resampled),
            None => resampled.extend_from_slice(&mono),
        }
        if resampled.is_empty() {
            return;
        }
        let mut voice = state.borrow_mut();
        if voice.stopping || voice.finalized {
            return;
        }
        voice.send_pcm(&resampled);
    }) as Box<dyn FnMut(web_sys::AudioProcessingEvent)>);
    processor.set_onaudioprocess(Some(onprocess.into_js_value().unchecked_ref()));

    let mut voice = state.borrow_mut();
    voice.context = Some(context);
    voice.source = Some(source);
    voice.processor = Some(processor);
    voice.gain = Some(gain);
    Ok(())
}

fn pump(state: &Rc<RefCell<WebVoice>>) -> bool {
    let mut voice = state.borrow_mut();
    if voice.finalized {
        return true;
    }
    voice.flush();
    if voice.stop.load(Ordering::Relaxed) && !voice.stopping {
        voice.begin_stop();
    }
    if let Some(message) = voice.closed.take() {
        if voice.stopping {
            voice.finish_with_preview(&format!("voice link closed: {message}"));
        } else {
            let _ = voice
                .tx
                .send(VoiceMsg::Error(format!("voice link: {message}")));
            voice.finalized = true;
            voice.cleanup();
        }
        return true;
    }
    while let Some(event) = voice.incoming.pop_front() {
        match event {
            ServerEvent::Ready => {}
            ServerEvent::Partial(text) => {
                let _ = voice.tx.send(VoiceMsg::Transcript {
                    text,
                    is_final: false,
                });
            }
            ServerEvent::Final(text) => {
                remember_turn(&mut voice.preview, &text);
                let _ = voice.tx.send(VoiceMsg::TurnFinal(text));
            }
            ServerEvent::SessionFinal(text) => {
                let _ = voice.tx.send(VoiceMsg::SessionFinal(text));
                voice.finalized = true;
                voice.cleanup();
                return true;
            }
            ServerEvent::Discarded => {
                let _ = voice.tx.send(VoiceMsg::Discarded);
            }
            ServerEvent::Warning(message) => {
                let _ = voice
                    .tx
                    .send(VoiceMsg::Note(format!("dictation: {message}")));
            }
            ServerEvent::Error(message) => {
                if voice.stopping {
                    voice.finish_with_preview(&format!("dictation: {message}"));
                } else {
                    let _ = voice
                        .tx
                        .send(VoiceMsg::Error(format!("dictation: {message}")));
                    voice.finalized = true;
                    voice.cleanup();
                }
                return true;
            }
            ServerEvent::Stopped => {
                if voice.stopping {
                    voice.finish_with_preview("dictation stopped");
                } else {
                    voice.finalized = true;
                    voice.cleanup();
                }
                return true;
            }
            ServerEvent::Ignore => {}
        }
    }
    if voice.stopping && js_sys::Date::now() - voice.stop_at >= FINALIZE_MS {
        voice.finish_with_preview("dictation finish timed out; the words heard so far were kept");
        return true;
    }
    voice.finalized
}

fn voice_ws_url() -> Result<String, String> {
    let origin = crate::transport::api_origin();
    let (scheme, rest) = origin
        .split_once("://")
        .ok_or_else(|| format!("invalid API origin: {origin}"))?;
    let scheme = match scheme {
        "https" => "wss",
        "http" => "ws",
        other => return Err(format!("unsupported API scheme: {other}")),
    };
    let mut url = format!("{scheme}://{rest}{VOICE_WS_PATH}");
    // A browser WebSocket handshake cannot carry `X-API-Token`; the server
    // accepts the same pairing token on this one route as a query parameter.
    let token = crate::transport::pairing_token();
    if !token.is_empty() {
        let token = js_sys::encode_uri_component(&token)
            .as_string()
            .unwrap_or(token);
        url.push_str("?token=");
        url.push_str(&token);
    }
    Ok(url)
}

fn set(object: &js_sys::Object, key: &str, value: &JsValue) -> Result<(), String> {
    js_sys::Reflect::set(object, &JsValue::from_str(key), value)
        .map(|_| ())
        .map_err(|error| format!("microphone constraints: {}", js(&error)))
}

fn js(error: &JsValue) -> String {
    error
        .as_string()
        .or_else(|| {
            js_sys::JSON::stringify(error)
                .ok()
                .and_then(|value| value.as_string())
        })
        .unwrap_or_else(|| "unknown browser error".to_string())
}

async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Some(window) = web_sys::window() {
            let _ = window
                .set_timeout_with_callback_and_timeout_and_arguments_0(resolve.unchecked_ref(), ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

struct WebVoice {
    socket: Option<web_sys::WebSocket>,
    open: bool,
    stopping: bool,
    finalized: bool,
    stop_at: f64,
    outgoing: VecDeque<Vec<u8>>,
    incoming: VecDeque<ServerEvent>,
    closed: Option<String>,
    preview: String,
    /// Resampled samples that have not filled a server 10 ms frame yet.
    carry: Vec<f32>,
    tx: Sender<VoiceMsg>,
    stop: Arc<AtomicBool>,
    context: Option<web_sys::AudioContext>,
    stream: Option<web_sys::MediaStream>,
    source: Option<web_sys::MediaStreamAudioSourceNode>,
    processor: Option<web_sys::ScriptProcessorNode>,
    gain: Option<web_sys::GainNode>,
}

impl WebVoice {
    fn new(tx: Sender<VoiceMsg>, stop: Arc<AtomicBool>) -> Self {
        Self {
            socket: None,
            open: false,
            stopping: false,
            finalized: false,
            stop_at: 0.0,
            outgoing: VecDeque::new(),
            incoming: VecDeque::new(),
            closed: None,
            preview: String::new(),
            carry: Vec::new(),
            tx,
            stop,
            context: None,
            stream: None,
            source: None,
            processor: None,
            gain: None,
        }
    }

    fn send_pcm(&mut self, samples: &[f32]) {
        // The server's VAD classifies 10 ms frames (160 samples at 16 kHz).
        // ScriptProcessor blocks are much larger, so split before sending.
        self.carry.extend_from_slice(samples);
        while self.carry.len() >= 160 {
            let chunk: Vec<f32> = self.carry.drain(..160).collect();
            let bytes = pcm16le(&chunk);
            if bytes.is_empty() {
                continue;
            }
            if self.open {
                if let Some(socket) = self.socket.as_ref() {
                    let _ = socket.send_with_u8_array(&bytes);
                }
            } else if self.outgoing.len() < MAX_PENDING_FRAMES {
                self.outgoing.push_back(bytes);
            }
        }
    }

    fn flush(&mut self) {
        if !self.open {
            return;
        }
        let Some(socket) = self.socket.clone() else {
            return;
        };
        while let Some(bytes) = self.outgoing.pop_front() {
            let _ = socket.send_with_u8_array(&bytes);
        }
    }

    fn begin_stop(&mut self) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.stop_at = js_sys::Date::now();
        if let Some(socket) = self.socket.as_ref() {
            let _ = socket.send_with_str(r#"{"type":"session.stop"}"#);
        }
        if let Some(processor) = self.processor.as_ref() {
            processor.set_onaudioprocess(None);
        }
        if let Some(stream) = self.stream.as_ref() {
            let tracks = stream.get_tracks();
            for index in 0..tracks.length() {
                if let Ok(track) = tracks.get(index).dyn_into::<web_sys::MediaStreamTrack>() {
                    track.stop();
                }
            }
        }
        if let Some(context) = self.context.as_ref() {
            let _ = context.close();
        }
    }

    fn finish_with_preview(&mut self, note: &str) {
        if self.finalized {
            return;
        }
        let _ = self.tx.send(VoiceMsg::Note(note.to_string()));
        let text = std::mem::take(&mut self.preview);
        let _ = self.tx.send(VoiceMsg::SessionFinal(text));
        self.finalized = true;
        self.cleanup();
    }

    fn cleanup(&mut self) {
        if let Some(processor) = self.processor.take() {
            processor.set_onaudioprocess(None);
        }
        if let Some(context) = self.context.take() {
            let _ = context.close();
        }
        if let Some(stream) = self.stream.take() {
            let tracks = stream.get_tracks();
            for index in 0..tracks.length() {
                if let Ok(track) = tracks.get(index).dyn_into::<web_sys::MediaStreamTrack>() {
                    track.stop();
                }
            }
        }
        if let Some(socket) = self.socket.take() {
            socket.set_onopen(None);
            socket.set_onmessage(None);
            socket.set_onerror(None);
            socket.set_onclose(None);
            let _ = socket.close();
        }
        self.source = None;
        self.gain = None;
        self.outgoing.clear();
        self.incoming.clear();
        self.carry.clear();
    }
}
