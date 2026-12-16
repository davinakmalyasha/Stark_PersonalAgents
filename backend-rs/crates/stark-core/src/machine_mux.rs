//! Machine `mux-v1` binary channel multiplexer (wire protocol 4) —
//! port of upstream `packages/core/src/machine/mux.ts` (MIT,
//! OpenCode authors).
//!
//! Each carrier message is one Noise transport message whose
//! plaintext begins with a 5-byte big-endian header: byte 0 is
//! `(kind << 4) | flags`, bytes 1..5 the channel id. Channel 0
//! carries link frames (SETTINGS/GOAWAY), channel 1 is the
//! pre-opened control channel carrying the existing JSON RPCs,
//! dynamic channels (>= 2) carry bulk transfers with per-channel
//! credit flow control. Home-initiated channels are odd, worker
//! ones even.
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/machine/mux.ts):
//! - The upstream Effect-fiber structure is realized with tokio
//!   tasks; dropping an in-flight `open()` future runs the same
//!   interrupt Reset (`Cancel`, "Interrupted") through a drop guard.
//! - `onOpen` handlers that never settle leave the pending-entry
//!   cleanup to the same ensuring path upstream uses.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::machine_link::Rekeying;

pub const HEADER_LEN: usize = 5;
/// Largest payload inside one mux-v1 Noise frame plaintext.
pub const MAX_PAYLOAD: usize = 65_535 - 16 - HEADER_LEN;
pub const CONTROL_CHANNEL: u32 = 1;
/// Largest single JSON message on the control channel (16 MiB).
pub const MAX_CONTROL_MESSAGE: usize = 16 * 1024 * 1024;
/// Safe floor for control send credit before peer SETTINGS (0-RTT).
pub const INITIAL_CONTROL_CREDIT: u32 = 256 * 1024;
pub const DEFAULT_CONTROL_CREDIT: u32 = 512 * 1024;
pub const DEFAULT_BULK_CREDIT: u32 = 4 * 1024 * 1024;
/// Max per-channel direct bulk receive window.
pub const PER_CHANNEL_BULK_CREDIT: u32 = 1024 * 1024;
pub const RELAYED_BULK_CREDIT: u32 = 256 * 1024;
pub const RELAYED_PER_CHANNEL_BULK_CREDIT: u32 = 128 * 1024;
pub const RELAYED_BULK_PAYLOAD: u32 = 16 * 1024;
pub const MIN_CHANNEL_WINDOW: u32 = 64 * 1024;
pub const MAX_CONCURRENT_CHANNELS: usize = 256;
pub const RESET_TOMBSTONE_CAP: usize = 512;
pub const MAX_WINDOW: u32 = u32::MAX;
/// Largest safe JSON integer (upstream `Number.MAX_SAFE_INTEGER`).
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub const MAX_REASON_BYTES: usize = 512;

pub mod kind {
    pub const SETTINGS: u8 = 1;
    pub const OPEN: u8 = 2;
    pub const OPEN_ACK: u8 = 3;
    pub const DATA: u8 = 4;
    pub const WINDOW_UPDATE: u8 = 5;
    pub const RESET: u8 = 6;
    pub const GOAWAY: u8 = 7;
}

pub mod flag {
    pub const FIN: u8 = 0x01;
    pub const MSG_END: u8 = 0x02;
}

pub mod reset_code {
    pub const CANCEL: u8 = 0;
    pub const PROTOCOL_ERROR: u8 = 1;
    pub const FLOW_CONTROL: u8 = 2;
    pub const UNSUPPORTED: u8 = 3;
    pub const IO_ERROR: u8 = 4;
    pub const DENIED: u8 = 5;
    pub const SUPERSEDED: u8 = 6;
}

fn is_reset_code(value: u8) -> bool {
    value <= reset_code::SUPERSEDED
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    BadFrame,
    TooLong,
    FlowControl,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FrameError::BadFrame => "BadFrame",
            FrameError::TooLong => "TooLong",
            FrameError::FlowControl => "FlowControl",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelError {
    pub code: u8,
    pub message: String,
    pub fs_error: Option<Value>,
}

impl ChannelError {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fs_error: None,
        }
    }
    fn link_closed() -> Self {
        Self::new(reset_code::CANCEL, "Link closed")
    }
    fn superseded() -> Self {
        Self::new(reset_code::SUPERSEDED, "Link superseded")
    }
}

impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChannelError {}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub control_credit: u32,
    pub max_bulk_payload: Option<u32>,
    pub channels: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OpenPayload {
    BulkRead {
        path: String,
        range: Option<(u64, u64)>,
        initial_credit: u32,
    },
    BulkWrite {
        path: String,
        mode: String,
        initial_credit: u32,
    },
}

impl OpenPayload {
    pub fn kind_str(&self) -> &'static str {
        match self {
            OpenPayload::BulkRead { .. } => "bulk-read",
            OpenPayload::BulkWrite { .. } => "bulk-write",
        }
    }
    pub fn initial_credit(&self) -> u32 {
        match self {
            OpenPayload::BulkRead { initial_credit, .. } => *initial_credit,
            OpenPayload::BulkWrite { initial_credit, .. } => *initial_credit,
        }
    }
    pub fn with_credit(&self, credit: u32) -> OpenPayload {
        match self {
            OpenPayload::BulkRead { path, range, .. } => OpenPayload::BulkRead {
                path: path.clone(),
                range: *range,
                initial_credit: credit,
            },
            OpenPayload::BulkWrite { path, mode, .. } => OpenPayload::BulkWrite {
                path: path.clone(),
                mode: mode.clone(),
                initial_credit: credit,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum OpenAckPayload {
    Ok {
        initial_credit: u32,
        info: Option<Value>,
    },
    Err {
        code: u8,
        message: String,
        fs_error: Option<Value>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Settings(Settings),
    Open {
        channel_id: u32,
        open: OpenPayload,
    },
    OpenAck {
        channel_id: u32,
        ack: OpenAckPayload,
    },
    Data {
        channel_id: u32,
        fin: bool,
        msg_end: bool,
        payload: Vec<u8>,
    },
    WindowUpdate {
        channel_id: u32,
        increment: u32,
    },
    Reset {
        channel_id: u32,
        code: u8,
        reason: Option<String>,
    },
    GoAway {
        last_channel_id: u32,
        code: u8,
        reason: Option<String>,
    },
}

fn pack_frame(kind: u8, flags: u8, channel_id: u32, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() > MAX_PAYLOAD {
        return Err(FrameError::TooLong);
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.push(((kind & 0x0f) << 4) | (flags & 0x0f));
    out.extend_from_slice(&channel_id.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn encode_reason(reason: Option<&str>) -> Result<Vec<u8>, FrameError> {
    match reason {
        None | Some("") => Ok(Vec::new()),
        Some(reason) => {
            let bytes = reason.as_bytes();
            if bytes.len() > MAX_REASON_BYTES {
                Err(FrameError::TooLong)
            } else {
                Ok(bytes.to_vec())
            }
        }
    }
}

fn truncate_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    if reason.is_empty() {
        return None;
    }
    let encoded = reason.as_bytes();
    if encoded.len() <= MAX_REASON_BYTES {
        return Some(reason.to_string());
    }
    let mut end = MAX_REASON_BYTES;
    while end > 0 && (encoded[end] & 0xc0) == 0x80 {
        end -= 1;
    }
    Some(String::from_utf8_lossy(&encoded[..end]).into_owned())
}

fn uint_in_range(value: &Value, minimum: u64, maximum: u64) -> Option<u64> {
    let number = value.as_i64()?;
    u64::try_from(number)
        .ok()
        .filter(|parsed| (minimum..=maximum).contains(parsed))
}

fn settings_to_json(settings: &Settings) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("version".to_string(), json!(1));
    map.insert("controlCredit".to_string(), json!(settings.control_credit));
    if let Some(max_bulk) = settings.max_bulk_payload {
        map.insert("maxBulkPayload".to_string(), json!(max_bulk));
    }
    map.insert(
        "channels".to_string(),
        json!(settings.channels.iter().collect::<Vec<_>>()),
    );
    Value::Object(map)
}

fn open_to_json(open: &OpenPayload) -> Value {
    match open {
        OpenPayload::BulkRead {
            path,
            range,
            initial_credit,
        } => {
            let mut map = serde_json::Map::new();
            map.insert("kind".to_string(), json!("bulk-read"));
            map.insert("path".to_string(), json!(path));
            if let Some((offset, length)) = range {
                map.insert(
                    "range".to_string(),
                    json!({"offset": offset, "length": length}),
                );
            }
            map.insert("initialCredit".to_string(), json!(initial_credit));
            Value::Object(map)
        }
        OpenPayload::BulkWrite {
            path,
            mode,
            initial_credit,
        } => json!({
            "kind": "bulk-write",
            "path": path,
            "mode": mode,
            "initialCredit": initial_credit,
        }),
    }
}

fn ack_to_json(ack: &OpenAckPayload) -> Value {
    match ack {
        OpenAckPayload::Ok {
            initial_credit,
            info,
        } => {
            let mut map = serde_json::Map::new();
            map.insert("ok".to_string(), json!(true));
            map.insert("initialCredit".to_string(), json!(initial_credit));
            if let Some(info) = info {
                map.insert("info".to_string(), info.clone());
            }
            Value::Object(map)
        }
        OpenAckPayload::Err {
            code,
            message,
            fs_error,
        } => {
            let mut map = serde_json::Map::new();
            map.insert("ok".to_string(), json!(false));
            map.insert("code".to_string(), json!(*code));
            map.insert("message".to_string(), json!(message));
            if let Some(fs_error) = fs_error {
                map.insert("fsError".to_string(), fs_error.clone());
            }
            Value::Object(map)
        }
    }
}

fn decode_settings(value: &Value) -> Option<Settings> {
    let object = value.as_object()?;
    if value.get("version")?.as_i64()? != 1 {
        return None;
    }
    let control_credit = uint_in_range(
        value.get("controlCredit")?,
        INITIAL_CONTROL_CREDIT as u64,
        MAX_WINDOW as u64,
    )? as u32;
    let max_bulk_payload = match value.get("maxBulkPayload") {
        Some(raw) => Some(uint_in_range(raw, 1024, MAX_PAYLOAD as u64)? as u32),
        None => None,
    };
    let channels = value.get("channels")?.as_array()?;
    let mut names = Vec::new();
    for channel in channels {
        names.push(channel.as_str()?.to_string());
    }
    let _ = object;
    Some(Settings {
        control_credit,
        max_bulk_payload,
        channels: names,
    })
}

fn decode_open(value: &Value) -> Option<OpenPayload> {
    let kind = value.get("kind")?.as_str()?;
    let initial_credit = uint_in_range(value.get("initialCredit")?, 0, MAX_WINDOW as u64)? as u32;
    match kind {
        "bulk-read" => {
            let path = value.get("path")?.as_str()?.to_string();
            let range = match value.get("range") {
                Some(range) => Some((
                    uint_in_range(range.get("offset")?, 0, MAX_SAFE_INTEGER)?,
                    uint_in_range(range.get("length")?, 0, MAX_SAFE_INTEGER)?,
                )),
                None => None,
            };
            Some(OpenPayload::BulkRead {
                path,
                range,
                initial_credit,
            })
        }
        "bulk-write" => {
            let path = value.get("path")?.as_str()?.to_string();
            let mode = value.get("mode")?.as_str()?.to_string();
            if mode != "write" && mode != "append" {
                return None;
            }
            Some(OpenPayload::BulkWrite {
                path,
                mode,
                initial_credit,
            })
        }
        _ => None,
    }
}

fn decode_ack(value: &Value) -> Option<OpenAckPayload> {
    if !value.is_object() {
        return None;
    }
    match value.get("ok")?.as_bool()? {
        true => {
            let initial_credit =
                uint_in_range(value.get("initialCredit")?, 0, MAX_WINDOW as u64)? as u32;
            let info = match value.get("info") {
                Some(raw) => Some(valid_file_info(raw)?),
                None => None,
            };
            Some(OpenAckPayload::Ok {
                initial_credit,
                info,
            })
        }
        false => {
            let code = uint_in_range(value.get("code")?, 0, reset_code::SUPERSEDED as u64)?;
            let message = value.get("message")?.as_str()?.to_string();
            let fs_error = match value.get("fsError") {
                Some(raw) => Some(valid_fs_error(raw)?),
                None => None,
            };
            Some(OpenAckPayload::Err {
                code: code as u8,
                message,
                fs_error,
            })
        }
    }
}

fn valid_file_info(value: &Value) -> Option<Value> {
    if !value.is_object() {
        return None;
    }
    let file_type = value.get("type")?.as_str()?;
    if !matches!(file_type, "file" | "directory" | "symlink" | "other") {
        return None;
    }
    let size = value.get("size")?.as_u64()?;
    if size > MAX_SAFE_INTEGER {
        return None;
    }
    let mtime = value.get("mtimeMs")?;
    if !mtime.is_number() {
        return None;
    }
    let mut map = serde_json::Map::new();
    map.insert("type".to_string(), json!(file_type));
    map.insert("size".to_string(), json!(size));
    map.insert("mtimeMs".to_string(), mtime.clone());
    Some(Value::Object(map))
}

/// Upstream `BulkWriteOutcome`: outcome JSON sent on `bulk-write`
/// as a single `DATA(MSG_END | FIN)` frame once the worker commits
/// or fails.
#[derive(Clone, Debug, PartialEq)]
pub enum BulkWriteOutcome {
    Ok,
    Err(Value),
}

fn valid_fs_error(value: &Value) -> Option<Value> {
    if !value.is_object() {
        return None;
    }
    let kind = value.get("kind")?.as_str()?;
    let message = value.get("message")?.as_str()?.to_string();
    match kind {
        "not_found" | "failed" => {
            let mut map = serde_json::Map::new();
            map.insert("kind".to_string(), json!(kind));
            map.insert("message".to_string(), json!(message));
            Some(Value::Object(map))
        }
        "wrong_kind" => {
            let actual = value.get("actual")?.as_str()?;
            if !matches!(actual, "file" | "directory" | "symlink" | "other") {
                return None;
            }
            let mut map = serde_json::Map::new();
            map.insert("kind".to_string(), json!(kind));
            map.insert("message".to_string(), json!(message));
            map.insert("actual".to_string(), json!(actual));
            Some(Value::Object(map))
        }
        _ => None,
    }
}

/// Encodes a bulk-write outcome as the worker's JSON text (upstream
/// `Mux.encodeBulkWriteOutcome`).
pub fn encode_bulk_write_outcome(outcome: &BulkWriteOutcome) -> Result<String, FrameError> {
    let value = match outcome {
        BulkWriteOutcome::Ok => json!({"ok": true}),
        BulkWriteOutcome::Err(error) => {
            let error = valid_fs_error(error).ok_or(FrameError::BadFrame)?;
            let mut map = serde_json::Map::new();
            map.insert("ok".to_string(), json!(false));
            map.insert("error".to_string(), error);
            Value::Object(map)
        }
    };
    serde_json::to_string(&value).map_err(|_| FrameError::BadFrame)
}

/// Decodes a bulk-write outcome JSON text (upstream
/// `Mux.decodeBulkWriteOutcome`); `None` for unreadable outcomes.
pub fn decode_bulk_write_outcome(text: &str) -> Option<BulkWriteOutcome> {
    let value: Value = serde_json::from_str(text).ok()?;
    if !value.is_object() {
        return None;
    }
    match value.get("ok")?.as_bool()? {
        true => Some(BulkWriteOutcome::Ok),
        false => Some(BulkWriteOutcome::Err(valid_fs_error(value.get("error")?)?)),
    }
}

/// Encodes a frame into Noise plaintext bytes (upstream
/// `encodeFrame` validation rules included).
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, FrameError> {
    match frame {
        Frame::Settings(settings) => {
            let payload = serde_json::to_string(&settings_to_json(settings))
                .map_err(|_| FrameError::BadFrame)?;
            pack_frame(kind::SETTINGS, 0, 0, payload.as_bytes())
        }
        Frame::Open { channel_id, open } => {
            if *channel_id < 2 {
                return Err(FrameError::BadFrame);
            }
            let payload =
                serde_json::to_string(&open_to_json(open)).map_err(|_| FrameError::BadFrame)?;
            pack_frame(kind::OPEN, 0, *channel_id, payload.as_bytes())
        }
        Frame::OpenAck { channel_id, ack } => {
            if *channel_id < 2 {
                return Err(FrameError::BadFrame);
            }
            match ack {
                OpenAckPayload::Ok { info, .. } => {
                    if info
                        .as_ref()
                        .is_some_and(|info| valid_file_info(info).is_none())
                    {
                        return Err(FrameError::BadFrame);
                    }
                }
                OpenAckPayload::Err { code, fs_error, .. } => {
                    if *code > reset_code::SUPERSEDED
                        || fs_error
                            .as_ref()
                            .is_some_and(|error| valid_fs_error(error).is_none())
                    {
                        return Err(FrameError::BadFrame);
                    }
                }
            }
            let payload =
                serde_json::to_string(&ack_to_json(ack)).map_err(|_| FrameError::BadFrame)?;
            pack_frame(kind::OPEN_ACK, 0, *channel_id, payload.as_bytes())
        }
        Frame::Data {
            channel_id,
            fin,
            msg_end,
            payload,
        } => {
            if *channel_id < 1 {
                return Err(FrameError::BadFrame);
            }
            if *channel_id == CONTROL_CHANNEL && *fin {
                return Err(FrameError::BadFrame);
            }
            let flags = (*fin as u8 * flag::FIN) | (*msg_end as u8 * flag::MSG_END);
            pack_frame(kind::DATA, flags, *channel_id, payload)
        }
        Frame::WindowUpdate {
            channel_id,
            increment,
        } => {
            if *channel_id < 1 || *increment == 0 {
                return Err(FrameError::BadFrame);
            }
            pack_frame(
                kind::WINDOW_UPDATE,
                0,
                *channel_id,
                &increment.to_be_bytes(),
            )
        }
        Frame::Reset {
            channel_id,
            code,
            reason,
        } => {
            if *channel_id < 2 || !is_reset_code(*code) {
                return Err(FrameError::BadFrame);
            }
            let reason_bytes = encode_reason(reason.as_deref())?;
            let mut payload = vec![*code];
            payload.extend_from_slice(&reason_bytes);
            pack_frame(kind::RESET, 0, *channel_id, &payload)
        }
        Frame::GoAway {
            last_channel_id,
            code,
            reason,
        } => {
            if !is_reset_code(*code) {
                return Err(FrameError::BadFrame);
            }
            let reason_bytes = encode_reason(reason.as_deref())?;
            let mut payload = last_channel_id.to_be_bytes().to_vec();
            payload.push(*code);
            payload.extend_from_slice(&reason_bytes);
            pack_frame(kind::GOAWAY, 0, 0, &payload)
        }
    }
}

/// Decodes one Noise plaintext into a validated frame (upstream
/// `decodeFrame`).
pub fn decode_frame(plaintext: &[u8]) -> Result<Frame, FrameError> {
    if plaintext.len() < HEADER_LEN || plaintext.len() > HEADER_LEN + MAX_PAYLOAD {
        return Err(FrameError::BadFrame);
    }
    let kind = plaintext[0] >> 4;
    let flags = plaintext[0] & 0x0f;
    let channel_id = u32::from_be_bytes(
        plaintext[1..HEADER_LEN]
            .try_into()
            .expect("header slice length"),
    );
    let payload = &plaintext[HEADER_LEN..];
    let decode_json = |bytes: &[u8]| -> Option<Value> {
        let text = std::str::from_utf8(bytes).ok()?;
        serde_json::from_str(text).ok()
    };
    match kind {
        kind::SETTINGS => {
            if flags != 0 || channel_id != 0 {
                return Err(FrameError::BadFrame);
            }
            let parsed = decode_json(payload).and_then(|value| decode_settings(&value));
            parsed.map(Frame::Settings).ok_or(FrameError::BadFrame)
        }
        kind::OPEN => {
            if flags != 0 || channel_id < 2 {
                return Err(FrameError::BadFrame);
            }
            let parsed = decode_json(payload).and_then(|value| decode_open(&value));
            parsed
                .map(|open| Frame::Open { channel_id, open })
                .ok_or(FrameError::BadFrame)
        }
        kind::OPEN_ACK => {
            if flags != 0 || channel_id < 2 {
                return Err(FrameError::BadFrame);
            }
            let parsed = decode_json(payload).and_then(|value| decode_ack(&value));
            parsed
                .map(|ack| Frame::OpenAck { channel_id, ack })
                .ok_or(FrameError::BadFrame)
        }
        kind::DATA => {
            if channel_id < 1 || (flags & !(flag::FIN | flag::MSG_END)) != 0 {
                return Err(FrameError::BadFrame);
            }
            let fin = flags & flag::FIN != 0;
            let msg_end = flags & flag::MSG_END != 0;
            if channel_id == CONTROL_CHANNEL && fin {
                return Err(FrameError::BadFrame);
            }
            Ok(Frame::Data {
                channel_id,
                fin,
                msg_end,
                payload: payload.to_vec(),
            })
        }
        kind::WINDOW_UPDATE => {
            if flags != 0 || channel_id < 1 || payload.len() != 4 {
                return Err(FrameError::BadFrame);
            }
            let increment = u32::from_be_bytes(payload.try_into().expect("4-byte payload"));
            if increment == 0 {
                return Err(FrameError::BadFrame);
            }
            Ok(Frame::WindowUpdate {
                channel_id,
                increment,
            })
        }
        kind::RESET => {
            if flags != 0
                || channel_id < 2
                || payload.is_empty()
                || payload.len() - 1 > MAX_REASON_BYTES
            {
                return Err(FrameError::BadFrame);
            }
            let code = payload[0];
            if !is_reset_code(code) {
                return Err(FrameError::BadFrame);
            }
            let reason = if payload.len() == 1 {
                None
            } else {
                Some(
                    std::str::from_utf8(&payload[1..])
                        .map_err(|_| FrameError::BadFrame)?
                        .to_string(),
                )
            };
            Ok(Frame::Reset {
                channel_id,
                code,
                reason,
            })
        }
        kind::GOAWAY => {
            if flags != 0
                || channel_id != 0
                || payload.len() < 5
                || payload.len() - 5 > MAX_REASON_BYTES
            {
                return Err(FrameError::BadFrame);
            }
            let last_channel_id =
                u32::from_be_bytes(payload[..4].try_into().expect("goaway prefix"));
            let code = payload[4];
            if !is_reset_code(code) {
                return Err(FrameError::BadFrame);
            }
            let reason = if payload.len() == 5 {
                None
            } else {
                Some(
                    std::str::from_utf8(&payload[5..])
                        .map_err(|_| FrameError::BadFrame)?
                        .to_string(),
                )
            };
            Ok(Frame::GoAway {
                last_channel_id,
                code,
                reason,
            })
        }
        _ => Err(FrameError::BadFrame),
    }
}

/// Whether a decrypted plaintext begins with a mux-v1 frame kind.
pub fn is_mux_frame(plaintext: &[u8]) -> bool {
    plaintext.len() >= HEADER_LEN
        && (plaintext[0] >> 4) >= kind::SETTINGS
        && (plaintext[0] >> 4) <= kind::GOAWAY
}

/// Whether a mux plaintext leaves a control message half-transmitted.
pub fn continues(plaintext: &[u8]) -> bool {
    if plaintext.len() < HEADER_LEN {
        return true;
    }
    let kind = plaintext[0] >> 4;
    let flags = plaintext[0] & 0x0f;
    let channel_id = u32::from_be_bytes(
        plaintext[1..HEADER_LEN]
            .try_into()
            .expect("header slice length"),
    );
    kind == kind::DATA && channel_id == CONTROL_CHANNEL && (flags & flag::MSG_END) == 0
}

// ---------------------------------------------------------------------------
// Session (upstream `Mux.open`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Home,
    Worker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChannelClass {
    Pty,
    Mcp,
    Forward,
    Bulk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    pub control: u32,
    pub pty: u32,
    pub mcp: u32,
    pub bulk: u32,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            control: DEFAULT_CONTROL_CREDIT,
            pty: 512 * 1024,
            mcp: 2 * 1024 * 1024,
            bulk: DEFAULT_BULK_CREDIT,
        }
    }
}

pub const WORKERD_BUDGETS: Budgets = Budgets {
    control: INITIAL_CONTROL_CREDIT,
    pty: 256 * 1024,
    mcp: 1024 * 1024,
    bulk: 2 * 1024 * 1024,
};

/// Compact resumable link state (upstream `ResumableState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumableState {
    pub control_send_credit: u32,
    pub control_recv_credit: u32,
    pub control_consumed: u32,
    pub control_window: u32,
    pub next_channel_id: u32,
    pub last_remote_channel_id: u32,
    pub peer_max_bulk_payload: u32,
    pub peer_settings_received: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenAckOk {
    pub initial_credit: u32,
    pub info: Option<Value>,
}

pub type OnOpenFn = Arc<
    dyn Fn(IncomingChannel) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

pub struct MuxOptions {
    pub role: Role,
    pub budgets: Budgets,
    pub relayed: bool,
    pub send_settings: bool,
    pub supported_channels: Vec<String>,
    pub initial_state: Option<ResumableState>,
    pub on_open: Option<OnOpenFn>,
    pub on_state_change: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_busy_change: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

impl MuxOptions {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            budgets: Budgets::default(),
            relayed: false,
            send_settings: true,
            supported_channels: vec!["bulk-read".to_string(), "bulk-write".to_string()],
            initial_state: None,
            on_open: None,
            on_state_change: None,
            on_busy_change: None,
        }
    }
}

struct Piece {
    bytes: Vec<u8>,
    offset: usize,
    msg_end: bool,
}

#[derive(Default)]
struct Ch1 {
    send_credit: u32,
    recv_credit: u32,
    consumed: u32,
    window: u32,
    outbound: VecDeque<Piece>,
    pending_in: Vec<Vec<u8>>,
    pending_in_bytes: usize,
    pending_in_uncounted: usize,
    inbox_bytes: usize,
    sending_partial: bool,
    receiving_partial: bool,
}

struct DynInner {
    recv_window: u32,
    reserved_budget: u32,
    send_credit: u32,
    send_window: u32,
    recv_credit: u32,
    consumed_since_update: u32,
    local_fin_queued: bool,
    local_fin_sent: bool,
    remote_fin: bool,
    closed: bool,
    deficit: i64,
    outbound: VecDeque<Piece>,
    outbound_bytes: usize,
    drain_waiters: Vec<oneshot::Sender<Result<(), ChannelError>>>,
    fin_waiters: Vec<oneshot::Sender<Result<(), ChannelError>>>,
}

type ChannelSender = mpsc::UnboundedSender<Result<Vec<u8>, ChannelError>>;
type ChannelReceiver = mpsc::UnboundedReceiver<Result<Vec<u8>, ChannelError>>;
type BusyListener = Arc<dyn Fn(usize) + Send + Sync>;
#[cfg(test)]
type CarrierSender = mpsc::Sender<Vec<u8>>;
#[cfg(test)]
type CarrierReceiver = Arc<tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>>;

struct DynChan {
    id: u32,
    channel_class: ChannelClass,
    inner: Mutex<DynInner>,
    inbound_tx: Mutex<Option<ChannelSender>>,
    ack_waiter: Mutex<Option<oneshot::Sender<Result<OpenAckOk, ChannelError>>>>,
}

struct State {
    peer_max_bulk_payload: u32,
    peer_settings_received: bool,
    next_channel_id: u32,
    last_remote_channel_id: u32,
    peer_goaway: Option<u32>,
    local_goaway: bool,
    closed: bool,
    ch1: Ch1,
    tier0: VecDeque<Frame>,
    channels: HashMap<u32, Arc<DynChan>>,
    pending_incoming: HashSet<u32>,
    tier2_order: VecDeque<u32>,
    tier3_order: VecDeque<u32>,
    tombstones: HashSet<u32>,
    tombstone_order: VecDeque<u32>,
    available_pty: u32,
    available_mcp: u32,
    available_bulk: u32,
    listeners: Vec<(u64, BusyListener)>,
    control_inbox_tx: Option<mpsc::UnboundedSender<(Value, usize)>>,
    control_inbox_len: usize,
    control_encode_len: usize,
}

struct SessionInner {
    state: Mutex<State>,
    wake: Notify,
    budget_notify: Notify,
    ciphers: Arc<tokio::sync::Mutex<Rekeying>>,
    tx: mpsc::Sender<Vec<u8>>,
    role: Role,
    budgets: Budgets,
    relayed: bool,
    on_open: Option<OnOpenFn>,
    on_state_change: Option<Arc<dyn Fn() + Send + Sync>>,
    on_busy_change: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    next_listener_id: Mutex<u64>,
}

fn budget_key(class: ChannelClass) -> BudgetKey {
    match class {
        ChannelClass::Pty => BudgetKey::Pty,
        ChannelClass::Mcp => BudgetKey::Mcp,
        ChannelClass::Forward | ChannelClass::Bulk => BudgetKey::Bulk,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BudgetKey {
    Pty,
    Mcp,
    Bulk,
}

impl SessionInner {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify_state(&self) {
        if let Some(callback) = &self.on_state_change {
            callback();
        }
    }

    fn notify_busy(&self, open: usize) {
        if let Some(callback) = &self.on_busy_change {
            callback(open);
        }
        let listeners: Vec<Arc<dyn Fn(usize) + Send + Sync>> = self
            .lock_state()
            .listeners
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(open);
        }
        self.notify_state();
    }

    /// Open-interrupt cleanup (upstream `openDynamic`'s `onInterrupt`):
    /// a cancelled `open` future leaves the channel tombstoned, sends
    /// `Reset(Cancel, "Interrupted")` and releases its budget.
    fn abort_open(&self, channel: &Arc<DynChan>) {
        let count = {
            let mut state = self.lock_state();
            let present = state
                .channels
                .get(&channel.id)
                .is_some_and(|existing| Arc::ptr_eq(existing, channel));
            if !present {
                return;
            }
            state.tier0.push_back(Frame::Reset {
                channel_id: channel.id,
                code: reset_code::CANCEL,
                reason: Some("Interrupted".to_string()),
            });
            self.release_channel(
                &mut state,
                channel,
                Some(ChannelError::new(reset_code::CANCEL, "Interrupted")),
            )
        };
        self.wake.notify_one();
        self.notify_busy(count);
    }

    fn record_tombstone(state: &mut State, channel_id: u32) {
        if state.tombstones.contains(&channel_id) {
            return;
        }
        state.tombstones.insert(channel_id);
        state.tombstone_order.push_back(channel_id);
        if state.tombstone_order.len() > RESET_TOMBSTONE_CAP
            && let Some(oldest) = state.tombstone_order.pop_front()
        {
            state.tombstones.remove(&oldest);
        }
    }

    fn is_closed_channel_id(&self, state: &State, channel_id: u32) -> bool {
        if state.tombstones.contains(&channel_id) {
            return true;
        }
        if channel_id < 2
            || state.channels.contains_key(&channel_id)
            || state.pending_incoming.contains(&channel_id)
        {
            return false;
        }
        let is_home = self.role == Role::Home;
        if (channel_id % 2 == 1) == is_home {
            channel_id < state.next_channel_id
        } else {
            channel_id <= state.last_remote_channel_id
        }
    }

    fn available(&self, state: &State, key: BudgetKey) -> u32 {
        match key {
            BudgetKey::Pty => state.available_pty,
            BudgetKey::Mcp => state.available_mcp,
            BudgetKey::Bulk => state.available_bulk,
        }
    }

    fn set_available(&self, state: &mut State, key: BudgetKey, value: u32) {
        match key {
            BudgetKey::Pty => state.available_pty = value,
            BudgetKey::Mcp => state.available_mcp = value,
            BudgetKey::Bulk => state.available_bulk = value,
        }
    }

    fn return_budget(&self, state: &mut State, channel_class: ChannelClass, reserved: u32) {
        if reserved == 0 {
            return;
        }
        let key = budget_key(channel_class);
        let current = self.available(state, key);
        self.set_available(state, key, current.saturating_add(reserved));
        self.budget_notify.notify_waiters();
    }

    fn release_channel(
        &self,
        state: &mut State,
        channel: &Arc<DynChan>,
        error: Option<ChannelError>,
    ) -> usize {
        let failure = error
            .clone()
            .unwrap_or_else(|| ChannelError::new(reset_code::CANCEL, "Channel closed"));
        let (reserved, drain_waiters, fin_waiters) = {
            let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.closed {
                return state.channels.len();
            }
            inner.closed = true;
            inner.outbound.clear();
            inner.outbound_bytes = 0;
            let reserved = inner.reserved_budget;
            inner.reserved_budget = 0;
            (
                reserved,
                std::mem::take(&mut inner.drain_waiters),
                std::mem::take(&mut inner.fin_waiters),
            )
        };
        Self::record_tombstone(state, channel.id);
        state.channels.remove(&channel.id);
        remove_order(&mut state.tier2_order, channel.id);
        remove_order(&mut state.tier3_order, channel.id);
        self.return_budget(state, channel.channel_class, reserved);
        for waiter in drain_waiters {
            let _ = waiter.send(Err(failure.clone()));
        }
        for waiter in fin_waiters {
            let _ = waiter.send(Err(failure.clone()));
        }
        if let Some(waiter) = channel
            .ack_waiter
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = waiter.send(Err(failure));
        }
        if let Some(tx) = channel
            .inbound_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            && let Some(error) = &error
        {
            let _ = tx.send(Err(error.clone()));
        }
        state.channels.len()
    }

    fn maybe_finalize(&self, state: &mut State, channel: &Arc<DynChan>) -> Option<usize> {
        let (local_fin_sent, remote_fin) = {
            let inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
            (inner.local_fin_sent, inner.remote_fin)
        };
        if local_fin_sent && remote_fin {
            Some(self.release_channel(state, channel, None))
        } else {
            None
        }
    }

    fn end_all(&self) {
        let mut state = self.lock_state();
        if state.closed {
            return;
        }
        state.closed = true;
        let channels: Vec<Arc<DynChan>> = state.channels.values().cloned().collect();
        for channel in channels {
            self.release_channel(&mut state, &channel, Some(ChannelError::link_closed()));
        }
        state.control_inbox_tx = None;
        drop(state);
        self.budget_notify.notify_waiters();
        self.wake.notify_one();
        self.notify_state();
    }

    fn send_control_window_if_ready(&self, state: &mut State) {
        if state.closed || state.ch1.consumed == 0 {
            return;
        }
        let inbox_empty = state.control_inbox_len == 0;
        if state.ch1.consumed < state.ch1.window / 2
            && !(inbox_empty && state.ch1.recv_credit < MAX_PAYLOAD as u32)
        {
            return;
        }
        let increment = state.ch1.consumed;
        state.ch1.consumed = 0;
        state.ch1.recv_credit = state.ch1.recv_credit.saturating_add(increment);
        state.tier0.push_back(Frame::WindowUpdate {
            channel_id: CONTROL_CHANNEL,
            increment,
        });
        self.wake.notify_one();
    }

    fn send_channel_window(&self, state: &mut State, channel: &Arc<DynChan>, consumed: u32) {
        let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.closed || inner.remote_fin || consumed == 0 || inner.recv_window == 0 {
            return;
        }
        inner.consumed_since_update = inner.consumed_since_update.saturating_add(consumed);
        if inner.consumed_since_update < inner.recv_window / 2 {
            return;
        }
        let increment = inner.consumed_since_update;
        inner.consumed_since_update = 0;
        inner.recv_credit = inner.recv_credit.saturating_add(increment);
        drop(inner);
        state.tier0.push_back(Frame::WindowUpdate {
            channel_id: channel.id,
            increment,
        });
        self.wake.notify_one();
    }

    fn quantum_of_class(&self, class: ChannelClass) -> u32 {
        match class {
            ChannelClass::Mcp => 32 * 1024,
            ChannelClass::Bulk => {
                if self.relayed {
                    RELAYED_BULK_PAYLOAD
                } else {
                    MAX_PAYLOAD as u32
                }
            }
            _ => 16 * 1024,
        }
    }

    fn pick_next_frame(
        &self,
        state: &mut State,
        notify_after: &mut Option<usize>,
    ) -> Option<Frame> {
        if let Some(frame) = state.tier0.pop_front() {
            return Some(frame);
        }
        // Tier 1: control channel, strict priority.
        if !state.ch1.outbound.is_empty() && state.ch1.send_credit > 0 {
            let head = state.ch1.outbound.front_mut().expect("head exists");
            let remaining = head.bytes.len() - head.offset;
            let take = remaining
                .min(MAX_PAYLOAD)
                .min(state.ch1.send_credit as usize);
            let payload = head.bytes[head.offset..head.offset + take].to_vec();
            head.offset += take;
            state.ch1.send_credit -= take as u32;
            let done = head.offset >= head.bytes.len();
            let msg_end = done && head.msg_end;
            if done {
                state.ch1.outbound.pop_front();
            }
            state.ch1.sending_partial = !done;
            return Some(Frame::Data {
                channel_id: CONTROL_CHANNEL,
                fin: false,
                msg_end,
                payload,
            });
        }
        if let Some(frame) = self.take_dynamic_frame(state, true, MAX_PAYLOAD as u32, notify_after)
        {
            return Some(frame);
        }
        self.take_dynamic_frame(state, false, state.peer_max_bulk_payload, notify_after)
    }

    fn take_dynamic_frame(
        &self,
        state: &mut State,
        tier2: bool,
        max_chunk_cap: u32,
        notify_after: &mut Option<usize>,
    ) -> Option<Frame> {
        let mut order = std::mem::take(if tier2 {
            &mut state.tier2_order
        } else {
            &mut state.tier3_order
        });
        let result = self.take_dynamic_frame_inner(state, &mut order, max_chunk_cap, notify_after);
        if tier2 {
            state.tier2_order = order;
        } else {
            state.tier3_order = order;
        }
        result
    }

    fn take_dynamic_frame_inner(
        &self,
        state: &mut State,
        order: &mut VecDeque<u32>,
        max_chunk_cap: u32,
        notify_after: &mut Option<usize>,
    ) -> Option<Frame> {
        let count = order.len();
        if count == 0 {
            return None;
        }
        let max_slice = (MAX_PAYLOAD as u32).min(max_chunk_cap);
        for _ in 0..count {
            let Some(id) = order.pop_front() else {
                break;
            };
            let Some(channel) = state.channels.get(&id).cloned() else {
                continue;
            };
            order.push_back(id);
            let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.closed {
                continue;
            }
            if inner.outbound.is_empty() {
                if inner.local_fin_queued && !inner.local_fin_sent {
                    inner.local_fin_sent = true;
                    let fin_waiters = std::mem::take(&mut inner.fin_waiters);
                    drop(inner);
                    for waiter in fin_waiters {
                        let _ = waiter.send(Ok(()));
                    }
                    if let Some(count) = self.maybe_finalize(state, &channel) {
                        *notify_after = Some(count);
                    }
                    return Some(Frame::Data {
                        channel_id: id,
                        fin: true,
                        msg_end: false,
                        payload: Vec::new(),
                    });
                }
                inner.deficit = 0;
                continue;
            }
            if inner.send_credit == 0 {
                continue;
            }
            let quantum = self.quantum_of_class(channel.channel_class) as i64;
            if inner.deficit <= 0 {
                inner.deficit += quantum;
            }
            let (head_offset, head_len, head_msg_end) = {
                let head = inner.outbound.front().expect("head exists");
                (head.offset, head.bytes.len(), head.msg_end)
            };
            let remaining = head_len - head_offset;
            let cap = remaining
                .min(max_slice as usize)
                .min(inner.send_credit as usize)
                .min(inner.deficit.max(1) as usize);
            let payload = {
                let head = inner.outbound.front().expect("head exists");
                head.bytes[head_offset..head_offset + cap].to_vec()
            };
            inner.outbound_bytes -= cap;
            inner.send_credit -= cap as u32;
            inner.deficit = (inner.deficit - cap as i64).max(0);
            let piece_done = head_offset + cap >= head_len;
            let msg_end = piece_done && head_msg_end;
            if piece_done {
                inner.outbound.pop_front();
            } else {
                inner.outbound.front_mut().expect("head exists").offset += cap;
            }
            let send_fin_now =
                inner.outbound.is_empty() && inner.local_fin_queued && !inner.local_fin_sent;
            if send_fin_now {
                inner.local_fin_sent = true;
            }
            let low_water = (inner.send_window / 2).max(128 * 1024) as usize;
            let drained = inner.outbound_bytes <= low_water;
            let drain_waiters = if drained {
                std::mem::take(&mut inner.drain_waiters)
            } else {
                Vec::new()
            };
            let fin_waiters = if send_fin_now {
                std::mem::take(&mut inner.fin_waiters)
            } else {
                Vec::new()
            };
            drop(inner);
            for waiter in drain_waiters {
                let _ = waiter.send(Ok(()));
            }
            for waiter in fin_waiters {
                let _ = waiter.send(Ok(()));
            }
            if send_fin_now && let Some(count) = self.maybe_finalize(state, &channel) {
                *notify_after = Some(count);
            }
            return Some(Frame::Data {
                channel_id: id,
                fin: send_fin_now,
                msg_end,
                payload,
            });
        }
        None
    }

    fn per_channel_cap_for(&self, class: ChannelClass, requested: u32) -> u32 {
        if matches!(class, ChannelClass::Bulk | ChannelClass::Forward) {
            let cap = if self.relayed {
                RELAYED_PER_CHANNEL_BULK_CREDIT
            } else {
                PER_CHANNEL_BULK_CREDIT.min((self.budgets.bulk / 2).max(MIN_CHANNEL_WINDOW))
            };
            requested.min(cap)
        } else {
            requested
        }
    }

    async fn reserve_budget(
        &self,
        key: BudgetKey,
        requested: u32,
        min_required: u32,
    ) -> Result<u32, ChannelError> {
        loop {
            let notified = self.budget_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.lock_state();
                if state.closed {
                    return Err(ChannelError::link_closed());
                }
                if state.peer_goaway.is_some() || state.local_goaway {
                    return Err(ChannelError::superseded());
                }
                if requested == 0 {
                    return Ok(0);
                }
                let available = self.available(&state, key);
                if available >= min_required {
                    let take = requested.min(available);
                    self.set_available(&mut state, key, available - take);
                    return Ok(take);
                }
            }
            notified.await;
        }
    }
}

fn remove_order(order: &mut VecDeque<u32>, id: u32) {
    order.retain(|existing| *existing != id);
}

fn class_of_open(open: &OpenPayload) -> ChannelClass {
    match open {
        OpenPayload::BulkRead { .. } | OpenPayload::BulkWrite { .. } => ChannelClass::Bulk,
    }
}

impl SessionInner {
    #[allow(unused_assignments)]
    async fn handle_frame(self: &Arc<Self>, frame: Frame) -> Result<(), FrameError> {
        match frame {
            Frame::Settings(settings) => {
                let mut state = self.lock_state();
                if let Some(max_bulk) = settings.max_bulk_payload {
                    state.peer_max_bulk_payload = max_bulk;
                }
                if !state.peer_settings_received {
                    state.peer_settings_received = true;
                    let delta = settings.control_credit as i64 - INITIAL_CONTROL_CREDIT as i64;
                    if delta > 0 {
                        let delta = delta as u32;
                        match state.ch1.send_credit.checked_add(delta) {
                            Some(sum) => {
                                state.ch1.send_credit = sum;
                            }
                            _ => return Err(FrameError::FlowControl),
                        }
                        self.wake.notify_one();
                    }
                }
                Ok(())
            }
            Frame::WindowUpdate {
                channel_id,
                increment,
            } => {
                let mut state = self.lock_state();
                if channel_id == CONTROL_CHANNEL {
                    match state.ch1.send_credit.checked_add(increment) {
                        Some(sum) => {
                            state.ch1.send_credit = sum;
                        }
                        _ => return Err(FrameError::FlowControl),
                    }
                    self.wake.notify_one();
                    return Ok(());
                }
                if self.is_closed_channel_id(&state, channel_id) {
                    return Ok(());
                }
                let Some(channel) = state.channels.get(&channel_id).cloned() else {
                    return Err(FrameError::BadFrame);
                };
                {
                    let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
                    match inner.send_credit.checked_add(increment) {
                        Some(sum) => {
                            inner.send_credit = sum;
                        }
                        _ => return Err(FrameError::FlowControl),
                    }
                    if inner.send_credit > inner.send_window {
                        inner.send_window = inner.send_credit;
                    }
                }
                self.wake.notify_one();
                Ok(())
            }
            Frame::Open { channel_id, open } => {
                let is_home = self.role == Role::Home;
                let expected_even = is_home;
                {
                    let mut state = self.lock_state();
                    if (channel_id % 2 == 0) != expected_even
                        || channel_id <= state.last_remote_channel_id
                    {
                        return Err(FrameError::BadFrame);
                    }
                    state.last_remote_channel_id = channel_id;
                    if state.local_goaway {
                        Self::record_tombstone(&mut state, channel_id);
                        state.tier0.push_back(Frame::OpenAck {
                            channel_id,
                            ack: OpenAckPayload::Err {
                                code: reset_code::SUPERSEDED,
                                message: "Link draining".to_string(),
                                fs_error: None,
                            },
                        });
                        self.wake.notify_one();
                        return Ok(());
                    }
                    if state.channels.len() + state.pending_incoming.len()
                        >= MAX_CONCURRENT_CHANNELS
                    {
                        Self::record_tombstone(&mut state, channel_id);
                        state.tier0.push_back(Frame::OpenAck {
                            channel_id,
                            ack: OpenAckPayload::Err {
                                code: reset_code::FLOW_CONTROL,
                                message: "Too many concurrent channels".to_string(),
                                fs_error: None,
                            },
                        });
                        self.wake.notify_one();
                        return Ok(());
                    }
                    if self.on_open.is_none() {
                        Self::record_tombstone(&mut state, channel_id);
                        state.tier0.push_back(Frame::OpenAck {
                            channel_id,
                            ack: OpenAckPayload::Err {
                                code: reset_code::UNSUPPORTED,
                                message: format!("Unsupported channel kind: {}", open.kind_str()),
                                fs_error: None,
                            },
                        });
                        self.wake.notify_one();
                        return Ok(());
                    }
                    state.pending_incoming.insert(channel_id);
                }
                self.wake.notify_one();
                let callback = self.on_open.clone().expect("checked above");
                let incoming = IncomingChannel {
                    id: channel_id,
                    open,
                    hub: self.clone(),
                    settled: Arc::new(Mutex::new(false)),
                };
                let hub = self.clone();
                tokio::spawn(async move {
                    callback(incoming).await;
                    hub.lock_state().pending_incoming.remove(&channel_id);
                });
                Ok(())
            }
            Frame::OpenAck { channel_id, ack } => {
                let mut notify_count: Option<usize> = None;
                {
                    let mut state = self.lock_state();
                    if self.is_closed_channel_id(&state, channel_id) {
                        return Ok(());
                    }
                    let Some(channel) = state.channels.get(&channel_id).cloned() else {
                        return Err(FrameError::BadFrame);
                    };
                    let has_waiter = channel
                        .ack_waiter
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .is_some();
                    if !has_waiter {
                        return Err(FrameError::BadFrame);
                    }
                    match ack {
                        OpenAckPayload::Err {
                            code,
                            message,
                            fs_error,
                        } => {
                            Self::record_tombstone(&mut state, channel_id);
                            notify_count = Some(self.release_channel(
                                &mut state,
                                &channel,
                                Some(ChannelError {
                                    code,
                                    message,
                                    fs_error,
                                }),
                            ));
                        }
                        OpenAckPayload::Ok {
                            initial_credit,
                            info,
                        } => {
                            {
                                let mut inner =
                                    channel.inner.lock().unwrap_or_else(|p| p.into_inner());
                                inner.send_credit = initial_credit;
                                inner.send_window = initial_credit;
                            }
                            if let Some(waiter) = channel
                                .ack_waiter
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .take()
                            {
                                let _ = waiter.send(Ok(OpenAckOk {
                                    initial_credit,
                                    info,
                                }));
                            }
                            self.wake.notify_one();
                        }
                    }
                }
                if let Some(count) = notify_count {
                    self.notify_busy(count);
                }
                Ok(())
            }
            Frame::Data {
                channel_id,
                fin,
                msg_end,
                payload,
            } => {
                if channel_id == CONTROL_CHANNEL {
                    let mut state = self.lock_state();
                    if payload.len() as u32 > state.ch1.recv_credit {
                        return Err(FrameError::FlowControl);
                    }
                    state.ch1.recv_credit -= payload.len() as u32;
                    state.ch1.pending_in_bytes += payload.len();
                    if state.ch1.pending_in_bytes > MAX_CONTROL_MESSAGE {
                        return Err(FrameError::TooLong);
                    }
                    state.ch1.pending_in.push(payload.clone());
                    state.ch1.receiving_partial = !msg_end;
                    if !msg_end {
                        if state.control_inbox_len == 0 {
                            state.ch1.consumed =
                                state.ch1.consumed.saturating_add(payload.len() as u32);
                            self.send_control_window_if_ready(&mut state);
                        } else {
                            state.ch1.pending_in_uncounted += payload.len();
                        }
                        return Ok(());
                    }
                    let total_bytes = state.ch1.pending_in_bytes;
                    let uncounted = (state.ch1.pending_in_uncounted + payload.len()) as u32;
                    let assembled = if state.ch1.pending_in.len() == 1 {
                        state.ch1.pending_in[0].clone()
                    } else {
                        let mut merged = Vec::with_capacity(total_bytes);
                        for piece in &state.ch1.pending_in {
                            merged.extend_from_slice(piece);
                        }
                        merged
                    };
                    state.ch1.pending_in.clear();
                    state.ch1.pending_in_bytes = 0;
                    state.ch1.pending_in_uncounted = 0;
                    let message: Value =
                        serde_json::from_slice(&assembled).map_err(|_| FrameError::BadFrame)?;
                    state.ch1.inbox_bytes =
                        state.ch1.inbox_bytes.saturating_add(uncounted as usize);
                    state.control_inbox_len += 1;
                    if let Some(tx) = &state.control_inbox_tx {
                        let _ = tx.send((message, uncounted as usize));
                    }
                    return Ok(());
                }
                let mut notify_count: Option<usize> = None;
                {
                    let mut state = self.lock_state();
                    if self.is_closed_channel_id(&state, channel_id) {
                        return Ok(());
                    }
                    let Some(channel) = state.channels.get(&channel_id).cloned() else {
                        return Err(FrameError::BadFrame);
                    };
                    {
                        let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
                        if inner.remote_fin {
                            return Err(FrameError::BadFrame);
                        }
                        if payload.len() as u32 > inner.recv_credit {
                            return Err(FrameError::FlowControl);
                        }
                        inner.recv_credit -= payload.len() as u32;
                    }
                    if !payload.is_empty()
                        && let Some(tx) = channel
                            .inbound_tx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        let _ = tx.send(Ok(payload));
                    }
                    if fin {
                        {
                            let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
                            inner.remote_fin = true;
                        }
                        let reserved = {
                            let mut inner = channel.inner.lock().unwrap_or_else(|p| p.into_inner());
                            let reserved = inner.reserved_budget;
                            inner.reserved_budget = 0;
                            reserved
                        };
                        self.return_budget(&mut state, channel.channel_class, reserved);
                        if let Some(tx) = channel
                            .inbound_tx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            drop(tx);
                        }
                        if let Some(count) = self.maybe_finalize(&mut state, &channel) {
                            notify_count = Some(count);
                        }
                    }
                }
                if let Some(count) = notify_count {
                    self.notify_busy(count);
                }
                Ok(())
            }
            Frame::Reset {
                channel_id,
                code,
                reason,
            } => {
                let mut notify_count: Option<usize> = None;
                {
                    let mut state = self.lock_state();
                    if self.is_closed_channel_id(&state, channel_id) {
                        return Ok(());
                    }
                    if state.pending_incoming.remove(&channel_id) {
                        Self::record_tombstone(&mut state, channel_id);
                        return Ok(());
                    }
                    let Some(channel) = state.channels.get(&channel_id).cloned() else {
                        return Err(FrameError::BadFrame);
                    };
                    Self::record_tombstone(&mut state, channel_id);
                    notify_count = Some(self.release_channel(
                        &mut state,
                        &channel,
                        Some(ChannelError {
                            code,
                            message: reason.unwrap_or_else(|| format!("Channel reset ({code})")),
                            fs_error: None,
                        }),
                    ));
                }
                if let Some(count) = notify_count {
                    self.notify_busy(count);
                }
                Ok(())
            }
            Frame::GoAway {
                last_channel_id,
                code,
                reason,
            } => {
                let mut notify_count: Option<usize> = None;
                {
                    let mut state = self.lock_state();
                    state.peer_goaway = Some(last_channel_id);
                    let is_home = self.role == Role::Home;
                    let doomed: Vec<Arc<DynChan>> = state
                        .channels
                        .values()
                        .filter(|channel| {
                            let local_initiated = (channel.id % 2 == 1) == is_home;
                            local_initiated && channel.id > last_channel_id
                        })
                        .cloned()
                        .collect();
                    for channel in doomed {
                        Self::record_tombstone(&mut state, channel.id);
                        notify_count = Some(
                            self.release_channel(
                                &mut state,
                                &channel,
                                Some(ChannelError {
                                    code,
                                    message: reason
                                        .clone()
                                        .unwrap_or_else(|| "Link going away".to_string()),
                                    fs_error: None,
                                }),
                            ),
                        );
                    }
                }
                if let Some(count) = notify_count {
                    self.notify_busy(count);
                }
                Ok(())
            }
        }
    }
}

fn make_dyn_chan(
    id: u32,
    channel_class: ChannelClass,
    recv_window: u32,
    send_credit: u32,
    remote_fin: bool,
    local_fin_queued: bool,
    ack_waiter: Option<oneshot::Sender<Result<OpenAckOk, ChannelError>>>,
) -> (
    Arc<DynChan>,
    mpsc::UnboundedReceiver<Result<Vec<u8>, ChannelError>>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let chan = Arc::new(DynChan {
        id,
        channel_class,
        inner: Mutex::new(DynInner {
            recv_window,
            reserved_budget: recv_window,
            send_credit,
            send_window: send_credit,
            recv_credit: recv_window,
            consumed_since_update: 0,
            local_fin_queued,
            local_fin_sent: local_fin_queued,
            remote_fin,
            closed: false,
            deficit: 0,
            outbound: VecDeque::new(),
            outbound_bytes: 0,
            drain_waiters: Vec::new(),
            fin_waiters: Vec::new(),
        }),
        inbound_tx: Mutex::new(Some(tx)),
        ack_waiter: Mutex::new(ack_waiter),
    });
    (chan, rx)
}

/// One dynamic mux channel (upstream `Mux.Channel`).
pub struct MuxChannel {
    pub id: u32,
    pub ack: OpenAckOk,
    hub: Arc<SessionInner>,
    chan: Arc<DynChan>,
    rx: tokio::sync::Mutex<Option<ChannelReceiver>>,
}

impl MuxChannel {
    /// Next inbound chunk, `None` at clean remote FIN, `Some(Err)`
    /// on channel error (terminal).
    pub async fn recv(&self) -> Option<Result<Vec<u8>, ChannelError>> {
        let chunk = {
            let mut guard = self.rx.lock().await;
            let rx = guard.as_mut()?;
            rx.recv().await?
        };
        if let Ok(bytes) = &chunk {
            let mut state = self.hub.lock_state();
            self.hub
                .send_channel_window(&mut state, &self.chan, bytes.len() as u32);
        }
        Some(chunk)
    }

    pub async fn send(&self, bytes: &[u8], msg_end: bool) -> Result<(), ChannelError> {
        let chan = &self.chan;
        let waiter = {
            let mut inner = chan.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.closed || inner.local_fin_queued {
                return Err(ChannelError::new(
                    reset_code::CANCEL,
                    "Channel closed for writing",
                ));
            }
            if bytes.is_empty() && !msg_end {
                return Ok(());
            }
            inner.outbound.push_back(Piece {
                bytes: bytes.to_vec(),
                offset: 0,
                msg_end,
            });
            inner.outbound_bytes += bytes.len();
            self.hub.wake.notify_one();
            let high_water = (inner.send_window as usize).max(256 * 1024);
            if inner.outbound_bytes < high_water {
                return Ok(());
            }
            let (tx, rx) = oneshot::channel();
            inner.drain_waiters.push(tx);
            rx
        };
        match waiter.await {
            Ok(result) => result,
            Err(_) => Err(ChannelError::new(reset_code::CANCEL, "Channel closed")),
        }
    }

    pub async fn finish(&self) -> Result<(), ChannelError> {
        let waiter = {
            let mut inner = self.chan.inner.lock().unwrap_or_else(|p| p.into_inner());
            if inner.local_fin_sent {
                return Ok(());
            }
            if inner.closed {
                return Err(ChannelError::new(
                    reset_code::CANCEL,
                    "Channel closed before finish",
                ));
            }
            inner.local_fin_queued = true;
            self.hub.wake.notify_one();
            let (tx, rx) = oneshot::channel();
            inner.fin_waiters.push(tx);
            rx
        };
        match waiter.await {
            Ok(result) => result,
            Err(_) => Err(ChannelError::new(reset_code::CANCEL, "Channel closed")),
        }
    }

    pub fn reset(&self, code: u8, reason: Option<&str>) {
        let safe_reason = truncate_reason(reason);
        let count = {
            let mut state = self.hub.lock_state();
            let present = state
                .channels
                .get(&self.id)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.chan));
            if !present
                || self
                    .chan
                    .inner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .closed
            {
                return;
            }
            SessionInner::record_tombstone(&mut state, self.id);
            state.tier0.push_back(Frame::Reset {
                channel_id: self.id,
                code,
                reason: safe_reason.clone(),
            });
            self.hub.release_channel(
                &mut state,
                &self.chan,
                Some(ChannelError {
                    code,
                    message: safe_reason.unwrap_or_else(|| "Channel reset".to_string()),
                    fs_error: None,
                }),
            )
        };
        self.hub.wake.notify_one();
        self.hub.notify_busy(count);
    }
}

/// A worker-initiated incoming channel awaiting accept/reject
/// (upstream `Mux.IncomingChannel`).
pub struct IncomingChannel {
    pub id: u32,
    pub open: OpenPayload,
    hub: Arc<SessionInner>,
    settled: Arc<Mutex<bool>>,
}

impl IncomingChannel {
    pub async fn accept(self, initial_credit: u32, info: Option<Value>) -> Option<Arc<MuxChannel>> {
        {
            let mut settled = self.settled.lock().unwrap_or_else(|p| p.into_inner());
            if *settled {
                return None;
            }
            let state = self.hub.lock_state();
            if state.closed || state.local_goaway || state.tombstones.contains(&self.id) {
                return None;
            }
            *settled = true;
        }
        let class = class_of_open(&self.open);
        let requested = self.hub.per_channel_cap_for(class, initial_credit);
        let min_required = if requested > 0 {
            requested.min(MIN_CHANNEL_WINDOW)
        } else {
            0
        };
        let reserved = self
            .hub
            .reserve_budget(budget_key(class), requested, min_required)
            .await
            .ok()?;
        let (chan, rx) = make_dyn_chan(
            self.id,
            class,
            reserved,
            self.open.initial_credit(),
            matches!(self.open, OpenPayload::BulkRead { .. }),
            false,
            None,
        );
        let ack = OpenAckOk {
            initial_credit: reserved,
            info: info.clone(),
        };
        let accepted = {
            let mut state = self.hub.lock_state();
            state.pending_incoming.remove(&self.id);
            if state.closed
                || state.local_goaway
                || state.tombstones.contains(&self.id)
                || state.channels.contains_key(&self.id)
            {
                self.hub.return_budget(&mut state, class, reserved);
                false
            } else {
                state.channels.insert(self.id, chan.clone());
                if class == ChannelClass::Pty {
                    state.tier2_order.push_back(self.id);
                } else {
                    state.tier3_order.push_back(self.id);
                }
                state.tier0.push_back(Frame::OpenAck {
                    channel_id: self.id,
                    ack: OpenAckPayload::Ok {
                        initial_credit: reserved,
                        info: info.clone(),
                    },
                });
                true
            }
        };
        self.hub.wake.notify_one();
        if !accepted {
            return None;
        }
        let open_count = self.hub.lock_state().channels.len();
        self.hub.notify_busy(open_count);
        Some(Arc::new(MuxChannel {
            id: self.id,
            ack,
            hub: self.hub.clone(),
            chan,
            rx: tokio::sync::Mutex::new(Some(rx)),
        }))
    }

    pub fn reject(self, code: u8, message: &str, fs_error: Option<Value>) {
        {
            let mut settled = self.settled.lock().unwrap_or_else(|p| p.into_inner());
            if *settled {
                return;
            }
            *settled = true;
        }
        let mut state = self.hub.lock_state();
        if state.closed || state.tombstones.contains(&self.id) {
            return;
        }
        state.pending_incoming.remove(&self.id);
        SessionInner::record_tombstone(&mut state, self.id);
        state.tier0.push_back(Frame::OpenAck {
            channel_id: self.id,
            ack: OpenAckPayload::Err {
                code,
                message: message.to_string(),
                fs_error,
            },
        });
        self.hub.wake.notify_one();
    }
}

/// A mux-v1 session over one Noise carrier (upstream `Mux.Session`).
pub struct MuxSession {
    inner: Arc<SessionInner>,
    control_out: mpsc::UnboundedSender<Value>,
    messages_rx: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<(Value, usize)>>>,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl MuxSession {
    pub async fn open_session(
        tx: mpsc::Sender<Vec<u8>>,
        rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>>,
        ciphers: Arc<tokio::sync::Mutex<Rekeying>>,
        options: MuxOptions,
    ) -> Arc<MuxSession> {
        let initial = options.initial_state;
        let (control_inbox_tx, control_inbox_rx) = mpsc::unbounded_channel::<(Value, usize)>();
        let (control_out_tx, control_out_rx) = mpsc::unbounded_channel::<Value>();
        let is_home = options.role == Role::Home;
        let budgets = options.budgets;
        let state = State {
            peer_max_bulk_payload: initial
                .as_ref()
                .map(|state| state.peer_max_bulk_payload)
                .unwrap_or(if options.relayed {
                    RELAYED_BULK_PAYLOAD
                } else {
                    MAX_PAYLOAD as u32
                }),
            peer_settings_received: initial
                .as_ref()
                .is_some_and(|state| state.peer_settings_received),
            next_channel_id: initial
                .as_ref()
                .map(|state| state.next_channel_id)
                .unwrap_or(if is_home { 3 } else { 2 }),
            last_remote_channel_id: initial
                .as_ref()
                .map_or(0, |state| state.last_remote_channel_id),
            peer_goaway: None,
            local_goaway: false,
            closed: false,
            ch1: Ch1 {
                send_credit: initial
                    .as_ref()
                    .map_or(INITIAL_CONTROL_CREDIT, |state| state.control_send_credit),
                recv_credit: initial
                    .as_ref()
                    .map_or(budgets.control, |state| state.control_recv_credit),
                consumed: initial.as_ref().map_or(0, |state| state.control_consumed),
                window: initial
                    .as_ref()
                    .map_or(budgets.control, |state| state.control_window),
                outbound: VecDeque::new(),
                pending_in: Vec::new(),
                pending_in_bytes: 0,
                pending_in_uncounted: 0,
                inbox_bytes: 0,
                sending_partial: false,
                receiving_partial: false,
            },
            tier0: VecDeque::new(),
            channels: HashMap::new(),
            pending_incoming: HashSet::new(),
            tier2_order: VecDeque::new(),
            tier3_order: VecDeque::new(),
            tombstones: HashSet::new(),
            tombstone_order: VecDeque::new(),
            available_pty: budgets.pty,
            available_mcp: budgets.mcp,
            available_bulk: budgets.bulk,
            listeners: Vec::new(),
            control_inbox_tx: Some(control_inbox_tx),
            control_inbox_len: 0,
            control_encode_len: 0,
        };
        let inner = Arc::new(SessionInner {
            state: Mutex::new(state),
            wake: Notify::new(),
            budget_notify: Notify::new(),
            ciphers,
            tx,
            role: options.role,
            budgets,
            relayed: options.relayed,
            on_open: options.on_open.clone(),
            on_state_change: options.on_state_change.clone(),
            on_busy_change: options.on_busy_change.clone(),
            next_listener_id: Mutex::new(1),
        });
        if options.send_settings {
            let mut state = inner.lock_state();
            state.tier0.push_back(Frame::Settings(Settings {
                control_credit: budgets.control,
                max_bulk_payload: Some(if options.relayed {
                    RELAYED_BULK_PAYLOAD
                } else {
                    MAX_PAYLOAD as u32
                }),
                channels: options.supported_channels.clone(),
            }));
        }
        inner.wake.notify_one();

        // Control encoder task.
        let encoder_inner = inner.clone();
        let encoder_task = tokio::spawn(async move {
            let mut rx = control_out_rx;
            loop {
                let Some(message) = rx.recv().await else {
                    break;
                };
                {
                    let mut state = encoder_inner.lock_state();
                    state.control_encode_len = state.control_encode_len.saturating_sub(1);
                    if state.closed {
                        break;
                    }
                }
                let bytes = match serde_json::to_string(&message) {
                    Ok(bytes) => bytes.into_bytes(),
                    Err(_) => continue,
                };
                if bytes.len() > MAX_CONTROL_MESSAGE {
                    break;
                }
                {
                    let mut state = encoder_inner.lock_state();
                    if state.closed {
                        break;
                    }
                    state.ch1.outbound.push_back(Piece {
                        bytes,
                        offset: 0,
                        msg_end: true,
                    });
                }
                encoder_inner.wake.notify_one();
            }
            encoder_inner.end_all();
        });

        // Writer task.
        let writer_inner = inner.clone();
        let writer_task = tokio::spawn(async move {
            loop {
                let frame = {
                    let mut notify_count: Option<usize> = None;
                    let picked = {
                        let mut state = writer_inner.lock_state();
                        if state.closed {
                            None
                        } else {
                            writer_inner.pick_next_frame(&mut state, &mut notify_count)
                        }
                    };
                    if let Some(count) = notify_count {
                        writer_inner.notify_busy(count);
                    }
                    picked
                };
                let Some(frame) = frame else {
                    if writer_inner.lock_state().closed {
                        break;
                    }
                    writer_inner.wake.notified().await;
                    continue;
                };
                let plaintext = match encode_frame(&frame) {
                    Ok(plain) => plain,
                    Err(error) => {
                        tracing::warn!(target: "stark_machine_mux", "mux encode failed: {error}");
                        break;
                    }
                };
                let ciphertext = {
                    let mut ciphers = writer_inner.ciphers.lock().await;
                    match ciphers.encrypt(&plaintext) {
                        Ok(ciphertext) => ciphertext,
                        Err(error) => {
                            tracing::warn!(target: "stark_machine_mux", "mux encrypt failed: {error}");
                            break;
                        }
                    }
                };
                if writer_inner.tx.send(ciphertext).await.is_err() {
                    break;
                }
                writer_inner.notify_state();
            }
            writer_inner.end_all();
        });

        // Reader task.
        let reader_inner = inner.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                let ciphertext = {
                    let mut guard = rx.lock().await;
                    guard.recv().await
                };
                let Some(ciphertext) = ciphertext else {
                    break;
                };
                let plaintext = {
                    let mut ciphers = reader_inner.ciphers.lock().await;
                    match ciphers.decrypt(&ciphertext) {
                        Ok(plain) => plain,
                        Err(error) => {
                            tracing::warn!(target: "stark_machine_mux", "mux decrypt failed: {error}");
                            break;
                        }
                    }
                };
                let frame = match decode_frame(&plaintext) {
                    Ok(frame) => frame,
                    Err(error) => {
                        tracing::warn!(target: "stark_machine_mux", "mux frame decode failed: {error}");
                        break;
                    }
                };
                if let Err(error) = reader_inner.handle_frame(frame).await {
                    tracing::warn!(target: "stark_machine_mux", "mux link reader failed: {error}");
                    break;
                }
                reader_inner.notify_state();
                if reader_inner.lock_state().closed {
                    break;
                }
            }
            reader_inner.end_all();
        });

        Arc::new(MuxSession {
            inner,
            control_out: control_out_tx,
            messages_rx: tokio::sync::Mutex::new(Some(control_inbox_rx)),
            tasks: vec![
                encoder_task.abort_handle(),
                writer_task.abort_handle(),
                reader_task.abort_handle(),
            ],
        })
    }

    /// Queues a control-channel JSON message (dropped when closed).
    pub fn send(&self, message: Value) {
        {
            let mut state = self.inner.lock_state();
            if state.closed {
                return;
            }
            state.control_encode_len += 1;
        }
        let _ = self.control_out.send(message);
    }

    /// Next control-channel message with window accounting.
    pub async fn next_message(&self) -> Option<Value> {
        let mut guard = self.messages_rx.lock().await;
        let rx = guard.as_mut()?;
        let (message, bytes) = rx.recv().await?;
        {
            let mut state = self.inner.lock_state();
            state.ch1.inbox_bytes = state.ch1.inbox_bytes.saturating_sub(bytes);
            state.ch1.consumed = state.ch1.consumed.saturating_add(bytes as u32);
            state.control_inbox_len = state.control_inbox_len.saturating_sub(1);
            if state.control_inbox_len == 0 && state.ch1.pending_in_uncounted > 0 {
                state.ch1.consumed = state
                    .ch1
                    .consumed
                    .saturating_add(state.ch1.pending_in_uncounted as u32);
                state.ch1.pending_in_uncounted = 0;
            }
            self.inner.send_control_window_if_ready(&mut state);
        }
        self.inner.notify_state();
        Some(message)
    }

    /// Opens a dynamic channel (upstream `Session.open`).
    pub async fn open(
        &self,
        payload: OpenPayload,
        channel_class: ChannelClass,
    ) -> Result<Arc<MuxChannel>, ChannelError> {
        let inner = &self.inner;
        let key = budget_key(channel_class);
        let requested = inner.per_channel_cap_for(channel_class, payload.initial_credit());
        let min_required = if requested > 0 {
            requested.min(MIN_CHANNEL_WINDOW)
        } else {
            0
        };
        let reserved = inner.reserve_budget(key, requested, min_required).await?;
        let release_reserved = |inner: &SessionInner, reserved: u32| {
            let mut state = inner.lock_state();
            let current = inner.available(&state, key);
            inner.set_available(&mut state, key, current.saturating_add(reserved));
            inner.budget_notify.notify_waiters();
        };
        let (chan, rx, open_count, ack_rx) = {
            let mut state = inner.lock_state();
            if state.closed {
                drop(state);
                release_reserved(inner, reserved);
                return Err(ChannelError::link_closed());
            }
            if state.peer_goaway.is_some() || state.local_goaway {
                drop(state);
                release_reserved(inner, reserved);
                return Err(ChannelError::superseded());
            }
            if state.channels.len() + state.pending_incoming.len() >= MAX_CONCURRENT_CHANNELS {
                drop(state);
                release_reserved(inner, reserved);
                return Err(ChannelError::new(
                    reset_code::FLOW_CONTROL,
                    "Too many open channels",
                ));
            }
            if state.next_channel_id > MAX_WINDOW - 2 {
                drop(state);
                release_reserved(inner, reserved);
                return Err(ChannelError::new(
                    reset_code::FLOW_CONTROL,
                    "Channel ID space exhausted",
                ));
            }
            let id = state.next_channel_id;
            state.next_channel_id += 2;
            let open_with_budget = payload.with_credit(reserved);
            if let Err(error) = encode_frame(&Frame::Open {
                channel_id: id,
                open: open_with_budget.clone(),
            }) {
                drop(state);
                release_reserved(inner, reserved);
                return Err(ChannelError::new(
                    reset_code::PROTOCOL_ERROR,
                    format!("Invalid OPEN frame: {error}"),
                ));
            }
            let (ack_tx, ack_rx) = oneshot::channel();
            let is_bulk_read = matches!(payload, OpenPayload::BulkRead { .. });
            let (chan, rx) = make_dyn_chan(
                id,
                channel_class,
                reserved,
                0,
                false,
                is_bulk_read,
                Some(ack_tx),
            );
            state.channels.insert(id, chan.clone());
            if channel_class == ChannelClass::Pty {
                state.tier2_order.push_back(id);
            } else {
                state.tier3_order.push_back(id);
            }
            state.tier0.push_back(Frame::Open {
                channel_id: id,
                open: open_with_budget,
            });
            let open_count = state.channels.len();
            (chan, rx, open_count, ack_rx)
        };
        inner.wake.notify_one();
        inner.notify_busy(open_count);
        struct OpenCancelGuard {
            inner: Arc<SessionInner>,
            channel: Arc<DynChan>,
            armed: bool,
        }
        impl Drop for OpenCancelGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.inner.abort_open(&self.channel);
                }
            }
        }
        let mut guard = OpenCancelGuard {
            inner: inner.clone(),
            channel: chan.clone(),
            armed: true,
        };
        let outcome = ack_rx.await;
        guard.armed = false;
        match outcome {
            Ok(Ok(ack)) => Ok(Arc::new(MuxChannel {
                id: chan.id,
                ack,
                hub: inner.clone(),
                chan,
                rx: tokio::sync::Mutex::new(Some(rx)),
            })),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(ChannelError::new(reset_code::CANCEL, "Link closed")),
        }
    }

    pub fn go_away(&self, code: u8, reason: Option<&str>) {
        let mut state = self.inner.lock_state();
        if state.closed {
            return;
        }
        state.local_goaway = true;
        let last = state.last_remote_channel_id;
        state.tier0.push_back(Frame::GoAway {
            last_channel_id: last,
            code,
            reason: truncate_reason(reason),
        });
        drop(state);
        self.inner.budget_notify.notify_waiters();
        self.inner.wake.notify_one();
    }

    /// Whether this link is relayed (upstream `isRelayedLink`);
    /// selects the smaller relayed bulk credits/payload caps.
    pub fn is_relayed(&self) -> bool {
        self.inner.relayed
    }

    pub fn snapshot(&self) -> Option<ResumableState> {
        let state = self.inner.lock_state();
        if state.closed
            || state.local_goaway
            || state.peer_goaway.is_some()
            || !state.channels.is_empty()
            || !state.pending_incoming.is_empty()
            || !state.tier0.is_empty()
            || !state.ch1.outbound.is_empty()
            || state.ch1.pending_in_bytes > 0
            || state.ch1.inbox_bytes > 0
            || state.control_inbox_len > 0
            || state.control_encode_len > 0
            || state.ch1.sending_partial
            || state.ch1.receiving_partial
        {
            return None;
        }
        Some(ResumableState {
            control_send_credit: state.ch1.send_credit,
            control_recv_credit: state.ch1.recv_credit,
            control_consumed: state.ch1.consumed,
            control_window: state.ch1.window,
            next_channel_id: state.next_channel_id,
            last_remote_channel_id: state.last_remote_channel_id,
            peer_max_bulk_payload: state.peer_max_bulk_payload,
            peer_settings_received: state.peer_settings_received,
        })
    }

    pub fn open_channels(&self) -> usize {
        self.inner.lock_state().channels.len()
    }

    pub fn on_channels_change(&self, listener: Arc<dyn Fn(usize) + Send + Sync>) -> u64 {
        let id = *self
            .inner
            .next_listener_id
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *self
            .inner
            .next_listener_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = id + 1;
        self.inner.lock_state().listeners.push((id, listener));
        id
    }

    pub fn remove_channels_listener(&self, id: u64) {
        self.inner
            .lock_state()
            .listeners
            .retain(|(existing, _)| *existing != id);
    }

    pub fn bulk_budget(&self) -> u32 {
        self.inner.budgets.bulk
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock_state().closed
    }
}

impl Drop for MuxSession {
    fn drop(&mut self) {
        self.inner.end_all();
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_link::REKEY_INTERVAL;
    use crate::machine_noise::{Handshake, key_pair};
    use serde_json::json;
    use std::time::Duration;

    fn hex_decode(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex"))
            .collect()
    }

    fn hex_encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn expected_frame(entry: &Value) -> Frame {
        match entry["kind"].as_str().expect("kind") {
            "Settings" => Frame::Settings(decode_settings(&entry["settings"]).expect("settings")),
            "Open" => Frame::Open {
                channel_id: entry["channelID"].as_u64().expect("channelID") as u32,
                open: decode_open(&entry["open"]).expect("open"),
            },
            "OpenAck" => Frame::OpenAck {
                channel_id: entry["channelID"].as_u64().expect("channelID") as u32,
                ack: decode_ack(&entry["ack"]).expect("ack"),
            },
            "Data" => Frame::Data {
                channel_id: entry["channelID"].as_u64().expect("channelID") as u32,
                fin: entry["fin"].as_bool().expect("fin"),
                msg_end: entry["msgEnd"].as_bool().expect("msgEnd"),
                payload: hex_decode(entry["payloadHex"].as_str().expect("payloadHex")),
            },
            "WindowUpdate" => Frame::WindowUpdate {
                channel_id: entry["channelID"].as_u64().expect("channelID") as u32,
                increment: entry["increment"].as_u64().expect("increment") as u32,
            },
            "Reset" => Frame::Reset {
                channel_id: entry["channelID"].as_u64().expect("channelID") as u32,
                code: entry["code"].as_u64().expect("code") as u8,
                reason: entry
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            "GoAway" => Frame::GoAway {
                last_channel_id: entry["lastChannelID"].as_u64().expect("last") as u32,
                code: entry["code"].as_u64().expect("code") as u8,
                reason: entry
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            },
            other => panic!("unknown vector kind {other}"),
        }
    }

    #[test]
    fn fixture_vectors_round_trip() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../vendor/opencode/packages/core/test/fixture/mux-v1-vectors.json"
        ))
        .expect("fixture parses");
        assert_eq!(fixture["headerLen"], 5);
        assert_eq!(fixture["maxPayload"], MAX_PAYLOAD);
        for entry in fixture["valid"].as_array().expect("valid") {
            let name = entry["name"].as_str().expect("name");
            let hex = entry["hex"].as_str().expect("hex");
            let expected = expected_frame(entry);
            let encoded = encode_frame(&expected)
                .unwrap_or_else(|error| panic!("{name}: encode failed: {error}"));
            assert_eq!(hex_encode(&encoded), hex, "{name}: encoded bytes differ");
            let decoded = decode_frame(&hex_decode(hex))
                .unwrap_or_else(|error| panic!("{name}: decode failed: {error}"));
            assert_eq!(decoded, expected, "{name}: frame mismatch");
        }
        for entry in fixture["invalid"].as_array().expect("invalid") {
            let name = entry["name"].as_str().expect("name");
            let hex = entry["hex"].as_str().expect("hex");
            assert!(
                decode_frame(&hex_decode(hex)).is_err(),
                "{name}: invalid vector decoded successfully"
            );
        }
    }

    fn cipher_pair() -> (Rekeying, Rekeying) {
        let initiator_static = key_pair(&[7u8; 32]).unwrap();
        let responder_static = key_pair(&[9u8; 32]).unwrap();
        let initiator_eph = key_pair(&[11u8; 32]).unwrap();
        let responder_eph = key_pair(&[13u8; 32]).unwrap();
        let mut initiator = Handshake::new(
            true,
            b"opencode-link-v1",
            initiator_static,
            Some(initiator_eph),
        )
        .unwrap();
        let mut responder = Handshake::new(
            false,
            b"opencode-link-v1",
            responder_static,
            Some(responder_eph),
        )
        .unwrap();
        let m1 = initiator.write(&[]).unwrap();
        responder.read(&m1).unwrap();
        let m2 = responder.write(&[]).unwrap();
        initiator.read(&m2).unwrap();
        let m3 = initiator.write(&[]).unwrap();
        responder.read(&m3).unwrap();
        (
            Rekeying::new(initiator.split().unwrap(), REKEY_INTERVAL),
            Rekeying::new(responder.split().unwrap(), REKEY_INTERVAL),
        )
    }

    fn carrier_pair() -> (
        CarrierSender,
        CarrierReceiver,
        CarrierSender,
        CarrierReceiver,
    ) {
        let (home_tx, worker_rx) = mpsc::channel(1024);
        let (worker_tx, home_rx) = mpsc::channel(1024);
        (
            home_tx,
            Arc::new(tokio::sync::Mutex::new(worker_rx)),
            worker_tx,
            Arc::new(tokio::sync::Mutex::new(home_rx)),
        )
    }

    #[tokio::test]
    async fn paired_sessions_exchange_control_and_bulk() {
        let (home_ciphers, worker_ciphers) = cipher_pair();
        let (home_tx, worker_rx, worker_tx, home_rx) = carrier_pair();
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let worker_payload = payload.clone();
        let worker = MuxSession::open_session(
            worker_tx,
            worker_rx,
            Arc::new(tokio::sync::Mutex::new(worker_ciphers)),
            MuxOptions {
                role: Role::Worker,
                budgets: Budgets {
                    bulk: 128 * 1024,
                    ..Budgets::default()
                },
                on_open: Some(Arc::new(move |incoming: IncomingChannel| {
                    let payload = worker_payload.clone();
                    Box::pin(async move {
                        let Some(channel) = incoming
                            .accept(
                                1024 * 1024,
                                Some(json!({"type": "file", "size": 200_000, "mtimeMs": 0})),
                            )
                            .await
                        else {
                            return;
                        };
                        tokio::spawn(async move {
                            for chunk in payload.chunks(50_000) {
                                if channel.send(chunk, false).await.is_err() {
                                    return;
                                }
                            }
                            let _ = channel.finish().await;
                        });
                    })
                })),
                ..MuxOptions::new(Role::Worker)
            },
        )
        .await;
        let home = MuxSession::open_session(
            home_tx,
            home_rx,
            Arc::new(tokio::sync::Mutex::new(home_ciphers)),
            MuxOptions {
                budgets: Budgets {
                    bulk: 128 * 1024,
                    ..Budgets::default()
                },
                ..MuxOptions::new(Role::Home)
            },
        )
        .await;

        // Control channel both ways.
        home.send(json!({"type": "fs", "call": "list", "id": "c1"}));
        let got = tokio::time::timeout(Duration::from_secs(5), worker.next_message())
            .await
            .expect("worker receives control message")
            .expect("control message present");
        assert_eq!(got["id"], "c1");
        worker.send(json!({"type": "fs", "id": "c1", "result": []}));
        let got = tokio::time::timeout(Duration::from_secs(5), home.next_message())
            .await
            .expect("home receives control reply")
            .expect("reply present");
        assert_eq!(got["type"], "fs");

        // Bulk read: home opens, worker accepts and streams 200 KiB
        // through a 64 KiB window (flow-controlled by updates).
        let channel = tokio::time::timeout(
            Duration::from_secs(5),
            home.open(
                OpenPayload::BulkRead {
                    path: "/work/data.bin".to_string(),
                    range: Some((0, 200_000)),
                    initial_credit: 1024 * 1024,
                },
                ChannelClass::Bulk,
            ),
        )
        .await
        .expect("open completes")
        .expect("open ack ok");
        assert_eq!(channel.ack.info.as_ref().expect("info")["size"], 200_000);
        let mut received: Vec<u8> = Vec::new();
        let collect = async {
            while let Some(chunk) = channel.recv().await {
                received.extend_from_slice(&chunk.expect("chunk ok"));
            }
        };
        tokio::time::timeout(Duration::from_secs(10), collect)
            .await
            .expect("bulk transfer completes");
        assert_eq!(received, payload);
    }

    #[tokio::test]
    async fn snapshot_round_trip_preserves_channel_ids() {
        let (home_ciphers, worker_ciphers) = cipher_pair();
        let (home_tx, worker_rx, worker_tx, home_rx) = carrier_pair();
        let worker = MuxSession::open_session(
            worker_tx,
            worker_rx,
            Arc::new(tokio::sync::Mutex::new(worker_ciphers)),
            MuxOptions {
                on_open: Some(Arc::new(move |incoming: IncomingChannel| {
                    Box::pin(async move {
                        let _ = incoming.accept(1024, None).await;
                    })
                })),
                ..MuxOptions::new(Role::Worker)
            },
        )
        .await;
        let home = MuxSession::open_session(
            home_tx,
            home_rx,
            Arc::new(tokio::sync::Mutex::new(home_ciphers)),
            MuxOptions::new(Role::Home),
        )
        .await;
        home.send(json!({"type": "ping"}));
        let _ = tokio::time::timeout(Duration::from_secs(5), worker.next_message())
            .await
            .unwrap();
        // Let settings/control exchanges settle, then drain state.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let snapshot = home.snapshot().expect("eligible snapshot");
        assert_eq!(snapshot.next_channel_id, 3);
        assert!(snapshot.peer_settings_received);
        drop(worker);
        drop(home);
    }

    #[test]
    fn bulk_write_outcome_codec_matches_upstream() {
        assert_eq!(
            encode_bulk_write_outcome(&BulkWriteOutcome::Ok).unwrap(),
            r#"{"ok":true}"#
        );
        let failed = json!({"kind": "failed", "message": "no space left on device"});
        assert_eq!(
            encode_bulk_write_outcome(&BulkWriteOutcome::Err(failed.clone())).unwrap(),
            r#"{"ok":false,"error":{"kind":"failed","message":"no space left on device"}}"#
        );
        let wrong = json!({"kind": "wrong_kind", "message": "not a file", "actual": "directory"});
        assert_eq!(
            encode_bulk_write_outcome(&BulkWriteOutcome::Err(wrong.clone())).unwrap(),
            r#"{"ok":false,"error":{"kind":"wrong_kind","message":"not a file","actual":"directory"}}"#
        );
        assert_eq!(
            decode_bulk_write_outcome(r#"{"ok":true}"#),
            Some(BulkWriteOutcome::Ok)
        );
        assert_eq!(
            decode_bulk_write_outcome(
                r#"{"ok":false,"error":{"kind":"not_found","message":"missing"}}"#
            ),
            Some(BulkWriteOutcome::Err(
                json!({"kind": "not_found", "message": "missing"})
            ))
        );
        assert_eq!(
            decode_bulk_write_outcome(
                r#"{"ok":false,"error":{"kind":"wrong_kind","message":"x","actual":"symlink"}}"#
            ),
            Some(BulkWriteOutcome::Err(
                json!({"kind": "wrong_kind", "message": "x", "actual": "symlink"})
            ))
        );
        assert_eq!(decode_bulk_write_outcome("not json"), None);
        assert_eq!(decode_bulk_write_outcome(r#"{"ok":false}"#), None);
        assert_eq!(
            decode_bulk_write_outcome(
                r#"{"ok":false,"error":{"kind":"wrong_kind","message":"x"}}"#
            ),
            None
        );
        assert_eq!(
            decode_bulk_write_outcome(
                r#"{"ok":false,"error":{"kind":"wrong_kind","message":"x","actual":"socket"}}"#
            ),
            None
        );
        assert_eq!(
            decode_bulk_write_outcome(r#"{"ok":false,"error":{"kind":"bogus","message":"x"}}"#),
            None
        );
        assert_eq!(decode_bulk_write_outcome(r#"{"ok":"yes"}"#), None);
        assert_eq!(
            decode_bulk_write_outcome(r#"{"ok":false,"error":{"kind":"failed","message":5}}"#),
            None
        );
        assert!(
            encode_bulk_write_outcome(&BulkWriteOutcome::Err(json!({"kind":"failed"}))).is_err()
        );
        assert_eq!(
            decode_bulk_write_outcome(r#"{"ok":true,"extra":1}"#),
            Some(BulkWriteOutcome::Ok)
        );
    }

    #[tokio::test]
    async fn dropping_open_resets_channel_and_releases_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let budgets = Budgets {
            bulk: 64 * 1024,
            ..Budgets::default()
        };
        let (home_ciphers, worker_ciphers) = cipher_pair();
        let (home_tx, worker_rx, worker_tx, home_rx) = carrier_pair();
        let ready = Arc::new(Notify::new());
        let go = Arc::new(Notify::new());
        let worker_ready = ready.clone();
        let worker_go = go.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = calls.clone();
        let (result_tx, mut result_rx) = mpsc::unbounded_channel::<bool>();
        let worker = MuxSession::open_session(
            worker_tx,
            worker_rx,
            Arc::new(tokio::sync::Mutex::new(worker_ciphers)),
            MuxOptions {
                on_open: Some(Arc::new(move |incoming: IncomingChannel| {
                    let ready = worker_ready.clone();
                    let go = worker_go.clone();
                    let result_tx = result_tx.clone();
                    let index = worker_calls.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        if index == 0 {
                            ready.notify_one();
                            go.notified().await;
                        }
                        let accepted = incoming.accept(0, None).await.is_some();
                        let _ = result_tx.send(accepted);
                    })
                })),
                ..MuxOptions::new(Role::Worker)
            },
        )
        .await;
        let home = MuxSession::open_session(
            home_tx,
            home_rx,
            Arc::new(tokio::sync::Mutex::new(home_ciphers)),
            MuxOptions {
                budgets,
                ..MuxOptions::new(Role::Home)
            },
        )
        .await;
        // First open requests the full capped channel credit (64 KiB =
        // the whole bulk budget).
        let opening = {
            let home = home.clone();
            tokio::spawn(async move {
                home.open(
                    OpenPayload::BulkRead {
                        path: "/x".to_string(),
                        range: None,
                        initial_credit: PER_CHANNEL_BULK_CREDIT,
                    },
                    ChannelClass::Bulk,
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), ready.notified())
            .await
            .expect("worker saw OPEN");
        // Cancel the pending open before the worker answers.
        opening.abort();
        let _ = opening.await;
        assert_eq!(home.open_channels(), 0, "cancelled open releases channel");
        // Wait for the Reset to reach the worker (pending entry cleared
        // and connection quiescent) instead of sleeping a fixed time.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while worker.snapshot().is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "worker never became quiescent after cancel Reset"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        go.notify_one();
        let accepted = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
            .await
            .expect("worker accept settles")
            .expect("result present");
        assert!(!accepted, "worker refuses accept after cancel reset");
        let mut snapshot = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while snapshot.is_none() {
            snapshot = home.snapshot();
            if snapshot.is_some() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "home never became quiescent after cancelled open"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(snapshot.expect("home quiescent").next_channel_id, 5);
        // Second open needs 4096 bytes of bulk budget: it would block
        // forever if the cancelled open had leaked its 64 KiB reserve.
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            home.open(
                OpenPayload::BulkWrite {
                    path: "/y".to_string(),
                    mode: "write".to_string(),
                    initial_credit: 4096,
                },
                ChannelClass::Bulk,
            )
            .await
        })
        .await
        .expect("second open does not deadlock on leaked budget")
        .expect("second open succeeds");
        let accepted = tokio::time::timeout(Duration::from_secs(5), result_rx.recv())
            .await
            .expect("worker second accept settles")
            .expect("second result present");
        assert!(accepted, "worker accepts second channel");
        second.reset(reset_code::CANCEL, Some("done"));
        drop(worker);
        drop(home);
    }

    #[test]
    fn decode_validates_open_ack_and_safe_ranges() {
        // OpenAck info/fsError are schema-validated on decode.
        let bad_info = pack_frame(
            kind::OPEN_ACK,
            0,
            3,
            br#"{"ok":true,"initialCredit":0,"info":null}"#,
        )
        .unwrap();
        assert!(decode_frame(&bad_info).is_err());
        let wrong_type = pack_frame(
            kind::OPEN_ACK,
            0,
            3,
            br#"{"ok":true,"initialCredit":0,"info":{"type":"socket","size":1,"mtimeMs":0}}"#,
        )
        .unwrap();
        assert!(decode_frame(&wrong_type).is_err());
        let bad_fs_error = pack_frame(
            kind::OPEN_ACK,
            0,
            3,
            br#"{"ok":false,"code":4,"message":"x","fsError":{"kind":"wrong_kind","message":"x","actual":"socket"}}"#,
        )
        .unwrap();
        assert!(decode_frame(&bad_fs_error).is_err());
        // Open range values beyond MAX_SAFE_INTEGER are rejected.
        let unsafe_range = pack_frame(
            kind::OPEN,
            0,
            3,
            br#"{"kind":"bulk-read","path":"/x","range":{"offset":9007199254740992,"length":1},"initialCredit":0}"#,
        )
        .unwrap();
        assert!(decode_frame(&unsafe_range).is_err());
        let safe_range = pack_frame(
            kind::OPEN,
            0,
            3,
            br#"{"kind":"bulk-read","path":"/x","range":{"offset":0,"length":9007199254740991},"initialCredit":0}"#,
        )
        .unwrap();
        assert!(decode_frame(&safe_range).is_ok());
        // Encoding validates OpenAck fields too.
        assert!(
            encode_frame(&Frame::OpenAck {
                channel_id: 3,
                ack: OpenAckPayload::Ok {
                    initial_credit: 0,
                    info: Some(json!({"type": "file"})),
                },
            })
            .is_err()
        );
        assert!(
            encode_frame(&Frame::OpenAck {
                channel_id: 3,
                ack: OpenAckPayload::Err {
                    code: 4,
                    message: "x".to_string(),
                    fs_error: Some(json!({"kind": "not_found"})),
                },
            })
            .is_err()
        );
    }
}
