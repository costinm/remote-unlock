# lock-wayland

Standalone, unprivileged Rust `ext-session-lock-v1` locker and idle watcher. No PAM, SUID, root helper, or C `libwayland-client` / `libxkbcommon` linkage.

**Early milestone, not a security-audited locker.** Keep another authorized session open before locking a desktop you rely on.

See [Operations and quick start](../../docs/operations.md), [Building and isolated tests](../../docs/building.md), and [Passive and remote displays](../../docs/remote-display.md).

## Commands and options

```sh
lock-wayland lock [--password] [--local-unlock] [--service-fd N] \
                  [--ssh-host-public-key PATH] [--remote-display | --passive-display]
lock-wayland watch [lock options except --service-fd]
lock-wayland run [--remote-display | --passive-display]
lock-wayland unlock
```

- `lock`: acquire `ext-session-lock-v1`, wait for compositor confirmation (`LOCKED`), then listen on `/run/user/<uid>/seat-local/lock.sock` (unless `--service-fd` is passed without `--local-unlock`). Uses `WAYLAND_SOCKET` if inherited, else `WAYLAND_DISPLAY` (default `wayland-0` in `$XDG_RUNTIME_DIR`).
- `--password`: require an enrolled local `pin.hash` or `ocra.key` (enrolled with `unlock pin` / `unlock ocra init`, and enabled alongside `--service-fd`). Without `--password`, plain `lock` uses whichever local credentials exist, or runs command-only if neither exists; unsafe/corrupt/symlinked files always refuse locking.
- `--service-fd N`: accept `unlock\n` over an inherited unnamed `SOCK_STREAM` socketpair FD after `LOCKED` is printed on stdout. Early traffic, extra bytes, or EOF before confirmation disables the capability. Suppresses the public socket unless `--local-unlock` is also passed.
- `--ssh-host-public-key PATH`: public host key used for the displayed SHA256 fingerprint (default `/etc/ssh/ssh_host_ed25519_key.pub`; displays `unavailable` on missing/invalid key).
- `--remote-display` / `--passive-display`: enable F2 on-demand or automatic read-only text display ([Passive and remote displays](../../docs/remote-display.md)).
- `run`: preview remote/passive display in an ordinary `xdg-shell` window with no session lock, unlock socket, or credential access.
- `watch`: monitor per-seat idle via `ext-idle-notify-v1` (honors compositor idle inhibitors; requires a named `WAYLAND_DISPLAY`, refuses `WAYLAND_SOCKET`) and spawn `lock-wayland lock` when all seats go idle. Serialized via `$XDG_RUNTIME_DIR/seat-local/watch.lock` and defers if `/run/user/<uid>/seat-local/lock.sock` already exists.
- `unlock` (and Rust API `lock_wayland::request_unlock()`): compatibility aliases for `lock_common::request_unlock()`.

## Environment variables

- `LOCK_WAYLAND_IDLE_SECONDS`: idle timeout for `watch` in whole seconds (`1..=4294967`; unset or `0` disables).
- `LOCK_WAYLAND_BLANK_SECONDS`: inactivity seconds after `LOCKED` before drawing black lock surfaces (`1..=4294967`; unset or `0` disables). Clears unsubmitted passphrase text; waking input wakes without authenticating or typing the waking key. Does not set DPMS or suspend.
- `LOCK_WAYLAND_EVENT_SOCKET`: optional absolute Unix datagram socket receiving best-effort nonblocking events (`idle`, `resumed`, `locked`, `unlocked`, `unlock-interaction`).

## Lock-screen UI and local auth behavior

- When local unlock is enabled, the screen shows the local SSH hint (`ssh -l '<user>' -- '<host>' unlock`) refreshed every 5 seconds and the host key SHA256 fingerprint.
- When `pin.hash` and/or `ocra.key` are enrolled: displays `OCRA: XXXX-XXXX` if OCRA is active, and a single prompt (`PIN`, `OCRA code`, or `PIN or OCRA`). `Return`/`KP_Enter` submits (OCRA is checked first in constant time; PIN runs on a background `scrypt` worker thread), `Backspace` deletes one character, `Escape` clears input. Backoff escalates (`1s → 2s → 5s → 15s → 30s`) in `$XDG_RUNTIME_DIR/seat-local/auth.state`. Max 1024 UTF-8 bytes; Compose/dead-key sequences are rejected cleanly; no key repeat or IME.
- Buffers render bitmap `font8x8` text at scale 1 (logical compositor sizes). Any fatal error after locking exits without calling `unlock`, keeping the session locked on compliant compositors.
