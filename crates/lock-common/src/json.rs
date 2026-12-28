//! Pure-Rust RFC 8259 `JsonValue` and JSON-RPC 2.0 / MCP JSONL helpers.

use anyhow::{bail, ensure, Context, Result};
use std::fmt::Write as _;

const MAX_JSON_DEPTH: usize = 32;

/// General RFC 8259 JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// Parses a complete RFC 8259 JSON value from `input`.
    pub fn parse(input: &str) -> Result<Self> {
        let mut p = Parser {
            bytes: input.as_bytes(),
            pos: 0,
        };
        p.skip_ws();
        let val = p.parse_value(0)?;
        p.skip_ws();
        ensure!(p.pos == p.bytes.len(), "trailing bytes after JSON value");
        Ok(val)
    }

    /// Serializes this value as a compact single-line JSON string.
    pub fn to_json_string(&self) -> String {
        let mut out = String::with_capacity(128);
        self.write_to(&mut out);
        out
    }

    fn write_to(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Float(f) => {
                if f.is_finite() {
                    let _ = write!(out, "{f}");
                } else {
                    out.push_str("null");
                }
            }
            Self::Str(s) => push_json_str(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_to(out);
                }
                out.push(']');
            }
            Self::Object(fields) => {
                out.push('{');
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    push_json_str(out, k);
                    out.push(':');
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }

    pub fn as_object(&self) -> Option<&[(String, JsonValue)]> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object()?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_i64().and_then(|n| u64::try_from(n).ok())
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_i64().and_then(|n| u32::try_from(n).ok())
    }

    pub fn as_i32(&self) -> Option<i32> {
        self.as_i64().and_then(|n| i32::try_from(n).ok())
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }
}

/// Convenience helper for building a `JsonValue::Object`.
pub fn obj(fields: Vec<(&str, JsonValue)>) -> JsonValue {
    JsonValue::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// Escapes string contents for RFC 8259 JSON without surrounding quotes.
pub fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    out.push_str(&escape_json_str(s));
    out.push('"');
}

/// Parsed JSON-RPC 2.0 request or notification envelope.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcEnvelope {
    pub id: Option<JsonValue>,
    pub method: String,
    pub params: JsonValue,
}

/// Parses one JSON-RPC 2.0 JSONL request/notification line.
/// Returns `(extracted_id, Ok(RpcEnvelope) | Err((code, message)))`.
pub fn parse_rpc_request(
    line: &str,
) -> (
    Option<JsonValue>,
    std::result::Result<RpcEnvelope, (i32, String)>,
) {
    let val = match JsonValue::parse(line) {
        Ok(v) => v,
        Err(e) => return (None, Err((-32700, format!("parse error: {e}")))),
    };
    let Some(fields) = val.as_object() else {
        return (
            None,
            Err((-32600, "JSON-RPC payload must be an object".into())),
        );
    };

    let id = fields
        .iter()
        .rev()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v)
        .filter(|v| matches!(v, JsonValue::Null | JsonValue::Int(_) | JsonValue::Str(_)))
        .cloned();

    let version = val.get("jsonrpc").and_then(JsonValue::as_str);
    if version != Some("2.0") {
        return (
            id,
            Err((-32600, "JSON requests must set \"jsonrpc\":\"2.0\"".into())),
        );
    }
    let Some(method) = val.get("method").and_then(JsonValue::as_str) else {
        return (
            id,
            Err((
                -32600,
                "missing or invalid 'method' in JSON-RPC request".into(),
            )),
        );
    };
    if method.is_empty() {
        return (
            id,
            Err((-32600, "JSON-RPC 'method' must be non-empty".into())),
        );
    }
    let params = match val.get("params") {
        None | Some(JsonValue::Null) => JsonValue::Object(Vec::new()),
        Some(obj_val @ JsonValue::Object(_)) => obj_val.clone(),
        Some(_) => {
            return (
                id,
                Err((-32600, "JSON-RPC 'params' must be an object".into())),
            );
        }
    };
    (
        id.clone(),
        Ok(RpcEnvelope {
            id,
            method: method.to_string(),
            params,
        }),
    )
}

/// Extracts `result` or returns an error for a JSON-RPC 2.0 reply line.
pub fn extract_rpc_result(line: &str) -> Result<JsonValue> {
    let trimmed = line.trim();
    ensure!(!trimmed.is_empty(), "empty JSON-RPC reply");
    let val = JsonValue::parse(trimmed).context("invalid JSON-RPC reply")?;
    if let Some(err) = val.get("error") {
        let code = err
            .get("code")
            .and_then(JsonValue::as_i64)
            .unwrap_or(-32000);
        let msg = err
            .get("message")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown error");
        bail!("RPC error ({code}): {msg}");
    }
    val.get("result")
        .cloned()
        .context("JSON-RPC reply missing 'result'")
}

/// Builds a `\n`-terminated JSON-RPC 2.0 success response line.
pub fn rpc_result_line(id: &JsonValue, result: &JsonValue) -> String {
    let val = obj(vec![
        ("jsonrpc", JsonValue::Str("2.0".into())),
        ("id", id.clone()),
        ("result", result.clone()),
    ]);
    format!("{}\n", val.to_json_string())
}

/// Builds a `\n`-terminated JSON-RPC 2.0 error response line.
pub fn rpc_error_line(id: Option<&JsonValue>, code: i32, message: &str) -> String {
    let val = obj(vec![
        ("jsonrpc", JsonValue::Str("2.0".into())),
        ("id", id.cloned().unwrap_or(JsonValue::Null)),
        (
            "error",
            obj(vec![
                ("code", JsonValue::Int(i64::from(code))),
                ("message", JsonValue::Str(message.to_string())),
            ]),
        ),
    ]);
    format!("{}\n", val.to_json_string())
}

/// Builds a `\n`-terminated JSON-RPC 2.0 server notification line (no `id`).
pub fn rpc_notification_line(method: &str, params: &JsonValue) -> String {
    let val = obj(vec![
        ("jsonrpc", JsonValue::Str("2.0".into())),
        ("method", JsonValue::Str(method.to_string())),
        ("params", params.clone()),
    ]);
    format!("{}\n", val.to_json_string())
}

/// Builds a `\n`-terminated JSON-RPC 2.0 request line.
pub fn rpc_request_line(id: &JsonValue, method: &str, params: &JsonValue) -> String {
    let val = obj(vec![
        ("jsonrpc", JsonValue::Str("2.0".into())),
        ("id", id.clone()),
        ("method", JsonValue::Str(method.to_string())),
        ("params", params.clone()),
    ]);
    format!("{}\n", val.to_json_string())
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_bytes(&mut self, lit: &[u8]) -> Result<()> {
        ensure!(
            self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit),
            "invalid JSON literal"
        );
        self.pos += lit.len();
        Ok(())
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue> {
        ensure!(depth < MAX_JSON_DEPTH, "JSON nesting exceeds maximum depth");
        self.skip_ws();
        match self.peek() {
            Some(b'n') => {
                self.expect_bytes(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b't') => {
                self.expect_bytes(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_bytes(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'"') => Ok(JsonValue::Str(self.parse_string()?)),
            Some(b'[') => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                loop {
                    items.push(self.parse_value(depth + 1)?);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(JsonValue::Array(items));
                        }
                        _ => bail!("expected ',' or ']' in JSON array"),
                    }
                }
            }
            Some(b'{') => {
                self.pos += 1;
                let mut fields = Vec::new();
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(JsonValue::Object(fields));
                }
                loop {
                    self.skip_ws();
                    let k = self.parse_string()?;
                    self.skip_ws();
                    ensure!(
                        self.peek() == Some(b':'),
                        "expected ':' after JSON object key"
                    );
                    self.pos += 1;
                    let v = self.parse_value(depth + 1)?;
                    fields.push((k, v));
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(JsonValue::Object(fields));
                        }
                        _ => bail!("expected ',' or '}}' in JSON object"),
                    }
                }
            }
            Some(b'-') | Some(b'0'..=b'9') => self.parse_number(),
            _ => bail!("unexpected token in JSON"),
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let d_start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        ensure!(self.pos > d_start, "invalid JSON number");
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let f_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            ensure!(self.pos > f_start, "invalid JSON fraction");
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let e_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            ensure!(self.pos > e_start, "invalid JSON exponent");
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])?;
        if is_float {
            Ok(JsonValue::Float(
                s.parse::<f64>().context("invalid JSON float")?,
            ))
        } else if let Ok(n) = s.parse::<i64>() {
            Ok(JsonValue::Int(n))
        } else {
            Ok(JsonValue::Float(
                s.parse::<f64>().context("invalid JSON number")?,
            ))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        ensure!(self.peek() == Some(b'"'), "expected JSON string");
        self.pos += 1;
        let mut raw = Vec::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return String::from_utf8(raw).context("invalid UTF-8 in JSON string");
            }
            if b < 0x20 {
                bail!("unescaped control byte in JSON string");
            }
            if b != b'\\' {
                raw.push(b);
                self.pos += 1;
                continue;
            }
            self.pos += 1;
            let esc = *self.bytes.get(self.pos).context("unterminated escape")?;
            self.pos += 1;
            match esc {
                b'"' => raw.push(b'"'),
                b'\\' => raw.push(b'\\'),
                b'/' => raw.push(b'/'),
                b'b' => raw.push(0x08),
                b'f' => raw.push(0x0c),
                b'n' => raw.push(b'\n'),
                b'r' => raw.push(b'\r'),
                b't' => raw.push(b'\t'),
                b'u' => {
                    let code = self.parse_hex4()?;
                    let ch = if (0xD800..=0xDBFF).contains(&code) {
                        ensure!(
                            self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u"),
                            "unpaired UTF-16 high surrogate"
                        );
                        self.pos += 2;
                        let lo = self.parse_hex4()?;
                        ensure!(
                            (0xDC00..=0xDFFF).contains(&lo),
                            "invalid UTF-16 low surrogate"
                        );
                        let cp = 0x10000
                            + (((u32::from(code) - 0xD800) << 10) | (u32::from(lo) - 0xDC00));
                        char::from_u32(cp).context("invalid surrogate code point")?
                    } else {
                        ensure!(
                            !(0xDC00..=0xDFFF).contains(&code),
                            "unpaired UTF-16 low surrogate"
                        );
                        char::from_u32(u32::from(code)).context("invalid Unicode code point")?
                    };
                    let mut enc = [0u8; 4];
                    raw.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                }
                _ => bail!("invalid JSON escape \\{}", esc as char),
            }
        }
        bail!("unterminated JSON string")
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .context("short \\uXXXX escape")?;
        self.pos += 4;
        let s = std::str::from_utf8(slice)?;
        u16::from_str_radix(s, 16).context("invalid \\uXXXX hex")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_json_primitives_and_escapes() {
        let raw =
            r#"{"text":"Quote \"here\" \\ \u2603 \ud83d\ude80","arr":[1,-2,2.5,true,false,null]}"#;
        let parsed = JsonValue::parse(raw).unwrap();
        assert_eq!(
            parsed.get("text").and_then(JsonValue::as_str),
            Some("Quote \"here\" \\ ☃ 🚀")
        );
        let arr = parsed.get("arr").and_then(JsonValue::as_array).unwrap();
        assert_eq!(arr[0].as_u32(), Some(1));
        assert_eq!(arr[1].as_i64(), Some(-2));
        assert_eq!(arr[3].as_bool(), Some(true));
        assert_eq!(arr[4].as_bool(), Some(false));
        assert_eq!(arr[5], JsonValue::Null);

        let serialized = parsed.to_json_string();
        let reparsed = JsonValue::parse(&serialized).unwrap();
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn parses_rpc_requests_and_replies() {
        let (id, res) =
            parse_rpc_request(r#"{"jsonrpc":"2.0","id":7,"method":"idle.status","params":{}}"#);
        assert_eq!(id, Some(JsonValue::Int(7)));
        let env = res.unwrap();
        assert_eq!(env.method, "idle.status");

        let (id2, err2) = parse_rpc_request("{bad json");
        assert!(id2.is_none());
        assert_eq!(err2.unwrap_err().0, -32700);

        let (id3, err3) =
            parse_rpc_request(r#"{"jsonrpc":"1.0","id":"abc","method":"idle.status"}"#);
        assert_eq!(id3, Some(JsonValue::Str("abc".into())));
        assert_eq!(err3.unwrap_err().0, -32600);

        let ok_line = rpc_result_line(
            &JsonValue::Int(7),
            &obj(vec![("ok", JsonValue::Bool(true))]),
        );
        let extracted = extract_rpc_result(&ok_line).unwrap();
        assert_eq!(extracted.get("ok").and_then(JsonValue::as_bool), Some(true));

        let err_line = rpc_error_line(Some(&JsonValue::Int(7)), -32602, "bad param");
        let err = extract_rpc_result(&err_line).unwrap_err();
        assert!(err.to_string().contains("bad param"));
    }

    #[test]
    fn rejects_trailing_control_and_deep_json() {
        assert!(JsonValue::parse("{\"a\":1} extra").is_err());
        assert!(JsonValue::parse("{\"a\":\"\x01\"}").is_err());
        let deep = "[".repeat(40) + &"]".repeat(40);
        assert!(JsonValue::parse(&deep).is_err());
    }
}
