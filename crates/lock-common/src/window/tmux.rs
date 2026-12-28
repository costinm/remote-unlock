//! One control client. Refresh on tmux notifications, never on a timer.
use super::*;
use std::{
    collections::VecDeque,
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
};

type Key = (u64, u64);
const LIST: &str = "list-windows -a -F '#{session_id}:#{window_id}:#{window_active}:#{session_name}:#{window_name}'\n";

pub(super) struct Monitor {
    path: PathBuf,
    retry: Instant,
    connection: Option<Control>,
    windows: BTreeMap<Key, Window>,
}

struct Control {
    child: Child,
    link: Link,
    refresh: bool,
    pending: VecDeque<CommandKind>,
    rows: Option<BTreeMap<Key, Window>>,
}

#[derive(PartialEq)]
enum CommandKind {
    Select,
    List,
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Monitor {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            retry: Instant::now(),
            connection: None,
            windows: BTreeMap::new(),
        }
    }
    pub fn windows(&self) -> impl Iterator<Item = &Window> {
        self.windows.values()
    }

    pub fn activate(&mut self, id: u64) {
        let Some((&(session, window), _)) = self.windows.iter().find(|(_, w)| w.id == id) else {
            return;
        };
        if let Some(c) = &mut self.connection {
            if c.link.out.len() < 4096 && c.pending.len() < 128 {
                c.pending.push_back(CommandKind::Select);
                c.link
                    .out
                    .extend(format!("select-window -t ${session}:@{window}\n").as_bytes());
            }
        }
    }

    pub fn dispatch(&mut self) -> bool {
        if self.connection.is_none() {
            if Instant::now() < self.retry {
                return false;
            }
            self.retry = Instant::now() + RETRY;
            self.connection = Control::start(&self.path).ok();
        }
        let Some(c) = &mut self.connection else {
            return false;
        };
        match c.update(&mut self.windows) {
            Ok(changed) => changed,
            Err(_) => {
                self.connection = None;
                self.retry = Instant::now() + RETRY;
                !std::mem::take(&mut self.windows).is_empty()
            }
        }
    }
}

impl Control {
    fn start(path: &Path) -> Result<Self> {
        let (local, remote) = UnixStream::pair()?;
        let link = Link::new(local)?;
        let child = Command::new("tmux")
            .arg("-S")
            .arg(path)
            .args([
                "-C",
                "attach-session",
                "-f",
                "ignore-size,no-output,read-only",
            ])
            .env_remove("TMUX")
            .stdin(OwnedFd::from(remote.try_clone()?))
            .stdout(OwnedFd::from(remote))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            link,
            refresh: true,
            pending: VecDeque::new(),
            rows: None,
        })
    }

    fn update(&mut self, windows: &mut BTreeMap<Key, Window>) -> Result<bool> {
        let mut changed = false;
        self.link.read()?;
        while let Some(data) = self.link.next_line()? {
            let line = String::from_utf8_lossy(&data);
            let line = line.trim_end();
            if line.starts_with("%begin ") {
                self.rows = Some(BTreeMap::new());
            } else if line.starts_with("%end ") || line.starts_with("%error ") {
                let rows = self.rows.take().unwrap_or_default();
                // Flag 1 identifies commands from this control client. The
                // initial attach (flag 0) can finish after LIST was queued.
                if line.ends_with(" 1") && self.pending.pop_front() == Some(CommandKind::List) {
                    ensure!(line.starts_with("%end "), "tmux list failed");
                    changed |= *windows != rows;
                    *windows = rows;
                }
            } else if let Some(rows) = &mut self.rows {
                if let Some((key, title, active)) = parse_row(line) {
                    ensure!(rows.len() < MAX_WINDOWS, "too many tmux windows");
                    let mut w = windows
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| Window::new("tmux", "", false));
                    w.title = label(title, 128);
                    w.active = active;
                    rows.insert(key, w);
                }
            } else if line.starts_with("%exit") {
                anyhow::bail!("tmux detached");
            } else if line.starts_with("%session")
                || line.starts_with("%window")
                || line.starts_with("%unlinked-window")
            {
                self.refresh = true;
            }
        }
        if self.refresh && !self.pending.contains(&CommandKind::List) {
            self.refresh = false;
            self.pending.push_back(CommandKind::List);
            self.link.out.extend(LIST.as_bytes());
        }
        self.link.flush()?;
        Ok(changed)
    }
}

fn parse_row(line: &str) -> Option<(Key, &str, bool)> {
    let mut fields = line.splitn(4, ':');
    let session = fields.next()?.strip_prefix('$')?.parse().ok()?;
    let window = fields.next()?.strip_prefix('@')?.parse().ok()?;
    let active = fields.next()? == "1";
    Some(((session, window), fields.next()?, active))
}

#[test]
fn empty_and_failed_lists_finish_even_after_unicode_output() -> Result<()> {
    let (local, mut peer) = UnixStream::pair()?;
    let mut control = Control {
        child: Command::new("true").spawn()?,
        link: Link::new(local)?,
        refresh: false,
        pending: VecDeque::from([CommandKind::List]),
        rows: None,
    };
    let mut windows = BTreeMap::from([((1, 1), Window::new("tmux", "old", false))]);
    peer.write_all("\u{c0000}\n\u{100000}\n%end 0 1 0\n%begin 0 2 1\n%end 0 2 1\n".as_bytes())?;
    assert!(control.update(&mut windows)?);
    assert!(windows.is_empty() && control.pending.is_empty());
    control.refresh = true;
    control.update(&mut windows)?;
    peer.write_all(b"%begin 0 3 1\n%error 0 3 1\n")?;
    assert!(control.update(&mut windows).is_err());
    assert!(control.pending.is_empty());
    Ok(())
}
