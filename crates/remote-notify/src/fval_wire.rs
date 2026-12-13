//! Zero-dependency Part 1 `fval::wire` (`fval2`) framed `TaggedRecord` codec.
//!
//! Matches the wire layout implemented in `/ws/fval/crates/fval/src/wire.rs` and
//! `/ws/ssh-mesh/crates/mesh/src/cbor.rs`:
//! - Inline unsigned ints `0..=127` (`0x00..=0x7F`), `UINT_1..8` (`0xE0..=0xE3` LE)
//! - Inline bytes `0..=79` B (`0x80..=0xCF`), `BYTES_1..4` (`0xE8..=0xEA` LE), `BYTES_CHUNKED` (`0xEB`)
//! - Inline negative ints `-1..=-16` (`0xD0..=0xDF`), `NEG_1..8` (`0xE4..=0xE7` LE)
//! - `NONE` (`0xF0`), `LIST` (`0xF1`), `SET` (`0xF2`), `MAP` (`0xF3`), `TAGGED` (`0xF4`)
//! - `VEC` (`0xF5`), `F32` (`0xF7`), `F64` (`0xF8`), `FALSE` (`0xF9`), `TRUE` (`0xFA`)
//! - `EOM` (`0xFE`, closes all open containers), `BREAK` (`0xFF`, closes one container)

use crate::json::{self, JsonValue};
use anyhow::{anyhow, bail, ensure, Context, Result};

mod op {
    pub const UINT_1: u8 = 0xE0;
    pub const UINT_8: u8 = 0xE3;
    pub const NEG_1: u8 = 0xE4;
    pub const NEG_8: u8 = 0xE7;
    pub const BYTES_1: u8 = 0xE8;
    pub const BYTES_4: u8 = 0xEB - 1;
    pub const BYTES_CHUNKED: u8 = 0xEB;
    pub const NONE: u8 = 0xF0;
    pub const LIST: u8 = 0xF1;
    pub const SET: u8 = 0xF2;
    pub const MAP: u8 = 0xF3;
    pub const TAGGED: u8 = 0xF4;
    pub const VEC: u8 = 0xF5;
    pub const F32: u8 = 0xF7;
    pub const F64: u8 = 0xF8;
    pub const FALSE: u8 = 0xF9;
    pub const TRUE: u8 = 0xFA;
    pub const EOM: u8 = 0xFE;
    pub const BREAK: u8 = 0xFF;
}

const MAX_DEPTH: usize = 32;
const MAX_ITEMS: usize = 65_536;

/// Returns `true` when the first byte opens a Part 1 `TAGGED` (`0xF4`) or `MAP` (`0xF3`) record.
#[inline]
pub const fn is_record_prefix(byte: u8) -> bool {
    matches!(byte, op::TAGGED | op::MAP)
}

/// Decoded inbound `fval::wire` request/notification mapped onto `notify.proto`.
#[derive(Clone, Debug, PartialEq)]
pub struct FvalRequest {
    pub component: String,
    pub method: String,
    pub id: Option<JsonValue>,
    pub params: JsonValue,
}

#[derive(Debug)]
enum WireErr {
    NeedMore,
    Invalid(String),
}

impl From<WireErr> for anyhow::Error {
    fn from(e: WireErr) -> Self {
        match e {
            WireErr::NeedMore => anyhow!("truncated fval wire record"),
            WireErr::Invalid(m) => anyhow!("invalid fval wire record: {m}"),
        }
    }
}

type WResult<T> = std::result::Result<T, WireErr>;

/// Probes `buf` for one complete Part 1 `TAGGED` or `MAP` record.
/// Returns `Ok(Some(end))` when a complete record ends at `end` (including any
/// terminating `BREAK` or `EOM`), `Ok(None)` when more bytes are needed, or `Err`
/// if malformed or exceeding `max_len`.
pub fn probe_record_end(buf: &[u8], max_len: usize) -> Result<Option<usize>> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    if !is_record_prefix(first) {
        bail!("invalid fval wire prefix byte 0x{first:02x}");
    }
    let mut dec = Decoder::new(buf);
    match dec.skip_value(0) {
        Ok(()) => {
            if buf.get(dec.pos) == Some(&op::EOM) {
                dec.pos += 1;
            }
            ensure!(
                dec.pos <= max_len,
                "fval wire record exceeds {max_len} bytes"
            );
            Ok(Some(dec.pos))
        }
        Err(WireErr::NeedMore) => {
            if buf.len() >= max_len {
                bail!("fval wire record exceeds {max_len} bytes");
            }
            Ok(None)
        }
        Err(WireErr::Invalid(m)) => bail!("invalid fval wire record: {m}"),
    }
}

/// Decodes one complete `fval::wire` request/notification into normalized method + JSON params.
pub fn decode_request(bytes: &[u8]) -> Result<FvalRequest> {
    let mut dec = Decoder::new(bytes);
    let mut component: Option<String> = None;
    let mut method: Option<String> = None;
    let mut id: Option<JsonValue> = None;
    let mut raw_env: Option<RawValue> = None;
    let mut raw_params: Vec<RawValue> = Vec::new();
    let mut saw_reply_field = false;

    dec.visit_map_like(0, |key, dec, depth| {
        let tag = key.as_u64();
        match tag {
            Some(1) => {
                let name = match dec.read_raw(depth + 1)? {
                    RawValue::StringOrBytes(b) => {
                        std::str::from_utf8(&b).context("component UTF-8")?.to_string()
                    }
                    RawValue::Uint(id) => match id {
                        0 | 1 => "notify".to_string(),
                        other => format!("@{other}"),
                    },
                    _ => bail!("fval component must be string or tag"),
                };
                component = Some(name);
            }
            Some(2) => {
                let name = match dec.read_raw(depth + 1)? {
                    RawValue::StringOrBytes(b) => {
                        std::str::from_utf8(&b).context("method UTF-8")?.to_string()
                    }
                    RawValue::Uint(id) => method_name_from_id(id)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("@{id}")),
                    _ => bail!("fval method must be string or numeric method_id"),
                };
                method = Some(name);
            }
            Some(3) => {
                id = Some(raw_to_json(&dec.read_raw(depth + 1)?)?);
            }
            Some(4) => {
                let v = dec.read_raw(depth + 1)?;
                let RawValue::List(items) = v else {
                    bail!("fval params (tag 4) must be a list");
                };
                raw_params = items;
            }
            Some(5) => {
                raw_env = Some(dec.read_raw(depth + 1)?);
            }
            Some(6 | 7) => {
                let _ = dec.read_raw(depth + 1)?;
                saw_reply_field = true;
            }
            Some(8 | 9 | 10) => {
                let _ = dec.read_raw(depth + 1)?;
            }
            _ => {
                let _ = dec.read_raw(depth + 1)?;
            }
        }
        Ok(())
    })?;

    ensure!(!saw_reply_field, "expected request record, got reply");
    let raw_method = method.context("fval request missing method (key 2)")?;
    let short_method = raw_method
        .strip_prefix("notify.")
        .unwrap_or(raw_method.as_str())
        .to_string();
    let comp = component.unwrap_or_else(|| "notify".to_string());
    if !comp.is_empty() && comp != "notify" && comp != "remote.notify" && comp != "mcp" {
        bail!("unknown fval component '{comp}'");
    }

    let params = if let Some(env_val) = raw_env {
        map_env_to_json(&short_method, env_val)?
    } else if !raw_params.is_empty() {
        // Positional arg compatibility for id-only methods.
        if let Some(first) = raw_params.into_iter().next() {
            let v = raw_to_json(&first)?;
            if matches!(v, JsonValue::Object(_)) {
                v
            } else {
                json::obj(vec![("id", v)])
            }
        } else {
            JsonValue::Object(Vec::new())
        }
    } else {
        JsonValue::Object(Vec::new())
    };

    Ok(FvalRequest {
        component: comp,
        method: raw_method,
        id,
        params,
    })
}

/// Decodes a `TaggedRecord` reply (`key 6 result` or `key 7 error`).
pub fn decode_reply(bytes: &[u8]) -> Result<JsonValue> {
    let mut dec = Decoder::new(bytes);
    let mut result: Option<JsonValue> = None;
    let mut error: Option<JsonValue> = None;

    dec.visit_map_like(0, |key, dec, depth| {
        match key.as_u64() {
            Some(6) => result = Some(raw_to_json(&dec.read_raw(depth + 1)?)?),
            Some(7) => error = Some(raw_to_json(&dec.read_raw(depth + 1)?)?),
            _ => {
                let _ = dec.read_raw(depth + 1)?;
            }
        }
        Ok(())
    })?;

    if let Some(err) = error {
        if let Some(msg) = err.get("message").and_then(JsonValue::as_str) {
            bail!("remote error: {msg}");
        }
        bail!("remote error: {}", err.to_json_string());
    }
    Ok(result.unwrap_or(JsonValue::Null))
}

/// Encodes a `TaggedRecord` request (`component`, `method`, optional `id`, `env`, optional `to`).
/// Root envelope keys are strictly ascending (`1, 2, 3, 5, 9`).
pub fn encode_request(
    component: &str,
    method: &str,
    id: Option<&JsonValue>,
    params: &JsonValue,
    to: Option<&str>,
) -> Result<Vec<u8>> {
    let mut enc = Encoder::new();
    enc.byte(op::TAGGED);
    enc.u64(1);
    enc.str_bytes(component.as_bytes())?;
    enc.u64(2);
    enc.str_bytes(method.as_bytes())?;
    if let Some(id_val) = id {
        enc.u64(3);
        enc.value(id_val)?;
    }
    if let Some(fields) = params.as_object() {
        if !fields.is_empty() {
            enc.u64(5);
            enc.value(params)?;
        }
    }
    if let Some(dest) = to.filter(|s| !s.is_empty()) {
        enc.u64(9);
        enc.str_bytes(dest.as_bytes())?;
    }
    enc.byte(op::BREAK);
    Ok(enc.buf)
}

/// Encodes a one-way `TaggedRecord` event/notification (`RecordKind::Message`, no `id`).
pub fn encode_message(component: &str, method: &str, params: &JsonValue) -> Result<Vec<u8>> {
    encode_request(component, method, None, params, None)
}

/// Encodes a `TaggedRecord` success reply (`1: "", 2: "", 3: id, 6: result`).
pub fn encode_result(id: &JsonValue, result: &JsonValue) -> Result<Vec<u8>> {
    let mut enc = Encoder::new();
    enc.byte(op::TAGGED);
    enc.u64(1);
    enc.str_bytes(b"")?;
    enc.u64(2);
    enc.str_bytes(b"")?;
    enc.u64(3);
    enc.value(id)?;
    enc.u64(6);
    enc.value(result)?;
    enc.byte(op::BREAK);
    Ok(enc.buf)
}

/// Encodes a `TaggedRecord` error reply (`1: "", 2: "", 3: id|null, 7: {code, message}`).
pub fn encode_error(id: Option<&JsonValue>, code: i32, message: &str) -> Result<Vec<u8>> {
    let err_obj = json::obj(vec![
        ("code", JsonValue::Int(i64::from(code))),
        ("message", JsonValue::Str(message.to_string())),
    ]);
    let mut enc = Encoder::new();
    enc.byte(op::TAGGED);
    enc.u64(1);
    enc.str_bytes(b"")?;
    enc.u64(2);
    enc.str_bytes(b"")?;
    enc.u64(3);
    enc.value(id.unwrap_or(&JsonValue::Null))?;
    enc.u64(7);
    enc.value(&err_obj)?;
    enc.byte(op::BREAK);
    Ok(enc.buf)
}

fn method_name_from_id(id: u64) -> Option<&'static str> {
    match id {
        1 => Some("send"),
        2 => Some("list"),
        3 => Some("read"),
        4 => Some("unread"),
        5 => Some("archive"),
        6 => Some("delete"),
        7 => Some("dismiss"),
        8 => Some("action"),
        9 => Some("subscribe"),
        10 => Some("status"),
        _ => None,
    }
}

fn field_name_from_tag(method: &str, tag: u64) -> Option<&'static str> {
    match (method, tag) {
        ("send", 1) => Some("topic"),
        ("send", 2) => Some("title"),
        ("send", 3) => Some("message"),
        ("send", 4) => Some("priority"),
        ("send", 5) => Some("tags"),
        ("send", 6) => Some("sequence_id"),
        ("send", 7) => Some("click"),
        ("send", 8) => Some("actions"),
        ("send", 9) => Some("app"),
        ("send", 10) => Some("host"),
        ("send", 11) => Some("replaces_id"),
        ("send", 12) => Some("timeout_ms"),
        ("send", 13) => Some("transient"),
        ("send", 14) => Some("resident"),

        ("list", 1) => Some("unread_only"),
        ("list", 2) => Some("include_archived"),
        ("list", 3) => Some("topic"),
        ("list", 4) => Some("app"),
        ("list", 5) => Some("limit"),

        ("read" | "unread" | "archive" | "delete" | "dismiss", 1) => Some("id"),

        ("action", 1) => Some("id"),
        ("action", 2) => Some("key"),

        ("subscribe", 1) => Some("locked_display"),
        ("subscribe", 2) => Some("topics"),

        _ => None,
    }
}

fn action_field_name_from_tag(tag: u64) -> Option<&'static str> {
    match tag {
        1 => Some("id"),
        2 => Some("label"),
        3 => Some("action"),
        4 => Some("url"),
        5 => Some("clear"),
        _ => None,
    }
}

fn map_env_to_json(method: &str, env: RawValue) -> Result<JsonValue> {
    let RawValue::Map(entries) = env else {
        bail!("fval env (tag 5) must be a MAP or TAGGED container");
    };
    let mut fields = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        let name = match k {
            RawKey::Uint(tag) => field_name_from_tag(method, tag)
                .map(str::to_string)
                .unwrap_or_else(|| tag.to_string()),
            RawKey::Str(s) => s,
        };
        let mapped = if method == "send" && name == "actions" {
            map_actions_raw(v)?
        } else {
            raw_to_json(&v)?
        };
        fields.push((name, mapped));
    }
    Ok(JsonValue::Object(fields))
}

fn map_actions_raw(val: RawValue) -> Result<JsonValue> {
    let RawValue::List(items) = val else {
        return raw_to_json(&val);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let RawValue::Map(entries) = item else {
            bail!("fval Action element must be a MAP or TAGGED container");
        };
        let mut fields = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            let name = match k {
                RawKey::Uint(tag) => action_field_name_from_tag(tag)
                    .map(str::to_string)
                    .unwrap_or_else(|| tag.to_string()),
                RawKey::Str(s) => s,
            };
            fields.push((name, raw_to_json(&v)?));
        }
        out.push(JsonValue::Object(fields));
    }
    Ok(JsonValue::Array(out))
}

#[derive(Clone, Debug)]
enum RawKey {
    Uint(u64),
    Str(String),
}

impl RawKey {
    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(n) => Some(*n),
            Self::Str(s) => s.parse::<u64>().ok(),
        }
    }

    fn into_string(self) -> String {
        match self {
            Self::Uint(n) => n.to_string(),
            Self::Str(s) => s,
        }
    }
}

#[derive(Clone, Debug)]
enum RawValue {
    Null,
    Bool(bool),
    Uint(u64),
    Neg(i64),
    F32(f32),
    F64(f64),
    StringOrBytes(Vec<u8>),
    List(Vec<RawValue>),
    Map(Vec<(RawKey, RawValue)>),
}

fn raw_to_json(v: &RawValue) -> Result<JsonValue> {
    match v {
        RawValue::Null => Ok(JsonValue::Null),
        RawValue::Bool(b) => Ok(JsonValue::Bool(*b)),
        RawValue::Uint(u) => {
            if let Ok(i) = i64::try_from(*u) {
                Ok(JsonValue::Int(i))
            } else {
                Ok(JsonValue::Float(*u as f64))
            }
        }
        RawValue::Neg(i) => Ok(JsonValue::Int(*i)),
        RawValue::F32(f) => Ok(JsonValue::Float(f64::from(*f))),
        RawValue::F64(f) => Ok(JsonValue::Float(*f)),
        RawValue::StringOrBytes(b) => {
            let s = String::from_utf8(b.clone()).unwrap_or_else(|_| bytes_to_hex(b));
            Ok(JsonValue::Str(s))
        }
        RawValue::List(items) => {
            let mut arr = Vec::with_capacity(items.len());
            for item in items {
                arr.push(raw_to_json(item)?);
            }
            Ok(JsonValue::Array(arr))
        }
        RawValue::Map(entries) => {
            let mut obj = Vec::with_capacity(entries.len());
            for (k, val) in entries {
                obj.push((k.clone().into_string(), raw_to_json(val)?));
            }
            Ok(JsonValue::Object(obj))
        }
    }
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    items: usize,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            items: 0,
        }
    }

    fn bump_items(&mut self) -> WResult<()> {
        self.items += 1;
        if self.items > MAX_ITEMS {
            return Err(WireErr::Invalid("item limit exceeded".into()));
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn take_byte(&mut self) -> WResult<u8> {
        let b = *self.data.get(self.pos).ok_or(WireErr::NeedMore)?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, len: usize) -> WResult<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| WireErr::Invalid("length overflow".into()))?;
        let slice = self.data.get(self.pos..end).ok_or(WireErr::NeedMore)?;
        self.pos = end;
        Ok(slice)
    }

    fn read_ext_arg(&mut self, width_code: u8, min_val: u64) -> WResult<u64> {
        let v = match width_code {
            0 => u64::from(self.take_byte()?),
            1 => {
                let s = self.take(2)?;
                let v = u64::from(u16::from_le_bytes([s[0], s[1]]));
                if v <= u64::from(u8::MAX) {
                    return Err(WireErr::Invalid("non-minimal uint16".into()));
                }
                v
            }
            2 => {
                let s = self.take(4)?;
                let v = u64::from(u32::from_le_bytes([s[0], s[1], s[2], s[3]]));
                if v <= u64::from(u16::MAX) {
                    return Err(WireErr::Invalid("non-minimal uint32".into()));
                }
                v
            }
            3 => {
                let s = self.take(8)?;
                let v = u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]);
                if v <= u64::from(u32::MAX) {
                    return Err(WireErr::Invalid("non-minimal uint64".into()));
                }
                v
            }
            _ => return Err(WireErr::Invalid("invalid width code".into())),
        };
        if width_code == 0 && v < min_val {
            return Err(WireErr::Invalid("non-minimal uint8".into()));
        }
        Ok(v)
    }

    fn read_uint_head(&mut self) -> WResult<u64> {
        let b = self.take_byte()?;
        if b < 0x80 {
            Ok(u64::from(b))
        } else if (op::UINT_1..=op::UINT_8).contains(&b) {
            self.read_ext_arg(b & 3, 128)
        } else {
            Err(WireErr::Invalid("expected uint".into()))
        }
    }

    fn at_container_end(&mut self, depth: usize) -> WResult<bool> {
        match self.peek() {
            Some(op::BREAK) => {
                self.pos += 1;
                Ok(true)
            }
            Some(op::EOM) if depth > 0 => Ok(true),
            Some(op::EOM) => Err(WireErr::Invalid("unexpected top-level EOM".into())),
            None => Err(WireErr::NeedMore),
            _ => Ok(false),
        }
    }

    fn skip_value(&mut self, depth: usize) -> WResult<()> {
        if depth > MAX_DEPTH {
            return Err(WireErr::Invalid("depth limit exceeded".into()));
        }
        self.bump_items()?;
        let b = self.take_byte()?;
        if b < 0x80 {
            return Ok(());
        }
        if b < 0xD0 {
            let _ = self.take(usize::from(b & 0x7F))?;
            return Ok(());
        }
        if b < 0xE0 {
            return Ok(());
        }
        match b {
            op::UINT_1..=op::UINT_8 => {
                let _ = self.read_ext_arg(b & 3, 128)?;
            }
            op::NEG_1..=op::NEG_8 => {
                let arg = self.read_ext_arg(b & 3, 16)?;
                if arg >= (1u64 << 63) {
                    return Err(WireErr::Invalid("negative int underflow".into()));
                }
            }
            op::BYTES_1..=op::BYTES_4 => {
                let len = self.read_ext_arg(b & 3, 80)?;
                let len_usize = usize::try_from(len)
                    .map_err(|_| WireErr::Invalid("bytes length overflow".into()))?;
                let _ = self.take(len_usize)?;
            }
            op::BYTES_CHUNKED => loop {
                let cb = self.take_byte()?;
                if cb == op::BREAK {
                    break;
                }
                let clen = if (0x80..0xD0).contains(&cb) {
                    usize::from(cb & 0x7F)
                } else if (op::BYTES_1..=op::BYTES_4).contains(&cb) {
                    let len = self.read_ext_arg(cb & 3, 80)?;
                    usize::try_from(len)
                        .map_err(|_| WireErr::Invalid("chunk length overflow".into()))?
                } else {
                    return Err(WireErr::Invalid("invalid chunk opcode".into()));
                };
                let _ = self.take(clen)?;
            },
            op::NONE | op::FALSE | op::TRUE => {}
            op::F32 => {
                let _ = self.take(4)?;
            }
            op::F64 => {
                let _ = self.take(8)?;
            }
            op::VEC => {
                let stride = self.read_uint_head()?;
                let count = self.read_uint_head()?;
                if stride == 0 {
                    return Err(WireErr::Invalid("zero VEC stride".into()));
                }
                let total = usize::try_from(stride)
                    .ok()
                    .and_then(|s| usize::try_from(count).ok().and_then(|c| s.checked_mul(c)))
                    .ok_or_else(|| WireErr::Invalid("VEC size overflow".into()))?;
                let _ = self.take(total)?;
            }
            op::LIST | op::SET => {
                while !self.at_container_end(depth + 1)? {
                    self.skip_value(depth + 1)?;
                }
            }
            op::MAP | op::TAGGED => {
                while !self.at_container_end(depth + 1)? {
                    self.skip_value(depth + 1)?;
                    if self.peek() == Some(op::BREAK) || self.peek() == Some(op::EOM) {
                        return Err(WireErr::Invalid("odd key/value count in map".into()));
                    }
                    self.skip_value(depth + 1)?;
                }
            }
            _ => return Err(WireErr::Invalid(format!("unsupported opcode 0x{b:02x}"))),
        }
        Ok(())
    }

    fn read_key(&mut self, depth: usize, tagged: bool) -> WResult<RawKey> {
        self.bump_items()?;
        let b = self.take_byte()?;
        if b < 0x80 {
            if tagged && b == 0 {
                return Err(WireErr::Invalid("TAGGED key 0 invalid".into()));
            }
            return Ok(RawKey::Uint(u64::from(b)));
        }
        if (op::UINT_1..=op::UINT_8).contains(&b) {
            let v = self.read_ext_arg(b & 3, 128)?;
            if tagged && v > u64::from(u32::MAX) {
                return Err(WireErr::Invalid("TAGGED key exceeds u32".into()));
            }
            return Ok(RawKey::Uint(v));
        }
        if !tagged {
            if (0x80..0xD0).contains(&b) {
                let bytes = self.take(usize::from(b & 0x7F))?;
                let s = std::str::from_utf8(bytes)
                    .map_err(|_| WireErr::Invalid("map key is not UTF-8".into()))?;
                return Ok(RawKey::Str(s.to_string()));
            }
            if (op::BYTES_1..=op::BYTES_4).contains(&b) {
                let len = self.read_ext_arg(b & 3, 80)?;
                let len_usize = usize::try_from(len)
                    .map_err(|_| WireErr::Invalid("map key too long".into()))?;
                let bytes = self.take(len_usize)?;
                let s = std::str::from_utf8(bytes)
                    .map_err(|_| WireErr::Invalid("map key is not UTF-8".into()))?;
                return Ok(RawKey::Str(s.to_string()));
            }
        }
        let _ = depth;
        Err(WireErr::Invalid(format!("unsupported map/tag key opcode 0x{b:02x}")))
    }

    fn visit_map_like<F>(&mut self, depth: usize, mut f: F) -> Result<()>
    where
        F: FnMut(RawKey, &mut Decoder<'a>, usize) -> Result<()>,
    {
        let open = self.take_byte()?;
        let tagged = match open {
            op::TAGGED => true,
            op::MAP => false,
            other => bail!("expected TAGGED (0xF4) or MAP (0xF3), got 0x{other:02x}"),
        };
        while !self.at_container_end(depth + 1)? {
            let key = self.read_key(depth + 1, tagged)?;
            f(key, self, depth + 1)?;
        }
        if depth == 0 && self.peek() == Some(op::EOM) {
            self.pos += 1;
        }
        Ok(())
    }

    fn read_raw(&mut self, depth: usize) -> Result<RawValue> {
        if depth > MAX_DEPTH {
            bail!("fval nesting exceeds {MAX_DEPTH}");
        }
        self.bump_items()?;
        let b = self.take_byte()?;
        if b < 0x80 {
            return Ok(RawValue::Uint(u64::from(b)));
        }
        if b < 0xD0 {
            return Ok(RawValue::StringOrBytes(
                self.take(usize::from(b & 0x7F))?.to_vec(),
            ));
        }
        if b < 0xE0 {
            return Ok(RawValue::Neg(-1i64 - i64::from(b & 0x0F)));
        }
        match b {
            op::UINT_1..=op::UINT_8 => Ok(RawValue::Uint(self.read_ext_arg(b & 3, 128)?)),
            op::NEG_1..=op::NEG_8 => {
                let arg = self.read_ext_arg(b & 3, 16)?;
                ensure!(arg < (1u64 << 63), "fval negative int underflow");
                Ok(RawValue::Neg((-1i64).wrapping_sub(arg as i64)))
            }
            op::BYTES_1..=op::BYTES_4 => {
                let len = self.read_ext_arg(b & 3, 80)?;
                let len_usize = usize::try_from(len).context("fval bytes length overflow")?;
                Ok(RawValue::StringOrBytes(self.take(len_usize)?.to_vec()))
            }
            op::BYTES_CHUNKED => {
                let mut out = Vec::new();
                loop {
                    let cb = self.take_byte()?;
                    if cb == op::BREAK {
                        break;
                    }
                    let clen = if (0x80..0xD0).contains(&cb) {
                        usize::from(cb & 0x7F)
                    } else if (op::BYTES_1..=op::BYTES_4).contains(&cb) {
                        let len = self.read_ext_arg(cb & 3, 80)?;
                        usize::try_from(len).context("fval chunk length overflow")?
                    } else {
                        bail!("invalid fval chunk opcode 0x{cb:02x}");
                    };
                    out.extend_from_slice(self.take(clen)?);
                }
                Ok(RawValue::StringOrBytes(out))
            }
            op::NONE => Ok(RawValue::Null),
            op::FALSE => Ok(RawValue::Bool(false)),
            op::TRUE => Ok(RawValue::Bool(true)),
            op::F32 => {
                let s = self.take(4)?;
                Ok(RawValue::F32(f32::from_le_bytes([s[0], s[1], s[2], s[3]])))
            }
            op::F64 => {
                let s = self.take(8)?;
                Ok(RawValue::F64(f64::from_le_bytes([
                    s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                ])))
            }
            op::LIST | op::SET => {
                let mut items = Vec::new();
                while !self.at_container_end(depth + 1)? {
                    items.push(self.read_raw(depth + 1)?);
                }
                Ok(RawValue::List(items))
            }
            op::MAP | op::TAGGED => {
                let tagged = b == op::TAGGED;
                let mut entries = Vec::new();
                while !self.at_container_end(depth + 1)? {
                    let key = self.read_key(depth + 1, tagged)?;
                    let val = self.read_raw(depth + 1)?;
                    entries.push((key, val));
                }
                Ok(RawValue::Map(entries))
            }
            _ => bail!("unsupported fval opcode 0x{b:02x}"),
        }
    }
}

struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
        }
    }

    #[inline]
    fn byte(&mut self, b: u8) {
        self.buf.push(b);
    }

    fn write_ext(&mut self, base: u8, arg: u64) {
        if let Ok(v) = u8::try_from(arg) {
            self.buf.extend_from_slice(&[base, v]);
        } else if let Ok(v) = u16::try_from(arg) {
            let b = v.to_le_bytes();
            self.buf.extend_from_slice(&[base | 1, b[0], b[1]]);
        } else if let Ok(v) = u32::try_from(arg) {
            let b = v.to_le_bytes();
            self.buf
                .extend_from_slice(&[base | 2, b[0], b[1], b[2], b[3]]);
        } else {
            let b = arg.to_le_bytes();
            self.buf.extend_from_slice(&[
                base | 3,
                b[0],
                b[1],
                b[2],
                b[3],
                b[4],
                b[5],
                b[6],
                b[7],
            ]);
        }
    }

    fn u64(&mut self, v: u64) {
        if v <= 127 {
            self.byte(v as u8);
        } else {
            self.write_ext(op::UINT_1, v);
        }
    }

    fn i64(&mut self, v: i64) {
        if v >= 0 {
            self.u64(v as u64);
        } else {
            let arg = (-1i64).wrapping_sub(v) as u64;
            if arg <= 15 {
                self.byte(0xD0 | (arg as u8));
            } else {
                self.write_ext(op::NEG_1, arg);
            }
        }
    }

    fn str_bytes(&mut self, data: &[u8]) -> Result<()> {
        let len = u32::try_from(data.len()).context("bytes exceed u32")?;
        if len <= 79 {
            self.byte(0x80 | (len as u8));
        } else {
            self.write_ext(op::BYTES_1, u64::from(len));
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn value(&mut self, val: &JsonValue) -> Result<()> {
        match val {
            JsonValue::Null => self.byte(op::NONE),
            JsonValue::Bool(b) => self.byte(if *b { op::TRUE } else { op::FALSE }),
            JsonValue::Int(n) => self.i64(*n),
            JsonValue::Float(f) => {
                let bits = if f.is_nan() {
                    0x7FF8_0000_0000_0000u64
                } else {
                    f.to_bits()
                };
                self.byte(op::F64);
                self.buf.extend_from_slice(&bits.to_le_bytes());
            }
            JsonValue::Str(s) => self.str_bytes(s.as_bytes())?,
            JsonValue::Array(items) => {
                self.byte(op::LIST);
                for item in items {
                    self.value(item)?;
                }
                self.byte(op::BREAK);
            }
            JsonValue::Object(fields) => {
                self.byte(op::MAP);
                for (k, v) in fields {
                    self.str_bytes(k.as_bytes())?;
                    self.value(v)?;
                }
                self.byte(op::BREAK);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_probes_exact_part1_wire_primitives_and_containers() {
        let params = json::obj(vec![
            ("topic", JsonValue::Str("alerts".into())),
            ("title", JsonValue::Str("Temp 42C".into())),
            ("priority", JsonValue::Int(5)),
        ]);
        let wire = encode_request("notify", "send", Some(&JsonValue::Int(7)), &params, Some("mesh://hub")).unwrap();
        // Verify TAGGED root + key 1 ("notify") + key 2 ("send") + key 3 (7) ...
        assert_eq!(&wire[0..3], &[0xF4, 0x01, 0x86]); // TAGGED, key=1, inline-str(6)
        assert_eq!(&wire[3..9], b"notify");
        assert_eq!(wire[wire.len() - 1], op::BREAK);

        // Partial prefix returns None; full frame returns exact end.
        for cut in 1..wire.len() {
            assert_eq!(probe_record_end(&wire[..cut], 4096).unwrap(), None);
        }
        assert_eq!(probe_record_end(&wire, 4096).unwrap(), Some(wire.len()));

        let decoded = decode_request(&wire).unwrap();
        assert_eq!(decoded.component, "notify");
        assert_eq!(decoded.method, "send");
        assert_eq!(decoded.id, Some(JsonValue::Int(7)));
        assert_eq!(decoded.params.get("topic").and_then(JsonValue::as_str), Some("alerts"));
        assert_eq!(decoded.params.get("priority").and_then(JsonValue::as_u32), Some(5));
    }

    #[test]
    fn decodes_compact_tag_numbered_fval_request_with_eom_and_long_strings() {
        // Hand-craft a compact ESP32/fval TAGGED record using numeric method_id=1 (send),
        // numeric proto field tags (1=topic, 2=title, 3=message>79 bytes, 4=priority,
        // 8=actions[{1:id, 2:label, 5:clear}]), closed by EOM (0xFE).
        let long_msg = "X".repeat(120);
        let mut enc = Encoder::new();
        enc.byte(op::TAGGED);
        enc.u64(1);
        enc.str_bytes(b"notify").unwrap();
        enc.u64(2);
        enc.u64(1); // method_id = 1 (send)
        enc.u64(3);
        enc.i64(-1); // verify inline negative ID roundtrip
        enc.u64(5); // env
        enc.byte(op::TAGGED);
        enc.u64(1);
        enc.str_bytes(b"esp32").unwrap();
        enc.u64(2);
        enc.str_bytes(b"Sensor alert").unwrap();
        enc.u64(3);
        enc.str_bytes(long_msg.as_bytes()).unwrap();
        enc.u64(4);
        enc.u64(5);
        enc.u64(8); // actions
        enc.byte(op::LIST);
        enc.byte(op::TAGGED);
        enc.u64(1);
        enc.str_bytes(b"ack").unwrap();
        enc.u64(2);
        enc.str_bytes(b"Ack").unwrap();
        enc.u64(5);
        enc.value(&JsonValue::Bool(true)).unwrap();
        enc.byte(op::EOM); // closes action, list, env, and root at once!

        assert_eq!(probe_record_end(&enc.buf, 4096).unwrap(), Some(enc.buf.len()));
        let req = decode_request(&enc.buf).unwrap();
        assert_eq!(req.method, "send");
        assert_eq!(req.id, Some(JsonValue::Int(-1)));
        assert_eq!(req.params.get("topic").and_then(JsonValue::as_str), Some("esp32"));
        assert_eq!(req.params.get("title").and_then(JsonValue::as_str), Some("Sensor alert"));
        assert_eq!(
            req.params.get("message").and_then(JsonValue::as_str),
            Some(long_msg.as_str())
        );
        assert_eq!(req.params.get("priority").and_then(JsonValue::as_u32), Some(5));

        let notif = crate::json::incoming_from_params(&req.params).unwrap();
        assert_eq!(notif.priority, 5);
        assert_eq!(notif.actions.len(), 1);
        assert_eq!(notif.actions[0].key, "ack");
        assert!(notif.actions[0].clear);
    }

    #[test]
    fn roundtrips_fval_result_and_error_envelopes() {
        let res_bytes = encode_result(
            &JsonValue::Int(42),
            &json::obj(vec![("id", JsonValue::Int(9)), ("ok", JsonValue::Bool(true))]),
        )
        .unwrap();
        assert_eq!(probe_record_end(&res_bytes, 4096).unwrap(), Some(res_bytes.len()));
        let decoded_ok = decode_reply(&res_bytes).unwrap();
        assert_eq!(decoded_ok.get("id").and_then(JsonValue::as_u32), Some(9));
        assert_eq!(decoded_ok.get("ok").and_then(JsonValue::as_bool), Some(true));

        let err_bytes = encode_error(Some(&JsonValue::Int(42)), -32602, "bad priority").unwrap();
        let err = decode_reply(&err_bytes).unwrap_err();
        assert!(err.to_string().contains("bad priority"), "{err:#}");
    }
}
