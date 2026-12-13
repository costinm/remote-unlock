//! Active `tmux` client detection, unread option updates, and literal
//! command-injection-safe `display-message` / `display-popup` notifications.

use crate::{config::TmuxMode, sanitize_single_line, truncate_chars, Urgency};
use std::{
    io::{self, Read},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const TMUX_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxClient {
    pub tty: String,
    pub activity: u64,
}

pub enum TmuxCmd {
    Notify {
        id: u32,
        app_name: String,
        summary: String,
        body: String,
        urgency: Urgency,
        unread: usize,
        mode: TmuxMode,
        timeout_ms: u32,
    },
    UpdateUnread {
        unread: usize,
        last_summary: Option<String>,
    },
    Probe,
    Shutdown,
}

#[derive(Clone)]
pub struct TmuxNotifier {
    tx: mpsc::Sender<TmuxCmd>,
    active: Arc<AtomicBool>,
    join: Option<Arc<std::sync::Mutex<Option<JoinHandle<()>>>>>,
}

impl TmuxNotifier {
    pub fn spawn(
        socket: Option<String>,
        set_unread_option: bool,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let active = Arc::new(AtomicBool::new(false));
        let active_clone = Arc::clone(&active);
        let join = thread::spawn(move || {
            run_tmux_worker(socket, set_unread_option, active_clone, rx);
        });
        Self {
            tx,
            active,
            join: Some(Arc::new(std::sync::Mutex::new(Some(join)))),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn notify(&self, cmd: TmuxCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(TmuxCmd::Shutdown);
        if let Some(lock) = &self.join {
            if let Ok(mut guard) = lock.lock() {
                if let Some(handle) = guard.take() {
                    let _ = handle.join();
                }
            }
        }
    }
}

/// Parses `tmux list-clients -F "#{client_tty} #{client_activity}"` and returns
/// the attached client with the most recent activity timestamp.
pub fn parse_clients(stdout: &str) -> Option<TmuxClient> {
    stdout
        .lines()
        .filter_map(|line| {
            let (tty_raw, act_str) = line.trim().rsplit_once(char::is_whitespace)?;
            let tty = tty_raw.trim();
            if tty.is_empty() {
                return None;
            }
            let activity: u64 = act_str.trim().parse().ok()?;
            Some(TmuxClient {
                tty: tty.to_string(),
                activity,
            })
        })
        .max_by(|a, b| a.activity.cmp(&b.activity).then_with(|| a.tty.cmp(&b.tty)))
}

/// Doubles `#` characters (`##`) so tmux format expansion treats `#(...)`,
/// `#{...}`, and `#[...]` literally when `-l` is unavailable.
pub fn escape_tmux_hashes(input: &str) -> String {
    input.replace('#', "##")
}

/// Builds a compact, single-line sanitized tmux notification string.
pub fn format_tmux_line(
    app_name: &str,
    summary: &str,
    body: &str,
    urgency: Urgency,
    unread: usize,
) -> String {
    let app = sanitize_single_line(if app_name.trim().is_empty() {
        "notify"
    } else {
        app_name
    });
    let sum = sanitize_single_line(summary);
    let clean_body = sanitize_single_line(body);
    let raw = if clean_body.is_empty() {
        format!("[{}] {app}: {sum} (inbox:{unread})", urgency.tag())
    } else {
        format!(
            "[{}] {app}: {sum} - {clean_body} (inbox:{unread})",
            urgency.tag()
        )
    };
    truncate_chars(&raw, 180)
}

fn run_tmux_worker(
    socket: Option<String>,
    set_unread_option: bool,
    active: Arc<AtomicBool>,
    rx: mpsc::Receiver<TmuxCmd>,
) {
    // Initial probe on startup.
    let initial = detect_active_client(socket.as_deref());
    active.store(initial.is_some(), Ordering::Relaxed);

    loop {
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(TmuxCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) | Ok(TmuxCmd::Probe) => {
                let client = detect_active_client(socket.as_deref());
                active.store(client.is_some(), Ordering::Relaxed);
            }
            Ok(TmuxCmd::UpdateUnread {
                unread,
                last_summary,
            }) => {
                let client = detect_active_client(socket.as_deref());
                active.store(client.is_some(), Ordering::Relaxed);
                if client.is_some() && set_unread_option {
                    update_tmux_options(socket.as_deref(), unread, last_summary.as_deref());
                }
            }
            Ok(TmuxCmd::Notify {
                id,
                app_name,
                summary,
                body,
                urgency,
                unread,
                mode,
                timeout_ms,
            }) => {
                let client = detect_active_client(socket.as_deref());
                active.store(client.is_some(), Ordering::Relaxed);
                let Some(client) = client else {
                    continue;
                };
                if set_unread_option {
                    update_tmux_options(socket.as_deref(), unread, Some(&summary));
                }
                match mode {
                    TmuxMode::Off => {}
                    TmuxMode::Message => {
                        let line = format_tmux_line(&app_name, &summary, &body, urgency, unread);
                        send_display_message(socket.as_deref(), &client.tty, timeout_ms, &line);
                    }
                    TmuxMode::Popup => {
                        let sent_popup = if id > 0 {
                            send_display_popup(socket.as_deref(), &client.tty, &app_name, id)
                        } else {
                            false
                        };
                        if !sent_popup {
                            let line =
                                format_tmux_line(&app_name, &summary, &body, urgency, unread);
                            send_display_message(
                                socket.as_deref(),
                                &client.tty,
                                timeout_ms,
                                &line,
                            );
                        }
                    }
                }
            }
        }
    }
}

pub fn detect_active_client(socket: Option<&str>) -> Option<TmuxClient> {
    let args = ["list-clients", "-F", "#{client_tty} #{client_activity}"];
    let out = run_tmux(socket, &args)?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_clients(&stdout)
}

fn update_tmux_options(socket: Option<&str>, unread: usize, last_summary: Option<&str>) {
    let unread_str = unread.to_string();
    let _ = run_tmux(socket, &["set-option", "-gq", "@notify_unread", &unread_str]);
    if let Some(summary) = last_summary {
        let clean = truncate_chars(&sanitize_single_line(summary), 80);
        let _ = run_tmux(socket, &["set-option", "-gq", "@notify_last", &clean]);
    }
}

fn send_display_message(socket: Option<&str>, tty: &str, timeout_ms: u32, msg: &str) {
    let delay = timeout_ms.to_string();
    let literal_ok = run_tmux(
        socket,
        &["display-message", "-c", tty, "-d", &delay, "-l", "--", msg],
    )
    .is_some_and(|o| o.status.success());
    if !literal_ok {
        let escaped = escape_tmux_hashes(msg);
        let _ = run_tmux(
            socket,
            &["display-message", "-c", tty, "-d", &delay, "--", &escaped],
        );
    }
}

fn send_display_popup(socket: Option<&str>, tty: &str, app_name: &str, id: u32) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(exe_str) = exe.to_str() else {
        return false;
    };
    let title = escape_tmux_hashes(&truncate_chars(&sanitize_single_line(app_name), 32));
    let id_str = id.to_string();
    run_tmux(
        socket,
        &[
            "display-popup",
            "-c",
            tty,
            "-E",
            "-w",
            "70%",
            "-h",
            "50%",
            "-T",
            &title,
            "--",
            exe_str,
            "show",
            "--read",
            &id_str,
        ],
    )
    .is_some_and(|o| o.status.success())
}

fn run_tmux(socket: Option<&str>, args: &[&str]) -> Option<Output> {
    let mut cmd = Command::new("tmux");
    if let Some(sock) = socket {
        cmd.args(["-L", sock]);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return None,
    };

    let deadline = Instant::now() + TMUX_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                if let Some(mut s) = child.stdout.take() {
                    let _ = s.read_to_end(&mut stdout);
                }
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_end(&mut stderr);
                }
                return Some(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clients_picks_most_recent_activity() {
        let out = "/dev/pts/1 1000\n/dev/pts/4 1500\nbadline\n/dev/pts/3 not_a_num\n/dev/pts/2\t1200\n";
        let picked = parse_clients(out).unwrap();
        assert_eq!(picked.tty, "/dev/pts/4");
        assert_eq!(picked.activity, 1500);
        assert!(parse_clients("").is_none());
        assert!(parse_clients("malformed line").is_none());
    }

    #[test]
    fn escapes_tmux_format_hashes_and_formats_single_line() {
        let evil = "#(touch /tmp/pwn) #{pane_id} #[fg=red]";
        assert_eq!(
            escape_tmux_hashes(evil),
            "##(touch /tmp/pwn) ##{pane_id} ##[fg=red]"
        );

        let line = format_tmux_line("app\n1", "Alert\r\nnow", "line1\nline2", Urgency::Critical, 4);
        assert!(!line.contains('\n'));
        assert!(line.starts_with("[CRT] app 1: Alert now - line1 line2 (inbox:4)"));
    }
}
