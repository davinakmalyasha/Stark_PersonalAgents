//! Machine peer links — port of upstream
//! `packages/core/src/machine/machines.ts` (link/copy/forward/
//! unforward + ended-link bookkeeping) and the peer-request surface
//! of `driver.ts` (MIT, OpenCode authors).
//!
//! Peer links are created on demand between two paired machines:
//! the home tells one worker to accept (`peer-accept`) and the other
//! to connect (`peer-connect`) with the same link id and each
//! other's key. File transfers (`peer-receive`/`peer-send`) and port
//! forwards (`peer-allow`/`peer-forward`) are granted per token on
//! that link and revoked with `peer-revoke`.
//!
//! DIVERGES FROM vendor/opencode:
//! - Peer links still ride the existing worker link transport (the
//!   home brokers peer-accept/connect grants); the home's native
//!   Iroh home-to-worker reach lives in `stark-server/src/machine_iroh.rs`.
//! - State is process-global, like the existing connection registry.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use stark_store::ChatStore;

use crate::machine_driver::PeerRpcError;

/// How long a close/revoke waits for a worker to answer before
/// giving up (upstream `PEER_CLOSE_WAIT`).
const PEER_CLOSE_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    NotFound {
        machine: String,
    },
    PeerFailed {
        machine: String,
        reason: String,
    },
    NotSent {
        machine: String,
        refused: Option<Value>,
    },
    Unknown {
        machine: String,
    },
}

impl PeerError {
    pub fn message(&self) -> String {
        match self {
            PeerError::NotFound { machine } => format!("No machine named \"{machine}\"."),
            PeerError::PeerFailed { machine, reason } => format!("{machine}: {reason}"),
            PeerError::NotSent { machine, refused } => {
                let base = format!("{machine} is offline, command not sent");
                match refused {
                    Some(reason) => format!("{base}: {}", describe_refusal(reason)),
                    None => base,
                }
            }
            PeerError::Unknown { machine } => {
                format!("Lost connection to {machine}. The command may or may not have started.")
            }
        }
    }
}

impl std::fmt::Display for PeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for PeerError {}

fn describe_refusal(refusal: &Value) -> String {
    match refusal.get("type").and_then(Value::as_str) {
        Some("protocol-mismatch") => {
            let worker = refusal.get("worker").and_then(Value::as_i64).unwrap_or(0);
            let server = refusal.get("server").and_then(Value::as_i64).unwrap_or(0);
            let hint = if worker < server {
                "update opencode-worker on that machine"
            } else {
                "update OpenCode on this server"
            };
            format!("worker speaks protocol {worker}, this server needs {server}; {hint}")
        }
        Some("protocol-error") => {
            "worker sent a first message this server can't read; update opencode-worker on that machine"
                .to_string()
        }
        _ => "the worker was refused".to_string(),
    }
}

#[derive(Clone, Debug)]
struct ForwardEntry {
    from: String,
    to: String,
    token: String,
}

#[derive(Clone, Debug)]
struct EndingLink {
    id: String,
    generation: u64,
    link: String,
}

struct PeerState {
    next_generation: u64,
    generations: HashMap<String, u64>,
    links: HashMap<String, String>,
    ended: HashMap<String, HashSet<String>>,
    forwards: HashMap<String, ForwardEntry>,
}

fn peer_state() -> &'static Mutex<PeerState> {
    static STATE: OnceLock<Mutex<PeerState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(PeerState {
            next_generation: 0,
            generations: HashMap::new(),
            links: HashMap::new(),
            ended: HashMap::new(),
            forwards: HashMap::new(),
        })
    })
}

fn pair_locks() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn lock_pair(pair: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = pair_locks().lock().unwrap_or_else(|p| p.into_inner());
        locks
            .entry(pair.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    lock.lock_owned().await
}

fn ensure_generation_locked(state: &mut PeerState, name: &str) -> u64 {
    if let Some(generation) = state.generations.get(name) {
        return *generation;
    }
    state.next_generation += 1;
    let generation = state.next_generation;
    state.generations.insert(name.to_string(), generation);
    generation
}

fn generation_matches(name: &str, generation: u64) -> bool {
    peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .generations
        .get(name)
        == Some(&generation)
}

fn generation_exists(name: &str) -> bool {
    peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .generations
        .contains_key(name)
}

/// Records that a machine row was created (or refreshed without
/// changing its pairing), keeping an existing instance identity.
pub fn note_machine_added(name: &str) {
    let mut state = peer_state().lock().unwrap_or_else(|p| p.into_inner());
    ensure_generation_locked(&mut state, name);
}

/// Records that a machine just connected: rows loaded from the store
/// before the server's process started get their instance identity
/// lazily here.
pub fn note_machine_connected(name: &str) {
    note_machine_added(name);
}

fn current_key(record: &stark_store::MachineRecord) -> Option<String> {
    record
        .paired_key
        .clone()
        .filter(|key| !key.is_empty())
        .or_else(|| record.paired_keys().into_iter().last())
}

fn forget_forwards_locked(state: &mut PeerState, machine: &str) {
    state
        .forwards
        .retain(|_, forward| forward.from != machine && forward.to != machine);
}

fn take_links_locked(state: &mut PeerState, id: &str) -> Vec<EndingLink> {
    let pairs: Vec<String> = state
        .links
        .keys()
        .filter(|pair| pair.split(' ').any(|end| end == id))
        .cloned()
        .collect();
    let mut ending = Vec::new();
    for pair in pairs {
        let Some(link) = state.links.remove(&pair) else {
            continue;
        };
        for end in pair.split(' ') {
            if end == id {
                continue;
            }
            if let Some(generation) = state.generations.get(end).copied() {
                ending.push(EndingLink {
                    id: end.to_string(),
                    generation,
                    link: link.clone(),
                });
            }
        }
    }
    ending
}

fn record_ended_links(ending: Vec<EndingLink>) -> Vec<EndingLink> {
    let mut state = peer_state().lock().unwrap_or_else(|p| p.into_inner());
    let mut live = Vec::new();
    for item in ending {
        if state.generations.get(&item.id) == Some(&item.generation) {
            state
                .ended
                .entry(item.id.clone())
                .or_default()
                .insert(item.link.clone());
            live.push(item);
        }
    }
    live
}

/// Forgets a close this home was still waiting to deliver to
/// `machine`, once its worker reports the link over or answers the
/// close request.
pub fn forget_ended_link(machine: &str, link: &str) {
    let mut state = peer_state().lock().unwrap_or_else(|p| p.into_inner());
    let remove = if let Some(pending) = state.ended.get_mut(machine) {
        pending.remove(link);
        pending.is_empty()
    } else {
        false
    };
    if remove {
        state.ended.remove(machine);
    }
}

/// The links this home ended while `machine` was away, to be closed
/// on its next connection (upstream `ConnectOptions.closeLinks`).
pub fn pending_ended_links(machine: &str) -> Vec<String> {
    peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .ended
        .get(machine)
        .map(|links| links.iter().cloned().collect())
        .unwrap_or_default()
}

/// The links a worker's hello reports, minus the ones this home ended
/// and is about to close on it.
pub fn connection_links_from_hello(hello: &Value, ended: &[String]) -> HashSet<String> {
    let ended: HashSet<&str> = ended.iter().map(String::as_str).collect();
    hello
        .get("links")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|link| !ended.contains(link))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Replays `peer-close` for ended links on a newly served connection.
/// Any worker reply (including `ok: false`) is final and forgets the
/// queued close; a lost or absent connection keeps it for reconnect.
pub fn replay_ended_links(machine: &str, links: Vec<String>) {
    for link in links {
        let machine = machine.to_string();
        tokio::spawn(async move {
            match crate::machine_driver::peer_request(
                &machine,
                json!({"type": "peer-close", "link": &link}),
            )
            .await
            {
                Ok(_) | Err(PeerRpcError::Failed(_)) => forget_ended_link(&machine, &link),
                Err(PeerRpcError::NotSent) | Err(PeerRpcError::Unknown) => {}
            }
        });
    }
}

async fn end_links(ending: Vec<EndingLink>) {
    let live = record_ended_links(ending);
    let tasks = live.into_iter().map(|item| async move {
        let result = tokio::time::timeout(
            PEER_CLOSE_WAIT,
            crate::machine_driver::peer_request(
                &item.id,
                json!({"type": "peer-close", "link": item.link}),
            ),
        )
        .await;
        if matches!(result, Ok(Ok(_)) | Ok(Err(PeerRpcError::Failed(_)))) {
            forget_ended_link(&item.id, &item.link);
        }
    });
    futures_util::future::join_all(tasks).await;
}

/// Forget a removed machine: its instance ends, its forwards go, and
/// the workers that stay on its peer links are told those links are
/// over.
pub async fn machine_removed(name: &str) {
    let ending = {
        let mut state = peer_state().lock().unwrap_or_else(|p| p.into_inner());
        state.generations.remove(name);
        state.ended.remove(name);
        forget_forwards_locked(&mut state, name);
        take_links_locked(&mut state, name)
    };
    end_links(ending).await;
}

/// A machine was paired again with a different key: its forwards go
/// and the remaining peers close their links with it.
pub async fn key_replaced(name: &str) {
    let ending = {
        let mut state = peer_state().lock().unwrap_or_else(|p| p.into_inner());
        forget_forwards_locked(&mut state, name);
        take_links_locked(&mut state, name)
    };
    end_links(ending).await;
}

fn token() -> String {
    let mut bytes = [0u8; 32];
    use aes_gcm::aead::rand_core::RngCore as _;
    aes_gcm::aead::rand_core::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

struct Paired {
    name: String,
    generation: u64,
    key: String,
}

async fn paired(store: &ChatStore, name: &str) -> Result<Paired, PeerError> {
    let record = match store.machine_get(name).await {
        Ok(Some(record)) => record,
        _ => {
            return Err(PeerError::NotFound {
                machine: name.to_string(),
            });
        }
    };
    let Some(key) = current_key(&record) else {
        return Err(PeerError::PeerFailed {
            machine: name.to_string(),
            reason: "not paired".to_string(),
        });
    };
    let generation = {
        let mut state = peer_state().lock().unwrap_or_else(|p| p.into_inner());
        ensure_generation_locked(&mut state, name)
    };
    Ok(Paired {
        name: name.to_string(),
        generation,
        key,
    })
}

#[derive(Clone)]
struct SharedEnds {
    from_id: String,
    to_id: String,
    from_generation: u64,
    to_generation: u64,
    from_key: String,
    to_key: String,
}

#[derive(Clone)]
struct SharedLink {
    ends: SharedEnds,
    id: String,
}

async fn linked_unchanged(store: &ChatStore, shared: &SharedLink) -> bool {
    let from_record = store.machine_get(&shared.ends.from_id).await.ok().flatten();
    let to_record = store.machine_get(&shared.ends.to_id).await.ok().flatten();
    from_record
        .as_ref()
        .and_then(current_key)
        .is_some_and(|key| key == shared.ends.from_key)
        && to_record
            .as_ref()
            .and_then(current_key)
            .is_some_and(|key| key == shared.ends.to_key)
        && generation_matches(&shared.ends.from_id, shared.ends.from_generation)
        && generation_matches(&shared.ends.to_id, shared.ends.to_generation)
}

async fn link_changed(store: &ChatStore, shared: &SharedLink) -> PeerError {
    if !generation_exists(&shared.ends.from_id) {
        return PeerError::NotFound {
            machine: shared.ends.from_id.clone(),
        };
    }
    if !generation_exists(&shared.ends.to_id) {
        return PeerError::NotFound {
            machine: shared.ends.to_id.clone(),
        };
    }
    let from_key_now = store
        .machine_get(&shared.ends.from_id)
        .await
        .ok()
        .flatten()
        .and_then(|record| current_key(&record));
    let repaired = !generation_matches(&shared.ends.from_id, shared.ends.from_generation)
        || from_key_now.as_deref() != Some(shared.ends.from_key.as_str());
    PeerError::PeerFailed {
        machine: if repaired {
            shared.ends.from_id.clone()
        } else {
            shared.ends.to_id.clone()
        },
        reason: "the machine was paired again while linking".to_string(),
    }
}

async fn end_pair(ends: &SharedEnds, link: &str) {
    end_links(vec![
        EndingLink {
            id: ends.from_id.clone(),
            generation: ends.from_generation,
            link: link.to_string(),
        },
        EndingLink {
            id: ends.to_id.clone(),
            generation: ends.to_generation,
            link: link.to_string(),
        },
    ])
    .await;
}

async fn peer_rpc(store: &ChatStore, machine: &str, request: Value) -> Result<Value, PeerError> {
    match crate::machine_driver::peer_request(machine, request).await {
        Ok(reply) => Ok(reply),
        Err(PeerRpcError::Failed(reason)) => Err(PeerError::PeerFailed {
            machine: machine.to_string(),
            reason,
        }),
        Err(PeerRpcError::Unknown) => Err(PeerError::Unknown {
            machine: machine.to_string(),
        }),
        Err(PeerRpcError::NotSent) => {
            let refused = store
                .machine_get(machine)
                .await
                .ok()
                .flatten()
                .and_then(|record| {
                    record
                        .incompatible_json
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                });
            Err(PeerError::NotSent {
                machine: machine.to_string(),
                refused,
            })
        }
    }
}

async fn revoke(machine: &str, grant: &str) {
    let _ = tokio::time::timeout(
        PEER_CLOSE_WAIT,
        crate::machine_driver::peer_request(
            machine,
            json!({"type": "peer-revoke", "token": grant}),
        ),
    )
    .await;
}

fn connection_has_link(machine: &str, link: &str) -> bool {
    crate::machine_link::live_connection(machine)
        .is_some_and(|connection| connection.has_link(link))
}

async fn link(store: &ChatStore, from_id: &str, to_id: &str) -> Result<SharedLink, PeerError> {
    if from_id == to_id {
        return Err(PeerError::PeerFailed {
            machine: from_id.to_string(),
            reason: "both ends are on the same machine".to_string(),
        });
    }
    let from = paired(store, from_id).await?;
    let to = paired(store, to_id).await?;
    let pair = {
        let mut ends = [from_id, to_id];
        ends.sort_unstable();
        format!("{} {}", ends[0], ends[1])
    };
    let _guard = lock_pair(&pair).await;
    let ends = SharedEnds {
        from_id: from.name.clone(),
        to_id: to.name.clone(),
        from_generation: from.generation,
        to_generation: to.generation,
        from_key: from.key.clone(),
        to_key: to.key.clone(),
    };
    let current = peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .links
        .get(&pair)
        .cloned();
    if let Some(current) = current {
        if connection_has_link(&from.name, &current) && connection_has_link(&to.name, &current) {
            return Ok(SharedLink { ends, id: current });
        }
        end_pair(&ends, &current).await;
    }
    peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .links
        .remove(&pair);
    let next = uuid::Uuid::new_v4().to_string();
    let accept = peer_rpc(
        store,
        &to.name,
        json!({"type": "peer-accept", "link": next, "key": from.key}),
    );
    let connect = peer_rpc(
        store,
        &from.name,
        json!({"type": "peer-connect", "link": next, "key": to.key}),
    );
    let result = tokio::try_join!(accept, connect);
    if let Err(error) = result {
        end_pair(&ends, &next).await;
        return Err(error);
    }
    let shared = SharedLink {
        ends: ends.clone(),
        id: next.clone(),
    };
    if !linked_unchanged(store, &shared).await {
        end_pair(&ends, &next).await;
        return Err(link_changed(store, &shared).await);
    }
    peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .links
        .insert(pair, next);
    Ok(shared)
}

struct CopyGuard {
    to: String,
    token: String,
    armed: bool,
}

impl Drop for CopyGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let to = self.to.clone();
        let token = self.token.clone();
        tokio::spawn(async move {
            revoke(&to, &token).await;
        });
    }
}

/// Copies one file between two paired machines over a peer link
/// (upstream `Machines.copy`).
pub async fn copy(
    store: &ChatStore,
    from_machine: &str,
    from_path: &str,
    to_machine: &str,
    to_path: &str,
) -> Result<(), PeerError> {
    let shared = link(store, from_machine, to_machine).await?;
    let grant = token();
    let mut guard = CopyGuard {
        to: to_machine.to_string(),
        token: grant.clone(),
        armed: true,
    };
    let receive = peer_rpc(
        store,
        to_machine,
        json!({
            "type": "peer-receive",
            "link": shared.id,
            "token": grant,
            "path": to_path,
        }),
    );
    let send = peer_rpc(
        store,
        from_machine,
        json!({
            "type": "peer-send",
            "link": shared.id,
            "token": grant,
            "path": from_path,
        }),
    );
    match tokio::try_join!(receive, send) {
        Ok(_) => {
            guard.armed = false;
            Ok(())
        }
        Err(error) => {
            guard.armed = false;
            // A lost answer is no failure: the transfer goes on
            // between the workers, so only any other error revokes the
            // receive.
            if !matches!(error, PeerError::Unknown { .. }) {
                revoke(to_machine, &grant).await;
            }
            Err(error)
        }
    }
}

struct ForwardGuard {
    from: String,
    to: String,
    token: String,
    armed: bool,
}

impl Drop for ForwardGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let from = self.from.clone();
        let to = self.to.clone();
        let token = self.token.clone();
        tokio::spawn(async move {
            let _ = tokio::join!(revoke(&from, &token), revoke(&to, &token));
        });
    }
}

/// Maps a loopback port on `from` to a loopback port on `to` over a
/// peer link, returning the forward's id (upstream `Machines.forward`).
pub async fn forward(
    store: &ChatStore,
    from_machine: &str,
    from_port: u16,
    to_machine: &str,
    to_port: u16,
) -> Result<String, PeerError> {
    let shared = link(store, from_machine, to_machine).await?;
    let grant = token();
    let mut guard = ForwardGuard {
        from: from_machine.to_string(),
        to: to_machine.to_string(),
        token: grant.clone(),
        armed: true,
    };
    let step = async {
        peer_rpc(
            store,
            to_machine,
            json!({
                "type": "peer-allow",
                "link": shared.id,
                "token": grant,
                "port": to_port,
            }),
        )
        .await?;
        peer_rpc(
            store,
            from_machine,
            json!({
                "type": "peer-forward",
                "link": shared.id,
                "token": grant,
                "port": from_port,
            }),
        )
        .await?;
        Ok::<bool, PeerError>(linked_unchanged(store, &shared).await)
    };
    let still_mine = match step.await {
        Ok(still_mine) => still_mine,
        Err(error) => {
            guard.armed = false;
            // A listener may already be up on either worker when the
            // connection was lost, so both ends are revoked; any other
            // failure only revokes the far-side grant.
            if matches!(error, PeerError::Unknown { .. }) {
                let _ = tokio::join!(revoke(to_machine, &grant), revoke(from_machine, &grant));
            } else {
                revoke(to_machine, &grant).await;
            }
            return Err(error);
        }
    };
    if !still_mine {
        guard.armed = false;
        let _ = tokio::join!(revoke(to_machine, &grant), revoke(from_machine, &grant));
        end_pair(&shared.ends, &shared.id).await;
        return Err(link_changed(store, &shared).await);
    }
    guard.armed = false;
    let id = uuid::Uuid::new_v4().to_string();
    peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forwards
        .insert(
            id.clone(),
            ForwardEntry {
                from: from_machine.to_string(),
                to: to_machine.to_string(),
                token: grant,
            },
        );
    Ok(id)
}

/// Ends a forward. Returns false when there was no such forward.
pub async fn unforward(id: &str) -> bool {
    let forward = peer_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forwards
        .remove(id);
    let Some(forward) = forward else {
        return false;
    };
    let _ = tokio::join!(
        revoke(&forward.from, &forward.token),
        revoke(&forward.to, &forward.token)
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_link::{MachineConnection, register_connection, unregister_connection};
    use stark_store::MachineRecord;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    fn key_b64(byte: u8) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([byte; 32])
    }

    async fn pair_machine(store: &ChatStore, name: &str, key: &str) {
        store
            .machine_put(&MachineRecord {
                name: name.to_string(),
                reach_json: "[]".to_string(),
                join_token_hash: String::new(),
                join_expires_ms: 0,
                paired_key: Some(key.to_string()),
                paired_keys_json: json!([key]).to_string(),
                incompatible_json: None,
                invite_replace: false,
                has_key: false,
                created_at: 0,
                updated_at: 0,
            })
            .await
            .unwrap();
        note_machine_added(name);
    }

    type FileMap = Arc<Mutex<HashMap<String, Vec<u8>>>>;
    type FakeConnection = Arc<MachineConnection>;
    type ConnectionSlot = Arc<Mutex<Option<(FakeConnection, tokio::task::AbortHandle)>>>;

    struct FakePeers {
        waiting: HashMap<String, Box<dyn FnOnce() + Send>>,
        receives: HashMap<String, ReceiveGrant>,
        allows: HashMap<String, (String, u16)>,
        forwards: HashMap<String, (String, u16)>,
        files: HashMap<String, FileMap>,
    }

    impl FakePeers {
        fn new() -> Self {
            Self {
                waiting: HashMap::new(),
                receives: HashMap::new(),
                allows: HashMap::new(),
                forwards: HashMap::new(),
                files: HashMap::new(),
            }
        }
    }

    #[derive(Clone)]
    struct ReceiveGrant {
        machine: String,
        link: String,
        path: String,
        req: i64,
    }

    struct FakeWorker {
        machine: String,
        key: String,
        peers: Arc<Mutex<FakePeers>>,
        files: FileMap,
        up: Arc<Mutex<HashSet<String>>>,
        received: Arc<Mutex<Vec<Value>>>,
        held: Arc<Mutex<Vec<Value>>>,
        hold: Arc<Mutex<HashSet<String>>>,
        suppress_send_reply: Arc<AtomicBool>,
        instance: Arc<Mutex<String>>,
        connection: ConnectionSlot,
    }

    #[derive(Clone)]
    struct WorkerHandle {
        machine: String,
        peers: Arc<Mutex<FakePeers>>,
        files: FileMap,
        up: Arc<Mutex<HashSet<String>>>,
        received: Arc<Mutex<Vec<Value>>>,
        held: Arc<Mutex<Vec<Value>>>,
        hold: Arc<Mutex<HashSet<String>>>,
        suppress_send_reply: Arc<AtomicBool>,
    }

    impl FakeWorker {
        fn new(machine: &str, key: &str, peers: Arc<Mutex<FakePeers>>) -> Self {
            let files = Arc::new(Mutex::new(HashMap::new()));
            peers
                .lock()
                .unwrap()
                .files
                .insert(machine.to_string(), files.clone());
            Self {
                machine: machine.to_string(),
                key: key.to_string(),
                peers,
                files,
                up: Arc::new(Mutex::new(HashSet::new())),
                received: Arc::new(Mutex::new(Vec::new())),
                held: Arc::new(Mutex::new(Vec::new())),
                hold: Arc::new(Mutex::new(HashSet::new())),
                suppress_send_reply: Arc::new(AtomicBool::new(false)),
                instance: Arc::new(Mutex::new(uuid::Uuid::new_v4().to_string())),
                connection: Arc::new(Mutex::new(None)),
            }
        }

        fn hold_types(&self, types: &[&str]) {
            let mut hold = self.hold.lock().unwrap();
            for ty in types {
                hold.insert((*ty).to_string());
            }
        }

        fn answer_held(&self, ty: &str) {
            let request = {
                let mut held = self.held.lock().unwrap();
                let index = held
                    .iter()
                    .rposition(|message| message["type"].as_str() == Some(ty))
                    .expect("held request");
                held.remove(index)
            };
            let req = request["req"].as_i64().unwrap_or(0);
            crate::machine_driver::handle_worker_message(
                &self.machine,
                &json!({"type": "peer", "req": req, "ok": true}),
            );
        }

        fn handle_held_count(&self, ty: &str) -> usize {
            self.held
                .lock()
                .unwrap()
                .iter()
                .filter(|message| message["type"].as_str() == Some(ty))
                .count()
        }

        fn connect(&self) {
            let hello = {
                let up = self.up.lock().unwrap();
                let mut hello = json!({
                    "type": "hello",
                    "protocol": 3,
                    "os": "linux",
                    "arch": "x64",
                    "home": "/home/worker",
                    "instance": self.instance.lock().unwrap().clone(),
                    "processes": [],
                });
                if !up.is_empty() {
                    let links: Vec<String> = up.iter().cloned().collect();
                    hello["links"] = json!(links);
                }
                hello
            };
            note_machine_connected(&self.machine);
            let ended = pending_ended_links(&self.machine);
            let links = connection_links_from_hello(&hello, &ended);
            let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
            let worker = self.handle();
            let task = tokio::spawn(async move {
                while let Some(message) = rx.recv().await {
                    worker.handle_message(&message);
                }
            });
            let abort = task.abort_handle();
            let connection = Arc::new(MachineConnection {
                id: crate::machine_link::next_connection_id(),
                machine: self.machine.clone(),
                hello: hello.clone(),
                key_b64: self.key.clone(),
                outbox: tx,
                abort: abort.clone(),
                mux: None,
                links: Mutex::new(links),
                describe: None,
            });
            register_connection(connection.clone());
            let _ = crate::machine_driver::on_hello(&self.machine, &hello, None);
            *self.connection.lock().unwrap() = Some((connection, abort));
            replay_ended_links(&self.machine, ended);
        }

        fn cut(&self) {
            if let Some((connection, abort)) = self.connection.lock().unwrap().take() {
                unregister_connection(&self.machine, &connection.key_b64);
                crate::machine_driver::on_disconnect(&self.machine);
                abort.abort();
            }
        }

        fn restart(&self) {
            self.cut();
            self.up.lock().unwrap().clear();
            *self.instance.lock().unwrap() = uuid::Uuid::new_v4().to_string();
            self.connect();
        }

        fn received_of(&self, ty: &str) -> Vec<Value> {
            self.received
                .lock()
                .unwrap()
                .iter()
                .filter(|message| message["type"].as_str() == Some(ty))
                .cloned()
                .collect()
        }

        fn handle(&self) -> WorkerHandle {
            WorkerHandle {
                machine: self.machine.clone(),
                peers: self.peers.clone(),
                files: self.files.clone(),
                up: self.up.clone(),
                received: self.received.clone(),
                held: self.held.clone(),
                hold: self.hold.clone(),
                suppress_send_reply: self.suppress_send_reply.clone(),
            }
        }
    }

    impl WorkerHandle {
        fn reply(&self, req: i64, ok: bool, message: &str) {
            let mut reply = json!({"type": "peer", "req": req, "ok": ok});
            if !ok {
                reply["message"] = json!(message);
            }
            crate::machine_driver::handle_worker_message(&self.machine, &reply);
        }

        fn handle_message(&self, message: &Value) {
            self.received.lock().unwrap().push(message.clone());
            let kind = message["type"].as_str().unwrap_or("");
            if !kind.starts_with("peer-") {
                return;
            }
            if self.hold.lock().unwrap().contains(kind) {
                self.held.lock().unwrap().push(message.clone());
                return;
            }
            let req = message["req"].as_i64().unwrap_or(0);
            match kind {
                "peer-accept" | "peer-connect" => {
                    let link = message["link"].as_str().unwrap_or("").to_string();
                    self.up.lock().unwrap().insert(link.clone());
                    let other = self.peers.lock().unwrap().waiting.remove(&link);
                    match other {
                        Some(other) => {
                            other();
                            self.reply(req, true, "");
                        }
                        None => {
                            let machine = self.machine.clone();
                            self.peers.lock().unwrap().waiting.insert(
                                link,
                                Box::new(move || {
                                    crate::machine_driver::handle_worker_message(
                                        &machine,
                                        &json!({"type": "peer", "req": req, "ok": true}),
                                    );
                                }),
                            );
                        }
                    }
                }
                "peer-receive" => {
                    let token = message["token"].as_str().unwrap_or("").to_string();
                    self.peers.lock().unwrap().receives.insert(
                        token,
                        ReceiveGrant {
                            machine: self.machine.clone(),
                            link: message["link"].as_str().unwrap_or("").to_string(),
                            path: message["path"].as_str().unwrap_or("").to_string(),
                            req,
                        },
                    );
                }
                "peer-send" => {
                    let token = message["token"].as_str().unwrap_or("").to_string();
                    let link = message["link"].as_str().unwrap_or("").to_string();
                    let path = message["path"].as_str().unwrap_or("").to_string();
                    let grant = self
                        .peers
                        .lock()
                        .unwrap()
                        .receives
                        .get(&token)
                        .cloned()
                        .filter(|grant| grant.link == link);
                    let Some(grant) = grant else {
                        self.reply(req, false, "unknown token");
                        return;
                    };
                    self.peers.lock().unwrap().receives.remove(&token);
                    let source = self.files.lock().unwrap().get(&path).cloned();
                    let Some(bytes) = source else {
                        let error = format!("File not found: {path}");
                        crate::machine_driver::handle_worker_message(
                            &grant.machine,
                            &json!({"type": "peer", "req": grant.req, "ok": false, "message": error}),
                        );
                        self.reply(req, false, &error);
                        return;
                    };
                    let receiver_files = self
                        .peers
                        .lock()
                        .unwrap()
                        .files
                        .get(&grant.machine)
                        .cloned();
                    let Some(receiver_files) = receiver_files else {
                        self.reply(req, false, "receiver unavailable");
                        return;
                    };
                    receiver_files
                        .lock()
                        .unwrap()
                        .insert(grant.path.clone(), bytes);
                    crate::machine_driver::handle_worker_message(
                        &grant.machine,
                        &json!({"type": "peer", "req": grant.req, "ok": true}),
                    );
                    if !self.suppress_send_reply.load(Ordering::SeqCst) {
                        self.reply(req, true, "");
                    }
                }
                "peer-allow" => {
                    let token = message["token"].as_str().unwrap_or("").to_string();
                    self.peers.lock().unwrap().allows.insert(
                        token,
                        (
                            message["link"].as_str().unwrap_or("").to_string(),
                            message["port"].as_u64().unwrap_or(0) as u16,
                        ),
                    );
                    self.reply(req, true, "");
                }
                "peer-forward" => {
                    let token = message["token"].as_str().unwrap_or("").to_string();
                    self.peers.lock().unwrap().forwards.insert(
                        token,
                        (
                            message["link"].as_str().unwrap_or("").to_string(),
                            message["port"].as_u64().unwrap_or(0) as u16,
                        ),
                    );
                    self.reply(req, true, "");
                }
                "peer-revoke" => {
                    let token = message["token"].as_str().unwrap_or("").to_string();
                    let grant = self.peers.lock().unwrap().receives.remove(&token);
                    if let Some(grant) = grant {
                        crate::machine_driver::handle_worker_message(
                            &grant.machine,
                            &json!({"type": "peer", "req": grant.req, "ok": false, "message": "revoked"}),
                        );
                    }
                    {
                        let mut peers = self.peers.lock().unwrap();
                        peers.allows.remove(&token);
                        peers.forwards.remove(&token);
                    }
                    self.reply(req, true, "");
                }
                "peer-close" => {
                    let link = message["link"].as_str().unwrap_or("").to_string();
                    self.up.lock().unwrap().remove(&link);
                    self.reply(req, true, "");
                    crate::machine_driver::handle_worker_message(
                        &self.machine,
                        &json!({"type": "peer-closed", "link": link}),
                    );
                }
                _ => {}
            }
        }
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        for _ in 0..2000 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(condition());
    }

    async fn setup_workers(
        store: &ChatStore,
        peers: &Arc<Mutex<FakePeers>>,
        gpu: &str,
        pro: &str,
    ) -> (FakeWorker, FakeWorker) {
        let gpu_key = key_b64(1);
        let pro_key = key_b64(2);
        pair_machine(store, gpu, &gpu_key).await;
        pair_machine(store, pro, &pro_key).await;
        let gpu_worker = FakeWorker::new(gpu, &gpu_key, peers.clone());
        let pro_worker = FakeWorker::new(pro, &pro_key, peers.clone());
        gpu_worker.connect();
        pro_worker.connect();
        (gpu_worker, pro_worker)
    }

    #[tokio::test]
    async fn links_two_machines_once_keeps_link_and_closes_on_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p1", "pro-p1").await;
        gpu.files
            .lock()
            .unwrap()
            .insert("/a".to_string(), b"one".to_vec());

        copy(&store, "gpu-p1", "/a", "pro-p1", "/b").await.unwrap();
        copy(&store, "gpu-p1", "/a", "pro-p1", "/c").await.unwrap();
        assert_eq!(
            pro.files.lock().unwrap().get("/c").cloned().unwrap(),
            b"one"
        );
        let connects = gpu.received_of("peer-connect");
        let accepts = pro.received_of("peer-accept");
        assert_eq!(connects.len(), 1);
        assert_eq!(accepts.len(), 1);
        assert_eq!(connects[0]["key"], json!(key_b64(2)));
        assert_eq!(accepts[0]["key"], json!(key_b64(1)));
        assert_eq!(connects[0]["link"], accepts[0]["link"]);

        pro.cut();
        pro.connect();
        copy(&store, "gpu-p1", "/a", "pro-p1", "/d").await.unwrap();
        assert_eq!(gpu.received_of("peer-connect").len(), 1);
        assert_eq!(
            pro.files.lock().unwrap().get("/d").cloned().unwrap(),
            b"one"
        );

        pro.restart();
        copy(&store, "gpu-p1", "/a", "pro-p1", "/e").await.unwrap();
        let connects = gpu.received_of("peer-connect");
        assert_eq!(connects.len(), 2);
        let link = connects[1]["link"].as_str().unwrap().to_string();
        assert_eq!(
            pro.files.lock().unwrap().get("/e").cloned().unwrap(),
            b"one"
        );

        machine_removed("gpu-p1").await;
        let closes = pro.received_of("peer-close");
        assert_eq!(closes.last().unwrap()["link"], json!(link));
        gpu.cut();
        pro.cut();
    }

    #[tokio::test]
    async fn revokes_receive_when_send_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p2", "pro-p2").await;
        let error = copy(&store, "gpu-p2", "/missing", "pro-p2", "/b")
            .await
            .unwrap_err();
        assert!(matches!(error, PeerError::PeerFailed { .. }), "{error:?}");
        assert!(peers.lock().unwrap().receives.is_empty());
        assert!(
            pro.received_of("peer-revoke")
                .iter()
                .any(|message| message["token"].is_string())
        );
        gpu.cut();
        pro.cut();
    }

    #[tokio::test]
    async fn revokes_receive_when_copy_interrupted_before_send_answered() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p3", "pro-p3").await;
        gpu.files
            .lock()
            .unwrap()
            .insert("/a".to_string(), b"one".to_vec());
        copy(&store, "gpu-p3", "/a", "pro-p3", "/b").await.unwrap();
        gpu.hold_types(&["peer-send"]);
        let path = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let store = ChatStore::open(&path).await.unwrap();
            let _ = copy(&store, "gpu-p3", "/a", "pro-p3", "/c").await;
        });
        {
            let peers = peers.clone();
            wait_until(|| !peers.lock().unwrap().receives.is_empty()).await;
        }
        task.abort();
        let _ = task.await;
        {
            let pro_received = pro.received.clone();
            wait_until(|| {
                pro_received
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|message| message["type"] == "peer-revoke")
            })
            .await;
        }
        for _ in 0..100 {
            if peers.lock().unwrap().receives.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(peers.lock().unwrap().receives.is_empty());
        assert!(!pro.received_of("peer-revoke").is_empty());
        gpu.cut();
        pro.cut();
    }

    #[tokio::test]
    async fn lets_transfer_finish_when_sender_answer_lost_without_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p4", "pro-p4").await;
        gpu.files
            .lock()
            .unwrap()
            .insert("/a".to_string(), b"one".to_vec());
        copy(&store, "gpu-p4", "/a", "pro-p4", "/b").await.unwrap();
        gpu.suppress_send_reply.store(true, Ordering::SeqCst);
        let path = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let store = ChatStore::open(&path).await.unwrap();
            copy(&store, "gpu-p4", "/a", "pro-p4", "/c").await
        });
        {
            let pro_files = pro.files.clone();
            wait_until(|| pro_files.lock().unwrap().contains_key("/c")).await;
        }
        gpu.cut();
        let result = task.await.unwrap();
        assert!(
            matches!(result, Err(PeerError::Unknown { .. })),
            "{result:?}"
        );
        assert_eq!(
            pro.files.lock().unwrap().get("/c").cloned().unwrap(),
            b"one"
        );
        assert!(pro.received_of("peer-revoke").is_empty());
        assert!(peers.lock().unwrap().receives.is_empty());
        pro.cut();
    }

    #[tokio::test]
    async fn refuses_same_machine_or_unpaired() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p5", "pro-p5").await;
        store
            .machine_put(&MachineRecord {
                name: "unpaired-p5".to_string(),
                reach_json: "[]".to_string(),
                join_token_hash: String::new(),
                join_expires_ms: 0,
                paired_key: None,
                paired_keys_json: "[]".to_string(),
                incompatible_json: None,
                invite_replace: false,
                has_key: false,
                created_at: 0,
                updated_at: 0,
            })
            .await
            .unwrap();
        note_machine_added("unpaired-p5");
        let same = copy(&store, "gpu-p5", "/a", "gpu-p5", "/b")
            .await
            .unwrap_err();
        assert_eq!(
            same,
            PeerError::PeerFailed {
                machine: "gpu-p5".to_string(),
                reason: "both ends are on the same machine".to_string()
            }
        );
        let unpaired = forward(&store, "gpu-p5", 3000, "unpaired-p5", 8000)
            .await
            .unwrap_err();
        assert_eq!(
            unpaired,
            PeerError::PeerFailed {
                machine: "unpaired-p5".to_string(),
                reason: "not paired".to_string()
            }
        );
        gpu.cut();
        pro.cut();
    }

    #[tokio::test]
    async fn key_replacement_unlinks_and_forgets_forwards() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p6", "pro-p6").await;
        gpu.files
            .lock()
            .unwrap()
            .insert("/a".to_string(), b"one".to_vec());
        copy(&store, "gpu-p6", "/a", "pro-p6", "/b").await.unwrap();
        let link = gpu.received_of("peer-connect")[0]["link"]
            .as_str()
            .unwrap()
            .to_string();
        let forward_id = forward(&store, "gpu-p6", 3000, "pro-p6", 8000)
            .await
            .unwrap();
        let replacement = key_b64(9);
        store
            .machine_pair_key("gpu-p6", &replacement)
            .await
            .unwrap();
        gpu.cut();
        key_replaced("gpu-p6").await;
        assert!(!unforward(&forward_id).await);
        let closes = pro.received_of("peer-close");
        assert_eq!(closes.last().unwrap()["link"], json!(link));
        pro.cut();
    }

    #[tokio::test]
    async fn closes_on_reconnect_link_kept_through_removal() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p7", "pro-p7").await;
        gpu.files
            .lock()
            .unwrap()
            .insert("/a".to_string(), b"one".to_vec());
        copy(&store, "gpu-p7", "/a", "pro-p7", "/b").await.unwrap();
        let link = gpu.received_of("peer-connect")[0]["link"]
            .as_str()
            .unwrap()
            .to_string();
        pro.cut();
        store.machine_delete("gpu-p7").await.unwrap();
        gpu.cut();
        machine_removed("gpu-p7").await;
        assert!(pro.received_of("peer-close").is_empty());
        let (box_worker, box2_worker) = setup_workers(&store, &peers, "box-p7", "box2-p7").await;
        pro.connect();
        {
            let pro_received = pro.received.clone();
            wait_until(|| {
                pro_received
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|message| message["type"] == "peer-close")
            })
            .await;
        }
        let closes = pro.received_of("peer-close");
        assert_eq!(closes.last().unwrap()["link"], json!(link));
        for _ in 0..100 {
            if pending_ended_links("pro-p7").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(pending_ended_links("pro-p7").is_empty());
        box_worker.cut();
        box2_worker.cut();
        pro.cut();
    }

    #[tokio::test]
    async fn closes_link_made_when_receiver_removed_while_linking() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p8", "pro-p8").await;
        gpu.hold_types(&["peer-connect"]);
        pro.hold_types(&["peer-accept"]);
        let path = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let store = ChatStore::open(&path).await.unwrap();
            copy(&store, "gpu-p8", "/a", "pro-p8", "/b").await
        });
        wait_until(|| {
            gpu.handle_held_count("peer-connect") > 0 && pro.handle_held_count("peer-accept") > 0
        })
        .await;
        let connect_link = gpu.received_of("peer-connect").last().unwrap()["link"]
            .as_str()
            .unwrap()
            .to_string();
        pro.answer_held("peer-accept");
        tokio::time::sleep(Duration::from_millis(10)).await;
        store.machine_delete("pro-p8").await.unwrap();
        pro.cut();
        machine_removed("pro-p8").await;
        gpu.answer_held("peer-connect");
        let result = task.await.unwrap();
        assert_eq!(
            result.unwrap_err(),
            PeerError::NotFound {
                machine: "pro-p8".to_string()
            }
        );
        let closes = gpu.received_of("peer-close");
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0]["link"], json!(connect_link));
        assert!(gpu.received_of("peer-receive").is_empty());
        gpu.cut();
    }

    #[tokio::test]
    async fn records_no_forward_when_receiver_removed_while_granted() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p9", "pro-p9").await;
        gpu.hold_types(&["peer-forward"]);
        pro.hold_types(&["peer-allow"]);
        let path = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let store = ChatStore::open(&path).await.unwrap();
            forward(&store, "gpu-p9", 3000, "pro-p9", 8000).await
        });
        wait_until(|| pro.handle_held_count("peer-allow") > 0).await;
        pro.answer_held("peer-allow");
        wait_until(|| gpu.handle_held_count("peer-forward") > 0).await;
        let allow = pro.received_of("peer-allow").last().unwrap().clone();
        let token = allow["token"].as_str().unwrap().to_string();
        store.machine_delete("pro-p9").await.unwrap();
        pro.cut();
        machine_removed("pro-p9").await;
        gpu.answer_held("peer-forward");
        let result = task.await.unwrap();
        assert_eq!(
            result.unwrap_err(),
            PeerError::NotFound {
                machine: "pro-p9".to_string()
            }
        );
        let revoked: Vec<String> = gpu
            .received_of("peer-revoke")
            .iter()
            .filter_map(|message| message["token"].as_str().map(str::to_string))
            .collect();
        assert!(revoked.contains(&token));
        assert!(!gpu.received_of("peer-close").is_empty());
        gpu.cut();
    }

    #[tokio::test]
    async fn attributes_peer_failed_to_from_when_removed_readded_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let key = key_b64(1);
        let pro_key = key_b64(2);
        pair_machine(&store, "gpu-p10", &key).await;
        pair_machine(&store, "pro-p10", &pro_key).await;
        let gpu = FakeWorker::new("gpu-p10", &key, peers.clone());
        let pro = FakeWorker::new("pro-p10", &pro_key, peers.clone());
        gpu.connect();
        pro.connect();
        gpu.hold_types(&["peer-connect"]);
        pro.hold_types(&["peer-accept"]);
        let path = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let store = ChatStore::open(&path).await.unwrap();
            forward(&store, "gpu-p10", 3000, "pro-p10", 8000).await
        });
        wait_until(|| {
            gpu.handle_held_count("peer-connect") > 0 && pro.handle_held_count("peer-accept") > 0
        })
        .await;
        gpu.answer_held("peer-connect");
        tokio::time::sleep(Duration::from_millis(15)).await;
        store.machine_delete("gpu-p10").await.unwrap();
        gpu.cut();
        machine_removed("gpu-p10").await;
        pair_machine(&store, "gpu-p10", &key).await;
        pro.answer_held("peer-accept");
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(
            error,
            PeerError::PeerFailed {
                machine: "gpu-p10".to_string(),
                reason: "the machine was paired again while linking".to_string()
            }
        );
        pro.cut();
    }

    #[tokio::test]
    async fn forward_maps_and_unforward_revokes_both_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChatStore::open(dir.path()).await.unwrap();
        let peers = Arc::new(Mutex::new(FakePeers::new()));
        let (gpu, pro) = setup_workers(&store, &peers, "gpu-p11", "pro-p11").await;
        let id = forward(&store, "gpu-p11", 3000, "pro-p11", 8000)
            .await
            .unwrap();
        let token = {
            let peers = peers.lock().unwrap();
            let (token, forward) = peers.forwards.iter().next().expect("forward recorded");
            assert_eq!(forward.1, 3000);
            assert_eq!(peers.allows.get(token).unwrap().1, 8000);
            token.clone()
        };
        assert!(unforward(&id).await);
        {
            let peers = peers.lock().unwrap();
            assert!(peers.forwards.is_empty());
            assert!(peers.allows.is_empty());
        }
        for worker in [&gpu, &pro] {
            let revokes: Vec<Value> = worker
                .received_of("peer-revoke")
                .into_iter()
                .filter(|message| message["token"] == json!(token))
                .collect();
            assert!(!revokes.is_empty());
        }
        assert!(!unforward(&id).await);
        gpu.cut();
        pro.cut();
    }
}
