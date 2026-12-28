use super::*;
use crate::{fval_rpc as fval, json::obj};

pub(super) fn decode(binary: bool, frame: &[u8]) -> Result<(String, Option<Value>, Value)> {
    let (method, id, params) = if binary {
        let req = fval::decode_request_with(
            frame,
            "window",
            &["window"],
            |n| match n {
                1 => Some("watch"),
                2 => Some("activate"),
                3 => Some("watch_input"),
                _ => None,
            },
            |_, env| fval::map_tagged_env(env, |tag| (tag == 1).then_some("id")),
        )?;
        (req.method, req.id, req.params)
    } else {
        let req = json::parse_rpc_request(std::str::from_utf8(frame)?)
            .1
            .map_err(|(_, msg)| anyhow::anyhow!(msg))?;
        (req.method, req.id, req.params)
    };
    Ok((
        method.strip_prefix("window.").unwrap_or(&method).to_owned(),
        id,
        params,
    ))
}

pub(super) fn encode(binary: bool, id: &Value, body: &Value) -> Result<Vec<u8>> {
    let data = if binary {
        fval::encode_result(id, body)?
    } else {
        json::rpc_result_line(id, body).into_bytes()
    };
    ensure!(data.len() <= MAX_FRAME, "oversize snapshot");
    Ok(data)
}

pub(super) fn list<'a>(windows: impl Iterator<Item = &'a Window>) -> Value {
    obj(vec![(
        "windows",
        Value::Array(
            windows
                .map(|w| {
                    obj(vec![
                        ("id", Value::Int(w.id as i64)),
                        ("app", Value::Str(w.app.clone())),
                        ("title", Value::Str(w.title.clone())),
                        ("active", Value::Bool(w.active)),
                    ])
                })
                .collect(),
        ),
    )])
}

pub(super) fn parse_list(body: &Value) -> Result<Vec<Window>> {
    let items = body
        .get("windows")
        .and_then(Value::as_array)
        .context("missing windows")?;
    ensure!(items.len() <= MAX_WINDOWS, "too many windows");
    let mut ids = std::collections::BTreeSet::new();
    items
        .iter()
        .map(|item| {
            let id = item
                .get("id")
                .and_then(Value::as_u64)
                .context("missing id")?;
            ensure!(id != 0 && ids.insert(id), "invalid window ID");
            let text = |key| item.get(key).and_then(Value::as_str).unwrap_or_default();
            Ok(Window {
                id,
                app: label(text("app"), 48),
                title: label(text("title"), 128),
                active: item.get("active").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

pub(super) fn route(r: &InputRoute) -> Value {
    let target = |t: &Option<WindowRef>| {
        obj(vec![
            (
                "host",
                Value::Str(t.as_ref().map(|r| r.host.clone()).unwrap_or_default()),
            ),
            ("id", Value::Int(t.as_ref().map_or(0, |r| r.id as i64))),
        ])
    };
    obj(vec![
        ("keyboard", target(&r.keyboard)),
        ("mouse", target(&r.mouse)),
    ])
}

pub(super) fn parse_route(body: &Value) -> Result<InputRoute> {
    let target = |key| -> Result<Option<WindowRef>> {
        let t = body.get(key).context("missing destination")?;
        let id = t.get("id").and_then(Value::as_u64).context("missing id")?;
        if id == 0 {
            return Ok(None);
        }
        let host = t
            .get("host")
            .and_then(Value::as_str)
            .context("missing host")?;
        Ok(Some(WindowRef {
            host: host.into(),
            id,
        }))
    };
    Ok(InputRoute {
        keyboard: target("keyboard")?,
        mouse: target("mouse")?,
    })
}
