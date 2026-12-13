//! Raw VT output receiver and stdio bridge for `lock-console --term` / `lock-console term`.

use anyhow::{ensure, Context, Result};
use lock_common::{ipc, local, term};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermEvent {
    Idle,
    Connected,
    Active,
    Disconnected,
}

fn socket_path(dir: &File, preview: bool) -> PathBuf {
    let name = if preview {
        term::PREVIEW_SOCKET
    } else {
        term::SOCKET
    };
    PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))
}

fn uid() -> Result<u32> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "console term requires matching unprivileged real and effective UIDs"
    );
    Ok(uid)
}

pub fn winsize(fd: libc::c_int) -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_row > 0 && ws.ws_col > 0
    {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80)
    }
}

pub fn reset_vt(out: &mut impl Write, is_vt: bool) -> io::Result<()> {
    if is_vt {
        // Full Linux VT reset (RIS) clears scroll margins, charsets, and SGR.
        out.write_all(b"\x1bc")?;
    } else {
        out.write_all(b"\x1b[0m\x1b[r\x1b(B\x1b[2J\x1b[H")?;
    }
    out.flush()
}

pub struct TermReceiver {
    listener: UnixListener,
    _dir: File,
    path: PathBuf,
    identity: (u64, u64),
    uid: u32,
    peer: Option<UnixStream>,
    decoder: term::FrameDecoder,
    last_size: Option<(u16, u16)>,
}

impl TermReceiver {
    pub fn bind(preview: bool) -> Result<Self> {
        let uid = uid()?;
        let dir = local::directory(true)?;
        let path = socket_path(&dir, preview);
        let listener = UnixListener::bind(&path).context("bind console-term socket")?;
        let m = std::fs::symlink_metadata(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            _dir: dir,
            path,
            identity: (m.dev(), m.ino()),
            uid,
            peer: None,
            decoder: term::FrameDecoder::default(),
            last_size: None,
        })
    }

    pub fn connected(&self) -> bool {
        self.peer.is_some()
    }

    pub fn poll_fd(&self) -> libc::c_int {
        self.peer
            .as_ref()
            .map_or_else(|| self.listener.as_raw_fd(), AsRawFd::as_raw_fd)
    }

    pub fn detach(&mut self) {
        self.peer = None;
        self.decoder = term::FrameDecoder::default();
        self.last_size = None;
    }

    pub fn tick(&mut self, tty_fd: libc::c_int, out: &mut impl Write) -> io::Result<TermEvent> {
        if self.peer.is_none() {
            loop {
                match self.listener.accept() {
                    Ok((mut stream, _)) => {
                        if ipc::peer_uid(&stream).ok() != Some(self.uid)
                            || stream.set_nonblocking(true).is_err()
                        {
                            continue;
                        }
                        let (rows, cols) = winsize(tty_fd);
                        if term::write_resize(&mut stream, rows, cols).is_err() {
                            continue;
                        }
                        out.write_all(b"\x1b[0m\x1b[2J\x1b[H\x1b[?25h")?;
                        out.flush()?;
                        self.peer = Some(stream);
                        self.decoder = term::FrameDecoder::default();
                        self.last_size = Some((rows, cols));
                        return Ok(TermEvent::Connected);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(TermEvent::Idle),
                    Err(_) => return Ok(TermEvent::Idle),
                }
            }
        }

        let current_size = winsize(tty_fd);
        if self.last_size != Some(current_size) {
            let sent = self
                .peer
                .as_mut()
                .is_some_and(|p| term::write_resize(p, current_size.0, current_size.1).is_ok());
            if !sent {
                self.detach();
                return Ok(TermEvent::Disconnected);
            }
            self.last_size = Some(current_size);
        }

        let mut wrote = false;
        let mut disconnected = false;
        if let Some(peer) = &mut self.peer {
            for _ in 0..64 {
                match self.decoder.read(peer) {
                    Ok(Some(term::Frame::Data(bytes))) => {
                        if !bytes.is_empty() {
                            out.write_all(&bytes)?;
                            wrote = true;
                        }
                    }
                    Ok(Some(term::Frame::Resize { .. })) => {}
                    Ok(None) => break,
                    Err(_) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if wrote {
            out.flush()?;
        }
        if disconnected {
            self.detach();
            return Ok(TermEvent::Disconnected);
        }
        Ok(TermEvent::Active)
    }
}

impl Drop for TermReceiver {
    fn drop(&mut self) {
        if let Ok(m) = std::fs::symlink_metadata(&self.path) {
            if (m.dev(), m.ino()) == self.identity {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Bridge stdio (`stdin` -> socket, socket -> `stdout`) for `ssh -T host lock-console term`.
pub fn bridge(preview: bool) -> Result<()> {
    let uid = uid()?;
    let dir = local::directory(false)?;
    let mut socket = ipc::connect(&socket_path(&dir, preview), uid)
        .context("connect console-term socket (is lock-console --term running?)")?;
    socket.set_read_timeout(None)?;
    socket.set_write_timeout(None)?;
    let mut stdout = io::stdout().lock();
    let mut buf = [0u8; 16384];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if fds[0].revents != 0 {
            let n = socket.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            stdout.write_all(&buf[..n])?;
            stdout.flush()?;
        }
        if fds[1].revents != 0 {
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.into());
            }
            if n == 0 {
                return Ok(());
            }
            socket.write_all(&buf[..n as usize])?;
        }
    }
}
