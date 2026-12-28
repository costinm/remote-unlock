# Passive and remote displays

Wayland examples use the developer harness. Build it with
`cargo build -p lock-wayland --example wayland-standalone` and add
`target/debug/examples` to `PATH`. The installed bar takes no arguments.

Locked consoles, locked Wayland sessions, and the DRM greeter can display one-way plain ASCII snapshots pushed over a local same-UID Unix socket. This is **not** a PTY, screen share, video stream, or input channel. For full raw-VT multi-display `tmux` on locked consoles, see [tmux-deck](../crates/tmux-deck/README.md); for experimental interactive ASCII log sharing on the console, see [Experimental console sharing](console-sharing.md).

## Passive tmux displays (`--passive-display`)

Start the receiver automatically on each display machine as the locker account:

```sh
# Test safely without locking:
lock-console run --passive-display    # in a terminal
wayland-standalone run --passive-display    # in a Wayland window

# Real lock / greeter usage:
lock-console lock --passive-display   # dedicated Linux VT
wayland-standalone lock --passive-display
lock-greeter lock /dev/dri/card0 /absolute/path/to/start-labwc
```

Passive mode opens its receiver immediately (after compositor confirmation for `lock-wayland`), keeps the display awake, shows its `unix://...` socket path, clears content when the sender disconnects, and accepts subsequent senders. Press `Esc` to return to the lock prompt (or exit `run` preview).

On the controller machine, list tmux panes and forward each display's socket over SSH (strip the `unix://` prefix):

```sh
tmux list-panes -a -F '#{pane_id} #{session_name}:#{window_index} #{pane_title}'

dir=$(mktemp -d)
ssh -fNT -o ExitOnForwardFailure=yes -L "$dir/left:/run/user/1000/seat-local/display.sock" user@left
ssh -fNT -o ExitOnForwardFailure=yes -L "$dir/right:/run/user/1000/seat-local/display.sock" user@right
python3 bin/tmux-display.py %3 "$dir/left" &
python3 bin/tmux-display.py %7 "$dir/right"
```

`bin/tmux-display.py` snapshots `tmux capture-pane` every 0.5s without attaching a client or resizing the pane.

## On-demand Wayland display (`--remote-display`)

For manual opt-in listening rather than auto-listening:

```sh
wayland-standalone run            # preview window (no session lock or unlock socket)
wayland-standalone lock --remote-display
```

Press **F2** or click **Remote Display** on the top bar to open a one-shot receiver with a 30-second connection timeout. Any disconnect, malformed frame, inactivity blanking, `Esc`, or clicking **Back**/**Unlock** closes the receiver and restores the normal view.

## Wire protocol and socket paths

Senders push length-prefixed frames over the Unix stream socket:
- **Frame format:** 4-byte big-endian unsigned length (`0..=4096`) followed by that many bytes.
- **Sanitization:** Each complete frame replaces the previous screen contents (polled up to 4 fps). Only printable ASCII (`0x20..=0x7e`) and `\n` are kept; all other bytes become `?`. Content is clipped below locker-owned status chrome.

Minimal Python sender:

```sh
python3 -c '
import socket, struct, sys
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
    s.connect(sys.argv[1])
    for line in sys.stdin:
        frame = line.rstrip("\n").encode("ascii", errors="replace")[:4096]
        s.sendall(struct.pack("!I", len(frame)) + frame)
' /path/to/forwarded.sock
```

All sockets live inside `$XDG_RUNTIME_DIR/seat-local/` (fallback `/run/user/<uid>/seat-local/`), created mode `0700`, and accept only same-UID peers. Existing socket files are never overwritten on bind.

| Mode | Socket filename | Timeout / Reconnect |
|---|---|---|
| `wayland-standalone lock --remote-display` (F2) | `display.sock` | 30s wait, one-shot |
| `wayland-standalone run` (F2) | `display-preview.sock` | 30s wait, one-shot |
| `wayland-standalone lock --passive-display` | `display.sock` | Persistent until Esc/unlock |
| `wayland-standalone run --passive-display` | `display-preview.sock` | Persistent until Esc/close |
| `lock-console lock --passive-display` | `display.sock` | Persistent until Esc/unlock |
| `lock-console run --passive-display` | `display-preview.sock` | Persistent until Esc |
| `lock-greeter lock ...` | `display.sock` | Persistent until unlock |
