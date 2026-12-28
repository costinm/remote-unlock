//! Thin Window-0 lock screen pane (`lock-pane`) and supervisor-side `gate.sock`.
//!
//! All secret material (`pin.hash`, `ocra.key`, throttle state, remote unlock)
//! stays in the outer supervisor process; `lock-pane` only forwards keystrokes
//! and renders sanitized state updates.

use anyhow::{bail, ensure, Context, Result};
use lock_common::ipc;
use std::{
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use zeroize::{Zeroize, Zeroizing};

static RESIZED: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    RESIZED.store(true, Ordering::Relaxed);
}

extern "C" fn on_stop(_: libc::c_int) {
    STOPPED.store(true, Ordering::Relaxed);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GateView {
    pub challenge: Option<String>,
    pub prompt: String,
    pub hint: String,
    pub screen: String,
    pub mic: String,
    pub unread: u32,
}

impl GateView {
    fn encode(&self) -> String {
        let mut out = String::new();
        if let Some(ch) = &self.challenge {
            out.push_str("CHALLENGE=");
            out.push_str(&sanitize_line(ch));
            out.push('\n');
        }
        out.push_str("PROMPT=");
        out.push_str(&sanitize_line(&self.prompt));
        out.push('\n');
        out.push_str("HINT=");
        out.push_str(&sanitize_line(&self.hint));
        out.push('\n');
        out.push_str("SCREEN=");
        out.push_str(&sanitize_line(&self.screen));
        out.push('\n');
        out.push_str("MIC=");
        out.push_str(&sanitize_line(&self.mic));
        out.push('\n');
        out.push_str(&format!("UNREAD={}\nEND\n", self.unread));
        out
    }
}

fn sanitize_line(input: &str) -> String {
    input
        .chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect()
}

pub struct GateServer {
    listener: UnixListener,
    path: PathBuf,
    uid: u32,
    client: Option<UnixStream>,
    rx_buf: Zeroizing<Vec<u8>>,
    last_sent: Option<GateView>,
}

impl GateServer {
    pub fn bind(path: &Path) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let listener = UnixListener::bind(path)
            .with_context(|| format!("bind gate socket {}", path.display()))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            uid,
            client: None,
            rx_buf: Zeroizing::new(Vec::with_capacity(256)),
            last_sent: None,
        })
    }

    pub fn poll_fd(&self) -> libc::c_int {
        self.client
            .as_ref()
            .map_or_else(|| self.listener.as_raw_fd(), AsRawFd::as_raw_fd)
    }

    /// Accepts a lock-pane client, sends updated view state when needed, and
    /// returns any newly typed key bytes from Window 0.
    pub fn poll(&mut self, view: &GateView) -> Zeroizing<Vec<u8>> {
        if self.client.is_none() {
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        if ipc::peer_uid(&stream).ok() != Some(self.uid)
                            || stream.set_nonblocking(true).is_err()
                        {
                            continue;
                        }
                        self.client = Some(stream);
                        self.rx_buf.clear();
                        self.last_sent = None;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        if self.client.is_some() && self.last_sent.as_ref() != Some(view) {
            let encoded = view.encode();
            let ok = self
                .client
                .as_mut()
                .is_some_and(|c| c.write_all(encoded.as_bytes()).is_ok());
            if ok {
                self.last_sent = Some(view.clone());
            } else {
                self.disconnect();
                return Zeroizing::new(Vec::new());
            }
        }

        let mut keys = Zeroizing::new(Vec::new());
        let Some(client) = self.client.as_mut() else {
            return keys;
        };

        let mut tmp = Zeroizing::new([0u8; 256]);
        loop {
            match client.read(&mut tmp[..]) {
                Ok(0) => {
                    self.disconnect();
                    break;
                }
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&tmp[..n]);
                    if self.rx_buf.len() > 8192 {
                        self.disconnect();
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.disconnect();
                    break;
                }
            }
        }

        while let Some(pos) = self.rx_buf.iter().position(|&b| b == b'\n') {
            let mut line = Zeroizing::new(self.rx_buf.drain(..=pos).collect::<Vec<u8>>());
            if let Ok(text) = std::str::from_utf8(&line) {
                if let Some(hex) = text.trim().strip_prefix("K:") {
                    if let Ok(decoded) = decode_hex(hex) {
                        keys.extend_from_slice(&decoded);
                    }
                }
            }
            line.zeroize();
        }
        keys
    }

    fn disconnect(&mut self) {
        self.client = None;
        self.rx_buf.zeroize();
        self.rx_buf.clear();
        self.last_sent = None;
    }
}

impl Drop for GateServer {
    fn drop(&mut self) {
        self.disconnect();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Runs inside Window 0 of the locked UI tmux server.
pub fn run_lock_pane(gate_sock: &Path, prefix: &str) -> Result<()> {
    install_pane_signals()?;
    let _raw = RawPane::enter()?;

    let uid = unsafe { libc::geteuid() };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match ipc::connect(gate_sock, uid) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline && !STOPPED.load(Ordering::Relaxed) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e).with_context(|| format!("connect {}", gate_sock.display())),
        }
    };
    stream.set_nonblocking(true)?;

    let mut view = GateView {
        prompt: "Connecting to lock supervisor...".into(),
        hint: format!("{prefix} 0..2 switch window | {prefix} {prefix} send prefix"),
        screen: "OFF".into(),
        mic: "OFF".into(),
        ..GateView::default()
    };
    draw_pane(&view, prefix)?;

    let mut rx_buf = Vec::new();
    let mut building = GateView::default();
    let mut key_buf = Zeroizing::new([0u8; 64]);

    while !STOPPED.load(Ordering::Relaxed) {
        if RESIZED.swap(false, Ordering::Relaxed) {
            draw_pane(&view, prefix)?;
        }

        let mut fds = [
            libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }

        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let n = unsafe { libc::read(0, key_buf.as_mut_ptr().cast(), key_buf.len()) };
            if n <= 0 {
                break;
            }
            let mut msg = Zeroizing::new(format!("K:{}\n", encode_hex(&key_buf[..n as usize])));
            key_buf.zeroize();
            if stream.write_all(msg.as_bytes()).is_err() {
                msg.zeroize();
                break;
            }
            msg.zeroize();
        }

        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut chunk = [0u8; 512];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(()),
                    Ok(n) => rx_buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return Ok(()),
                }
            }
            let mut updated = false;
            while let Some(pos) = rx_buf.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = rx_buf.drain(..=pos).collect();
                let Ok(line) = std::str::from_utf8(&raw) else {
                    continue;
                };
                let line = line.trim_end_matches(['\r', '\n']);
                if line == "END" {
                    view = std::mem::take(&mut building);
                    updated = true;
                } else if let Some((k, v)) = line.split_once('=') {
                    match k {
                        "CHALLENGE" => building.challenge = Some(v.to_owned()),
                        "PROMPT" => building.prompt = v.to_owned(),
                        "HINT" => building.hint = v.to_owned(),
                        "SCREEN" => building.screen = v.to_owned(),
                        "MIC" => building.mic = v.to_owned(),
                        "UNREAD" => building.unread = v.parse().unwrap_or(0),
                        _ => {}
                    }
                }
            }
            if updated {
                draw_pane(&view, prefix)?;
            }
        }
    }
    Ok(())
}

fn draw_pane(view: &GateView, prefix: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    write!(out, "\x1b[0m\x1b[2J\x1b[H\x1b[?25l")?;
    write!(
        out,
        "\r\n  \x1b[1;37;44m  LOCAL LOCK SCREEN  \x1b[0m\r\n\r\n"
    )?;
    if let Some(ch) = &view.challenge {
        write!(out, "  \x1b[1;33m{ch}\x1b[0m\r\n\r\n")?;
    }
    write!(out, "  {}\r\n\r\n", view.prompt)?;
    write!(
        out,
        "  Status: screen={}  mic={}  unread={}\r\n",
        view.screen, view.mic, view.unread
    )?;
    if !view.hint.is_empty() {
        write!(out, "  {}\r\n", view.hint)?;
    }
    write!(
        out,
        "  Keys:   {prefix} 0..2 switch window | {prefix} n/p next/prev | Esc clear input\r\n"
    )?;
    out.flush()
}

fn install_pane_signals() -> io::Result<()> {
    let mut winch: libc::sigaction = unsafe { std::mem::zeroed() };
    winch.sa_sigaction = on_winch as *const () as usize;
    let mut stop: libc::sigaction = unsafe { std::mem::zeroed() };
    stop.sa_sigaction = on_stop as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut winch.sa_mask);
        libc::sigemptyset(&mut stop.sa_mask);
        if libc::sigaction(libc::SIGWINCH, &winch, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &stop, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

struct RawPane(Option<libc::termios>);

impl RawPane {
    fn enter() -> Result<Self> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
            return Err(io::Error::last_os_error()).context("lock-pane requires a TTY");
        }
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error()).context("enter raw mode in lock-pane");
        }
        Ok(Self(Some(saved)))
    }
}

impl Drop for RawPane {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            unsafe {
                libc::tcsetattr(0, libc::TCSAFLUSH, &saved);
            }
        }
        let _ = io::stdout().write_all(b"\x1b[0m\x1b[?25h");
        let _ = io::stdout().flush();
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(hex: &str) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(hex.len() % 2 == 0, "odd hex length");
    let mut out = Zeroizing::new(Vec::with_capacity(hex.len() / 2));
    let bytes = hex.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = from_hex(pair[0])?;
        let lo = from_hex(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn from_hex(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex byte"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let src = b"1234\r\x1b\xff";
        let enc = encode_hex(src);
        let dec = decode_hex(&enc).unwrap();
        assert_eq!(&dec[..], src);
    }
}
