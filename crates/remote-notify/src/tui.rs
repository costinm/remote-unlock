//! Interactive console TUI (`remote-notify tui`) with switchable Mail and
//! Chat views over the Maildir inbox + optional live daemon subscription.

use crate::{
    control, format_short_time,
    inbox::Inbox,
    json::{self, JsonValue},
    now_secs, sanitize_single_line, sanitize_terminal_text, truncate_chars, wrap_lines,
    StoredMessage, Urgency,
};
use anyhow::{bail, Context, Result};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

static RESIZED: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    RESIZED.store(true, Ordering::Relaxed);
}

extern "C" fn on_term(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Mail,
    Chat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatFocus {
    Channels,
    Messages,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelInfo {
    pub name: String,
    pub total: usize,
    pub unread: usize,
    pub latest_ts: u64,
}

pub struct TuiOptions {
    pub inbox_dir: PathBuf,
    pub initial_view: ViewMode,
    pub unread_only: bool,
    pub as_locked_display: bool,
}

pub struct TuiState {
    pub view: ViewMode,
    pub focus: ChatFocus,
    pub unread_only: bool,
    pub search_query: String,
    pub search_input: Option<String>,
    pub all_messages: Vec<StoredMessage>,
    pub selected_mail: usize,
    pub selected_channel: usize,
    pub selected_chat_msg: usize,
    pub detail_scroll: usize,
    pub status_line: String,
    pub connected_daemon: bool,
}

impl TuiState {
    pub fn new(view: ViewMode, unread_only: bool, connected_daemon: bool) -> Self {
        Self {
            view,
            focus: ChatFocus::Channels,
            unread_only,
            search_query: String::new(),
            search_input: None,
            all_messages: Vec::new(),
            selected_mail: 0,
            selected_channel: 0,
            selected_chat_msg: 0,
            detail_scroll: 0,
            status_line: String::new(),
            connected_daemon,
        }
    }

    pub fn filtered_messages(&self) -> Vec<&StoredMessage> {
        let q = self.search_query.trim().to_ascii_lowercase();
        self.all_messages
            .iter()
            .filter(|m| !self.unread_only || !m.read)
            .filter(|m| {
                if q.is_empty() {
                    return true;
                }
                m.summary.to_ascii_lowercase().contains(&q)
                    || m.body.to_ascii_lowercase().contains(&q)
                    || m.app_name.to_ascii_lowercase().contains(&q)
                    || m.channel.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn channels(&self) -> Vec<ChannelInfo> {
        let mut map: BTreeMap<String, ChannelInfo> = BTreeMap::new();
        for msg in self.filtered_messages() {
            let entry = map
                .entry(msg.channel.clone())
                .or_insert_with(|| ChannelInfo {
                    name: msg.channel.clone(),
                    total: 0,
                    unread: 0,
                    latest_ts: msg.timestamp_secs,
                });
            entry.total += 1;
            if !msg.read {
                entry.unread += 1;
            }
            entry.latest_ts = entry.latest_ts.max(msg.timestamp_secs);
        }
        let mut channels: Vec<ChannelInfo> = map.into_values().collect();
        channels.sort_by(|a, b| {
            b.latest_ts
                .cmp(&a.latest_ts)
                .then_with(|| a.name.cmp(&b.name))
        });
        channels
    }

    /// Returns chronological (oldest -> newest) messages for the currently selected channel.
    pub fn current_channel_messages(&self, channels: &[ChannelInfo]) -> Vec<&StoredMessage> {
        let Some(ch) = channels.get(self.selected_channel) else {
            return Vec::new();
        };
        let mut msgs: Vec<&StoredMessage> = self
            .filtered_messages()
            .into_iter()
            .filter(|m| m.channel == ch.name)
            .collect();
        msgs.sort_by(|a, b| a.timestamp_secs.cmp(&b.timestamp_secs).then_with(|| a.id.cmp(&b.id)));
        msgs
    }

    pub fn current_message(&self) -> Option<&StoredMessage> {
        match self.view {
            ViewMode::Mail => self.filtered_messages().get(self.selected_mail).copied(),
            ViewMode::Chat => {
                let channels = self.channels();
                self.current_channel_messages(&channels)
                    .get(self.selected_chat_msg)
                    .copied()
            }
        }
    }

    pub fn clamp_selection(&mut self) {
        let mail_len = self.filtered_messages().len();
        if mail_len == 0 {
            self.selected_mail = 0;
        } else if self.selected_mail >= mail_len {
            self.selected_mail = mail_len - 1;
        }

        let channels = self.channels();
        if channels.is_empty() {
            self.selected_channel = 0;
            self.selected_chat_msg = 0;
        } else {
            if self.selected_channel >= channels.len() {
                self.selected_channel = channels.len() - 1;
            }
            let chat_len = self.current_channel_messages(&channels).len();
            if chat_len == 0 {
                self.selected_chat_msg = 0;
            } else if self.selected_chat_msg >= chat_len {
                self.selected_chat_msg = chat_len - 1;
            }
        }
    }
}

struct TerminalGuard {
    fd: libc::c_int,
    orig: libc::termios,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let fd = io::stdin().as_raw_fd();
        if unsafe { libc::isatty(fd) } != 1 {
            bail!("remote-notify tui requires an interactive terminal");
        }
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(io::Error::last_os_error()).context("tcgetattr");
        }
        let mut raw = orig;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error()).context("tcsetattr raw");
        }
        let mut stdout = io::stdout();
        stdout.write_all(b"\x1b[?1049h\x1b[?25l")?;
        stdout.flush()?;
        Ok(Self { fd, orig })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = io::stdout().write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
        unsafe { libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.orig) };
    }
}

fn install_tui_signals() -> io::Result<()> {
    RESIZED.store(false, Ordering::Relaxed);
    INTERRUPTED.store(false, Ordering::Relaxed);
    let mut act_winch: libc::sigaction = unsafe { std::mem::zeroed() };
    act_winch.sa_sigaction = on_winch as *const () as usize;
    let mut act_term: libc::sigaction = unsafe { std::mem::zeroed() };
    act_term.sa_sigaction = on_term as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut act_winch.sa_mask);
        libc::sigemptyset(&mut act_term.sa_mask);
        libc::sigaction(libc::SIGWINCH, &act_winch, std::ptr::null_mut());
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(sig, &act_term, std::ptr::null_mut());
        }
    }
    Ok(())
}

fn term_size(fd: libc::c_int) -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_row > 0 && ws.ws_col > 0
    {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80)
    }
}

pub fn run(opts: TuiOptions) -> Result<()> {
    let inbox = Inbox::open(opts.inbox_dir)?;
    let _guard = TerminalGuard::enter()?;
    install_tui_signals()?;

    let mut sub_stream: Option<UnixStream> = control::subscribe(None, opts.as_locked_display).ok();
    let mut state = TuiState::new(opts.initial_view, opts.unread_only, sub_stream.is_some());
    state.all_messages = inbox.list(false)?;
    if !state.channels().is_empty() {
        let chs = state.channels();
        let len = state.current_channel_messages(&chs).len();
        state.selected_chat_msg = len.saturating_sub(1);
    }

    let stdin_fd = io::stdin().as_raw_fd();
    let mut stdout = io::stdout();
    let mut dirty = true;
    let mut last_poll_reload = Instant::now();
    let mut sub_buf = [0u8; 1024];

    while !INTERRUPTED.load(Ordering::Relaxed) {
        if RESIZED.swap(false, Ordering::Relaxed) {
            dirty = true;
        }
        if dirty {
            let (rows, cols) = term_size(stdin_fd);
            let frame = render_screen(&state, rows, cols, now_secs());
            stdout.write_all(frame.as_bytes())?;
            stdout.flush()?;
            dirty = false;
        }

        let mut fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sub_stream.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if sub_stream.is_some() { 2 } else { 1 };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, 500) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err.into());
            }
            continue;
        }

        if let Some(stream) = &mut sub_stream {
            if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut reload = false;
                let mut dead = false;
                loop {
                    match stream.read(&mut sub_buf) {
                        Ok(0) => {
                            dead = true;
                            break;
                        }
                        Ok(n) if n > 0 => reload = true,
                        Ok(_) => break,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            dead = true;
                            break;
                        }
                    }
                }
                if dead {
                    sub_stream = None;
                    state.connected_daemon = false;
                    dirty = true;
                }
                if reload {
                    state.all_messages = inbox.list(false)?;
                    state.clamp_selection();
                    dirty = true;
                }
            }
        } else if last_poll_reload.elapsed() >= Duration::from_secs(2) {
            last_poll_reload = Instant::now();
            let refreshed = inbox.list(false)?;
            if refreshed != state.all_messages {
                state.all_messages = refreshed;
                state.clamp_selection();
                dirty = true;
            }
            if let Ok(s) = control::subscribe(None, opts.as_locked_display) {
                sub_stream = Some(s);
                state.connected_daemon = true;
                dirty = true;
            }
        }

        if fds[0].revents & libc::POLLIN != 0 {
            let mut key_buf = [0u8; 32];
            let n = unsafe { libc::read(stdin_fd, key_buf.as_mut_ptr().cast(), key_buf.len()) };
            if n > 0 {
                if handle_keys(&mut state, &inbox, &key_buf[..n as usize])? {
                    break;
                }
                dirty = true;
            }
        }
    }

    Ok(())
}

fn handle_keys(state: &mut TuiState, inbox: &Inbox, bytes: &[u8]) -> Result<bool> {
    if let Some(mut input) = state.search_input.take() {
        for &b in bytes {
            match b {
                0x03 => return Ok(true),
                b'\r' | b'\n' => {
                    state.search_query = input;
                    state.selected_mail = 0;
                    state.detail_scroll = 0;
                    state.clamp_selection();
                    return Ok(false);
                }
                0x1b => {
                    state.search_query.clear();
                    state.clamp_selection();
                    return Ok(false);
                }
                0x7f | 0x08 => {
                    input.pop();
                }
                b if (0x20..=0x7e).contains(&b) => {
                    input.push(b as char);
                }
                _ => {}
            }
        }
        state.search_input = Some(input);
        return Ok(false);
    }

    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 2 < bytes.len() && bytes[i + 1] == b'[' {
            match bytes[i + 2] {
                b'A' => move_up(state),
                b'B' => move_down(state),
                b'C' => {
                    if state.view == ViewMode::Chat {
                        state.focus = ChatFocus::Messages;
                    }
                }
                b'D' => {
                    if state.view == ViewMode::Chat {
                        state.focus = ChatFocus::Channels;
                    }
                }
                b'5' if i + 3 < bytes.len() && bytes[i + 3] == b'~' => {
                    state.detail_scroll = state.detail_scroll.saturating_sub(5);
                    i += 4;
                    continue;
                }
                b'6' if i + 3 < bytes.len() && bytes[i + 3] == b'~' => {
                    state.detail_scroll = state.detail_scroll.saturating_add(5);
                    i += 4;
                    continue;
                }
                _ => {}
            }
            i += 3;
            continue;
        }

        match bytes[i] {
            0x03 | b'q' => return Ok(true),
            b'v' | b'\t' => {
                state.view = match state.view {
                    ViewMode::Mail => ViewMode::Chat,
                    ViewMode::Chat => ViewMode::Mail,
                };
                state.detail_scroll = 0;
                state.clamp_selection();
            }
            b'j' => move_down(state),
            b'k' => move_up(state),
            b'J' => state.detail_scroll = state.detail_scroll.saturating_add(3),
            b'K' => state.detail_scroll = state.detail_scroll.saturating_sub(3),
            b'h' => {
                if state.view == ViewMode::Chat {
                    state.focus = ChatFocus::Channels;
                }
            }
            b'l' => {
                if state.view == ViewMode::Chat {
                    state.focus = ChatFocus::Messages;
                }
            }
            b'u' => {
                state.unread_only = !state.unread_only;
                state.clamp_selection();
            }
            b'/' => {
                state.search_input = Some(state.search_query.clone());
                return Ok(false);
            }
            b'r' => {
                state.all_messages = inbox.list(false)?;
                state.clamp_selection();
                state.status_line = "Refreshed".into();
            }
            b'\r' | b'\n' | b' ' => {
                if let Some(msg) = state.current_message().cloned() {
                    if !msg.read {
                        apply_read(state, inbox, msg.id)?;
                    }
                }
            }
            b'm' => {
                if let Some(msg) = state.current_message().cloned() {
                    if msg.read {
                        apply_unread(state, inbox, msg.id)?;
                    } else {
                        apply_read(state, inbox, msg.id)?;
                    }
                }
            }
            b'M' => {
                match state.view {
                    ViewMode::Mail => {
                        if state.connected_daemon {
                            let _ = control::call(
                                None,
                                "notify.read",
                                &json::obj(vec![("id", JsonValue::Int(0))]),
                            );
                        } else {
                            inbox.mark_all_read(None)?;
                        }
                    }
                    ViewMode::Chat => {
                        let channels = state.channels();
                        if let Some(ch) = channels.get(state.selected_channel) {
                            inbox.mark_all_read(Some(&ch.name))?;
                            if state.connected_daemon {
                                // Trigger status/display sync via socket if available.
                                let _ = control::call(None, "notify.status", &json::obj(vec![]));
                            }
                        }
                    }
                }
                state.all_messages = inbox.list(false)?;
                state.clamp_selection();
                state.status_line = "Marked read".into();
            }
            b'a' => {
                if let Some(msg) = state.current_message().cloned() {
                    if state.connected_daemon
                        && control::call(
                            None,
                            "notify.archive",
                            &json::obj(vec![("id", JsonValue::Int(i64::from(msg.id)))]),
                        )
                        .is_ok()
                    {
                    } else {
                        inbox.archive(msg.id)?;
                    }
                    state.all_messages = inbox.list(false)?;
                    state.clamp_selection();
                    state.status_line = format!("Archived #{}", msg.id);
                }
            }
            b'd' => {
                if let Some(msg) = state.current_message().cloned() {
                    if state.connected_daemon
                        && control::call(
                            None,
                            "notify.delete",
                            &json::obj(vec![("id", JsonValue::Int(i64::from(msg.id)))]),
                        )
                        .is_ok()
                    {
                    } else {
                        inbox.delete(msg.id)?;
                    }
                    state.all_messages = inbox.list(false)?;
                    state.clamp_selection();
                    state.status_line = format!("Deleted #{}", msg.id);
                }
            }
            d @ b'1'..=b'9' => {
                let idx = (d - b'1') as usize;
                if let Some(msg) = state.current_message().cloned() {
                    if let Some(action) = msg.actions.get(idx) {
                        if state.connected_daemon {
                            let params = json::obj(vec![
                                ("id", JsonValue::Int(i64::from(msg.id))),
                                ("key", JsonValue::Str(action.key.clone())),
                            ]);
                            match control::call(None, "notify.action", &params) {
                                Ok(_) => {
                                    state.status_line = format!("Invoked '{}'", action.label);
                                    state.all_messages = inbox.list(false)?;
                                    state.clamp_selection();
                                }
                                Err(e) => {
                                    state.status_line = format!("Action error: {e}");
                                }
                            }
                        } else {
                            state.status_line = "Daemon offline: cannot invoke D-Bus action".into();
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(false)
}

fn apply_read(state: &mut TuiState, inbox: &Inbox, id: u32) -> Result<()> {
    if state.connected_daemon
        && control::call(
            None,
            "notify.read",
            &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
        )
        .is_ok()
    {
    } else {
        inbox.mark_read(id)?;
    }
    state.all_messages = inbox.list(false)?;
    state.clamp_selection();
    Ok(())
}

fn apply_unread(state: &mut TuiState, inbox: &Inbox, id: u32) -> Result<()> {
    if state.connected_daemon
        && control::call(
            None,
            "notify.unread",
            &json::obj(vec![("id", JsonValue::Int(i64::from(id)))]),
        )
        .is_ok()
    {
    } else {
        inbox.mark_unread(id)?;
    }
    state.all_messages = inbox.list(false)?;
    state.clamp_selection();
    Ok(())
}

fn move_down(state: &mut TuiState) {
    state.detail_scroll = 0;
    match state.view {
        ViewMode::Mail => {
            let len = state.filtered_messages().len();
            if state.selected_mail + 1 < len {
                state.selected_mail += 1;
            }
        }
        ViewMode::Chat => {
            let channels = state.channels();
            match state.focus {
                ChatFocus::Channels => {
                    if state.selected_channel + 1 < channels.len() {
                        state.selected_channel += 1;
                        let msgs = state.current_channel_messages(&channels);
                        state.selected_chat_msg = msgs.len().saturating_sub(1);
                    }
                }
                ChatFocus::Messages => {
                    let len = state.current_channel_messages(&channels).len();
                    if state.selected_chat_msg + 1 < len {
                        state.selected_chat_msg += 1;
                    }
                }
            }
        }
    }
}

fn move_up(state: &mut TuiState) {
    state.detail_scroll = 0;
    match state.view {
        ViewMode::Mail => {
            state.selected_mail = state.selected_mail.saturating_sub(1);
        }
        ViewMode::Chat => match state.focus {
            ChatFocus::Channels => {
                if state.selected_channel > 0 {
                    state.selected_channel -= 1;
                    let channels = state.channels();
                    let msgs = state.current_channel_messages(&channels);
                    state.selected_chat_msg = msgs.len().saturating_sub(1);
                }
            }
            ChatFocus::Messages => {
                state.selected_chat_msg = state.selected_chat_msg.saturating_sub(1);
            }
        },
    }
}

/// Renders one complete ANSI frame for the given terminal dimensions.
pub fn render_screen(state: &TuiState, rows: u16, cols: u16, now: u64) -> String {
    let rows = rows.max(8) as usize;
    let cols = cols.max(30) as usize;
    let mut out = String::from("\x1b[0m\x1b[2J\x1b[H");

    let unread = state.all_messages.iter().filter(|m| !m.read).count();
    let total = state.all_messages.len();
    let mode_label = match state.view {
        ViewMode::Mail => "MAIL",
        ViewMode::Chat => "CHAT",
    };
    let filter_tag = if state.unread_only { " [UNREAD]" } else { "" };
    let search_tag = if let Some(input) = &state.search_input {
        format!(" /{input}_")
    } else if !state.search_query.is_empty() {
        format!(" /{}", state.search_query)
    } else {
        String::new()
    };
    let daemon_tag = if state.connected_daemon { "live" } else { "offline" };
    let header = truncate_chars(
        &format!(
            " remote-notify [{mode_label}] | {unread} unread / {total} total{filter_tag}{search_tag} | {daemon_tag} "
        ),
        cols,
    );
    out.push_str(&format!("\x1b[1;37;44m{header:<cols$}\x1b[0m"));

    let body_rows = rows.saturating_sub(2);
    match state.view {
        ViewMode::Mail => render_mail_view(state, &mut out, body_rows, cols, now),
        ViewMode::Chat => render_chat_view(state, &mut out, body_rows, cols, now),
    }

    let footer_text = if !state.status_line.is_empty() {
        format!(
            "{} | v:view u:unread /:find m:read M:all a:arch d:del q:quit",
            sanitize_single_line(&state.status_line)
        )
    } else {
        "v:view  u:unread  /:search  j/k:nav  m:read  M:all  a:archive  d:del  1-9:act  q:quit"
            .to_string()
    };
    let footer = truncate_chars(&footer_text, cols);
    out.push_str(&format!(
        "\x1b[{};1H\x1b[30;47m{footer:<cols$}\x1b[0m",
        rows
    ));
    out
}

fn render_mail_view(
    state: &TuiState,
    out: &mut String,
    body_rows: usize,
    cols: usize,
    now: u64,
) {
    let msgs = state.filtered_messages();
    if cols >= 100 {
        let left_w = (cols * 45 / 100).clamp(32, 64);
        let right_w = cols.saturating_sub(left_w + 3);
        let list_lines = format_mail_list(&msgs, state.selected_mail, body_rows, left_w, now);
        let detail_lines =
            format_detail_lines(msgs.get(state.selected_mail).copied(), right_w, body_rows, state.detail_scroll);

        for r in 0..body_rows {
            let left = list_lines.get(r).map(String::as_str).unwrap_or("");
            let right = detail_lines.get(r).map(String::as_str).unwrap_or("");
            out.push_str(&format!(
                "\x1b[{};1H{left}\x1b[0m\x1b[{};{}H\x1b[90m|\x1b[0m {right}",
                r + 2,
                r + 2,
                left_w + 1
            ));
        }
    } else {
        let list_rows = (body_rows / 2).max(3);
        let detail_rows = body_rows.saturating_sub(list_rows + 1);
        let list_lines = format_mail_list(&msgs, state.selected_mail, list_rows, cols, now);
        for r in 0..list_rows {
            let line = list_lines.get(r).map(String::as_str).unwrap_or("");
            out.push_str(&format!("\x1b[{};1H{line}\x1b[0m", r + 2));
        }
        out.push_str(&format!(
            "\x1b[{};1H\x1b[36m{}\x1b[0m",
            list_rows + 2,
            "-".repeat(cols)
        ));
        let detail_lines = format_detail_lines(
            msgs.get(state.selected_mail).copied(),
            cols,
            detail_rows,
            state.detail_scroll,
        );
        for (i, line) in detail_lines.iter().enumerate() {
            out.push_str(&format!("\x1b[{};1H{line}\x1b[0m", list_rows + 3 + i));
        }
    }
}

fn format_mail_list(
    msgs: &[&StoredMessage],
    selected: usize,
    max_rows: usize,
    width: usize,
    now: u64,
) -> Vec<String> {
    if msgs.is_empty() {
        return vec!["  (no matching messages)".to_string()];
    }
    let start = if selected >= max_rows {
        selected + 1 - max_rows
    } else {
        0
    };
    let mut lines = Vec::new();
    for (idx, msg) in msgs.iter().enumerate().skip(start).take(max_rows) {
        let mark = if msg.read { " " } else { "*" };
        let ts = format_short_time(msg.timestamp_secs, now);
        let chan = truncate_chars(&sanitize_single_line(&msg.channel), 14);
        let sum_w = width.saturating_sub(28).max(6);
        let sum = truncate_chars(&sanitize_single_line(&msg.summary), sum_w);
        let text = truncate_chars(&format!("{mark}[{}] {ts:<5} {chan:<14} {sum}", msg.urgency.tag()), width);
        let prefix = if idx == selected {
            "\x1b[7;1m"
        } else if msg.urgency == Urgency::Critical {
            "\x1b[1;31m"
        } else if !msg.read {
            "\x1b[1m"
        } else {
            "\x1b[37m"
        };
        lines.push(format!("{prefix}{text:<width$}"));
    }
    lines
}

fn format_detail_lines(
    msg: Option<&StoredMessage>,
    width: usize,
    max_rows: usize,
    scroll: usize,
) -> Vec<String> {
    let Some(msg) = msg else {
        return vec!["(select a notification)".to_string()];
    };
    let mut raw_lines = Vec::new();
    raw_lines.push(format!(
        "\x1b[1m#{} [{}] {}\x1b[0m",
        msg.id,
        msg.urgency.as_str(),
        truncate_chars(&sanitize_single_line(&msg.summary), width.saturating_sub(16))
    ));
    raw_lines.push(truncate_chars(
        &format!(
            "Channel: {}  Host: {}  App: {}",
            sanitize_single_line(&msg.channel),
            sanitize_single_line(&msg.host),
            sanitize_single_line(&msg.app_name)
        ),
        width,
    ));
    if !msg.actions.is_empty() {
        let acts: Vec<String> = msg
            .actions
            .iter()
            .enumerate()
            .take(9)
            .map(|(i, a)| format!("[{}] {}", i + 1, sanitize_single_line(&a.label)))
            .collect();
        raw_lines.push(format!(
            "\x1b[33mActions: {}\x1b[0m",
            truncate_chars(&acts.join("  "), width.saturating_sub(9))
        ));
    }
    raw_lines.push("\x1b[90m".to_string() + &"-".repeat(width.min(64)) + "\x1b[0m");
    let clean_body = sanitize_terminal_text(&msg.body);
    for l in wrap_lines(&clean_body, width.max(10), 200) {
        raw_lines.push(l);
    }

    raw_lines
        .into_iter()
        .skip(scroll)
        .take(max_rows)
        .collect()
}

fn render_chat_view(
    state: &TuiState,
    out: &mut String,
    body_rows: usize,
    cols: usize,
    now: u64,
) {
    let channels = state.channels();
    let sidebar_w = (cols / 3).clamp(18, 28);
    let stream_w = cols.saturating_sub(sidebar_w + 3);

    // Sidebar lines
    let ch_start = if state.selected_channel >= body_rows {
        state.selected_channel + 1 - body_rows
    } else {
        0
    };
    let mut side_lines = Vec::new();
    if channels.is_empty() {
        side_lines.push("(no channels)".to_string());
    } else {
        for (idx, ch) in channels.iter().enumerate().skip(ch_start).take(body_rows) {
            let badge = if ch.unread > 0 {
                format!(" ({})", ch.unread)
            } else {
                String::new()
            };
            let name_w = sidebar_w.saturating_sub(badge.len() + 2).max(6);
            let label = format!(
                " {}{}",
                truncate_chars(&sanitize_single_line(&ch.name), name_w),
                badge
            );
            let style = if idx == state.selected_channel {
                if state.focus == ChatFocus::Channels {
                    "\x1b[7;1m"
                } else {
                    "\x1b[1;36m"
                }
            } else if ch.unread > 0 {
                "\x1b[1m"
            } else {
                "\x1b[37m"
            };
            side_lines.push(format!("{style}{label:<sidebar_w$}"));
        }
    }

    // Stream lines
    let msgs = state.current_channel_messages(&channels);
    let mut stream_lines = Vec::new();
    if msgs.is_empty() {
        stream_lines.push("  No messages in channel.".to_string());
    } else {
        let mut msg_row_spans = Vec::new();
        for (idx, msg) in msgs.iter().enumerate() {
            let start_row = stream_lines.len();
            let mark = if msg.read { " " } else { "*" };
            let ts = format_short_time(msg.timestamp_secs, now);
            let hdr_raw = format!(
                "{mark}[{ts}] {} {}",
                msg.urgency.tag(),
                sanitize_single_line(&msg.summary)
            );
            let hdr_style = if idx == state.selected_chat_msg && state.focus == ChatFocus::Messages
            {
                "\x1b[7;1m"
            } else if msg.urgency == Urgency::Critical {
                "\x1b[1;31m"
            } else if !msg.read {
                "\x1b[1;37m"
            } else {
                "\x1b[36m"
            };
            stream_lines.push(format!(
                "{hdr_style}{}\x1b[0m",
                truncate_chars(&hdr_raw, stream_w)
            ));
            let clean_body = sanitize_terminal_text(&msg.body);
            for line in wrap_lines(&clean_body, stream_w.saturating_sub(4).max(8), 6) {
                stream_lines.push(format!("    {line}"));
            }
            if !msg.actions.is_empty() {
                let acts: Vec<String> = msg
                    .actions
                    .iter()
                    .enumerate()
                    .take(9)
                    .map(|(i, a)| format!("[{}]{}", i + 1, sanitize_single_line(&a.label)))
                    .collect();
                stream_lines.push(format!(
                    "    \x1b[33m{}\x1b[0m",
                    truncate_chars(&acts.join(" "), stream_w.saturating_sub(4))
                ));
            }
            msg_row_spans.push((start_row, stream_lines.len()));
        }
        let target_end = msg_row_spans
            .get(state.selected_chat_msg)
            .map_or(stream_lines.len(), |s| s.1);
        let skip = target_end.saturating_sub(body_rows);
        if skip > 0 {
            stream_lines.drain(..skip);
        }
    }

    for r in 0..body_rows {
        let left = side_lines.get(r).map(String::as_str).unwrap_or("");
        let right = stream_lines.get(r).map(String::as_str).unwrap_or("");
        out.push_str(&format!(
            "\x1b[{};1H{left}\x1b[0m\x1b[{};{}H\x1b[90m|\x1b[0m {right}",
            r + 2,
            r + 2,
            sidebar_w + 1
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: u32, channel: &str, ts: u64, read: bool, summary: &str) -> StoredMessage {
        StoredMessage {
            id,
            path: PathBuf::from("/tmp/x"),
            timestamp_secs: ts,
            app_name: "app".into(),
            host: "h1".into(),
            channel: channel.into(),
            summary: summary.into(),
            body: "Body line".into(),
            urgency: Urgency::Normal,
            priority: 3,
            tags: Vec::new(),
            click: None,
            category: None,
            stack_tag: None,
            actions: Vec::new(),
            read,
            archived: false,
        }
    }

    #[test]
    fn groups_channels_filters_unread_and_renders_both_views() {
        let mut state = TuiState::new(ViewMode::Mail, false, true);
        state.all_messages = vec![
            msg(3, "h1/signal", 300, false, "Ping 2"),
            msg(2, "h1/mail", 200, true, "Old mail"),
            msg(1, "h1/signal", 100, false, "Ping 1"),
        ];
        let channels = state.channels();
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0].name, "h1/signal");
        assert_eq!(channels[0].unread, 2);

        let mail_frame = render_screen(&state, 24, 80, 350);
        assert!(mail_frame.contains("MAIL"));
        assert!(mail_frame.contains("Ping 2"));

        state.view = ViewMode::Chat;
        state.unread_only = true;
        state.clamp_selection();
        let chat_frame = render_screen(&state, 36, 120, 350);
        assert!(chat_frame.contains("CHAT"));
        assert!(chat_frame.contains("h1/signal (2)"));
        assert!(!chat_frame.contains("Old mail"));
    }
}
