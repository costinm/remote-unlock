# Architecture and threat model

## Design goals

One owner operates devices with different trust levels. Each device owns
its local session and enforces access to its resources. Basic local operation
must survive a network partition or gateway outage.

- **Lock approval stays local:** Lockers use Unix sockets with peer credentials or inherited socketpairs (`--service-fd`). Remote machines connect over an authenticated SSH or mesh channel before invoking `unlock`. Input, microphone and playback services have separate permissions and transports.
- **No reusable passwords on secondary hosts:** A compromised host should never capture a login, disk-encryption, or SSH key secret.
- **Fail closed:** Wayland locking uses `ext-session-lock-v1` (the compositor keeps outputs hidden if the client dies); console/DRM gates run under a supervisor that never falls back to a shell on error.
- **Not isolated against same-UID compromise or root:** Same-UID processes, `ptrace`, binary replacement, and root are outside the lock boundary unless UID separation is enabled.

## Failure and recovery requirements

These are design requirements. Verify them with the
[two-laptop trial](mesh-resource-plan.md#2-reach-daily-use-parity-on-two-laptops).

| Failure | Required behavior |
|---|---|
| Network, discovery or gateway unavailable | Keep local locking and enrolled offline authentication available. Reject new remote grants. Enforce expiry locally. |
| Credentials expire | Report the affected route. Renew through a trusted path; never broaden permissions or silently switch identities. |
| Input destination disappears | Release held input, stop delivery and show the lost route. Never send subsequent typing to a fallback target. |
| Optional panel, renderer or publisher fails | Disable the failing feature. Keep idle locking and authentication working. |
| Locker exits during a confirmed lock | Keep the session hidden. Recover through a trusted supervisor or authenticated administration path. |
| Launch or approval response is lost | Report an unknown outcome. Check authoritative state before another attempt. |

The bar may share a process with the locker. Keep optional services out of
the authentication decision. Report compositor-confirmed lock state separately
from a pending lock request. A blank screen alone proves neither.

## Bar frontends

- Keep one [`bar::Status`](../crates/lock-common/src/bar/status.rs) per frontend.
  Call `refresh` at startup, on minute boundaries and on power events. Draw
  `clock.text` and `battery.label().text` when a battery is present. Use
  `Battery::warning` for persistent emphasis and `Status::warning` for previews.
- Use [`launcher::route` and `LaunchPolicy`](../crates/lock-common/src/launcher/identity.rs)
  for identity choices. Recheck the route before launch. Only ordinary desktop
  entries can change identity; fixed accounts keep their supervisor template.
- Frontends own input, layout, drawing and event subscriptions. Shared logic
  runs in process. Test it with `cargo test --locked -p lock-common --lib`.

## Desktop and application UIDs

The Apps launcher permits same-UID desktop entries by default. Set
`LOCK_WAYLAND_LOCAL_APPS=0` to suppress automatic same-UID launches. Review
explicit menu actions and supervisor units separately. The launcher setting
does not restrict other ways of starting a process in the session.

Running desktop applications under the same UID as the locker allows any app process to connect directly to `/run/user/<uid>/seat-local/lock.sock` or read `~/.config/remote-unlock/`. Splitting UIDs closes this gap:

| UID | Role |
|---:|---|
| 0 | `root`: supervisor and privileged host operations |
| 150 | `ssh-mesh`: authenticated SSH, impersonation and application launches |
| 1000 | `system` (AID_SYSTEM): compositor, locker, bar, brokers and application launcher |
| 2000 | `shell` (AID_SHELL): trusted shell with compartment launch access |
| 2900 | `admin`: host service configuration, reload, shutdown and observation |
| 10000–19999 | Application profiles, one numeric UID/GID per profile |

InitOS assigns `admin` the first Android OEM-reserved ID. The root supervisor
reads `/home/admin/etc/mesh-init`. Those units can currently run as root.
Only root can pivot the host supervisor or change its configuration directories.
System, ssh-mesh and shell
can run code inside any application profile. Protect `/home/system` and
`/run/user/1000` from application UIDs.

Each profile uses [wayland-run](../crates/lock-wayland/launch.md) to pass a
private listener to the bar. The bar checks `SO_PEERCRED` and labels the
security context `uid-<peer_uid>`. The compositor must restrict privileged
Wayland globals such as session locking and virtual input.

### Desktop launch policy

Ordinary desktop entries use [private compartments](../crates/lock-wayland/launch.md#numeric-compartments)
by default. Only the desktop UID interprets `Exec`. `mesh-init` tracks each
invocation independently. The bar and compositor shortcuts share `bar.toml`
defaults. A failed compartment launch never retries under the desktop UID.

**TODO (low priority):** Move `desktop-cache` to a separate UID managed by
`mesh-init`. Keep menu reads fast with read-only FVal4 snapshots.

**TODO: Remote application catalogs.** Generate `applications.fval` locally
on each host and transfer snapshots to the desktop. Keep each snapshot tied
to its source host. Show remote apps only while that host is active, and
route launches back to it for authorization.

With [numeric compartments](../crates/lock-wayland/launch.md#numeric-compartments),
the trusted UI chooses a profile, executable and arguments. `mesh-init`
authenticates the UI, assigns the persistent numeric UID/GID and launches
each request in its own cgroup through `start_terminal`. Applications in
one profile share files and broker access. Protect the UI home using Unix
permissions. Distinct UIDs alone do not isolate public files or the network.

Future options include portal-mediated file access, containers and VMs.

## Lock lifecycle matrix

| Stage | Console (no graphics) | Graphics (Wayland) |
|---|---|---|
| **Pre-session gate** (starts new session) | `lock-console` launches the configured user's login shell | `lock-console` hands off to `LOCK_CONSOLE_GRAPHICS` |
| **Active session lock** (keeps apps running) | No default shell locker | `lock-wayland` holds `ext-session-lock-v1` |

The supervisor starts `lock-console` as one fixed user. Both launch options
inherit that UID. Use separate supervised VTs to separate users. Direct
[DRM login](greeter.md) and [tmux locking](../crates/lock-tmux/README.md) are opt-in experiments.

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

The following describes current implementations. For remote use of display,
input, audio, storage and compute, see [Mesh resources](mesh-resources.md)
and the [implementation plan](mesh-resource-plan.md).

- **Raw VT multi-display (`lock-console --term` + `tmux-deck`):** Streams raw Linux VT output (`DATA` + `RESIZE` frames on `console-term.sock`) so one master `tmux` server renders native-resolution, full-color grouped sessions across locked consoles while your controller keyboard switches focus (`Ctrl+] 0..9`). See [tmux-deck](../crates/tmux-deck/README.md).
- **Passive & remote display:** Locked or greeter screens listen on a separate Unix stream socket for length-prefixed plain ASCII frames (`0..=4096` bytes, 4 fps) rendered below locker-owned chrome. See [Passive and remote displays](remote-display.md).
- **Console sharing (`--share`):** Opt-in rolling ASCII log preview in `lock-console` requiring explicit local consent (`v` view-only, `i` return printable ASCII keys). See [Experimental console sharing](console-sharing.md).
- **Input routing (`mesh-input`):** Grabs a physical `/dev/input/event*` keyboard and forwards key/relative-pointer events via `/dev/uinput` receivers (`Ctrl+U` prefix). No session/lock isolation yet. See [Mesh input prototype](mesh-input.md).
- **E-ink / framebuffer:** [kindle-fb](../experiments/kindle-fb/README.md) probes packed 8-bit grayscale `/dev/fb0` writes (no e-ink refresh ioctl).

## Runtime and filesystem contract

| Path / Variable | Purpose | Permissions / Rules |
|---|---|---|
| `/run/user/<uid>/seat-local/lock.sock` | Canonical same-UID unlock endpoint | Ignores `XDG_RUNTIME_DIR`. Parent `/run/user/<uid>` must exist, be owned by UID, non-symlink, mode `0700` or `0750` (not `g+w`/`o+w`); child `seat-local` created mode `0700`. |
| `/run/user/<uid>/seat-local/lock-request.sock` | Same-UID lock controller for managed sessions | Send `lock\n` and half-close; `OK\n` acknowledges acceptance. If no controller is bound, the CLI sends the same request to `lock.sock`, where a ready locker acknowledges it without approving unlock. |
| `$XDG_RUNTIME_DIR/seat-local/` | `display.sock`, `display-preview.sock`, `notify.sock`, `console-term*.sock`, `console-share.sock`, `watch.lock`, `auth.state` | Falls back to `/run/user/<uid>/seat-local/`. Created `0700`; never repairs unsafe entries. |
| `$XDG_CONFIG_HOME/remote-unlock/pin.hash` | Shared `$scrypt$` PHC local PIN/passphrase | Falls back to `$HOME/.config/remote-unlock/pin.hash`. Owned regular file, mode `0600`, `<= 4 KiB`, `ln` in `10..=18`, requires `--force` to replace. |
| `$XDG_CONFIG_HOME/remote-unlock/ocra.key` | Per-machine 32-byte raw OCRA key (`QN08`) | Falls back to `$HOME/.config/remote-unlock/ocra.key`. Owned regular file, mode `0600`, exact 32 bytes, requires `--force` to replace. |
| `WAYLAND_SOCKET` / `WAYLAND_DISPLAY` | Compositor connection for `lock-wayland` | `lock` prefers `WAYLAND_SOCKET`, else `WAYLAND_DISPLAY` (default `wayland-0`). `watch` requires named display. |

On Linux the watcher probes `lock.sock` with a datagram socket. A live stream
socket returns `EPROTOTYPE` even before `listen`; a dead endpoint returns
`ECONNREFUSED`. A new locker can reclaim only a dead, same-UID socket after
checking its inode under the directory lock. Never remove a live socket.

## General rules

- avoid PAM, `/etc/passwd` and `/etc/shadow` - identity and authorization are core mesh features.
- no setuid helpers or `sudo` - all priviledged operations use authentication and 'ssh'/mesh operations.
- avoid splitting code in multiple processes with IPC overhead: modular monolith is simpler and faster. If it is long running/persistent and can't be moved to a lower-privilege user - it can run in the main process.
- split functionality to separate processes if it is large, has deps or can be short lived.

## Supervisor contract

For `lock-console` and `lock-greeter`:
- Run as a non-root user with matching real and effective UIDs and an existing `/run/user/<uid>`.
- Attach stdin, stdout, and stderr exclusively to a dedicated foreground controlling Linux VT (`/dev/tty1`–`/dev/tty63`), with no `getty` or parallel session.
- Never start a fallback shell on failure, EOF, or signal; set `Restart = "always"` in production if the gate should return after session exit, and set `NoNewPrivileges = true`.
- See [examples/greeters/](../examples/greeters/) for service unit examples.

See the [implementation plan](mesh-resource-plan.md) for priorities.
