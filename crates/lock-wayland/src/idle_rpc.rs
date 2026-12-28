//! Dual `fval::wire` + JSON-RPC 2.0 idle control socket (`idle.sock`) and
//! optional coordinator service client (`LOCK_WAYLAND_IDLE_SERVICE_SOCKET`).

use crate::settings::{sanitize_single_line, WireEncoding};
use anyhow::{bail, ensure, Context, Result};
use lock_common::{
    fval_rpc, ipc,
    json::{self, extract_rpc_result, JsonValue},
    local,
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use lock_common::bar::{
    read_line_blocking, DEFAULT_KEEP_SECS, MAX_KEEP_SECS, MAX_LINE_BYTES, SOCKET_NAME,
};
const MAX_CLIENTS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleStage {
    Lock,
    DpmsOff,
}

impl IdleStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::DpmsOff => "dpms_off",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleDecision {
    Proceed,
    Keep {
        seconds: u32,
        reason: Option<String>,
    },
}

pub fn parse_idle_decision(val: &JsonValue) -> IdleDecision {
    let keep_action = val
        .get("action")
        .or_else(|| val.get("1"))
        .and_then(JsonValue::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("keep"));
    let keep_flag = val
        .get("keep")
        .or_else(|| val.get("2"))
        .and_then(JsonValue::as_bool)
        == Some(true);
    if !keep_action && !keep_flag {
        return IdleDecision::Proceed;
    }
    let seconds = val
        .get("seconds")
        .or_else(|| val.get("keep_seconds"))
        .or_else(|| val.get("ttl_secs"))
        .or_else(|| val.get("3"))
        .and_then(JsonValue::as_u64)
        .map(|n| n.clamp(1, u64::from(MAX_KEEP_SECS)) as u32)
        .unwrap_or(DEFAULT_KEEP_SECS);
    let reason = val
        .get("reason")
        .or_else(|| val.get("4"))
        .and_then(JsonValue::as_str)
        .map(|s| sanitize_single_line(s, 64))
        .filter(|s| !s.is_empty());
    IdleDecision::Keep { seconds, reason }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleSnapshot {
    pub seat_group: String,
    pub seat_id: String,
    pub locked: bool,
    pub locking: bool,
    pub dpms_off: bool,
    pub dpms_supported: bool,
    pub outputs: u32,
    pub seats: u32,
    pub idle: bool,
    pub keep_remaining_secs: u32,
    pub keep_reason: Option<String>,
    pub lock_timeout_secs: u32,
    pub dpms_timeout_secs: u32,
    pub locked_dpms_timeout_secs: u32,
    pub service_configured: bool,
    pub show_locked_notifications: bool,
    pub away: bool,
}

impl IdleSnapshot {
    pub fn to_status_json(&self) -> JsonValue {
        let keep_reason = match &self.keep_reason {
            Some(r) => JsonValue::Str(r.clone()),
            None => JsonValue::Null,
        };
        json::obj(vec![
            ("seat_group", JsonValue::Str(self.seat_group.clone())),
            ("seat_id", JsonValue::Str(self.seat_id.clone())),
            ("locked", JsonValue::Bool(self.locked)),
            ("locking", JsonValue::Bool(self.locking)),
            ("dpms_off", JsonValue::Bool(self.dpms_off)),
            ("dpms_supported", JsonValue::Bool(self.dpms_supported)),
            ("outputs", JsonValue::Int(i64::from(self.outputs))),
            ("seats", JsonValue::Int(i64::from(self.seats))),
            ("idle", JsonValue::Bool(self.idle)),
            (
                "keep_remaining_secs",
                JsonValue::Int(i64::from(self.keep_remaining_secs)),
            ),
            ("keep_reason", keep_reason),
            (
                "lock_timeout_secs",
                JsonValue::Int(i64::from(self.lock_timeout_secs)),
            ),
            (
                "dpms_timeout_secs",
                JsonValue::Int(i64::from(self.dpms_timeout_secs)),
            ),
            (
                "locked_dpms_timeout_secs",
                JsonValue::Int(i64::from(self.locked_dpms_timeout_secs)),
            ),
            (
                "service_configured",
                JsonValue::Bool(self.service_configured),
            ),
            (
                "show_locked_notifications",
                JsonValue::Bool(self.show_locked_notifications),
            ),
            (
                "mode",
                JsonValue::Str(if self.away { "away" } else { "active" }.into()),
            ),
        ])
    }

    pub fn to_state_event_json(&self) -> JsonValue {
        let keep_reason = match &self.keep_reason {
            Some(r) => JsonValue::Str(r.clone()),
            None => JsonValue::Null,
        };
        json::obj(vec![
            ("seat_group", JsonValue::Str(self.seat_group.clone())),
            ("seat_id", JsonValue::Str(self.seat_id.clone())),
            ("locked", JsonValue::Bool(self.locked)),
            ("locking", JsonValue::Bool(self.locking)),
            ("dpms_off", JsonValue::Bool(self.dpms_off)),
            ("idle", JsonValue::Bool(self.idle)),
            (
                "keep_remaining_secs",
                JsonValue::Int(i64::from(self.keep_remaining_secs)),
            ),
            ("keep_reason", keep_reason),
        ])
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IncomingIdleRpc {
    pub client_id: u64,
    pub id: Option<JsonValue>,
    pub method: String,
    pub params: JsonValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireMode {
    Unknown,
    JsonRpc,
    Fval,
}

struct ClientConn {
    output: ipc::PendingWrites,
    id: u64,
    stream: UnixStream,
    buf: Vec<u8>,
    wire: WireMode,
    subscribed: bool,
    topics: Vec<String>,
    read_eof: bool,
    pending_replies: usize,
}

/// Nonblocking same-UID Unix dual `fval::wire` + JSON-RPC 2.0 server for `idle.sock`.
pub struct IdleControlServer {
    pub(crate) listener: UnixListener,
    _dir: Option<File>,
    path: PathBuf,
    identity: (u64, u64),
    uid: u32,
    clients: Vec<ClientConn>,
    next_client_id: u64,
}

impl IdleControlServer {
    /// Binds `$XDG_RUNTIME_DIR/seat-local/idle.sock` or an explicit socket path.
    /// Call only after acquiring `watch.lock` exclusively.
    pub fn bind(explicit_path: Option<&Path>) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let (dir, path) = match explicit_path {
            Some(p) => {
                ensure!(p.is_absolute(), "idle control socket path must be absolute");
                (None, p.to_path_buf())
            }
            None => {
                let dir = local::directory(true)?;
                let path =
                    PathBuf::from(format!("/proc/self/fd/{}/{SOCKET_NAME}", dir.as_raw_fd()));
                (Some(dir), path)
            }
        };

        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                let meta = fs::symlink_metadata(&path)
                    .with_context(|| format!("inspect existing {}", path.display()))?;
                if meta.file_type().is_symlink()
                    || !meta.file_type().is_socket()
                    || meta.uid() != uid
                {
                    bail!("unsafe existing idle control socket {}", path.display());
                }
                match UnixStream::connect(&path) {
                    Err(ce) if ce.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(&path).with_context(|| {
                            format!("remove stale idle socket {}", path.display())
                        })?;
                        UnixListener::bind(&path)
                            .with_context(|| format!("bind {}", path.display()))?
                    }
                    Ok(_) => bail!("idle control socket already active: {}", path.display()),
                    Err(ce) => return Err(ce).context("probe existing idle control socket"),
                }
            }
            Err(e) => return Err(e).with_context(|| format!("bind {}", path.display())),
        };

        let m = fs::symlink_metadata(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            _dir: dir,
            path,
            identity: (m.dev(), m.ino()),
            uid,
            clients: Vec::new(),
            next_client_id: 1,
        })
    }

    pub fn mark_subscribed(&mut self, client_id: u64, topics: Vec<String>) {
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == client_id) {
            c.subscribed = true;
            c.topics = topics;
        }
    }

    pub fn poll_requests(&mut self) -> Vec<IncomingIdleRpc> {
        for _ in 0..16 {
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            if ipc::peer_uid(&stream).ok() != Some(self.uid)
                || self.clients.len() >= MAX_CLIENTS
                || stream.set_nonblocking(true).is_err()
            {
                continue;
            }
            let id = self.next_client_id;
            self.next_client_id += 1;
            self.clients.push(ClientConn {
                output: Default::default(),
                id,
                stream,
                buf: Vec::new(),
                wire: WireMode::Unknown,
                subscribed: false,
                topics: Vec::new(),
                read_eof: false,
                pending_replies: 0,
            });
        }

        let mut out = Vec::new();
        let mut dead = Vec::new();
        for client in &mut self.clients {
            if client.output.flush(&mut client.stream).is_err()
                || (client.read_eof
                    && client.pending_replies == 0
                    && !client.subscribed
                    && client.output.is_empty())
            {
                dead.push(client.id);
                continue;
            }
            let mut tmp = [0u8; 4096];
            let mut eof = false;
            let mut fatal = false;
            loop {
                match client.stream.read(&mut tmp) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => {
                        if client.buf.len() + n > MAX_LINE_BYTES {
                            fatal = true;
                            break;
                        }
                        client.buf.extend_from_slice(&tmp[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        fatal = true;
                        break;
                    }
                }
            }

            if !fatal && client.wire == WireMode::Unknown && !client.buf.is_empty() {
                client.wire = if fval_rpc::is_record_prefix(client.buf[0]) {
                    WireMode::Fval
                } else {
                    WireMode::JsonRpc
                };
            }

            if fatal {
                dead.push(client.id);
                continue;
            }

            let mut queued_here = 0usize;
            match client.wire {
                WireMode::Fval => loop {
                    match fval_rpc::probe_record_end(&client.buf, MAX_LINE_BYTES) {
                        Ok(Some(end)) => {
                            let raw: Vec<u8> = client.buf.drain(..end).collect();
                            match decode_idle_request(&raw) {
                                Ok(req) => {
                                    if req.id.is_some() {
                                        client.pending_replies += 1;
                                        queued_here += 1;
                                    }
                                    out.push(IncomingIdleRpc {
                                        client_id: client.id,
                                        id: req.id,
                                        method: req.method,
                                        params: req.params,
                                    });
                                }
                                Err(err) => {
                                    if let Ok(bytes) =
                                        fval_rpc::encode_error(None, -32600, &err.to_string())
                                    {
                                        if client.output.send(&mut client.stream, &bytes).is_err() {
                                            fatal = true;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            if let Ok(bytes) =
                                fval_rpc::encode_error(None, -32700, &err.to_string())
                            {
                                if client.output.send(&mut client.stream, &bytes).is_err() {
                                    fatal = true;
                                    break;
                                }
                            }
                            client.buf.clear();
                            client.subscribed = false;
                            client.read_eof = true;
                            let _ = client.stream.shutdown(std::net::Shutdown::Read);
                            break;
                        }
                    }
                },
                WireMode::JsonRpc | WireMode::Unknown => {
                    while let Some(pos) = client.buf.iter().position(|&b| b == b'\n') {
                        let raw_line: Vec<u8> = client.buf.drain(..=pos).collect();
                        let Ok(line_str) = std::str::from_utf8(&raw_line) else {
                            let err_line = json::rpc_error_line(None, -32700, "invalid UTF-8");
                            if client
                                .output
                                .send(&mut client.stream, err_line.as_bytes())
                                .is_err()
                            {
                                fatal = true;
                                break;
                            }
                            continue;
                        };
                        let trimmed = line_str.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let (parsed_id, res) = json::parse_rpc_request(trimmed);
                        match res {
                            Ok(env) => {
                                if env.id.is_some() {
                                    client.pending_replies += 1;
                                    queued_here += 1;
                                }
                                out.push(IncomingIdleRpc {
                                    client_id: client.id,
                                    id: env.id,
                                    method: env.method,
                                    params: env.params,
                                });
                            }
                            Err((code, msg)) => {
                                let err_line = json::rpc_error_line(parsed_id.as_ref(), code, &msg);
                                if client
                                    .output
                                    .send(&mut client.stream, err_line.as_bytes())
                                    .is_err()
                                {
                                    fatal = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if fatal {
                dead.push(client.id);
                continue;
            }
            if eof {
                client.read_eof = true;
                if queued_here == 0
                    && client.pending_replies == 0
                    && !client.subscribed
                    && client.output.is_empty()
                {
                    dead.push(client.id);
                }
            }
        }
        if !dead.is_empty() {
            self.clients.retain(|c| !dead.contains(&c.id));
        }
        out
    }

    pub fn reply_result(&mut self, client_id: u64, id: &JsonValue, result: &JsonValue) {
        let Some(idx) = self.clients.iter().position(|c| c.id == client_id) else {
            return;
        };
        let bytes = match self.clients[idx].wire {
            WireMode::Fval => match fval_rpc::encode_result(id, result) {
                Ok(b) => b,
                Err(_) => return,
            },
            WireMode::JsonRpc | WireMode::Unknown => json::rpc_result_line(id, result).into_bytes(),
        };
        self.write_reply_bytes(idx, &bytes);
    }

    pub fn reply_error(
        &mut self,
        client_id: u64,
        id: Option<&JsonValue>,
        code: i32,
        message: &str,
    ) {
        let Some(idx) = self.clients.iter().position(|c| c.id == client_id) else {
            return;
        };
        let bytes = match self.clients[idx].wire {
            WireMode::Fval => match fval_rpc::encode_error(id, code, message) {
                Ok(b) => b,
                Err(_) => return,
            },
            WireMode::JsonRpc | WireMode::Unknown => {
                json::rpc_error_line(id, code, message).into_bytes()
            }
        };
        self.write_reply_bytes(idx, &bytes);
    }

    fn write_reply_bytes(&mut self, idx: usize, bytes: &[u8]) {
        let c = &mut self.clients[idx];
        let ok = c.output.send(&mut c.stream, bytes).is_ok();
        c.pending_replies = c.pending_replies.saturating_sub(1);
        if !ok || (c.read_eof && c.pending_replies == 0 && !c.subscribed && c.output.is_empty()) {
            self.clients.remove(idx);
        }
    }

    pub fn broadcast_state(&mut self, snapshot: &IdleSnapshot) {
        let method = "idle/state_changed";
        let params = snapshot.to_state_event_json();
        let mut json_line: Option<String> = None;
        let mut fval_bytes: Option<Vec<u8>> = None;
        self.clients.retain_mut(|client| {
            if !client.subscribed {
                return true;
            }
            if !client.topics.is_empty() && !client.topics.iter().any(|f| topic_matches(f, method))
            {
                return true;
            }
            let payload = match client.wire {
                WireMode::Fval => {
                    if fval_bytes.is_none() {
                        let Ok(b) = fval_rpc::encode_message("idle", method, &params) else {
                            return true;
                        };
                        fval_bytes = Some(b);
                    }
                    fval_bytes.as_deref().unwrap()
                }
                WireMode::JsonRpc | WireMode::Unknown => {
                    if json_line.is_none() {
                        json_line = Some(json::rpc_notification_line(method, &params));
                    }
                    json_line.as_deref().unwrap().as_bytes()
                }
            };
            client.output.send(&mut client.stream, payload).is_ok()
        });
    }
}

impl Drop for IdleControlServer {
    fn drop(&mut self) {
        if let Ok(m) = fs::symlink_metadata(&self.path) {
            if (m.dev(), m.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn topic_matches(filter: &str, topic: &str) -> bool {
    if filter == "*" || filter == topic {
        return true;
    }
    if let Some(prefix) = filter.strip_suffix('*') {
        return topic.starts_with(prefix);
    }
    false
}

pub fn decode_idle_request(bytes: &[u8]) -> Result<fval_rpc::FvalRequest> {
    fval_rpc::decode_request_with(
        bytes,
        "idle",
        &["idle", "lock-wayland", "remote.idle", "mcp"],
        idle_method_name_from_id,
        |method, env| fval_rpc::map_tagged_env(env, |tag| idle_field_name_from_tag(method, tag)),
    )
}

fn idle_method_name_from_id(id: u64) -> Option<&'static str> {
    match id {
        1 => Some("report"),
        2 => Some("active"),
        3 => Some("status"),
        4 => Some("keep"),
        5 => Some("wake"),
        6 => Some("dpms"),
        7 => Some("lock"),
        8 => Some("subscribe"),
        9 => Some("set_policy"),
        10 => Some("set_mode"),
        _ => None,
    }
}

fn idle_field_name_from_tag(method: &str, tag: u64) -> Option<&'static str> {
    match (method, tag) {
        ("report", 1) => Some("seat_group"),
        ("report", 2) => Some("seat_id"),
        ("report", 3) => Some("stage"),
        ("report", 4) => Some("idle_secs"),
        ("report", 5) => Some("locked"),
        ("report", 6) => Some("dpms_off"),

        ("active", 1) => Some("seat_group"),
        ("active", 2) => Some("seat_id"),
        ("active", 3) => Some("idle_secs"),
        ("active", 4) => Some("locked"),
        ("active", 5) => Some("dpms_off"),

        ("keep", 1) => Some("seconds"),
        ("keep", 2) => Some("wake"),
        ("keep", 3) => Some("reason"),

        ("dpms", 1) => Some("mode"),
        ("dpms", 2) => Some("off"),

        ("subscribe", 1) => Some("topics"),
        ("set_policy", 1) => Some("show_locked_notifications"),
        ("set_policy", 2) => Some("lock_timeout_secs"),
        ("set_mode", 1) => Some("mode"),

        _ => None,
    }
}

pub enum CoordCmd {
    ReportIdle {
        seq: u64,
        stage: IdleStage,
        idle_secs: u32,
        locked: bool,
        dpms_off: bool,
    },
    ReportActive {
        locked: bool,
        dpms_off: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordReply {
    pub seq: u64,
    pub stage: IdleStage,
    pub decision: IdleDecision,
}

pub struct CoordinatorClient {
    tx: mpsc::SyncSender<CoordCmd>,
    stop: Arc<AtomicBool>,
}

impl CoordinatorClient {
    pub fn spawn(
        socket: PathBuf,
        to: Option<String>,
        encoding: WireEncoding,
        timeout: Duration,
        seat_group: String,
        seat_id: String,
    ) -> (Self, mpsc::Receiver<CoordReply>) {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CoordCmd>(32);
        let (reply_tx, reply_rx) = mpsc::channel::<CoordReply>();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        thread::spawn(move || {
            let mut last_warn: Option<Instant> = None;
            let mut next_active_id: i64 = 1;
            for cmd in cmd_rx {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                match cmd {
                    CoordCmd::ReportIdle {
                        seq,
                        stage,
                        idle_secs,
                        locked,
                        dpms_off,
                    } => {
                        let params = json::obj(vec![
                            ("seat_group", JsonValue::Str(seat_group.clone())),
                            ("seat_id", JsonValue::Str(seat_id.clone())),
                            ("stage", JsonValue::Str(stage.as_str().to_string())),
                            ("idle_secs", JsonValue::Int(i64::from(idle_secs))),
                            ("locked", JsonValue::Bool(locked)),
                            ("dpms_off", JsonValue::Bool(dpms_off)),
                        ]);
                        let decision = match call_coordinator(
                            &socket,
                            to.as_deref(),
                            encoding,
                            timeout,
                            "report",
                            "idle.report",
                            &JsonValue::Int(seq as i64),
                            &params,
                            true,
                        ) {
                            Ok(Some(val)) => parse_idle_decision(&val),
                            Ok(None) => IdleDecision::Proceed,
                            Err(err) => {
                                log_throttled(
                                    &mut last_warn,
                                    &format!(
                                        "idle coordinator report failed (proceeding): {err:#}"
                                    ),
                                );
                                IdleDecision::Proceed
                            }
                        };
                        let _ = reply_tx.send(CoordReply {
                            seq,
                            stage,
                            decision,
                        });
                    }
                    CoordCmd::ReportActive { locked, dpms_off } => {
                        let req_id = next_active_id;
                        next_active_id = next_active_id.wrapping_add(1).max(1);
                        let params = json::obj(vec![
                            ("seat_group", JsonValue::Str(seat_group.clone())),
                            ("seat_id", JsonValue::Str(seat_id.clone())),
                            ("idle_secs", JsonValue::Int(0)),
                            ("locked", JsonValue::Bool(locked)),
                            ("dpms_off", JsonValue::Bool(dpms_off)),
                        ]);
                        if let Err(err) = call_coordinator(
                            &socket,
                            to.as_deref(),
                            encoding,
                            timeout,
                            "active",
                            "idle.active",
                            &JsonValue::Int(req_id),
                            &params,
                            false,
                        ) {
                            log_throttled(
                                &mut last_warn,
                                &format!("idle coordinator active report failed: {err:#}"),
                            );
                        }
                    }
                }
            }
        });
        (Self { tx: cmd_tx, stop }, reply_rx)
    }

    pub fn report_idle(
        &self,
        seq: u64,
        stage: IdleStage,
        idle_secs: u32,
        locked: bool,
        dpms_off: bool,
    ) -> bool {
        self.tx
            .try_send(CoordCmd::ReportIdle {
                seq,
                stage,
                idle_secs,
                locked,
                dpms_off,
            })
            .is_ok()
    }

    pub fn report_active(&self, locked: bool, dpms_off: bool) {
        let _ = self
            .tx
            .try_send(CoordCmd::ReportActive { locked, dpms_off });
    }
}

impl Drop for CoordinatorClient {
    fn drop(&mut self) {
        // Stop independently of queue capacity; dropping tx wakes recv.
        self.stop.store(true, Ordering::Release);
    }
}

fn log_throttled(last_warn: &mut Option<Instant>, msg: &str) {
    let now = Instant::now();
    if last_warn.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30)) {
        *last_warn = Some(now);
        lock_common::log_error!("lock-wayland: {msg}");
    }
}

#[allow(clippy::too_many_arguments)]
fn call_coordinator(
    socket_path: &Path,
    to: Option<&str>,
    encoding: WireEncoding,
    timeout: Duration,
    fval_method: &str,
    json_method: &str,
    id: &JsonValue,
    params: &JsonValue,
    require_reply: bool,
) -> Result<Option<JsonValue>> {
    let mut stream = ipc::connect_path(socket_path)
        .with_context(|| format!("connect idle service socket {}", socket_path.display()))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    match encoding {
        WireEncoding::Fval => {
            let wire = fval_rpc::encode_request("idle", fval_method, Some(id), params, to)?;
            stream.write_all(&wire)?;
            stream.flush()?;
            match read_fval_reply_blocking(&mut stream, !require_reply)? {
                Some(reply) => Ok(Some(fval_rpc::decode_reply(&reply)?)),
                None => Ok(None),
            }
        }
        WireEncoding::JsonRpc => {
            let line = json::rpc_request_line(id, json_method, params);
            stream.write_all(line.as_bytes())?;
            stream.flush()?;
            let reply = read_line_blocking(&mut stream)?;
            if !require_reply && reply.trim().is_empty() {
                return Ok(None);
            }
            Ok(Some(extract_rpc_result(&reply)?))
        }
    }
}

pub(crate) fn read_fval_reply_blocking(
    stream: &mut UnixStream,
    allow_empty_eof: bool,
) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::with_capacity(256);
    let mut tmp = [0u8; 512];
    loop {
        if let Some(end) = fval_rpc::probe_record_end(&buf, MAX_LINE_BYTES)? {
            buf.truncate(end);
            return Ok(Some(buf));
        }
        match stream.read(&mut tmp) {
            Ok(0) => {
                if allow_empty_eof && buf.is_empty() {
                    return Ok(None);
                }
                bail!("service closed before fval reply completed");
            }
            Ok(n) => {
                ensure!(
                    buf.len() + n <= MAX_LINE_BYTES,
                    "fval reply exceeds {MAX_LINE_BYTES} bytes"
                );
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lw-idle-rpc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_idle_decision_variants_and_sanitizes() {
        assert_eq!(
            parse_idle_decision(&JsonValue::parse(r#"{"action":"proceed"}"#).unwrap()),
            IdleDecision::Proceed
        );
        assert_eq!(
            parse_idle_decision(&JsonValue::parse(r#"{"keep":false}"#).unwrap()),
            IdleDecision::Proceed
        );
        assert_eq!(
            parse_idle_decision(&JsonValue::parse(r#"{}"#).unwrap()),
            IdleDecision::Proceed
        );

        assert_eq!(
            parse_idle_decision(
                &JsonValue::parse(r#"{"action":"KEEP","seconds":120,"reason":" active\tseat2 "}"#)
                    .unwrap()
            ),
            IdleDecision::Keep {
                seconds: 120,
                reason: Some("active seat2".into()),
            }
        );
        assert_eq!(
            parse_idle_decision(&JsonValue::parse(r#"{"keep":true,"ttl_secs":99999}"#).unwrap()),
            IdleDecision::Keep {
                seconds: MAX_KEEP_SECS,
                reason: None,
            }
        );
        assert_eq!(
            parse_idle_decision(&JsonValue::parse(r#"{"2":true,"3":0,"4":"ok"}"#).unwrap()),
            IdleDecision::Keep {
                seconds: 1,
                reason: Some("ok".into()),
            }
        );
    }

    #[test]
    fn server_handles_json_rpc_fval_rpc_and_subscribe_broadcast() {
        let dir = temp_dir("server");
        let sock_path = dir.join("idle.sock");
        let mut server = IdleControlServer::bind(Some(&sock_path)).unwrap();

        let snap = IdleSnapshot {
            seat_group: "desk".into(),
            seat_id: "host1".into(),
            locked: false,
            locking: false,
            dpms_off: true,
            dpms_supported: true,
            outputs: 2,
            seats: 1,
            idle: true,
            keep_remaining_secs: 15,
            keep_reason: Some("peer".into()),
            lock_timeout_secs: 300,
            dpms_timeout_secs: 600,
            locked_dpms_timeout_secs: 60,
            service_configured: true,
            show_locked_notifications: false,
            away: false,
        };

        std::thread::scope(|s| {
            let json_client = s.spawn(|| {
                let mut stream = ipc::connect(&sock_path, unsafe { libc::geteuid() }).unwrap();
                let req = json::rpc_request_line(
                    &JsonValue::Int(1),
                    "idle.subscribe",
                    &json::obj(vec![(
                        "topics",
                        JsonValue::Array(vec![JsonValue::Str("idle/*".into())]),
                    )]),
                );
                stream.write_all(req.as_bytes()).unwrap();
                let ack = read_line_blocking(&mut stream).unwrap();
                let ack_res = extract_rpc_result(&ack).unwrap();
                assert_eq!(
                    ack_res.get("subscribed").and_then(JsonValue::as_bool),
                    Some(true)
                );
                let pushed = read_line_blocking(&mut stream).unwrap();
                JsonValue::parse(pushed.trim()).unwrap()
            });

            let fval_client = s.spawn(|| {
                let mut stream = ipc::connect(&sock_path, unsafe { libc::geteuid() }).unwrap();
                let mut enc = fval::wire::Encoder::to_vec();
                enc.begin_tagged().unwrap();
                enc.u64(1).unwrap();
                enc.bytes(b"idle").unwrap();
                enc.u64(2).unwrap();
                enc.u64(4).unwrap(); // method_id 4 = keep
                enc.u64(3).unwrap();
                enc.u64(9).unwrap();
                enc.u64(5).unwrap();
                enc.begin_tagged().unwrap();
                enc.u64(1).unwrap();
                enc.u64(45).unwrap();
                enc.u64(2).unwrap();
                enc.bool(true).unwrap();
                enc.u64(3).unwrap();
                enc.bytes(b"fval-keep").unwrap();
                enc.eom().unwrap();
                stream.write_all(&enc.finish_vec()).unwrap();
                let reply = read_fval_reply_blocking(&mut stream, false)
                    .unwrap()
                    .unwrap();
                fval_rpc::decode_reply(&reply).unwrap()
            });

            let mut handled_sub = false;
            let mut handled_keep = false;
            for _ in 0..100 {
                for rpc in server.poll_requests() {
                    if rpc.method == "idle.subscribe" {
                        let topics = rpc
                            .params
                            .get("topics")
                            .and_then(JsonValue::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(JsonValue::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        server.mark_subscribed(rpc.client_id, topics);
                        server.reply_result(
                            rpc.client_id,
                            &rpc.id.unwrap(),
                            &json::obj(vec![("subscribed", JsonValue::Bool(true))]),
                        );
                        handled_sub = true;
                    } else if rpc.method == "keep" {
                        assert_eq!(
                            rpc.params.get("seconds").and_then(JsonValue::as_u32),
                            Some(45)
                        );
                        assert_eq!(
                            rpc.params.get("wake").and_then(JsonValue::as_bool),
                            Some(true)
                        );
                        assert_eq!(
                            rpc.params.get("reason").and_then(JsonValue::as_str),
                            Some("fval-keep")
                        );
                        server.reply_result(
                            rpc.client_id,
                            &rpc.id.unwrap(),
                            &json::obj(vec![
                                ("ok", JsonValue::Bool(true)),
                                ("keep_remaining_secs", JsonValue::Int(45)),
                            ]),
                        );
                        handled_keep = true;
                    }
                }
                if handled_sub && handled_keep {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(handled_sub && handled_keep);

            server.broadcast_state(&snap);

            let pushed = json_client.join().unwrap();
            assert_eq!(
                pushed.get("method").and_then(JsonValue::as_str),
                Some("idle/state_changed")
            );
            assert_eq!(
                pushed
                    .get("params")
                    .and_then(|p| p.get("keep_reason"))
                    .and_then(JsonValue::as_str),
                Some("peer")
            );
            let fval_res = fval_client.join().unwrap();
            assert_eq!(fval_res.get("ok").and_then(JsonValue::as_bool), Some(true));
        });

        drop(server);
        assert!(!sock_path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn full_coordinator_queue_does_not_delay_shutdown() {
        let dir = temp_dir("shutdown");
        let path = dir.join("coord.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (client, replies) = CoordinatorClient::spawn(
            path,
            None,
            WireEncoding::JsonRpc,
            Duration::from_secs(5),
            "desk".into(),
            "seat".into(),
        );
        client.report_active(false, false);
        let (mut stalled, _) = listener.accept().unwrap();
        read_line_blocking(&mut stalled).unwrap();
        for seq in 1..=32 {
            assert!(client.report_idle(seq, IdleStage::Lock, 1, false, false));
        }
        assert!(!client.report_idle(33, IdleStage::Lock, 1, false, false));
        let now = Instant::now();
        drop(client);
        assert!(now.elapsed() < Duration::from_secs(1));
        drop(stalled);
        assert!(matches!(
            replies.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn coordinator_client_handles_fval_json_timeout_missing_and_active() {
        let dir = temp_dir("coord");

        // (a) Missing socket -> fail-safe Proceed
        let missing = dir.join("missing.sock");
        let (client, replies) = CoordinatorClient::spawn(
            missing,
            None,
            WireEncoding::Fval,
            Duration::from_millis(150),
            "desk".into(),
            "host1".into(),
        );
        assert!(client.report_idle(1, IdleStage::Lock, 300, false, false));
        let r = replies.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(r.decision, IdleDecision::Proceed);
        drop(client);

        // (b) fval::wire mock server returning Keep
        let fval_sock = dir.join("fval.sock");
        let fval_listener = UnixListener::bind(&fval_sock).unwrap();
        let fval_server = thread::spawn(move || {
            let (mut s, _) = fval_listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 512];
            loop {
                if let Some(end) = fval_rpc::probe_record_end(&buf, 4096).unwrap() {
                    buf.truncate(end);
                    break;
                }
                let n = s.read(&mut tmp).unwrap();
                buf.extend_from_slice(&tmp[..n]);
            }
            let req = decode_idle_request(&buf).unwrap();
            assert_eq!(req.method, "report");
            assert_eq!(
                req.params.get("stage").and_then(JsonValue::as_str),
                Some("dpms_off")
            );
            let reply = fval_rpc::encode_result(
                &req.id.unwrap(),
                &json::obj(vec![
                    ("action", JsonValue::Str("keep".into())),
                    ("seconds", JsonValue::Int(42)),
                    ("reason", JsonValue::Str("other seat".into())),
                ]),
            )
            .unwrap();
            s.write_all(&reply).unwrap();
        });
        let (fval_client, fval_replies) = CoordinatorClient::spawn(
            fval_sock,
            Some("coord@hub".into()),
            WireEncoding::Fval,
            Duration::from_millis(500),
            "desk".into(),
            "host1".into(),
        );
        assert!(fval_client.report_idle(7, IdleStage::DpmsOff, 600, false, false));
        let fval_rep = fval_replies.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fval_rep.seq, 7);
        assert_eq!(
            fval_rep.decision,
            IdleDecision::Keep {
                seconds: 42,
                reason: Some("other seat".into()),
            }
        );
        fval_server.join().unwrap();
        drop(fval_client);

        // (c) JSON-RPC server: Keep, Proceed, Active, and stall timeout
        let json_sock = dir.join("json.sock");
        let json_listener = UnixListener::bind(&json_sock).unwrap();
        let json_server = thread::spawn(move || {
            // 1. Report -> Keep
            let (mut s1, _) = json_listener.accept().unwrap();
            let l1 = read_line_blocking(&mut s1).unwrap();
            let env1 = json::parse_rpc_request(l1.trim()).1.unwrap();
            assert_eq!(env1.method, "idle.report");
            s1.write_all(
                json::rpc_result_line(
                    &env1.id.unwrap(),
                    &json::obj(vec![
                        ("keep", JsonValue::Bool(true)),
                        ("seconds", JsonValue::Int(10)),
                    ]),
                )
                .as_bytes(),
            )
            .unwrap();

            // 2. Report -> Proceed
            let (mut s2, _) = json_listener.accept().unwrap();
            let l2 = read_line_blocking(&mut s2).unwrap();
            let env2 = json::parse_rpc_request(l2.trim()).1.unwrap();
            s2.write_all(
                json::rpc_result_line(
                    &env2.id.unwrap(),
                    &json::obj(vec![("action", JsonValue::Str("proceed".into()))]),
                )
                .as_bytes(),
            )
            .unwrap();

            // 3. Active
            let (mut s3, _) = json_listener.accept().unwrap();
            let l3 = read_line_blocking(&mut s3).unwrap();
            let env3 = json::parse_rpc_request(l3.trim()).1.unwrap();
            assert_eq!(env3.method, "idle.active");
            s3.write_all(
                json::rpc_result_line(
                    &env3.id.unwrap(),
                    &json::obj(vec![("ok", JsonValue::Bool(true))]),
                )
                .as_bytes(),
            )
            .unwrap();

            // 4. Stall exceeding timeout -> fail-safe Proceed
            let (_s4, _) = json_listener.accept().unwrap();
            thread::sleep(Duration::from_millis(350));
        });

        let (json_client, json_replies) = CoordinatorClient::spawn(
            json_sock,
            None,
            WireEncoding::JsonRpc,
            Duration::from_millis(120),
            "desk".into(),
            "host1".into(),
        );
        assert!(json_client.report_idle(1, IdleStage::Lock, 300, false, false));
        assert_eq!(
            json_replies
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .decision,
            IdleDecision::Keep {
                seconds: 10,
                reason: None
            }
        );
        assert!(json_client.report_idle(2, IdleStage::Lock, 300, false, false));
        assert_eq!(
            json_replies
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .decision,
            IdleDecision::Proceed
        );
        json_client.report_active(false, false);
        assert!(json_client.report_idle(3, IdleStage::DpmsOff, 600, true, false));
        assert_eq!(
            json_replies
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .decision,
            IdleDecision::Proceed
        );
        json_server.join().unwrap();
        drop(json_client);

        fs::remove_dir_all(&dir).unwrap();
    }
}
