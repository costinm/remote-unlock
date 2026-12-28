//! Window registry and input destinations shared by graphical and text frontends.
#[cfg(test)]
mod tests;
mod tmux;
mod wire;

use crate::{
    auth, fval_rpc, ipc,
    json::{self, JsonValue as Value},
    local,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const SOCKET: &str = "window.sock";
const MAX_FRAME: usize = 256 * 1024;
const MAX_WINDOWS: usize = 256;
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub id: u64,
    pub app: String,
    pub title: String,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowRef {
    pub host: String,
    pub id: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputRoute {
    pub keyboard: Option<WindowRef>,
    pub mouse: Option<WindowRef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub host: String,
    pub local: bool,
    pub window: Window,
    pub keyboard: bool,
    pub mouse: bool,
}

fn label(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

impl Window {
    pub fn new(app: &str, title: &str, active: bool) -> Self {
        // Independent of compositor IDs and tmux indices; JSON number safe.
        let id = (getrandom::u64().expect("window ID randomness") >> 11).max(1);
        Self {
            id,
            app: label(app, 48),
            title: label(title, 128),
            active,
        }
    }
}

struct Peer {
    path: PathBuf,
    link: Option<Link>,
    windows: Vec<Window>,
    retry: Instant,
}

impl Peer {
    fn dispatch(&mut self) -> Result<bool> {
        if self.link.is_none() {
            if Instant::now() < self.retry {
                return Ok(false);
            }
            self.retry = Instant::now() + RETRY;
            let stream = ipc::connect(&self.path, unsafe { libc::geteuid() })?;
            let mut link = Link::new(stream)?;
            link.out = fval_rpc::encode_request(
                "window",
                "watch",
                Some(&Value::Int(1)),
                &json::obj(vec![]),
                None,
            )?;
            self.link = Some(link);
        }
        let link = self.link.as_mut().unwrap();
        link.flush()?;
        let mut changed = false;
        link.read()?;
        while let Some(frame) = link.next_frame()? {
            let list = fval_rpc::decode_reply(&frame)?;
            let windows = wire::parse_list(&list)?;
            changed |= self.windows != windows;
            self.windows = windows;
        }
        Ok(changed)
    }
}

/// Nonblocking, bounded connections. A partially sent frame is always finished
/// before another snapshot is written.
struct Link {
    stream: UnixStream,
    buf: Vec<u8>,
    out: Vec<u8>,
    binary: bool,
}

impl Link {
    fn new(stream: UnixStream) -> Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            buf: vec![],
            out: vec![],
            binary: false,
        })
    }
    fn read(&mut self) -> Result<()> {
        let mut data = [0; 8192];
        match self.stream.read(&mut data) {
            Ok(0) => anyhow::bail!("closed"),
            Ok(n) => {
                ensure!(
                    self.buf.len() + n <= MAX_FRAME + data.len(),
                    "frame too large"
                );
                self.buf.extend_from_slice(&data[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
    fn next_frame(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(&first) = self.buf.first() else {
            return Ok(None);
        };
        self.binary = crate::fval_rpc::is_record_prefix(first);
        if !self.binary {
            return self.next_line();
        }
        let end = crate::fval_rpc::probe_record_end(&self.buf, MAX_FRAME)?;
        Ok(end.map(|n| self.buf.drain(..n).collect()))
    }
    fn next_line(&mut self) -> Result<Option<Vec<u8>>> {
        let end = self.buf.iter().position(|b| *b == b'\n').map(|n| n + 1);
        ensure!(
            end.unwrap_or(self.buf.len()) <= MAX_FRAME,
            "frame too large"
        );
        Ok(end.map(|n| self.buf.drain(..n).collect()))
    }
    fn flush(&mut self) -> Result<()> {
        if !self.out.is_empty() {
            match self.stream.write(&self.out) {
                Ok(0) => anyhow::bail!("closed"),
                Ok(n) => {
                    self.out.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

struct Client {
    link: Link,
    watch: Option<(Value, bool)>,
    pending: bool,
    publishing: bool,
    deadline: Instant,
}

pub struct Service {
    _dir: File,
    path: PathBuf,
    identity: (u64, u64),
    listener: UnixListener,
    clients: Vec<Client>,
    host: String,
    peers: BTreeMap<String, Peer>,
    tmux: Option<tmux::Monitor>,
    local: Vec<Window>,
    route: InputRoute,
    locked: bool,
    changed: bool,
}

impl Drop for Service {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Service {
    pub fn bind() -> Result<Self> {
        let mut service = Self::bind_dir(local::directory(true)?)?;
        if let Ok(dir) = auth::config_dir() {
            if let Err(e) = service.configure(&dir.join("windows.json")) {
                crate::log_error!("window configuration: {e:#}");
            }
        }
        Ok(service)
    }

    fn bind_dir(dir: File) -> Result<Self> {
        let path = PathBuf::from(format!("/proc/self/fd/{}/{SOCKET}", dir.as_raw_fd()));
        let uid = unsafe { libc::geteuid() };
        if let Ok(m) = fs::symlink_metadata(&path) {
            ensure!(
                m.file_type().is_socket() && m.uid() == uid,
                "unsafe window socket"
            );
            let stale = ipc::connect(&path, uid).is_err_and(|e| {
                e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
            });
            ensure!(stale, "window service already running");
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let m = fs::symlink_metadata(&path)?;
        Ok(Self {
            _dir: dir,
            path,
            identity: (m.dev(), m.ino()),
            listener,
            clients: vec![],
            peers: BTreeMap::new(),
            tmux: None,
            host: fs::read_to_string("/proc/sys/kernel/hostname")
                .unwrap_or_default()
                .trim()
                .to_owned(),
            local: vec![],
            route: InputRoute::default(),
            locked: true,
            changed: true,
        })
    }

    fn configure(&mut self, path: &Path) -> Result<()> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        ensure!(file.metadata()?.is_file(), "expected a regular file");
        let mut text = String::new();
        file.take(65537).read_to_string(&mut text)?;
        ensure!(text.len() <= 65536, "oversize windows.json");
        let cfg = Value::parse(&text)?;
        let host = cfg
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or(&self.host);
        let mut peers = BTreeMap::new();
        if let Some(entries) = cfg.get("peers") {
            for (name, path) in entries.as_object().context("expected peers object")? {
                let path = PathBuf::from(path.as_str().context("expected peer socket path")?);
                ensure!(
                    path.is_absolute() && !name.is_empty() && name != host && peers.len() < 16,
                    "invalid window peer"
                );
                peers.insert(
                    name.clone(),
                    Peer {
                        path,
                        link: None,
                        windows: vec![],
                        retry: Instant::now(),
                    },
                );
            }
        }
        self.host = host.to_owned();
        self.peers = peers;
        if let Some(path) = cfg.get("tmux_socket") {
            let path = PathBuf::from(path.as_str().context("expected tmux socket path")?);
            ensure!(path.is_absolute(), "expected absolute tmux socket path");
            self.tmux = Some(tmux::Monitor::new(path));
        }
        Ok(())
    }

    fn windows(&self) -> impl Iterator<Item = &Window> {
        self.local
            .iter()
            .chain(self.tmux.iter().flat_map(|m| m.windows()))
    }

    pub fn entries(&self) -> Vec<Entry> {
        if self.locked {
            return vec![];
        }
        self.windows()
            .map(|w| (&self.host, w))
            .chain(
                self.peers
                    .iter()
                    .flat_map(|(h, p)| p.windows.iter().map(move |w| (h, w))),
            )
            .map(|(host, w)| {
                let matches = |r: &WindowRef| r.host == *host && r.id == w.id;
                Entry {
                    host: host.clone(),
                    local: host == &self.host,
                    window: w.clone(),
                    keyboard: self.route.keyboard.as_ref().is_some_and(matches),
                    mouse: self.route.mouse.as_ref().is_some_and(matches),
                }
            })
            .collect()
    }

    /// Returns a local frontend handle only when this frontend owns the target.
    pub fn activate(&mut self, target: &WindowRef) -> Option<u64> {
        if self.locked {
            return None;
        }
        if target.host == self.host {
            if self.local.iter().any(|w| w.id == target.id) {
                return Some(target.id);
            }
            if let Some(tmux) = &mut self.tmux {
                tmux.activate(target.id);
            }
        } else if let Some(peer) = self.peers.get_mut(&target.host) {
            if peer.windows.iter().any(|w| w.id == target.id) {
                if let Some(link) = &mut peer.link {
                    if link.out.len() < 4096 {
                        let params = json::obj(vec![("id", Value::Int(target.id as i64))]);
                        if let Ok(frame) = fval_rpc::encode_message("window", "activate", &params) {
                            link.out.extend(frame);
                        }
                    }
                }
            }
        }
        None
    }

    /// Called on frontend changes. Do not publish half-updated window properties.
    pub fn set_local(&mut self, mut windows: Vec<Window>) {
        for window in &mut windows {
            window.app = label(&window.app, 48);
            window.title = label(&window.title, 128);
        }
        if self.local != windows {
            self.local = windows;
            self.changed = true;
        }
    }

    /// Drive bounded nonblocking I/O from the frontend's existing event loop.
    /// Returns (menu changed, requested local activations).
    pub fn dispatch(&mut self, locked: bool) -> (bool, Vec<u64>) {
        let transition = self.locked != locked;
        let mut changed = std::mem::take(&mut self.changed);
        self.locked = locked;
        if let Some(tmux) = &mut self.tmux {
            changed |= tmux.dispatch();
        }
        changed = transition || (!locked && changed);
        let mut menu_changed = changed;
        for peer in self.peers.values_mut() {
            match peer.dispatch() {
                Ok(update) => menu_changed |= update,
                Err(_) => {
                    peer.link = None;
                    peer.retry = Instant::now() + RETRY;
                    menu_changed |= !peer.windows.is_empty();
                    peer.windows.clear();
                }
            }
        }
        let before = self.route.clone();
        let mut requests = vec![];
        let mut publisher = self.clients.iter().any(|c| c.publishing);
        for _ in 0..8 {
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            if self.clients.len() >= 32
                || ipc::peer_uid(&stream).ok() != Some(unsafe { libc::geteuid() })
            {
                continue;
            }
            if let Ok(link) = Link::new(stream) {
                self.clients.push(Client {
                    link,
                    watch: None,
                    pending: false,
                    publishing: false,
                    deadline: Instant::now() + RETRY,
                });
            }
        }
        self.clients.retain_mut(|client| {
            if client
                .receive(&mut requests, &mut self.route, &mut publisher, locked)
                .is_ok()
            {
                return true;
            }
            if client.publishing {
                self.route = InputRoute::default();
            }
            false
        });
        if locked {
            self.route = InputRoute::default();
        } else if menu_changed || before != self.route {
            let valid = |r: &WindowRef| {
                if r.host == self.host {
                    self.windows().any(|w| w.id == r.id)
                } else {
                    self.peers
                        .get(&r.host)
                        .is_some_and(|p| p.windows.iter().any(|w| w.id == r.id))
                }
            };
            let keyboard = self.route.keyboard.clone().filter(valid);
            let mouse = self.route.mouse.clone().filter(valid);
            self.route = InputRoute { keyboard, mouse };
        }
        let route_changed = before != self.route;
        let mut clients = std::mem::take(&mut self.clients);
        clients.retain_mut(|c| {
            let Some((id, input)) = &c.watch else {
                return true;
            };
            if transition && locked && !c.link.out.is_empty() {
                // Discard an incomplete pre-lock snapshot without splicing frames.
                return false;
            }
            c.pending |= if *input { route_changed } else { changed };
            if c.pending && c.link.out.is_empty() {
                let body = if *input {
                    wire::route(&self.route)
                } else {
                    wire::list(self.windows().filter(|_| !locked).take(MAX_WINDOWS))
                };
                let Ok(frame) = wire::encode(c.link.binary, id, &body) else {
                    return false;
                };
                c.link.out = frame;
                c.pending = false;
            }
            c.link.flush().is_ok()
        });
        self.clients = clients;
        let host = self.host.clone();
        let activate = requests
            .into_iter()
            .filter_map(|id| {
                self.activate(&WindowRef {
                    host: host.clone(),
                    id,
                })
            })
            .collect();
        (menu_changed || route_changed, activate)
    }
}

impl Client {
    fn receive(
        &mut self,
        requests: &mut Vec<u64>,
        route: &mut InputRoute,
        publisher: &mut bool,
        locked: bool,
    ) -> Result<()> {
        self.link.read()?;
        while let Some(frame) = self.link.next_frame()? {
            let (method, id, params) = wire::decode(self.link.binary, &frame)?;
            match method.as_str() {
                "watch" | "watch_input" if self.watch.is_none() && !self.publishing => {
                    self.watch = Some((id.context("stream requires ID")?, method == "watch_input"));
                    self.pending = true;
                }
                "activate" if !locked => {
                    if let Some(id) = params.get("id").and_then(Value::as_u64) {
                        requests.push(id);
                    }
                }
                "publish_input" if self.watch.is_none() && (!*publisher || self.publishing) => {
                    self.publishing = true;
                    *publisher = true;
                    if !locked {
                        *route = wire::parse_route(&params)?;
                    }
                }
                "activate" => {}
                _ => anyhow::bail!("invalid window operation"),
            }
        }
        ensure!(
            self.publishing || self.watch.is_some() || Instant::now() < self.deadline,
            "idle connection"
        );
        Ok(())
    }
}
