//! Same-UID Unix JSON-RPC 2.0 / MCP JSONL AND Part 1 `fval::wire` (`fval2`)
//! control, subscription, and SSH/mesh bridge protocol (`notify.sock`),
//! matching `proto/notify.proto`.

use crate::{
    fval_wire,
    json::{self, JsonValue},
    IncomingNotification,
};
use anyhow::{bail, ensure, Context, Result};
use lock_common::{ipc, local, runtime};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};

pub const SOCKET_NAME: &str = "notify.sock";
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_CLIENTS: usize = 32;
const FORWARD_QUEUE_CAPACITY: usize = 64;
const FORWARD_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ForwardEncoding {
    #[default]
    Fval,
    JsonRpc,
}

impl ForwardEncoding {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fval" | "fval2" | "cbor" | "tagged-cbor" => Ok(Self::Fval),
            "json" | "jsonl" | "json-rpc" | "jsonrpc" => Ok(Self::JsonRpc),
            other => bail!("unknown forward_encoding: {other} (expected fval or json-rpc)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireMode {
    Unknown,
    JsonRpc,
    Fval,
}

/// Parsed JSON-RPC 2.0 or `fval::wire` request/notification received on `notify.sock`.
#[derive(Clone, Debug, PartialEq)]
pub struct IncomingRpc {
    pub client_id: u64,
    pub id: Option<JsonValue>,
    pub method: String,
    pub params: JsonValue,
}

/// Returns the canonical control socket path inside `$XDG_RUNTIME_DIR/seat-local/`.
pub fn default_socket_path() -> Result<PathBuf> {
    Ok(runtime::path()?.join(local::DIR_NAME).join(SOCKET_NAME))
}

struct ClientConn {
    id: u64,
    stream: UnixStream,
    buf: Vec<u8>,
    wire: WireMode,
    subscribed: bool,
    locked_display: bool,
    topics: Vec<String>,
    read_eof: bool,
    pending_replies: usize,
}

/// Nonblocking same-UID Unix dual JSON-RPC 2.0 / `fval::wire` server for `notify.sock`.
pub struct ControlServer {
    listener: UnixListener,
    _dir: Option<File>,
    path: PathBuf,
    identity: (u64, u64),
    uid: u32,
    clients: Vec<ClientConn>,
    next_client_id: u64,
}

impl ControlServer {
    /// Binds `$XDG_RUNTIME_DIR/seat-local/notify.sock` safely without overwriting.
    pub fn bind() -> Result<Self> {
        let dir = local::directory(true)?;
        let path = PathBuf::from(format!("/proc/self/fd/{}/{SOCKET_NAME}", dir.as_raw_fd()));
        Self::bind_inner(Some(dir), path)
    }

    /// Binds at an explicit socket path (primarily for isolated tests).
    pub fn bind_at(path: PathBuf) -> Result<Self> {
        Self::bind_inner(None, path)
    }

    fn bind_inner(dir: Option<File>, path: PathBuf) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let listener =
            UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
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

    pub fn listener_fd(&self) -> libc::c_int {
        self.listener.as_raw_fd()
    }

    pub fn locked_subscriber_count(&self) -> usize {
        self.clients
            .iter()
            .filter(|c| c.subscribed && c.locked_display)
            .count()
    }

    /// Marks an accepted client as subscribed to live push events.
    pub fn mark_subscribed(&mut self, client_id: u64, locked_display: bool, topics: Vec<String>) {
        if let Some(c) = self.clients.iter_mut().find(|c| c.id == client_id) {
            c.subscribed = true;
            c.locked_display = locked_display;
            c.topics = topics;
        }
    }

    /// Accepts pending same-UID connections and reads any complete JSON-RPC lines
    /// or `fval::wire` `TaggedRecord` frames.
    pub fn poll_requests(&mut self) -> Vec<IncomingRpc> {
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
                id,
                stream,
                buf: Vec::new(),
                wire: WireMode::Unknown,
                subscribed: false,
                locked_display: false,
                topics: Vec::new(),
                read_eof: false,
                pending_replies: 0,
            });
        }

        let mut out = Vec::new();
        let mut dead = Vec::new();
        for client in &mut self.clients {
            if client.read_eof && client.pending_replies == 0 && !client.subscribed {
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
                client.wire = if fval_wire::is_record_prefix(client.buf[0]) {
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
                    match fval_wire::probe_record_end(&client.buf, MAX_LINE_BYTES) {
                        Ok(Some(end)) => {
                            let raw: Vec<u8> = client.buf.drain(..end).collect();
                            match fval_wire::decode_request(&raw) {
                                Ok(req) => {
                                    if req.id.is_some() {
                                        client.pending_replies += 1;
                                        queued_here += 1;
                                    }
                                    out.push(IncomingRpc {
                                        client_id: client.id,
                                        id: req.id,
                                        method: req.method,
                                        params: req.params,
                                    });
                                }
                                Err(err) => {
                                    if let Ok(bytes) =
                                        fval_wire::encode_error(None, -32600, &err.to_string())
                                    {
                                        let _ = client.stream.write_all(&bytes);
                                    }
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            if let Ok(bytes) =
                                fval_wire::encode_error(None, -32700, &err.to_string())
                            {
                                let _ = client.stream.write_all(&bytes);
                            }
                            fatal = true;
                            break;
                        }
                    }
                },
                WireMode::JsonRpc | WireMode::Unknown => {
                    while let Some(pos) = client.buf.iter().position(|&b| b == b'\n') {
                        let raw_line: Vec<u8> = client.buf.drain(..=pos).collect();
                        let Ok(line_str) = std::str::from_utf8(&raw_line) else {
                            let err_line = json::rpc_error_line(None, -32700, "invalid UTF-8");
                            let _ = client.stream.write_all(err_line.as_bytes());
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
                                out.push(IncomingRpc {
                                    client_id: client.id,
                                    id: env.id,
                                    method: env.method,
                                    params: env.params,
                                });
                            }
                            Err((code, msg)) => {
                                let err_line =
                                    json::rpc_error_line(parsed_id.as_ref(), code, &msg);
                                let _ = client.stream.write_all(err_line.as_bytes());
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
                if queued_here == 0 && client.pending_replies == 0 && !client.subscribed {
                    dead.push(client.id);
                }
            }
        }
        if !dead.is_empty() {
            self.clients.retain(|c| !dead.contains(&c.id));
        }
        out
    }

    /// Sends a JSON-RPC 2.0 or `fval::wire` result frame to `client_id`.
    pub fn reply_result(&mut self, client_id: u64, id: &JsonValue, result: &JsonValue) {
        let Some(idx) = self.clients.iter().position(|c| c.id == client_id) else {
            return;
        };
        let bytes = match self.clients[idx].wire {
            WireMode::Fval => match fval_wire::encode_result(id, result) {
                Ok(b) => b,
                Err(_) => return,
            },
            WireMode::JsonRpc | WireMode::Unknown => json::rpc_result_line(id, result).into_bytes(),
        };
        self.write_reply_bytes(idx, &bytes);
    }

    /// Sends a JSON-RPC 2.0 or `fval::wire` error frame to `client_id`.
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
            WireMode::Fval => match fval_wire::encode_error(id, code, message) {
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
        let ok = self.clients[idx].stream.write_all(bytes).is_ok();
        let c = &mut self.clients[idx];
        c.pending_replies = c.pending_replies.saturating_sub(1);
        if !ok || (c.read_eof && c.pending_replies == 0 && !c.subscribed) {
            self.clients.remove(idx);
        }
    }

    /// Broadcasts a push notification (`notifications/received` or
    /// `notifications/inbox_updated`) to matching subscribed clients in their
    /// negotiated wire encoding.
    pub fn broadcast_notification(
        &mut self,
        method: &str,
        topic: Option<&str>,
        params: &JsonValue,
    ) {
        let mut json_line: Option<String> = None;
        let mut fval_bytes: Option<Vec<u8>> = None;
        self.clients.retain_mut(|client| {
            if !client.subscribed {
                return true;
            }
            if let Some(t) = topic {
                if !client.topics.is_empty() && !client.topics.iter().any(|f| topic_matches(f, t)) {
                    return true;
                }
            }
            let payload = match client.wire {
                WireMode::Fval => {
                    if fval_bytes.is_none() {
                        let Ok(b) = fval_wire::encode_message("notify", method, params) else {
                            return true;
                        };
                        fval_bytes = Some(b);
                    }
                    fval_bytes.as_deref().unwrap()
                }
                WireMode::JsonRpc | WireMode::Unknown => {
                    if json_line.is_none() {
                        json_line = Some(json::rpc_notification_line(method, params));
                    }
                    json_line.as_deref().unwrap().as_bytes()
                }
            };
            match client.stream.write_all(payload) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
                Err(_) => false,
            }
        });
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

impl Drop for ControlServer {
    fn drop(&mut self) {
        if let Ok(m) = fs::symlink_metadata(&self.path) {
            if (m.dev(), m.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Calls a JSON-RPC 2.0 method on `notify.sock` (or `explicit_path`), returning `result`.
pub fn call(
    explicit_path: Option<&Path>,
    method: &str,
    params: &JsonValue,
) -> Result<JsonValue> {
    let path = match explicit_path {
        Some(p) => p.to_path_buf(),
        None => default_socket_path()?,
    };
    let mut stream = ipc::connect(&path, unsafe { libc::geteuid() })
        .with_context(|| format!("connect control socket {}", path.display()))?;
    let line = json::rpc_request_line(&JsonValue::Int(1), method, params);
    stream.write_all(line.as_bytes())?;
    let reply_line = read_line_blocking(&mut stream)?;
    extract_rpc_result(&reply_line)
}

/// Sends a notification via `notify.send`, returning the assigned notification ID.
pub fn send_notification(
    explicit_path: Option<&Path>,
    notif: &IncomingNotification,
    host_override: Option<&str>,
) -> Result<u32> {
    let params = json::incoming_to_params(notif, host_override, None);
    let result = call(explicit_path, "notify.send", &params)?;
    result
        .get("id")
        .and_then(JsonValue::as_u32)
        .context("missing id in notify.send response")
}

/// Forwards a `notify.send` RPC over a Unix domain socket (`ssh-mesh` gateway or peer daemon)
/// using either Part 1 `fval::wire` (`TaggedRecord`) or JSON-RPC 2.0 JSONL.
pub fn forward_send(
    socket_path: &Path,
    params: &JsonValue,
    to: Option<&str>,
    encoding: ForwardEncoding,
) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("connect forward socket {}", socket_path.display()))?;
    stream.set_read_timeout(Some(FORWARD_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_IO_TIMEOUT))?;

    match encoding {
        ForwardEncoding::Fval => {
            let wire = fval_wire::encode_request(
                "notify",
                "send",
                Some(&JsonValue::Int(1)),
                params,
                to,
            )?;
            stream.write_all(&wire)?;
            stream.flush()?;
            let reply = read_fval_reply_blocking(&mut stream)?;
            let _ = fval_wire::decode_reply(&reply)?;
        }
        ForwardEncoding::JsonRpc => {
            let line = json::rpc_request_line(&JsonValue::Int(1), "notify.send", params);
            stream.write_all(line.as_bytes())?;
            stream.flush()?;
            let reply = read_line_blocking(&mut stream)?;
            let _ = extract_rpc_result(&reply)?;
        }
    }
    Ok(())
}

fn read_fval_reply_blocking(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    let mut tmp = [0u8; 512];
    loop {
        if let Some(end) = fval_wire::probe_record_end(&buf, MAX_LINE_BYTES)? {
            buf.truncate(end);
            return Ok(buf);
        }
        match stream.read(&mut tmp) {
            Ok(0) => bail!("forward socket closed before fval reply completed"),
            Ok(n) => {
                ensure!(
                    buf.len() + n <= MAX_LINE_BYTES,
                    "fval forward reply exceeds {MAX_LINE_BYTES} bytes"
                );
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

pub struct ForwardJob {
    pub socket: PathBuf,
    pub params: JsonValue,
    pub to: Option<String>,
    pub encoding: ForwardEncoding,
}

enum WorkerMsg {
    Send(ForwardJob),
    Shutdown,
}

/// Bounded asynchronous worker that forwards matching notifications over UDS to `ssh-mesh`.
pub struct ForwardWorker {
    tx: mpsc::SyncSender<WorkerMsg>,
    join: Option<JoinHandle<()>>,
}

impl ForwardWorker {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::sync_channel::<WorkerMsg>(FORWARD_QUEUE_CAPACITY);
        let join = thread::spawn(move || {
            for msg in rx {
                match msg {
                    WorkerMsg::Shutdown => return,
                    WorkerMsg::Send(job) => {
                        if let Err(err) =
                            forward_send(&job.socket, &job.params, job.to.as_deref(), job.encoding)
                        {
                            eprintln!(
                                "remote-notify: forward to {} failed: {err:#}",
                                job.socket.display()
                            );
                        }
                    }
                }
            }
        });
        Self {
            tx,
            join: Some(join),
        }
    }

    pub fn enqueue(&self, job: ForwardJob) {
        if let Err(mpsc::TrySendError::Full(_)) = self.tx.try_send(WorkerMsg::Send(job)) {
            eprintln!("remote-notify: outbound forward queue full; dropping event");
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.try_send(WorkerMsg::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ForwardWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Opens a nonblocking JSON-RPC 2.0 subscription stream via `notify.subscribe`.
pub fn subscribe(explicit_path: Option<&Path>, locked_display: bool) -> Result<UnixStream> {
    subscribe_topics(explicit_path, locked_display, &[])
}

/// Opens a nonblocking JSON-RPC 2.0 subscription stream filtered by optional `topics`.
pub fn subscribe_topics(
    explicit_path: Option<&Path>,
    locked_display: bool,
    topics: &[String],
) -> Result<UnixStream> {
    let path = match explicit_path {
        Some(p) => p.to_path_buf(),
        None => default_socket_path()?,
    };
    let mut stream = ipc::connect(&path, unsafe { libc::geteuid() })?;
    let mut fields = vec![("locked_display", JsonValue::Bool(locked_display))];
    if !topics.is_empty() {
        fields.push((
            "topics",
            JsonValue::Array(topics.iter().map(|t| JsonValue::Str(t.clone())).collect()),
        ));
    }
    let params = json::obj(fields);
    let req = json::rpc_request_line(&JsonValue::Int(1), "notify.subscribe", &params);
    stream.write_all(req.as_bytes())?;
    let ack = read_line_blocking(&mut stream)?;
    let _ = extract_rpc_result(&ack)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

fn read_line_blocking(stream: &mut UnixStream) -> Result<String> {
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

fn extract_rpc_result(line: &str) -> Result<JsonValue> {
    let trimmed = line.trim();
    anyhow::ensure!(!trimmed.is_empty(), "empty JSON-RPC reply");
    let val = JsonValue::parse(trimmed).context("invalid JSON-RPC reply")?;
    if let Some(err) = val.get("error") {
        let code = err.get("code").and_then(JsonValue::as_i64).unwrap_or(-32000);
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

/// Bidirectional stdio-to-`notify.sock` relay for `ssh -T host remote-notify bridge`.
pub fn bridge_stdio(explicit_path: Option<&Path>) -> Result<()> {
    let path = match explicit_path {
        Some(p) => p.to_path_buf(),
        None => default_socket_path()?,
    };
    let mut sock = ipc::connect(&path, unsafe { libc::geteuid() })
        .with_context(|| format!("connect control socket {}", path.display()))?;
    sock.set_nonblocking(true)?;
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut stdin_open = true;
    let mut buf = [0u8; 8192];

    loop {
        let mut fds = [
            libc::pollfd {
                fd: sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin.as_raw_fd(),
                events: if stdin_open { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let nfds = if stdin_open { 2 } else { 1 };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, 1000) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => return Ok(()),
                    Ok(n) => {
                        stdout.write_all(&buf[..n])?;
                        stdout.flush()?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return Ok(()),
                }
            }
        }
        if stdin_open && fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let n = unsafe { libc::read(stdin.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                stdin_open = false;
                let _ = sock.shutdown(std::net::Shutdown::Write);
            } else if n > 0 {
                let mut offset = 0usize;
                let slice = &buf[..n as usize];
                while offset < slice.len() {
                    match sock.write(&slice[offset..]) {
                        Ok(w) => offset += w,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
            } else {
                let err = io::Error::last_os_error();
                if !matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    return Err(err.into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_rpc_server_handles_send_status_errors_and_subscribe() {
        let dir = std::env::temp_dir().join(format!("rn-ctrl-rpc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("notify.sock");

        let mut server = ControlServer::bind_at(sock_path.clone()).unwrap();
        assert_eq!(server.locked_subscriber_count(), 0);

        std::thread::scope(|s| {
            // Invalid JSON & non-2.0 requests return standard JSON-RPC errors.
            let bad_client = s.spawn(|| {
                let mut stream = ipc::connect(&sock_path, unsafe { libc::geteuid() }).unwrap();
                stream.write_all(b"not-json\n{\"jsonrpc\":\"1.0\",\"id\":9,\"method\":\"x\"}\n").unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
                let mut resp = String::new();
                stream.read_to_string(&mut resp).unwrap();
                resp
            });
            for _ in 0..50 {
                let _ = server.poll_requests();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let bad_resp = bad_client.join().unwrap();
            assert!(bad_resp.contains("-32700"));
            assert!(bad_resp.contains("-32600"));

            // Subscribed locked client receives JSON-RPC notifications.
            let sub_thread = s.spawn(|| {
                let mut stream = subscribe(Some(&sock_path), true).unwrap();
                let mut buf = [0u8; 512];
                for _ in 0..50 {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => return String::from_utf8_lossy(&buf[..n]).to_string(),
                        Ok(_) => break,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(e) => panic!("sub read failed: {e}"),
                    }
                }
                panic!("did not receive JSON-RPC notification");
            });
            for _ in 0..50 {
                for rpc in server.poll_requests() {
                    if rpc.method == "notify.subscribe" {
                        server.mark_subscribed(rpc.client_id, true, Vec::new());
                        server.reply_result(
                            rpc.client_id,
                            &rpc.id.unwrap(),
                            &json::obj(vec![("subscribed", JsonValue::Bool(true))]),
                        );
                    }
                }
                if server.locked_subscriber_count() == 1 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(server.locked_subscriber_count(), 1);
            server.broadcast_notification(
                "notifications/inbox_updated",
                None,
                &json::inbox_update_value(3, 4),
            );
            let pushed = sub_thread.join().unwrap();
            let pushed_val = JsonValue::parse(pushed.trim()).unwrap();
            assert_eq!(
                pushed_val.get("method").and_then(JsonValue::as_str),
                Some("notifications/inbox_updated")
            );
            assert_eq!(
                pushed_val
                    .get("params")
                    .and_then(|p| p.get("unread"))
                    .and_then(JsonValue::as_u32),
                Some(3)
            );

            // Half-closed notify.send over bridge-style Shutdown::Write still gets its result.
            let half_closed = s.spawn(|| {
                let mut stream = ipc::connect(&sock_path, unsafe { libc::geteuid() }).unwrap();
                stream
                    .write_all(
                        b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"notify.send\",\"params\":{\"app\":\"esp\",\"summary\":\"Hi\"}}\n",
                    )
                    .unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
                let mut resp = String::new();
                stream.read_to_string(&mut resp).unwrap();
                resp
            });
            for _ in 0..50 {
                for rpc in server.poll_requests() {
                    if rpc.method == "notify.send" {
                        let n = json::incoming_from_params(&rpc.params).unwrap();
                        assert_eq!(n.app_name, "esp");
                        assert_eq!(n.summary, "Hi");
                        server.reply_result(
                            rpc.client_id,
                            &rpc.id.unwrap(),
                            &json::obj(vec![("id", JsonValue::Int(7))]),
                        );
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let hc_resp = JsonValue::parse(half_closed.join().unwrap().trim()).unwrap();
            assert_eq!(hc_resp.get("id").and_then(JsonValue::as_i64), Some(42));
            assert_eq!(
                hc_resp
                    .get("result")
                    .and_then(|r| r.get("id"))
                    .and_then(JsonValue::as_i64),
                Some(7)
            );

            // Native fval::wire client: subscribe + send + reply + push notification.
            let fval_sub = s.spawn(|| {
                let mut stream = ipc::connect(&sock_path, unsafe { libc::geteuid() }).unwrap();
                let sub_req = fval_wire::encode_request(
                    "notify",
                    "subscribe",
                    Some(&JsonValue::Int(1)),
                    &json::obj(vec![("locked_display", JsonValue::Bool(false))]),
                    None,
                )
                .unwrap();
                stream.write_all(&sub_req).unwrap();
                let ack = read_fval_reply_blocking(&mut stream).unwrap();
                let ack_val = fval_wire::decode_reply(&ack).unwrap();
                assert_eq!(ack_val.get("subscribed").and_then(JsonValue::as_bool), Some(true));

                // Read pushed fval::wire message.
                let mut buf = Vec::new();
                let mut tmp = [0u8; 512];
                loop {
                    if let Some(end) = fval_wire::probe_record_end(&buf, 4096).unwrap() {
                        buf.truncate(end);
                        return fval_wire::decode_request(&buf).unwrap();
                    }
                    let n = stream.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    buf.extend_from_slice(&tmp[..n]);
                }
            });

            for _ in 0..50 {
                let mut subscribed_fval = false;
                for rpc in server.poll_requests() {
                    if rpc.method == "subscribe" {
                        server.mark_subscribed(rpc.client_id, false, vec!["esp32/*".into()]);
                        server.reply_result(
                            rpc.client_id,
                            &rpc.id.unwrap(),
                            &json::obj(vec![("subscribed", JsonValue::Bool(true))]),
                        );
                        subscribed_fval = true;
                    }
                }
                if subscribed_fval {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            server.broadcast_notification(
                "notifications/received",
                Some("esp32/temp"),
                &json::obj(vec![("title", JsonValue::Str("Overheat".into()))]),
            );
            let pushed_fval = fval_sub.join().unwrap();
            assert_eq!(pushed_fval.method, "notifications/received");
            assert_eq!(
                pushed_fval.params.get("title").and_then(JsonValue::as_str),
                Some("Overheat")
            );
        });

        drop(server);
        assert!(!sock_path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
