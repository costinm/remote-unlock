# tmux-deck

Multi-display `tmux` controller that drives your local terminal (`0`) and up to 9 locked `lock-console --term` displays (`1`–`9`) from one master `tmux` server, with Synergy-style keyboard focus switching.

## How it works

- Each remote display gets a real **grouped `tmux` session** (`tmux new-session -t <master> -s deck-<pid>-<n>`) running in a local PTY (`TERM=linux`), with `aggressive-resize on`.
- Every display shows its own independent window at its own native Linux VT dimensions (`rows × cols` sent by `lock-console`), while sharing one window list across all displays.
- Locked machines stay completely locked (`lock-console` renders raw VT output and never accepts remote keyboard input from a passerby at the locked console).
- When a remote display disconnects, only its view session is closed; your master `tmux` server and all running apps stay alive.

## Usage

On each locked display machine:

```sh
lock-console lock --term
```

On your controller machine:

```sh
# Plain SSH (runs `ssh -T <dest> lock-console term`):
tmux-deck user@display1 user@display2

# Custom transport (e.g. ssh-mesh / fval / custom wrapper):
tmux-deck 'cmd:mesh-ssh display1 lock-console term'

# Direct local or pre-forwarded Unix socket:
tmux-deck unix:/run/user/1000/seat-local/console-term.sock

# Preview locally without locking (in terminal 1, then terminal 2):
lock-console run --term
tmux-deck 'cmd:lock-console term --preview'
```

## Options and controls

- `-s, --session NAME`: master tmux session name (default `main`).
- `-L, --tmux-socket NAME`: tmux server socket (`tmux -L`).
- `-p, --prefix KEY`: focus-switch prefix (`ctrl-]`, `ctrl-u`, `ctrl-a`, `ctrl-\`, `ctrl-^`, `ctrl-g`; default `ctrl-]`).
- `--ssh-cmd CMD`: SSH prefix for host targets (default `"ssh -T"`).
- `--no-local`: drive remote displays only without attaching your local terminal.
- `--no-status-style`: leave tmux `status-style` unchanged on focus switch.

While attached:
- `Ctrl+]` then `0`: focus your local terminal.
- `Ctrl+]` then `1`–`9`: route your keyboard directly into remote display `1`–`9` (highlighted green tmux status bar).
- `Ctrl+]` twice: send a literal `Ctrl+]` to the focused display.
- `Ctrl+]` then `q`: detach `tmux-deck` cleanly (master `tmux` stays running).
