//! Prompt-cache policy resolution and breakpoint allocation.
//!
//! Ports upstream `vendor/opencode/packages/ai/src/cache-policy.ts` and
//! `protocols/utils/cache.ts` for Stark's flattened `ChatMessage` surface.
//! Requests default to the upstream `"auto"` policy: the last tool, the
//! first and last distinct system parts, and the conversation tail receive a
//! `CacheHint`. Explicit per-part hints, tool namespaces and effort/tool
//! update markers are not represented by Stark's message contract.

use crate::ChatMessage;

pub(crate) const MAX_BREAKPOINTS: usize = 4;

/// Cache policies a route accepts for inline markers (upstream
/// `Capabilities.cache.explicit.targets`). `QWEN` caches tools with the system
/// prompt and takes no tool breakpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheTargets {
    pub tools: bool,
    pub system: bool,
    pub messages: bool,
}

impl CacheTargets {
    pub(crate) const ALL: Self = Self {
        tools: true,
        system: true,
        messages: true,
    };
    pub(crate) const SYSTEM_AND_MESSAGES: Self = Self {
        tools: false,
        system: true,
        messages: true,
    };
}

/// Object-form `messages` placement, mirroring upstream `CachePolicyObject`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MessagesCacheSetting {
    Disabled,
    Tail(usize),
    LatestUserMessage,
    LatestAssistant,
}

/// Requested cache policy. Mirrors upstream `LLMRequest["cache"]`, where
/// `Auto` represents `undefined` or `"auto"`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum CacheSetting {
    #[default]
    Auto,
    None,
    Object {
        tools: Option<bool>,
        system: Option<bool>,
        messages: Option<MessagesCacheSetting>,
        ttl: Option<String>,
    },
}

impl CacheSetting {
    /// Upstream session requests pass `model.cache?.ttl` as the only
    /// request-level field: absent leaves the default `"auto"` policy while
    /// present narrows nothing and carries the marker lifetime.
    pub(crate) fn from_ttl(ttl: Option<&str>) -> Self {
        match ttl {
            Some(ttl) => Self::Object {
                tools: None,
                system: None,
                messages: None,
                ttl: Some(ttl.to_string()),
            },
            None => Self::Auto,
        }
    }

    pub(crate) fn resolve(&self) -> ResolvedCachePolicy {
        match self {
            Self::Auto => ResolvedCachePolicy {
                tools: true,
                system: true,
                messages: Some(ResolvedMessagesPolicy::Tail(1)),
                ttl: None,
            },
            Self::None => ResolvedCachePolicy::default(),
            Self::Object {
                tools,
                system,
                messages,
                ttl,
            } => ResolvedCachePolicy {
                tools: tools.unwrap_or(true),
                system: system.unwrap_or(true),
                messages: match messages {
                    None => Some(ResolvedMessagesPolicy::Tail(1)),
                    Some(MessagesCacheSetting::Disabled) => None,
                    Some(MessagesCacheSetting::Tail(count)) => {
                        Some(ResolvedMessagesPolicy::Tail(*count))
                    }
                    Some(MessagesCacheSetting::LatestUserMessage) => {
                        Some(ResolvedMessagesPolicy::LatestUserMessage)
                    }
                    Some(MessagesCacheSetting::LatestAssistant) => {
                        Some(ResolvedMessagesPolicy::LatestAssistant)
                    }
                },
                ttl: ttl.clone(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedMessagesPolicy {
    Tail(usize),
    LatestUserMessage,
    LatestAssistant,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResolvedCachePolicy {
    pub tools: bool,
    pub system: bool,
    pub messages: Option<ResolvedMessagesPolicy>,
    pub ttl: Option<String>,
}

/// Upstream `CacheTTL` pattern: digits followed by a duration unit.
pub(crate) fn valid_ttl(value: &str) -> bool {
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && digits < value.len() && matches!(&value[digits..], "ms" | "s" | "m" | "h" | "d")
}

pub(crate) fn validate(
    setting: &CacheSetting,
    protocol: &str,
) -> Result<ResolvedCachePolicy, String> {
    let policy = setting.resolve();
    if let Some(ttl) = policy.ttl.as_deref()
        && !valid_ttl(ttl)
    {
        return Err(format!(
            "{protocol} cache.ttl must be a duration such as 5m or 1h"
        ));
    }
    Ok(policy)
}

/// Which content part of a message received an automatic cache hint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MessageMark {
    #[default]
    None,
    Text,
    Media,
    Tool,
    /// A hint lands on a reasoning part, which the wire lowering paths do not
    /// emit cache markers for. It still counts against the policy budget.
    Reasoning,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CachePlan {
    pub tools: bool,
    /// Initial system parts (Stark represents these as a leading system
    /// message); true where a boundary hint was placed.
    pub system: Vec<bool>,
    pub messages: Vec<MessageMark>,
}

impl CachePlan {
    pub(crate) fn message(&self, index: usize) -> MessageMark {
        self.messages.get(index).copied().unwrap_or_default()
    }
}

fn message_mark(message: &ChatMessage) -> MessageMark {
    match message.role.as_str() {
        "user" => {
            if message
                .content
                .as_deref()
                .is_some_and(|text| !text.is_empty())
            {
                MessageMark::Text
            } else if !message.images.is_empty() {
                MessageMark::Media
            } else {
                MessageMark::None
            }
        }
        "assistant" => {
            if message
                .content
                .as_deref()
                .is_some_and(|text| !text.is_empty())
            {
                MessageMark::Text
            } else if message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
            {
                MessageMark::Tool
            } else if !message.reasoning.is_empty() {
                MessageMark::Reasoning
            } else {
                MessageMark::None
            }
        }
        "tool" => MessageMark::Tool,
        "system" => MessageMark::Text,
        _ => MessageMark::None,
    }
}

/// Runs upstream `applyCachePolicy`'s automatic placement bookkeeping over
/// Stark's messages and tools. The returned plan carries hints, not wire
/// markers; protocol lowering spends the separate breakpoint budget.
pub(crate) fn build_plan(
    setting: &CacheSetting,
    messages: &[ChatMessage],
    tool_count: usize,
) -> CachePlan {
    build_plan_with_targets(setting, messages, tool_count, CacheTargets::ALL)
}

pub(crate) fn build_plan_with_targets(
    setting: &CacheSetting,
    messages: &[ChatMessage],
    tool_count: usize,
    targets: CacheTargets,
) -> CachePlan {
    let policy = setting.resolve();
    let mut budget = MAX_BREAKPOINTS;
    let has_system = messages
        .first()
        .is_some_and(|message| message.role == "system");
    let mut system = vec![false; usize::from(has_system)];
    let mut tools = false;

    if targets.tools && policy.tools && tool_count > 0 && budget > 0 {
        tools = true;
        budget -= 1;
    }
    if targets.system && policy.system && !system.is_empty() && budget > 0 {
        system[0] = true;
        budget -= 1;
        let last = system.len() - 1;
        if last != 0 && budget > 0 {
            system[last] = true;
            budget -= 1;
        }
    }

    let logical_start = usize::from(has_system);
    let mut marks = vec![MessageMark::None; messages.len()];
    if targets.messages
        && let Some(strategy) = &policy.messages
    {
        match strategy {
            ResolvedMessagesPolicy::Tail(count) => {
                let logical_len = messages.len() - logical_start;
                let start = logical_start + logical_len.saturating_sub(*count);
                for (offset, message) in messages[start..].iter().enumerate() {
                    if budget == 0 {
                        break;
                    }
                    let mark = message_mark(message);
                    if mark != MessageMark::None {
                        marks[start + offset] = mark;
                        budget -= 1;
                    }
                }
            }
            ResolvedMessagesPolicy::LatestUserMessage | ResolvedMessagesPolicy::LatestAssistant => {
                let role = match strategy {
                    ResolvedMessagesPolicy::LatestUserMessage => "user",
                    _ => "assistant",
                };
                if budget > 0
                    && let Some((index, message)) = messages[logical_start..]
                        .iter()
                        .enumerate()
                        .rev()
                        .map(|(offset, message)| (logical_start + offset, message))
                        .find(|(_, message)| message.role == role)
                {
                    let mark = message_mark(message);
                    if mark != MessageMark::None {
                        marks[index] = mark;
                    }
                }
            }
        }
    }

    CachePlan {
        tools,
        system,
        messages: marks,
    }
}

/// Shared upstream `Cache.Breakpoints` counter. Protocol lowering spends from
/// `remaining` in tools -> system -> messages order.
#[derive(Clone, Debug)]
pub(crate) struct Breakpoints {
    remaining: usize,
    dropped: usize,
}

impl Breakpoints {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            remaining: cap,
            dropped: 0,
        }
    }

    pub(crate) fn take(&mut self) -> bool {
        if self.remaining == 0 {
            self.dropped += 1;
            return false;
        }
        self.remaining -= 1;
        true
    }

    pub(crate) fn dropped(&self) -> usize {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ImagePart, ToolCall};

    fn policy(
        ttl: Option<&str>,
        tools: Option<bool>,
        system: Option<bool>,
        messages: Option<MessagesCacheSetting>,
    ) -> CacheSetting {
        CacheSetting::Object {
            tools,
            system,
            messages,
            ttl: ttl.map(str::to_string),
        }
    }

    #[test]
    fn undefined_and_auto_resolve_to_automatic_placement() {
        let resolved = CacheSetting::Auto.resolve();
        assert!(resolved.tools && resolved.system && resolved.ttl.is_none());
        assert_eq!(resolved.messages, Some(ResolvedMessagesPolicy::Tail(1)));
        assert_eq!(
            CacheSetting::from_ttl(Some("1h")),
            policy(Some("1h"), None, None, None)
        );
        assert_eq!(
            CacheSetting::from_ttl(Some("1h")).resolve(),
            ResolvedCachePolicy {
                tools: true,
                system: true,
                messages: Some(ResolvedMessagesPolicy::Tail(1)),
                ttl: Some("1h".to_string()),
            }
        );
        assert_eq!(CacheSetting::None.resolve(), ResolvedCachePolicy::default());
    }

    #[test]
    fn object_policy_replaces_only_explicit_keys() {
        let resolved = policy(
            Some("1h"),
            Some(false),
            Some(false),
            Some(MessagesCacheSetting::LatestAssistant),
        )
        .resolve();
        assert!(!resolved.tools && !resolved.system);
        assert_eq!(
            resolved.messages,
            Some(ResolvedMessagesPolicy::LatestAssistant)
        );
        assert_eq!(resolved.ttl.as_deref(), Some("1h"));
        let disabled = policy(None, None, None, Some(MessagesCacheSetting::Disabled)).resolve();
        assert!(disabled.tools && disabled.system);
        assert_eq!(disabled.messages, None);
    }

    #[test]
    fn plan_marks_last_tool_system_boundaries_and_tail() {
        let messages = vec![
            ChatMessage::system("system"),
            ChatMessage::user("first"),
            ChatMessage::assistant("reply"),
            ChatMessage::user("latest"),
        ];
        let plan = build_plan(&CacheSetting::Auto, &messages, 2);
        assert!(plan.tools);
        assert_eq!(plan.system, vec![true]);
        assert_eq!(plan.message(0), MessageMark::None);
        assert_eq!(plan.message(1), MessageMark::None);
        assert_eq!(plan.message(2), MessageMark::None);
        assert_eq!(plan.message(3), MessageMark::Text);

        let latest_user_hints = build_plan(
            &policy(
                None,
                Some(false),
                Some(false),
                Some(MessagesCacheSetting::LatestUserMessage),
            ),
            &[
                ChatMessage::system("system"),
                ChatMessage::user("u1"),
                ChatMessage::assistant("a1"),
                ChatMessage::user("u2"),
            ],
            0,
        );
        assert_eq!(latest_user_hints.message(2), MessageMark::None);
        assert_eq!(latest_user_hints.message(3), MessageMark::Text);

        let latest_hints = build_plan(
            &policy(
                None,
                Some(false),
                Some(false),
                Some(MessagesCacheSetting::LatestAssistant),
            ),
            &messages,
            2,
        );
        assert!(!latest_hints.tools);
        assert_eq!(latest_hints.system, vec![false]);
        assert_eq!(latest_hints.message(2), MessageMark::Text);
        assert_eq!(latest_hints.message(3), MessageMark::None);
    }

    #[test]
    fn plan_selects_fallback_parts_and_skips_non_cacheable_messages() {
        let messages = vec![
            ChatMessage::user_with_images(
                "",
                vec![ImagePart {
                    url: "data:image/png;base64,AA==".to_string(),
                    note: String::new(),
                    mime_type: None,
                    native: None,
                }],
            ),
            ChatMessage::assistant_tool_calls(
                None,
                vec![ToolCall::function("call_1", "lookup", "{}")],
            ),
            ChatMessage::tool("call_1", "result"),
        ];
        let resolved = policy(
            None,
            Some(false),
            Some(false),
            Some(MessagesCacheSetting::Tail(3)),
        );
        let plan = build_plan(&resolved, &messages, 0);
        assert_eq!(plan.message(0), MessageMark::Media);
        assert_eq!(plan.message(1), MessageMark::Tool);
        assert_eq!(plan.message(2), MessageMark::Tool);

        let reasoning_only = vec![
            ChatMessage::assistant("").with_reasoning(vec![crate::ReasoningPart::new("plan")]),
        ];
        let reasoning_hints = build_plan(
            &policy(
                None,
                Some(false),
                Some(false),
                Some(MessagesCacheSetting::LatestAssistant),
            ),
            &reasoning_only,
            0,
        );
        assert_eq!(reasoning_hints.message(0), MessageMark::Reasoning);
    }

    #[test]
    fn policy_budget_caps_automatic_hints_at_four() {
        let messages = vec![
            ChatMessage::system("system"),
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
            ChatMessage::user("u2"),
            ChatMessage::assistant("a2"),
        ];
        // tools=1 + system=1 leaves two message hints; the tail window is
        // walked from its oldest message like upstream.
        let hints = build_plan(
            &policy(None, None, None, Some(MessagesCacheSetting::Tail(4))),
            &messages,
            1,
        );
        assert!(hints.tools);
        assert_eq!(hints.system, vec![true]);
        assert_eq!(hints.message(1), MessageMark::Text);
        assert_eq!(hints.message(2), MessageMark::Text);
        assert_eq!(hints.message(3), MessageMark::None);
        assert_eq!(hints.message(4), MessageMark::None);
    }

    #[test]
    fn breakpoints_spend_and_count_drops() {
        let mut breakpoints = Breakpoints::new(2);
        assert!(breakpoints.take());
        assert!(breakpoints.take());
        assert!(!breakpoints.take());
        assert_eq!(breakpoints.dropped(), 1);
    }

    #[test]
    fn validates_ttl_pattern() {
        assert!(valid_ttl("5m"));
        assert!(valid_ttl("1h"));
        assert!(valid_ttl("24h"));
        assert!(!valid_ttl("future-ttl"));
        assert!(!valid_ttl(""));
        assert!(!valid_ttl("1"));
    }
}
