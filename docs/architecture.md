# Architecture and threat model

## Design goals and threat model

This toolkit targets one owner operating multiple Linux machines with varying trust levels, without PAM, `/etc/shadow`, or setuid helpers. Only the boot/service supervisor (such as `mesh-init` or `systemd`) runs as root.

- **No network listener:** IPC uses local Unix sockets with peer credentials or inherited socketpairs (`--service-fd`). Remote machines connect over an existing authenticated SSH or mesh channel before invoking `unlock` or forwarding a socket.
- **No reusable passwords on secondary hosts:** A compromised host should never capture a login, disk-encryption, or SSH key secret.
- **Fail closed:** Wayland locking uses `ext-session-lock-v1` (the compositor keeps outputs hidden if the client dies); console/DRM gates run under a supervisor that never falls back to a shell on error.
- **Not isolated against same-UID compromise or root:** Same-UID processes, `ptrace`, binary replacement, and root are outside the lock boundary unless UID separation is enabled.

## UID separation (`ui` vs. apps)

Running desktop applications under the same UID as the locker allows any app process to connect directly to `/run/user/<uid>/seat-local/lock.sock` or read `~/.config/remote-unlock/`. Splitting UIDs closes this gap:

1. **Dedicated `ui` account:** Runs the Wayland compositor (`labwc`), `lock-wayland`, `lock-greeter`, and `wayland-broker`.
2. **Per-app accounts:** Applications run under separate non-root UIDs via [wayland-run](../crates/wayland-launch/README.md), which binds a private Wayland socket in the app's runtime directory and registers it with `wayland-broker` over `wp_security_context_manager_v1`.
3. **Kernel-authenticated tagging:** `wayland-broker` reads `SO_PEERCRED` from the requesting socket and labels the security context `uid-<peer_uid>`. Apps under that UID share the listener until the compositor exits.
4. **Console account:** Console shells and `tmux` run on a separate VT under a non-`ui` account (or the same account if graphics are not separated).

Apps behind `wp_security_context_manager_v1` rely on the compositor to restrict privileged Wayland globals (`ext-session-lock-v1`, virtual keyboard/pointer, etc.) while kernel filesystem permissions isolate them from `ui`'s `/run/user/<ui_uid>/seat-local/lock.sock` and `~/.config/remote-unlock/`.

## Lock lifecycle matrix

| Stage | Console (no graphics) | Graphics (Wayland) |
|---|---|---|
| **Pre-session gate** (starts new session) | `lock-console` (launches login shell or `LOCK_CONSOLE_GRAPHICS`) | `lock-greeter` (holds KMS scanout, launches compositor) |
| **Active session lock** (keeps apps running) | [lock-tmux](../crates/lock-tmux/README.md) *(planned)* | `lock-wayland` (holds `ext-session-lock-v1`) |

`lock-console` and `lock-greeter` do not switch UIDs (`NoNewPrivileges = true`). To separate the console UID from the `ui` UID, run `lock-console` on one VT for shell/tmux and `lock-greeter` on another VT as `ui` to start `labwc`.

## Layered unlock methods

| Scenario | Mechanism | Status |
|---|---|---|
| **Networked (default)** | Trusted device runs `unlock` as locker UID over SSH/mesh, or supervisor sends `unlock\n` on `--service-fd N` | Implemented in `lock-common`, `lock-wayland`, `lock-console`, `lock-greeter` |
| **Low-trust active local use** | Salted `$scrypt$` PHC PIN/passphrase (`unlock pin` -> `pin.hash`), separate from disk/SSH secrets | Implemented in `lock-common::auth` for all three lockers |
| **Offline (no network)** | `OCRA-1:HOTP-SHA256-8:QN08` (`unlock ocra init` -> `ocra.key`, `XXXX-XXXX` challenge + `unlock ocra respond`) | Implemented in `lock-common::ocra` + `lock-common::auth` for all three lockers |
| **Primary-machine 2FA** | USB FIDO2 (`ES256` + client PIN + UP/UV) | Deferred TODO after `lock-tmux`; see [usb-fido2](../experiments/usb-fido2/README.md) |

Local auth details:
- `lock-common::auth::Verifier` runs a single prompt across all frontends (`PIN`, `OCRA code`, or `PIN or OCRA`). When both are enrolled, the active OCRA code is checked first in constant time, falling back to the background `scrypt` worker.
- Consecutive failures escalate backoff (`1s → 2s → 5s → 15s → 30s`) persisted in `$XDG_RUNTIME_DIR/seat-local/auth.state` and cleared on any successful unlock (including remote `unlock`). OCRA challenges expire after 2 minutes or 3 failed attempts and rotate automatically.
- Keep `libfido2` and hardware tooling out of the static musl lockers when FIDO2 2FA is added later; run it as an external verifier that triggers `unlock` or `--service-fd`.

## Locked-screen and input reuse

- **Raw VT multi-display (`lock-console --term` + `tmux-deck`):** Streams raw Linux VT output (`DATA` + `RESIZE` frames on `console-term.sock`) so one master `tmux` server renders native-resolution, full-color grouped sessions across locked consoles while your controller keyboard switches focus (`Ctrl+] 0..9`). See [tmux-deck](../crates/tmux-deck/README.md).
- **Passive & remote display:** Locked or greeter screens listen on a separate Unix stream socket for length-prefixed plain ASCII frames (`0..=4096` bytes, 4 fps) rendered below locker-owned chrome. See [Passive and remote displays](remote-display.md).
- **Console sharing (`--share`):** Opt-in rolling ASCII log preview in `lock-console` requiring explicit local consent (`v` view-only, `i` return printable ASCII keys). See [Experimental console sharing](console-sharing.md).
- **Input routing (`mesh-input`):** Grabs a physical `/dev/input/event*` keyboard and forwards key/relative-pointer events via `/dev/uinput` receivers (`Ctrl+U` prefix). No session/lock isolation yet. See [Mesh input prototype](mesh-input.md).
- **E-ink / framebuffer:** [kindle-fb](../experiments/kindle-fb/README.md) probes packed 8-bit grayscale `/dev/fb0` writes (no e-ink refresh ioctl).

## Runtime and filesystem contract

| Path / Variable | Purpose | Permissions / Rules |
|---|---|---|
| `/run/user/<uid>/seat-local/lock.sock` | Canonical same-UID unlock endpoint | Ignores `XDG_RUNTIME_DIR`. Parent `/run/user/<uid>` must exist, be owned by UID, non-symlink, mode `0700` or `0750` (not `g+w`/`o+w`); child `seat-local` created mode `0700`. |
| `$XDG_RUNTIME_DIR/seat-local/` | `display.sock`, `display-preview.sock`, `notify.sock`, `console-term*.sock`, `console-share.sock`, `watch.lock`, `auth.state` | Falls back to `/run/user/<uid>/seat-local/`. Created `0700`; never repairs unsafe entries. |
| `$XDG_CONFIG_HOME/remote-unlock/pin.hash` | Shared `$scrypt$` PHC local PIN/passphrase | Falls back to `$HOME/.config/remote-unlock/pin.hash`. Owned regular file, mode `0600`, `<= 4 KiB`, `ln` in `10..=18`, requires `--force` to replace. |
| `$XDG_CONFIG_HOME/remote-unlock/ocra.key` | Per-machine 32-byte raw OCRA key (`QN08`) | Falls back to `$HOME/.config/remote-unlock/ocra.key`. Owned regular file, mode `0600`, exact 32 bytes, requires `--force` to replace. |
| `WAYLAND_SOCKET` / `WAYLAND_DISPLAY` | Compositor connection for `lock-wayland` | `lock` prefers `WAYLAND_SOCKET`, else `WAYLAND_DISPLAY` (default `wayland-0`). `watch` requires named display. |

Stale locker sockets are never unlinked automatically on bind; inspect and remove orphaned socket files only after confirming no locker owns them.

## Supervisor contract

For `lock-console` and `lock-greeter`:
- Run as a non-root user with matching real and effective UIDs and an existing `/run/user/<uid>`.
- Attach stdin, stdout, and stderr exclusively to a dedicated foreground controlling Linux VT (`/dev/tty1`–`/dev/tty63`), with no `getty` or parallel session.
- Never start a fallback shell on failure, EOF, or signal; set `Restart = "always"` in production if the gate should return after session exit, and set `NoNewPrivileges = true`.
- See [examples/greeters/](../examples/greeters/) for service unit examples.

## Roadmap / TODO

1. [lock-tmux](../crates/lock-tmux/README.md): active console `tmux` session locking via external VT wrapper.
2. FIDO2 2FA: hardware key authentication for the primary trusted machine ([experiments/usb-fido2](../experiments/usb-fido2/README.md)).
