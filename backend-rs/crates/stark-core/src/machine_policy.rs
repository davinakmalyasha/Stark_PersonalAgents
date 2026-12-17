//! Machine transfer policy — ports upstream
//! `packages/core/src/machine/machines.ts` `relayPolicy`,
//! `configureRelays`, `transferPolicy` and the home-global relay
//! semaphores.
//!
//! Direct Iroh and WebSocket links stay unthrottled at 4 MiB chunks.
//! Default n0 public relays use 64 KiB chunks and 1 home-global bulk
//! permit per direction; custom Iroh relays use 256 KiB chunks and 4
//! permits per direction. Relayed status is read from the live
//! connection description on every call so failover takes effect mid
//! transfer.

use std::future::Future;
use std::sync::{Arc, OnceLock, RwLock};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayMode {
    Public,
    Custom,
}

static RELAY_MODE: OnceLock<RwLock<RelayMode>> = OnceLock::new();

fn mode_lock() -> &'static RwLock<RelayMode> {
    RELAY_MODE.get_or_init(|| RwLock::new(RelayMode::Public))
}

/// Upstream `machines.configureRelays`: called when the home's Iroh
/// listener binds (custom relays only when production relays are a
/// non-empty configured list).
pub fn configure_relays(mode: RelayMode) {
    *mode_lock().write().unwrap_or_else(|p| p.into_inner()) = mode;
}

pub fn relay_mode() -> RelayMode {
    *mode_lock().read().unwrap_or_else(|p| p.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayPolicy {
    pub chunk_bytes: usize,
    pub permits: Option<usize>,
}

/// Upstream `relayPolicy`.
pub fn relay_policy(relayed: bool, mode: RelayMode) -> RelayPolicy {
    if !relayed {
        return RelayPolicy {
            chunk_bytes: 4 * 1024 * 1024,
            permits: None,
        };
    }
    match mode {
        RelayMode::Custom => RelayPolicy {
            chunk_bytes: 256 * 1024,
            permits: Some(4),
        },
        RelayMode::Public => RelayPolicy {
            chunk_bytes: 64 * 1024,
            permits: Some(1),
        },
    }
}

struct Gates {
    public_read: Arc<Semaphore>,
    custom_read: Arc<Semaphore>,
    public_write: Arc<Semaphore>,
    custom_write: Arc<Semaphore>,
}

fn gates() -> &'static Gates {
    static GATES: OnceLock<Gates> = OnceLock::new();
    GATES.get_or_init(|| Gates {
        public_read: Arc::new(Semaphore::new(1)),
        custom_read: Arc::new(Semaphore::new(4)),
        public_write: Arc::new(Semaphore::new(1)),
        custom_write: Arc::new(Semaphore::new(4)),
    })
}

/// Whether `machine` currently has a live link whose Iroh route is
/// relayed (upstream `isRelayed`).
pub fn is_relayed(machine: &str) -> bool {
    let Some(connection) = crate::machine_link::live_connection(machine) else {
        return false;
    };
    let Some(describe) = &connection.describe else {
        return false;
    };
    let description = describe();
    description.get("type").and_then(serde_json::Value::as_str) == Some("iroh")
        && description
            .get("route")
            .and_then(|route| route.get("path"))
            .and_then(serde_json::Value::as_str)
            == Some("relayed")
}

fn semaphore_for(machine: Option<&str>, write: bool) -> Option<Arc<Semaphore>> {
    let machine = machine?;
    if !is_relayed(machine) {
        return None;
    }
    let gates = gates();
    Some(match (write, relay_mode()) {
        (false, RelayMode::Public) => gates.public_read.clone(),
        (false, RelayMode::Custom) => gates.custom_read.clone(),
        (true, RelayMode::Public) => gates.public_write.clone(),
        (true, RelayMode::Custom) => gates.custom_write.clone(),
    })
}

/// A live transfer policy handle (upstream `transferPolicy`): methods
/// re-evaluate relayed status and relay mode on every call.
#[derive(Clone, Debug)]
pub struct TransferPolicy {
    source: Option<String>,
    target: Option<String>,
}

impl TransferPolicy {
    pub fn new(source: Option<&str>, target: Option<&str>) -> Self {
        Self {
            source: source.map(str::to_string),
            target: target.map(str::to_string),
        }
    }

    pub fn relayed(&self) -> bool {
        self.source.as_deref().is_some_and(is_relayed)
            || self.target.as_deref().is_some_and(is_relayed)
    }

    pub fn chunk_bytes(&self) -> usize {
        relay_policy(self.relayed(), relay_mode()).chunk_bytes
    }

    pub async fn acquire_read(&self) -> Option<OwnedSemaphorePermit> {
        let semaphore = semaphore_for(self.source.as_deref(), false)?;
        semaphore.acquire_owned().await.ok()
    }

    pub async fn acquire_write(&self) -> Option<OwnedSemaphorePermit> {
        let semaphore = semaphore_for(self.target.as_deref(), true)?;
        semaphore.acquire_owned().await.ok()
    }

    pub async fn gate_read<F: Future>(&self, fut: F) -> F::Output {
        run_gated(self.acquire_read().await, fut).await
    }

    pub async fn gate_write<F: Future>(&self, fut: F) -> F::Output {
        run_gated(self.acquire_write().await, fut).await
    }
}

async fn run_gated<F: Future>(permit: Option<OwnedSemaphorePermit>, fut: F) -> F::Output {
    let gated = permit.is_some();
    let out = fut.await;
    drop(permit);
    if gated {
        tokio::task::yield_now().await;
    }
    out
}

#[cfg(test)]
pub(crate) fn test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[test]
    fn relay_policy_matches_upstream_limits() {
        assert_eq!(
            relay_policy(false, RelayMode::Public),
            RelayPolicy {
                chunk_bytes: 4 * 1024 * 1024,
                permits: None
            }
        );
        assert_eq!(
            relay_policy(false, RelayMode::Custom),
            RelayPolicy {
                chunk_bytes: 4 * 1024 * 1024,
                permits: None
            }
        );
        assert_eq!(
            relay_policy(true, RelayMode::Public),
            RelayPolicy {
                chunk_bytes: 64 * 1024,
                permits: Some(1)
            }
        );
        assert_eq!(
            relay_policy(true, RelayMode::Custom),
            RelayPolicy {
                chunk_bytes: 256 * 1024,
                permits: Some(4)
            }
        );
    }

    #[tokio::test]
    async fn transfer_policy_gates_and_re_evaluates_failover() {
        let _guard = test_lock().lock().await;
        let relayed = Arc::new(AtomicBool::new(true));
        let relayed_flag = relayed.clone();
        let (outbox, _rx) = tokio::sync::mpsc::unbounded_channel();
        let abort = tokio::spawn(async {}).abort_handle();
        let describe: crate::machine_link::ConnectionDescribe = Arc::new(move || -> Value {
            if relayed_flag.load(Ordering::SeqCst) {
                json!({"type": "iroh", "route": {"path": "relayed", "rtt": 180}})
            } else {
                json!({"type": "iroh", "route": {"path": "direct", "rtt": 12}})
            }
        });
        let connection = Arc::new(crate::machine_link::MachineConnection {
            id: crate::machine_link::next_connection_id(),
            machine: "policy-gpu".to_string(),
            hello: json!({
                "type": "hello", "protocol": 3, "os": "linux", "arch": "x64",
                "home": "/home/worker", "instance": "i", "processes": [],
            }),
            key_b64: "cG9saWN5".to_string(),
            outbox,
            abort,
            mux: None,
            links: Default::default(),
            describe: Some(describe),
        });
        crate::machine_link::register_connection(connection);

        configure_relays(RelayMode::Public);
        let from_relayed = TransferPolicy::new(Some("policy-gpu"), None);
        let to_relayed = TransferPolicy::new(None, Some("policy-gpu"));
        let direct_only = TransferPolicy::new(None, None);
        assert_eq!(from_relayed.chunk_bytes(), 64 * 1024);
        assert_eq!(to_relayed.chunk_bytes(), 64 * 1024);
        assert_eq!(direct_only.chunk_bytes(), 4 * 1024 * 1024);

        // One public-relay write permit blocks a second write; reads use
        // a separate gate and a relayed source writing locally is not
        // gated by the write semaphore.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let first_policy = to_relayed.clone();
        let first = tokio::spawn(async move {
            first_policy
                .gate_write(async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                })
                .await;
        });
        entered_rx.await.unwrap();
        let second_ran = Arc::new(AtomicBool::new(false));
        let second_flag = second_ran.clone();
        let second_policy = to_relayed.clone();
        let second = tokio::spawn(async move {
            second_policy
                .gate_write(async move {
                    second_flag.store(true, Ordering::SeqCst);
                })
                .await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !second_ran.load(Ordering::SeqCst),
            "second relayed write must wait for the public permit"
        );
        let mut local_ran = false;
        from_relayed
            .gate_write(async {
                local_ran = true;
            })
            .await;
        assert!(local_ran, "relayed source writing locally is ungated");

        let (read_tx, read_rx) = tokio::sync::oneshot::channel();
        let (read_release_tx, read_release_rx) = tokio::sync::oneshot::channel();
        let first_read_policy = from_relayed.clone();
        let first_read = tokio::spawn(async move {
            first_read_policy
                .gate_read(async move {
                    let _ = read_tx.send(());
                    let _ = read_release_rx.await;
                })
                .await;
        });
        read_rx.await.unwrap();
        let second_read_ran = Arc::new(AtomicBool::new(false));
        let second_read_flag = second_read_ran.clone();
        let second_read_policy = from_relayed.clone();
        let second_read = tokio::spawn(async move {
            second_read_policy
                .gate_read(async move {
                    second_read_flag.store(true, Ordering::SeqCst);
                })
                .await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !second_read_ran.load(Ordering::SeqCst),
            "second relayed read must wait for the public read permit"
        );

        // Failover to direct unthrottles the same handle immediately.
        relayed.store(false, Ordering::SeqCst);
        assert_eq!(to_relayed.chunk_bytes(), 4 * 1024 * 1024);
        let mut direct_read_ran = false;
        from_relayed
            .gate_read(async {
                direct_read_ran = true;
            })
            .await;
        assert!(direct_read_ran);
        let _ = read_release_tx.send(());
        first_read.await.unwrap();
        second_read.await.unwrap();
        assert!(second_read_ran.load(Ordering::SeqCst));

        let _ = release_tx.send(());
        first.await.unwrap();
        second.await.unwrap();
        assert!(second_ran.load(Ordering::SeqCst));

        // Custom relays raise chunk size and allow four concurrent writes.
        configure_relays(RelayMode::Custom);
        relayed.store(true, Ordering::SeqCst);
        assert_eq!(from_relayed.chunk_bytes(), 256 * 1024);
        assert_eq!(to_relayed.chunk_bytes(), 256 * 1024);
        // Four permits are available: acquire them all, then a fifth
        // write waits until one is released.
        let mut permits = Vec::new();
        for _ in 0..4 {
            permits.push(
                to_relayed
                    .acquire_write()
                    .await
                    .expect("custom relay write permit"),
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), to_relayed.acquire_write())
                .await
                .is_err(),
            "fifth custom relay write must wait for a permit"
        );
        let fifth_ran = Arc::new(AtomicBool::new(false));
        let fifth_flag = fifth_ran.clone();
        let fifth_policy = to_relayed.clone();
        let fifth = tokio::spawn(async move {
            fifth_policy
                .gate_write(async move {
                    fifth_flag.store(true, Ordering::SeqCst);
                })
                .await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!fifth_ran.load(Ordering::SeqCst));
        drop(permits.pop());
        fifth.await.unwrap();
        assert!(fifth_ran.load(Ordering::SeqCst));
        drop(permits);

        configure_relays(RelayMode::Public);
        crate::machine_link::unregister_connection("policy-gpu", "cG9saWN5");
    }
}
