use anyhow::{bail, ensure, Context, Result};
use lock_common::{
    display,
    local::Local,
    request_unlock, runtime,
    vt::{read_keys, Approval, LocalAuth},
};
use std::{
    ffi::{CStr, CString, OsStr, OsString},
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

mod backlight;
mod share;
mod term;

const USAGE: &str =
    "usage: lock-console [lock [--term | --share | --passive-display] | run [--term | --passive-display] | term [--preview] | unlock | share-send | share-text]\n\
    lock: wait for remote approval or enrolled local PIN/OCRA on a dedicated controlling Linux VT\n\
    --term: accept raw VT streams (e.g. tmux-deck / ssh -T host lock-console term) while locked\n\
    --share: allow locally approved ASCII log sharing while locked\n\
    --passive-display: listen automatically for read-only text in lock or run mode\n\
    run: preview --term, --passive-display, or sharing on a foreground terminal without locking\n\
    term [--preview]: stdio bridge to console-term.sock for SSH/mesh transports\n\
    share-send: send stdin to the sharing socket; approved terminal keys go to stdout\n\
    share-text: turn stdin into safe ASCII log output on stdout\n\
    unlock: alias for the standalone unlock command (use `unlock pin` / `unlock ocra init` to enroll)\n\
    LOCK_CONSOLE_BLANK_SECONDS: idle seconds before blanking and optional backlight-off (default 60; 0 disables)\n\
    LOCK_CONSOLE_GRAPHICS: optional absolute path to an executable graphics launcher";
const CLEAR: &str = "\x1b[0;37;40m\x1b[2J\x1b[3J\x1b[H";
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn signals() -> io::Result<()> {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = stop as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            check(libc::sigaction(signal, &action, std::ptr::null_mut()))?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let command = args.next().unwrap_or_else(|| "lock".into());
    let (share, passive, raw_term, term_preview) = match args.next() {
        None => (false, false, false, false),
        Some(arg) if command == "lock" && arg == "--share" => (true, false, false, false),
        Some(arg) if (command == "lock" || command == "run") && arg == "--passive-display" => {
            (false, true, false, false)
        }
        Some(arg) if (command == "lock" || command == "run") && arg == "--term" => {
            (false, false, true, false)
        }
        Some(arg) if command == "term" && arg == "--preview" => (false, false, false, true),
        _ => bail!("{USAGE}"),
    };
    ensure!(args.next().is_none(), "{USAGE}");
    match command.to_str() {
        Some("lock") => lock(share, passive, raw_term),
        Some("run") => preview(passive, raw_term),
        Some("term") => term::bridge(term_preview),
        Some("unlock") => request_unlock(),
        Some("share-send") => share::send(),
        Some("share-text") => share::text(),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

fn lock(sharing: bool, passive: bool, raw_term: bool) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "console locker must run as a non-root account with matching real and effective UIDs"
    );
    let blank = match std::env::var("LOCK_CONSOLE_BLANK_SECONDS") {
        Ok(value) => value
            .parse()
            .context("invalid LOCK_CONSOLE_BLANK_SECONDS")?,
        Err(std::env::VarError::NotPresent) => 60,
        Err(error) => return Err(error.into()),
    };
    validate_vt()?;
    signals()?;
    let account = Account::lookup(uid)?;
    let graphics = graphics_path(std::env::var_os("LOCK_CONSOLE_GRAPHICS"))?;
    let actions = if graphics.is_some() {
        &[Action::Shell, Action::Graphics][..]
    } else {
        &[Action::Shell][..]
    };
    let mut menu = Menu::new(actions);
    menu.auth = LocalAuth::enrolled()?;
    let mut local = Local::bind()?;
    let mut sharing = sharing
        .then(|| share::Share::bind(share::Screen::Locked))
        .and_then(|result| match result {
            Ok(share) => Some(share),
            Err(error) => {
                lock_common::log_error!(
                    "Console sharing unavailable; locking without it: {error:#}"
                );
                None
            }
        });
    let mut term_receiver = raw_term
        .then(|| term::TermReceiver::bind(false))
        .and_then(|result| match result {
            Ok(receiver) => Some(receiver),
            Err(error) => {
                lock_common::log_error!("Console term unavailable; locking without it: {error:#}");
                None
            }
        });
    let mut terminal = Terminal::enter()?;
    draw(Some(&menu))?;
    local.activate()?;
    let passive_approved = if passive {
        match display::Display::bind(display::Mode::Passive) {
            Ok(mut receiver) => passive_loop(&mut receiver, false, || local.poll())?,
            Err(error) => {
                lock_common::log_error!("Passive display unavailable; still locked: {error:#}");
                false
            }
        }
    } else {
        false
    };
    let action = if passive_approved {
        if let Some(auth) = &mut menu.auth {
            auth.reset_throttle();
        }
        menu.selected()
    } else {
        if passive {
            draw(Some(&menu))?;
        }
        wait_for_approval(
            0,
            Duration::from_secs(blank),
            &mut menu,
            draw,
            || local.poll(),
            sharing.as_mut(),
            term_receiver.as_mut(),
        )?
    };
    ensure!(!STOP.load(Ordering::Relaxed), "console lock stopped");
    drop(term_receiver);
    drop(sharing);
    drop(local);
    let (path, argv0, runtime) = match action {
        Action::Shell => {
            let mut argv0 = OsString::from("-");
            argv0.push(
                account
                    .shell
                    .file_name()
                    .context("missing passwd login shell")?,
            );
            (account.shell.as_path(), argv0, None)
        }
        Action::Graphics => {
            let path = graphics.as_deref().context("missing graphics launcher")?;
            check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })
                .context("prevent privilege gain for graphics")?;
            (path, path.as_os_str().to_owned(), Some(runtime::path()?))
        }
    };
    let target = ExecTarget::new(path, &argv0, &account, runtime.as_deref())?;
    std::env::set_current_dir(&account.home).context("enter account home")?;
    // Keep echo disabled until display work is done, then flush queued input
    // while restoring termios as the last operation before exec.
    draw(None)?;
    validate_vt()?;
    reset_display()?;
    terminal.restore()?;
    Err(target.exec()).with_context(|| format!("exec {}", action.label()))
}

fn graphics_path(value: Option<OsString>) -> Result<Option<PathBuf>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    ensure!(
        path.is_absolute(),
        "LOCK_CONSOLE_GRAPHICS must be an absolute path"
    );
    match path.metadata() {
        Ok(metadata) if metadata.is_file() => {
            let cpath = CString::new(path.as_os_str().as_bytes())?;
            if unsafe { libc::access(cpath.as_ptr(), libc::X_OK) } == 0 {
                return Ok(Some(path));
            }
        }
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) => {}
        Err(error) => return Err(error).context("inspect configured graphics launcher"),
    }
    Ok(None)
}

struct Account {
    shell: PathBuf,
    home: PathBuf,
    user: OsString,
}

impl Account {
    fn lookup(uid: libc::uid_t) -> Result<Self> {
        // This process is single-threaded and copies the passwd fields immediately.
        let pw = unsafe { libc::getpwuid(uid) };
        ensure!(!pw.is_null(), "no passwd entry for console account");
        let field = |p| OsStr::from_bytes(unsafe { CStr::from_ptr(p) }.to_bytes()).to_owned();
        let account = unsafe {
            Self {
                shell: field((*pw).pw_shell).into(),
                home: field((*pw).pw_dir).into(),
                user: field((*pw).pw_name),
            }
        };
        ensure!(
            account.shell.is_absolute() && account.home.is_absolute(),
            "passwd login shell and home must be absolute paths"
        );
        Ok(account)
    }
}

struct ExecTarget {
    path: CString,
    argv0: CString,
    env: Vec<CString>,
}

impl ExecTarget {
    fn new(path: &Path, argv0: &OsStr, account: &Account, runtime: Option<&Path>) -> Result<Self> {
        let mut env = Vec::new();
        for (key, value) in [
            ("HOME", account.home.as_os_str()),
            ("USER", &account.user),
            ("LOGNAME", &account.user),
            ("SHELL", account.shell.as_os_str()),
            ("TERM", OsStr::new("linux")),
            ("PATH", OsStr::new("/usr/local/bin:/usr/bin:/bin")),
        ]
        .into_iter()
        .chain(runtime.map(|path| ("XDG_RUNTIME_DIR", path.as_os_str())))
        {
            let mut entry = OsString::from(key);
            entry.push("=");
            entry.push(value);
            env.push(CString::new(entry.as_bytes())?);
        }
        Ok(Self {
            path: CString::new(path.as_os_str().as_bytes())?,
            argv0: CString::new(argv0.as_bytes())?,
            env,
        })
    }

    fn exec(&self) -> io::Error {
        let argv = [self.argv0.as_ptr(), std::ptr::null()];
        let mut env: Vec<_> = self.env.iter().map(|entry| entry.as_ptr()).collect();
        env.push(std::ptr::null());
        // Unlike execvp, execve never retries an unrecognized file via /bin/sh.
        unsafe { libc::execve(self.path.as_ptr(), argv.as_ptr(), env.as_ptr()) };
        io::Error::last_os_error()
    }
}

fn validate_vt() -> Result<()> {
    validate_terminal(false).map(|_| ())
}

// Return whether this is a Linux virtual console rather than a PTY.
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

struct Terminal(Option<libc::termios>);

impl Terminal {
    fn enter() -> Result<Self> {
        let mut saved = unsafe { std::mem::zeroed() };
        check(unsafe { libc::tcgetattr(0, &mut saved) })?;
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        check(unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &raw) })?;
        Ok(Self(Some(saved)))
    }

    fn restore(&mut self) -> io::Result<()> {
        if let Some(saved) = self.0.as_ref() {
            check(unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, saved) })?;
            self.0 = None;
        }
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.restore();
        let _ = reset_display();
    }
}

fn reset_display() -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(b"\x1b[0m\x1b[?25h")?;
    out.flush()
}

fn preview(passive: bool, raw_term: bool) -> Result<()> {
    let vt = validate_terminal(true)?;
    let mut receiver = passive
        .then(|| display::Display::bind(display::Mode::PassivePreview))
        .transpose()?;
    let mut term_receiver = raw_term
        .then(|| term::TermReceiver::bind(true))
        .transpose()?;
    let mut sharing = (!passive && !raw_term)
        .then(|| share::Share::bind(share::Screen::Preview))
        .transpose()?;
    let mut terminal = Terminal::enter()?;
    // Linux VTs do not provide an alternate screen. Clear the preview on exit
    // there; on a PTY ask the emulator to preserve the original screen.
    let display = PreviewDisplay { vt };
    if !vt {
        display.write(b"\x1b[?1049h")?;
    }
    if let Some(receiver) = &mut receiver {
        passive_loop(receiver, true, || false)?;
    } else if let Some(term_receiver) = &mut term_receiver {
        display.waiting_term()?;
        let mut bytes = [0; 256];
        loop {
            let keys = poll_tty(0, Some(term_receiver.poll_fd()), &mut bytes)?;
            if keys.contains(&3) {
                break;
            }
            if keys.contains(&0x1b) {
                if term_receiver.connected() {
                    term_receiver.detach();
                    let mut out = io::stdout().lock();
                    term::reset_vt(&mut out, vt)?;
                    display.waiting_term()?;
                    continue;
                }
                break;
            }
            let mut out = io::stdout().lock();
            if term_receiver.tick(0, &mut out)? == term::TermEvent::Disconnected {
                term::reset_vt(&mut out, vt)?;
                drop(out);
                display.waiting_term()?;
            }
        }
    } else if let Some(sharing) = &mut sharing {
        display.waiting()?;
        let mut bytes = [0; 256];
        loop {
            let keys = read_keys(0, &mut bytes)?;
            if keys.contains(&3) || (!sharing.engaged() && keys.contains(&0x1b)) {
                break;
            }
            if update_share(sharing, 0, true, keys)? && !sharing.engaged() {
                display.waiting()?;
            }
        }
    }
    drop(display);
    terminal.restore()?;
    Ok(())
}

struct PreviewDisplay {
    vt: bool,
}

impl PreviewDisplay {
    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    }

    fn waiting(&self) -> io::Result<()> {
        self.write(
            b"\x1b[0m\x1b[2J\x1b[H\x1b[?25lCONSOLE SHARING PREVIEW\r\n\
                     Waiting for share-send.\r\nEsc or Ctrl-C: exit\r\n",
        )
    }

    fn waiting_term(&self) -> io::Result<()> {
        self.write(
            b"\x1b[0m\x1b[2J\x1b[H\x1b[?25lCONSOLE TERM PREVIEW (RAW VT)\r\n\
                     Waiting for lock-console term --preview / tmux-deck.\r\n\
                     Esc: detach/exit   Ctrl-C: exit\r\n",
        )
    }
}

impl Drop for PreviewDisplay {
    fn drop(&mut self) {
        let leave = if self.vt {
            "\x1b[2J\x1b[H"
        } else {
            "\x1b[?1049l"
        };
        let _ = self.write(format!("{leave}\x1b[0m\x1b[?25h").as_bytes());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Shell,
    Graphics,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Shell => "Shell",
            Self::Graphics => "Start graphics",
        }
    }
}

struct Menu<'a> {
    actions: &'a [Action],
    selected: usize,
    blank: bool,
    auth: Option<LocalAuth>,
}

impl<'a> Menu<'a> {
    fn new(actions: &'a [Action]) -> Self {
        Self {
            actions,
            selected: 0,
            blank: false,
            auth: None,
        }
    }

    fn input(&mut self, bytes: &[u8]) -> Approval {
        if self.blank {
            self.blank = false;
            return Approval::Redraw;
        }
        let old = self.selected;
        for _ in bytes.iter().filter(|&&byte| byte == b'\t') {
            self.selected = (self.selected + 1) % self.actions.len();
        }
        let auth_result = self
            .auth
            .as_mut()
            .map_or(Approval::Unchanged, |auth| auth.input(bytes));
        if auth_result == Approval::Accepted {
            return Approval::Accepted;
        }
        if auth_result == Approval::Redraw || old != self.selected {
            Approval::Redraw
        } else {
            Approval::Unchanged
        }
    }

    fn selected(&self) -> Action {
        self.actions[self.selected]
    }
}

fn draw(menu: Option<&Menu<'_>>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let (ssh_hint, ip_lines) = if menu.is_some() {
        (
            lock_common::status::ssh_unlock_hint(),
            lock_common::status::interface_addr_lines(),
        )
    } else {
        (String::new(), Vec::new())
    };
    render(&mut out, menu, &ssh_hint, &ip_lines)?;
    out.flush()
}

fn passive_loop(
    receiver: &mut display::Display,
    preview: bool,
    mut approved: impl FnMut() -> bool,
) -> Result<bool> {
    let mut bytes = [0; 256];
    let mut previous_size = None;
    let mut dirty = true;
    loop {
        ensure!(!STOP.load(Ordering::Relaxed), "console lock stopped");
        let keys = read_keys(0, &mut bytes)?;
        if approved() {
            return Ok(true);
        }
        if keys.contains(&0x1b) || (preview && keys.contains(&3)) {
            check(unsafe { libc::tcflush(0, libc::TCIFLUSH) })?;
            return Ok(false);
        }
        match receiver.poll(Instant::now()) {
            display::Update::Close => return Ok(false),
            display::Update::Redraw => dirty = true,
            display::Update::Unchanged => {}
        }
        let size = share::dimensions(0);
        if dirty || size != previous_size {
            let mut out = io::stdout().lock();
            render_passive(&mut out, receiver, size, preview)?;
            out.flush()?;
            dirty = false;
            previous_size = size;
        }
    }
}

fn render_passive(
    mut out: impl Write,
    receiver: &display::Display,
    size: Option<(usize, usize)>,
    preview: bool,
) -> io::Result<()> {
    write!(out, "{CLEAR}\x1b[?25l")?;
    let Some((rows, cols)) = size else {
        return out.write_all(if preview { b"PREVIEW" } else { b"LOCKED" });
    };
    let mut row = |n, text: &str| {
        // All rows are ASCII. Only local cursor positioning reaches the VT,
        // and the last column is left unused to avoid wrapping.
        write!(out, "\x1b[{n};1H")?;
        out.write_all(&text.as_bytes()[..text.len().min(cols - 1)])
    };
    row(
        1,
        if preview {
            "PREVIEW | READ-ONLY DISPLAY | Esc: exit"
        } else {
            "LOCKED | READ-ONLY DISPLAY | Esc: back"
        },
    )?;
    row(
        2,
        if receiver.connected() {
            "Connected | remote text below"
        } else {
            "Waiting for SSH sender"
        },
    )?;
    let url = receiver.url.as_bytes().chunks(cols - 1);
    let count = url.len().min(4).min(rows - 3);
    for (index, part) in url.take(count).enumerate() {
        // The receiver only advertises ASCII paths.
        row(index + 3, std::str::from_utf8(part).unwrap_or_default())?;
    }
    for (index, line) in receiver.text.split('\n').take(rows - count - 2).enumerate() {
        row(index + count + 3, line)?;
    }
    Ok(())
}

fn render(
    mut out: impl Write,
    menu: Option<&Menu<'_>>,
    ssh_hint: &str,
    ip_lines: &[String],
) -> io::Result<()> {
    write!(out, "{CLEAR}\x1b[?25l")?;
    if let Some(menu) = menu {
        out.write_all(b"CONSOLE LOCKED\r\n")?;
        if let Some(auth) = &menu.auth {
            out.write_all(b"Remote approval or local PIN/OCRA\r\n")?;
            if let Some(challenge) = auth.challenge() {
                write!(out, "{challenge}\r\n")?;
            }
            write!(out, "{}\r\n", auth.prompt())?;
        } else {
            out.write_all(b"Waiting for remote approval. No local password prompt.\r\n")?;
        }
        write!(out, "Unlock over SSH: {ssh_hint}\r\n")?;
        if ip_lines.is_empty() {
            out.write_all(b"IP: unavailable\r\n")?;
        } else {
            out.write_all(b"IP:\r\n")?;
            for line in ip_lines {
                write!(out, "  {line}\r\n")?;
            }
        }
        out.write_all(b"\r\nAfter approval:\r\n")?;
        for (index, action) in menu.actions.iter().enumerate() {
            let marker = if index == menu.selected { '>' } else { ' ' };
            write!(out, "{marker} {}\r\n", action.label())?;
        }
        if menu.actions.len() > 1 {
            out.write_all(b"\r\nTab: change selection\r\n")?;
        }
    }
    Ok(())
}

fn update_share(
    share: &mut share::Share,
    fd: libc::c_int,
    awake: bool,
    keys: &[u8],
) -> Result<bool> {
    let was_engaged = share.engaged();
    if !keys.is_empty() && was_engaged && share.accepts_keys(fd) {
        share.keys(keys);
    }
    let changed = share.tick(fd, awake);
    if changed {
        if !was_engaged || !share.engaged() {
            check(unsafe { libc::tcflush(fd, libc::TCIFLUSH) })?;
        }
        if share.engaged() {
            share.draw()?;
        }
    }
    Ok(changed)
}

fn poll_tty<'a>(
    fd: libc::c_int,
    extra_fd: Option<libc::c_int>,
    bytes: &'a mut [u8],
) -> Result<&'a [u8]> {
    let mut fds = [
        libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: extra_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let count = if extra_fd.is_some() { 2 } else { 1 };
    if unsafe { libc::poll(fds.as_mut_ptr(), count, 30) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(&[]);
        }
        return Err(error.into());
    }
    ensure!(
        fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0,
        "console disconnected"
    );
    if fds[0].revents & libc::POLLIN == 0 {
        return Ok(&[]);
    }
    let read = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
    if read < 0 {
        return Err(io::Error::last_os_error()).context("read console");
    }
    ensure!(read != 0, "console EOF");
    Ok(&bytes[..read as usize])
}

fn wait_for_approval(
    fd: libc::c_int,
    idle: Duration,
    menu: &mut Menu<'_>,
    mut redraw: impl FnMut(Option<&Menu<'_>>) -> io::Result<()>,
    mut approved: impl FnMut() -> bool,
    mut sharing: Option<&mut share::Share>,
    mut term_receiver: Option<&mut term::TermReceiver>,
) -> Result<Action> {
    let mut backlight = if idle.is_zero() {
        None
    } else {
        backlight::Backlight::open(fd)
    };
    let mut last_input = Instant::now();
    loop {
        ensure!(!STOP.load(Ordering::Relaxed), "console lock stopped");
        if let Some(backlight) = &mut backlight {
            backlight
                .restore_on_switch(fd)
                .context("restore backlight after VT switch")?;
        }
        // Check terminal errors before processing socket approval in each tick.
        let mut bytes = Zeroizing::new([0u8; 256]);
        let extra_fd = term_receiver.as_ref().map(|t| t.poll_fd());
        let keys = poll_tty(fd, extra_fd, &mut bytes[..])?;
        if !keys.is_empty() {
            last_input = Instant::now();
            if term_receiver.as_ref().is_some_and(|t| t.connected()) {
                if keys.contains(&0x1b) {
                    if let Some(t) = term_receiver.as_mut() {
                        t.detach();
                    }
                    check(unsafe { libc::tcflush(fd, libc::TCIFLUSH) })?;
                    let mut out = io::stdout().lock();
                    let _ = term::reset_vt(&mut out, true);
                    drop(out);
                    redraw(Some(menu))?;
                }
            } else {
                if menu.blank {
                    if let Some(backlight) = &mut backlight {
                        backlight.restore().context("restore backlight on input")?;
                    }
                    check(unsafe { libc::tcflush(fd, libc::TCIFLUSH) })?;
                }
                if !sharing.as_ref().is_some_and(|share| share.engaged()) {
                    match menu.input(keys) {
                        Approval::Accepted => return Ok(menu.selected()),
                        Approval::Redraw => redraw(Some(menu))?,
                        Approval::Unchanged => {}
                    }
                }
            }
        }
        if approved() {
            if let Some(t) = term_receiver.as_mut() {
                if t.connected() {
                    t.detach();
                    let mut out = io::stdout().lock();
                    let _ = term::reset_vt(&mut out, true);
                }
            }
            if let Some(auth) = &mut menu.auth {
                auth.reset_throttle();
            }
            return Ok(menu.selected());
        }
        if let Some(t) = term_receiver.as_mut() {
            let mut out = io::stdout().lock();
            let event = t.tick(fd, &mut out)?;
            drop(out);
            match event {
                term::TermEvent::Connected => {
                    if let Some(auth) = &mut menu.auth {
                        auth.clear();
                    }
                    if menu.blank {
                        if let Some(backlight) = &mut backlight {
                            backlight
                                .restore()
                                .context("restore backlight for console term")?;
                        }
                        menu.blank = false;
                    }
                    last_input = Instant::now();
                    continue;
                }
                term::TermEvent::Active => {
                    last_input = Instant::now();
                    continue;
                }
                term::TermEvent::Disconnected => {
                    check(unsafe { libc::tcflush(fd, libc::TCIFLUSH) })?;
                    let mut out = io::stdout().lock();
                    let _ = term::reset_vt(&mut out, true);
                    drop(out);
                    last_input = Instant::now();
                    menu.blank = false;
                    redraw(Some(menu))?;
                }
                term::TermEvent::Idle => {}
            }
        }
        if let Some(auth) = &mut menu.auth {
            match auth.poll() {
                Approval::Accepted => return Ok(menu.selected()),
                Approval::Redraw
                    if !menu.blank && !sharing.as_ref().is_some_and(|share| share.engaged()) =>
                {
                    redraw(Some(menu))?;
                }
                _ => {}
            }
        }
        if let Some(share) = sharing.as_mut() {
            if update_share(share, fd, !menu.blank, keys)? {
                if let Some(auth) = &mut menu.auth {
                    auth.clear();
                }
                last_input = Instant::now();
                menu.blank = false;
                if !share.engaged() {
                    redraw(Some(menu))?;
                }
            }
            if share.engaged() {
                continue;
            }
        }
        if !menu.blank && !idle.is_zero() && last_input.elapsed() >= idle {
            if let Some(auth) = &mut menu.auth {
                auth.clear();
            }
            redraw(None)?;
            menu.blank = true;
            if let Some(backlight) = &mut backlight {
                if let Err(error) = backlight.blank(fd) {
                    lock_common::log_error!("Could not turn off console backlight: {error}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::AsRawFd, unix::net::UnixStream};

    #[test]
    fn approval_is_required_even_with_keyboard_input() {
        let (input, mut keyboard) = UnixStream::pair().unwrap();
        keyboard.write_all(b"not a credential\n").unwrap();
        let mut checks = 0;
        let mut menu = Menu::new(&[Action::Shell, Action::Graphics]);
        let action = wait_for_approval(
            input.as_raw_fd(),
            Duration::ZERO,
            &mut menu,
            |_| Ok(()),
            || {
                checks += 1;
                if checks == 1 {
                    keyboard.write_all(b"\t\n").unwrap();
                    false
                } else {
                    true
                }
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(checks, 2);
        assert_eq!(action, Action::Graphics);
    }

    #[test]
    fn waking_only_redraws_and_keeps_selection() {
        let mut menu = Menu::new(&[Action::Shell, Action::Graphics]);
        assert_eq!(menu.selected(), Action::Shell);
        menu.blank = true;
        assert_eq!(menu.input(b"\t\n\t"), Approval::Redraw);
        assert_eq!(menu.selected(), Action::Shell);
        assert_eq!(menu.input(b"\t"), Approval::Redraw);
        menu.blank = true;
        assert_eq!(menu.input(b"\t"), Approval::Redraw);
        assert_eq!(menu.selected(), Action::Graphics);
        assert_eq!(menu.input(b"\t"), Approval::Redraw);
        assert_eq!(menu.selected(), Action::Shell);
    }

    #[test]
    fn locked_render_includes_ips_and_only_available_actions() {
        let ips = vec![
            "br-lan: 192.0.2.1".to_string(),
            "br-lan: fe80::1".to_string(),
        ];
        let mut output = Vec::new();
        render(
            &mut output,
            Some(&Menu::new(&[Action::Shell])),
            "ssh system@host6 unlock",
            &ips,
        )
        .unwrap();
        let screen = String::from_utf8(output).unwrap();
        assert!(screen.contains("Unlock over SSH: ssh system@host6 unlock\r\n"));
        assert!(screen.contains(
            "IP:\r\n  br-lan: 192.0.2.1\r\n  br-lan: fe80::1\r\n\r\nAfter approval:\r\n> Shell\r\n"
        ));
        assert!(!screen.contains("Start graphics"));
        assert!(!screen.contains("Tab:"));

        let mut menu = Menu::new(&[Action::Shell, Action::Graphics]);
        menu.input(b"\t");
        let mut output = Vec::new();
        render(&mut output, Some(&menu), "ssh system@host6 unlock", &[]).unwrap();
        let screen = String::from_utf8(output).unwrap();
        assert!(screen.contains("IP: unavailable\r\n\r\nAfter approval:\r\n"));
        assert!(screen.contains("  Shell\r\n> Start graphics\r\n\r\nTab:"));

        let mut output = Vec::new();
        render(&mut output, None, "ssh system@host6 unlock", &ips).unwrap();
        assert_eq!(output, format!("{CLEAR}\x1b[?25l").as_bytes());
    }

    #[test]
    fn terminal_disconnect_wins_over_approval() {
        let (input, keyboard) = UnixStream::pair().unwrap();
        drop(keyboard);
        let error = wait_for_approval(
            input.as_raw_fd(),
            Duration::ZERO,
            &mut Menu::new(&[Action::Shell]),
            |_| Ok(()),
            || panic!("must not process approval after terminal disconnect"),
            None,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("console "));
    }

    #[test]
    fn terminal_eof_wins_over_approval() {
        let (input, keyboard) = UnixStream::pair().unwrap();
        keyboard.shutdown(std::net::Shutdown::Write).unwrap();
        let error = wait_for_approval(
            input.as_raw_fd(),
            Duration::ZERO,
            &mut Menu::new(&[Action::Shell]),
            |_| Ok(()),
            || panic!("must not process approval after EOF"),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "console EOF");
    }
}
