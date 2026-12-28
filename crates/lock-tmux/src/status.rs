//! Sanitized status-bar IPC for the locked UI tmux supervisor.

use anyhow::{bail, ensure, Context, Result};
use lock_common::{ipc, local};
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
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const SOCKET: &str = "lock-tmux-status.sock";
pub const PREVIEW_SOCKET: &str = "lock-tmux-status-preview.sock";

const MAX_LINE: usize = 256;
const MAX_CLIENTS: usize = 16;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusState {
    pub screen: String,
    pub mic: String,
    pub unread: u32,
}

impl Default for StatusState {
    fn default() -> Self {
        Self {
            screen: "OFF".into(),
            mic: "OFF".into(),
            unread: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusEvent {
    Updated,
    ClearRemoteHistory,
}

/// Validates a short status-bar token. Strictly forbids `#`, `{`, `}`, `[`, `]`,
/// whitespace, and control characters so tmux format expansion can never be
/// injected even if misconfigured.
pub fn validate_token(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 16,
        "status token must be 1..=16 ASCII characters"
    );
    ensure!(
        trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "status token must match [A-Za-z0-9_-]+"
    );
    Ok(trimmed.to_ascii_uppercase())
}

pub fn default_socket_path(preview: bool) -> Result<PathBuf> {
    let dir = lock_common::runtime::path()?.join(local::DIR_NAME);
    Ok(dir.join(if preview { PREVIEW_SOCKET } else { SOCKET }))
}

pub fn send_updates(path: &Path, lines: &[String]) -> Result<()> {
    let uid = unsafe { libc::geteuid() };
    let mut stream = ipc::connect(path, uid)
        .with_context(|| format!("connect status socket {}", path.display()))?;
    for line in lines {
        stream.write_all(line.as_bytes())?;
        stream.write_all(b"\n")?;
    }
    stream.flush()?;
    Ok(())
}

pub struct StatusServer {
    listener: UnixListener,
    _dir: Option<File>,
    path: PathBuf,
    identity: (u64, u64),
    uid: u32,
    clients: Vec<(UnixStream, Vec<u8>, Instant)>,
    pub state: StatusState,
}

impl StatusServer {
    pub fn bind(explicit_path: Option<&Path>, preview: bool) -> Result<Self> {
        let uid = unsafe { libc::getuid() };
        ensure!(
            uid != 0 && uid == unsafe { libc::geteuid() },
            "status server requires matching non-root real and effective UIDs"
        );
        let (dir, path, display_path) = if let Some(explicit) = explicit_path {
            (None, explicit.to_path_buf(), explicit.to_path_buf())
        } else {
            let dir = local::directory(true)?;
            let name = if preview { PREVIEW_SOCKET } else { SOCKET };
            let proc_path = PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()));
            let display = default_socket_path(preview)?;
            (Some(dir), proc_path, display)
        };
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("bind status socket {}", display_path.display()))?;
        let meta = std::fs::symlink_metadata(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            _dir: dir,
            path,
            identity: (meta.dev(), meta.ino()),
            uid,
            clients: Vec::new(),
            state: StatusState::default(),
        })
    }

    pub fn poll_fd(&self) -> libc::c_int {
        self.listener.as_raw_fd()
    }

    pub fn poll(&mut self) -> Vec<StatusEvent> {
        let mut events = Vec::new();
        for _ in 0..MAX_CLIENTS {
            let Ok((stream, _)) = self.listener.accept() else {
                break;
            };
            if ipc::peer_uid(&stream).ok() != Some(self.uid) || self.clients.len() >= MAX_CLIENTS {
                continue;
            }
            if stream.set_nonblocking(true).is_ok() {
                self.clients.push((stream, Vec::new(), Instant::now()));
            }
        }

        let now = Instant::now();
        let mut index = 0;
        while index < self.clients.len() {
            let mut drop_client = now.duration_since(self.clients[index].2) > CLIENT_TIMEOUT;
            if !drop_client {
                let mut buf = [0u8; 256];
                match self.clients[index].0.read(&mut buf) {
                    Ok(0) => {
                        let tail = std::mem::take(&mut self.clients[index].1);
                        if !tail.is_empty() {
                            self.apply_line(&tail, &mut events);
                        }
                        drop_client = true;
                    }
                    Ok(n) => {
                        self.clients[index].1.extend_from_slice(&buf[..n]);
                        if self.clients[index].1.len() > MAX_LINE * 8 {
                            drop_client = true;
                        } else {
                            let mut pending = std::mem::take(&mut self.clients[index].1);
                            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                                let line: Vec<u8> = pending.drain(..=pos).collect();
                                self.apply_line(&line[..line.len() - 1], &mut events);
                            }
                            self.clients[index].1 = pending;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => drop_client = true,
                }
            }
            if drop_client {
                self.clients.swap_remove(index);
            } else {
                index += 1;
            }
        }
        events
    }

    fn apply_line(&mut self, raw: &[u8], events: &mut Vec<StatusEvent>) {
        if raw.len() > MAX_LINE {
            return;
        }
        let Ok(text) = std::str::from_utf8(raw) else {
            return;
        };
        let line = text.trim();
        if line == "clear-remote-history" {
            events.push(StatusEvent::ClearRemoteHistory);
            return;
        }
        let Some((key, value)) = line.split_once('=') else {
            return;
        };
        match key.trim() {
            "screen" => {
                if let Ok(tok) = validate_token(value) {
                    if self.state.screen != tok {
                        self.state.screen = tok;
                        events.push(StatusEvent::Updated);
                    }
                }
            }
            "mic" => {
                if let Ok(tok) = validate_token(value) {
                    if self.state.mic != tok {
                        self.state.mic = tok;
                        events.push(StatusEvent::Updated);
                    }
                }
            }
            "unread" => {
                if let Ok(count) = value.trim().parse::<u32>() {
                    let clamped = count.min(99_999);
                    if self.state.unread != clamped {
                        self.state.unread = clamped;
                        events.push(StatusEvent::Updated);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Drop for StatusServer {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if (meta.dev(), meta.ino()) == self.identity {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

pub fn build_cli_lines(
    screen: Option<&str>,
    mic: Option<&str>,
    unread: Option<u32>,
) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    if let Some(s) = screen {
        lines.push(format!("screen={}", validate_token(s)?));
    }
    if let Some(m) = mic {
        lines.push(format!("mic={}", validate_token(m)?));
    }
    if let Some(u) = unread {
        lines.push(format!("unread={}", u.min(99_999)));
    }
    if lines.is_empty() {
        bail!("specify at least one of --screen, --mic, or --unread");
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_tmux_format_injection_tokens() {
        assert_eq!(validate_token("master").unwrap(), "MASTER");
        assert_eq!(validate_token("mic_live-1").unwrap(), "MIC_LIVE-1");
        for bad in [
            "",
            "#(id)",
            "#{pane_pid}",
            "#[bg=red]",
            "has space",
            "semi;colon",
            "toolongstatusvalue1234",
            "a\nb",
        ] {
            assert!(
                validate_token(bad).is_err(),
                "accepted unsafe token: {bad:?}"
            );
        }
    }
}
