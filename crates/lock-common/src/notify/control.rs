//! Same-UID notification service. Only numeric FVal frames cross the socket.
use super::{
    wire::{self, Message, Reply, Status, MAX_FRAME},
    IncomingNotification,
};
use crate::{fval_rpc, ipc, local, runtime};
use anyhow::{bail, ensure, Context, Result};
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
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

pub const SOCKET_NAME: &str = "notify.sock";

const MAX_CLIENTS: usize = 32;
const FORWARD_QUEUE_CAPACITY: usize = 64;
const FORWARD_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Returns the canonical control socket path inside `$XDG_RUNTIME_DIR/seat-local/`.
pub fn default_socket_path() -> Result<PathBuf> {
    Ok(runtime::path()?.join(local::DIR_NAME).join(SOCKET_NAME))
}

struct ClientConn {
    output: ipc::PendingWrites,
    id: u64,
    stream: UnixStream,
    buf: Vec<u8>,
    subscribed: bool,
    locked_display: bool,
    topics: Vec<String>,
    read_eof: bool,
    pending_replies: usize,
}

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
    /// Binds the runtime socket, recovering an orphan left by a stopped daemon.
    pub fn bind() -> Result<Self> {
        Self::bind_in(local::directory(true)?)
    }

    fn bind_in(dir: File) -> Result<Self> {
        let (listener, path) = local::bind_control(&dir, SOCKET_NAME)?;
        Self::bind_inner(Some(dir), path, listener)
    }

    /// Binds at an explicit socket path (primarily for isolated tests).
    pub fn bind_at(path: PathBuf) -> Result<Self> {
        let listener = UnixListener::bind(&path)?;
        Self::bind_inner(None, path, listener)
    }

    fn bind_inner(dir: Option<File>, path: PathBuf, listener: UnixListener) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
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

    pub fn poll_requests(&mut self) -> Vec<(u64, Message)> {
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

                subscribed: false,
                locked_display: false,
                topics: Vec::new(),
                read_eof: false,
                pending_replies: 0,
            });
        }

        let mut out = Vec::new();
        self.clients
            .retain_mut(|client| client.receive(&mut out).is_ok());
        out
    }
    pub fn reply(&mut self, client: u64, id: u64, value: Reply) {
        let Ok(frame) = wire::reply(id, value) else {
            return;
        };
        self.clients.retain_mut(|c| {
            if c.id != client {
                return true;
            }
            c.pending_replies = c.pending_replies.saturating_sub(1);
            c.output.send(&mut c.stream, &frame).is_ok()
                && (!c.read_eof || c.pending_replies > 0 || !c.output.is_empty())
        });
    }
    pub fn broadcast_delivery(&mut self, n: &IncomingNotification, topic: &str) {
        let mut frame = None;
        self.clients.retain_mut(|c| {
            if !c.subscribed
                || (!c.topics.is_empty() && !c.topics.iter().any(|t| topic_matches(t, topic)))
            {
                return true;
            }
            let Ok(bytes) = frame.get_or_insert_with(|| wire::publish(n, None)) else {
                return true;
            };
            c.output.send(&mut c.stream, bytes).is_ok()
        });
    }
    pub fn inbox_changed(&mut self) {
        if let Ok(frame) = wire::refresh() {
            self.clients
                .retain_mut(|c| !c.subscribed || c.output.send(&mut c.stream, &frame).is_ok());
        }
    }

    pub(super) fn connected(&self, client: u64) -> bool {
        self.clients.iter().any(|c| c.id == client && !c.read_eof)
    }

    pub(super) fn selection(&mut self, client: u64, id: u32, key: &str) -> bool {
        let Ok(frame) = wire::target(id, Some(key)) else {
            return false;
        };
        let mut sent = false;
        self.clients.retain_mut(|c| {
            if c.id != client {
                return true;
            }
            sent = c.output.send(&mut c.stream, &frame).is_ok();
            sent
        });
        sent
    }
}

impl ClientConn {
    fn receive(&mut self, out: &mut Vec<(u64, Message)>) -> Result<()> {
        self.output.flush(&mut self.stream)?;
        let mut tmp = [0; 8192];
        for _ in 0..8 {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.read_eof = true;
                    break;
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
            let mut used = 0;
            while let Some(end) = fval_rpc::probe_record_end(&self.buf[used..], MAX_FRAME)? {
                let message = wire::decode(&self.buf[used..used + end])?;
                used += end;
                match message {
                    Message::Watch { locked, topics } => {
                        self.subscribed = true;
                        self.locked_display = locked;
                        self.topics = topics;
                    }
                    other => {
                        if matches!(other, Message::Status(_) | Message::Deliver(..)) {
                            self.pending_replies += 1;
                        }
                        out.push((self.id, other));
                    }
                }
            }
            self.buf.drain(..used);
            ensure!(self.buf.len() < MAX_FRAME, "oversized frame");
        }
        ensure!(
            !self.read_eof || self.pending_replies > 0 || !self.output.is_empty(),
            "closed"
        );
        Ok(())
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

fn connect(path: Option<&Path>) -> Result<UnixStream> {
    let path = match path {
        Some(p) => p.to_owned(),
        None => default_socket_path()?,
    };
    ipc::connect(&path, unsafe { libc::geteuid() })
}
fn request(mut stream: UnixStream, method: u32, frame: &[u8]) -> Result<Reply> {
    stream.write_all(frame)?;
    let mut bytes = vec![];
    let mut buf = [0; 256];
    loop {
        let n = stream.read(&mut buf)?;
        ensure!(n > 0, "notification socket closed before reply");
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = fval_rpc::probe_record_end(&bytes, MAX_FRAME)? {
            return wire::read_reply(&bytes[..end], method);
        }
    }
}
pub fn status() -> Result<Status> {
    let Reply::Status(s) = request(
        connect(None)?,
        super::ids::METHOD_NOTIFY_STATUSREPORT,
        &wire::status()?,
    )?
    else {
        bail!("expected status")
    };
    Ok(s)
}
pub fn send_notification(
    n: &IncomingNotification,
    fallback: fn(&IncomingNotification) -> Result<u32>,
) -> Result<u32> {
    let stream = match connect(None) {
        Ok(stream) => stream,
        Err(_) => return fallback(n),
    };
    let Reply::Assigned(id) = request(
        stream,
        super::ids::METHOD_NOTIFY_DELIVER,
        &wire::deliver(n)?,
    )?
    else {
        bail!("expected assigned ID")
    };
    Ok(id)
}
pub fn target(id: u32, key: Option<&str>) -> Result<()> {
    connect(None)?.write_all(&wire::target(id, key)?)?;
    Ok(())
}
pub fn refresh() {
    if let Ok(mut stream) = connect(None) {
        if let Ok(frame) = wire::refresh() {
            let _ = stream.write_all(&frame);
        }
    }
}
pub fn subscribe(path: Option<&Path>, locked: bool) -> Result<UnixStream> {
    subscribe_topics(path, locked, &[])
}
pub fn subscribe_topics(
    path: Option<&Path>,
    locked: bool,
    topics: &[String],
) -> Result<UnixStream> {
    let mut stream = connect(path)?;
    stream.write_all(&wire::watch(locked, topics)?)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

pub struct ForwardJob {
    pub socket: PathBuf,
    pub payload: Vec<u8>,
}
impl ForwardJob {
    fn send(&self) -> Result<()> {
        let mut stream = ipc::connect_path(&self.socket)?;
        stream.set_write_timeout(Some(FORWARD_IO_TIMEOUT))?;
        stream.write_all(&self.payload)?;
        Ok(())
    }
}

/// Bounded asynchronous worker that forwards matching notifications over UDS to `ssh-mesh`.
pub struct ForwardWorker {
    tx: mpsc::SyncSender<ForwardJob>,
    stop: Arc<AtomicBool>,
}

impl ForwardWorker {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::sync_channel::<ForwardJob>(FORWARD_QUEUE_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        thread::spawn(move || {
            for job in rx {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = job.send() {
                    crate::log_error!(
                        "remote-notify: forward to {} failed: {err:#}",
                        job.socket.display()
                    );
                }
            }
        });
        Self { tx, stop }
    }

    pub fn enqueue(&self, job: ForwardJob) {
        if let Err(mpsc::TrySendError::Full(_)) = self.tx.try_send(job) {
            crate::log_error!("remote-notify: outbound forward queue full; dropping event");
        }
    }
}

impl Drop for ForwardWorker {
    fn drop(&mut self) {
        // Dropping tx wakes an idle receiver. Never drain the backlog or
        // hold the desktop open for an in-flight gateway operation.
        self.stop.store(true, Ordering::Release);
    }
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
    fn full_forward_queue_does_not_delay_shutdown() {
        let path = std::env::temp_dir().join(format!("forward-{}.sock", getrandom::u64().unwrap()));
        let listener = UnixListener::bind(&path).unwrap();
        let worker = ForwardWorker::spawn();
        worker.enqueue(ForwardJob {
            socket: path.clone(),
            payload: vec![0; 4 * 1024 * 1024],
        });
        let (stalled, _) = listener.accept().unwrap();
        for _ in 0..FORWARD_QUEUE_CAPACITY {
            worker.enqueue(ForwardJob {
                socket: path.clone(),
                payload: vec![1],
            });
        }
        let now = std::time::Instant::now();
        drop(worker);
        assert!(now.elapsed() < Duration::from_secs(1));
        drop(stalled);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn recovers_orphaned_socket_without_replacing_live_listener_or_file() {
        let dir = std::env::temp_dir().join(format!("rn-ctrl-stale-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("notify.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let bind = || ControlServer::bind_in(File::open(&dir).unwrap());
        assert!(bind().is_err());
        assert!(UnixStream::connect(&path).is_ok());
        drop(listener);
        let server = bind().unwrap();
        assert!(path.exists());
        drop(server);
        assert!(!path.exists());
        fs::write(&path, b"keep").unwrap();
        assert!(bind().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn slow_subscriber_receives_queued_frames_in_order() -> Result<()> {
        let path = std::env::temp_dir().join(format!("rn-{}.sock", getrandom::u64()?));
        let mut server = ControlServer::bind_at(path.clone())?;
        let mut peer = connect(Some(&path))?;
        peer.write_all(&wire::watch(true, &[])?)?;
        server.poll_requests();
        let size = 4096i32;
        let fd = server.clients[0].stream.as_raw_fd();
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const i32).cast(),
                    std::mem::size_of_val(&size) as _,
                )
            },
            0
        );
        let mut expected = Vec::new();
        for i in 0..16 {
            let n = IncomingNotification {
                summary: format!("event {i}"),
                body: "x".repeat(4096),
                ..Default::default()
            };
            expected.extend(wire::publish(&n, None)?);
            server.broadcast_delivery(&n, "test");
        }
        assert!(!server.clients[0].output.is_empty());
        let mut received = Vec::new();
        let mut buf = [0; 8192];
        while received.len() < expected.len() {
            let n = peer.read(&mut buf)?;
            assert_ne!(n, 0);
            received.extend_from_slice(&buf[..n]);
            server.poll_requests();
        }
        assert_eq!(received, expected);
        assert_eq!(server.locked_subscriber_count(), 1);
        Ok(())
    }

    #[test]
    fn subscription_and_delivery_share_a_stream() {
        let path = std::env::temp_dir().join(format!("rn-{}.sock", getrandom::u64().unwrap()));
        let mut server = ControlServer::bind_at(path.clone()).unwrap();
        let mut stream = connect(Some(&path)).unwrap();
        let n = IncomingNotification {
            summary: "Overheat".into(),
            ..Default::default()
        };
        let frame = wire::publish(&n, None).unwrap();
        let mut batch = wire::watch(true, &["build/*".into()]).unwrap();
        batch.extend(&frame);
        stream.write_all(&batch).unwrap();
        assert!(
            matches!(&server.poll_requests()[..],[(_,Message::Publish(n))] if n.title=="Overheat")
        );
        assert_eq!(server.locked_subscriber_count(), 1);
        server.broadcast_delivery(&n, "build/test");
        let mut buf = vec![0; frame.len()];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(buf, frame);
        stream.shutdown(std::net::Shutdown::Both).unwrap();
        drop(stream);
        server.poll_requests();
        assert_eq!(server.locked_subscriber_count(), 0);
    }
}
