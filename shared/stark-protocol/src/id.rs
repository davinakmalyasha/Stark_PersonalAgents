//! Stable identity types.
//!
//! These are transparent on the wire: an id is still its string. The newtype
//! exists so a run id cannot be passed where a chat id is expected, and so
//! index-based addressing has no place to hide.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }

            pub fn is_empty(&self) -> bool {
                self.0.trim().is_empty()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self(String::new())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

string_id!(
    /// Stable chat identity. One chat owns at most one active run at a time.
    ChatId
);
string_id!(
    /// Identity of one admitted run. A retried command reuses its `RunId`.
    RunId
);
string_id!(
    /// Ephemeral live event identity (`evt_…`). Never a replay cursor.
    EventId
);
string_id!(
    /// Client-supplied idempotency key for a command.
    CommandId
);
string_id!(
    /// Group-project identity.
    ProjectId
);
string_id!(
    /// Workspace identity (a registered project id; `ws-harness` is Main).
    WorkspaceId
);
string_id!(
    /// Canonical effective-agent key.
    AgentKey
);

/// The UI's stable thread target.
///
/// Card order, selection and the "currently open" chat are interaction state
/// and must never be used to address a thread. Handlers capture one of these
/// variants at render time.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ThreadId {
    /// The main conversation surface.
    Main,
    /// The personal notes/memory surface.
    Personal,
    /// One chat thread.
    Chat(ChatId),
    /// One group-project thread.
    Project(ProjectId),
}

impl ThreadId {
    pub fn chat(id: impl Into<String>) -> Self {
        Self::Chat(ChatId::new(id))
    }

    pub fn project(id: impl Into<String>) -> Self {
        Self::Project(ProjectId::new(id))
    }

    pub fn as_chat(&self) -> Option<&ChatId> {
        match self {
            Self::Chat(id) => Some(id),
            Self::Main | Self::Personal | Self::Project(_) => None,
        }
    }

    pub fn as_project(&self) -> Option<&ProjectId> {
        match self {
            Self::Project(id) => Some(id),
            Self::Main | Self::Personal | Self::Chat(_) => None,
        }
    }
}

impl fmt::Display for ThreadId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Main => formatter.write_str("main"),
            Self::Personal => formatter.write_str("personal"),
            Self::Chat(id) => write!(formatter, "chat:{id}"),
            Self::Project(id) => write!(formatter, "project:{id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_transparent_on_the_wire() {
        let chat = ChatId::new("c1");
        assert_eq!(serde_json::to_string(&chat).unwrap(), r#""c1""#);
        let parsed: ChatId = serde_json::from_str(r#""c1""#).unwrap();
        assert_eq!(parsed, chat);
    }

    #[test]
    fn thread_identity_is_explicit_and_round_trips() {
        let thread = ThreadId::chat("c1");
        let value = serde_json::to_value(&thread).unwrap();
        assert_eq!(value, serde_json::json!({"kind": "chat", "id": "c1"}));
        assert_eq!(
            serde_json::from_value::<ThreadId>(value).unwrap(),
            ThreadId::Chat(ChatId::new("c1"))
        );
        assert_eq!(ThreadId::Main.to_string(), "main");
        assert_eq!(ThreadId::project("p1").to_string(), "project:p1");
    }

    #[test]
    fn no_thread_variant_falls_back_to_another_target() {
        let personal = ThreadId::Personal;
        assert!(personal.as_chat().is_none());
        assert!(personal.as_project().is_none());
    }
}
