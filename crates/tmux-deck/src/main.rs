//! Multi-display `tmux` controller driving locked `lock-console --term` screens.

mod pty;
mod router;

use anyhow::{bail, ensure, Context, Result};
use lock_common::{ipc, term};
use pty::Pty;
use router::{Action, FocusRouter};
use std::{
    io::{self, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const USAGE: &str = "usage: tmux-deck [OPTIONS] TARGET [TARGET...]

Run one master tmux server across your local terminal (0) and up to 9 locked
remote displays (1..9), switching keyboard focus with a prefix chord.

Options:
  -s, --session NAME     Master tmux session name (default: main)
  -L, --tmux-socket NAME tmux server socket name (tmux -L)
  -p, --prefix KEY       Focus prefix: ctrl-], ctrl-u, ctrl-a, ctrl-\\, ctrl-^, ctrl-g (default: ctrl-])
  --ssh-cmd CMD          SSH command prefix for host targets (default: \"ssh -T\")
  --no-local             Manage remote displays only (do not attach local terminal)
  --no-status-style      Do not highlight focused display's tmux status bar

Targets (keys 1..9 in order; 0 is local terminal):
  user@host              Runs \"<ssh-cmd> user@host lock-console term\"
  cmd:COMMAND...         Runs custom transport command via sh -c (e.g. ssh-mesh / fval / preview)
  unix:/path/to.sock     Connects directly to a local/forwarded console-term socket

Controls while attached:
  <prefix> 0..9          Route keyboard focus to local (0) or remote display 1..9
  <prefix> <prefix>      Send literal prefix byte to focused display
  <prefix> q             Detach tmux-deck cleanly (master tmux server keeps running)";

static STOP: AtomicBool = AtomicBool::new(false);
static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::Relaxed);
}

fn install_signals() -> Result<()> {
    let mut stop_act: libc::sigaction = unsafe { std::mem::zeroed() };
    stop_act.sa_sigaction = on_stop as *const () as usize;
    let mut winch_act: libc::sigaction = unsafe { std::mem::zeroed() };
    winch_act.sa_sigaction = on_winch as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut stop_act.sa_mask);
        libc::sigemptyset(&mut winch_act.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &stop_act, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
        if libc::sigaction(libc::SIGWINCH, &winch_act, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

struct RawTerminal(Option<libc::termios>);

impl RawTerminal {
    fn enter() -> Result<Self> {
        let mut saved = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
            return Err(io::Error::last_os_error()).context("stdin must be a terminal");
        }
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error()).context("enter raw mode");
        }
        Ok(Self(Some(saved)))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            unsafe {
                libc::tcsetattr(0, libc::TCSAFLUSH, saved);
            }
        }
    }
}

enum TargetSpec {
    Ssh(String),
    Cmd(String),
    Unix(PathBuf),
}

impl TargetSpec {
    fn parse(raw: String) -> Self {
        if let Some(cmd) = raw.strip_prefix("cmd:") {
            Self::Cmd(cmd.to_owned())
        } else if let Some(path) = raw.strip_prefix("unix:") {
            Self::Unix(PathBuf::from(path))
        } else {
            Self::Ssh(raw)
        }
    }
}

enum Transport {
    Unix(UnixStream),
    Child {
        child: Child,
        stdin: ChildStdin,
        stdout: ChildStdout,
    },
}

impl Transport {
    fn connect(spec: &TargetSpec, ssh_cmd: &[String]) -> Result<Self> {
        match spec {
            TargetSpec::Unix(path) => {
                let uid = unsafe { libc::geteuid() };
                let stream = ipc::connect(path, uid)
                    .with_context(|| format!("connect {}", path.display()))?;
                stream.set_read_timeout(None)?;
                stream.set_write_timeout(None)?;
                stream.set_nonblocking(true)?;
                Ok(Self::Unix(stream))
            }
            TargetSpec::Cmd(cmd) => {
                let mut child = Command::new("sh")
                    .arg("-c")
                    .arg(cmd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .with_context(|| format!("spawn transport cmd: {cmd}"))?;
                let stdin = child.stdin.take().context("missing transport stdin")?;
                let stdout = child.stdout.take().context("missing transport stdout")?;
                pty::set_nonblocking(stdout.as_raw_fd())?;
                Ok(Self::Child {
                    child,
                    stdin,
                    stdout,
                })
            }
            TargetSpec::Ssh(dest) => {
                let (prog, rest) = ssh_cmd.split_first().context("empty --ssh-cmd")?;
                let mut child = Command::new(prog)
                    .args(rest)
                    .arg(dest)
                    .arg("lock-console")
                    .arg("term")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .with_context(|| format!("spawn SSH transport to {dest}"))?;
                let stdin = child.stdin.take().context("missing SSH stdin")?;
                let stdout = child.stdout.take().context("missing SSH stdout")?;
                pty::set_nonblocking(stdout.as_raw_fd())?;
                Ok(Self::Child {
                    child,
                    stdin,
                    stdout,
                })
            }
        }
    }

    fn read_fd(&self) -> libc::c_int {
        match self {
            Self::Unix(s) => s.as_raw_fd(),
            Self::Child { stdout, .. } => stdout.as_raw_fd(),
        }
    }

    fn write_data(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Self::Unix(s) => write_framed_nonblocking(s.as_raw_fd(), data),
            Self::Child { stdin, .. } => {
                term::write_data(stdin, data)?;
                stdin.flush()
            }
        }
    }

    fn poll_resize(&mut self, decoder: &mut term::FrameDecoder) -> io::Result<Option<(u16, u16)>> {
        let mut latest = None;
        for _ in 0..16 {
            let next = match self {
                Self::Unix(s) => decoder.read(s),
                Self::Child { stdout, .. } => decoder.read(stdout),
            };
            match next {
                Ok(Some(term::Frame::Resize { rows, cols })) => latest = Some((rows, cols)),
                Ok(Some(term::Frame::Data(_))) => {}
                Ok(None) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(latest)
    }

    fn wait_initial_size(&mut self, decoder: &mut term::FrameDecoder) -> (u16, u16) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(size)) = self.poll_resize(decoder) {
                return size;
            }
            let remain = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(100) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: self.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, remain) };
            if rc < 0 {
                break;
            }
            if rc > 0 && pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                break;
            }
        }
        (24, 80)
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Self::Child { child, .. } = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn write_framed_nonblocking(fd: libc::c_int, data: &[u8]) -> io::Result<()> {
    let mut encoded = Vec::with_capacity(data.len() + 16);
    term::write_data(&mut encoded, data)?;
    let mut slice = encoded.as_slice();
    while !slice.is_empty() {
        let n = unsafe { libc::write(fd, slice.as_ptr().cast(), slice.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, 2000) } <= 0 {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                continue;
            }
            return Err(err);
        }
        slice = &slice[n as usize..];
    }
    Ok(())
}

struct Tmux {
    socket: Option<String>,
}

impl Tmux {
    fn cmd(&self) -> Command {
        let mut cmd = Command::new("tmux");
        cmd.env_remove("TMUX").env_remove("TMUX_PANE");
        if let Some(sock) = &self.socket {
            cmd.arg("-L").arg(sock);
        }
        cmd
    }

    fn ensure_master(&self, session: &str) -> Result<()> {
        let exists = self
            .cmd()
            .args(["has-session", "-t", session])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("run tmux")?
            .success();
        if !exists {
            let status = self
                .cmd()
                .args(["new-session", "-d", "-s", session])
                .status()
                .context("create master tmux session")?;
            ensure!(
                status.success(),
                "tmux failed to create session '{session}'"
            );
        }
        // Enable independent window sizing across grouped displays.
        let _ = self
            .cmd()
            .args(["set-window-option", "-g", "aggressive-resize", "on"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        Ok(())
    }

    fn kill_view(&self, view_session: &str) {
        let _ = self
            .cmd()
            .args(["kill-session", "-t", view_session])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn set_focus_style(&self, session: &str, focused: bool) {
        let style = if focused {
            "bg=green,fg=black,bold"
        } else {
            "bg=colour238,fg=colour248"
        };
        let _ = self
            .cmd()
            .args(["set-option", "-t", session, "status-style", style])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn attach_args(&self, target: &str) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(sock) = &self.socket {
            args.push("-L".into());
            args.push(sock.clone());
        }
        args.extend(["attach-session".into(), "-t".into(), target.into()]);
        args
    }

    fn grouped_args(&self, master: &str, view: &str) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(sock) = &self.socket {
            args.push("-L".into());
            args.push(sock.clone());
        }
        args.extend([
            "new-session".into(),
            "-t".into(),
            master.into(),
            "-s".into(),
            view.into(),
        ]);
        args
    }
}

struct RemoteDisplay {
    index: usize,
    view_session: String,
    pty: Pty,
    transport: Transport,
    decoder: term::FrameDecoder,
    alive: bool,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut session = String::from("main");
    let mut tmux_socket: Option<String> = None;
    let mut prefix_spec = String::from("ctrl-]");
    let mut ssh_cmd: Vec<String> = vec!["ssh".into(), "-T".into()];
    let mut local_enabled = true;
    let mut status_style = true;
    let mut targets: Vec<TargetSpec> = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-s" | "--session" => {
                session = args.next().context("missing value for --session")?;
            }
            "-L" | "--tmux-socket" => {
                tmux_socket = Some(args.next().context("missing value for --tmux-socket")?);
            }
            "-p" | "--prefix" => {
                prefix_spec = args.next().context("missing value for --prefix")?;
            }
            "--ssh-cmd" => {
                let raw = args.next().context("missing value for --ssh-cmd")?;
                ssh_cmd = raw.split_whitespace().map(str::to_owned).collect();
                ensure!(!ssh_cmd.is_empty(), "--ssh-cmd cannot be empty");
            }
            "--no-local" => local_enabled = false,
            "--no-status-style" => status_style = false,
            other if other.starts_with('-') => bail!("unknown option: {other}\n\n{USAGE}"),
            other => targets.push(TargetSpec::parse(other.to_owned())),
        }
    }
    ensure!(
        (1..=9).contains(&targets.len()),
        "specify between 1 and 9 remote targets\n\n{USAGE}"
    );

    let prefix = router::parse_prefix(&prefix_spec)?;
    install_signals()?;
    let tmux = Tmux {
        socket: tmux_socket,
    };
    tmux.ensure_master(&session)?;

    let pid = std::process::id();
    let mut remotes: Vec<RemoteDisplay> = Vec::with_capacity(targets.len());
    for (i, spec) in targets.iter().enumerate() {
        let index = i + 1;
        let view_session = format!("deck-{pid}-{index}");
        let mut transport = Transport::connect(spec, &ssh_cmd)?;
        let mut decoder = term::FrameDecoder::default();
        let (rows, cols) = transport.wait_initial_size(&mut decoder);
        let pty = Pty::spawn(
            "tmux",
            &tmux.grouped_args(&session, &view_session),
            &[("TERM", "linux")],
            &["TMUX", "TMUX_PANE"],
            rows,
            cols,
        )?;
        remotes.push(RemoteDisplay {
            index,
            view_session,
            pty,
            transport,
            decoder,
            alive: true,
        });
    }

    let _raw = if local_enabled {
        Some(RawTerminal::enter()?)
    } else {
        None
    };

    let mut local_pty = if local_enabled {
        let (rows, cols) = pty::get_winsize(0);
        let term_env = match std::env::var("TERM") {
            Ok(t) if !t.is_empty() && t != "dumb" => t,
            _ => "xterm-256color".into(),
        };
        Some(Pty::spawn(
            "tmux",
            &tmux.attach_args(&session),
            &[("TERM", &term_env)],
            &["TMUX", "TMUX_PANE"],
            rows,
            cols,
        )?)
    } else {
        None
    };

    let mut focus = FocusRouter::new(prefix, if local_enabled { 0 } else { 1 });
    if status_style {
        apply_focus_style(&tmux, &session, &remotes, focus.active());
    }

    let mut stdout = io::stdout();
    let mut buf = [0u8; 16384];

    while !STOP.load(Ordering::Relaxed) {
        if WINCH.swap(false, Ordering::Relaxed) {
            if let Some(local) = &local_pty {
                let (rows, cols) = pty::get_winsize(0);
                local.resize(rows, cols);
            }
        }

        // Build pollfd table: [stdin?, local_pty?, (remote_pty, remote_transport)...]
        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(2 + remotes.len() * 2);
        let stdin_slot = if local_enabled {
            let slot = pfds.len();
            pfds.push(libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            });
            Some(slot)
        } else {
            None
        };
        let local_slot = local_pty.as_ref().map(|p| {
            let slot = pfds.len();
            pfds.push(libc::pollfd {
                fd: p.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            slot
        });
        let mut remote_slots = Vec::with_capacity(remotes.len());
        for r in &remotes {
            if !r.alive {
                remote_slots.push(None);
                continue;
            }
            let pty_slot = pfds.len();
            pfds.push(libc::pollfd {
                fd: r.pty.fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            let net_slot = pfds.len();
            pfds.push(libc::pollfd {
                fd: r.transport.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            remote_slots.push(Some((pty_slot, net_slot)));
        }

        if pfds.is_empty() {
            break;
        }
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, 100) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }

        // 1. Local keyboard input -> routed to focused display.
        if let Some(slot) = stdin_slot {
            if pfds[slot].revents & libc::POLLIN != 0 {
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                let actions = focus.feed(&buf[..n as usize], |t| {
                    if t == 0 {
                        local_pty.is_some()
                    } else {
                        remotes.get(t - 1).is_some_and(|r| r.alive)
                    }
                });
                let mut quit = false;
                for action in actions {
                    match action {
                        Action::Write(0, data) => {
                            if let Some(local) = &local_pty {
                                let _ = local.write_all(&data);
                            }
                        }
                        Action::Write(idx, data) => {
                            if let Some(r) = remotes.get(idx - 1).filter(|r| r.alive) {
                                let _ = r.pty.write_all(&data);
                            }
                        }
                        Action::Focus(target) => {
                            if status_style {
                                apply_focus_style(&tmux, &session, &remotes, target);
                            }
                        }
                        Action::Quit => {
                            quit = true;
                            break;
                        }
                    }
                }
                if quit {
                    break;
                }
            }
        }

        // 2. Local tmux PTY output -> local terminal stdout.
        if let Some(slot) = local_slot {
            if pfds[slot].revents != 0 {
                let mut closed = false;
                if let Some(local) = &mut local_pty {
                    match local.read(&mut buf) {
                        Ok(0) => closed = true,
                        Ok(n) => {
                            stdout.write_all(&buf[..n])?;
                            stdout.flush()?;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => closed = true,
                    }
                    if local.exited() {
                        closed = true;
                    }
                }
                if closed {
                    break;
                }
            }
        }

        // 3. Remote tmux PTY outputs -> remote lock-console transports, and RESIZE frames -> PTY.
        let mut focus_lost = false;
        for (r, slots) in remotes.iter_mut().zip(remote_slots.into_iter()) {
            let Some((pty_slot, net_slot)) = slots else {
                continue;
            };
            if pfds[net_slot].revents != 0 {
                match r.transport.poll_resize(&mut r.decoder) {
                    Ok(Some((rows, cols))) => r.pty.resize(rows, cols),
                    Ok(None) => {}
                    Err(_) => {
                        r.alive = false;
                    }
                }
            }
            if r.alive && pfds[pty_slot].revents != 0 {
                loop {
                    match r.pty.read(&mut buf) {
                        Ok(0) => {
                            r.alive = false;
                            break;
                        }
                        Ok(n) => {
                            if r.transport.write_data(&buf[..n]).is_err() {
                                r.alive = false;
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            r.alive = false;
                            break;
                        }
                    }
                }
            }
            if r.alive && r.pty.exited() {
                r.alive = false;
            }
            if !r.alive {
                tmux.kill_view(&r.view_session);
                if focus.active() == r.index {
                    focus_lost = true;
                }
            }
        }

        if focus_lost {
            if local_pty.is_some() {
                focus.set_active(0);
            } else if let Some(first) = remotes.iter().find(|r| r.alive) {
                focus.set_active(first.index);
            }
            if status_style {
                apply_focus_style(&tmux, &session, &remotes, focus.active());
            }
        }

        if local_pty.is_none() && remotes.iter().all(|r| !r.alive) {
            break;
        }
    }

    // Clean up temporary view sessions (master session stays alive).
    for r in &remotes {
        tmux.kill_view(&r.view_session);
    }
    if status_style {
        // Restore default focus highlight on master.
        let _ = tmux
            .cmd()
            .args(["set-option", "-t", &session, "-u", "status-style"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    Ok(())
}

fn apply_focus_style(tmux: &Tmux, master: &str, remotes: &[RemoteDisplay], active: usize) {
    tmux.set_focus_style(master, active == 0);
    for r in remotes {
        if r.alive {
            tmux.set_focus_style(&r.view_session, active == r.index);
        }
    }
}
