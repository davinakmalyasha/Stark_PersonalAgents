//! Machine worker link (home side) — ports of upstream
//! `packages/core/src/machine/{link,frames,identity,join}.ts` and the
//! wire-v3 message shapes in `wire.ts` (MIT, OpenCode authors).
//!
//! Protocol 3 (framed JSON over one Noise-XX link) and protocol 4
//! (mux-v1 channels, `machine_mux`) are implemented; out-of-range
//! protocols get the upstream `hello-refused` protocol-mismatch
//! hint. The carrier is a binary WebSocket (65,535-byte frames
//! max): the server handler wires tokio-tungstenite to this
//! module's channel pair.
//!
//! DIVERGES FROM vendor/opencode
//! (packages/core/src/machine/link.ts):
//! - Peer links are implemented home-side in `machine_peer`.
//! - Home identity persists as a raw 32-byte seed file at
//!   `<harness>/.deep_agents/machine/home-key` (upstream state dir
//!   `machine/home-key` + KV variant) with the same never-replace rule.
//! - Join strings carry the upstream wire shape; the server's native
//!   Iroh endpoint (`stark-server/src/machine_iroh.rs`) appends the
//!   `{type:"iroh"}` reach entry when the binding is available.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::machine_noise::{Handshake, KeyPair};

const PROLOGUE: &[u8] = b"opencode-link-v1";
const HOME_PREFIX: &[u8] = b"opencode-link-v1/home:";
const MACHINE_PREFIX: &[u8] = b"opencode-link-v1/machine:";
const KEY_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;
const TAG_LEN: usize = 16;
const FIRST: usize = KEY_LEN;
#[allow(dead_code)]
const SECOND: usize = KEY_LEN + KEY_LEN + TAG_LEN + (KEY_LEN + SIGNATURE_LEN) + TAG_LEN;
const THIRD: usize = KEY_LEN + TAG_LEN + (KEY_LEN + SIGNATURE_LEN + 1 + KEY_LEN) + TAG_LEN;
/// Upstream `DEADLINE`: one 10s budget covering the Noise
/// handshake AND the worker hello read (Link.serveWith wraps both
/// in a single `Effect.timeout(DEADLINE)`).
pub const DEADLINE: Duration = Duration::from_secs(10);
pub const REKEY_INTERVAL: u64 = 1 << 20;
pub const PROTOCOL_MIN: i64 = 3;
/// The highest protocol this home serves (4 = mux-v1, served by
/// `machine_mux`; advertised in hello-refused as maxProtocol).
pub const PROTOCOL_MAX: i64 = 4;
/// Upstream wire range a worker may speak (3..=4).
pub const PROTOCOL_KNOWN_MAX: i64 = 4;
pub const WORKER_VERSION: &str = "0.2.0";
const JOIN_PREFIX: &str = "ocjoin_";
pub const JOIN_MAX_LENGTH: usize = 4096;
pub const FLAGGED: &str = "machines";

// ---------------------------------------------------------------------------
// Home identity (upstream Identity.Service file variant)

pub struct HomeIdentity {
    seed: [u8; KEY_LEN],
    signing: ed25519_dalek::SigningKey,
}

impl HomeIdentity {
    pub fn public_key(&self) -> [u8; KEY_LEN] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn sign(&self, bytes: &[u8]) -> [u8; SIGNATURE_LEN] {
        use ed25519_dalek::Signer as _;
        self.signing.sign(bytes).to_bytes()
    }

    pub fn seed(&self) -> [u8; KEY_LEN] {
        self.seed
    }
}

/// Upstream `Identity.verify`: exact-length keys only; malformed never
/// throws. Non-strict verification, like upstream's Node verifier,
/// which deliberately accepts small-order and non-canonically encoded
/// worker keys (a worker's key is chosen by whoever holds its
/// invitation; choosing a key anyone can sign for is no more than
/// publishing its private key; the home's key is real and honest
/// signatures verify either way).
pub fn verify_signature(public: &[u8], bytes: &[u8], signature: &[u8]) -> bool {
    use ed25519_dalek::Verifier as _;
    if public.len() != KEY_LEN || signature.len() != SIGNATURE_LEN {
        return false;
    }
    let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(public.try_into().unwrap()) else {
        return false;
    };
    let Ok(sig) = ed25519_dalek::Signature::from_slice(signature) else {
        return false;
    };
    key.verify(bytes, &sig).is_ok()
}

fn identity_file(harness_root: &Path) -> PathBuf {
    harness_root
        .join(".deep_agents")
        .join("machine")
        .join("home-key")
}

fn load_seed(file: &Path) -> Result<[u8; KEY_LEN], String> {
    match std::fs::read(file) {
        Ok(bytes) => {
            if bytes.len() != KEY_LEN {
                return Err(format!(
                    "Cannot use the home key at {}: expected a 32-byte key, found {} bytes. Every paired machine trusts this key, so it is never replaced.",
                    file.display(),
                    bytes.len()
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                // Fail closed: a key that cannot be checked is unusable.
                let metadata = std::fs::metadata(file).map_err(|error| {
                    format!(
                        "Cannot use the home key at {}: could not be read: {error}",
                        file.display()
                    )
                })?;
                if metadata.permissions().mode() & 0o077 != 0 {
                    return Err(format!(
                        "Cannot use the home key at {}: its mode {:o} lets other users read it; run \"chmod 600 {}\"",
                        file.display(),
                        metadata.permissions().mode() & 0o777,
                        file.display()
                    ));
                }
            }
            Ok(bytes.try_into().expect("32-byte seed"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut seed = [0u8; KEY_LEN];
            {
                use aes_gcm::aead::rand_core::RngCore as _;
                aes_gcm::aead::rand_core::OsRng.fill_bytes(&mut seed);
            }
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ =
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
                }
            }
            // `wx` never replaces a key another process wrote
            // first; mode 0o600 is set at creation so the seed is
            // never briefly readable by other users.
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            match options.open(file) {
                Ok(mut handle) => {
                    use std::io::Write as _;
                    handle
                        .write_all(&seed)
                        .map_err(|e| format!("could not be created: {e}"))?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        let _ =
                            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
                    }
                    Ok(seed)
                }
                Err(_) => load_seed(file),
            }
        }
        Err(error) => Err(format!(
            "Cannot use the home key at {}: could not be read: {error}",
            file.display()
        )),
    }
}

static IDENTITIES: OnceLock<Mutex<HashMap<PathBuf, Arc<HomeIdentity>>>> = OnceLock::new();

/// Process-cached home identity per harness root (upstream caches the
/// first successful load; failures retry).
pub fn home_identity(harness_root: &Path) -> Result<Arc<HomeIdentity>, String> {
    let file = identity_file(harness_root);
    let cache = IDENTITIES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(identity) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&file)
        .cloned()
    {
        return Ok(identity);
    }
    let seed = load_seed(&file)?;
    let identity = Arc::new(HomeIdentity {
        signing: ed25519_dalek::SigningKey::from_bytes(&seed),
        seed,
    });
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(file, identity.clone());
    Ok(identity)
}

// ---------------------------------------------------------------------------
// Join strings (upstream Join.encode/decode)

#[derive(Clone, Debug)]
pub struct JoinValue {
    pub home: [u8; KEY_LEN],
    pub secret: [u8; KEY_LEN],
    pub expires: i64,
    pub reach: Vec<Value>,
}

fn b64url_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
}

pub fn encode_join(value: &JoinValue) -> String {
    let wire = json!({
        "v": 1,
        "home": b64url_encode(&value.home),
        "secret": b64url_encode(&value.secret),
        "expires": value.expires,
        "reach": value.reach,
    });
    format!(
        "{JOIN_PREFIX}{}",
        b64url_encode(wire.to_string().as_bytes())
    )
}

/// Strict decode (upstream): canonical base64url only, `v == 1`,
/// 32-byte keys, non-negative int expires; reach entries that don't
/// decode as `InviteReach` are dropped individually.
pub fn decode_join(text: &str) -> Option<JoinValue> {
    if text.len() > JOIN_MAX_LENGTH {
        return None;
    }
    let encoded = text.strip_prefix(JOIN_PREFIX)?;
    let bytes = b64url_decode(encoded)?;
    if b64url_encode(&bytes) != encoded {
        return None;
    }
    let wire: Value = serde_json::from_slice(&bytes).ok()?;
    if wire.get("v").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let home_b64 = wire.get("home")?.as_str()?;
    let secret_b64 = wire.get("secret")?.as_str()?;
    let home = b64url_decode(home_b64)?;
    let secret = b64url_decode(secret_b64)?;
    if home.len() != KEY_LEN || secret.len() != KEY_LEN {
        return None;
    }
    let expires = wire.get("expires")?.as_i64()?;
    if expires < 0 {
        return None;
    }
    let reach = wire
        .get("reach")?
        .as_array()?
        .iter()
        .filter(|entry| decode_invite_reach(entry).is_some())
        .cloned()
        .collect();
    Some(JoinValue {
        home: home.try_into().ok()?,
        secret: secret.try_into().ok()?,
        expires,
        reach,
    })
}

/// InviteReach validity (URL reach or iroh reach shape); only the URL
/// form is produced by Stark invites today, iroh entries are kept
/// verbatim when well-shaped.
fn decode_invite_reach(entry: &Value) -> Option<Value> {
    match entry.get("type").and_then(Value::as_str) {
        Some("url") => {
            let url = entry.get("url")?.as_str()?;
            let parsed = reqwest::Url::parse(url).ok()?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return None;
            }
            Some(entry.clone())
        }
        Some("iroh") => Some(entry.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Frames (upstream frames.ts read/write over a Noise transport)

pub const MAX_FRAME: usize = 65_535;
pub const MIN_FRAME: usize = 16;
pub const MAX_MESSAGE: usize = 160 * 1024 * 1024;
const PIECE: usize = MAX_FRAME - MIN_FRAME - 1;

/// Rekeying cipher wrapper (upstream `Frames.rekeying` semantics).
pub struct Rekeying {
    send: crate::machine_noise::Direction,
    send_count: u64,
    receive: crate::machine_noise::Direction,
    receive_count: u64,
    interval: u64,
}

impl Rekeying {
    pub fn new(transport: crate::machine_noise::Transport, interval: u64) -> Self {
        Self {
            send: transport.send,
            send_count: 0,
            receive: transport.receive,
            receive_count: 0,
            interval,
        }
    }

    /// Rebuilds rekeying over a restored transport with pre-counted
    /// directions (upstream `Frames.rekeying(transport, interval,
    /// counted)`): each direction counts on from its nonce modulo the
    /// interval, since both start at zero and step once per message.
    /// `sent`/`received` are the *passed* counts (upstream resume
    /// passes `nonce % interval`).
    pub fn resumed(
        transport: crate::machine_noise::Transport,
        interval: u64,
        sent: u64,
        received: u64,
    ) -> Self {
        let modulo = |count: u64| if interval > 0 { count % interval } else { 0 };
        Self {
            send: transport.send,
            send_count: modulo(sent),
            receive: transport.receive,
            receive_count: modulo(received),
            interval,
        }
    }

    /// Both directions' live cipher state for a resumable snapshot
    /// (upstream `Transport.snapshot`: keys and next nonces).
    pub fn transport_snapshot(
        &self,
    ) -> Option<(
        crate::machine_noise::CipherSnapshot,
        crate::machine_noise::CipherSnapshot,
    )> {
        Some((self.send.state()?, self.receive.state()?))
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let out = self
            .send
            .encrypt(plaintext)
            .map_err(|error| format!("{error:?}"))?;
        self.send_count += 1;
        if self.interval > 0 && self.send_count.is_multiple_of(self.interval) {
            self.send.rekey();
        }
        Ok(out)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let out = self
            .receive
            .decrypt(ciphertext)
            .map_err(|error| format!("{error:?}"))?;
        self.receive_count += 1;
        if self.interval > 0 && self.receive_count.is_multiple_of(self.interval) {
            self.receive.rekey();
        }
        Ok(out)
    }
}

/// Splits one message into frames (0x01 more / 0x00 final).
pub fn frame_message(message: &[u8], cipher: &mut Rekeying) -> Result<Vec<Vec<u8>>, String> {
    if message.len() > MAX_MESSAGE {
        return Err("TooLong".to_string());
    }
    let mut frames = Vec::new();
    let pieces = message.len().div_ceil(PIECE).max(1);
    for index in 0..pieces {
        let offset = index * PIECE;
        let end = (offset + PIECE).min(message.len());
        let last = offset + PIECE >= message.len();
        let mut plain = Vec::with_capacity(1 + (end - offset));
        plain.push(if last { 0x00 } else { 0x01 });
        plain.extend_from_slice(&message[offset..end]);
        frames.push(cipher.encrypt(&plain)?);
    }
    Ok(frames)
}

/// Reassembles one message from frames pulled via `next_frame`.
pub async fn read_message<F, Fut>(
    cipher: &mut Rekeying,
    mut next_frame: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Vec<u8>>>,
{
    let mut pieces: Vec<u8> = Vec::new();
    loop {
        let Some(frame) = next_frame().await else {
            return Err("Closed".to_string());
        };
        let plain = cipher.decrypt(&frame)?;
        let Some((&tag, rest)) = plain.split_first() else {
            return Err("BadFrame".to_string());
        };
        if tag != 0x00 && (tag != 0x01 || rest.len() != PIECE) {
            return Err("BadFrame".to_string());
        }
        pieces.extend_from_slice(rest);
        if pieces.len() > MAX_MESSAGE {
            return Err("TooLong".to_string());
        }
        if tag == 0x00 {
            return Ok(pieces);
        }
    }
}

// ---------------------------------------------------------------------------
// Handshake (home side, upstream Link.accept/handshake)

#[derive(Debug)]
pub struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "The link was refused.")
    }
}

impl std::error::Error for Refused {}

fn same(a: &[u8], b: &[u8]) -> bool {
    a == b
}

/// Upstream welcome-name slug (`toWelcomeName`).
pub fn welcome_name(machine: &str) -> String {
    if valid_machine_name(machine) {
        return machine.to_string();
    }
    let slug: String = machine
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let candidate = if slug.starts_with(|c: char| c.is_ascii_lowercase()) {
        slug
    } else {
        format!("w-{slug}")
    };
    let candidate = candidate.chars().take(63).collect::<String>();
    if valid_machine_name(&candidate) {
        candidate
    } else {
        "workspace".to_string()
    }
}

pub fn valid_machine_name(name: &str) -> bool {
    name.len() >= 2
        && name.len() <= 63
        && name != "local"
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

async fn timed_receive(
    rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    expected: usize,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, Refused> {
    match tokio::time::timeout_at(deadline, rx.recv()).await {
        Ok(Some(message)) if message.len() == expected => Ok(message),
        _ => Err(Refused),
    }
}

async fn timed_send(
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    message: Vec<u8>,
    deadline: tokio::time::Instant,
) -> Result<(), Refused> {
    tokio::time::timeout_at(deadline, tx.send(message))
        .await
        .map_err(|_| Refused)?
        .map_err(|_| Refused)
}

/// Async machine authenticator (upstream `Authenticate`): resolves a
/// proven worker key (+ optional join secret) to a machine name.
pub trait Authenticate: Send + Sync {
    fn authenticate(
        &self,
        key: [u8; KEY_LEN],
        has_secret: bool,
        secret: [u8; KEY_LEN],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, Refused>> + Send + '_>>;
}

impl<F, Fut> Authenticate for F
where
    F: Fn([u8; KEY_LEN], bool, [u8; KEY_LEN]) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<String, Refused>> + Send + 'static,
{
    fn authenticate(
        &self,
        key: [u8; KEY_LEN],
        has_secret: bool,
        secret: [u8; KEY_LEN],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, Refused>> + Send + '_>>
    {
        Box::pin(self(key, has_secret, secret))
    }
}

/// Runs the home side of the Noise XX handshake over a channel pair.
/// `authenticate(key, has_secret, secret)` resolves the machine name
/// (paired-key reconnect or join secret). On success returns the
/// machine name, worker key (base64url), and the rekeying ciphers —
/// the welcome name has already been sent as the first transport
/// message, exactly like upstream `Link.accept`.
pub async fn accept_handshake(
    static_pair: KeyPair,
    home: &HomeIdentity,
    rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    authenticate: &dyn Authenticate,
) -> Result<(String, String, Rekeying), Refused> {
    accept_handshake_until(
        static_pair,
        home,
        rx,
        tx,
        authenticate,
        tokio::time::Instant::now() + DEADLINE,
    )
    .await
}

/// `accept_handshake` under an explicit shared deadline (upstream:
/// handshake and the following hello read share one DEADLINE), so
/// the caller can keep reading the hello with the remaining budget.
pub async fn accept_handshake_until(
    static_pair: KeyPair,
    home: &HomeIdentity,
    rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    authenticate: &dyn Authenticate,
    deadline: tokio::time::Instant,
) -> Result<(String, String, Rekeying), Refused> {
    let run = async {
        let mut noise = Handshake::new(false, PROLOGUE, static_pair, None).map_err(|_| Refused)?;
        // Message 1: worker ephemeral (32 bytes).
        let first = timed_receive(rx, FIRST, deadline).await?;
        noise.read(&first).map_err(|_| Refused)?;
        let h1 = noise.hash().ok_or(Refused)?;
        let _ = h1;
        // Message 2: home ephemeral + encrypted static + encrypted
        // (home key || signature(HOME || home static || h1)).
        let mut payload = home.public_key().to_vec();
        let mut signed = HOME_PREFIX.to_vec();
        // Upstream: sign(HOME || local.publicKey || h1) where `local`
        // is the Noise static pair (not the Ed25519 identity key).
        signed.extend_from_slice(&noise.local_static_public());
        signed.extend_from_slice(&noise.hash().ok_or(Refused)?);
        payload.extend_from_slice(&home.sign(&signed));
        let second = noise.write(&payload).map_err(|_| Refused)?;
        timed_send(tx, second, deadline).await?;
        let h2 = noise.hash().ok_or(Refused)?;
        // Message 3: worker static (encrypted) + encrypted payload
        // (worker key || sig(MACHINE || worker static || h2) || flag || secret).
        let third = timed_receive(rx, THIRD, deadline).await?;
        let payload = noise.read(&third).map_err(|_| Refused)?;
        if payload.len() != KEY_LEN + SIGNATURE_LEN + 1 + KEY_LEN {
            return Err(Refused);
        }
        let key: [u8; KEY_LEN] = payload[..KEY_LEN].try_into().map_err(|_| Refused)?;
        let signature = &payload[KEY_LEN..KEY_LEN + SIGNATURE_LEN];
        let remote_static = noise.remote_static().ok_or(Refused)?;
        let mut signed = MACHINE_PREFIX.to_vec();
        signed.extend_from_slice(&remote_static);
        signed.extend_from_slice(&h2);
        if !verify_signature(&key, &signed, signature) {
            return Err(Refused);
        }
        let flag = payload[KEY_LEN + SIGNATURE_LEN];
        let secret: [u8; KEY_LEN] = payload[KEY_LEN + SIGNATURE_LEN + 1..]
            .try_into()
            .map_err(|_| Refused)?;
        if flag > 1 || (flag == 0 && !same(&secret, &[0u8; KEY_LEN])) {
            return Err(Refused);
        }
        let machine = authenticate.authenticate(key, flag == 1, secret).await?;
        let transport = noise.split().map_err(|_| Refused)?;
        let mut ciphers = Rekeying::new(transport, REKEY_INTERVAL);
        let welcome = ciphers
            .encrypt(welcome_name(&machine).as_bytes())
            .map_err(|_| Refused)?;
        timed_send(tx, welcome, deadline).await?;
        let key_b64 = b64url_encode(&key);
        Ok((machine, key_b64, ciphers))
    };
    match tokio::time::timeout_at(deadline, run).await {
        Ok(result) => result,
        Err(_) => Err(Refused),
    }
}

// ---------------------------------------------------------------------------
// Resumable link state (upstream Link.Resumable / Link.resume)

/// What `resume` needs to carry on a link `serve` was serving, with no
/// handshake and no hello (upstream `Link.Resumable`): the machine
/// the handshake proved, the hello the driver is given, and both
/// ciphers as they stand. The transport inside is a live key and
/// nonce: whoever holds it must keep a single copy in use.
#[derive(Clone, Debug, PartialEq)]
pub struct Resumable {
    pub machine: String,
    pub hello: Value,
    /// Worker key the handshake proved, base64url (absent in states
    /// saved before it was carried).
    pub key: Option<String>,
    /// Cipher snapshots: (key, next nonce) for each direction.
    pub send: crate::machine_noise::CipherSnapshot,
    pub receive: crate::machine_noise::CipherSnapshot,
    /// Present on protocol 4 (`mux-v1`) links so a restored link
    /// restores channel 1 credits and channel IDs.
    pub mux: Option<crate::machine_mux::ResumableState>,
}

fn cipher_snapshot_json(snapshot: &crate::machine_noise::CipherSnapshot) -> Value {
    json!({"key": b64url_encode(&snapshot.0), "nonce": snapshot.1.to_string()})
}

fn cipher_snapshot_from_json(value: &Value) -> Option<crate::machine_noise::CipherSnapshot> {
    let key = value.get("key").and_then(Value::as_str)?;
    let key: [u8; KEY_LEN] = b64url_decode(key)?.try_into().ok()?;
    let nonce = value
        .get("nonce")
        .and_then(|nonce| {
            nonce
                .as_str()
                .map(str::to_string)
                .or_else(|| nonce.as_u64().map(|number| number.to_string()))
        })?
        .parse::<u64>()
        .ok()?;
    Some((key, nonce))
}

fn mux_state_json(state: &crate::machine_mux::ResumableState) -> Value {
    json!({
        "cs": state.control_send_credit,
        "cr": state.control_recv_credit,
        "cc": state.control_consumed,
        "cw": state.control_window,
        "nc": state.next_channel_id,
        "lr": state.last_remote_channel_id,
        "mb": state.peer_max_bulk_payload,
        "ps": state.peer_settings_received,
    })
}

fn mux_state_from_json(value: &Value) -> Option<crate::machine_mux::ResumableState> {
    let number = |key: &str| value.get(key).and_then(Value::as_u64).map(|n| n as u32);
    Some(crate::machine_mux::ResumableState {
        control_send_credit: number("cs")?,
        control_recv_credit: number("cr")?,
        control_consumed: number("cc")?,
        control_window: number("cw")?,
        next_channel_id: number("nc")?,
        last_remote_channel_id: number("lr")?,
        peer_max_bulk_payload: number("mb")?,
        peer_settings_received: value.get("ps").and_then(Value::as_bool)?,
    })
}

impl Resumable {
    /// Wire/JSON form for a durable attachment (upstream Resumable
    /// schema: key base64url, nonce decimal string, mux `cs/cr/cc/
    /// cw/nc/lr/mb/ps`).
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "machine": self.machine,
            "hello": self.hello,
            "transport": {
                "send": cipher_snapshot_json(&self.send),
                "receive": cipher_snapshot_json(&self.receive),
            },
        });
        if let Some(key) = &self.key {
            value["key"] = json!(key);
        }
        if let Some(mux) = &self.mux {
            value["mux"] = mux_state_json(mux);
        }
        value
    }

    /// Inverse of `to_json`; `None` for any missing/malformed field.
    pub fn from_json(value: &Value) -> Option<Self> {
        let machine = value.get("machine").and_then(Value::as_str)?.to_string();
        let hello = value.get("hello")?.clone();
        if !hello.is_object() {
            return None;
        }
        let transport = value.get("transport")?;
        let send = cipher_snapshot_from_json(transport.get("send")?)?;
        let receive = cipher_snapshot_from_json(transport.get("receive")?)?;
        let key = match value.get("key") {
            Some(Value::Null) | None => None,
            Some(Value::String(key)) => Some(key.clone()),
            Some(_) => return None,
        };
        let mux = match value.get("mux") {
            Some(Value::Null) | None => None,
            Some(mux) => Some(mux_state_from_json(mux)?),
        };
        Some(Self {
            machine,
            hello,
            key,
            send,
            receive,
            mux,
        })
    }
}

/// Carries on a link from a saved state (upstream `Link.resume`
/// cipher part): restores the transport, continues each direction's
/// rekey count from its nonce modulo `interval`, and refuses a
/// protocol-4 state without its mux resumable state (upstream
/// `state.hello.protocol === 4 && !state.mux` → Refused; a refused
/// state would otherwise lose channel-1 credits/IDs silently) and
/// any unusable cipher snapshot. The caller skips the handshake and
/// hello entirely and opens the link with the restored ciphers and
/// `state.mux` as the mux session's initial state.
pub fn resume_ciphers(state: &Resumable, interval: u64) -> Result<Rekeying, Refused> {
    let protocol = state.hello.get("protocol").and_then(Value::as_i64);
    if protocol == Some(4) && state.mux.is_none() {
        return Err(Refused);
    }
    let transport =
        crate::machine_noise::restore_transport(state.send, state.receive).map_err(|_| Refused)?;
    let modulo = |count: u64| if interval > 0 { count % interval } else { 0 };
    Ok(Rekeying::resumed(
        transport,
        interval,
        modulo(state.send.1),
        modulo(state.receive.1),
    ))
}

// ---------------------------------------------------------------------------
// Hello parsing (upstream Link.parseHello)

#[derive(Debug, Clone, PartialEq)]
pub enum HelloVerdict {
    Accepted(Value),
    RejectedProtocolMismatch { worker: i64 },
    RejectedUnreadable,
}

/// Parses the worker's first framed message. Protocol outside
/// [MIN, MAX] is a mismatch (hello-refused hint applies); any other
/// undecodable shape is unreadable.
pub fn parse_hello(bytes: &[u8]) -> HelloVerdict {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return HelloVerdict::RejectedUnreadable;
    };
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        return HelloVerdict::RejectedUnreadable;
    };
    if message.get("type").and_then(Value::as_str) != Some("hello") {
        return HelloVerdict::RejectedUnreadable;
    }
    let Some(protocol) = message.get("protocol").and_then(Value::as_i64) else {
        return HelloVerdict::RejectedUnreadable;
    };
    if !(PROTOCOL_MIN..=PROTOCOL_KNOWN_MAX).contains(&protocol) {
        return HelloVerdict::RejectedProtocolMismatch { worker: protocol };
    }
    if !valid_hello_shape(&message) {
        return HelloVerdict::RejectedUnreadable;
    }
    HelloVerdict::Accepted(message)
}

fn valid_hello_shape(message: &Value) -> bool {
    // Upstream Hello is a Schema decode: strings may be empty; only
    // types and the home pattern are enforced.
    let required = ["os", "arch", "home", "instance"];
    for key in required {
        if message.get(key).and_then(Value::as_str).is_none() {
            return false;
        }
    }
    let home = message.get("home").and_then(Value::as_str).unwrap_or("");
    let home_ok = home.starts_with('/')
        || (home.len() >= 3
            && home.as_bytes()[1] == b':'
            && home.as_bytes()[0].is_ascii_alphabetic()
            && matches!(home.as_bytes()[2], b'\\' | b'/'))
        || (home.starts_with("\\\\") && home[2..].contains(['\\', '/']))
        || (home.starts_with("//") && home[2..].contains('/'));
    if !home_ok {
        return false;
    }
    if let Some(shell) = message.get("shell")
        && !shell.is_string()
    {
        return false;
    }
    if let Some(links) = message.get("links")
        && !links
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item.is_string()))
    {
        return false;
    }
    if let Some(capabilities) = message.get("capabilities")
        && !capabilities
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item.is_string()))
    {
        return false;
    }
    let Some(processes) = message.get("processes").and_then(Value::as_array) else {
        return false;
    };
    processes.iter().all(|process| {
        let non_negative = |key: &str| {
            process
                .get(key)
                .and_then(Value::as_i64)
                .is_some_and(|value| value >= 0)
        };
        if process.get("id").and_then(Value::as_str).is_none()
            || !non_negative("pid")
            || !non_negative("bytes")
        {
            return false;
        }
        match process.get("state").and_then(Value::as_str) {
            Some("running") => true,
            Some("exited") => {
                let code = process.get("code");
                let signal = process.get("signal");
                (code.is_some_and(Value::is_i64) && signal.is_none())
                    || (code.is_some_and(Value::is_null) && signal.is_some_and(Value::is_string))
            }
            _ => false,
        }
    })
}

// ---------------------------------------------------------------------------
// Connection registry (one current live link per machine, plus
// superseded links draining make-before-break)

/// Dynamic transport description (upstream `Machine.Connection.describe`):
/// read on demand so route changes (direct/relayed, RTT) reflect in the
/// next machine list.
pub type ConnectionDescribe = Arc<dyn Fn() -> Value + Send + Sync>;

pub struct MachineConnection {
    /// Unique per-connection identity (upstream Link identity):
    /// registry, draining, and pending-RPC tagging key on it.
    pub id: u64,
    pub machine: String,
    pub hello: Value,
    pub key_b64: String,
    /// Outbound wire messages (JSON values) to the worker.
    pub outbox: tokio::sync::mpsc::UnboundedSender<Value>,
    pub abort: tokio::task::AbortHandle,
    /// Protocol-4 mux session (dynamic bulk channels, snapshots).
    /// `None` for protocol-3 links.
    pub mux: Option<Arc<crate::machine_mux::MuxSession>>,
    /// Peer links up on this connection (hello links plus accepted
    /// `peer-accept`/`peer-connect`, minus closed ones).
    pub links: Mutex<std::collections::HashSet<String>>,
    /// Optional carrier description (Iroh route); `None` for WebSocket
    /// workers, which report no `connection` field.
    pub describe: Option<ConnectionDescribe>,
}

impl MachineConnection {
    pub fn add_link(&self, link: &str) {
        self.links
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(link.to_string());
    }

    pub fn remove_link(&self, link: &str) {
        self.links
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(link);
    }

    pub fn has_link(&self, link: &str) -> bool {
        self.links
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(link)
    }

    pub fn links_snapshot(&self) -> Vec<String> {
        self.links
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

static CONNECTIONS: OnceLock<Mutex<HashMap<String, Arc<MachineConnection>>>> = OnceLock::new();

fn connections() -> &'static Mutex<HashMap<String, Arc<MachineConnection>>> {
    CONNECTIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// Fresh unique connection id (see `MachineConnection::id`).
pub fn next_connection_id() -> u64 {
    NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed)
}

/// Swaps in a live connection without touching the previous one,
/// returning it. The caller decides the previous link's fate
/// (upstream driver `connect`: lose immediately, or drain it
/// make-before-break while its pending replies land).
pub fn swap_connection(connection: Arc<MachineConnection>) -> Option<Arc<MachineConnection>> {
    connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(connection.machine.clone(), connection)
}

/// Registers a live connection, aborting any previous one for the
/// machine (upstream: a reconnect supersedes the old link).
pub fn register_connection(connection: Arc<MachineConnection>) {
    if let Some(previous) = swap_connection(connection) {
        previous.abort.abort();
    }
}

pub fn unregister_connection(machine: &str, key_b64: &str) {
    let mut map = connections().lock().unwrap_or_else(|p| p.into_inner());
    if map
        .get(machine)
        .is_some_and(|connection| connection.key_b64 == key_b64)
    {
        map.remove(machine);
    }
}

/// Removes the registration only if it still points at this exact
/// connection (a superseded link ending must never unregister the
/// connection that replaced it, even under the same worker key).
pub fn unregister_connection_for(connection: &MachineConnection) {
    let mut map = connections().lock().unwrap_or_else(|p| p.into_inner());
    if map
        .get(&connection.machine)
        .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), connection))
    {
        map.remove(&connection.machine);
    }
}

/// Whether this connection is the machine's current live link.
pub fn is_current_connection(connection: &MachineConnection) -> bool {
    connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&connection.machine)
        .is_some_and(|current| std::ptr::eq(Arc::as_ptr(current), connection))
}

static DRAINING: OnceLock<Mutex<HashMap<String, Vec<Arc<MachineConnection>>>>> = OnceLock::new();

fn draining_connections() -> &'static Mutex<HashMap<String, Vec<Arc<MachineConnection>>>> {
    DRAINING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Marks a superseded same-instance link as draining (upstream
/// driver `draining` set): it keeps receiving until its pending
/// settles or the drain grace expires, then it is lost.
pub fn mark_draining(connection: Arc<MachineConnection>) {
    let mut map = draining_connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let entry = map.entry(connection.machine.clone()).or_default();
    if !entry.iter().any(|current| current.id == connection.id) {
        entry.push(connection);
    }
}

/// Whether this connection is currently draining for its machine.
pub fn is_draining_connection(connection: &MachineConnection) -> bool {
    let map = draining_connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.get(&connection.machine)
        .is_some_and(|entry| entry.iter().any(|current| current.id == connection.id))
}

/// Removes and returns every draining connection for a machine
/// (upstream restarted-instance `lose` of all draining links).
pub fn take_draining_connections(machine: &str) -> Vec<Arc<MachineConnection>> {
    draining_connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(machine)
        .unwrap_or_default()
}

/// Ends a draining link: drops it from the draining set and aborts
/// its writer (upstream `lose` for a drained link). Idempotent.
pub fn finish_draining_connection(connection: &MachineConnection) {
    if let Ok(mut map) = draining_connections().lock()
        && let Some(entry) = map.get_mut(&connection.machine)
    {
        entry.retain(|current| current.id != connection.id);
        if entry.is_empty() {
            map.remove(&connection.machine);
        }
    }
    connection.abort.abort();
}

pub fn live_connection(machine: &str) -> Option<Arc<MachineConnection>> {
    connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(machine)
        .cloned()
}

/// Renders `Machine.Info.status` for a machine (upstream Status
/// union): live hello → online; last refusal → incompatible;
/// paired → offline; else unpaired.
pub fn machine_status(machine: &str, paired: bool, incompatible: Option<Value>) -> Value {
    if let Some(connection) = live_connection(machine) {
        let hello = &connection.hello;
        let mut status = serde_json::Map::new();
        status.insert("type".to_string(), json!("online"));
        status.insert(
            "os".to_string(),
            json!(hello.get("os").and_then(Value::as_str).unwrap_or_default()),
        );
        status.insert(
            "arch".to_string(),
            json!(
                hello
                    .get("arch")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ),
        );
        if let Some(version) = hello.get("version").and_then(Value::as_str) {
            status.insert("version".to_string(), json!(version));
        }
        if let Some(describe) = &connection.describe {
            status.insert("connection".to_string(), describe());
        }
        return Value::Object(status);
    }
    if let Some(reason) = incompatible {
        return json!({"type": "incompatible", "reason": reason});
    }
    if paired {
        json!({"type": "offline"})
    } else {
        json!({"type": "unpaired"})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_noise;

    fn test_home() -> HomeIdentity {
        HomeIdentity {
            signing: ed25519_dalek::SigningKey::from_bytes(&[4u8; 32]),
            seed: [4u8; 32],
        }
    }

    #[test]
    fn join_round_trip_and_strictness() {
        let value = JoinValue {
            home: [1u8; 32],
            secret: [2u8; 32],
            expires: 1_700_000_000_000,
            reach: vec![json!({"type": "url", "url": "https://relay.example.com"})],
        };
        let encoded = encode_join(&value);
        assert!(encoded.starts_with("ocjoin_"));
        let decoded = decode_join(&encoded).expect("decoded");
        assert_eq!(decoded.home, [1u8; 32]);
        assert_eq!(decoded.secret, [2u8; 32]);
        assert_eq!(decoded.expires, 1_700_000_000_000);
        assert_eq!(decoded.reach.len(), 1);
        assert!(decode_join("ocjoin_!!!").is_none());
        assert!(decode_join("nope").is_none());
        let long = format!("ocjoin_{}", "a".repeat(JOIN_MAX_LENGTH));
        assert!(decode_join(&long).is_none());
    }

    #[test]
    fn welcome_name_slugifies() {
        assert_eq!(welcome_name("gpu-box"), "gpu-box");
        assert_eq!(welcome_name("GPU Box"), "gpu-box");
        assert_eq!(welcome_name("9lives"), "w-9lives");
        assert_eq!(welcome_name("!!!"), "w----");
        assert_eq!(welcome_name(""), "w-");
    }

    #[test]
    fn hello_parsing_verdicts() {
        let hello = json!({
            "type": "hello", "protocol": 3, "os": "darwin", "arch": "arm64",
            "home": "/Users/x", "instance": "i1", "processes": [],
        });
        assert!(matches!(
            parse_hello(hello.to_string().as_bytes()),
            HelloVerdict::Accepted(_)
        ));
        let v4 = json!({
            "type": "hello", "protocol": 4, "os": "darwin", "arch": "arm64",
            "home": "/Users/x", "instance": "i1", "processes": [],
        });
        assert!(matches!(
            parse_hello(v4.to_string().as_bytes()),
            HelloVerdict::Accepted(_)
        ));
        let v9 = json!({"type": "hello", "protocol": 9});
        assert_eq!(
            parse_hello(v9.to_string().as_bytes()),
            HelloVerdict::RejectedProtocolMismatch { worker: 9 }
        );
        assert_eq!(parse_hello(b"not json"), HelloVerdict::RejectedUnreadable);
        assert_eq!(parse_hello(b"{}"), HelloVerdict::RejectedUnreadable);
    }

    #[tokio::test]
    async fn accept_handshake_until_refuses_past_deadline() {
        let home = test_home();
        let static_pair = machine_noise::key_pair(&[31u8; 32]).unwrap();
        let (_tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let (server_tx, _server_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let past = tokio::time::Instant::now() - std::time::Duration::from_millis(1);
        let outcome = accept_handshake_until(
            static_pair,
            &home,
            &mut rx,
            &server_tx,
            &|_key, _has_secret, _secret| async move { Err(Refused) },
            past,
        )
        .await;
        assert!(outcome.is_err(), "past deadline refuses at once");
    }

    #[tokio::test]
    async fn handshake_and_frames_round_trip() {
        // Worker (initiator) side simulated with the same Noise impl:
        // a full XX exchange must produce matching transports, then
        // framed JSON both ways.
        let home = test_home();
        let home_static_ed = home.public_key();
        let responder_static = machine_noise::key_pair(&[21u8; 32]).unwrap();
        let worker_identity = ed25519_dalek::SigningKey::from_bytes(&[6u8; 32]);
        let worker_key = worker_identity.verifying_key().to_bytes();
        let (ctrl_tx, mut server_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let (server_tx, mut worker_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);

        let server_task = tokio::spawn(async move {
            accept_handshake(
                responder_static,
                &home,
                &mut server_rx,
                &server_tx,
                &|key, has_secret, _secret| async move {
                    if key == worker_key && has_secret {
                        Ok("gpu-box".to_string())
                    } else {
                        Err(Refused)
                    }
                },
            )
            .await
        });

        // Worker dial.
        let worker_static = machine_noise::key_pair(&[22u8; 32]).unwrap();
        let mut noise = Handshake::new(true, PROLOGUE, worker_static.clone(), None).unwrap();
        let m1 = noise.write(&[]).unwrap();
        ctrl_tx.send(m1).await.unwrap();
        let m2 = worker_rx.recv().await.unwrap();
        let payload2 = noise.read(&m2).unwrap();
        assert_eq!(&payload2[..32], &home_static_ed[..]);
        // Signature proof is verified server-side in this test (worker
        // key equality checked here; full XX mutual proof is exercised
        // by the server's verify_signature + round-trip below).
        let mut msg3_payload = worker_key.to_vec();
        {
            use ed25519_dalek::Signer as _;
            let mut signed = MACHINE_PREFIX.to_vec();
            signed.extend_from_slice(&worker_static.public);
            signed.extend_from_slice(&noise.hash().unwrap());
            msg3_payload.extend_from_slice(&worker_identity.sign(&signed).to_bytes());
        }
        msg3_payload.push(1u8); // has secret
        msg3_payload.extend_from_slice(&[9u8; 32]);
        let m3 = noise.write(&msg3_payload).unwrap();
        ctrl_tx.send(m3).await.unwrap();
        let transport = noise.split().unwrap();
        let mut worker_ciphers = Rekeying::new(transport, REKEY_INTERVAL);
        let welcome_frame = worker_rx.recv().await.unwrap();
        let welcome = worker_ciphers.decrypt(&welcome_frame).unwrap();
        assert_eq!(welcome, b"gpu-box");

        let (machine, key_b64, server_ciphers) = server_task.await.unwrap().unwrap();
        assert_eq!(machine, "gpu-box");
        assert_eq!(key_b64, b64url_encode(&worker_key));

        // Framed JSON: worker -> home.
        let frames = frame_message(br#"{"type":"hello"}"#, &mut worker_ciphers).unwrap();
        let mut home_cipher = server_ciphers;
        let buffer: std::collections::VecDeque<Vec<u8>> = frames.into();
        let queue = std::sync::Arc::new(std::sync::Mutex::new(buffer));
        let got = read_message(&mut home_cipher, || {
            let queue = queue.clone();
            async move { queue.lock().unwrap().pop_front() }
        })
        .await
        .unwrap();
        assert_eq!(got, br#"{"type":"hello"}"#);
    }

    #[test]
    fn resume_ciphers_restores_transport_and_rekey_counts() {
        // A real directional pair: home sends key [7;32], receives
        // [9;32]. Peer is the mirror. 3 messages pass; snapshots are
        // taken at nonce 3 and resume with count 3; messages 4..8
        // (message 4 crosses the rekey boundary at interval 4) stay
        // readable both ways, so both sides derived the same rekeyed
        // keys from the snapshotted state.
        let make_home =
            || crate::machine_noise::restore_transport(([7u8; 32], 0), ([9u8; 32], 0)).unwrap();
        let make_peer =
            || crate::machine_noise::restore_transport(([9u8; 32], 0), ([7u8; 32], 0)).unwrap();
        let mut home = Rekeying::new(make_home(), 4);
        let mut peer = Rekeying::new(make_peer(), 4);
        for step in 0..3u8 {
            let frame = home.encrypt(&[step]).unwrap();
            assert_eq!(peer.decrypt(&frame).unwrap(), vec![step]);
        }
        let (home_send, home_receive) = home.transport_snapshot().unwrap();
        let (peer_send, peer_receive) = peer.transport_snapshot().unwrap();
        let home_state = Resumable {
            machine: "gpu-box".to_string(),
            hello: serde_json::json!({"type": "hello", "protocol": 3}),
            key: Some("a2V5".to_string()),
            send: home_send,
            receive: home_receive,
            mux: None,
        };
        let peer_state = Resumable {
            machine: "gpu-box".to_string(),
            hello: serde_json::json!({"type": "hello", "protocol": 3}),
            key: None,
            send: peer_send,
            receive: peer_receive,
            mux: None,
        };
        // State survives the JSON attachment form unchanged.
        let home_state = Resumable::from_json(&home_state.to_json()).unwrap();
        let peer_state = Resumable::from_json(&peer_state.to_json()).unwrap();
        let mut home = resume_ciphers(&home_state, 4).unwrap();
        let mut peer = resume_ciphers(&peer_state, 4).unwrap();
        for step in 3..8u8 {
            let frame = home.encrypt(&[step]).unwrap();
            assert_eq!(peer.decrypt(&frame).unwrap(), vec![step]);
            let back = peer.encrypt(&[step]).unwrap();
            assert_eq!(home.decrypt(&back).unwrap(), vec![step]);
        }
    }

    #[test]
    fn resume_refuses_v4_without_mux_and_bad_snapshots() {
        let base = Resumable {
            machine: "gpu-box".to_string(),
            hello: serde_json::json!({"type": "hello", "protocol": 3}),
            key: None,
            send: ([1u8; 32], 5),
            receive: ([2u8; 32], 7),
            mux: None,
        };
        // Protocol 4 needs the mux resumable state.
        let mut v4 = base.clone();
        v4.hello = serde_json::json!({"type": "hello", "protocol": 4});
        assert!(resume_ciphers(&v4, REKEY_INTERVAL).is_err());
        // With mux state it resumes and the state survives JSON.
        let v4_ok = Resumable {
            mux: Some(crate::machine_mux::ResumableState {
                control_send_credit: 10,
                control_recv_credit: 11,
                control_consumed: 12,
                control_window: 13,
                next_channel_id: 2,
                last_remote_channel_id: 0,
                peer_max_bulk_payload: 1024,
                peer_settings_received: true,
            }),
            ..v4
        };
        let rounded = Resumable::from_json(&v4_ok.to_json()).unwrap();
        assert_eq!(rounded, v4_ok, "mux state survives JSON");
        assert!(resume_ciphers(&rounded, REKEY_INTERVAL).is_ok());
        // An exhausted nonce snapshot is not a usable cipher.
        let mut exhausted = base.clone();
        exhausted.send = ([1u8; 32], u64::MAX);
        assert!(resume_ciphers(&exhausted, REKEY_INTERVAL).is_err());
        // JSON rejects malformed shapes.
        assert!(Resumable::from_json(&serde_json::json!({"machine": "x"})).is_none());
    }
}
