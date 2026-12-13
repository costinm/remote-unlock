# Operations and quick start

Both `lock-wayland` and `lock-console` work **without a local password**. Approve locks from another authorized session running as the same UID (such as an existing SSH session) by running `unlock`. Neither locker uses PAM, `/etc/shadow`, or setuid.

> [!CAUTION]
> Always keep a separate SSH or terminal session ready before locking a desktop you rely on. This is early-stage software, not a security-audited locker.

## Install

From the repository root, install the default Nix package into your user profile (no `sudo`):

```sh
nix profile install .
```

This installs `unlock`, `lock-wayland`, `lock-console`, `lock-greeter`, `tmux-deck`, `wayland-broker`, `wayland-run`, `start-labwc`, and example greeter units under `share/mesh-init/greeters/`. For static musl builds without Nix, see [Building and isolated tests](building.md).

## Lock and unlock a Wayland desktop

```sh
# Inside the Wayland session:
lock-wayland lock

# From another authorized session as the same UID (no Wayland env needed):
unlock
```

`lock-wayland lock` requires a compositor supporting `ext-session-lock-v1`. It uses `WAYLAND_SOCKET` if inherited, otherwise `WAYLAND_DISPLAY` (absolute or relative to `$XDG_RUNTIME_DIR`), defaulting to `wayland-0`.

## Optional local PIN and offline OCRA (`unlock`)

Skip local enrollment for remote-only approval. `unlock` is the single user-facing CLI for approving locks and managing local credentials shared by `lock-wayland`, `lock-console`, and `lock-greeter`:

```sh
# Local PIN/passphrase ($XDG_CONFIG_HOME/remote-unlock/pin.hash, salted $scrypt$ PHC):
unlock pin                 # pass --force to replace an existing PIN

# Offline OCRA key ($XDG_CONFIG_HOME/remote-unlock/ocra.key, 32 raw bytes, QN08):
unlock ocra init           # copy key privately to your trusted responder (--force replaces)

# On the trusted offline responder, compute the 8-digit code for the displayed challenge:
unlock ocra respond /path/to/ocra.key 1234-5678
```

Choose a **dedicated local secret**, never a login, disk-encryption, or SSH key passphrase. Files are created mode `0600` under `$XDG_CONFIG_HOME/remote-unlock/` (default `~/.config/remote-unlock/`). Credentials are loaded when a locker starts. After enrolling, approve any existing lock remotely; the next lock accepts remote `unlock`, the PIN, or the displayed 8-digit OCRA challenge (`XXXX-XXXX`). Malformed, symlinked, or wrong-permission credential files refuse locking. Consecutive local failures escalate backoff (`1s → 2s → 5s → 15s → 30s`) in `$XDG_RUNTIME_DIR/seat-local/auth.state` and clear on unlock.

## Runtime paths and environment settings

- **Approval socket:** `/run/user/<uid>/seat-local/lock.sock`. Always uses `/run/user/<uid>` (ignores `XDG_RUNTIME_DIR`), whose parent must already exist, be UID-owned, non-symlink, and not group/other writable, with `seat-local/` created mode `0700`. Only one locker per UID can listen at a time. `lock-console unlock` and `lock-wayland unlock` are aliases for `unlock`.
- **Feature sockets & state:** `display.sock`, `display-preview.sock`, `notify.sock`, `console-term*.sock`, `console-share.sock`, `watch.lock`, and `auth.state` live in `$XDG_RUNTIME_DIR/seat-local/` (fallback `/run/user/<uid>/seat-local/`), created mode `0700`.
- **Wayland timers & events:**
  - `LOCK_WAYLAND_IDLE_SECONDS`: idle auto-lock seconds for `lock-wayland watch` (`ext-idle-notify-v1` + named display required; `0`/unset disables).
  - `LOCK_WAYLAND_BLANK_SECONDS`: seconds before blanking locked surfaces black (`0`/unset disables). Does not turn off monitor power (DPMS) or suspend.
  - `LOCK_WAYLAND_EVENT_SOCKET`: optional absolute Unix datagram socket for best-effort events (`idle`, `resumed`, `locked`, `unlocked`, `unlock-interaction`).
  - See [lock-wayland reference](../crates/lock-wayland/README.md) for `--password`, `--service-fd`, `--local-unlock`, and `--ssh-host-public-key`.
- **Console gate options:**
  - `LOCK_CONSOLE_BLANK_SECONDS`: idle seconds before blanking VT to black (default `60`; `0` disables). First key wakes without changing selection.
  - `LOCK_CONSOLE_GRAPHICS`: optional absolute path to a trusted executable launcher (adds **Start graphics** alongside **Shell**; `Tab` switches selection).

## Gate a console login (administrator setup)

`lock-console lock` gates a **new** login on a dedicated foreground controlling Linux VT (`/dev/tty1`–`/dev/tty63`) with stdin, stdout, and stderr attached to that VT. Never run it in a PTY, over a serial console, inside an existing shell, or alongside a `getty`.

1. Provision `/run/user/<uid>` (mode `0700` or `0750`) for the target non-root account.
2. Disable any `getty` on the chosen VT.
3. Configure your supervisor (e.g., [greeter-console.toml](../examples/greeters/greeter-console.toml)) to start `lock-console lock` as that user with `NoNewPrivileges = true`, no fallback shell on error, and `Restart = "always"` for production gates.
4. Approve from SSH/mesh by running `unlock` as the same UID.

On approval, `lock-console` restores termios, discards queued input, and `execve`s the user's passwd login shell or `LOCK_CONSOLE_GRAPHICS` with a minimal environment (`HOME`, `USER`, `LOGNAME`, `SHELL`, `TERM=linux`, `PATH`, plus `XDG_RUNTIME_DIR` for graphics).

## Related guides

- [InitOS desktop manual setup and daily use](desktop-operations.md)
- Multi-display raw VT `tmux` controller: [tmux-deck](../crates/tmux-deck/README.md)
- Locked-screen text displays: [Passive and remote displays](remote-display.md)
- Experimental VT log sharing: [Experimental console sharing](console-sharing.md)
- Active console `tmux` sessions (why `tmux lock-command` fails open): [lock-tmux](../crates/lock-tmux/README.md)
- Future primary-machine 2FA experiment (TODO after `lock-tmux`): [usb-fido2](../experiments/usb-fido2/README.md)
