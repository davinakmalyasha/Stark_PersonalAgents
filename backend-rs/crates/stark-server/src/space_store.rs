//! SpaceStore service — a port of upstream
//! `packages/server/src/space-store.ts` over the `SpaceRows` layer
//! in `stark-store`.
//!
//! DIVERGES FROM vendor/opencode (packages/server/src/space-store.ts):
//! stream mapping — upstream subscriptions
//! address a global `/api/event` stream by the id from its
//! `server.connected` event. Stark's event streams are per-chat
//! SSE (`/api/chats/{chat_id}/events`); the stream id is the chat
//! id (also announced as `stream_id` on `server.connected`), and
//! `attach` registers a broadcast channel whose receiver the chat
//! events handler forwards alongside the run broadcast.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use stark_contract::ServerEvent;
use stark_store::ChatStore;
use stark_store::spaces::{SpaceFrom, SpaceRow, WrittenChange, parse_cursor};
use tokio::sync::broadcast;

/// Rows one sync, or one subscribe's catch-up, reads at most.
pub const BATCH_SIZE: usize = 500;
/// Tombstone-creating deletes in a space between purge checks.
const PURGE_INTERVAL: i64 = 64;
struct Subscription {
    covered: i64,
    pending: Option<Vec<WrittenChange>>,
}

struct Attached {
    tx: broadcast::Sender<ServerEvent>,
    spaces: HashMap<String, Subscription>,
}

pub struct SpaceStore {
    store: ChatStore,
    epoch: Mutex<String>,
    streams: Mutex<HashMap<String, Attached>>,
    deletes: Mutex<HashMap<String, i64>>,
}

/// Unregisters the stream when the owning SSE task drops it.
pub struct SpaceStreamGuard {
    store: Arc<SpaceStore>,
    id: String,
}

impl Drop for SpaceStreamGuard {
    fn drop(&mut self) {
        self.store.detach(&self.id);
    }
}

impl SpaceStore {
    pub async fn new(store: ChatStore) -> Arc<Self> {
        let epoch = store
            .space_epoch()
            .await
            .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
        Arc::new(Self {
            store,
            epoch: Mutex::new(epoch),
            streams: Mutex::new(HashMap::new()),
            deletes: Mutex::new(HashMap::new()),
        })
    }

    pub fn epoch(&self) -> String {
        self.epoch.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub async fn reset_epoch(&self) -> Result<String, String> {
        let epoch = self
            .store
            .space_reset_epoch()
            .await
            .map_err(|error| error.to_string())?;
        if let Ok(mut guard) = self.epoch.lock() {
            *guard = epoch.clone();
        }
        Ok(epoch)
    }

    /// Attaches a stream id (chat id) and returns its receiver plus a
    /// guard that unregisters on drop. Re-attaching replaces the
    /// previous sender (upstream `streams.set` semantics).
    pub fn attach(
        self: &Arc<Self>,
        id: &str,
    ) -> (broadcast::Receiver<ServerEvent>, SpaceStreamGuard) {
        let (tx, rx) = broadcast::channel(256);
        if let Ok(mut streams) = self.streams.lock() {
            streams.insert(
                id.to_string(),
                Attached {
                    tx,
                    spaces: HashMap::new(),
                },
            );
        }
        (
            rx,
            SpaceStreamGuard {
                store: self.clone(),
                id: id.to_string(),
            },
        )
    }

    /// Sends an event to one attached stream (chat-keyed SSE viewers
    /// and global-feed space extensions), if attached.
    pub fn emit(&self, stream_id: &str, event: ServerEvent) -> bool {
        let Ok(streams) = self.streams.lock() else {
            return false;
        };
        match streams.get(stream_id) {
            Some(attached) => attached.tx.send(event).is_ok(),
            None => false,
        }
    }

    fn detach(&self, id: &str) {
        if let Ok(mut streams) = self.streams.lock() {
            streams.remove(id);
        }
    }

    fn change_event(row: &WrittenChange) -> ServerEvent {
        match &row.value {
            Some(value) => ServerEvent::new(
                "experimental.space.updated",
                json!({
                    "space": row.space,
                    "key": row.key,
                    "value": value,
                    "revision": row.revision,
                }),
            ),
            None => ServerEvent::new(
                "experimental.space.deleted",
                json!({
                    "space": row.space,
                    "key": row.key,
                    "revision": row.revision,
                }),
            ),
        }
    }

    /// Commits changes, purges tombstones on cadence, delivers to
    /// subscribed streams, and returns per-space heads with cursors.
    pub async fn write(
        &self,
        changes: &[(String, String, Option<String>)],
    ) -> Result<Vec<Value>, String> {
        let (written, heads) = self
            .store
            .space_write(changes)
            .await
            .map_err(|error| error.to_string())?;
        // Tombstone purge cadence (upstream `tombstoned`).
        let mut tombstones: BTreeMap<String, i64> = BTreeMap::new();
        for row in &written {
            if row.value.is_none() {
                *tombstones.entry(row.space.clone()).or_default() += 1;
            }
        }
        for (space, count) in tombstones {
            let since = {
                let mut deletes = self.deletes.lock().unwrap_or_else(|p| p.into_inner());
                let next = deletes.get(&space).copied().unwrap_or(PURGE_INTERVAL - 1) + count;
                deletes.insert(space.clone(), next);
                next
            };
            if since >= PURGE_INTERVAL {
                let _ = self
                    .store
                    .space_purge(&space, stark_store::spaces::TOMBSTONE_LIMIT)
                    .await;
                self.deletes
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(space, 0);
            }
        }
        for row in &written {
            self.deliver(row);
        }
        let epoch = self.epoch();
        Ok(heads
            .into_iter()
            .map(|(space, revision)| {
                json!({
                    "space": space,
                    "revision": revision,
                    "cursor": format!("{epoch}.{revision}"),
                })
            })
            .collect())
    }

    fn deliver(&self, row: &WrittenChange) {
        let event = Self::change_event(row);
        let Ok(mut streams) = self.streams.lock() else {
            return;
        };
        for attached in streams.values_mut() {
            let Some(subscription) = attached.spaces.get_mut(&row.space) else {
                continue;
            };
            if let Some(pending) = &mut subscription.pending {
                pending.push(row.clone());
                continue;
            }
            if row.revision > subscription.covered {
                let _ = attached.tx.send(event.clone());
            }
        }
    }

    /// One sync page per space after its cursor, `BATCH_SIZE` rows
    /// in total across the batch (upstream `sync`).
    pub async fn sync(&self, requests: &[(String, Option<String>)]) -> Vec<Value> {
        let mut pages = Vec::new();
        let mut budget = BATCH_SIZE;
        for (space, cursor) in requests {
            if budget == 0 {
                break;
            }
            let page = self.page(space, cursor.as_deref(), budget).await;
            let used = page
                .get("entries")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0)
                + page
                    .get("deleted")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
            budget = budget.saturating_sub(used);
            pages.push(page);
        }
        pages
    }

    async fn page(&self, space: &str, cursor: Option<&str>, limit: usize) -> Value {
        let epoch = self.epoch();
        let position = cursor.and_then(|c| parse_cursor(&epoch, c));
        let from = match &position {
            Some((since, None)) => SpaceFrom::Delta {
                since: *since,
                snapshot: true,
            },
            Some((since, Some(head))) => {
                if *since > *head {
                    SpaceFrom::Snapshot {
                        since: 0,
                        until: None,
                    }
                } else {
                    SpaceFrom::Snapshot {
                        since: *since,
                        until: Some(*head),
                    }
                }
            }
            None => SpaceFrom::Snapshot {
                since: 0,
                until: None,
            },
        };
        let (head, continued, rows) = self
            .store
            .space_read(space, &from, limit + 1)
            .await
            .unwrap_or_default();
        let more = rows.len() > limit;
        let kept: Vec<SpaceRow> = rows.into_iter().take(limit).collect();
        let entries: Vec<Value> = kept
            .iter()
            .filter_map(|row| {
                row.value
                    .as_ref()
                    .map(|value| json!({"key": row.key, "value": value}))
            })
            .collect();
        if continued && matches!(from, SpaceFrom::Delta { .. }) {
            let since = match &from {
                SpaceFrom::Delta { since, .. } => *since,
                SpaceFrom::Snapshot { since, .. } => *since,
            };
            let revision = kept.last().map(|row| row.revision).unwrap_or(since);
            let deleted: Vec<Value> = kept
                .iter()
                .filter(|row| row.value.is_none())
                .map(|row| json!(row.key))
                .collect();
            return json!({
                "type": "delta",
                "space": space,
                "epoch": epoch,
                "revision": revision,
                "entries": entries,
                "deleted": deleted,
                "cursor": format!("{epoch}.{revision}"),
                "next": more.then(|| format!("{epoch}.{revision}")),
            });
        }
        let since = if continued {
            match &from {
                SpaceFrom::Snapshot { since, .. } => *since,
                SpaceFrom::Delta { since, .. } => *since,
            }
        } else {
            0
        };
        let until = if continued && matches!(from, SpaceFrom::Snapshot { .. }) {
            match &from {
                SpaceFrom::Snapshot { until, .. } => until.unwrap_or(head),
                _ => head,
            }
        } else {
            head
        };
        let revision = if more {
            kept.last().map(|row| row.revision).unwrap_or(since)
        } else {
            until
        };
        let next = if more {
            Some(format!("{epoch}.{revision}.{until}"))
        } else if head > until {
            Some(format!("{epoch}.{until}"))
        } else {
            None
        };
        json!({
            "type": "snapshot",
            "space": space,
            "epoch": epoch,
            "revision": revision,
            "entries": entries,
            "cursor": format!("{epoch}.{revision}"),
            "next": next,
        })
    }

    /// Subscribes a stream to spaces with catch-up from cursors
    /// (upstream `subscribe`): false when the stream is not attached.
    pub async fn subscribe(&self, stream_id: &str, requests: &[(String, String)]) -> bool {
        // Register subscriptions in pending mode first so live writes
        // during catch-up queue instead of leaking ahead.
        let tx = {
            let mut streams = match self.streams.lock() {
                Ok(streams) => streams,
                Err(_) => return false,
            };
            let Some(attached) = streams.get_mut(stream_id) else {
                return false;
            };
            let tx = attached.tx.clone();
            for (space, _) in requests {
                attached.spaces.insert(
                    space.clone(),
                    Subscription {
                        covered: 0,
                        pending: Some(Vec::new()),
                    },
                );
            }
            tx
        };
        let mut budget = BATCH_SIZE;
        for (space, cursor) in requests {
            let (covered, read_count, events) = self.catch_up(space, cursor, budget).await;
            budget = budget.saturating_sub(read_count);
            // Drain pending live changes collected during catch-up,
            // then flip to live mode.
            let pending: Vec<WrittenChange> = {
                let mut streams = match self.streams.lock() {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let Some(attached) = streams.get_mut(stream_id) else {
                    continue;
                };
                let Some(subscription) = attached.spaces.get_mut(space) else {
                    continue;
                };
                subscription.covered = covered;
                let drained = subscription.pending.take().unwrap_or_default();
                subscription.pending = None;
                drained
            };
            let mut all = events;
            all.extend(
                pending
                    .iter()
                    .filter(|row| row.revision > covered)
                    .map(Self::change_event),
            );
            for event in &all {
                let _ = tx.send(event.clone());
            }
        }
        true
    }

    async fn catch_up(
        &self,
        space: &str,
        cursor: &str,
        budget: usize,
    ) -> (i64, usize, Vec<ServerEvent>) {
        let epoch = self.epoch();
        let resync = |read: usize| {
            (
                0,
                read,
                vec![ServerEvent::new(
                    "experimental.space.resync",
                    json!({"space": space}),
                )],
            )
        };
        let Some((since, head)) = parse_cursor(&epoch, cursor) else {
            return resync(0);
        };
        if head.is_some() || budget == 0 {
            return resync(0);
        }
        let (_head, continued, rows) = match self
            .store
            .space_read(
                space,
                &SpaceFrom::Delta {
                    since,
                    snapshot: false,
                },
                budget + 1,
            )
            .await
        {
            Ok(result) => result,
            Err(_) => return resync(0),
        };
        if !continued || rows.len() > budget {
            return resync(rows.len());
        }
        let covered = rows.last().map(|row| row.revision).unwrap_or(since);
        let events = rows
            .iter()
            .map(|row| {
                Self::change_event(&WrittenChange {
                    space: space.to_string(),
                    key: row.key.clone(),
                    value: row.value.clone(),
                    revision: row.revision,
                })
            })
            .collect();
        (covered, rows.len(), events)
    }

    /// Stops sending spaces to a stream (upstream `unsubscribe`):
    /// false when the stream is not attached.
    pub fn unsubscribe(&self, stream_id: &str, spaces: &[String]) -> bool {
        let Ok(mut streams) = self.streams.lock() else {
            return false;
        };
        let Some(attached) = streams.get_mut(stream_id) else {
            return false;
        };
        for space in spaces {
            attached.spaces.remove(space);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn recv_event(rx: &mut broadcast::Receiver<ServerEvent>) -> ServerEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("space event within timeout")
            .expect("space broadcast open")
    }

    #[tokio::test]
    async fn write_sync_subscribe_and_reset_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let spaces = SpaceStore::new(store).await;
        let epoch = spaces.epoch();
        let (mut rx, _guard) = spaces.attach("chat-1");

        let heads = spaces
            .write(&[
                ("s".to_string(), "a".to_string(), Some("1".to_string())),
                ("s".to_string(), "b".to_string(), Some("2".to_string())),
            ])
            .await
            .unwrap();
        assert_eq!(heads[0]["revision"], 2);
        assert_eq!(heads[0]["cursor"], format!("{epoch}.2"));

        // Snapshot sync from scratch.
        let pages = spaces.sync(&[("s".to_string(), None)]).await;
        assert_eq!(pages[0]["type"], "snapshot");
        assert_eq!(pages[0]["entries"].as_array().unwrap().len(), 2);
        assert_eq!(pages[0]["cursor"], format!("{epoch}.2"));

        spaces
            .write(&[
                ("s".to_string(), "a".to_string(), Some("3".to_string())),
                ("s".to_string(), "b".to_string(), None),
            ])
            .await
            .unwrap();

        // Delta sync from cursor 2.
        let pages = spaces
            .sync(&[("s".to_string(), Some(format!("{epoch}.2")))])
            .await;
        assert_eq!(pages[0]["type"], "delta", "{pages:?}");
        assert_eq!(pages[0]["entries"][0]["value"], "3");
        assert_eq!(pages[0]["deleted"][0], "b");

        // Subscribe catch-up replays delta as events on the stream.
        assert!(
            spaces
                .subscribe("chat-1", &[("s".to_string(), format!("{epoch}.2"))])
                .await
        );
        let first = recv_event(&mut rx).await;
        assert_eq!(first.event, "experimental.space.updated");
        assert_eq!(first.data["value"], "3");
        let second = recv_event(&mut rx).await;
        assert_eq!(second.event, "experimental.space.deleted");
        assert_eq!(second.data["key"], "b");

        // Live write after catch-up arrives directly.
        spaces
            .write(&[("s".to_string(), "c".to_string(), Some("9".to_string()))])
            .await
            .unwrap();
        let live = recv_event(&mut rx).await;
        assert_eq!(live.event, "experimental.space.updated");
        assert_eq!(live.data["key"], "c");

        // Unsubscribe stops delivery.
        assert!(spaces.unsubscribe("chat-1", &["s".to_string()]));
        spaces
            .write(&[("s".to_string(), "d".to_string(), Some("4".to_string()))])
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "no event after unsubscribe"
        );

        // Unknown stream cannot subscribe.
        assert!(
            !spaces
                .subscribe("nope", &[("s".to_string(), format!("{epoch}.2"))])
                .await
        );

        // Reset epoch invalidates cursors; sync falls back to snapshot.
        spaces.reset_epoch().await.unwrap();
        let pages = spaces
            .sync(&[("s".to_string(), Some(format!("{epoch}.2")))])
            .await;
        assert_eq!(pages[0]["type"], "snapshot", "{pages:?}");
    }
}
