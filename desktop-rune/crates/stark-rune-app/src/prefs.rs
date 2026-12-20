//! Local desktop preferences that are not server configuration.
//!
//! These live beside the harness data so a portable install keeps its feel
//! when moved, but they are never exported with chats. API keys remain in the
//! separate secrets store; nothing here is a secret.

use serde::{Deserialize, Serialize};

/// What Enter does while the agent works (`general.followUpBehavior`);
/// the alternate chord does the other. Queue waits for the turn to finish,
/// Steer joins it at the next step boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUp {
    Queue,
    #[default]
    Steer,
}

impl<'de> Deserialize<'de> for FollowUp {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = Option::<String>::deserialize(deserializer)?;
        Ok(Self::parse(name.as_deref().unwrap_or_default()))
    }
}

impl FollowUp {
    pub fn parse(name: &str) -> Self {
        match name {
            "queue" => Self::Queue,
            _ => Self::Steer,
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Queue => Self::Steer,
            Self::Steer => Self::Queue,
        }
    }
}

/// Motion preference (`settings.appearance.row.reduceMotion`): follow the
/// system, or force motion on/off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReduceMotion {
    #[default]
    System,
    On,
    Off,
}

impl<'de> Deserialize<'de> for ReduceMotion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = Option::<String>::deserialize(deserializer)?;
        Ok(Self::parse(name.as_deref().unwrap_or_default()))
    }
}

impl ReduceMotion {
    pub fn parse(name: &str) -> Self {
        match name {
            "on" => Self::On,
            "off" => Self::Off,
            _ => Self::System,
        }
    }

    /// The stored pref name (upstream `ReduceMotion.name()`).
    #[allow(dead_code)]
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => opencode_i18n::t!("settings.appearance.row.reduceMotion.system"),
            Self::On => opencode_i18n::t!("settings.appearance.row.reduceMotion.on"),
            Self::Off => opencode_i18n::t!("settings.appearance.row.reduceMotion.off"),
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::System => Self::On,
            Self::On => Self::Off,
            Self::Off => Self::System,
        }
    }

    /// The effective reduced-motion answer for a platform preference.
    pub fn effective(self, system_reduced_motion: bool) -> bool {
        match self {
            Self::System => system_reduced_motion,
            Self::On => true,
            Self::Off => false,
        }
    }
}

/// Hex's Parakeet vocabulary limits, mirrored so the app saves a list the
/// server can use without silently dropping most of it.
pub const MAX_VOCABULARY_TERMS: usize = 500;
pub const MAX_VOCABULARY_TERM_CHARS: usize = 64;
pub const MAX_VOCABULARY_SOUNDS_LIKE: usize = 16;

/// One name Parakeet should spell right, plus the spellings it may show
/// instead ("sounds like").
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocabularyEntry {
    #[serde(default)]
    pub term: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sounds_like: Vec<String>,
}

/// How readily transcription swaps heard words for a vocabulary term.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VocabularyBoost {
    Off,
    Light,
    #[default]
    Normal,
    Strong,
}

impl VocabularyBoost {
    pub const ALL: [Self; 4] = [Self::Off, Self::Light, Self::Normal, Self::Strong];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Light => "Light",
            Self::Normal => "Normal",
            Self::Strong => "Strong",
        }
    }
}

/// One user replacement: a phrase as heard and the text that replaces it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextReplacement {
    pub from: String,
    pub to: String,
}

/// Hex's optional post-dictation cleanup. Everything is off by default; the
/// transcript is raw unless the person turns a step on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostProcessing {
    pub filler_words: bool,
    pub spoken_formatting: bool,
    pub spoken_symbols: bool,
    pub replacements: Vec<TextReplacement>,
}

/// Stark Island and voice-dock preferences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LivePrefs {
    /// Show the native top-edge island while the app runs. The island is the
    /// live surface even when no chat window is open.
    pub island: bool,
    /// Send a finished voice transcript immediately instead of leaving it in
    /// the active chat's composer as a draft.
    pub auto_send_voice: bool,
    /// Browser only: speak completed assistant replies with the backend TTS
    /// voice. Native uses per-chat Live mode instead.
    #[serde(default)]
    pub speak_replies: bool,
    /// Hide the island from screen recordings (`WDA_EXCLUDEFROMCAPTURE`).
    pub exclude_from_capture: bool,
    /// Launch the installed app in the background at sign-in.
    pub start_with_windows: bool,
    /// Names Parakeet should know. The bundled server reads this list with
    /// every dictation; the default keeps the old built-in "Stark" bias
    /// visible and editable.
    #[serde(default = "default_vocabulary")]
    pub vocabulary: Vec<VocabularyEntry>,
    /// Parakeet's vocabulary-rescoring strength.
    pub vocabulary_boost: VocabularyBoost,
    /// Preferred input device. Empty means the system default. The next
    /// capture uses it; a missing device falls back to the default.
    #[serde(default)]
    pub input_device: String,
    /// Optional cleanup applied after the transcript arrives.
    #[serde(default)]
    pub post_processing: PostProcessing,
    /// Canonical timeline column width (`focused`/`comfortable`/`wide`,
    /// upstream `timelineWidth`); unknown names fall back to comfortable.
    #[serde(default)]
    pub timeline_width: String,
    /// Canonical "Changed files" turn footer (`showTurnDiffs`); upstream
    /// default is off, and Stark's artifacts panel owns the footer then.
    #[serde(default)]
    pub show_turn_diffs: bool,
    /// Approve permission requests without asking (`permissions.autoApproves`
    /// global default; per-workspace overrides live in
    /// `auto_accept_by_workspace`). Requests marked `required` always ask.
    #[serde(default)]
    pub auto_accept_permissions: bool,
    /// Per-workspace auto-accept overrides (upstream
    /// `project.settings.autoAccept`): a present entry wins over the global
    /// default for that workspace; an absent entry inherits it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub auto_accept_by_workspace: std::collections::BTreeMap<String, bool>,
    /// Show Sources chips under replies that searched or read pages
    /// (upstream Experimental › Sources, default off).
    #[serde(default)]
    pub sources: bool,
    /// Follow-up delivery while a run is active (upstream
    /// `general.followUpBehavior`, default Steer).
    #[serde(default)]
    pub follow_up: FollowUp,
    /// Preview Find matches on hover over the match count
    /// (upstream Experimental › Find previews, default off).
    #[serde(default)]
    pub find_previews: bool,
    /// Display language chosen in Settings Preferences (an `opencode_i18n`
    /// locale id); `None` follows the system languages (upstream `language`).
    pub language: Option<String>,
    /// Trackpad pinch / Ctrl-wheel zooms the window (upstream `pinchZoom`;
    /// off by default).
    pub pinch_zoom: bool,
    /// Underline misspelled words while typing (upstream `spellcheck`; on by
    /// default).
    #[serde(default = "default_spellcheck")]
    pub spellcheck: bool,
    /// Reduce motion (`settings/appearance`: System, On or Off; System follows
    /// the OS preference).
    pub reduce_motion: ReduceMotion,
    /// Smooth timeline motion (`smoothTimelineV2`). `None` follows the renderer:
    /// on by default, off on a settled software renderer (upstream
    /// `effective_smooth_timeline`).
    #[serde(default)]
    pub smooth_timeline: Option<bool>,
}

fn default_spellcheck() -> bool {
    true
}

fn default_vocabulary() -> Vec<VocabularyEntry> {
    vec![VocabularyEntry {
        term: "Stark".to_string(),
        sounds_like: Vec::new(),
    }]
}

impl Default for LivePrefs {
    fn default() -> Self {
        Self {
            island: true,
            auto_send_voice: false,
            speak_replies: false,
            exclude_from_capture: false,
            start_with_windows: false,
            vocabulary: default_vocabulary(),
            vocabulary_boost: VocabularyBoost::Normal,
            input_device: String::new(),
            post_processing: PostProcessing::default(),
            timeline_width: "comfortable".to_string(),
            show_turn_diffs: false,
            auto_accept_permissions: false,
            auto_accept_by_workspace: std::collections::BTreeMap::new(),
            sources: false,
            find_previews: false,
            follow_up: FollowUp::Steer,
            language: None,
            pinch_zoom: false,
            spellcheck: true,
            reduce_motion: ReduceMotion::System,
            smooth_timeline: None,
        }
    }
}

/// Makes the saved display language current (upstream `language::apply_host`):
/// `language` when chosen, else the system's languages; headless runs stay in
/// English so snapshots do not follow the machine.
pub fn apply_language(prefs: &LivePrefs) {
    let id = match prefs.language.as_deref() {
        Some(id)
            if opencode_i18n::locales()
                .iter()
                .any(|locale| locale.id() == id) =>
        {
            id
        }
        _ if rune::is_headless() => "en",
        _ => opencode_i18n::detect(),
    };
    opencode_i18n::set_locale(id);
    let tag = opencode_i18n::locale().tag().to_string();
    let (script, regions) = match tag.as_str() {
        "zh-Hant" => ("Hant", &["HK", "MO", "TW"][..]),
        "zh-Hans" => ("Hans", &["CN", "SG"][..]),
        _ => {
            rune::text::set_language(Some(&tag));
            rune::labels::set_locale(opencode_i18n::t!("intl.names.locale"));
            rune::labels::set_direction(ui_direction());
            return;
        }
    };
    let languages = rune::system_languages();
    if let Some(region) = languages
        .iter()
        .find_map(|candidate| matching_zh_region(candidate, script, regions))
    {
        let regional = format!("{tag}-{}", region.to_ascii_uppercase());
        rune::text::set_language(Some(&regional));
    } else {
        rune::text::set_language(Some(&tag));
    }
    rune::labels::set_locale(opencode_i18n::t!("intl.names.locale"));
    rune::labels::set_direction(ui_direction());
}

/// Returns `candidate`'s BCP-47 region subtag when `candidate` is a Chinese
/// tag matching `script` with a region in `regions`.
fn matching_zh_region<'a>(candidate: &'a str, script: &str, regions: &[&str]) -> Option<&'a str> {
    let mut parts = candidate.split(['-', '_']);
    if !parts.next()?.eq_ignore_ascii_case("zh") {
        return None;
    }
    let second = parts.next()?;
    let region = if second.eq_ignore_ascii_case(script) {
        parts.next()?
    } else {
        second
    };
    regions
        .iter()
        .any(|allowed| region.eq_ignore_ascii_case(allowed))
        .then_some(region)
}

/// The locale's text direction as Rune wants it.
pub fn ui_direction() -> rune::Direction {
    match opencode_i18n::direction() {
        opencode_i18n::Direction::Rtl => rune::Direction::Rtl,
        opencode_i18n::Direction::Ltr => rune::Direction::Ltr,
    }
}

impl LivePrefs {
    /// Raw smooth-timeline preference (`smoothTimelineV2`): on unless turned off.
    #[allow(dead_code)]
    pub fn smooth_timeline(&self) -> bool {
        self.smooth_timeline.unwrap_or(true)
    }

    /// Effective smooth-timeline state for a window on `settled_software`:
    /// honors an explicit preference, adapts an unset default to off on settled
    /// software, and keeps it on for hardware GPUs and pending handover frames.
    pub fn effective_smooth_timeline(&self, settled_software: bool) -> bool {
        self.smooth_timeline.unwrap_or(!settled_software)
    }

    /// Effective auto-accept for one workspace: its override when present,
    /// otherwise the global default. An empty workspace id always inherits.
    pub fn auto_accept_for(&self, workspace_id: &str) -> bool {
        if !workspace_id.is_empty() {
            if let Some(on) = self.auto_accept_by_workspace.get(workspace_id) {
                return *on;
            }
        }
        self.auto_accept_permissions
    }

    /// Cycle one workspace's override through inherit → on → off → inherit
    /// (upstream `project.settings.autoAccept` tri-state). Empty ids are a
    /// no-op: they have no row to cycle.
    pub fn cycle_auto_accept_workspace(&mut self, workspace_id: &str) {
        if workspace_id.is_empty() {
            return;
        }
        match self.auto_accept_by_workspace.get(workspace_id) {
            None => {
                self.auto_accept_by_workspace
                    .insert(workspace_id.to_string(), true);
            }
            Some(true) => {
                self.auto_accept_by_workspace
                    .insert(workspace_id.to_string(), false);
            }
            Some(false) => {
                self.auto_accept_by_workspace.remove(workspace_id);
            }
        }
    }

    /// Normalize the list the way Hex and the server do: trimmed, unique
    /// terms in list order, at most 64 characters each, and up to 16 usable
    /// spellings per term.
    pub fn sanitized(mut self) -> Self {
        let mut entries: Vec<VocabularyEntry> = Vec::new();
        for entry in std::mem::take(&mut self.vocabulary) {
            let Some(term) = clean_term(&entry.term, MAX_VOCABULARY_TERM_CHARS) else {
                continue;
            };
            if entries
                .iter()
                .any(|kept| kept.term.to_lowercase() == term.to_lowercase())
            {
                continue;
            }
            if entries.len() >= MAX_VOCABULARY_TERMS {
                break;
            }
            let mut sounds_like: Vec<String> = Vec::new();
            for spelling in entry.sounds_like {
                let Some(spelling) = clean_term(&spelling, MAX_VOCABULARY_TERM_CHARS) else {
                    continue;
                };
                if spelling.to_lowercase() == term.to_lowercase()
                    || sounds_like
                        .iter()
                        .any(|kept| kept.to_lowercase() == spelling.to_lowercase())
                {
                    continue;
                }
                if sounds_like.len() >= MAX_VOCABULARY_SOUNDS_LIKE {
                    break;
                }
                sounds_like.push(spelling);
            }
            entries.push(VocabularyEntry { term, sounds_like });
        }
        self.vocabulary = entries;
        self.input_device = self.input_device.trim().to_string();
        self.auto_accept_by_workspace
            .retain(|workspace, _| !workspace.trim().is_empty());
        self
    }

    /// The list as the Settings field shows it: one entry per line, with
    /// `term | spelling, spelling` for "sounds like" spellings.
    pub fn vocabulary_text(&self) -> String {
        self.vocabulary
            .iter()
            .map(|entry| {
                if entry.sounds_like.is_empty() {
                    entry.term.clone()
                } else {
                    format!("{} | {}", entry.term, entry.sounds_like.join(", "))
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Replace the list from the Settings field. Returns whether it changed,
    /// so the caller can skip an identical write on every keypress.
    pub fn set_vocabulary_text(&mut self, text: &str) -> bool {
        let entries = text
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() {
                    return None;
                }
                let (term, sounds_like) = match line.split_once('|') {
                    Some((term, spellings)) => (term, spellings),
                    None => (line, ""),
                };
                Some(VocabularyEntry {
                    term: term.trim().to_string(),
                    sounds_like: sounds_like
                        .split(',')
                        .map(|spelling| spelling.trim().to_string())
                        .filter(|spelling| !spelling.is_empty())
                        .collect(),
                })
            })
            .collect::<Vec<_>>();
        let before = self.vocabulary.clone();
        self.vocabulary = entries;
        *self = self.clone().sanitized();
        self.vocabulary != before
    }

    pub fn set_vocabulary_boost(&mut self, boost: VocabularyBoost) -> bool {
        if self.vocabulary_boost == boost {
            return false;
        }
        self.vocabulary_boost = boost;
        true
    }

    /// One replacement per line, `from = to`. `->` and `=>` also work.
    pub fn replacements_text(&self) -> String {
        self.post_processing
            .replacements
            .iter()
            .map(|rule| format!("{} = {}", rule.from, rule.to))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Replace the list from Settings. Returns whether it changed.
    pub fn set_replacements_text(&mut self, text: &str) -> bool {
        let mut replacements: Vec<TextReplacement> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let split = line
                .split_once("=>")
                .or_else(|| line.split_once("->"))
                .or_else(|| line.split_once('='));
            let Some((from, to)) = split else {
                continue;
            };
            let from = clean_term(from, MAX_VOCABULARY_TERM_CHARS);
            let Some(from) = from else {
                continue;
            };
            if replacements
                .iter()
                .any(|kept| kept.from.to_lowercase() == from.to_lowercase())
            {
                continue;
            }
            replacements.push(TextReplacement {
                from,
                to: to.trim().to_string(),
            });
            if replacements.len() >= MAX_VOCABULARY_TERMS {
                break;
            }
        }
        if replacements == self.post_processing.replacements {
            return false;
        }
        self.post_processing.replacements = replacements;
        true
    }
}

/// Collapses whitespace and trims to `max` characters, or `None` when
/// nothing is left.
fn clean_term(text: &str, max: usize) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = collapsed.chars().take(max).collect();
    let trimmed = trimmed.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(not(target_arch = "wasm32"))]
fn prefs_path() -> Option<std::path::PathBuf> {
    let root = std::env::var("STARK_HARNESS_ROOT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var("LOCALAPPDATA").ok().map(|value| {
                std::path::PathBuf::from(value)
                    .join("StarkRune")
                    .join("data")
            })
        })?;
    Some(root.join(".deep_agents").join("desktop.json"))
}

/// The harness data root prefs live under (`.deep_agents/` sits inside it), or
/// `None` on the web build / without `STARK_HARNESS_ROOT` or `LOCALAPPDATA`.
pub fn data_root() -> Option<std::path::PathBuf> {
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        prefs_path()?
            .parent()?
            .parent()
            .map(std::path::PathBuf::from)
    }
}

/// Load preferences, falling back to defaults on a missing or malformed file.
pub fn load() -> LivePrefs {
    #[cfg(target_arch = "wasm32")]
    {
        LivePrefs::default()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(path) = prefs_path() else {
            return LivePrefs::default();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<LivePrefs>(&text).ok())
            .unwrap_or_default()
            .sanitized()
    }
}

/// Persist preferences atomically. Best effort: a read-only data root must
/// never stop the island from running.
pub fn save(prefs: &LivePrefs) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = prefs;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(path) = prefs_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let Ok(text) = serde_json::to_vec_pretty(prefs) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LivePrefs, ReduceMotion, TextReplacement, VocabularyBoost, VocabularyEntry};

    #[test]
    fn defaults_show_the_island_and_stage_voice_drafts() {
        let prefs = LivePrefs::default();
        assert!(prefs.island, "the island is the live surface");
        assert!(
            !prefs.auto_send_voice,
            "voice defaults to a reviewable draft"
        );
        assert!(!prefs.speak_replies, "browser speech is opt-in");
        assert!(!prefs.exclude_from_capture);
        assert!(!prefs.start_with_windows);
        assert_eq!(prefs.vocabulary[0].term, "Stark");
        assert_eq!(prefs.vocabulary_boost, VocabularyBoost::Normal);
        assert!(prefs.input_device.is_empty());
    }

    #[test]
    fn the_saved_microphone_is_trimmed_and_round_trips() {
        let prefs = LivePrefs {
            input_device: "  Microphone (USB)  ".to_string(),
            ..LivePrefs::default()
        };
        let prefs = prefs.sanitized();
        assert_eq!(prefs.input_device, "Microphone (USB)");
        let round: LivePrefs =
            serde_json::from_str(&serde_json::to_string(&prefs).unwrap()).unwrap();
        assert_eq!(round.input_device, "Microphone (USB)");
    }

    #[test]
    fn serde_keeps_unknown_keys_compatible_and_reads_partial_files() {
        let parsed: LivePrefs =
            serde_json::from_str(r#"{"auto_send_voice":true,"future":1}"#).unwrap();
        assert!(parsed.island, "missing fields keep their defaults");
        assert!(parsed.auto_send_voice);
        assert_eq!(
            parsed.vocabulary[0].term, "Stark",
            "older files gain the visible default term"
        );
        let round = serde_json::to_string(&parsed).unwrap();
        assert!(round.contains("auto_send_voice"));
        assert!(round.contains("vocabulary"));
    }

    #[test]
    fn the_settings_text_round_trips_terms_and_sounds_like() {
        let mut prefs = LivePrefs::default();
        assert!(prefs
            .set_vocabulary_text("Stark\nOpenCode | open code, open-code\n\n  Rune  |  roon  "));
        assert_eq!(
            prefs.vocabulary,
            [
                VocabularyEntry {
                    term: "Stark".into(),
                    sounds_like: Vec::new()
                },
                VocabularyEntry {
                    term: "OpenCode".into(),
                    sounds_like: vec!["open code".into(), "open-code".into()]
                },
                VocabularyEntry {
                    term: "Rune".into(),
                    sounds_like: vec!["roon".into()]
                },
            ]
        );
        assert_eq!(
            prefs.vocabulary_text(),
            "Stark\nOpenCode | open code, open-code\nRune | roon"
        );
        let text = prefs.vocabulary_text();
        assert!(
            !prefs.set_vocabulary_text(&text),
            "an unchanged field is not written again"
        );
    }

    #[test]
    fn vocabulary_text_sanitizes_duplicates_and_caps() {
        let mut prefs = LivePrefs::default();
        prefs.set_vocabulary_text("Rune | roon\nrune | roon, roon\n  | ignored");
        assert_eq!(
            prefs.vocabulary,
            [VocabularyEntry {
                term: "Rune".into(),
                sounds_like: vec!["roon".into()]
            }]
        );
    }

    #[test]
    fn replacements_parse_equals_and_arrows_and_dedupe() {
        let mut prefs = LivePrefs::default();
        assert!(prefs.set_replacements_text(
            "open code = OpenCode\nstark -> Stark\nnope\nOpen Code => code\n# comment"
        ));
        assert_eq!(
            prefs.post_processing.replacements,
            [
                TextReplacement {
                    from: "open code".into(),
                    to: "OpenCode".into()
                },
                TextReplacement {
                    from: "stark".into(),
                    to: "Stark".into()
                }
            ]
        );
        let text = prefs.replacements_text();
        assert!(
            !prefs.set_replacements_text(&text),
            "unchanged is not saved"
        );
    }

    #[test]
    fn cleanup_is_off_by_default_and_old_settings_still_load() {
        let defaults = LivePrefs::default();
        assert!(!defaults.post_processing.filler_words);
        assert!(!defaults.post_processing.spoken_formatting);
        assert!(!defaults.post_processing.spoken_symbols);
        let parsed: LivePrefs = serde_json::from_str(r#"{"vocabulary":[]}"#).unwrap();
        assert!(!parsed.post_processing.filler_words);
    }

    #[test]
    fn auto_accept_resolves_override_then_global() {
        let mut prefs = LivePrefs::default();
        assert!(!prefs.auto_accept_for("ws-a"), "global default off");
        assert!(!prefs.auto_accept_for(""), "empty workspace inherits");
        prefs.auto_accept_permissions = true;
        assert!(prefs.auto_accept_for("ws-a"), "inherits the global");
        prefs
            .auto_accept_by_workspace
            .insert("ws-a".to_string(), false);
        assert!(!prefs.auto_accept_for("ws-a"), "override wins over global");
        assert!(
            prefs.auto_accept_for("ws-b"),
            "other workspaces still inherit"
        );
        assert!(prefs.auto_accept_for(""), "empty workspace never overrides");
    }

    #[test]
    fn auto_accept_workspace_cycles_inherit_on_off_inherit() {
        let mut prefs = LivePrefs::default();
        prefs.cycle_auto_accept_workspace("ws-a");
        assert_eq!(prefs.auto_accept_by_workspace.get("ws-a"), Some(&true));
        prefs.cycle_auto_accept_workspace("ws-a");
        assert_eq!(prefs.auto_accept_by_workspace.get("ws-a"), Some(&false));
        prefs.cycle_auto_accept_workspace("ws-a");
        assert!(!prefs.auto_accept_by_workspace.contains_key("ws-a"));
        prefs.cycle_auto_accept_workspace("");
        assert!(
            prefs.auto_accept_by_workspace.is_empty(),
            "empty id is a no-op"
        );
    }

    #[test]
    fn auto_accept_overrides_round_trip_and_old_files_still_load() {
        let mut prefs = LivePrefs::default();
        prefs
            .auto_accept_by_workspace
            .insert("ws-a".to_string(), true);
        let text = serde_json::to_string(&prefs).unwrap();
        let parsed: LivePrefs = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parsed.auto_accept_by_workspace,
            prefs.auto_accept_by_workspace
        );
        let legacy: LivePrefs =
            serde_json::from_str(r#"{"auto_accept_permissions":true}"#).unwrap();
        assert!(legacy.auto_accept_permissions);
        assert!(legacy.auto_accept_by_workspace.is_empty());
    }

    #[test]
    fn follow_up_behavior_defaults_to_steer_and_round_trips() {
        let prefs = LivePrefs::default();
        assert_eq!(prefs.follow_up, super::FollowUp::Steer);
        assert_eq!(super::FollowUp::parse("queue"), super::FollowUp::Queue);
        assert_eq!(super::FollowUp::parse("unknown"), super::FollowUp::Steer);
        let parsed: LivePrefs = serde_json::from_str(r#"{"follow_up":"queue"}"#).unwrap();
        assert_eq!(parsed.follow_up, super::FollowUp::Queue);
        let legacy: LivePrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.follow_up, super::FollowUp::Steer);
        let round: LivePrefs =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(round.follow_up, super::FollowUp::Queue);
    }
    #[test]
    fn general_preferences_default_and_round_trip() {
        let defaults = LivePrefs::default();
        assert_eq!(defaults.language, None);
        assert!(!defaults.pinch_zoom, "pinch zoom defaults off");
        assert!(defaults.spellcheck, "spellcheck defaults on");
        let parsed: LivePrefs =
            serde_json::from_str(r#"{"pinch_zoom":true,"spellcheck":false,"language":"de"}"#)
                .unwrap();
        assert_eq!(parsed.language.as_deref(), Some("de"));
        assert!(parsed.pinch_zoom);
        assert!(!parsed.spellcheck);
        let legacy: LivePrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.language, defaults.language);
        assert_eq!(legacy.pinch_zoom, defaults.pinch_zoom);
        assert_eq!(legacy.spellcheck, defaults.spellcheck);
        let round: LivePrefs =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(round.language.as_deref(), Some("de"));
        assert!(round.pinch_zoom);
        assert!(!round.spellcheck);
    }
    #[test]
    fn reduce_motion_pref_maps_and_round_trips() {
        assert_eq!(ReduceMotion::default(), ReduceMotion::System);
        assert_eq!(ReduceMotion::parse("on"), ReduceMotion::On);
        assert_eq!(ReduceMotion::parse("off"), ReduceMotion::Off);
        assert_eq!(ReduceMotion::parse("unknown"), ReduceMotion::System);
        assert_eq!(ReduceMotion::System.name(), "system");
        assert_eq!(ReduceMotion::System.toggled(), ReduceMotion::On);
        assert_eq!(ReduceMotion::On.toggled(), ReduceMotion::Off);
        assert_eq!(ReduceMotion::Off.toggled(), ReduceMotion::System);
        assert!(ReduceMotion::On.effective(false));
        assert!(!ReduceMotion::Off.effective(true));
        assert!(ReduceMotion::System.effective(true));
        assert!(!ReduceMotion::System.effective(false));
        let parsed: LivePrefs = serde_json::from_str(r#"{"reduce_motion":"off"}"#).unwrap();
        assert_eq!(parsed.reduce_motion, ReduceMotion::Off);
        let legacy: LivePrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.reduce_motion, ReduceMotion::System);
        let round: LivePrefs =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(round.reduce_motion, ReduceMotion::Off);
    }
    #[test]
    fn smooth_timeline_pref_follows_renderer_and_round_trips() {
        let defaults = LivePrefs::default();
        assert_eq!(defaults.smooth_timeline, None);
        assert!(defaults.smooth_timeline());
        assert!(defaults.effective_smooth_timeline(false));
        assert!(!defaults.effective_smooth_timeline(true));
        let off: LivePrefs = serde_json::from_str(r#"{"smooth_timeline":false}"#).unwrap();
        assert!(!off.smooth_timeline());
        assert!(!off.effective_smooth_timeline(false));
        let on: LivePrefs = serde_json::from_str(r#"{"smooth_timeline":true}"#).unwrap();
        assert!(on.smooth_timeline());
        assert!(on.effective_smooth_timeline(true));
        let round: LivePrefs = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert_eq!(round.smooth_timeline, Some(false));
    }
}
