//! Pure-Rust RFC 8259 `JsonValue` and JSON-RPC 2.0 / MCP JSONL helpers
//! matching `crates/remote-notify/proto/notify.proto`.

use crate::{parse_priority, sanitize_single_line, Action, IncomingNotification, StoredMessage, Urgency};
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
) -> (Option<JsonValue>, std::result::Result<RpcEnvelope, (i32, String)>) {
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
            Err((-32600, "missing or invalid 'method' in JSON-RPC request".into())),
        );
    };
    if method.is_empty() {
        return (id, Err((-32600, "JSON-RPC 'method' must be non-empty".into())));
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

/// Converts `SendRequest` JSON params (per `notify.proto`) into [`IncomingNotification`].
/// Accepts canonical `ntfy` field names (`topic`, `title`, `message`, `priority`, `tags`,
/// `sequence_id`, `click`) as well as D-Bus aliases (`summary`, `body`, `urgency`, `stack_tag`).
pub fn incoming_from_params(params: &JsonValue) -> Result<IncomingNotification> {
    ensure!(params.as_object().is_some(), "params must be a JSON object");
    let mut notif = IncomingNotification::default();

    if let Some(v) = params.get("topic").or_else(|| params.get("channel")) {
        if let Some(s) = opt_str(v)? {
            let clean = sanitize_single_line(s);
            if !clean.is_empty() {
                notif.topic = Some(clean);
            }
        }
    }
    if let Some(v) = params.get("app").or_else(|| params.get("app_name")) {
        if let Some(s) = opt_str(v)? {
            notif.app_name = sanitize_single_line(s);
        }
    }
    if let Some(v) = params.get("host") {
        if let Some(s) = opt_str(v)? {
            let clean = sanitize_single_line(s);
            if !clean.is_empty() {
                notif.host = Some(clean);
            }
        }
    }
    if let Some(v) = params.get("title").or_else(|| params.get("summary")) {
        if let Some(s) = opt_str(v)? {
            notif.summary = sanitize_single_line(s);
        }
    }
    if let Some(v) = params.get("message").or_else(|| params.get("body")) {
        if let Some(s) = opt_str(v)? {
            notif.body = s.to_string();
        }
    }
    if let Some(v) = params.get("priority") {
        match v {
            JsonValue::Null => {}
            JsonValue::Int(n) => {
                let p = if *n <= 0 { 3 } else { (*n).clamp(1, 5) as u8 };
                notif.priority = p;
                notif.urgency = Urgency::from_priority(p);
            }
            JsonValue::Str(s) => {
                let p = parse_priority(s).context("invalid priority string")?;
                notif.priority = p;
                notif.urgency = Urgency::from_priority(p);
            }
            _ => bail!("invalid priority type"),
        }
    } else if let Some(v) = params.get("urgency") {
        match v {
            JsonValue::Null => {}
            JsonValue::Str(s) => {
                notif.urgency = Urgency::parse(s).context("invalid urgency string")?;
                notif.priority = notif.urgency.to_priority();
            }
            JsonValue::Int(n) => {
                notif.urgency = Urgency::from_byte((*n).clamp(0, 2) as u8);
                notif.priority = notif.urgency.to_priority();
            }
            _ => bail!("invalid urgency type"),
        }
    }
    if let Some(v) = params.get("tags") {
        match v {
            JsonValue::Null => {}
            JsonValue::Array(items) => {
                for item in items {
                    let s = item.as_str().context("tag must be a string")?;
                    let clean = sanitize_single_line(s);
                    if !clean.is_empty() {
                        notif.tags.push(clean);
                    }
                }
            }
            JsonValue::Str(s) => {
                for part in s.split(',') {
                    let clean = sanitize_single_line(part.trim());
                    if !clean.is_empty() {
                        notif.tags.push(clean);
                    }
                }
            }
            _ => bail!("tags must be an array or string"),
        }
    }
    if let Some(v) = params.get("category") {
        if let Some(s) = opt_str(v)? {
            let clean = sanitize_single_line(s);
            if !clean.is_empty() {
                notif.category = Some(clean);
            }
        }
    }
    if let Some(v) = params
        .get("sequence_id")
        .or_else(|| params.get("stack_tag"))
    {
        if let Some(s) = opt_str(v)? {
            let clean = sanitize_single_line(s);
            if !clean.is_empty() {
                notif.stack_tag = Some(clean);
            }
        }
    }
    if let Some(v) = params.get("click") {
        if let Some(s) = opt_str(v)? {
            let clean = sanitize_single_line(s);
            if !clean.is_empty() {
                notif.click = Some(clean);
            }
        }
    }
    if let Some(v) = params.get("replaces_id") {
        if !matches!(v, JsonValue::Null) {
            notif.replaces_id = v.as_u32().context("replaces_id must be unsigned integer")?;
        }
    }
    if let Some(v) = params.get("timeout_ms").or_else(|| params.get("expire_timeout")) {
        if !matches!(v, JsonValue::Null) {
            notif.expire_timeout = v.as_i32().context("timeout_ms must be integer")?;
        }
    }
    if let Some(v) = params.get("transient") {
        if !matches!(v, JsonValue::Null) {
            notif.transient = v.as_bool().context("transient must be boolean")?;
        }
    }
    if let Some(v) = params.get("resident") {
        if !matches!(v, JsonValue::Null) {
            notif.resident = v.as_bool().context("resident must be boolean")?;
        }
    }
    if let Some(v) = params.get("actions") {
        match v {
            JsonValue::Null => {}
            JsonValue::Array(items) => {
                for item in items {
                    ensure!(item.as_object().is_some(), "action item must be object");
                    let label_raw = item.get("label").and_then(JsonValue::as_str).unwrap_or("");
                    let key_raw = item
                        .get("id")
                        .or_else(|| item.get("key"))
                        .and_then(JsonValue::as_str)
                        .unwrap_or(label_raw);
                    let label = if label_raw.is_empty() {
                        key_raw
                    } else {
                        label_raw
                    };
                    if !key_raw.is_empty() {
                        let action = item
                            .get("action")
                            .and_then(JsonValue::as_str)
                            .map(sanitize_single_line)
                            .filter(|s| !s.is_empty());
                        let url = item
                            .get("url")
                            .and_then(JsonValue::as_str)
                            .map(sanitize_single_line)
                            .filter(|s| !s.is_empty());
                        let clear = item
                            .get("clear")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false);
                        notif.actions.push(Action {
                            key: sanitize_single_line(key_raw),
                            label: sanitize_single_line(label),
                            action,
                            url,
                            clear,
                        });
                    }
                }
            }
            _ => bail!("actions must be an array"),
        }
    }

    ensure!(
        !notif.summary.trim().is_empty() || !notif.body.trim().is_empty(),
        "notification requires title/summary or message/body"
    );
    Ok(notif)
}

fn opt_str(val: &JsonValue) -> Result<Option<&str>> {
    match val {
        JsonValue::Null => Ok(None),
        JsonValue::Str(s) => Ok(Some(s.as_str())),
        _ => bail!("expected string"),
    }
}

/// Converts [`IncomingNotification`] into `SendRequest` JSON params matching `notify.proto`.
pub fn incoming_to_params(
    notif: &IncomingNotification,
    host_override: Option<&str>,
    topic_override: Option<&str>,
) -> JsonValue {
    let priority = if (1..=5).contains(&notif.priority) {
        notif.priority
    } else {
        notif.urgency.to_priority()
    };
    let mut fields = Vec::with_capacity(14);
    if let Some(t) = topic_override.or(notif.topic.as_deref()) {
        if !t.is_empty() {
            fields.push(("topic", JsonValue::Str(t.to_string())));
        }
    }
    fields.push(("title", JsonValue::Str(notif.summary.clone())));
    fields.push(("message", JsonValue::Str(notif.body.clone())));
    fields.push(("priority", JsonValue::Int(i64::from(priority))));
    if !notif.tags.is_empty() {
        fields.push((
            "tags",
            JsonValue::Array(notif.tags.iter().map(|t| JsonValue::Str(t.clone())).collect()),
        ));
    }
    if let Some(tag) = &notif.stack_tag {
        fields.push(("sequence_id", JsonValue::Str(tag.clone())));
    }
    if let Some(click) = &notif.click {
        fields.push(("click", JsonValue::Str(click.clone())));
    }
    if !notif.actions.is_empty() {
        fields.push(("actions", actions_to_value(&notif.actions)));
    }
    if !notif.app_name.is_empty() {
        fields.push(("app", JsonValue::Str(notif.app_name.clone())));
    }
    if let Some(h) = host_override.or(notif.host.as_deref()) {
        if !h.is_empty() {
            fields.push(("host", JsonValue::Str(h.to_string())));
        }
    }
    if notif.replaces_id > 0 {
        fields.push(("replaces_id", JsonValue::Int(i64::from(notif.replaces_id))));
    }
    if notif.expire_timeout != -1 {
        fields.push((
            "timeout_ms",
            JsonValue::Int(i64::from(notif.expire_timeout)),
        ));
    }
    if notif.transient {
        fields.push(("transient", JsonValue::Bool(true)));
    }
    if notif.resident {
        fields.push(("resident", JsonValue::Bool(true)));
    }
    obj(fields)
}

fn actions_to_value(actions: &[Action]) -> JsonValue {
    JsonValue::Array(
        actions
            .iter()
            .map(|a| {
                let mut fields = vec![
                    ("id", JsonValue::Str(a.key.clone())),
                    ("label", JsonValue::Str(a.label.clone())),
                ];
                if let Some(act) = &a.action {
                    fields.push(("action", JsonValue::Str(act.clone())));
                }
                if let Some(url) = &a.url {
                    fields.push(("url", JsonValue::Str(url.clone())));
                }
                if a.clear {
                    fields.push(("clear", JsonValue::Bool(true)));
                }
                obj(fields)
            })
            .collect(),
    )
}

fn tags_to_value(tags: &[String]) -> JsonValue {
    JsonValue::Array(tags.iter().map(|t| JsonValue::Str(t.clone())).collect())
}

fn opt_str_val(opt: Option<&str>) -> JsonValue {
    match opt {
        Some(v) => JsonValue::Str(v.to_string()),
        None => JsonValue::Null,
    }
}

/// Builds a `NotificationEvent` JSON value matching `notify.proto`.
#[allow(clippy::too_many_arguments)]
pub fn notification_event_value(
    id: u32,
    notif: &IncomingNotification,
    host: &str,
    channel: &str,
    timestamp: u64,
    unread: usize,
    total: usize,
) -> JsonValue {
    let priority = if (1..=5).contains(&notif.priority) {
        notif.priority
    } else {
        notif.urgency.to_priority()
    };
    obj(vec![
        ("id", JsonValue::Int(i64::from(id))),
        ("time", JsonValue::Int(timestamp as i64)),
        ("event", JsonValue::Str("message".into())),
        ("topic", JsonValue::Str(channel.to_string())),
        ("title", JsonValue::Str(notif.summary.clone())),
        ("message", JsonValue::Str(notif.body.clone())),
        ("priority", JsonValue::Int(i64::from(priority))),
        ("tags", tags_to_value(&notif.tags)),
        ("sequence_id", opt_str_val(notif.stack_tag.as_deref())),
        ("click", opt_str_val(notif.click.as_deref())),
        ("actions", actions_to_value(&notif.actions)),
        ("app", JsonValue::Str(notif.app_name.clone())),
        ("host", JsonValue::Str(host.to_string())),
        ("read", JsonValue::Bool(false)),
        ("archived", JsonValue::Bool(false)),
        ("unread", JsonValue::Int(unread as i64)),
        ("total", JsonValue::Int(total as i64)),
    ])
}

/// Builds a `NotificationEvent` JSON value for a [`StoredMessage`].
pub fn stored_message_value(msg: &StoredMessage) -> JsonValue {
    obj(vec![
        ("id", JsonValue::Int(i64::from(msg.id))),
        ("time", JsonValue::Int(msg.timestamp_secs as i64)),
        ("event", JsonValue::Str("message".into())),
        ("topic", JsonValue::Str(msg.channel.clone())),
        ("title", JsonValue::Str(msg.summary.clone())),
        ("message", JsonValue::Str(msg.body.clone())),
        ("priority", JsonValue::Int(i64::from(msg.priority))),
        ("tags", tags_to_value(&msg.tags)),
        ("sequence_id", opt_str_val(msg.stack_tag.as_deref())),
        ("click", opt_str_val(msg.click.as_deref())),
        ("actions", actions_to_value(&msg.actions)),
        ("app", JsonValue::Str(msg.app_name.clone())),
        ("host", JsonValue::Str(msg.host.clone())),
        ("read", JsonValue::Bool(msg.read)),
        ("archived", JsonValue::Bool(msg.archived)),
    ])
}

/// Serializes a stored Maildir message as single-line JSON (`list --json`).
pub fn stored_message_json(msg: &StoredMessage) -> String {
    stored_message_value(msg).to_json_string()
}

/// Builds an `InboxUpdateEvent` JSON value matching `notify.proto`.
pub fn inbox_update_value(unread: usize, total: usize) -> JsonValue {
    obj(vec![
        ("unread", JsonValue::Int(unread as i64)),
        ("total", JsonValue::Int(total as i64)),
    ])
}

/// Builds a `StatusResponse` JSON value matching `notify.proto`.
pub fn status_value(
    unread: usize,
    total: usize,
    locked_displays: usize,
    wayland: bool,
    tmux: bool,
    dbus: bool,
) -> JsonValue {
    obj(vec![
        ("unread", JsonValue::Int(unread as i64)),
        ("total", JsonValue::Int(total as i64)),
        ("locked_displays", JsonValue::Int(locked_displays as i64)),
        ("wayland", JsonValue::Bool(wayland)),
        ("tmux", JsonValue::Bool(tmux)),
        ("dbus", JsonValue::Bool(dbus)),
    ])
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
                    ensure!(self.peek() == Some(b':'), "expected ':' after JSON object key");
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
            Ok(JsonValue::Float(s.parse::<f64>().context("invalid JSON float")?))
        } else if let Ok(n) = s.parse::<i64>() {
            Ok(JsonValue::Int(n))
        } else {
            Ok(JsonValue::Float(s.parse::<f64>().context("invalid JSON number")?))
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
                        let cp =
                            0x10000 + (((u32::from(code) - 0xD800) << 10) | (u32::from(lo) - 0xDC00));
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
    fn roundtrips_json_value_and_incoming_notification() {
        let canonical = r#"{"topic":"infra/alerts","title":"Quote \"here\" \\ \u2603 \ud83d\ude80","message":"Line1\nLine2\t\u0007","priority":5,"tags":["disk","root"],"sequence_id":"disk-root","click":"https://host.local/","actions":[{"id":"ack","label":"Ack","action":"view","url":"https://host.local/ack","clear":true}],"app":"fval-bridge","host":"esp32-1","transient":false,"unknown":{"nested":[1,2.5e2,true,null]}}"#;
        let val = JsonValue::parse(canonical).unwrap();
        let parsed = incoming_from_params(&val).unwrap();
        assert_eq!(parsed.topic.as_deref(), Some("infra/alerts"));
        assert_eq!(parsed.app_name, "fval-bridge");
        assert_eq!(parsed.host.as_deref(), Some("esp32-1"));
        assert_eq!(parsed.summary, "Quote \"here\" \\ ☃ 🚀");
        assert_eq!(parsed.body, "Line1\nLine2\t\x07");
        assert_eq!(parsed.priority, 5);
        assert_eq!(parsed.urgency, Urgency::Critical);
        assert_eq!(parsed.tags, vec!["disk", "root"]);
        assert_eq!(parsed.stack_tag.as_deref(), Some("disk-root"));
        assert_eq!(parsed.click.as_deref(), Some("https://host.local/"));
        assert_eq!(parsed.actions.len(), 1);
        assert_eq!(parsed.actions[0].key, "ack");
        assert!(parsed.actions[0].clear);

        let params = incoming_to_params(&parsed, None, None);
        let parsed2 = incoming_from_params(&params).unwrap();
        assert_eq!(parsed2.topic, parsed.topic);
        assert_eq!(parsed2.app_name, parsed.app_name);
        assert_eq!(parsed2.summary, parsed.summary);
        assert_eq!(parsed2.priority, parsed.priority);
        assert_eq!(parsed2.urgency, parsed.urgency);
        assert_eq!(parsed2.tags, parsed.tags);
        assert_eq!(parsed2.actions, parsed.actions);

        // Legacy D-Bus aliases still parse cleanly.
        let legacy = JsonValue::parse(
            r#"{"app":"mail","summary":"Hi","body":"Body","urgency":"low","stack_tag":"s1"}"#,
        )
        .unwrap();
        let p_legacy = incoming_from_params(&legacy).unwrap();
        assert_eq!(p_legacy.priority, 2);
        assert_eq!(p_legacy.urgency, Urgency::Low);
        assert_eq!(p_legacy.stack_tag.as_deref(), Some("s1"));

        let serialized = notification_event_value(
            12,
            &parsed,
            "esp32-1",
            "infra/alerts",
            1_797_177_600,
            2,
            5,
        )
        .to_json_string();
        assert!(!serialized.contains('\n'));
        assert!(serialized.contains("\"event\":\"message\""));
        assert!(serialized.contains("\"topic\":\"infra/alerts\""));
        assert!(serialized.contains("\"priority\":5"));
        assert!(serialized.contains("\"title\":\"Quote \\\"here\\\" \\\\ ☃ 🚀\""));
        assert!(serialized.contains("\\u0007"));
    }

    #[test]
    fn parses_rpc_requests_and_reports_standard_errors() {
        let (id, res) =
            parse_rpc_request(r#"{"jsonrpc":"2.0","id":7,"method":"notify.status","params":{}}"#);
        assert_eq!(id, Some(JsonValue::Int(7)));
        let env = res.unwrap();
        assert_eq!(env.method, "notify.status");

        let (id2, err2) = parse_rpc_request("{bad json");
        assert!(id2.is_none());
        assert_eq!(err2.unwrap_err().0, -32700);

        let (id3, err3) =
            parse_rpc_request(r#"{"jsonrpc":"1.0","id":"abc","method":"notify.status"}"#);
        assert_eq!(id3, Some(JsonValue::Str("abc".into())));
        assert_eq!(err3.unwrap_err().0, -32600);

        let note = rpc_notification_line("notifications/inbox_updated", &inbox_update_value(1, 3));
        assert!(note.ends_with('\n'));
        let parsed_note = JsonValue::parse(note.trim()).unwrap();
        assert!(parsed_note.get("id").is_none());
        assert_eq!(
            parsed_note.get("method").and_then(JsonValue::as_str),
            Some("notifications/inbox_updated")
        );
    }

    #[test]
    fn rejects_invalid_or_empty_notifications() {
        assert!(incoming_from_params(&JsonValue::parse("{}").unwrap()).is_err());
        assert!(JsonValue::parse("{\"summary\":\"ok\"} extra").is_err());
        assert!(JsonValue::parse("{\"summary\":\"\x01\"}").is_err());
        let deep = "[".repeat(40) + &"]".repeat(40);
        assert!(JsonValue::parse(&deep).is_err());
    }
}
