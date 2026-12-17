//! Native Iroh peer reach/relay transport (home side) — a port of
//! upstream `packages/core/src/machine/iroh.ts` over the same `iroh`
//! crate the upstream `@number0/iroh` native binding wraps.
//!
//! The home binds an Iroh endpoint with the home identity seed, ALPN
//! `opencode-link/1`, and one bidirectional QUIC stream per connection.
//! Each carrier message is a 2-byte big-endian length plus its bytes,
//! carrying the exact Noise link frames the WebSocket route carries.
//! The binding is cached per harness root and created lazily on the
//! first join string (or at start when machines already exist).
//!
//! DIVERGES FROM vendor/opencode: the WebSocket route remains served at
//! `/api/experimental/machine/link`; Iroh is an additional reach entry
//! on join strings rather than replacing it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use iroh::endpoint::{Connection, Incoming, RecvStream, SendStream, VarInt, presets::Preset as _};
use iroh::{Endpoint, RelayMode, RelayUrl, SecretKey};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use stark_core::machine_link::ConnectionDescribe;

use super::ServerState;

const ALPN: &[u8] = b"opencode-link/1";
/// How much one read asks for: same 64 KiB chunks as the upstream carrier.
const CHUNK: usize = 64 * 1024;
/// Handshakes in progress at once; live links are not counted (upstream `MAX_HANDSHAKES`).
const MAX_HANDSHAKES: usize = 32;
const DEADLINE: Duration = Duration::from_secs(10);
/// How long one send waits on a peer that reads nothing before the connection is dropped.
const STALL: Duration = Duration::from_secs(60);
/// How long `hello-refused` flush waits after finishing the stream.
const CLOSING: Duration = Duration::from_secs(5);
/// Policy violation close code used by upstream for every home-ended connection.
const CLOSE: u32 = 1008;

/// Configured `experimental.machine_relays` value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineRelays {
    /// Unset: n0 public relays (no custom relay list in the join reach entry).
    Default,
    /// `false` or `[]`: direct UDP only, relays disabled.
    Disabled,
    /// Non-empty custom relay URL list; also carried in the join reach entry.
    Custom(Vec<String>),
}

#[derive(Clone, Debug)]
pub(crate) struct BoundIroh {
    /// Custom relay list to include on the join reach entry (`None` for
    /// public relays or disabled relays).
    pub relays: Option<Vec<String>>,
}

static LISTENERS: OnceLock<tokio::sync::Mutex<HashMap<PathBuf, Result<BoundIroh, String>>>> =
    OnceLock::new();

fn listeners() -> &'static tokio::sync::Mutex<HashMap<PathBuf, Result<BoundIroh, String>>> {
    LISTENERS.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

/// Reads upstream `baseConfigMachineRelays`: the highest-priority config
/// document that sets `experimental.machine_relays` wins.
pub(crate) fn configured_relays(harness_root: &Path) -> MachineRelays {
    let entries = stark_config::document::load_documents(harness_root, None);
    let mut setting = MachineRelays::Default;
    for entry in &entries {
        let Some(raw) = entry
            .value
            .get("experimental")
            .and_then(|experimental| experimental.get("machine_relays"))
        else {
            continue;
        };
        match raw {
            Value::Bool(false) => setting = MachineRelays::Disabled,
            Value::Array(items) => {
                let mut urls = Vec::with_capacity(items.len());
                let mut valid = true;
                for item in items {
                    match item.as_str() {
                        Some(url) => urls.push(url.to_string()),
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    setting = if urls.is_empty() {
                        MachineRelays::Disabled
                    } else {
                        MachineRelays::Custom(urls)
                    };
                }
            }
            Value::Bool(true) => {
                // Upstream schema allows only a list or `false`; an
                // explicit `true` is invalid and ignored.
                tracing::warn!("Igoring experimental.machine_relays: expected URL list or false");
            }
            _ => {
                tracing::warn!("Ignoring experimental.machine_relays: expected URL list or false");
            }
        }
    }
    setting
}

fn offline_mode() -> bool {
    match std::env::var("STARK_IROH_OFFLINE").ok().as_deref() {
        Some("1") | Some("true") => true,
        Some("0") | Some("false") => false,
        _ => cfg!(test),
    }
}

/// Ensures the home's Iroh endpoint is bound and accepting links for
/// this server's harness root. `None` when binding is unavailable (links
/// then stay WebSocket-only, as upstream's binding-missing fallback).
pub(crate) async fn ensure_listener(state: &ServerState) -> Option<BoundIroh> {
    let root = state.harness_root.clone();
    let mut guard = listeners().lock().await;
    if let Some(cached) = guard.get(&root) {
        return cached.clone().ok();
    }
    let result = start_listener(state).await;
    match &result {
        Ok(_) => {}
        Err(error) => {
            tracing::warn!("Machines connect over WebSockets only: Iroh is unavailable: {error}");
        }
    }
    let answer = result.clone().ok();
    guard.insert(root, result);
    answer
}

async fn start_listener(state: &ServerState) -> Result<BoundIroh, String> {
    let setting = configured_relays(&state.harness_root);
    let offline = offline_mode();
    let (endpoint, relays) = listen(state, &setting, offline).await?;
    // Listen task owns the endpoint for the life of the process.
    spawn_accept_loop(state.clone(), endpoint);
    Ok(BoundIroh { relays })
}

async fn listen(
    state: &ServerState,
    setting: &MachineRelays,
    offline: bool,
) -> Result<(Endpoint, Option<Vec<String>>), String> {
    let home = stark_core::machine_link::home_identity(&state.harness_root)?;
    let mut builder = iroh::endpoint::Builder::empty();
    if offline {
        builder = iroh::endpoint::presets::Minimal.apply(builder);
        let bind: SocketAddr = "127.0.0.1:0"
            .parse()
            .map_err(|error| format!("invalid Iroh bind address: {error}"))?;
        builder = builder
            .bind_addr(bind)
            .map_err(|error| format!("invalid Iroh bind address: {error}"))?;
    } else {
        match setting {
            MachineRelays::Disabled => {
                builder = iroh::endpoint::presets::N0DisableRelay.apply(builder);
            }
            MachineRelays::Default => {
                builder = iroh::endpoint::presets::N0.apply(builder);
            }
            MachineRelays::Custom(urls) => {
                // applyN0 before relayMode: N0 installs the crypto
                // provider, discovery and default relays; relayMode then
                // replaces the relay map with the configured one.
                builder = iroh::endpoint::presets::N0.apply(builder);
                let mut parsed: Vec<RelayUrl> = Vec::with_capacity(urls.len());
                for url in urls {
                    let relay: RelayUrl = url
                        .parse()
                        .map_err(|error| format!("invalid Iroh relay URL {url:?}: {error}"))?;
                    parsed.push(relay);
                }
                builder = builder.relay_mode(RelayMode::custom(parsed));
            }
        }
    }
    builder = builder
        .secret_key(SecretKey::from_bytes(&home.seed()))
        .alpns(vec![ALPN.to_vec()]);
    let endpoint = builder.bind().await.map_err(|error| format!("{error:?}"))?;
    if endpoint.id().as_bytes() != &home.public_key() {
        endpoint.close().await;
        return Err("Iroh endpoint id does not match the home key".to_string());
    }
    // Upstream `machines.configureRelays`: custom mode only when
    // production relays were given as a non-empty list.
    let custom = !offline && matches!(setting, MachineRelays::Custom(urls) if !urls.is_empty());
    stark_core::machine_policy::configure_relays(if custom {
        stark_core::machine_policy::RelayMode::Custom
    } else {
        stark_core::machine_policy::RelayMode::Public
    });
    let relays = match setting {
        MachineRelays::Custom(urls) if !urls.is_empty() => Some(urls.clone()),
        _ => None,
    };
    Ok((endpoint, relays))
}

fn describe_connection(connection: Connection) -> ConnectionDescribe {
    Arc::new(move || {
        let paths = connection.paths();
        let mut selected: Option<(bool, i64)> = None;
        for path in paths.iter() {
            let is_relay = path.is_relay();
            let rtt = path.rtt().as_millis() as i64;
            if path.is_selected() {
                selected = Some((is_relay, rtt));
                break;
            }
            // Fall back to direct before relayed, then the lowest RTT.
            selected = Some(match selected {
                Some((best_relay, best_rtt)) if (best_relay, best_rtt) <= (is_relay, rtt) => {
                    (best_relay, best_rtt)
                }
                _ => (is_relay, rtt),
            });
        }
        let mut value = serde_json::Map::new();
        value.insert("type".to_string(), json!("iroh"));
        if let Some((is_relay, rtt)) = selected {
            value.insert(
                "route".to_string(),
                json!({
                    "path": if is_relay { "relayed" } else { "direct" },
                    "rtt": rtt,
                }),
            );
        }
        Value::Object(value)
    })
}

async fn serve_incoming(state: ServerState, incoming: Incoming, handshakes: Arc<Semaphore>) {
    if !stark_config::flags::enabled("machines") {
        incoming.refuse();
        return;
    }
    let Ok(permit) = handshakes.try_acquire_owned() else {
        incoming.refuse();
        return;
    };
    // The connect handshake and stream accept each get their own 10s deadline.
    let connection = match tokio::time::timeout(DEADLINE, async {
        let accepting = incoming.accept().map_err(|error| format!("{error:?}"))?;
        accepting.await.map_err(|error| format!("{error:?}"))
    })
    .await
    {
        Ok(Ok(connection)) => connection,
        _ => return,
    };
    let (send, recv) = match tokio::time::timeout(DEADLINE, connection.accept_bi()).await {
        Ok(Ok(stream)) => stream,
        _ => {
            close_connection(&connection);
            return;
        }
    };

    let describe = describe_connection(connection.clone());
    let (in_tx, in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<bool>();

    let reader = tokio::spawn(read_carrier(recv, in_tx));
    let writer_connection = connection.clone();
    let writer = tokio::spawn(write_carrier(writer_connection, send, out_rx, finish_rx));

    let flush = super::machines::serve_machine_link_with(
        state,
        in_rx,
        out_tx.clone(),
        Some(describe),
        Some(permit),
    )
    .await;
    if flush {
        // Upstream `helloRefused`: finish the send stream and wait for the
        // peer to stop it (best effort, 5s) so the hint can be delivered.
        let _ = finish_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(15), writer).await;
    } else {
        let _ = finish_tx.send(false);
        let _ = tokio::time::timeout(Duration::from_millis(500), writer).await;
    }
    let _ = out_tx;
    close_connection(&connection);
    reader.abort();
}

fn close_connection(connection: &Connection) {
    let Ok(code) = VarInt::from_u64(u64::from(CLOSE)) else {
        return;
    };
    connection.close(code, &[]);
}

/// Reads length-prefixed carrier messages from the stream into `in_tx`.
async fn read_carrier(mut recv: RecvStream, in_tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
    let mut chunk = vec![0u8; CHUNK];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let read = match recv.read(&mut chunk).await {
            Ok(Some(count)) if count > 0 => count,
            _ => return,
        };
        pending.extend_from_slice(&chunk[..read]);
        loop {
            if pending.len() < 2 {
                break;
            }
            let length = u16::from_be_bytes([pending[0], pending[1]]) as usize;
            if pending.len() < 2 + length {
                break;
            }
            let message: Vec<u8> = pending[2..2 + length].to_vec();
            pending.drain(..2 + length);
            if in_tx.send(message).await.is_err() {
                return;
            }
        }
    }
}

/// Writes length-prefixed carrier messages; closes the connection on a
/// stalled or failed write like upstream's `drop`.
async fn write_carrier(
    connection: Connection,
    mut send: SendStream,
    mut out_rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    finish_rx: tokio::sync::oneshot::Receiver<bool>,
) {
    let mut finish_rx = std::pin::pin!(finish_rx);
    loop {
        tokio::select! {
            biased;
            frame = out_rx.recv() => {
                let Some(message) = frame else {
                    return;
                };
                let mut bytes = Vec::with_capacity(2 + message.len());
                bytes.extend_from_slice(&((message.len() & 0xffff) as u16).to_be_bytes());
                bytes.extend_from_slice(&message);
                match tokio::time::timeout(STALL, send.write_all(&bytes)).await {
                    Ok(Ok(())) => {}
                    _ => {
                        close_connection(&connection);
                        return;
                    }
                }
            }
            result = &mut finish_rx => {
                if result.unwrap_or(false) {
                    let _ = tokio::time::timeout(CLOSING, async {
                        let _ = send.finish();
                        let _ = send.stopped().await;
                    })
                    .await;
                }
                return;
            }
        }
    }
}

fn spawn_accept_loop(state: ServerState, endpoint: Endpoint) {
    tokio::spawn(async move {
        let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
        let _keep_endpoint = endpoint.clone();
        while let Some(incoming) = endpoint.accept().await {
            let state = state.clone();
            let permits = handshakes.clone();
            tokio::spawn(async move {
                serve_incoming(state, incoming, permits).await;
            });
        }
    });
}

/// Testing hook: bind an uncached listener (offline loopback) and return
/// its endpoint and reach info so a test client can dial it.
#[cfg(test)]
pub(crate) async fn listen_for_test(state: &ServerState) -> Result<(Endpoint, BoundIroh), String> {
    let setting = configured_relays(&state.harness_root);
    let (endpoint, relays) = listen(state, &setting, true).await?;
    spawn_accept_loop(state.clone(), endpoint.clone());
    Ok((endpoint, BoundIroh { relays }))
}

/// Testing hook: bind an uncached production listener (n0/custom relays)
/// and return its endpoint so an opt-in test can check relay bind/online.
#[cfg(test)]
pub(crate) async fn listen_online_for_test(
    state: &ServerState,
) -> Result<(Endpoint, BoundIroh), String> {
    let setting = configured_relays(&state.harness_root);
    let (endpoint, relays) = listen(state, &setting, false).await?;
    spawn_accept_loop(state.clone(), endpoint.clone());
    Ok((endpoint, BoundIroh { relays }))
}

/// Testing hook: binds a loopback-only client endpoint with the given
/// secret key and no relays or address lookup.
#[cfg(test)]
pub(crate) async fn offline_client(seed: [u8; 32]) -> Result<Endpoint, String> {
    let mut builder = iroh::endpoint::Builder::empty();
    builder = iroh::endpoint::presets::Minimal.apply(builder);
    let bind: SocketAddr = "127.0.0.1:0".parse().expect("loopback address");
    builder = builder
        .bind_addr(bind)
        .map_err(|error| format!("{error:?}"))?;
    builder = builder
        .secret_key(SecretKey::from_bytes(&seed))
        .alpns(vec![ALPN.to_vec()]);
    builder.bind().await.map_err(|error| format!("{error:?}"))
}

/// Testing hook: reads one carrier message (2-byte BE length prefix).
#[cfg(test)]
pub(crate) async fn test_read_frame(
    recv: &mut RecvStream,
    pending: &mut Vec<u8>,
) -> Result<Vec<u8>, String> {
    loop {
        if pending.len() >= 2 {
            let length = u16::from_be_bytes([pending[0], pending[1]]) as usize;
            if pending.len() >= 2 + length {
                let message = pending[2..2 + length].to_vec();
                pending.drain(..2 + length);
                return Ok(message);
            }
        }
        let mut chunk = [0u8; 8192];
        let count = recv
            .read(&mut chunk)
            .await
            .map_err(|error| format!("{error:?}"))?
            .ok_or_else(|| "carrier closed".to_string())?;
        if count == 0 {
            return Err("carrier closed".to_string());
        }
        pending.extend_from_slice(&chunk[..count]);
    }
}

/// Testing hook: writes one carrier message (2-byte BE length prefix).
#[cfg(test)]
pub(crate) async fn test_write_frame(send: &mut SendStream, message: &[u8]) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(2 + message.len());
    bytes.extend_from_slice(&((message.len() & 0xffff) as u16).to_be_bytes());
    bytes.extend_from_slice(message);
    send.write_all(&bytes)
        .await
        .map_err(|error| format!("{error:?}"))
}
