//! Locked & remote display pushers for `lock-common::display` passive ASCII
//! receivers and `lock-common::term` raw-VT receivers.

use super::{
    config::Config, format_short_time, now_secs, sanitize_ascii_lines, sanitize_single_line,
    sanitize_terminal_text, truncate_chars, wrap_lines, StoredMessage, Urgency,
};
use crate::{display, ipc, local, runtime, term};
use anyhow::Result;
use std::{
    collections::HashSet,
    io::{self, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_PASSIVE_FRAME: usize = 4096;
const PROBE_INTERVAL: Duration = Duration::from_secs(2);

struct PassiveTarget {
    path: PathBuf,
    stream: Option<UnixStream>,
    last_frame: Option<Vec<u8>>,
}

struct TermTarget {
    path: PathBuf,
    stream: Option<UnixStream>,
    decoder: term::FrameDecoder,
    size: (u16, u16),
    last_frame: Option<String>,
    needs_redraw: bool,
}

/// Manages connections and rendering to all passive ASCII and raw-VT locked displays.
pub struct RemoteDisplays {
    uid: u32,
    passive: Vec<PassiveTarget>,
    terms: Vec<TermTarget>,
    last_probe: Instant,
}

impl RemoteDisplays {
    /// Builds target list from auto-detected local locker sockets and config.
    pub fn from_config(cfg: &Config) -> Self {
        let uid = unsafe { libc::geteuid() };
        let mut seen = HashSet::new();
        let mut passive = Vec::new();

        if cfg.auto_detect_locked_displays {
            if let Ok(rt) = runtime::path() {
                for socket in [display::SOCKET, display::NOTIFICATION_SOCKET] {
                    let path = rt.join(local::DIR_NAME).join(socket);
                    if seen.insert(path.clone()) {
                        passive.push(PassiveTarget {
                            path,
                            stream: None,
                            last_frame: None,
                        });
                    }
                }
            }
        }
        for path in &cfg.display_sockets {
            if seen.insert(path.clone()) {
                passive.push(PassiveTarget {
                    path: path.clone(),
                    stream: None,
                    last_frame: None,
                });
            }
        }

        let mut seen_terms = HashSet::new();
        let mut terms = Vec::new();
        for path in &cfg.term_sockets {
            if seen_terms.insert(path.clone()) {
                terms.push(TermTarget {
                    path: path.clone(),
                    stream: None,
                    decoder: term::FrameDecoder::default(),
                    size: (24, 80),
                    last_frame: None,
                    needs_redraw: false,
                });
            }
        }

        Self {
            uid,
            passive,
            terms,
            last_probe: Instant::now() - PROBE_INTERVAL,
        }
    }

    /// Probes liveness of existing connections, optionally re-probing disconnected
    /// targets if `force_probe` or `PROBE_INTERVAL` elapsed. Returns the
    /// active count and whether a display just connected.
    pub fn poll(&mut self, force_probe: bool) -> (usize, bool) {
        let mut connected = false;
        let now = Instant::now();
        let do_connect = force_probe || now.duration_since(self.last_probe) >= PROBE_INTERVAL;
        if do_connect {
            self.last_probe = now;
        }

        for target in &mut self.passive {
            if let Some(stream) = &target.stream {
                if !probe_passive_alive(stream) {
                    target.stream = None;
                    target.last_frame = None;
                }
            }
            if target.stream.is_none() && do_connect {
                if let Some(stream) = try_connect_nonblocking(&target.path, self.uid) {
                    connected = true;
                    target.stream = Some(stream);
                    target.last_frame = None;
                }
            }
        }

        for target in &mut self.terms {
            if let Some(stream) = &mut target.stream {
                loop {
                    match target.decoder.read(stream) {
                        Ok(Some(term::Frame::Resize { rows, cols })) => {
                            let rows = rows.clamp(10, 200);
                            let cols = cols.clamp(20, 400);
                            if target.size != (rows, cols) {
                                target.size = (rows, cols);
                                target.needs_redraw = true;
                            }
                        }
                        Ok(Some(term::Frame::Data(_))) => {}
                        Ok(None) => break,
                        Err(_) => {
                            target.stream = None;
                            target.decoder = term::FrameDecoder::default();
                            target.last_frame = None;
                            target.needs_redraw = false;
                            break;
                        }
                    }
                }
            }
            if target.stream.is_none() && do_connect {
                if let Some(stream) = try_connect_nonblocking(&target.path, self.uid) {
                    connected = true;
                    target.stream = Some(stream);
                    target.decoder = term::FrameDecoder::default();
                    target.last_frame = None;
                    target.needs_redraw = true;
                }
            }
        }

        (self.active_count(), connected)
    }

    pub fn active_count(&self) -> usize {
        let p = self.passive.iter().filter(|t| t.stream.is_some()).count();
        let t = self.terms.iter().filter(|t| t.stream.is_some()).count();
        p + t
    }

    pub fn any_term_needs_redraw(&self) -> bool {
        self.terms
            .iter()
            .any(|t| t.stream.is_some() && t.needs_redraw)
    }

    /// Pushes updated inbox snapshots to all connected locked displays.
    pub fn push_inbox(&mut self, msgs: &[StoredMessage], unread: usize, total: usize) {
        if self.active_count() == 0 {
            return;
        }
        let now = now_secs();
        let ascii_payload = render_passive_ascii(msgs, unread, total, now);
        for target in &mut self.passive {
            let Some(stream) = &mut target.stream else {
                continue;
            };
            if target.last_frame.as_deref() == Some(ascii_payload.as_slice()) {
                continue;
            }
            if write_passive_frame(stream, &ascii_payload).is_ok() {
                target.last_frame = Some(ascii_payload.clone());
            } else {
                target.stream = None;
                target.last_frame = None;
            }
        }

        for target in &mut self.terms {
            let Some(stream) = &mut target.stream else {
                continue;
            };
            let (rows, cols) = target.size;
            let ansi = render_term_ansi(msgs, unread, total, rows, cols, now);
            if !target.needs_redraw && target.last_frame.as_deref() == Some(ansi.as_str()) {
                continue;
            }
            if term::write_data(stream, ansi.as_bytes()).is_ok() {
                target.last_frame = Some(ansi);
                target.needs_redraw = false;
            } else {
                target.stream = None;
                target.decoder = term::FrameDecoder::default();
                target.last_frame = None;
                target.needs_redraw = false;
            }
        }
    }
}

fn probe_passive_alive(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    let rc = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if rc == 0 {
        return false;
    }
    if rc < 0 {
        let err = io::Error::last_os_error();
        return matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        );
    }
    true
}

fn try_connect_nonblocking(path: &Path, uid: u32) -> Option<UnixStream> {
    if !path.exists() {
        return None;
    }
    let stream = ipc::connect(path, uid).ok()?;
    let _ = stream.set_nonblocking(true);
    Some(stream)
}

fn write_passive_frame(stream: &mut UnixStream, payload: &[u8]) -> Result<()> {
    let capped = &payload[..payload.len().min(MAX_PASSIVE_FRAME)];
    let header = (capped.len() as u32).to_be_bytes();
    write_all_nb(stream, &header)?;
    write_all_nb(stream, capped)?;
    Ok(())
}

fn write_all_nb(stream: &mut UnixStream, mut data: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(250);
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 25) };
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Renders a strictly printable ASCII (`<= 4096` byte) inbox summary for
/// `lock-common::display` passive screens.
pub fn render_passive_ascii(
    msgs: &[StoredMessage],
    unread: usize,
    total: usize,
    now: u64,
) -> Vec<u8> {
    let mut lines = Vec::new();
    lines.push(format!(
        "INBOX: {unread} unread / {total} total  |  (locked display)"
    ));
    lines.push("-".repeat(76));
    if msgs.is_empty() {
        lines.push("No notifications in inbox.".to_string());
    } else {
        for msg in msgs.iter().take(8) {
            let mark = if msg.read { " " } else { "*" };
            let urg = match msg.urgency {
                Urgency::Critical => "[!]",
                Urgency::Normal => "[ ]",
                Urgency::Low => "[.]",
            };
            let ts = format_short_time(msg.timestamp_secs, now);
            let chan = truncate_chars(&sanitize_ascii_lines(&msg.channel, false), 18);
            let sum = truncate_chars(&sanitize_ascii_lines(&msg.summary, false), 38);
            lines.push(format!("{mark}{urg} {ts:<11} {chan:<18} {sum}"));
        }

        // Bottom preview of newest unread (or newest overall) message.
        let focus = msgs.iter().find(|m| !m.read).unwrap_or(&msgs[0]);
        lines.push("-".repeat(76));
        let focus_sum = truncate_chars(&sanitize_ascii_lines(&focus.summary, false), 60);
        let focus_chan = sanitize_ascii_lines(&focus.channel, false);
        lines.push(format!("#{} [{}] {}", focus.id, focus_chan, focus_sum));
        let clean_body = sanitize_ascii_lines(&focus.body, true);
        for line in wrap_lines(&clean_body, 76, 6) {
            lines.push(line);
        }
    }

    let mut out = lines.join("\n");
    if out.len() > MAX_PASSIVE_FRAME {
        out.truncate(MAX_PASSIVE_FRAME);
        if let Some(pos) = out.rfind('\n') {
            out.truncate(pos);
        }
    }
    out.into_bytes()
}

/// Renders an ANSI full-color VT view for `lock-console --term` screens.
pub fn render_term_ansi(
    msgs: &[StoredMessage],
    unread: usize,
    total: usize,
    rows: u16,
    cols: u16,
    now: u64,
) -> String {
    let rows = rows.max(10) as usize;
    let cols = cols.max(24) as usize;
    let mut out = String::from("\x1b[0m\x1b[2J\x1b[H\x1b[?25l");

    let header = truncate_chars(
        &format!(" remote-notify | {unread} unread / {total} total | locked VT display "),
        cols,
    );
    out.push_str(&format!("\x1b[1;37;44m{header:<cols$}\x1b[0m\r\n"));

    if msgs.is_empty() {
        out.push_str("\r\n  Inbox is empty.\r\n");
        return out;
    }

    let list_budget = ((rows.saturating_sub(5)) / 2).clamp(2, 10);
    for msg in msgs.iter().take(list_budget) {
        let ts = format_short_time(msg.timestamp_secs, now);
        let chan = truncate_chars(&sanitize_single_line(&msg.channel), 18);
        let sum_budget = cols.saturating_sub(42).max(8);
        let sum = truncate_chars(&sanitize_single_line(&msg.summary), sum_budget);
        let mark = if msg.read { " " } else { "*" };
        let color = match (msg.urgency, msg.read) {
            (Urgency::Critical, _) => "\x1b[1;31m",
            (_, false) => "\x1b[1;37m",
            (_, true) => "\x1b[37m",
        };
        let line = format!(
            "{mark} #{} [{}] {:<11} {:<18} {}",
            msg.id,
            msg.urgency.tag(),
            ts,
            chan,
            sum
        );
        out.push_str(&format!(
            "{color}{}\x1b[0m\r\n",
            truncate_chars(&line, cols)
        ));
    }

    out.push_str(&format!("\x1b[36m{}\x1b[0m\r\n", "-".repeat(cols)));
    let focus = msgs.iter().find(|m| !m.read).unwrap_or(&msgs[0]);
    let focus_hdr = truncate_chars(
        &format!(
            "#{} [{}] {} — {}",
            focus.id,
            focus.urgency.tag(),
            sanitize_single_line(&focus.channel),
            sanitize_single_line(&focus.summary)
        ),
        cols,
    );
    out.push_str(&format!("\x1b[1;33m{focus_hdr}\x1b[0m\r\n"));

    let body_budget = rows.saturating_sub(3 + list_budget.min(msgs.len()) + 2);
    let body_clean = sanitize_terminal_text(&focus.body);
    for line in wrap_lines(&body_clean, cols, body_budget) {
        out.push_str(&line);
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    fn sample_msg(id: u32, summary: &str) -> StoredMessage {
        StoredMessage {
            id,
            path: PathBuf::from("/tmp/msg"),
            timestamp_secs: 1_797_177_600,
            app_name: "mail".into(),
            host: "box".into(),
            channel: "box/mail".into(),
            summary: summary.into(),
            body: "Line one\n\x1b[31mEscape attempt".into(),
            urgency: Urgency::Critical,
            priority: 5,
            tags: Vec::new(),
            click: None,
            category: None,
            stack_tag: None,
            actions: Vec::new(),
            read: false,
            archived: false,
        }
    }

    #[test]
    fn passive_display_connects_pushes_ascii_and_detects_disconnect() {
        let dir = std::env::temp_dir().join(format!("rn-disp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("display.sock");

        let listener = UnixListener::bind(&sock_path).unwrap();
        let mut cfg = Config {
            auto_detect_locked_displays: false,
            display_sockets: vec![sock_path.clone()],
            ..Config::parse("").unwrap()
        };
        let mut mgr = RemoteDisplays::from_config(&cfg);
        let (count, became) = mgr.poll(true);
        assert_eq!(count, 1);
        assert!(became);

        let (mut server_stream, _) = listener.accept().unwrap();
        let msgs = vec![sample_msg(7, "Server down")];
        mgr.push_inbox(&msgs, 1, 1);

        let mut hdr = [0u8; 4];
        server_stream.read_exact(&mut hdr).unwrap();
        let len = u32::from_be_bytes(hdr) as usize;
        assert!(len > 0 && len <= MAX_PASSIVE_FRAME);
        let mut payload = vec![0u8; len];
        server_stream.read_exact(&mut payload).unwrap();
        let text = String::from_utf8(payload).unwrap();
        assert!(text.contains("Server down"));
        assert!(!text.contains('\x1b'));

        // Closing receiver stream immediately drops active status.
        drop(server_stream);
        drop(listener);
        let _ = std::fs::remove_file(&sock_path);
        let (count2, _) = mgr.poll(false);
        assert_eq!(count2, 0);

        cfg.display_sockets.clear();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn term_display_reads_resize_and_writes_ansi_frame() {
        let dir = std::env::temp_dir().join(format!("rn-term-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("term.sock");

        let listener = UnixListener::bind(&sock_path).unwrap();
        let cfg = Config {
            auto_detect_locked_displays: false,
            term_sockets: vec![sock_path.clone()],
            ..Config::parse("").unwrap()
        };
        let mut mgr = RemoteDisplays::from_config(&cfg);
        let (count, _) = mgr.poll(true);
        assert_eq!(count, 1);

        let (mut server_stream, _) = listener.accept().unwrap();
        term::write_resize(&mut server_stream, 30, 100).unwrap();
        let (count2, _) = mgr.poll(false);
        assert_eq!(count2, 1);
        assert!(mgr.any_term_needs_redraw());

        let msgs = vec![sample_msg(9, "Build failed")];
        mgr.push_inbox(&msgs, 1, 1);

        let mut dec = term::FrameDecoder::default();
        let frame = dec.read(&mut server_stream).unwrap().unwrap();
        let term::Frame::Data(bytes) = frame else {
            panic!("expected DATA frame");
        };
        let rendered = String::from_utf8(bytes).unwrap();
        assert!(rendered.contains("Build failed"));
        assert!(!rendered.contains("\x1b[31mEscape"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
