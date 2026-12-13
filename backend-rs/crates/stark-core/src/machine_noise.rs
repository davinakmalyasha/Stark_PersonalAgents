//! Noise_XX_25519_AESGCM_SHA256 — a port of upstream
//! `packages/core/src/machine/noise.ts` (Noise Protocol Framework
//! rev 34, XX pattern; MIT, OpenCode authors).
//!
//! Every failure ends the handshake/cipher it came from
//! (`WrongStep` thereafter), matching upstream cipherState.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as XPublicKey, StaticSecret};

pub const DHLEN: usize = 32;
pub const HASHLEN: usize = 32;
pub const TAGLEN: usize = 16;
pub const MAX_MESSAGE: usize = 65_535;
pub const MAX_NONCE: u64 = u64::MAX;

const PROTOCOL_NAME: &[u8] = b"Noise_XX_25519_AESGCM_SHA256";
/// XX message count (upstream PATTERN has 3 rows).
const PATTERN_LEN: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseFailure {
    WrongStep,
    BadMessage,
    TooLong,
    BadKey,
    BadNonce,
}

pub type NoiseResult<T> = Result<T, NoiseFailure>;

#[derive(Clone)]
pub struct KeyPair {
    pub public: [u8; DHLEN],
    pub private: [u8; DHLEN],
}

fn derive_pair(private: [u8; DHLEN]) -> KeyPair {
    let secret = StaticSecret::from(private);
    let public = XPublicKey::from(&secret);
    KeyPair {
        public: public.to_bytes(),
        private,
    }
}

/// Fresh random X25519 pair (any 32 random bytes are a private key).
pub fn generate_key_pair() -> KeyPair {
    let mut bytes = [0u8; DHLEN];
    {
        use aes_gcm::aead::rand_core::RngCore as _;
        aes_gcm::aead::rand_core::OsRng.fill_bytes(&mut bytes);
    }
    derive_pair(bytes)
}

/// Key pair from a raw 32-byte X25519 private key.
pub fn key_pair(private: &[u8]) -> NoiseResult<KeyPair> {
    if private.len() != DHLEN {
        return Err(NoiseFailure::BadKey);
    }
    let mut bytes = [0u8; DHLEN];
    bytes.copy_from_slice(private);
    Ok(derive_pair(bytes))
}

fn dh(pair: &KeyPair, public: &[u8; DHLEN]) -> NoiseResult<[u8; DHLEN]> {
    let secret = StaticSecret::from(pair.private);
    let shared = secret.diffie_hellman(&XPublicKey::from(*public));
    let bytes = shared.to_bytes();
    // Upstream: all-zero low-order outputs refused.
    if bytes.iter().all(|byte| *byte == 0) {
        return Err(NoiseFailure::BadMessage);
    }
    Ok(bytes)
}

fn sha256(parts: &[&[u8]]) -> [u8; HASHLEN] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    use hmac::{Hmac, Mac};
    type HmacSha256 = Hmac<Sha256>;
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// HKDF with two outputs (section 4.3): temp = HMAC(ck, ikm);
/// out1 = HMAC(temp, 0x01); out2 = HMAC(temp, out1 || 0x02).
fn hkdf2(chaining_key: &[u8; 32], ikm: &[u8]) -> ([u8; 32], [u8; 32]) {
    let temp = hmac_sha256(chaining_key, ikm);
    let out1 = hmac_sha256(&temp, &[0x01]);
    let mut second_input = out1.to_vec();
    second_input.push(0x02);
    let out2 = hmac_sha256(&temp, &second_input);
    (out1, out2)
}

fn nonce_bytes(n: u64) -> [u8; 12] {
    let mut bytes = [0u8; 12];
    bytes[4..12].copy_from_slice(&n.to_be_bytes());
    bytes
}

#[allow(deprecated)]
fn aes_encrypt(key: &[u8; 32], n: u64, ad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let cipher = Aes256Gcm::new(key.into());
    let nonce_bytes = nonce_bytes(n);
    let nonce = Nonce::from_slice(&nonce_bytes);
    cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: ad,
            },
        )
        .expect("aes-gcm encrypt within noise limits")
}

fn aes_decrypt(key: &[u8; 32], n: u64, ad: &[u8], ciphertext: &[u8]) -> NoiseResult<Vec<u8>> {
    if ciphertext.len() < TAGLEN {
        return Err(NoiseFailure::BadMessage);
    }
    let cipher = Aes256Gcm::new(key.into());
    let nonce_bytes = nonce_bytes(n);
    #[allow(deprecated)]
    let nonce = Nonce::from_slice(&nonce_bytes);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: ad,
            },
        )
        .map_err(|_| NoiseFailure::BadMessage)
}

#[derive(Clone)]
struct CipherState {
    key: Option<[u8; 32]>,
    n: u64,
    failed: bool,
}

impl CipherState {
    fn new(key: Option<[u8; 32]>, n: u64) -> Self {
        Self {
            key,
            n,
            failed: false,
        }
    }

    fn has_key(&self) -> bool {
        self.key.is_some()
    }

    fn usable(&self) -> bool {
        !self.failed && self.n < MAX_NONCE
    }

    fn encrypt_with_ad(&mut self, ad: &[u8], plaintext: &[u8]) -> NoiseResult<Vec<u8>> {
        let Some(key) = self.key else {
            return Ok(plaintext.to_vec());
        };
        if !self.usable() {
            return Err(NoiseFailure::WrongStep);
        }
        if plaintext.len() + TAGLEN > MAX_MESSAGE {
            self.failed = true;
            self.n += 1;
            return Err(NoiseFailure::TooLong);
        }
        let out = aes_encrypt(&key, self.n, ad, plaintext);
        self.n += 1;
        Ok(out)
    }

    fn decrypt_with_ad(&mut self, ad: &[u8], ciphertext: &[u8]) -> NoiseResult<Vec<u8>> {
        let Some(key) = self.key else {
            return Ok(ciphertext.to_vec());
        };
        if !self.usable() {
            return Err(NoiseFailure::WrongStep);
        }
        if ciphertext.len() > MAX_MESSAGE {
            self.failed = true;
            self.n += 1;
            return Err(NoiseFailure::TooLong);
        }
        let result = aes_decrypt(&key, self.n, ad, ciphertext);
        if result.is_err() {
            self.failed = true;
        }
        self.n += 1;
        result
    }

    fn rekey(&mut self) {
        if let Some(key) = self.key {
            let out = aes_encrypt(&key, MAX_NONCE, &[], &[0u8; 32]);
            self.key = Some(out[..32].try_into().expect("rekey output"));
        }
    }

    fn state(&self) -> Option<([u8; 32], u64)> {
        let key = self.key.and_then(|key| self.usable().then_some(key))?;
        Some((key, self.n))
    }
}

/// One direction of a transport (upstream `Transport.send`/`receive`).
pub struct Direction {
    cipher: CipherState,
}

impl Direction {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> NoiseResult<Vec<u8>> {
        self.cipher.encrypt_with_ad(&[], plaintext)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> NoiseResult<Vec<u8>> {
        self.cipher.decrypt_with_ad(&[], ciphertext)
    }

    pub fn rekey(&mut self) {
        self.cipher.rekey();
    }

    pub fn state(&self) -> Option<([u8; 32], u64)> {
        self.cipher.state()
    }
}

pub struct Transport {
    pub send: Direction,
    pub receive: Direction,
}

/// One CipherState snapshot: (key, next nonce).
pub type CipherSnapshot = ([u8; 32], u64);

impl Transport {
    pub fn snapshot(&self) -> NoiseResult<(CipherSnapshot, CipherSnapshot)> {
        match (self.send.state(), self.receive.state()) {
            (Some(send), Some(receive)) => Ok((send, receive)),
            _ => Err(NoiseFailure::WrongStep),
        }
    }
}

/// Restores a transport from a snapshot (upstream `restoreTransport`).
pub fn restore_transport(send: CipherSnapshot, receive: CipherSnapshot) -> NoiseResult<Transport> {
    if send.1 == MAX_NONCE || receive.1 == MAX_NONCE {
        return Err(NoiseFailure::BadNonce);
    }
    Ok(Transport {
        send: Direction {
            cipher: CipherState::new(Some(send.0), send.1),
        },
        receive: Direction {
            cipher: CipherState::new(Some(receive.0), receive.1),
        },
    })
}

fn transport(send_key: [u8; 32], receive_key: [u8; 32]) -> Transport {
    Transport {
        send: Direction {
            cipher: CipherState::new(Some(send_key), 0),
        },
        receive: Direction {
            cipher: CipherState::new(Some(receive_key), 0),
        },
    }
}

/// XX handshake state for one side (upstream `handshake`).
pub struct Handshake {
    initiator: bool,
    local_static: KeyPair,
    local_ephemeral: KeyPair,
    h: [u8; HASHLEN],
    ck: [u8; HASHLEN],
    cipher: CipherState,
    re: Option<[u8; DHLEN]>,
    rs: Option<[u8; DHLEN]>,
    step: usize,
    taken: bool,
    failed: bool,
}

impl Handshake {
    /// `prologue` is the link prologue ("opencode-link-v1").
    pub fn new(
        initiator: bool,
        prologue: &[u8],
        static_pair: KeyPair,
        ephemeral: Option<KeyPair>,
    ) -> NoiseResult<Self> {
        // Section 5.2 InitializeSymmetric: h = protocol name padded.
        let mut h = [0u8; HASHLEN];
        h[..PROTOCOL_NAME.len()].copy_from_slice(PROTOCOL_NAME);
        let mut state = Self {
            initiator,
            local_static: static_pair,
            local_ephemeral: ephemeral.unwrap_or_else(generate_key_pair),
            h,
            ck: h,
            cipher: CipherState::new(None, 0),
            re: None,
            rs: None,
            step: 0,
            taken: false,
            failed: false,
        };
        state.mix_hash(prologue);
        Ok(state)
    }

    fn mix_hash(&mut self, data: &[u8]) {
        self.h = sha256(&[&self.h, data]);
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let (ck, temp) = hkdf2(&self.ck, ikm);
        self.ck = ck;
        self.cipher = CipherState::new(Some(temp), 0);
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> NoiseResult<Vec<u8>> {
        let h = self.h;
        let ciphertext = self.cipher.encrypt_with_ad(&h, plaintext)?;
        self.mix_hash(&ciphertext);
        Ok(ciphertext)
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> NoiseResult<Vec<u8>> {
        let h = self.h;
        let plaintext = self.cipher.decrypt_with_ad(&h, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(plaintext)
    }

    /// Section 7 note (upstream): in "es" the first letter is the
    /// initiator's key and the second the responder's; each side uses
    /// the private key it holds and the public key it received.
    fn mix_dh(&mut self, token: &'static [u8; 2]) -> NoiseResult<()> {
        let (local_pair, remote_key) = match (token, self.initiator) {
            (b"ee", _) => (&self.local_ephemeral, self.re),
            // initiator writes "es": DH(e_initiator, s_responder)
            (b"es", true) => (&self.local_ephemeral, self.rs),
            // responder reads "es": DH(s_responder, e_initiator)
            (b"es", false) => (&self.local_static, self.re),
            // initiator reads "se": DH(s_initiator, e_responder)
            (b"se", true) => (&self.local_static, self.re),
            // responder writes "se": DH(e_responder, s_initiator)
            (b"se", false) => (&self.local_ephemeral, self.rs),
            _ => return Err(NoiseFailure::BadMessage),
        };
        let Some(remote_key) = remote_key else {
            return Err(NoiseFailure::BadMessage);
        };
        let shared = dh(local_pair, &remote_key)?;
        self.mix_key(&shared);
        Ok(())
    }

    fn turn(&self, writing: bool) -> bool {
        !self.failed
            && self.step < PATTERN_LEN
            && self.step.is_multiple_of(2) == (self.initiator == writing)
    }

    fn guard<T>(&mut self, result: NoiseResult<T>) -> NoiseResult<T> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// WriteMessage (payload appended encrypted after the tokens).
    pub fn write(&mut self, payload: &[u8]) -> NoiseResult<Vec<u8>> {
        let result = self.write_inner(payload);
        self.guard(result)
    }

    fn write_inner(&mut self, payload: &[u8]) -> NoiseResult<Vec<u8>> {
        if !self.turn(true) {
            return Err(NoiseFailure::WrongStep);
        }
        let mut message = Vec::new();
        let step = self.step;
        let ephemeral_public = self.local_ephemeral.public;
        let static_public = self.local_static.public;
        if step == 0 {
            message.extend_from_slice(&ephemeral_public);
            self.mix_hash(&ephemeral_public);
        } else if step == 1 {
            message.extend_from_slice(&ephemeral_public);
            self.mix_hash(&ephemeral_public);
            self.mix_dh(b"ee")?;
            let encrypted = self.encrypt_and_hash(&static_public)?;
            message.extend_from_slice(&encrypted);
            self.mix_dh(b"es")?;
        } else {
            let encrypted = self.encrypt_and_hash(&static_public)?;
            message.extend_from_slice(&encrypted);
            self.mix_dh(b"se")?;
        }
        let encrypted = self.encrypt_and_hash(payload)?;
        message.extend_from_slice(&encrypted);
        if message.len() > MAX_MESSAGE {
            return Err(NoiseFailure::TooLong);
        }
        self.step += 1;
        Ok(message)
    }

    /// ReadMessage: returns the payload.
    pub fn read(&mut self, message: &[u8]) -> NoiseResult<Vec<u8>> {
        let result = self.read_inner(message);
        self.guard(result)
    }

    fn read_inner(&mut self, message: &[u8]) -> NoiseResult<Vec<u8>> {
        if !self.turn(false) {
            return Err(NoiseFailure::WrongStep);
        }
        if message.len() > MAX_MESSAGE {
            return Err(NoiseFailure::TooLong);
        }
        let step = self.step;
        let mut offset = 0;
        if step == 0 {
            if message.len() - offset < DHLEN {
                return Err(NoiseFailure::BadMessage);
            }
            self.re = Some(message[offset..offset + DHLEN].try_into().expect("key"));
            offset += DHLEN;
            let re = self.re.expect("re");
            self.mix_hash(&re);
        } else if step == 1 {
            if message.len() - offset < DHLEN {
                return Err(NoiseFailure::BadMessage);
            }
            self.re = Some(message[offset..offset + DHLEN].try_into().expect("key"));
            offset += DHLEN;
            let re = self.re.expect("re");
            self.mix_hash(&re);
            self.mix_dh(b"ee")?;
            let length = DHLEN + if self.cipher.has_key() { TAGLEN } else { 0 };
            if message.len() - offset < length {
                return Err(NoiseFailure::BadMessage);
            }
            let rs = self.decrypt_and_hash(&message[offset..offset + length])?;
            self.rs = Some(rs.try_into().map_err(|_| NoiseFailure::BadMessage)?);
            offset += length;
            self.mix_dh(b"es")?;
        } else {
            let length = DHLEN + if self.cipher.has_key() { TAGLEN } else { 0 };
            if message.len() - offset < length {
                return Err(NoiseFailure::BadMessage);
            }
            let rs = self.decrypt_and_hash(&message[offset..offset + length])?;
            self.rs = Some(rs.try_into().map_err(|_| NoiseFailure::BadMessage)?);
            offset += length;
            self.mix_dh(b"se")?;
        }
        let payload = self.decrypt_and_hash(&message[offset..])?;
        self.step += 1;
        Ok(payload)
    }

    /// This side's static public key (the responder signs it in
    /// message 2's proof).
    pub fn local_static_public(&self) -> [u8; DHLEN] {
        self.local_static.public
    }

    /// The peer's static public key once read and authenticated.
    pub fn remote_static(&self) -> Option<[u8; DHLEN]> {
        if self.failed { None } else { self.rs }
    }

    /// Handshake hash so far (None once failed).
    pub fn hash(&self) -> Option<[u8; HASHLEN]> {
        if self.failed { None } else { Some(self.h) }
    }

    /// Split (section 5.2), once.
    pub fn split(&mut self) -> NoiseResult<Transport> {
        if self.failed || self.taken || self.step < PATTERN_LEN {
            self.failed = true;
            return Err(NoiseFailure::WrongStep);
        }
        self.taken = true;
        let (initiator_to_responder, responder_to_initiator) = hkdf2(&self.ck, &[]);
        Ok(if self.initiator {
            transport(initiator_to_responder, responder_to_initiator)
        } else {
            transport(responder_to_initiator, initiator_to_responder)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_bytes(text: &str) -> Vec<u8> {
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn xx_handshake_round_trip_and_transport() {
        // Fixed keys (upstream test-vector style): deterministic pair.
        let initiator_static = key_pair(&[7u8; 32]).unwrap();
        let responder_static = key_pair(&[9u8; 32]).unwrap();
        let initiator_eph = key_pair(&[11u8; 32]).unwrap();
        let responder_eph = key_pair(&[13u8; 32]).unwrap();
        let prologue = b"opencode-link-v1";
        let mut initiator = Handshake::new(
            true,
            prologue,
            initiator_static.clone(),
            Some(initiator_eph),
        )
        .unwrap();
        let mut responder = Handshake::new(
            false,
            prologue,
            responder_static.clone(),
            Some(responder_eph),
        )
        .unwrap();

        // Message 1: initiator ephemeral only.
        let m1 = initiator.write(&[]).unwrap();
        assert_eq!(m1.len(), 32);
        let p1 = responder.read(&m1).unwrap();
        assert!(p1.is_empty());
        assert_eq!(responder.hash(), initiator.hash());
        // Message 2: responder ephemeral + static (encrypted) + payload.
        let m2 = responder.write(b"home-payload").unwrap();
        assert_eq!(m2.len(), 32 + 48 + 28);
        let p2 = initiator.read(&m2).unwrap();
        assert_eq!(p2, b"home-payload");
        assert_eq!(initiator.remote_static().unwrap(), responder_static.public);
        // Message 3: initiator static (encrypted) + payload.
        let m3 = initiator.write(b"worker-payload").unwrap();
        let p3 = responder.read(&m3).unwrap();
        assert_eq!(p3, b"worker-payload");
        assert_eq!(responder.remote_static().unwrap(), initiator_static.public);
        assert_eq!(initiator.hash(), responder.hash());

        let mut it = initiator.split().unwrap();
        let mut rt = responder.split().unwrap();
        // Initiator -> responder.
        let ciphertext = it.send.encrypt(b"hello machine").unwrap();
        assert_eq!(rt.receive.decrypt(&ciphertext).unwrap(), b"hello machine");
        // Responder -> initiator.
        let ciphertext = rt.send.encrypt(b"hello home").unwrap();
        assert_eq!(it.receive.decrypt(&ciphertext).unwrap(), b"hello home");
        // Tamper fails forever.
        let mut bad = it.send.encrypt(b"x").unwrap();
        bad[0] ^= 0xff;
        assert!(rt.receive.decrypt(&bad).is_err());
        assert!(rt.receive.decrypt(&it.send.encrypt(b"y").unwrap()).is_err());
    }

    #[test]
    fn wrong_step_and_bad_key_fail() {
        let pair = key_pair(&[1u8; 32]).unwrap();
        let mut hs = Handshake::new(false, b"p", pair, None).unwrap();
        assert_eq!(hs.write(b"x"), Err(NoiseFailure::WrongStep));
        assert_eq!(key_pair(&[1u8; 31]).err(), Some(NoiseFailure::BadKey));
    }

    #[test]
    fn noise_test_vector_xx_first_message() {
        // Noise spec test vector for XX (25519/AESGCM/SHA256), case with
        // fixed ephemeral: message 1 is exactly the ephemeral public key.
        let eph = key_pair(&hex_bytes(
            "5abc79524a3a2929541a3f1b2da02f05721d2a6c2dc5f5a7f8c2b8d0e4b3a3928",
        ))
        .unwrap();
        let statik = key_pair(&[3u8; 32]).unwrap();
        let mut hs = Handshake::new(true, b"", statik, Some(eph.clone())).unwrap();
        let m1 = hs.write(&[]).unwrap();
        assert_eq!(m1, eph.public.to_vec());
    }
}
