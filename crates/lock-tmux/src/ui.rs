//! Locked-down UI tmux configuration, server management, and user-tmux handoff.

use crate::status::StatusState;
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::OsString,
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub const UI_SESSION: &str = "ui";

const ALLOWED_PREFIXES: &[&str] = &["C-]", "C-a", "C-b", "C-g", "C-u", "C-\\", "C-^", "C-Space"];

pub fn validate_prefix(prefix: &str) -> Result<&'static str> {
    for &allowed in ALLOWED_PREFIXES {
        if prefix.eq_ignore_ascii_case(allowed) {
            return Ok(allowed);
        }
    }
    bail!(
        "unsupported prefix {prefix:?}; allowed: {}",
        ALLOWED_PREFIXES.join(", ")
    );
}

/// Renders a locked-down tmux configuration with:
/// - no default shell (`default-shell` pointed at self executable which rejects `-c`)
/// - all built-in key tables wiped (`root`, `prefix`, `copy-mode`, `copy-mode-vi`)
/// - strict navigation-only allowlist under the configured prefix
/// - pane escapes, renaming, passthrough, clipboard, mouse, and built-in lock disabled
/// - protected top status bar reading only sanitized `@` user options
pub fn render_locked_config(self_exe: &Path, prefix: &str, window_count: usize) -> Result<String> {
    let prefix = validate_prefix(prefix)?;
    let exe_str = self_exe
        .to_str()
        .context("lock-tmux executable path must be valid UTF-8")?;
    ensure!(
        !exe_str.contains(['\'', '"', '\n', '\r', ';', '#']),
        "lock-tmux executable path contains unsafe tmux config characters"
    );

    let mut cfg = String::new();
    cfg.push_str("# Auto-generated locked UI tmux configuration.\n");
    cfg.push_str(&format!("set -g default-shell '{exe_str}'\n"));
    cfg.push_str("set -g default-command ''\n");
    cfg.push_str("set -g remain-on-exit on\n");
    cfg.push_str("set -g remain-on-exit-format ''\n");
    cfg.push_str("set -g exit-empty off\n");
    cfg.push_str("set -g exit-unattached off\n");
    cfg.push_str("set -g history-limit 1\n");
    cfg.push_str("set -sg escape-time 10\n");
    cfg.push_str("set -g base-index 0\n");
    cfg.push_str("set -g pane-base-index 0\n");
    cfg.push_str("set -g renumber-windows off\n");
    cfg.push_str(
        "\n# Disable pane-to-terminal escapes, renaming, clipboard, mouse, built-in lock.\n",
    );
    cfg.push_str("set -g mouse off\n");
    cfg.push_str("set -g allow-passthrough off\n");
    cfg.push_str("set -g allow-rename off\n");
    cfg.push_str("set -g automatic-rename off\n");
    cfg.push_str("set -g set-titles off\n");
    cfg.push_str("set -g set-clipboard off\n");
    cfg.push_str("set -g bell-action none\n");
    cfg.push_str("set -g visual-bell off\n");
    cfg.push_str("set -g visual-activity off\n");
    cfg.push_str("set -g monitor-activity off\n");
    cfg.push_str("set -g monitor-bell off\n");
    cfg.push_str("set -g lock-after-time 0\n");
    cfg.push_str("set -g lock-command ''\n");
    cfg.push_str("set -g display-time 1000\n");

    cfg.push_str("\n# Wipe every default key table.\n");
    cfg.push_str("unbind-key -a -T root\n");
    cfg.push_str("unbind-key -a -T prefix\n");
    cfg.push_str("unbind-key -a -T copy-mode\n");
    cfg.push_str("unbind-key -a -T copy-mode-vi\n");

    cfg.push_str("\n# Dedicated UI prefix and strict allowlist.\n");
    cfg.push_str(&format!("set -g prefix {prefix}\n"));
    cfg.push_str("set -g prefix2 None\n");
    cfg.push_str(&format!("bind-key -T prefix {prefix} send-prefix\n"));
    let count = window_count.clamp(1, 10);
    for idx in 0..count {
        cfg.push_str(&format!(
            "bind-key -T prefix {idx} select-window -t :={idx}\n"
        ));
    }
    cfg.push_str("bind-key -T prefix n next-window\n");
    cfg.push_str("bind-key -T prefix p previous-window\n");

    cfg.push_str("\n# Protected top status bar driven solely by sanitized @ options.\n");
    cfg.push_str("set -g @lock_state 'LOCKED'\n");
    cfg.push_str("set -g @screen_state 'OFF'\n");
    cfg.push_str("set -g @mic_state 'OFF'\n");
    cfg.push_str("set -g @notify_unread '0'\n");
    cfg.push_str("set -g status on\n");
    cfg.push_str("set -g status-position top\n");
    cfg.push_str("set -g status-interval 0\n");
    cfg.push_str("set -g status-justify left\n");
    cfg.push_str("set -g status-left-length 36\n");
    cfg.push_str("set -g status-right-length 72\n");
    cfg.push_str("set -g status-style 'bg=colour235,fg=colour252'\n");
    cfg.push_str("set -g window-status-format ' #I:#W '\n");
    cfg.push_str("set -g window-status-current-format '#{?#{==:#{window_index},0},#[bg=colour24 fg=colour255 bold] #I:#W #[default],#{?#{==:#{window_index},1},#[bg=colour130 fg=colour255 bold] #I:#W #[default],#[bg=colour23 fg=colour255 bold] #I:#W #[default]}}'\n");
    cfg.push_str("set -g status-left '#{?#{==:#{window_index},0},#[bg=colour24 fg=colour255 bold] #{@lock_state} #[default],#[bg=colour130 fg=colour255 bold] #{@lock_state}:REMOTE #[default]} '\n");
    cfg.push_str("set -g status-right '#{?#{!=:#{@screen_state},OFF},#[bg=colour166 fg=colour255 bold] SCREEN:#{@screen_state} #[default],SCREEN:OFF} | #{?#{!=:#{@mic_state},OFF},#[bg=colour160 fg=colour255 bold] MIC:#{@mic_state} #[default],MIC:OFF} | #{?#{!=:#{@notify_unread},0},#[bg=colour28 fg=colour255 bold] MSG:#{@notify_unread} #[default],MSG:0} '\n");

    Ok(cfg)
}

#[derive(Clone, Debug)]
pub enum RemoteWindow {
    TermSock {
        path: PathBuf,
        status_sock: PathBuf,
    },
    Command {
        argv: Vec<OsString>,
        read_only: bool,
    },
}

pub struct UiServer {
    tmux_bin: PathBuf,
    socket: PathBuf,
    conf: PathBuf,
    has_remote: bool,
}

impl UiServer {
    pub fn start(
        tmux_bin: &Path,
        work_dir: &Path,
        self_exe: &Path,
        gate_sock: &Path,
        prefix: &str,
        remote: Option<&RemoteWindow>,
        notify_cmd: Option<&[OsString]>,
    ) -> Result<Self> {
        let mut window_count = 1;
        if remote.is_some() {
            window_count += 1;
        }
        if notify_cmd.is_some() {
            window_count += 1;
        }

        let conf = work_dir.join("locked.conf");
        let socket = work_dir.join("ui.sock");
        let content = render_locked_config(self_exe, prefix, window_count)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&conf)
            .with_context(|| format!("create {}", conf.display()))?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        drop(file);

        // Window 0: interactive lock screen pane (multi-arg -> direct execvp, no shell).
        let mut cmd = tmux_cmd(tmux_bin, Some(&socket));
        cmd.args(["-f"])
            .arg(&conf)
            .args(["new-session", "-d", "-s", UI_SESSION, "-n", "lock", "--"])
            .arg(self_exe)
            .args(["lock-pane", "--gate"])
            .arg(gate_sock)
            .args(["--prefix", prefix]);
        run_checked(cmd, "start locked UI tmux server")?;

        let server = Self {
            tmux_bin: tmux_bin.to_path_buf(),
            socket,
            conf,
            has_remote: remote.is_some(),
        };

        let mut next_idx = 1usize;
        if let Some(remote_spec) = remote {
            let target = format!("{UI_SESSION}:{next_idx}");
            match remote_spec {
                RemoteWindow::TermSock { path, status_sock } => {
                    let mut cmd = tmux_cmd(&server.tmux_bin, Some(&server.socket));
                    cmd.args(["new-window", "-d", "-t", &target, "-n", "remote", "--"])
                        .arg(self_exe)
                        .args(["term-pane", "--socket"])
                        .arg(path)
                        .args(["--status-sock"])
                        .arg(status_sock);
                    run_checked(cmd, "create remote term-pane window")?;
                    // Enforce read-only at the tmux server layer too.
                    let mut dis = tmux_cmd(&server.tmux_bin, Some(&server.socket));
                    dis.args(["select-pane", "-d", "-t", &format!("{target}.0")]);
                    run_checked(dis, "disable input on read-only remote pane")?;
                }
                RemoteWindow::Command { argv, read_only } => {
                    ensure!(!argv.is_empty(), "remote command must not be empty");
                    let mut cmd = tmux_cmd(&server.tmux_bin, Some(&server.socket));
                    cmd.args(["new-window", "-d", "-t", &target, "-n", "remote", "--"])
                        .arg(self_exe)
                        .args(["exec-pane", "--"])
                        .args(argv);
                    run_checked(cmd, "create interactive remote window")?;
                    if *read_only {
                        let mut dis = tmux_cmd(&server.tmux_bin, Some(&server.socket));
                        dis.args(["select-pane", "-d", "-t", &format!("{target}.0")]);
                        run_checked(dis, "disable input on read-only remote command pane")?;
                    }
                }
            }
            next_idx += 1;
        }

        if let Some(argv) = notify_cmd {
            ensure!(!argv.is_empty(), "notify command must not be empty");
            let target = format!("{UI_SESSION}:{next_idx}");
            let mut cmd = tmux_cmd(&server.tmux_bin, Some(&server.socket));
            cmd.args(["new-window", "-d", "-t", &target, "-n", "notify", "--"])
                .arg(self_exe)
                .args(["exec-pane", "--"])
                .args(argv);
            run_checked(cmd, "create notify window")?;
        }

        // Always start focused on Window 0 (lock screen).
        let mut sel = tmux_cmd(&server.tmux_bin, Some(&server.socket));
        sel.args(["select-window", "-t", &format!("{UI_SESSION}:0")]);
        run_checked(sel, "select lock window")?;

        Ok(server)
    }

    pub fn spawn_attach(&self) -> Result<Child> {
        let mut cmd = tmux_cmd(&self.tmux_bin, Some(&self.socket));
        cmd.args(["attach-session", "-t", UI_SESSION])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        cmd.spawn().context("attach locked UI tmux client")
    }

    pub fn apply_status(&self, state: &StatusState) {
        let updates = [
            ("@screen_state", state.screen.as_str()),
            ("@mic_state", state.mic.as_str()),
        ];
        for (opt, val) in updates {
            let _ = tmux_cmd(&self.tmux_bin, Some(&self.socket))
                .args(["set-option", "-g", opt, val])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let unread = state.unread.to_string();
        let _ = tmux_cmd(&self.tmux_bin, Some(&self.socket))
            .args(["set-option", "-g", "@notify_unread", &unread])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = tmux_cmd(&self.tmux_bin, Some(&self.socket))
            .args(["refresh-client", "-S"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    pub fn clear_remote_history(&self) {
        if !self.has_remote {
            return;
        }
        let _ = tmux_cmd(&self.tmux_bin, Some(&self.socket))
            .args(["clear-history", "-t", &format!("{UI_SESSION}:1.0")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    pub fn shutdown(&self) {
        let _ = tmux_cmd(&self.tmux_bin, Some(&self.socket))
            .args(["kill-server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_file(&self.conf);
    }
}

impl Drop for UiServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn wait_child_exit(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Clone, Debug)]
pub struct UserTmuxSpec {
    pub tmux_bin: PathBuf,
    pub socket: Option<PathBuf>,
    pub label: Option<String>,
    pub session: String,
    pub config: Option<PathBuf>,
}

/// Attaches the foreground VT/PTY to the full-capability user tmux server,
/// creating the session if it does not already exist.
pub fn attach_user_tmux(spec: &UserTmuxSpec) -> Result<Child> {
    let mut cmd = Command::new(&spec.tmux_bin);
    cmd.env_remove("TMUX").env_remove("TMUX_PANE");
    if let Some(conf) = &spec.config {
        cmd.arg("-f").arg(conf);
    }
    if let Some(sock) = &spec.socket {
        cmd.arg("-S").arg(sock);
    } else if let Some(label) = &spec.label {
        cmd.arg("-L").arg(label);
    }
    cmd.args(["new-session", "-A", "-s", &spec.session])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    cmd.spawn().context("attach user tmux")
}

fn tmux_cmd(bin: &Path, socket: Option<&Path>) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_remove("TMUX").env_remove("TMUX_PANE");
    if let Some(sock) = socket {
        cmd.arg("-S").arg(sock);
    }
    cmd
}

fn run_checked(mut cmd: Command, action: &str) -> Result<()> {
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to execute tmux to {action}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{action} failed ({}): {}", output.status, stderr.trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_config_hardens_key_tables_and_escapes() {
        let cfg = render_locked_config(Path::new("/opt/bin/lock-tmux"), "C-]", 3).unwrap();
        for required in [
            "set -g default-shell '/opt/bin/lock-tmux'",
            "unbind-key -a -T root",
            "unbind-key -a -T prefix",
            "unbind-key -a -T copy-mode",
            "unbind-key -a -T copy-mode-vi",
            "set -g mouse off",
            "set -g allow-passthrough off",
            "set -g allow-rename off",
            "set -g automatic-rename off",
            "set -g set-titles off",
            "set -g set-clipboard off",
            "set -g lock-after-time 0",
            "set -g status-interval 0",
            "bind-key -T prefix C-] send-prefix",
            "bind-key -T prefix 0 select-window -t :=0",
            "bind-key -T prefix 2 select-window -t :=2",
        ] {
            assert!(cfg.contains(required), "missing directive: {required}");
        }
        for forbidden in [
            "command-prompt",
            "new-window",
            "split-window",
            "detach-client",
            "run-shell",
            "#(",
        ] {
            assert!(
                !cfg.contains(forbidden),
                "unexpected directive: {forbidden}"
            );
        }
    }
}
