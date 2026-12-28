//! Opt-in, single-controller ASCII log sharing. This is not a PTY.
use anyhow::{bail, ensure, Context, Result};
use lock_common::{ipc, local};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    time::{Duration, Instant},
};

const SOCKET: &str = "console-share.sock";
const CONSENT_TIMEOUT: Duration = Duration::from_secs(15);
const LINES: usize = 64;
const COLUMNS: usize = 160;
const CHROME: usize = 3;

#[derive(Clone, Copy)]
pub enum Screen {
    Locked,
    Preview,
}

fn path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{SOCKET}", dir.as_raw_fd()))
}

fn uid() -> Result<u32> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "sharing requires matching unprivileged real and effective UIDs"
    );
    Ok(uid)
}

pub struct Share {
    listener: UnixListener,
    _dir: File,
    path: PathBuf,
    identity: (u64, u64),
    uid: u32,
    screen: Screen,
    peer: Option<Peer>,
    dirty: bool,
    size: Option<(usize, usize)>,
}

struct Peer {
    socket: UnixStream,
    mode: Mode,
    log: Log,
}

#[derive(Clone, Copy)]
enum Mode {
    Pending(Instant),
    View,
    Input,
}

impl Peer {
    fn keys(&mut self, bytes: &[u8]) -> io::Result<bool> {
        // Escape wins over all other bytes in the same read, even in input mode.
        if bytes.contains(&0x1b) {
            return Ok(false);
        }
        match self.mode {
            Mode::Pending(start) if start.elapsed() >= CONSENT_TIMEOUT => return Ok(false),
            Mode::Pending(_) => {
                let (mode, reply) = match bytes {
                    b"v" => (Mode::View, b"V"),
                    b"i" => (Mode::Input, b"I"),
                    _ => return Ok(true),
                };
                self.socket.write_all(reply)?;
                self.mode = mode;
            }
            Mode::View => {}
            Mode::Input => {
                let keys: Vec<_> = bytes
                    .iter()
                    .filter_map(|&b| match b {
                        b'\r' => Some(b'\n'),
                        b'\n' | b' '..=b'~' => Some(b),
                        _ => None,
                    })
                    .collect();
                self.socket.write_all(&keys)?;
            }
        }
        Ok(true)
    }

    // Returns (keep, redraw). A pending client must wait for the mode byte;
    // sending early data or closing cancels the request.
    fn tick(&mut self) -> (bool, bool) {
        if matches!(self.mode, Mode::Pending(start) if start.elapsed() >= CONSENT_TIMEOUT) {
            return (false, true);
        }
        let mut bytes = [0; 4096];
        match self.socket.read(&mut bytes) {
            Ok(0) => (false, true),
            Ok(_) if matches!(self.mode, Mode::Pending(_)) => (false, true),
            Ok(n) => {
                self.log.push(&bytes[..n]);
                (true, true)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (true, false),
            Err(_) => (false, true),
        }
    }
}

impl Share {
    pub fn bind(screen: Screen) -> Result<Self> {
        let uid = uid()?;
        let dir = local::directory(true)?;
        let path = path(&dir);
        let listener = UnixListener::bind(&path).context("bind separate console sharing socket")?;
        let m = std::fs::symlink_metadata(&path)?;
        let share = Self {
            listener,
            _dir: dir,
            path,
            identity: (m.dev(), m.ino()),
            uid,
            screen,
            peer: None,
            dirty: false,
            size: None,
        };
        share.listener.set_nonblocking(true)?;
        Ok(share)
    }

    pub fn engaged(&self) -> bool {
        self.peer.is_some()
    }

    pub fn keys(&mut self, bytes: &[u8]) {
        if let Some(peer) = &mut self.peer {
            let before = matches!(peer.mode, Mode::Pending(_));
            if (before && !peer.tick().0) || !peer.keys(bytes).unwrap_or(false) {
                self.peer = None;
                self.dirty = true;
            } else if before && !matches!(peer.mode, Mode::Pending(_)) {
                self.dirty = true;
            }
        }
    }

    pub fn tick(&mut self, fd: libc::c_int, awake: bool) -> bool {
        let mut changed = std::mem::take(&mut self.dirty);
        let size = dimensions(fd);
        changed |= self.engaged() && self.size != size;
        self.size = size;
        if let Some(peer) = &mut self.peer {
            let (keep, redraw) = if size.is_some() {
                peer.tick()
            } else {
                (false, true)
            };
            changed |= redraw;
            if !keep {
                self.peer = None;
            }
        }
        // Do not replace a detached screen with another request in the same tick.
        for _ in 0..4 {
            let Ok((socket, _)) = self.listener.accept() else {
                break;
            };
            if changed
                || self.engaged()
                || !awake
                || size.is_none()
                || ipc::peer_uid(&socket).ok() != Some(self.uid)
                || socket.set_nonblocking(true).is_err()
            {
                continue;
            }
            self.peer = Some(Peer {
                socket,
                mode: Mode::Pending(Instant::now()),
                log: Log::default(),
            });
            changed = true;
        }
        changed
    }

    pub fn accepts_keys(&self, fd: libc::c_int) -> bool {
        dimensions(fd).is_some()
    }

    pub fn draw(&self) -> io::Result<()> {
        let (Some(peer), Some(size)) = (&self.peer, self.size) else {
            return Ok(());
        };
        let mut out = io::stdout().lock();
        render(&mut out, peer, size, self.screen)?;
        out.flush()
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Ok(m) = std::fs::symlink_metadata(&self.path) {
            if (m.dev(), m.ino()) == self.identity {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

pub(crate) fn dimensions(fd: libc::c_int) -> Option<(usize, usize)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_row >= 5 && size.ws_col >= 40)
        .then_some((usize::from(size.ws_row), usize::from(size.ws_col)))
}

fn safe_byte(b: u8) -> bool {
    matches!(b, b'\n' | b' '..=b'~')
}

#[derive(Default)]
struct Log {
    history: VecDeque<Vec<u8>>,
    partial: Vec<u8>,
}

impl Log {
    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes.iter().filter(|&&b| safe_byte(b)) {
            if b == b'\n' {
                if self.history.len() == LINES {
                    self.history.pop_front();
                }
                self.history.push_back(std::mem::take(&mut self.partial));
            } else if self.partial.len() < COLUMNS {
                self.partial.push(b);
            }
        }
    }
}

fn render(
    mut out: impl Write,
    peer: &Peer,
    (rows, cols): (usize, usize),
    screen: Screen,
) -> io::Result<()> {
    let (clear, title): (_, &[u8]) = match screen {
        Screen::Locked => (super::CLEAR, b"LOCKED - CONSOLE SHARING PROTOTYPE"),
        Screen::Preview => ("\x1b[0m\x1b[2J\x1b[H", b"CONSOLE SHARING PREVIEW"),
    };
    write!(out, "{clear}\x1b[?25l")?;
    // Address rows explicitly, never emit remote linefeeds, and leave the last
    // column unused to avoid autowrap/scroll into trusted chrome.
    let mut row = |n, text: &[u8]| {
        write!(out, "\x1b[{n};1H")?;
        out.write_all(&text[..text.len().min(cols - 1)])
    };
    row(1, title)?;
    let status: &[u8] = match peer.mode {
        Mode::Pending(_) => b"v: view only  i: allow keys  Esc: cancel",
        Mode::View => b"VIEW ONLY - Esc: detach",
        Mode::Input => b"KEYS SENT TO CONTROLLER - Esc: detach",
    };
    row(2, status)?;
    row(3, b"Remote log below. Never type secrets.")?;
    let lines = peer
        .log
        .history
        .iter()
        .map(Vec::as_slice)
        .chain((!peer.log.partial.is_empty()).then_some(peer.log.partial.as_slice()));
    let skip = lines.clone().count().saturating_sub(rows - CHROME);
    for (index, line) in lines.skip(skip).enumerate() {
        let mut text = Vec::with_capacity(line.len() + 2);
        text.extend_from_slice(b"| ");
        text.extend_from_slice(line);
        row(CHROME + 1 + index, &text)?;
    }
    Ok(())
}

pub fn send() -> Result<()> {
    let uid = uid()?;
    ensure!(!io::stdin().is_terminal(), "pipe a log into share-send");
    let dir = local::directory(false)?;
    let mut socket = ipc::connect(&path(&dir), uid).context("connect console sharing socket")?;
    socket.set_read_timeout(Some(CONSENT_TIMEOUT + Duration::from_secs(2)))?;
    let mut mode = [0];
    lock_common::log_error!("Waiting for local terminal approval (v or i)...");
    socket
        .read_exact(&mut mode)
        .context("sharing not approved")?;
    match &mode {
        b"V" => lock_common::log_error!("Sharing: view only"),
        b"I" => lock_common::log_error!("Sharing: terminal keys will be written to stdout"),
        _ => bail!("invalid sharing mode"),
    }
    relay(&mut socket, mode == *b"I")
}

fn relay(socket: &mut UnixStream, input: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut producer_open = true;
    let mut buffer = [0; 4096];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if producer_open { 0 } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        if fds[0].revents != 0 {
            let n = socket.read(&mut buffer)?;
            if n == 0 {
                return Ok(());
            }
            if input {
                write_safe(&buffer[..n], &mut stdout)?;
                stdout.flush()?;
            }
        }
        if fds[1].revents != 0 {
            // Unbuffered: polling must not miss bytes hidden in Stdin's buffer.
            let n = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if n == 0 {
                socket.shutdown(Shutdown::Write)?;
                producer_open = false;
            } else {
                socket.write_all(&buffer[..n as usize])?;
            }
        }
    }
}

fn write_safe(bytes: &[u8], mut out: impl Write) -> io::Result<()> {
    let clean: Vec<_> = bytes.iter().copied().filter(|&b| safe_byte(b)).collect();
    out.write_all(&clean)
}

pub fn text() -> Result<()> {
    let (mut stdin, mut stdout) = (io::stdin().lock(), io::stdout().lock());
    let mut buffer = [0; 4096];
    loop {
        let n = stdin.read(&mut buffer)?;
        if n == 0 {
            return Ok(());
        }
        write_safe(&buffer[..n], &mut stdout)?;
        stdout.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Peer, UnixStream) {
        let (socket, controller) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        controller.set_nonblocking(true).unwrap();
        (
            Peer {
                socket,
                mode: Mode::Pending(Instant::now()),
                log: Log::default(),
            },
            controller,
        )
    }

    #[test]
    fn injection_is_text_only_and_never_drawn_in_chrome_or_last_column() {
        let (mut peer, _) = pair();
        peer.mode = Mode::View;
        peer.log.push(b"\x1b[1;1H\x1b]52;steal\x07\x00\x9b\r");
        peer.log.push(&[b'x'; 200]);
        peer.log.push(b"\n\x08LOCKED\n");
        let mut screen = Vec::new();
        render(&mut screen, &peer, (5, 40), Screen::Locked).unwrap();
        let expected = format!(
            "{}\x1b[?25l\x1b[1;1HLOCKED - CONSOLE SHARING PROTOTYPE\
             \x1b[2;1HVIEW ONLY - Esc: detach\x1b[3;1HRemote log below. Never type secrets.\
             \x1b[4;1H| [1;1H]52;steal{}\x1b[5;1H| LOCKED",
            super::super::CLEAR,
            "x".repeat(23)
        );
        assert_eq!(screen, expected.as_bytes());
        let mut clean = Vec::new();
        write_safe(b"\x1b[2J\x07\r\ntext\x7f\x9b", &mut clean).unwrap();
        assert_eq!(clean, b"[2J\ntext");
    }

    #[test]
    fn local_mode_controls_input_and_escape_wins() {
        for (key, reply, input) in [(b"v", b'V', false), (b"i", b'I', true)] {
            let (mut peer, mut controller) = pair();
            assert!(peer.keys(b"i\n").unwrap());
            let mut received = [0; 8];
            assert_eq!(
                controller.read(&mut received).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(peer.keys(key).unwrap());
            controller.read_exact(&mut received[..1]).unwrap();
            assert_eq!(received[0], reply);
            assert!(peer.keys(b"a\r\x03\xc2").unwrap());
            if input {
                controller.read_exact(&mut received[..2]).unwrap();
                assert_eq!(&received[..2], b"a\n");
            }
            assert!(!peer.keys(b"never forwarded\x1b").unwrap());
            assert_eq!(
                controller.read(&mut received).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(peer);
            assert_eq!(controller.read(&mut received).unwrap(), 0);
        }
    }

    #[test]
    fn pending_data_rejected_and_output_eof_detaches() {
        let (mut peer, mut controller) = pair();
        controller.write_all(b"too early").unwrap();
        assert_eq!(peer.tick(), (false, true));

        let (mut peer, mut controller) = pair();
        assert!(peer.keys(b"v").unwrap());
        controller.write_all(b"one\ntwo").unwrap();
        controller.shutdown(Shutdown::Write).unwrap();
        assert_eq!(peer.tick(), (true, true));
        assert_eq!(peer.log.history[0], b"one");
        assert_eq!(peer.log.partial, b"two");
        assert_eq!(peer.tick(), (false, true));
    }

    #[test]
    fn retention_is_bounded() {
        let mut log = Log::default();
        log.push(b"old\n");
        log.push(&[b'\n'; LINES]);
        log.push(&[b'x'; COLUMNS + 100]);
        assert_eq!(log.history.len(), LINES);
        assert!(log.history[0].is_empty());
        assert_eq!(log.partial.len(), COLUMNS);
    }
}
