//! Global event feed — a port of upstream
//! `packages/server/src/event-feed.ts` + `handlers/event.ts`
//! (`GET /api/event`). (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/server/src/event-feed.ts):
//! upstream events carry `location`/`metadata` envelope fields from
//! the location-scoped bus; Stark events are chat-scoped (chat id in
//! `data`) over the shared `{id,created,type,data}` envelope of the
//! per-chat stream. Child-run events travel a separate channel in
//! Stark and are not relayed here. Space events ride the extension
//! path (bypass the `types` filter, like upstream).

use super::*;

use axum::extract::RawQuery;
use std::collections::HashSet;
use std::sync::Mutex;

pub const SUBSCRIBER_CAPACITY: usize = 4096;

struct Subscriber {
    tx: tokio::sync::mpsc::Sender<String>,
    types: Option<HashSet<String>>,
}

pub struct EventFeed {
    spaces: Arc<space_store::SpaceStore>,
    subscribers: Mutex<std::collections::HashMap<String, Subscriber>>,
}

impl EventFeed {
    pub fn new(spaces: Arc<space_store::SpaceStore>) -> Arc<Self> {
        Arc::new(Self {
            spaces,
            subscribers: Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// Opens a subscription: returns its random stream id (the
    /// `server.connected` stream address) and the encoded-frame
    /// queue. Registers the id with SpaceStore so
    /// `experimental.space.subscribe` finds it (extension path).
    pub fn subscribe(
        self: &Arc<Self>,
        types: Option<HashSet<String>>,
    ) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let id = Uuid::new_v4().to_string();
        let (tx, rx) = tokio::sync::mpsc::channel(SUBSCRIBER_CAPACITY);
        self.subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.clone(), Subscriber { tx, types });
        // Extension: space events for this stream, bypassing types.
        let (space_rx, guard) = self.spaces.attach(&id);
        let feed = self.clone();
        let stream_id = id.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let mut space_rx = space_rx;
            loop {
                match space_rx.recv().await {
                    Ok(event) => {
                        if !feed.send_to(&stream_id, &event) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        (id, rx)
    }

    fn encode(event: &ServerEvent) -> String {
        opencode_event_value(event.clone()).to_string()
    }

    /// Bus path: respects each subscriber's `types` filter; a full
    /// queue overflows that subscriber (upstream
    /// `SubscriberOverflowError` fails its stream).
    pub fn publish(&self, event: &ServerEvent) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|p| p.into_inner());
        if subs.is_empty() {
            return;
        }
        let encoded = Self::encode(event);
        let overflowed: Vec<String> = subs
            .iter()
            .filter(|(_, sub)| {
                sub.types
                    .as_ref()
                    .is_none_or(|types| types.contains(&event.event))
            })
            .filter_map(|(id, sub)| sub.tx.try_send(encoded.clone()).err().map(|_| id.clone()))
            .collect();
        for id in overflowed {
            subs.remove(&id);
        }
    }

    /// Extension path (space events): reaches the stream whatever
    /// its `types`. Returns false when the stream is gone/overflowed.
    pub fn send_to(&self, stream_id: &str, event: &ServerEvent) -> bool {
        let encoded = Self::encode(event);
        let mut subs = self.subscribers.lock().unwrap_or_else(|p| p.into_inner());
        match subs.get(stream_id) {
            Some(sub) => match sub.tx.try_send(encoded) {
                Ok(()) => true,
                Err(_) => {
                    subs.remove(stream_id);
                    false
                }
            },
            None => false,
        }
    }

    pub fn unsubscribe(&self, stream_id: &str) {
        self.subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(stream_id);
    }

    #[cfg(test)]
    pub fn subscriber_count(&self) -> usize {
        self.subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}

/// `GET /api/event` (upstream `event.subscribe`): global SSE feed.
/// `types` may repeat (`?types=a&types=b`); only listed types plus
/// the initial `server.connected` are sent. Heartbeat comments keep
/// the stream alive (15s merged in upstream; Stark's SSE keep-alive
/// uses the same cadence as the per-chat stream).
pub(crate) async fn event_subscribe_handler(
    State(state): State<ServerState>,
    RawQuery(raw): RawQuery,
) -> Response {
    let mut types: HashSet<String> = HashSet::new();
    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            if key == "types" && !value.is_empty() {
                types.insert(value.into_owned());
            }
        }
    }
    let filter = (!types.is_empty()).then_some(types);
    let (stream_id, mut rx) = state.event_feed.subscribe(filter);
    let connected = opencode_frame_value(json!({
        "id": Uuid::new_v4().to_string(),
        "type": "server.connected",
        "data": {"stream": stream_id},
    }));
    let feed = state.event_feed.clone();
    let cleanup_id = stream_id.clone();
    let (tx, out_rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
    tokio::spawn(async move {
        let _ = tx.send(Ok(connected)).await;
        while let Some(frame) = rx.recv().await {
            if tx.send(Ok(Event::default().data(frame))).await.is_err() {
                break;
            }
        }
        feed.unsubscribe(&cleanup_id);
    });
    let stream: SseStream = Box::pin(tokio_stream::wrappers::ReceiverStream::new(out_rx));
    opencode_sse_response(stream)
}

fn opencode_frame_value(value: Value) -> Event {
    Event::default().data(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn feed_filters_types_and_overflows() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let spaces = space_store::SpaceStore::new(store).await;
        let feed = EventFeed::new(spaces.clone());
        let (_id, mut rx) = feed.subscribe(Some(HashSet::from(["wanted".to_string()])));
        feed.publish(&ServerEvent::new("other", json!({})));
        feed.publish(&ServerEvent::new("wanted", json!({"n": 1})));
        let frame = rx.recv().await.expect("wanted frame");
        assert!(frame.contains("\"type\":\"wanted\""), "{frame}");
        assert!(rx.try_recv().is_err());
        // Space extension bypasses the filter for its own stream.
        let (space_id, mut space_rx) = feed.subscribe(Some(HashSet::from(["wanted".to_string()])));
        assert!(feed.send_to(
            &space_id,
            &ServerEvent::new("experimental.space.updated", json!({}))
        ));
        let frame = space_rx.recv().await.expect("space frame");
        assert!(frame.contains("experimental.space.updated"), "{frame}");
        assert_eq!(feed.subscriber_count(), 2);
        feed.unsubscribe(&space_id);
        assert_eq!(feed.subscriber_count(), 1);
    }
}
