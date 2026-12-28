//! Optional CLI presentation, never used on the socket.
use lock_common::{
    json::{obj, JsonValue},
    notify::{wire::Notification, Action, StoredMessage},
};

pub fn event(n: Notification) -> String {
    obj(vec![
        ("title", JsonValue::Str(n.title)),
        ("text", JsonValue::Str(n.text)),
        ("importance", JsonValue::Int(n.importance as i64)),
        ("labels", tags_to_value(&n.labels)),
    ])
    .to_json_string()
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

/// Builds a `StatusResponse` JSON value.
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
