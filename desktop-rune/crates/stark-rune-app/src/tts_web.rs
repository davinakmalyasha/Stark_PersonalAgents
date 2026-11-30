//! Browser spoken replies for Live voice mode.
//!
//! The backend owns Pocket TTS. The web player fetches `/api/tts` as WAV,
//! plays it through an `HtmlAudioElement`, and shares the native player's
//! `is_speaking`/`stop`/`take_note` contract. Barge-in cancels playback and
//! asks the server to stop synthesizing.

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};

use crate::tts_clean::clean_for_tts;

const TTS_PATH: &str = "/api/tts";
const VOICE: &str = "jarvis";

#[derive(Clone)]
pub struct TtsPlayer {
    inner: Rc<RefCell<Inner>>,
}

struct Inner {
    generation: u64,
    speaking: bool,
    note: Option<String>,
    audio: Option<web_sys::HtmlAudioElement>,
    url: Option<String>,
}

impl Default for TtsPlayer {
    fn default() -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                generation: 0,
                speaking: false,
                note: None,
                audio: None,
                url: None,
            })),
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
        let mut inner = self.inner.borrow_mut();
        if let Some(audio) = inner.audio.as_ref() {
            let media: &web_sys::HtmlMediaElement = audio.unchecked_ref();
            if web_sys::HtmlMediaElement::ended(media) {
                inner.speaking = false;
            }
        }
        inner.speaking
    }

    /// Take one playback/synthesis failure for an inline note.
    pub fn take_note(&self) -> Option<String> {
        self.inner.borrow_mut().note.take()
    }

    /// Stop playback and cancel the server's current synthesis.
    pub fn stop(&self) {
        let (audio, url) = {
            let mut inner = self.inner.borrow_mut();
            inner.generation = inner.generation.wrapping_add(1);
            inner.speaking = false;
            (inner.audio.take(), inner.url.take())
        };
        if let Some(audio) = audio {
            let element: &web_sys::HtmlElement = audio.unchecked_ref();
            web_sys::HtmlElement::set_onended(element, None);
            web_sys::HtmlElement::set_onerror(element, None);
            let media: &web_sys::HtmlMediaElement = audio.unchecked_ref();
            let _ = web_sys::HtmlMediaElement::pause(media);
        }
        if let Some(url) = url {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
        spawn_local(async {
            let _ = crate::transport::fetch_send("POST", "/api/tts/cancel", None).await;
        });
    }

    /// Speak one final assistant message. A new call replaces the current
    /// utterance, which is also the barge-in path when the mic opens.
    pub fn speak(&self, text: &str) {
        let clean = clean_for_tts(text);
        if clean.is_empty() {
            return;
        }
        self.stop();
        let generation = {
            let mut inner = self.inner.borrow_mut();
            inner.generation = inner.generation.wrapping_add(1);
            inner.speaking = true;
            inner.note = None;
            inner.generation
        };
        let player = self.clone();
        spawn_local(async move {
            match fetch_wav(&clean).await {
                Ok(blob) => {
                    if !player.current(generation) {
                        return;
                    }
                    let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob) else {
                        player.fail(generation, "could not prepare the spoken reply");
                        return;
                    };
                    let Ok(audio) = web_sys::HtmlAudioElement::new_with_src(&url) else {
                        let _ = web_sys::Url::revoke_object_url(&url);
                        player.fail(generation, "could not open the audio player");
                        return;
                    };
                    let ended_state = Rc::downgrade(&player.inner);
                    let ended = Closure::wrap(Box::new(move || {
                        if let Some(inner) = ended_state.upgrade() {
                            inner.borrow_mut().speaking = false;
                        }
                    }) as Box<dyn FnMut()>);
                    let element: &web_sys::HtmlElement = audio.unchecked_ref();
                    web_sys::HtmlElement::set_onended(
                        element,
                        Some(ended.into_js_value().unchecked_ref()),
                    );
                    let error_state = Rc::downgrade(&player.inner);
                    let onerror = Closure::wrap(Box::new(move || {
                        if let Some(inner) = error_state.upgrade() {
                            let mut inner = inner.borrow_mut();
                            inner.speaking = false;
                            inner.note = Some("spoken reply playback failed".to_string());
                        }
                    }) as Box<dyn FnMut()>);
                    web_sys::HtmlElement::set_onerror(
                        element,
                        Some(onerror.into_js_value().unchecked_ref()),
                    );
                    let media: &web_sys::HtmlMediaElement = audio.unchecked_ref();
                    let play = web_sys::HtmlMediaElement::play(media);
                    {
                        let mut inner = player.inner.borrow_mut();
                        if inner.generation != generation {
                            let _ = web_sys::Url::revoke_object_url(&url);
                            return;
                        }
                        inner.audio = Some(audio);
                        inner.url = Some(url);
                    }
                    match play {
                        Ok(promise) => {
                            if JsFuture::from(promise).await.is_err() {
                                player.fail(
                                    generation,
                                    "the browser blocked audio playback; press the page once",
                                );
                            }
                        }
                        Err(error) => {
                            player.fail(generation, &format!("audio playback: {error:?}"));
                        }
                    }
                }
                Err(error) => player.fail(generation, &error),
            }
        });
    }

    fn current(&self, generation: u64) -> bool {
        let inner = self.inner.borrow();
        inner.generation == generation && inner.speaking
    }

    fn fail(&self, generation: u64, message: &str) {
        let mut inner = self.inner.borrow_mut();
        if inner.generation == generation {
            inner.speaking = false;
            inner.note = Some(message.to_string());
        }
    }
}

async fn fetch_wav(text: &str) -> Result<web_sys::Blob, String> {
    let window = web_sys::window().ok_or("no browser window")?;
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_mode(web_sys::RequestMode::Cors);
    init.set_body(&JsValue::from_str(
        &serde_json::json!({
            "text": text,
            "voice": VOICE,
            "format": "wav",
        })
        .to_string(),
    ));
    let headers = web_sys::Headers::new().map_err(|error| format!("headers: {error:?}"))?;
    headers
        .set("Content-Type", "application/json")
        .map_err(|error| format!("headers: {error:?}"))?;
    let token = crate::transport::pairing_token();
    if !token.is_empty() {
        headers
            .set("X-API-Token", &token)
            .map_err(|error| format!("headers: {error:?}"))?;
    }
    init.set_headers(&headers.into());
    let request =
        web_sys::Request::new_with_str_and_init(&crate::transport::api_url(TTS_PATH), &init)
            .map_err(|error| format!("request: {error:?}"))?;
    let response = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|error| format!("TTS request: {error:?}"))?;
    let response: web_sys::Response = response
        .dyn_into()
        .map_err(|_| "TTS response was not a Response".to_string())?;
    if !response.ok() {
        let detail = JsFuture::from(
            response
                .text()
                .map_err(|error| format!("TTS error body: {error:?}"))?,
        )
        .await
        .ok()
        .and_then(|value| value.as_string())
        .unwrap_or_default();
        return Err(format!("TTS HTTP {}: {detail}", response.status()));
    }
    let blob = JsFuture::from(
        response
            .blob()
            .map_err(|error| format!("TTS body: {error:?}"))?,
    )
    .await
    .map_err(|error| format!("TTS body: {error:?}"))?;
    blob.dyn_into::<web_sys::Blob>()
        .map_err(|_| "TTS body was not a Blob".to_string())
}
