//! Shared bar data and local control clients. No compositor connection required.
mod menu;
mod status;
use crate::{
    ipc,
    json::{self, extract_rpc_result, JsonValue},
    local, runtime,
};
use anyhow::{bail, ensure, Context, Result};
pub use menu::{Menu, MenuOrigin, Selection};
pub use status::{clock_timezone, Battery, BatteryWarning, Status};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
};

/// One short label. Frontends decide how to draw or substitute the icon.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct Slot {
    pub text: String,
    pub icon: Option<char>,
}

impl Slot {
    /// An empty publication clears the label.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.icon.is_none()
    }

    /// Decode a single-line publisher label. Captions require a text field;
    /// menus may supply only an icon. Reject ambiguous multi-character icons.
    pub fn from_json(snapshot: &JsonValue, require_text: bool) -> Option<Self> {
        let text = match snapshot.get("text") {
            None if !require_text => "",
            value => value?.as_str()?,
        };
        let icon = match snapshot.get("icon") {
            None | Some(JsonValue::Null) => None,
            Some(value) => {
                let mut chars = value.as_str()?.chars();
                let icon = chars.next()?;
                if icon.is_whitespace() || icon.is_control() || chars.next().is_some() {
                    return None;
                }
                Some(icon)
            }
        };
        let text: String = text
            .chars()
            .take(96)
            .map(|ch| {
                if ch.is_control() || ch.is_whitespace() {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        Some(Self {
            text: text.trim().to_owned(),
            icon,
        })
    }
}

// Endpoint-local one-way FVal: cid 1, OpenApps / OpenWindows / OpenNotifications.
pub const APPS: &[u8] = &[0xf4, 2, 1, 13, 1, 0xff];
pub const WINDOWS: &[u8] = &[0xf4, 2, 2, 13, 1, 0xff];
pub const NOTIFICATIONS: &[u8] = &[0xf4, 2, 4, 13, 1, 0xff];

#[test]
fn publisher_label_preserves_unicode_and_stays_on_one_line() {
    let parse = |text| Slot::from_json(&JsonValue::parse(text).unwrap(), true);
    let slot = parse(r#"{"text":"  mesh\nonline\t! ","icon":"✓"}"#).unwrap();
    assert_eq!(slot.text, "mesh online !");
    assert_eq!(slot.icon, Some('✓'));
    assert_eq!(parse(r#"{"text":""}"#), Some(Slot::default()));
    assert!(parse(r#"{"text":"bad","icon":"two"}"#).is_none());
    assert!(parse(r#"{"icon":"+"}"#).is_none());
}

pub fn open_notifications() -> Result<()> {
    Ok(connect_bar()?.write_all(NOTIFICATIONS)?)
}

fn connect_bar() -> Result<UnixStream> {
    let dir = local::directory(false)?;
    let path = PathBuf::from(format!("/proc/self/fd/{}/bar.sock", dir.as_raw_fd()));
    ipc::connect(&path, unsafe { libc::geteuid() }).context("connect to desktop bar")
}

pub fn open_search(apps: bool) -> Result<()> {
    connect_bar()?.write_all(if apps { APPS } else { WINDOWS })?;
    Ok(())
}

pub fn scheme(target: &str) -> Option<&str> {
    let (name, _) = target.split_once(':')?;
    (name.as_bytes().first()?.is_ascii_alphabetic()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b)))
    .then_some(name)
}

// bar.Open: one absolute path or URI, no handler, command or environment.
pub fn open_frame(target: &str) -> Result<Vec<u8>> {
    ensure!(
        target.len() <= 32 * 1024
            && !target.chars().any(char::is_control)
            && (Path::new(target).is_absolute() || scheme(target).is_some()),
        "invalid open target"
    );
    let mut e = fval::wire::Encoder::to_vec();
    e.begin_tagged()?;
    for v in [2, 3, 3, 1, 5] {
        e.u64(v)?;
    }
    e.begin_tagged()?;
    e.u64(1)?;
    e.bytes(target.as_bytes())?;
    e.end()?;
    e.u64(13)?;
    e.u64(1)?;
    e.end()?;
    Ok(e.finish_vec())
}

/// The only target type permitted by the isolated browser adapter.
pub fn web_url(target: &str) -> bool {
    let Some((scheme, rest)) = target.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !rest.starts_with(['/', '?', '#'])
        && !rest.is_empty()
        && !target.contains('\\')
        && !target.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub fn decode_open(frame: &[u8]) -> Result<String> {
    use crate::fval_rpc as wire;
    let req = wire::decode_request_with(
        frame,
        "bar",
        &["bar"],
        |n| (n == 3).then_some("open"),
        |_, env| wire::map_tagged_env(env, |tag| (tag == 1).then_some("target")),
    )?;
    let target = req
        .params
        .get("target")
        .and_then(JsonValue::as_str)
        .context("missing target")?;
    ensure!(open_frame(target)? == frame, "invalid open request");
    Ok(target.into())
}

pub fn open(target: &str) -> Result<u8> {
    ensure!(!target.is_empty(), "empty target");
    let absolute;
    let path = Path::new(target);
    let target = if scheme(target).is_some() && (target.contains("://") || !path.exists()) {
        target
    } else {
        let full = std::path::absolute(path)?;
        // Resolve parent traversals with filesystem semantics, retaining a
        // final symlink for handlers that explicitly disallow following it.
        absolute = match (full.parent(), full.file_name()) {
            (Some(parent), Some(name))
                if parent
                    .components()
                    .any(|c| c == std::path::Component::ParentDir) =>
            {
                parent.canonicalize().map(|p| p.join(name)).unwrap_or(full)
            }
            _ => full,
        };
        absolute.to_str().context("path must be UTF-8")?
    };
    let frame = open_frame(target)?;
    let mut stream = connect_bar()?;
    // A chooser may wait for the user. Closing the panel or the bar ends the request.
    stream.set_read_timeout(None)?;
    stream.write_all(&frame)?;
    let mut reply = Vec::new();
    stream.take(64).read_to_end(&mut reply)?;
    let code = crate::fval_rpc::decode_reply(&reply)?
        .as_u32()
        .context("invalid open reply")?;
    ensure!(code <= 4, "invalid open status");
    Ok(code as u8)
}

pub const SOCKET_NAME: &str = "idle.sock";
pub const DEFAULT_KEEP_SECS: u32 = 60;
pub const MAX_KEEP_SECS: u32 = 3600;
pub const MAX_LINE_BYTES: usize = 64 * 1024;

pub fn sanitize_single_line(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    for ch in raw.chars() {
        let mapped = if ch == '\t' || ch == '\n' || ch == '\r' {
            ' '
        } else if ch.is_ascii() && (0x20..=0x7e).contains(&(ch as u8)) {
            ch
        } else {
            continue;
        };
        if mapped == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        out.push(mapped);
        if out.len() >= max_len {
            break;
        }
    }
    out.trim_end().to_string()
}

pub fn default_socket_path() -> Result<PathBuf> {
    if let Some(raw) = std::env::var_os("LOCK_WAYLAND_IDLE_CONTROL_SOCKET") {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            bail!("LOCK_WAYLAND_IDLE_CONTROL_SOCKET must be absolute");
        }
        return Ok(path);
    }
    Ok(runtime::path()?.join(local::DIR_NAME).join(SOCKET_NAME))
}

pub fn read_line_blocking(stream: &mut UnixStream) -> Result<String> {
    let mut resp = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if resp.len() >= MAX_LINE_BYTES {
                    bail!("control reply too large");
                }
                resp.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    String::from_utf8(resp).context("invalid UTF-8 control reply")
}

pub fn call(explicit_path: Option<&Path>, method: &str, params: &JsonValue) -> Result<JsonValue> {
    let path = match explicit_path {
        Some(p) => p.to_path_buf(),
        None => default_socket_path()?,
    };
    let mut stream = ipc::connect(&path, unsafe { libc::geteuid() })
        .with_context(|| format!("connect idle control socket {}", path.display()))?;
    let line = json::rpc_request_line(&JsonValue::Int(1), method, params);
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let reply = read_line_blocking(&mut stream)?;
    extract_rpc_result(&reply)
}

const IDLE_CLI_USAGE: &str = "usage: barctl idle <status | keep [SECONDS] [--wake] [--reason TEXT] | wake | lock | dpms <on|off>>";

pub fn run_idle(args: &[String]) -> Result<()> {
    let Some(sub) = args.first().map(String::as_str) else {
        bail!("{IDLE_CLI_USAGE}");
    };
    if matches!(sub, "--help" | "-h" | "help") {
        println!("{IDLE_CLI_USAGE}");
        return Ok(());
    }

    let (method, params) = match sub {
        "status" => {
            ensure!(args.len() == 1, "{IDLE_CLI_USAGE}");
            ("idle.status", json::obj(Vec::new()))
        }
        "wake" => {
            ensure!(args.len() == 1, "{IDLE_CLI_USAGE}");
            ("idle.wake", json::obj(Vec::new()))
        }
        "lock" => {
            ensure!(args.len() == 1, "{IDLE_CLI_USAGE}");
            ("idle.lock", json::obj(Vec::new()))
        }
        "dpms" => {
            ensure!(args.len() == 2, "{IDLE_CLI_USAGE}");
            let mode = match args[1].as_str() {
                "on" => "on",
                "off" => "off",
                _ => bail!("{IDLE_CLI_USAGE}"),
            };
            (
                "idle.dpms",
                json::obj(vec![
                    ("mode", JsonValue::Str(mode.to_string())),
                    ("off", JsonValue::Bool(mode == "off")),
                ]),
            )
        }
        "keep" => {
            let mut seconds: Option<u32> = None;
            let mut wake = false;
            let mut reason: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--wake" => {
                        wake = true;
                        i += 1;
                    }
                    "--reason" => {
                        i += 1;
                        let raw = args.get(i).context("missing --reason text")?;
                        let clean = sanitize_single_line(raw, 64);
                        if !clean.is_empty() {
                            reason = Some(clean);
                        }
                        i += 1;
                    }
                    val if !val.starts_with('-') && seconds.is_none() => {
                        let parsed: u32 = val.parse().context("keep seconds must be an integer")?;
                        ensure!(
                            (1..=MAX_KEEP_SECS).contains(&parsed),
                            "keep seconds must be within 1..={MAX_KEEP_SECS}"
                        );
                        seconds = Some(parsed);
                        i += 1;
                    }
                    _ => bail!("{IDLE_CLI_USAGE}"),
                }
            }
            let mut fields = vec![
                (
                    "seconds",
                    JsonValue::Int(i64::from(seconds.unwrap_or(DEFAULT_KEEP_SECS))),
                ),
                ("wake", JsonValue::Bool(wake)),
            ];
            if let Some(r) = reason {
                fields.push(("reason", JsonValue::Str(r)));
            }
            ("idle.keep", json::obj(fields))
        }
        _ => bail!("{IDLE_CLI_USAGE}"),
    };

    let result = call(None, method, &params)?;
    println!("{}", result.to_json_string());
    Ok(())
}
