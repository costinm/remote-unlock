//! Fail-closed locked-down UI tmux supervisor with PIN/OCRA/remote unlock handoff
//! to a full-capability user tmux session.

mod gate;
mod status;
mod term_pane;
mod ui;

use anyhow::{bail, ensure, Context, Result};
use gate::{GateServer, GateView};
use lock_common::{
    ipc,
    local::{self, Local, LockRequests},
    request_unlock, term,
    vt::{Approval, LocalAuth},
};
use status::{StatusEvent, StatusServer};
use std::{
    ffi::{CString, OsString},
    fs,
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use ui::{RemoteWindow, UiServer, UserTmuxSpec};

const USAGE: &str = "usage: lock-tmux <lock|run|status|term|unlock> [OPTIONS]

Commands:
  lock [OPTIONS]     Fail-closed locker on a dedicated controlling Linux VT;
                     shows locked-down UI tmux (no shells) and attaches user
                     tmux on PIN/OCRA or remote unlock, re-locking on detach.
  run [OPTIONS]      Preview/test mode on any PTY (no /dev/ttyN requirement).
  status [OPTIONS]   Update locked status bar (--screen, --mic, --unread).
  term [--preview | --socket PATH]
                     Stdio bridge to Window 1's remote PTY socket.
  unlock             Alias for shared remote unlock (`unlock`).

Options for `lock` and `run`:
  --user-session NAME     User tmux session name on unlock (default: main)
  --user-socket PATH      User tmux server socket (`tmux -S PATH`)
  --user-label NAME       User tmux server label (`tmux -L NAME`)
  --user-config PATH      Optional user tmux config (`tmux -f PATH`)
  --prefix KEY            Locked UI prefix key (default: C-])
  --tmux-bin PATH         tmux binary path (default: $LOCK_TMUX_BIN or tmux)
  --term-socket PATH      Override Window 1 console-term socket path
  --no-remote             Omit Window 1 (remote PTY)
  --remote-cmd PROG       Run PROG in Window 1 instead of term-pane
  --remote-arg ARG        Append argument for --remote-cmd (repeatable)
  --remote-read-only      Force Window 1 --remote-cmd read-only
  --notify                Add Window 2 running `remote-notify tui --as-locked-display`
  --notify-cmd PROG       Add Window 2 running custom PROG
  --notify-arg ARG        Append argument for --notify-cmd (repeatable)
  --status-socket PATH    Override status control socket path
  --test-unlock-sock PATH (run only) Custom unlock socket for isolated testing
  --once                  (run only) Exit cleanly after user tmux detaches once";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signals() -> io::Result<()> {
    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    act.sa_sigaction = on_stop as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut act.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            check(libc::sigaction(sig, &act, std::ptr::null_mut()))?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let Some(cmd) = args.next() else {
        bail!("{USAGE}");
    };
    let rest: Vec<OsString> = args.collect();
    match cmd.to_str() {
        Some("lock") => run_supervisor(false, &rest),
        Some("run") => run_supervisor(true, &rest),
        Some("status") => run_status_cli(&rest),
        Some("term") => run_term_cli(&rest),
        Some("unlock") => {
            ensure!(rest.is_empty(), "{USAGE}");
            request_unlock()
        }
        Some("lock-pane") => run_lock_pane_cli(&rest),
        Some("term-pane") => run_term_pane_cli(&rest),
        Some("exec-pane") => run_exec_pane(&rest),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        // Reject unknown args (including `-c` if anything ever invokes default-shell).
        _ => bail!("{USAGE}"),
    }
}

struct SupervisorOpts {
    user_session: String,
    user_socket: Option<PathBuf>,
    user_label: Option<String>,
    user_config: Option<PathBuf>,
    prefix: String,
    tmux_bin: PathBuf,
    term_socket: Option<PathBuf>,
    no_remote: bool,
    remote_cmd: Option<Vec<OsString>>,
    remote_read_only: bool,
    notify_cmd: Option<Vec<OsString>>,
    status_socket: Option<PathBuf>,
    test_unlock_sock: Option<PathBuf>,
    once: bool,
}

fn parse_supervisor_opts(preview: bool, args: &[OsString]) -> Result<SupervisorOpts> {
    let mut opts = SupervisorOpts {
        user_session: "main".into(),
        user_socket: None,
        user_label: None,
        user_config: None,
        prefix: "C-]".into(),
        tmux_bin: std::env::var_os("LOCK_TMUX_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("tmux")),
        term_socket: None,
        no_remote: false,
        remote_cmd: None,
        remote_read_only: false,
        notify_cmd: None,
        status_socket: None,
        test_unlock_sock: None,
        once: false,
    };

    let mut remote_prog: Option<OsString> = None;
    let mut remote_args: Vec<OsString> = Vec::new();
    let mut notify_prog: Option<OsString> = None;
    let mut notify_args: Vec<OsString> = Vec::new();
    let mut notify_default = false;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].to_str().with_context(|| format!("invalid flag"))?;
        let next_val = |idx: &mut usize, name: &str| -> Result<OsString> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .with_context(|| format!("{name} requires a value"))
        };
        match flag {
            "--user-session" => {
                opts.user_session = next_val(&mut i, flag)?
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("--user-session must be UTF-8"))?;
            }
            "--user-socket" => opts.user_socket = Some(PathBuf::from(next_val(&mut i, flag)?)),
            "--user-label" => {
                opts.user_label = Some(
                    next_val(&mut i, flag)?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("--user-label must be UTF-8"))?,
                );
            }
            "--user-config" => opts.user_config = Some(PathBuf::from(next_val(&mut i, flag)?)),
            "--prefix" => {
                opts.prefix = next_val(&mut i, flag)?
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("--prefix must be UTF-8"))?;
            }
            "--tmux-bin" => opts.tmux_bin = PathBuf::from(next_val(&mut i, flag)?),
            "--term-socket" => opts.term_socket = Some(PathBuf::from(next_val(&mut i, flag)?)),
            "--no-remote" => opts.no_remote = true,
            "--remote-cmd" => remote_prog = Some(next_val(&mut i, flag)?),
            "--remote-arg" => remote_args.push(next_val(&mut i, flag)?),
            "--remote-read-only" => opts.remote_read_only = true,
            "--notify" => notify_default = true,
            "--notify-cmd" => notify_prog = Some(next_val(&mut i, flag)?),
            "--notify-arg" => notify_args.push(next_val(&mut i, flag)?),
            "--status-socket" => opts.status_socket = Some(PathBuf::from(next_val(&mut i, flag)?)),
            "--test-unlock-sock" => {
                ensure!(preview, "--test-unlock-sock is only allowed in `run` mode");
                opts.test_unlock_sock = Some(PathBuf::from(next_val(&mut i, flag)?));
            }
            "--once" => {
                ensure!(preview, "--once is only allowed in `run` mode");
                opts.once = true;
            }
            _ => bail!("unknown option {flag:?}\n{USAGE}"),
        }
        i += 1;
    }

    ui::validate_prefix(&opts.prefix)?;
    ensure!(
        !opts.user_session.is_empty(),
        "--user-session must not be empty"
    );

    if let Some(prog) = remote_prog {
        let mut argv = vec![prog];
        argv.extend(remote_args);
        opts.remote_cmd = Some(argv);
    } else if !remote_args.is_empty() {
        bail!("--remote-arg requires --remote-cmd");
    }

    if let Some(prog) = notify_prog {
        let mut argv = vec![prog];
        argv.extend(notify_args);
        opts.notify_cmd = Some(argv);
    } else if notify_default {
        opts.notify_cmd = Some(vec![
            OsString::from("remote-notify"),
            OsString::from("tui"),
            OsString::from("--as-locked-display"),
        ]);
    } else if !notify_args.is_empty() {
        bail!("--notify-arg requires --notify-cmd");
    }

    Ok(opts)
}

fn run_supervisor(preview: bool, args: &[OsString]) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "lock-tmux must run as a non-root user with matching real and effective UIDs"
    );
    let opts = parse_supervisor_opts(preview, args)?;
    let is_vt = validate_terminal(preview)?;
    install_signals()?;

    let self_exe = std::env::current_exe().context("resolve lock-tmux executable path")?;
    let mut saved_tty = SavedTermios::capture()?;

    let user_spec = UserTmuxSpec {
        tmux_bin: opts.tmux_bin.clone(),
        socket: opts.user_socket.clone(),
        label: opts.user_label.clone(),
        session: opts.user_session.clone(),
        config: opts.user_config.clone(),
    };

    let status_sock_path = match &opts.status_socket {
        Some(p) => p.clone(),
        None => status::default_socket_path(preview)?,
    };
    let default_term_path = match &opts.term_socket {
        Some(p) => p.clone(),
        None => lock_common::runtime::path()?
            .join(local::DIR_NAME)
            .join(if preview {
                term::PREVIEW_SOCKET
            } else {
                term::SOCKET
            }),
    };

    while !STOP.load(Ordering::Relaxed) {
        let approved = run_locked_cycle(
            preview,
            is_vt,
            &self_exe,
            &opts,
            &status_sock_path,
            &default_term_path,
            &mut saved_tty,
        )?;
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        if !approved {
            // Fail closed: locked UI tmux died without approval — clear terminal and re-lock.
            let _ = saved_tty.restore();
            let _ = reset_terminal(is_vt);
            std::thread::sleep(Duration::from_millis(150));
            continue;
        }

        // Approved! Clear VT, restore clean termios, and attach to full user tmux.
        let _ = saved_tty.restore();
        let _ = reset_terminal(is_vt);
        if let Err(err) = run_user_session(&user_spec, preview) {
            eprintln!("lock-tmux: {err:#}");
        }
        let _ = saved_tty.restore();
        let _ = reset_terminal(is_vt);

        if preview && opts.once {
            break;
        }
    }

    let _ = saved_tty.restore();
    Ok(())
}

fn run_user_session(spec: &UserTmuxSpec, preview: bool) -> Result<()> {
    let mut requests = if preview {
        None
    } else {
        LockRequests::bind()
            .inspect_err(|err| {
                eprintln!("lock-tmux: remote relock unavailable: {err:#}");
            })
            .ok()
    };
    let mut client = ui::attach_user_tmux(spec)?;
    while client.try_wait()?.is_none() {
        let mut relock = STOP.load(Ordering::Relaxed);
        if let Some(requests) = &mut requests {
            requests.poll(|| {
                relock = true;
                true
            });
        }
        if relock {
            // Signal just this VT's attach client. The tmux server and any
            // clients on other terminals keep running.
            unsafe { libc::kill(client.id() as libc::pid_t, libc::SIGTERM) };
            ui::wait_child_exit(&mut client, Duration::from_millis(250));
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

fn run_locked_cycle(
    preview: bool,
    is_vt: bool,
    self_exe: &Path,
    opts: &SupervisorOpts,
    status_sock_path: &Path,
    term_sock_path: &Path,
    saved_tty: &mut SavedTermios,
) -> Result<bool> {
    let mut auth = LocalAuth::enrolled()?;
    let mut canonical_local = if !preview {
        let mut l = Local::bind()?;
        l.activate()?;
        Some(l)
    } else {
        None
    };
    let mut test_unlock = if let Some(path) = &opts.test_unlock_sock {
        Some(TestUnlockListener::bind(path)?)
    } else {
        None
    };

    let work_dir = PrivateWorkDir::create()?;
    let gate_sock = work_dir.path().join("gate.sock");
    let mut gate = GateServer::bind(&gate_sock)?;
    let mut status_server = StatusServer::bind(opts.status_socket.as_deref(), preview)?;

    let remote_window = if opts.no_remote {
        None
    } else if let Some(argv) = &opts.remote_cmd {
        Some(RemoteWindow::Command {
            argv: argv.clone(),
            read_only: opts.remote_read_only,
        })
    } else {
        Some(RemoteWindow::TermSock {
            path: term_sock_path.to_path_buf(),
            status_sock: status_sock_path.to_path_buf(),
        })
    };

    let server = UiServer::start(
        &opts.tmux_bin,
        work_dir.path(),
        self_exe,
        &gate_sock,
        &opts.prefix,
        remote_window.as_ref(),
        opts.notify_cmd.as_deref(),
    )?;
    server.apply_status(&status_server.state);

    let _ = reset_terminal(is_vt);
    let mut attach_child = server.spawn_attach()?;

    let mut approved = false;
    while !STOP.load(Ordering::Relaxed) {
        // 1. Check remote unlock sources.
        if canonical_local.as_mut().is_some_and(Local::poll)
            || test_unlock.as_mut().is_some_and(TestUnlockListener::poll)
        {
            approved = true;
            break;
        }

        // 2. Check status updates from term-pane / external CLI (mic, screen, unread).
        for event in status_server.poll() {
            match event {
                StatusEvent::Updated => server.apply_status(&status_server.state),
                StatusEvent::ClearRemoteHistory => server.clear_remote_history(),
            }
        }

        // 3. Poll local auth async scrypt worker and build current Window 0 view.
        if let Some(a) = auth.as_mut() {
            if a.poll() == Approval::Accepted {
                approved = true;
                break;
            }
        }

        let view = build_gate_view(auth.as_ref(), &status_server.state, preview, &opts.prefix);
        let keys = gate.poll(&view);
        if !keys.is_empty() {
            if let Some(a) = auth.as_mut() {
                if a.input(&keys) == Approval::Accepted {
                    approved = true;
                    break;
                }
            }
        }

        // 4. Check if the attached UI tmux client exited unexpectedly.
        if matches!(attach_child.try_wait(), Ok(Some(_))) {
            break;
        }

        // 5. Short poll on gate + status sockets to stay responsive with low CPU.
        let mut pfds = [
            libc::pollfd {
                fd: gate.poll_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: status_server.poll_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        unsafe { libc::poll(pfds.as_mut_ptr(), 2, 25) };
    }

    if approved {
        if let Some(a) = auth.as_mut() {
            a.reset_throttle();
        }
    }

    // Tear down locked UI tmux cleanly before returning control of the VT.
    server.shutdown();
    ui::wait_child_exit(&mut attach_child, Duration::from_secs(2));
    let _ = saved_tty.restore();

    drop(status_server);
    drop(gate);
    drop(test_unlock);
    drop(canonical_local);
    drop(work_dir);

    Ok(approved)
}

fn build_gate_view(
    auth: Option<&LocalAuth>,
    st: &status::StatusState,
    preview: bool,
    prefix: &str,
) -> GateView {
    match auth {
        Some(a) => GateView {
            challenge: a.challenge(),
            prompt: a.prompt(),
            hint: if preview {
                format!("Preview mode — enter PIN/OCRA to attach user tmux ({prefix} 0..2 windows)")
            } else {
                "Enter PIN/OCRA or run `unlock` over SSH to attach user tmux".into()
            },
            screen: st.screen.clone(),
            mic: st.mic.clone(),
            unread: st.unread,
        },
        None => GateView {
            challenge: None,
            prompt:
                "Awaiting remote unlock (`unlock` over SSH; enroll local PIN with `unlock pin`)"
                    .into(),
            hint: format!("Locked UI active ({prefix} 0..2 windows)"),
            screen: st.screen.clone(),
            mic: st.mic.clone(),
            unread: st.unread,
        },
    }
}

fn run_status_cli(args: &[OsString]) -> Result<()> {
    let mut preview = false;
    let mut socket: Option<PathBuf> = None;
    let mut screen: Option<String> = None;
    let mut mic: Option<String> = None;
    let mut unread: Option<u32> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].to_str().context("invalid flag")?;
        let next_str = |idx: &mut usize, name: &str| -> Result<String> {
            *idx += 1;
            args.get(*idx)
                .and_then(|v| v.to_str())
                .map(str::to_owned)
                .with_context(|| format!("{name} requires a UTF-8 value"))
        };
        match flag {
            "--preview" => preview = true,
            "--socket" => socket = Some(PathBuf::from(next_str(&mut i, flag)?)),
            "--screen" => screen = Some(next_str(&mut i, flag)?),
            "--mic" => mic = Some(next_str(&mut i, flag)?),
            "--unread" => {
                let raw = next_str(&mut i, flag)?;
                unread = Some(
                    raw.parse()
                        .context("--unread must be a non-negative integer")?,
                );
            }
            _ => bail!("unknown status flag {flag:?}"),
        }
        i += 1;
    }

    let lines = status::build_cli_lines(screen.as_deref(), mic.as_deref(), unread)?;
    let path = match socket {
        Some(p) => p,
        None => status::default_socket_path(preview)?,
    };
    status::send_updates(&path, &lines)
}

fn run_term_cli(args: &[OsString]) -> Result<()> {
    let mut preview = false;
    let mut socket: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--preview") => preview = true,
            Some("--socket") => {
                i += 1;
                socket = Some(PathBuf::from(
                    args.get(i).context("--socket requires a path")?,
                ));
            }
            _ => bail!("usage: lock-tmux term [--preview | --socket PATH]"),
        }
        i += 1;
    }
    term_pane::bridge(preview, socket.as_deref())
}

fn run_lock_pane_cli(args: &[OsString]) -> Result<()> {
    let mut gate: Option<PathBuf> = None;
    let mut prefix = "C-]".to_owned();
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--gate") => {
                i += 1;
                gate = Some(PathBuf::from(
                    args.get(i).context("--gate requires a path")?,
                ));
            }
            Some("--prefix") => {
                i += 1;
                prefix = args
                    .get(i)
                    .and_then(|v| v.to_str())
                    .context("--prefix requires UTF-8")?
                    .to_owned();
            }
            _ => bail!("invalid lock-pane args"),
        }
        i += 1;
    }
    gate::run_lock_pane(gate.as_deref().context("missing --gate")?, &prefix)
}

fn run_term_pane_cli(args: &[OsString]) -> Result<()> {
    let mut socket: Option<PathBuf> = None;
    let mut status_sock: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--socket") => {
                i += 1;
                socket = Some(PathBuf::from(
                    args.get(i).context("--socket requires a path")?,
                ));
            }
            Some("--status-sock") => {
                i += 1;
                status_sock = Some(PathBuf::from(
                    args.get(i).context("--status-sock requires a path")?,
                ));
            }
            _ => bail!("invalid term-pane args"),
        }
        i += 1;
    }
    term_pane::run_term_pane(
        socket.as_deref().context("missing --socket")?,
        status_sock.as_deref().context("missing --status-sock")?,
    )
}

/// Executes a configured pane program directly without a shell, stripping
/// `TMUX` / `TMUX_PANE` and setting `PR_SET_NO_NEW_PRIVS`.
fn run_exec_pane(args: &[OsString]) -> Result<()> {
    let rest = match args.first().and_then(|a| a.to_str()) {
        Some("--") => &args[1..],
        _ => args,
    };
    ensure!(!rest.is_empty(), "exec-pane requires a program");
    check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })
        .context("set PR_SET_NO_NEW_PRIVS")?;
    std::env::remove_var("TMUX");
    std::env::remove_var("TMUX_PANE");

    let c_args: Vec<CString> = rest
        .iter()
        .map(|a| CString::new(a.as_bytes()).context("null byte in pane command argument"))
        .collect::<Result<_>>()?;
    let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    unsafe { libc::execvp(c_args[0].as_ptr(), ptrs.as_ptr()) };
    Err(io::Error::last_os_error()).with_context(|| format!("exec {:?}", rest[0]))
}

struct PrivateWorkDir(PathBuf);

impl PrivateWorkDir {
    fn create() -> Result<Self> {
        let _dir = local::directory(true)?;
        let base = lock_common::runtime::path()?.join(local::DIR_NAME);
        let mut rand_bytes = [0u8; 8];
        let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut rand_bytes));
        let suffix: u64 = u64::from_le_bytes(rand_bytes);
        let path = base.join(format!("lock-tmux-{}-{suffix:016x}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("create private dir {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestUnlockListener {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
    uid: u32,
    clients: Vec<(UnixStream, Vec<u8>, Instant)>,
}

impl TestUnlockListener {
    fn bind(path: &Path) -> Result<Self> {
        let uid = unsafe { libc::geteuid() };
        let listener = UnixListener::bind(path)
            .with_context(|| format!("bind test unlock socket {}", path.display()))?;
        let meta = fs::symlink_metadata(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            identity: (meta.dev(), meta.ino()),
            uid,
            clients: Vec::new(),
        })
    }

    fn poll(&mut self) -> bool {
        while let Ok((stream, _)) = self.listener.accept() {
            if ipc::peer_uid(&stream).ok() == Some(self.uid) && stream.set_nonblocking(true).is_ok()
            {
                self.clients.push((stream, Vec::new(), Instant::now()));
            }
        }
        let mut idx = 0;
        while idx < self.clients.len() {
            let mut buf = [0u8; 64];
            let mut drop_it = false;
            match self.clients[idx].0.read(&mut buf) {
                Ok(0) => drop_it = true,
                Ok(n) => {
                    self.clients[idx].1.extend_from_slice(&buf[..n]);
                    if self.clients[idx].1.starts_with(b"unlock\n") {
                        let _ = self.clients[idx].0.write_all(b"ok\n");
                        return true;
                    }
                    if self.clients[idx].1.len() > 64 {
                        drop_it = true;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => drop_it = true,
            }
            if drop_it {
                self.clients.swap_remove(idx);
            } else {
                idx += 1;
            }
        }
        false
    }
}

impl Drop for TestUnlockListener {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if (meta.dev(), meta.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

struct SavedTermios(libc::termios);

impl SavedTermios {
    fn capture() -> Result<Self> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        check(unsafe { libc::tcgetattr(0, &mut saved) }).context("read terminal attributes")?;
        Ok(Self(saved))
    }

    fn restore(&mut self) -> io::Result<()> {
        check(unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &self.0) })
    }
}

fn reset_terminal(is_vt: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if is_vt {
        out.write_all(b"\x1bc")?;
    } else {
        out.write_all(b"\x1b[0m\x1b[r\x1b(B\x1b[2J\x1b[3J\x1b[H\x1b[?25h")?;
    }
    out.flush()
}

fn validate_terminal(allow_pty: bool) -> Result<bool> {
    let session = unsafe { libc::getsid(0) };
    let group = unsafe { libc::getpgrp() };
    let mut device = None;
    let mut vt = false;
    for fd in 0..=2 {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstat(fd, &mut stat) })?;
        let major = libc::major(stat.st_rdev);
        vt = major == 4 && (1..=63).contains(&libc::minor(stat.st_rdev));
        ensure!(
            stat.st_mode & libc::S_IFMT == libc::S_IFCHR
                && (vt || (allow_pty && (136..=143).contains(&major)))
                && device.is_none_or(|(dev, ino, rdev)| {
                    rdev == stat.st_rdev && (vt || (dev == stat.st_dev && ino == stat.st_ino))
                })
                && session > 0
                && unsafe { libc::tcgetsid(fd) } == session
                && unsafe { libc::tcgetpgrp(fd) } == group,
            "stdin, stdout and stderr must be the same foreground controlling {}",
            if allow_pty {
                "Linux VT or PTY"
            } else {
                "Linux VT"
            }
        );
        device = Some((stat.st_dev, stat.st_ino, stat.st_rdev));
    }
    Ok(vt)
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
