//! Typed canvas document.
//!
//! The canvas is not a chat list. It is a document that owns chat cards,
//! project cards, and future add-ons. Server-derived chat hierarchy may be
//! *replaced*; user-owned project cards and manual layout must survive.
//!
//! Ephemeral interaction state (camera, hover, drag, selection) is not part of
//! this document. Only items and their durable layout are.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::id::{ChatId, ProjectId};

pub const CANVAS_SCHEMA_VERSION: u32 = 1;

fn schema_version() -> u32 {
    CANVAS_SCHEMA_VERSION
}

/// Stable card identity. A local draft has an id before it has a chat id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CanvasItemId(String);

impl CanvasItemId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn chat(id: impl Into<String>) -> Self {
        Self(format!("chat:{}", id.into()))
    }

    pub fn project(id: impl Into<String>) -> Self {
        Self(format!("project:{}", id.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CanvasItemId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<String> for CanvasItemId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for CanvasItemId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasChat {
    pub id: CanvasItemId,
    /// `None` while a draft card has not been assigned a server chat yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<ChatId>,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub compact: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasProject {
    pub id: CanvasItemId,
    pub project_id: ProjectId,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub compact: bool,
}

/// A non-chat, non-project surface (notes, terminals, previews, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasAddon {
    pub id: CanvasItemId,
    pub addon: String,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub compact: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CanvasItem {
    Chat(CanvasChat),
    Project(CanvasProject),
    Addon(CanvasAddon),
}

impl CanvasItem {
    pub fn id(&self) -> &CanvasItemId {
        match self {
            Self::Chat(chat) => &chat.id,
            Self::Project(project) => &project.id,
            Self::Addon(addon) => &addon.id,
        }
    }

    pub fn as_chat(&self) -> Option<&CanvasChat> {
        match self {
            Self::Chat(chat) => Some(chat),
            Self::Project(_) | Self::Addon(_) => None,
        }
    }

    pub fn as_project(&self) -> Option<&CanvasProject> {
        match self {
            Self::Project(project) => Some(project),
            Self::Chat(_) | Self::Addon(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasDocument {
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub items: Vec<CanvasItem>,
}

impl Default for CanvasDocument {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasDocument {
    pub fn new() -> Self {
        Self {
            schema_version: CANVAS_SCHEMA_VERSION,
            items: Vec::new(),
        }
    }

    pub fn is_supported(&self) -> bool {
        self.schema_version <= CANVAS_SCHEMA_VERSION
    }

    pub fn get(&self, id: &CanvasItemId) -> Option<&CanvasItem> {
        self.items.iter().find(|item| item.id() == id)
    }

    pub fn get_mut(&mut self, id: &CanvasItemId) -> Option<&mut CanvasItem> {
        self.items.iter_mut().find(|item| item.id() == id)
    }

    /// Insert or replace one item by identity. Returns the replaced item.
    pub fn upsert(&mut self, item: CanvasItem) -> Option<CanvasItem> {
        if let Some(slot) = self
            .items
            .iter_mut()
            .find(|current| current.id() == item.id())
        {
            return Some(std::mem::replace(slot, item));
        }
        self.items.push(item);
        None
    }

    pub fn remove(&mut self, id: &CanvasItemId) -> Option<CanvasItem> {
        let index = self.items.iter().position(|item| item.id() == id)?;
        Some(self.items.remove(index))
    }

    /// Collapse duplicate identities, keeping the last occurrence. Persisted
    /// documents can be edited by older builds; loading must be lossless for
    /// distinct items and deterministic for duplicate ids.
    pub fn normalize(&mut self) {
        let mut seen = HashSet::new();
        let mut normalized = Vec::with_capacity(self.items.len());
        for item in self.items.drain(..).rev() {
            if seen.insert(item.id().clone()) {
                normalized.push(item);
            }
        }
        normalized.reverse();
        self.items = normalized;
    }

    /// Replace the server-derived chat cards while preserving every
    /// non-chat item and the manual layout of chats that still exist.
    ///
    /// This is the operation that used to discard project cards.
    pub fn replace_chat_items(&mut self, chats: Vec<CanvasChat>) {
        let existing: HashMap<CanvasItemId, (f32, f32, bool)> = self
            .items
            .iter()
            .filter_map(|item| match item {
                CanvasItem::Chat(chat) => Some((chat.id.clone(), (chat.x, chat.y, chat.compact))),
                CanvasItem::Project(_) | CanvasItem::Addon(_) => None,
            })
            .collect();
        self.items
            .retain(|item| !matches!(item, CanvasItem::Chat(_)));
        self.items.extend(chats.into_iter().map(|mut chat| {
            if let Some((x, y, compact)) = existing.get(&chat.id) {
                chat.x = *x;
                chat.y = *y;
                chat.compact = *compact;
            }
            CanvasItem::Chat(chat)
        }));
        self.normalize();
    }

    pub fn chat_items(&self) -> impl Iterator<Item = &CanvasChat> {
        self.items.iter().filter_map(CanvasItem::as_chat)
    }

    pub fn project_items(&self) -> impl Iterator<Item = &CanvasProject> {
        self.items.iter().filter_map(CanvasItem::as_project)
    }

    pub fn to_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str, x: f32) -> CanvasChat {
        CanvasChat {
            id: CanvasItemId::chat(id),
            chat_id: Some(ChatId::new(id)),
            x,
            y: 0.0,
            compact: false,
        }
    }

    fn project(id: &str) -> CanvasProject {
        CanvasProject {
            id: CanvasItemId::project(id),
            project_id: ProjectId::new(id),
            x: 400.0,
            y: 80.0,
            compact: true,
        }
    }

    #[test]
    fn document_round_trips_with_typed_items() {
        let mut document = CanvasDocument::new();
        document.upsert(CanvasItem::Chat(chat("c1", 10.0)));
        document.upsert(CanvasItem::Project(project("p1")));
        document.upsert(CanvasItem::Addon(CanvasAddon {
            id: CanvasItemId::new("addon:notes"),
            addon: "notes".into(),
            x: 1.0,
            y: 2.0,
            compact: false,
        }));
        let bytes = document.to_json().unwrap();
        let parsed = CanvasDocument::from_json(&bytes).unwrap();
        assert_eq!(parsed, document);
        assert!(parsed.is_supported());
    }

    #[test]
    fn replacing_chat_cards_never_drops_project_cards() {
        let mut document = CanvasDocument::new();
        document.upsert(CanvasItem::Chat(chat("c1", 10.0)));
        document.upsert(CanvasItem::Project(project("p1")));
        document.replace_chat_items(vec![chat("c1", 999.0), chat("c2", 20.0)]);
        assert_eq!(document.project_items().count(), 1);
        assert_eq!(document.chat_items().count(), 2);
        // Manual position of a surviving chat is preserved.
        let c1 = document
            .get(&CanvasItemId::chat("c1"))
            .and_then(CanvasItem::as_chat)
            .unwrap();
        assert_eq!(c1.x, 10.0);
    }

    #[test]
    fn duplicate_ids_normalize_deterministically() {
        let mut document = CanvasDocument::new();
        document.items.push(CanvasItem::Chat(chat("c1", 1.0)));
        document.items.push(CanvasItem::Chat(chat("c1", 2.0)));
        assert_eq!(document.items.len(), 2);
        document.normalize();
        assert_eq!(document.items.len(), 1);
        let c1 = document.chat_items().next().unwrap();
        assert_eq!(c1.x, 2.0);
    }

    #[test]
    fn a_missing_schema_version_reads_as_the_current_one() {
        let document: CanvasDocument = serde_json::from_str(r#"{"items":[]}"#).unwrap();
        assert_eq!(document.schema_version, CANVAS_SCHEMA_VERSION);
        assert!(document.is_supported());
    }
}
