//! Web stand-in for the native desktop presence module.
//!
//! The browser has no tray, native overlay or global shortcuts. The shell
//! still needs a shared state type, and the in-page voice card remains the
//! live surface there. Spoken replies use the backend Pocket TTS voice while
//! the composer voice mode is armed.

#[derive(Clone, Debug)]
pub struct PresenceState {
    pub listen_requested: bool,
    pub open_requested: bool,
    pub tts: crate::tts::TtsPlayer,
    was_main_live: bool,
    was_personal_live: bool,
    last_main_reply: Option<String>,
    last_personal_reply: Option<String>,
}

impl Default for PresenceState {
    fn default() -> Self {
        Self {
            listen_requested: false,
            open_requested: false,
            tts: crate::tts::TtsPlayer::default(),
            was_main_live: false,
            was_personal_live: false,
            last_main_reply: None,
            last_personal_reply: None,
        }
    }
}

pub fn tick(s: &mut crate::shell::ShellState, _clock: f64, _tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if let Some(note) = s.presence.tts.take_note() {
        s.transcript.voice.note = Some(format!("speech: {note}"));
        changed = true;
    }
    let armed = s.settings.live.speak_replies;
    let capturing = s.transcript.voice.live || s.personal.voice.live || s.canvas.voice.live;
    if s.presence.tts.is_speaking() && (capturing || !armed) {
        // Opening the mic is barge-in; turning the setting off stops speech.
        s.presence.tts.stop();
        changed = true;
    }
    let main_finished = s.presence.was_main_live && !s.transcript.live;
    let personal_finished = s.presence.was_personal_live && !s.personal.live;
    s.presence.was_main_live = s.transcript.live;
    s.presence.was_personal_live = s.personal.live;
    if armed && main_finished {
        if let Some((key, reply)) = last_reply(&s.transcript) {
            if s.presence.last_main_reply.as_deref() != Some(key.as_str()) {
                s.presence.last_main_reply = Some(key);
                s.presence.tts.speak(&reply);
                changed = true;
            }
        }
    }
    if armed && personal_finished {
        if let Some((key, reply)) = last_reply(&s.personal) {
            if s.presence.last_personal_reply.as_deref() != Some(key.as_str()) {
                s.presence.last_personal_reply = Some(key);
                s.presence.tts.speak(&reply);
                changed = true;
            }
        }
    }
    changed
}

fn last_reply(thread: &crate::rune_transcript::RuneTranscriptState) -> Option<(String, String)> {
    let row = thread.rows.iter().rev().find(|row| {
        row.role == "agent" && !row.is_streaming && !row.stopped && !row.body.trim().is_empty()
    })?;
    Some((row.key.clone(), row.body.clone()))
}

pub fn on_close(s: &mut crate::shell::ShellState, _tx: &mut rune::Tx) {
    s.presence.tts.stop();
}

pub fn on_quit(s: &mut crate::shell::ShellState, _tx: &mut rune::Tx) {
    s.presence.tts.stop();
}

pub fn shortcut_listen(s: &mut crate::shell::ShellState, _tx: &mut rune::Tx) {
    s.presence.listen_requested = true;
}

pub fn shortcut_open(s: &mut crate::shell::ShellState, _tx: &mut rune::Tx) {
    s.presence.open_requested = true;
}
