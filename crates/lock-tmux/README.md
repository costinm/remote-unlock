# lock-tmux

Fail-closed console locker that runs a **locked-down, shell-free `tmux` UI** on the foreground VT while locked, and hands the VT off to your full-capability **user `tmux`** session on PIN/OCRA or remote `unlock` — automatically re-locking when you detach.

## How it works

Two completely separate `tmux` servers are used:

1. **Locked UI `tmux` server** (private `0700` socket, generated config, no shells):
   - **Window 0 (`lock`)**: thin lock-screen TUI (`lock-pane`). Forwards keystrokes over a private `gate.sock` to the outer supervisor, which owns `LocalAuth` (`pin.hash`, `ocra.key`) and `/run/user/<uid>/seat-local/lock.sock`.
   - **Window 1 (`remote`)**: by default runs `term-pane` on `console-term.sock` (compatible with [tmux-deck](../tmux-deck/README.md) and `ssh -T host lock-tmux term`), read-only at both the `tmux` server (`select-pane -d`) and pane bridge layers. Optionally runs an interactive `--remote-cmd` with `TMUX` env stripped.
   - **Window 2 (`notify`, optional)**: runs `remote-notify tui --as-locked-display` (`--notify`) or a custom `--notify-cmd` via `exec-pane` (`TMUX` stripped, `PR_SET_NO_NEW_PRIVS`).
   - **Protected top status bar**: shows active window, `LOCKED` badge, `SCREEN:<state>`, `MIC:<state>`, and `MSG:<unread>` using static format expressions and sanitized `@` options (`@lock_state`, `@screen_state`, `@mic_state`, `@notify_unread`).
2. **User `tmux` server** (your normal full-capability session):
   - On PIN/OCRA or remote `unlock`, the supervisor tears down the locked UI `tmux`, resets the VT, and runs `tmux new-session -A -s <user-session>`.
   - When you detach (`Ctrl-b d`) or the client exits, the supervisor resets the VT and immediately re-enters the locked UI `tmux`.
   - If the locked UI `tmux` server or client crashes while locked, the supervisor fails closed and restarts the locked UI without ever touching the user `tmux`.

## Security hardening

- All default `tmux` key tables (`root`, `prefix`, `copy-mode`, `copy-mode-vi`) are wiped and `mouse` is disabled. Only `<prefix> 0..N`, `<prefix> n/p`, and `<prefix> <prefix>` (`send-prefix`) are bound.
- `default-shell` points to `lock-tmux` itself (which rejects `-c`), `default-command` is empty, and all panes are spawned via multi-argument `execvp` (no shell).
- `allow-passthrough`, `allow-rename`, `automatic-rename`, `set-titles`, `set-clipboard`, and `lock-command` are disabled; `history-limit` is `1` and remote history is cleared on disconnect.
- Status updates (`lock-tmux status`) only accept `[A-Za-z0-9_-]{1,16}` tokens and integer counts, blocking `#(...)` tmux format injection.
- Never uses stock `tmux lock-command` (which fails open; see `python3 crates/lock-tmux/tmux_lock_probe.py`).

## Quick start

```sh
# Preview safely inside any terminal/PTY (exits cleanly after one detach with --once):
lock-tmux run --user-session main --notify --once

# Dedicated Linux VT (managed by mesh-init / systemd with Restart = always):
lock-tmux lock --user-session main --notify

# Update protected status indicators from other services (e.g. remote-audio / remote-notify):
lock-tmux status --mic LIVE --unread 3
lock-tmux status --preview --screen MASTER --mic OFF

# Connect tmux-deck to Window 1 while locked:
tmux-deck 'cmd:ssh -T host lock-tmux term'

# Run an interactive remote PTY in Window 1 (Ctrl-] Ctrl-] forwards literal Ctrl-]; Ctrl-] 0 returns to lock):
lock-tmux run --remote-cmd ssh --remote-arg -t --remote-arg master-host
```

## Isolated tests

```sh
cargo test -p lock-tmux
python3 crates/lock-tmux/tests/lock_ui_smoke.py target/debug/lock-tmux
python3 crates/lock-tmux/tmux_lock_probe.py
```
