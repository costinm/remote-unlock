//! Window-1 remote PTY receiver (`term-pane`) compatible with `lock-common::term`
//! (`tmux-deck` and `ssh -T host lock-console term`), plus stdio `bridge` helper.

use crate::status;
use anyhow::{ensure, Context, Result};
use lock_common::{ipc, local, term};
use std::{
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

static STOP: AtomicBool = AtomicBool::new(false);
static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::Relaxed);
}

fn install_signals() -> io::Result<()> {
    let mut stop: libc::sigaction = unsafe { std::mem::zeroed() };
    stop.sa_sigaction = on_stop as *const () as usize;
    let mut winch: libc::sigaction = unsafe { std::mem::zeroed() };
    winch.sa_sigaction = on_winch as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut stop.sa_mask);
        libc::sigemptyset(&mut winch.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &stop, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if libc::sigaction(libc::SIGWINCH, &winch, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn winsize(fd: libc::c_int) -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0
        && ws.ws_row > 0
        && ws.ws_col > 0
    {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80)
    }
}

struct BoundSocket {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
}

impl BoundSocket {
    fn bind(path: &Path) -> Result<Self> {
        let listener = UnixListener::bind(path)
            .with_context(|| format!("bind remote term socket {}", path.display()))?;
        let meta = std::fs::symlink_metadata(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            identity: (meta.dev(), meta.ino()),
        })
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if (meta.dev(), meta.ino()) == self.identity {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

fn notify_status(status_sock: &Path, lines: &[&str]) {
    let owned: Vec<String> = lines.iter().map(|s| (*s).to_owned()).collect();
    let _ = status::send_updates(status_sock, &owned);
}

fn draw_waiting(socket: &Path) -> io::Result<()> {
    let mut out = io::stdout().lock();
    write!(
        out,
        "\x1b[0m\x1b[2J\x1b[H\x1b[?25l\r\n  \x1b[1;37;43m  REMOTE PTY (READ-ONLY)  \x1b[0m\r\n\r\n"
    )?;
    write!(out, "  Listening on: unix://{}\r\n", socket.display())?;
    write!(
        out,
        "  Connect via:  tmux-deck unix:{}\r\n",
        socket.display()
    )?;
    write!(
        out,
        "                or: ssh -T <host> lock-tmux term\r\n"
    )?;
    out.flush()
}

pub fn run_term_pane(socket: &Path, status_sock: &Path) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "term-pane requires matching non-root real and effective UIDs"
    );
    install_signals()?;
    let bound = BoundSocket::bind(socket)?;
    draw_waiting(socket)?;

    let mut peer: Option<UnixStream> = None;
    let mut decoder = term::FrameDecoder::default();
    let mut last_size: Option<(u16, u16)> = None;

    while !STOP.load(Ordering::Relaxed) {
        if WINCH.swap(false, Ordering::Relaxed) {
            if let Some(stream) = peer.as_mut() {
                let (r, c) = winsize(0);
                if last_size != Some((r, c)) {
                    if term::write_resize(stream, r, c).is_err() {
                        peer = None;
                        decoder = term::FrameDecoder::default();
                        last_size = None;
                        notify_status(status_sock, &["screen=OFF", "clear-remote-history"]);
                        let _ = draw_waiting(socket);
                    } else {
                        last_size = Some((r, c));
                    }
                }
            }
        }

        let sock_fd = peer
            .as_ref()
            .map_or_else(|| bound.listener.as_raw_fd(), AsRawFd::as_raw_fd);
        let mut fds = [
            libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sock_fd,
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

        // Defense-in-depth read-only: drain and discard any stdin bytes.
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let mut discard = [0u8; 256];
            let n = unsafe { libc::read(0, discard.as_mut_ptr().cast(), discard.len()) };
            if n <= 0 {
                break;
            }
        }

        if peer.is_none() {
            loop {
                match bound.listener.accept() {
                    Ok((mut stream, _)) => {
                        if ipc::peer_uid(&stream).ok() != Some(uid)
                            || stream.set_nonblocking(true).is_err()
                        {
                            continue;
                        }
                        let (r, c) = winsize(0);
                        if term::write_resize(&mut stream, r, c).is_err() {
                            continue;
                        }
                        let mut out = io::stdout().lock();
                        let _ = out.write_all(b"\x1b[0m\x1b[2J\x1b[H\x1b[?25h");
                        let _ = out.flush();
                        drop(out);
                        peer = Some(stream);
                        decoder = term::FrameDecoder::default();
                        last_size = Some((r, c));
                        notify_status(status_sock, &["screen=MASTER"]);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        } else {
            let mut disconnected = false;
            if let Some(stream) = peer.as_mut() {
                let mut out = io::stdout().lock();
                let mut wrote = false;
                loop {
                    match decoder.read(stream) {
                        Ok(Some(term::Frame::Data(data))) => {
                            if !data.is_empty() {
                                if out.write_all(&data).is_err() {
                                    disconnected = true;
                                    break;
                                }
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
                if wrote {
                    let _ = out.flush();
                }
            }
            if disconnected {
                peer = None;
                decoder = term::FrameDecoder::default();
                last_size = None;
                notify_status(status_sock, &["screen=OFF", "clear-remote-history"]);
                let _ = draw_waiting(socket);
            }
        }
    }

    notify_status(status_sock, &["screen=OFF"]);
    Ok(())
}

/// Stdio bridge (`lock-tmux term`) matching `lock-console term` for SSH / tmux-deck.
pub fn bridge(preview: bool, explicit_socket: Option<&Path>) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "lock-tmux term requires matching non-root real and effective UIDs"
    );
    let path = if let Some(p) = explicit_socket {
        p.to_path_buf()
    } else {
        let dir = local::directory(false)?;
        let name = if preview {
            term::PREVIEW_SOCKET
        } else {
            term::SOCKET
        };
        PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))
    };
    let mut stream = ipc::connect(&path, uid).context("connect remote term socket")?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    stream.set_nonblocking(true)?;

    let mut stdin_buf = [0u8; 8192];
    let mut sock_buf = [0u8; 8192];
    loop {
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
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let n = unsafe { libc::read(0, stdin_buf.as_mut_ptr().cast(), stdin_buf.len()) };
            if n <= 0 {
                return Ok(());
            }
            write_all_nb(&mut stream, &stdin_buf[..n as usize])?;
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(());
        }
        if fds[1].revents & libc::POLLIN != 0 {
            match stream.read(&mut sock_buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    let mut out = io::stdout().lock();
                    out.write_all(&sock_buf[..n])?;
                    out.flush()?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        } else if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(());
        }
    }
}

fn write_all_nb(stream: &mut UnixStream, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 50) };
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
