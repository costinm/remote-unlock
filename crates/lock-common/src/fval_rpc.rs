//! RPC envelopes and JSON conversion for local FVAL sockets.
use crate::json::{self, JsonValue};
use anyhow::{bail, ensure, Context, Result};
use fval::wire::{op, Decoder, Encoder, Token};

const MAX_DEPTH: usize = 32;
const MAX_ITEMS: usize = 65_536;

/// Returns `true` when the first byte opens a Part 1 `TAGGED` (`0xF4`) or `MAP` (`0xF3`) record.
#[inline]
pub const fn is_record_prefix(byte: u8) -> bool {
    matches!(byte, op::TAGGED | op::MAP)
}

/// Decoded inbound `fval::wire` request/notification mapped onto a component schema.
#[derive(Clone, Debug, PartialEq)]
pub struct FvalRequest {
    pub component: String,
    pub method: String,
    pub id: Option<JsonValue>,
    pub params: JsonValue,
}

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
    let mut dec = Decoder::new(&buf[..buf.len().min(max_len)]);
    match dec.skip() {
        Ok(()) => Ok(Some(
            dec.position() + usize::from(dec.peek_byte() == Some(op::EOM)),
        )),
        Err(fval::Error::NeedMore) if buf.len() < max_len => Ok(None),
        Err(fval::Error::NeedMore) => bail!("fval wire record exceeds {max_len} bytes"),
        Err(err) => Err(err.into()),
    }
}

/// Decodes one complete `fval::wire` request/notification using component-specific
/// schema mappings.
pub fn decode_request_with<F>(
    bytes: &[u8],
    default_component: &str,
    allowed_components: &[&str],
    map_method_id: fn(u64) -> Option<&'static str>,
    map_env: F,
) -> Result<FvalRequest>
where
    F: FnOnce(&str, RawValue) -> Result<JsonValue>,
{
    let mut component: Option<String> = None;
    let mut method: Option<String> = None;
    let mut id: Option<JsonValue> = None;
    let mut raw_env: Option<RawValue> = None;
    let mut raw_params: Vec<RawValue> = Vec::new();
    let mut saw_reply_field = false;

    for (key, value) in fields(bytes)? {
        let tag = key.as_u64();
        match tag {
            Some(1) => {
                let name = match value {
                    RawValue::StringOrBytes(b) => std::str::from_utf8(&b)
                        .context("component UTF-8")?
                        .to_string(),
                    // Legacy fallback for callers still sending numeric component at tag 1.
                    RawValue::Uint(id) => match id {
                        0 | 1 => default_component.to_string(),
                        other => format!("@{other}"),
                    },
                    _ => bail!("fval component must be string or tag"),
                };
                component = Some(name);
            }
            Some(13) => {
                let name = match value {
                    RawValue::Uint(id) => match id {
                        0 | 1 => default_component.to_string(),
                        other => format!("@{other}"),
                    },
                    _ => bail!("fval cid (tag 13) must be uint"),
                };
                component = Some(name);
            }
            Some(2) => {
                let name = match value {
                    RawValue::StringOrBytes(b) => {
                        std::str::from_utf8(&b).context("method UTF-8")?.to_string()
                    }
                    RawValue::Uint(id) => map_method_id(id)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("@{id}")),
                    _ => bail!("fval method must be string or numeric method_id"),
                };
                method = Some(name);
            }
            Some(14) if method.is_none() => {
                let name = match value {
                    RawValue::Uint(id) => map_method_id(id)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("@{id}")),
                    _ => bail!("fval event (tag 14) must be uint"),
                };
                method = Some(name);
            }
            Some(3) => {
                id = Some(raw_to_json(&value)?);
            }
            Some(4) => {
                let RawValue::List(items) = value else {
                    bail!("fval params (tag 4) must be a list");
                };
                raw_params = items;
            }
            Some(5) => {
                raw_env = Some(value);
            }
            Some(6 | 7) => saw_reply_field = true,
            _ => {}
        }
    }

    ensure!(!saw_reply_field, "expected request record, got reply");
    let raw_method = method.context("fval request missing method (key 2)")?;
    let short_method = raw_method
        .strip_prefix(default_component)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(raw_method.as_str());
    let comp = component.unwrap_or_else(|| default_component.to_string());
    if !allowed_components.contains(&comp.as_str()) {
        bail!("unknown fval component '{comp}'");
    }

    let params = if let Some(env_val) = raw_env {
        map_env(short_method, env_val)?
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

/// Maps a `TAGGED` or `MAP` `env` container into a `JsonValue::Object` using `field_name`
/// to translate numeric protobuf field tags to field names.
pub fn map_tagged_env(
    env: RawValue,
    field_name: impl Fn(u64) -> Option<&'static str>,
) -> Result<JsonValue> {
    let (RawValue::Tagged(entries) | RawValue::Map(entries)) = env else {
        bail!("fval env (tag 5) must be a MAP or TAGGED container");
    };
    let mut fields = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        let name = match k {
            RawKey::Uint(tag) => field_name(tag)
                .map(str::to_string)
                .unwrap_or_else(|| tag.to_string()),
            RawKey::Str(s) => s,
        };
        fields.push((name, raw_to_json(&v)?));
    }
    Ok(JsonValue::Object(fields))
}

/// Decodes a `TaggedRecord` reply (`key 6 result` or `key 7 error`).
pub fn decode_reply(bytes: &[u8]) -> Result<JsonValue> {
    let mut result: Option<JsonValue> = None;
    let mut error: Option<JsonValue> = None;

    for (key, value) in fields(bytes)? {
        match key.as_u64() {
            Some(6) => result = Some(raw_to_json(&value)?),
            Some(7) => error = Some(raw_to_json(&value)?),
            _ => {}
        }
    }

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
    let mut enc = Encoder::to_vec();
    enc.begin_tagged()?;
    enc.u64(1)?;
    enc.bytes(component.as_bytes())?;
    enc.u64(2)?;
    enc.bytes(method.as_bytes())?;
    if let Some(id_val) = id {
        enc.u64(3)?;
        write_json(&mut enc, id_val)?;
    }
    if let Some(fields) = params.as_object() {
        if !fields.is_empty() {
            enc.u64(5)?;
            write_json(&mut enc, params)?;
        }
    }
    if let Some(dest) = to.filter(|s| !s.is_empty()) {
        enc.u64(9)?;
        enc.bytes(dest.as_bytes())?;
    }
    enc.end()?;
    Ok(enc.finish_vec())
}

/// Encodes a one-way `TaggedRecord` event/notification (`RecordKind::Message`, no `id`).
pub fn encode_message(component: &str, method: &str, params: &JsonValue) -> Result<Vec<u8>> {
    encode_request(component, method, None, params, None)
}

/// Encodes a `TaggedRecord` success reply (`3: id, 6: result`).
pub fn encode_result(id: &JsonValue, result: &JsonValue) -> Result<Vec<u8>> {
    let mut enc = Encoder::to_vec();
    enc.begin_tagged()?;
    enc.u64(3)?;
    write_json(&mut enc, id)?;
    enc.u64(6)?;
    write_json(&mut enc, result)?;
    enc.end()?;
    Ok(enc.finish_vec())
}

/// Encodes a `TaggedRecord` error reply (`3: id|null, 7: {code, message}`).
pub fn encode_error(id: Option<&JsonValue>, code: i32, message: &str) -> Result<Vec<u8>> {
    let err_obj = json::obj(vec![
        ("code", JsonValue::Int(i64::from(code))),
        ("message", JsonValue::Str(message.to_string())),
    ]);
    let mut enc = Encoder::to_vec();
    enc.begin_tagged()?;
    enc.u64(3)?;
    write_json(&mut enc, id.unwrap_or(&JsonValue::Null))?;
    enc.u64(7)?;
    write_json(&mut enc, &err_obj)?;
    enc.end()?;
    Ok(enc.finish_vec())
}

#[derive(Clone, Debug)]
pub enum RawKey {
    Uint(u64),
    Str(String),
}

impl RawKey {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(n) => Some(*n),
            Self::Str(s) => s.parse::<u64>().ok(),
        }
    }

    pub fn into_string(self) -> String {
        match self {
            Self::Uint(n) => n.to_string(),
            Self::Str(s) => s,
        }
    }
}

#[derive(Clone, Debug)]
pub enum RawValue {
    Null,
    Bool(bool),
    Uint(u64),
    Neg(i64),
    F32(f32),
    F64(f64),
    StringOrBytes(Vec<u8>),
    List(Vec<RawValue>),
    Map(Vec<(RawKey, RawValue)>),
    Tagged(Vec<(RawKey, RawValue)>),
}

pub(crate) fn decode_raw(bytes: &[u8]) -> Result<RawValue> {
    let mut dec = Decoder::new(bytes);
    let mut budget = MAX_ITEMS;
    let value = read_value(&mut dec, 0, &mut budget)?;
    ensure!(
        matches!(dec.remaining(), [] | [op::EOM]),
        "trailing FVal data"
    );
    Ok(value)
}

fn fields(bytes: &[u8]) -> Result<Vec<(RawKey, RawValue)>> {
    let (RawValue::Tagged(fields) | RawValue::Map(fields)) = decode_raw(bytes)? else {
        bail!("expected FVAL record")
    };
    Ok(fields)
}

fn read_value(dec: &mut Decoder<'_>, depth: usize, budget: &mut usize) -> Result<RawValue> {
    ensure!(depth <= MAX_DEPTH, "FVAL nesting limit exceeded");
    *budget = budget.checked_sub(1).context("FVAL item limit exceeded")?;
    Ok(match dec.next()? {
        Token::Uint(v) => RawValue::Uint(v),
        Token::Neg(v) => RawValue::Neg(v),
        Token::Bytes(v) => RawValue::StringOrBytes(v.to_vec()),
        Token::BeginChunkedBytes => {
            let mut data = Vec::new();
            while let Some(chunk) = dec.next_chunk()? {
                data.extend_from_slice(chunk);
            }
            RawValue::StringOrBytes(data)
        }
        Token::None => RawValue::Null,
        Token::Bool(v) => RawValue::Bool(v),
        Token::F32(v) => RawValue::F32(v),
        Token::F64(v) => RawValue::F64(v),
        Token::BeginList | Token::BeginSet => {
            let mut items = Vec::new();
            while !dec.at_container_end() {
                items.push(read_value(dec, depth + 1, budget)?);
            }
            RawValue::List(items)
        }
        kind @ (Token::BeginMap | Token::BeginTagged) => {
            let mut entries = Vec::new();
            while !dec.at_container_end() {
                *budget = budget.checked_sub(1).context("FVAL item limit exceeded")?;
                let key = if matches!(kind, Token::BeginTagged) {
                    RawKey::Uint(dec.next_tag()?.context("missing tag")?.into())
                } else {
                    match dec.next()? {
                        Token::Uint(v) => RawKey::Uint(v),
                        Token::Bytes(v) => RawKey::Str(std::str::from_utf8(v)?.to_owned()),
                        _ => bail!("unsupported RPC map key"),
                    }
                };
                entries.push((key, read_value(dec, depth + 1, budget)?));
            }
            if matches!(kind, Token::BeginTagged) {
                RawValue::Tagged(entries)
            } else {
                RawValue::Map(entries)
            }
        }
        _ => bail!("unsupported FVAL RPC value"),
    })
}

pub fn raw_to_json(v: &RawValue) -> Result<JsonValue> {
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
        RawValue::Map(entries) | RawValue::Tagged(entries) => {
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

fn write_json(enc: &mut Encoder<Vec<u8>>, value: &JsonValue) -> fval::Result<()> {
    match value {
        JsonValue::Null => enc.none(),
        JsonValue::Bool(v) => enc.bool(*v),
        JsonValue::Int(v) => enc.i64(*v),
        JsonValue::Float(v) => enc.f64(*v),
        JsonValue::Str(v) => enc.bytes(v.as_bytes()),
        JsonValue::Array(items) => enc.list(|enc| {
            for item in items {
                write_json(enc, item)?;
            }
            Ok(())
        }),
        JsonValue::Object(fields) => enc.map(|enc| {
            for (key, value) in fields {
                enc.bytes(key.as_bytes())?;
                write_json(enc, value)?;
            }
            Ok(())
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_method_id(id: u64) -> Option<&'static str> {
        match id {
            1 => Some("report"),
            _ => None,
        }
    }

    fn test_field_name(tag: u64) -> Option<&'static str> {
        match tag {
            1 => Some("seat_group"),
            2 => Some("seconds"),
            _ => None,
        }
    }

    #[test]
    fn explicit_empty_component_is_not_a_default() {
        let frame = encode_message("", "report", &json::obj(vec![])).unwrap();
        assert!(
            decode_request_with(&frame, "idle", &["idle"], test_method_id, |_, env| {
                map_tagged_env(env, test_field_name)
            })
            .is_err()
        );
    }

    #[test]
    fn framing_rejects_invalid_or_oversized_records_and_stops_at_one() {
        let record = [op::TAGGED, 2, 1, op::EOM];
        let pair = [record, record].concat();
        assert_eq!(probe_record_end(&pair, 8).unwrap(), Some(4));
        assert!(probe_record_end(&record, 3).is_err());
        assert!(probe_record_end(&[op::TAGGED, 2, op::BREAK], 8).is_err());
        assert!(decode_reply(&pair).is_err());
    }

    #[test]
    fn encodes_probes_and_decodes_generic_tagged_records() {
        let params = json::obj(vec![
            ("seat_group", JsonValue::Str("desk".into())),
            ("seconds", JsonValue::Int(60)),
        ]);
        let wire = encode_request(
            "idle",
            "report",
            Some(&JsonValue::Int(7)),
            &params,
            Some("mesh://hub"),
        )
        .unwrap();
        assert_eq!(&wire[0..3], &[0xF4, 0x01, 0x84]); // TAGGED, key=1, inline-str(4)
        assert_eq!(&wire[3..7], b"idle");
        assert_eq!(wire[wire.len() - 1], op::BREAK);

        for cut in 1..wire.len() {
            assert_eq!(probe_record_end(&wire[..cut], 4096).unwrap(), None);
        }
        assert_eq!(probe_record_end(&wire, 4096).unwrap(), Some(wire.len()));

        let decoded = decode_request_with(
            &wire,
            "idle",
            &["idle", "remote.idle", "mcp"],
            test_method_id,
            |_method, env| map_tagged_env(env, test_field_name),
        )
        .unwrap();
        assert_eq!(decoded.component, "idle");
        assert_eq!(decoded.method, "report");
        assert_eq!(decoded.id, Some(JsonValue::Int(7)));
        assert_eq!(
            decoded.params.get("seat_group").and_then(JsonValue::as_str),
            Some("desk")
        );
        assert_eq!(
            decoded.params.get("seconds").and_then(JsonValue::as_u32),
            Some(60)
        );
    }

    #[test]
    fn decodes_eom_terminated_numeric_record_and_roundtrips_replies() {
        let long_str = "A".repeat(120);
        let mut enc = Encoder::to_vec();
        enc.begin_tagged().unwrap();
        enc.u64(2).unwrap();
        enc.u64(1).unwrap(); // method_id = 1 ("report")
        enc.u64(3).unwrap();
        enc.i64(-1).unwrap();
        enc.u64(5).unwrap();
        enc.begin_tagged().unwrap();
        enc.u64(1).unwrap();
        enc.bytes(long_str.as_bytes()).unwrap();
        enc.u64(2).unwrap();
        enc.u64(45).unwrap();
        enc.end().unwrap();
        enc.u64(13).unwrap();
        enc.u64(1).unwrap(); // default component cid
        enc.eom().unwrap();

        let bytes = enc.finish_vec();
        assert_eq!(probe_record_end(&bytes, 4096).unwrap(), Some(bytes.len()));
        let req = decode_request_with(&bytes, "idle", &["idle"], test_method_id, |_method, env| {
            map_tagged_env(env, test_field_name)
        })
        .unwrap();
        assert_eq!(req.component, "idle");
        assert_eq!(req.method, "report");
        assert_eq!(req.id, Some(JsonValue::Int(-1)));
        assert_eq!(
            req.params.get("seat_group").and_then(JsonValue::as_str),
            Some(long_str.as_str())
        );
        assert_eq!(
            req.params.get("seconds").and_then(JsonValue::as_u32),
            Some(45)
        );

        let ok_bytes = encode_result(
            &JsonValue::Int(42),
            &json::obj(vec![("ok", JsonValue::Bool(true))]),
        )
        .unwrap();
        assert_eq!(
            probe_record_end(&ok_bytes, 4096).unwrap(),
            Some(ok_bytes.len())
        );
        let decoded_ok = decode_reply(&ok_bytes).unwrap();
        assert_eq!(
            decoded_ok.get("ok").and_then(JsonValue::as_bool),
            Some(true)
        );
        let ok_keys: Vec<_> = fields(&ok_bytes).unwrap().into_iter().filter_map(|(k, _)| k.as_u64()).collect();
        assert_eq!(ok_keys, vec![3, 6]);

        let err_bytes = encode_error(Some(&JsonValue::Int(42)), -32602, "bad field").unwrap();
        let err_keys: Vec<_> = fields(&err_bytes).unwrap().into_iter().filter_map(|(k, _)| k.as_u64()).collect();
        assert_eq!(err_keys, vec![3, 7]);
        let err = decode_reply(&err_bytes).unwrap_err();
        assert!(err.to_string().contains("bad field"));
    }
}
