//! Compact `notify.sock` binding for proto/notify.proto. No JSON or method names.
use super::{ids::*, Action, IncomingNotification, Urgency};
use crate::fval_rpc::{decode_raw, RawKey, RawValue};
use anyhow::{bail, ensure, Context, Result};
use fval::wire::Encoder;

pub const MAX_FRAME: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Importance {
    #[default]
    Default = 0,
    Min = 1,
    Low = 2,
    High = 4,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub text: String,
    pub importance: Importance,
    pub labels: Vec<String>,
    pub icon: String,
    pub menu: Vec<Action>,
}

impl From<Notification> for IncomingNotification {
    fn from(n: Notification) -> Self {
        let priority = match n.importance {
            Importance::Default => 3,
            Importance::Min => 1,
            Importance::Low => 2,
            Importance::High => 4,
        };
        Self {
            summary: n.title,
            body: n.text,
            tags: n.labels,
            app_icon: n.icon,
            actions: n.menu,
            priority,
            urgency: Urgency::from_priority(priority),
            ..Default::default()
        }
    }
}

pub enum Message {
    Publish(Notification),
    Watch { locked: bool, topics: Vec<String> },
    Status(u64),
    Deliver(u64, Box<IncomingNotification>),
    Dismiss(u32),
    Action(u32, String),
    Refresh,
}

fn text(value: RawValue) -> Result<String> {
    let RawValue::StringOrBytes(bytes) = value else {
        bail!("expected text")
    };
    Ok(String::from_utf8(bytes)?)
}

fn fields(value: RawValue) -> Result<impl Iterator<Item = Result<(u32, RawValue)>>> {
    let RawValue::Tagged(entries) = value else {
        bail!("expected tagged fields")
    };
    let mut seen = 0u64;
    Ok(entries.into_iter().map(move |(key, value)| {
        let RawKey::Uint(tag) = key else {
            bail!("numeric tags required")
        };
        if tag < 64 {
            ensure!(seen & (1 << tag) == 0, "duplicate field");
            seen |= 1 << tag;
        }
        Ok((tag.try_into()?, value))
    }))
}

pub fn decode(bytes: &[u8]) -> Result<Message> {
    let mut component = None;
    let mut method = None;
    let mut body = None;
    let mut id = None;
    for field in fields(decode_raw(bytes)?)? {
        match field? {
            (2, RawValue::Uint(v)) => method = Some(v),
            (3, RawValue::Uint(v)) => id = Some(v),
            (3 | 6 | 7, _) => bail!("invalid request"),
            (5, v) => body = Some(v),
            (13, RawValue::Uint(v)) => component = Some(v),
            _ => {}
        }
    }
    ensure!(
        component == Some(COMPONENT_NOTIFY.into()),
        "wrong notification endpoint"
    );
    let method = u32::try_from(method.context("missing method")?)?;
    let body = body.unwrap_or_else(|| RawValue::Tagged(vec![]));
    match (method, id) {
        (METHOD_NOTIFY_PUBLISH, None) => Ok(Message::Publish(notification(body)?)),
        (METHOD_NOTIFY_STATUSREPORT, Some(id)) => Ok(Message::Status(id)),
        (METHOD_NOTIFY_DELIVER, Some(id)) => {
            Ok(Message::Deliver(id, Box::new(local_delivery(body)?)))
        }
        (METHOD_NOTIFY_REFRESH, None) => Ok(Message::Refresh),
        (METHOD_NOTIFY_WATCH, None) => {
            let mut locked = false;
            let mut topics = vec![];
            for field in fields(body)? {
                match field? {
                    (FIELD_NOTIFY_WATCH_LOCKED_DISPLAY, RawValue::Bool(v)) => locked = v,
                    (FIELD_NOTIFY_WATCH_TOPICS, RawValue::List(items)) => {
                        topics = items.into_iter().map(text).collect::<Result<_>>()?
                    }
                    _ => bail!("invalid watch options"),
                }
            }
            Ok(Message::Watch { locked, topics })
        }
        (METHOD_NOTIFY_DISMISS | METHOD_NOTIFY_ACTION, None) => {
            let mut target = None;
            let mut key = String::new();
            for field in fields(body)? {
                match field? {
                    (1, RawValue::Uint(v)) => target = Some(u32::try_from(v)?),
                    (2, v) => key = text(v)?,
                    _ => bail!("invalid target"),
                }
            }
            let target = target.context("missing target")?;
            if method == METHOD_NOTIFY_DISMISS {
                return Ok(Message::Dismiss(target));
            }
            ensure!(target != 0 && !key.is_empty(), "invalid action");
            Ok(Message::Action(target, key))
        }
        _ => bail!("invalid notification operation"),
    }
}

pub const MAX_MENU: usize = 32;

fn icon(value: RawValue) -> Result<String> {
    let s = text(value)?;
    ensure!(
        s.is_empty()
            || (s.len() <= 80
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                && !s.contains(['/', '\\', ':'])),
        "invalid symbolic icon"
    );
    Ok(s)
}

fn menu(items: Vec<RawValue>) -> Result<Vec<Action>> {
    ensure!(items.len() <= MAX_MENU, "too many menu items");
    let mut actions = Vec::new();
    for item in items {
        let mut a = Action::simple("", "");
        for field in fields(item)? {
            match field? {
                (1, v) => a.key = text(v)?,
                (2, v) => a.label = text(v)?,
                (3, v) => a.icon = icon(v)?,
                (4, RawValue::Bool(v)) => a.disabled = v,
                _ => bail!("invalid action field"),
            }
        }
        ensure!(
            !a.key.is_empty()
                && a.key.len() <= 128
                && !a.key.chars().any(char::is_control)
                && a.label.len() <= 512
                && !a.label.chars().any(char::is_control)
                && !actions.iter().any(|old: &Action| old.key == a.key),
            "invalid or duplicate action"
        );
        actions.push(a);
    }
    Ok(actions)
}

fn notification(body: RawValue) -> Result<Notification> {
    let mut n = Notification::default();
    for field in fields(body)? {
        match field? {
            (FIELD_NOTIFY_PUBLISH_TITLE, v) => n.title = text(v)?,
            (FIELD_NOTIFY_PUBLISH_TEXT, v) => n.text = text(v)?,
            (FIELD_NOTIFY_PUBLISH_IMPORTANCE, RawValue::Uint(v)) => {
                n.importance = match v {
                    0 => Importance::Default,
                    1 => Importance::Min,
                    2 => Importance::Low,
                    4 => Importance::High,
                    _ => bail!("invalid importance"),
                }
            }
            (FIELD_NOTIFY_PUBLISH_LABELS, RawValue::List(items)) => {
                n.labels = items.into_iter().map(text).collect::<Result<_>>()?
            }
            (FIELD_NOTIFY_PUBLISH_ICON, v) => n.icon = icon(v)?,
            (FIELD_NOTIFY_PUBLISH_MENU, RawValue::List(items)) => n.menu = menu(items)?,
            (3 | 4 | 6, _) => bail!("invalid notification field"),
            _ => {}
        }
    }
    ensure!(!n.title.trim().is_empty(), "missing title");
    Ok(n)
}

fn local_delivery(body: RawValue) -> Result<IncomingNotification> {
    let mut local = IncomingNotification::default();
    let mut portable = None;
    for field in fields(body)? {
        match field? {
            (FIELD_NOTIFY_DELIVER_NOTIFICATION, v) => portable = Some(notification(v)?),
            (FIELD_NOTIFY_DELIVER_APP, v) => local.app_name = text(v)?,
            (FIELD_NOTIFY_DELIVER_TOPIC, v) => local.topic = Some(text(v)?),
            (FIELD_NOTIFY_DELIVER_HOST, v) => local.host = Some(text(v)?),
            (FIELD_NOTIFY_DELIVER_CATEGORY, v) => local.category = Some(text(v)?),
            (FIELD_NOTIFY_DELIVER_CLICK, v) => local.click = Some(text(v)?),
            (FIELD_NOTIFY_DELIVER_STACK_TAG, v) => local.stack_tag = Some(text(v)?),
            (FIELD_NOTIFY_DELIVER_REPLACES_ID, RawValue::Uint(v)) => {
                local.replaces_id = v.try_into()?
            }
            (FIELD_NOTIFY_DELIVER_TIMEOUT_MS, RawValue::Uint(v)) => {
                local.expire_timeout = v.try_into()?
            }
            (FIELD_NOTIFY_DELIVER_TIMEOUT_MS, RawValue::Neg(v)) => {
                local.expire_timeout = v.try_into()?
            }
            (FIELD_NOTIFY_DELIVER_TRANSIENT, RawValue::Bool(v)) => local.transient = v,
            (FIELD_NOTIFY_DELIVER_PRIORITY, RawValue::Uint(v @ 1..=5)) => local.priority = v as u8,
            (FIELD_NOTIFY_DELIVER_ACTION_PAIRS, RawValue::List(items)) => {
                let mut items = items.into_iter();
                while let Some(key) = items.next() {
                    local.actions.push(Action::simple(
                        text(key)?,
                        text(items.next().context("missing action label")?)?,
                    ));
                }
            }
            _ => bail!("invalid local delivery"),
        }
    }
    let n = IncomingNotification::from(portable.context("missing notification")?);
    local.summary = n.summary;
    local.body = n.body;
    local.tags = n.tags;
    local.app_icon = n.app_icon;
    if !n.actions.is_empty() {
        ensure!(local.actions.is_empty(), "duplicate action lists");
        local.actions = n.actions;
    }
    local.urgency = n.urgency;
    if Urgency::from_priority(local.priority) != n.urgency {
        local.priority = n.priority;
    }
    Ok(local)
}

fn put_notification(e: &mut Encoder<Vec<u8>>, n: &IncomingNotification) -> Result<()> {
    let importance = match n.urgency {
        Urgency::Critical => Importance::High,
        Urgency::Low if n.priority == 1 => Importance::Min,
        Urgency::Low => Importance::Low,
        Urgency::Normal => Importance::Default,
    };
    ensure!(!n.summary.trim().is_empty(), "missing title");
    e.begin_tagged()?;
    e.u64(FIELD_NOTIFY_PUBLISH_TITLE.into())?;
    e.bytes(n.summary.as_bytes())?;
    e.u64(FIELD_NOTIFY_PUBLISH_TEXT.into())?;
    e.bytes(n.body.as_bytes())?;
    e.u64(FIELD_NOTIFY_PUBLISH_IMPORTANCE.into())?;
    e.u64(importance as u64)?;
    e.u64(FIELD_NOTIFY_PUBLISH_LABELS.into())?;
    e.begin_list()?;
    for tag in &n.tags {
        e.bytes(tag.as_bytes())?;
    }
    e.end()?;
    if !n.app_icon.is_empty() && n.app_icon.len() <= 80 && !n.app_icon.contains(['/', '\\', ':']) {
        e.u64(FIELD_NOTIFY_PUBLISH_ICON.into())?;
        e.bytes(n.app_icon.as_bytes())?;
    }
    if !n.actions.is_empty() {
        ensure!(n.actions.len() <= MAX_MENU, "too many actions");
        e.u64(FIELD_NOTIFY_PUBLISH_MENU.into())?;
        e.begin_list()?;
        for a in &n.actions {
            e.begin_tagged()?;
            for (tag, s) in [(1, &a.key), (2, &a.label), (3, &a.icon)] {
                if s.is_empty() && tag == 3 {
                    continue;
                }
                e.u64(tag)?;
                e.bytes(s.as_bytes())?;
            }
            if a.disabled {
                e.u64(4)?;
                e.bool(true)?;
            }
            e.end()?;
        }
        e.end()?;
    }
    e.end()?;
    Ok(())
}

fn header(method: u32, request: bool) -> Result<Encoder<Vec<u8>>> {
    let mut e = Encoder::to_vec();
    e.begin_tagged()?;
    e.u64(2)?;
    e.u64(method.into())?;
    if request {
        e.u64(3)?;
        e.u64(1)?;
    }
    Ok(e)
}
fn finish(mut e: Encoder<Vec<u8>>) -> Result<Vec<u8>> {
    e.end()?;
    let bytes = e.finish_vec();
    ensure!(bytes.len() <= MAX_FRAME, "notification too large");
    Ok(bytes)
}
fn finish_request(mut e: Encoder<Vec<u8>>) -> Result<Vec<u8>> {
    e.u64(13)?;
    e.u64(COMPONENT_NOTIFY.into())?;
    finish(e)
}
pub fn publish(n: &IncomingNotification, to: Option<&str>) -> Result<Vec<u8>> {
    let mut e = header(METHOD_NOTIFY_PUBLISH, false)?;
    e.u64(5)?;
    put_notification(&mut e, n)?;
    if let Some(dest) = to {
        e.u64(9)?;
        e.bytes(dest.as_bytes())?;
    }
    finish_request(e)
}
pub fn deliver(n: &IncomingNotification) -> Result<Vec<u8>> {
    let mut e = header(METHOD_NOTIFY_DELIVER, true)?;
    e.u64(5)?;
    e.begin_tagged()?;
    e.u64(1)?;
    put_notification(&mut e, n)?;
    for (tag, value) in [
        (2, Some(&n.app_name)),
        (3, n.topic.as_ref()),
        (4, n.host.as_ref()),
        (5, n.category.as_ref()),
        (6, n.click.as_ref()),
        (7, n.stack_tag.as_ref()),
    ] {
        if let Some(s) = value {
            e.u64(tag)?;
            e.bytes(s.as_bytes())?;
        }
    }
    e.u64(8)?;
    e.u64(n.replaces_id.into())?;
    e.u64(9)?;
    e.i64(n.expire_timeout.into())?;
    e.u64(10)?;
    e.bool(n.transient)?;
    e.u64(11)?;
    e.u64(n.priority.into())?;
    e.end()?;
    finish_request(e)
}
pub fn watch(locked: bool, topics: &[String]) -> Result<Vec<u8>> {
    let mut e = header(METHOD_NOTIFY_WATCH, false)?;
    e.u64(5)?;
    e.begin_tagged()?;
    e.u64(1)?;
    e.bool(locked)?;
    e.u64(2)?;
    e.begin_list()?;
    for t in topics {
        e.bytes(t.as_bytes())?;
    }
    e.end()?;
    e.end()?;
    finish_request(e)
}
pub fn target(id: u32, key: Option<&str>) -> Result<Vec<u8>> {
    let mut e = header(
        if key.is_some() {
            METHOD_NOTIFY_ACTION
        } else {
            METHOD_NOTIFY_DISMISS
        },
        false,
    )?;
    e.u64(5)?;
    e.begin_tagged()?;
    e.u64(1)?;
    e.u64(id.into())?;
    if let Some(key) = key {
        e.u64(2)?;
        e.bytes(key.as_bytes())?;
    }
    e.end()?;
    finish_request(e)
}
pub fn refresh() -> Result<Vec<u8>> {
    finish_request(header(METHOD_NOTIFY_REFRESH, false)?)
}
pub fn status() -> Result<Vec<u8>> {
    finish_request(header(METHOD_NOTIFY_STATUSREPORT, true)?)
}

#[derive(Default, Debug, PartialEq)]
pub struct Status {
    pub unread: usize,
    pub total: usize,
    pub locked_displays: usize,
    pub wayland: bool,
    pub tmux: bool,
    pub dbus: bool,
}

pub enum Reply {
    Assigned(u32),
    Status(Status),
}
pub fn reply(id: u64, result: Reply) -> Result<Vec<u8>> {
    let mut e = Encoder::to_vec();
    e.begin_tagged()?;
    e.u64(3)?;
    e.u64(id)?;
    e.u64(6)?;
    e.begin_tagged()?;
    match result {
        Reply::Assigned(assigned) => {
            e.u64(1)?;
            e.u64(assigned.into())?;
        }
        Reply::Status(s) => {
            for (tag, n) in [(1, s.unread), (2, s.total), (3, s.locked_displays)] {
                e.u64(tag)?;
                e.u64(n as u64)?;
            }
            for (tag, b) in [(4, s.wayland), (5, s.tmux), (6, s.dbus)] {
                e.u64(tag)?;
                e.bool(b)?;
            }
        }
    }
    e.end()?;
    finish(e)
}
pub fn read_reply(bytes: &[u8], method: u32) -> Result<Reply> {
    let mut id = None;
    let mut body = None;
    for field in fields(decode_raw(bytes)?)? {
        match field? {
            (3, RawValue::Uint(v)) => id = Some(v),
            (6, v) => body = Some(v),
            (7, _) => bail!("notification request failed"),
            _ => {}
        }
    }
    ensure!(id == Some(1), "unexpected reply id");
    let mut first = None;
    let mut s = Status::default();
    for field in fields(body.context("missing result")?)? {
        match field? {
            (1, RawValue::Uint(n)) => first = Some(n),
            (2, RawValue::Uint(n)) => {
                s.total = n.try_into()?;
            }
            (3, RawValue::Uint(n)) => s.locked_displays = n.try_into()?,
            (4, RawValue::Bool(b)) => s.wayland = b,
            (5, RawValue::Bool(b)) => s.tmux = b,
            (6, RawValue::Bool(b)) => s.dbus = b,
            _ => bail!("invalid result"),
        }
    }
    let first = first.context("missing response field")?;
    if method == METHOD_NOTIFY_DELIVER {
        return Ok(Reply::Assigned(first.try_into()?));
    }
    ensure!(
        method == METHOD_NOTIFY_STATUSREPORT,
        "unexpected reply method"
    );
    s.unread = first.try_into()?;
    Ok(Reply::Status(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_delivery() {
        let n = Notification {
            title: "A".into(),
            text: "B".into(),
            importance: Importance::High,
            labels: vec!["C".into()],
            ..Default::default()
        };
        let frame = publish(&n.clone().into(), None).unwrap();
        assert_eq!(
            frame,
            [
                0xf4, 2, 1, 5, 0xf4, 1, 0x81, 65, 2, 0x81, 66, 3, 4, 4, 0xf1, 0x81, 67, 0xff,
                0xff, 13, 1, 0xff
            ]
        );
        let Message::Publish(decoded) = decode(&frame).unwrap() else {
            panic!()
        };
        assert_eq!(decoded, n);
        for i in 0..frame.len() {
            assert!(decode(&frame[..i]).is_err());
        }
    }
    #[test]
    fn reject_named_fields_and_requests() {
        let mut request = status().unwrap();
        assert!(decode(&request).is_ok());
        request[0] = 0xf3; // Numeric keys alone do not make a map a tagged record.
        assert!(decode(&request).is_err());
        assert!(decode(&[0xf4, 2, 1, 5, 0xf3, 0x81, 65, 1, 0xff, 13, 1, 0xff]).is_err());
        assert!(decode(&[0xf4, 2, 2, 3, 1, 13, 1, 0xff]).is_err());
    }
}
