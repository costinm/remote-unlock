# Remote unlock

PAM-free, non-root, static-musl seat and session toolkit for single-user, multi-machine Linux setups where only the supervisor (`mesh-init`, `systemd`, etc.) runs as root.

Early-stage prototypes; **not a security-audited replacement for a mature locker**.

## Core model

- **Unified lock lifecycle:** `lock-console` (VT) and `lock-greeter` (DRM) hold a seat before a session starts; `lock-tmux` (planned) and `lock-wayland` keep running sessions locked.
- **Compositor/app UID split:** Run the compositor, `lock-wayland`, and `wayland-broker` under a dedicated `ui` UID, and launch applications under separate UIDs with `wayland-run` (`wp_security_context_manager_v1`). App UIDs cannot reach `ui`'s unlock socket, passphrase file, or privileged Wayland globals.
- **Layered unlock methods:** Approve over SSH/mesh (`unlock`), use an optional local `scrypt` PIN/passphrase on low-trust active devices (`unlock pin`), or unlock offline with RFC 6287 OCRA (`unlock ocra init` + `unlock ocra respond`).
- **Locked-screen & input reuse:** Drive locked consoles as full-color raw-VT `tmux` screens from one keyboard (`lock-console --term` + `tmux-deck`), stream read-only snapshots (`--passive-display`, `--remote-display`), preview console log sharing (`--share`), or route physical input across hosts (`mesh-input`).

## Components

| Component | Status | Role |
|---|---|---|
| [lock-common](crates/lock-common/src/lib.rs) | Usable | Shared unlock IPC (`/run/user/<uid>/seat-local/lock.sock`), `unlock` CLI (`unlock`, `pin`, `ocra`), `scrypt` PIN + `OCRA` auth, VT input helper, passive display receiver |
| [lock-wayland](crates/lock-wayland/README.md) | Usable | Wayland `ext-session-lock-v1` locker, `ext-idle-notify-v1` watcher, service-FD capability |
| [lock-console](crates/lock-console/README.md) | Usable | Non-root Linux VT login gate with shell/graphics menu, raw VT display (`--term`), passive display, and experimental log sharing |
| [tmux-deck](crates/tmux-deck/README.md) | Usable | Multi-display `tmux` controller with Synergy-style keyboard focus switching across locked `lock-console --term` screens |
| [wayland-launch](crates/wayland-launch/README.md) | Usable | Wayland security-context broker and launcher (`wayland-broker`, `wayland-run`) for per-app UIDs |
| [remote-notify](crates/remote-notify/README.md) | Usable | D-Bus `org.freedesktop.Notifications` daemon, Maildir inbox, locked-display & Wayland popup router, `tmux` notifier, and console TUI |
| [ui](ui/README.md) | Usable | Opt-in `x86_64-linux` Wayland/`labwc` desktop and browser Nix profiles (`#hostui` / `#ui`, `#chrome`, `#firefox`, `#way-secure`, `#graphics-drivers`) |
| [lock-greeter](docs/greeter.md) | Prototype | Direct KMS/DRM greeter with passive display and local PIN/OCRA |
| [mesh-input](docs/mesh-input.md) | Prototype | `evdev`-to-`uinput` input router over same-UID Unix sockets |
| [mesh-mic](crates/mesh-mic/README.md) | Prototype | Modular remote mic router (RTP + Wyoming TCP) with headset priority, room handoff, and locker mic badge |
| [lock-tmux](crates/lock-tmux/README.md) | Prototype | Fail-closed VT wrapper running a locked-down, shell-free `tmux` UI while locked and handing off to the full user `tmux` session on unlock |
| [ocra-demo](experiments/ocra-demo/README.md) | Experiment | Standalone `QN20` OCRA reference (superseded by `lock-common` + `unlock ocra`) |
| [usb-fido2](experiments/usb-fido2/README.md) | Experiment | Offline USB CTAP2 / `libfido2` probe (future 2FA TODO for primary machine) |
| [kindle-fb](experiments/kindle-fb/README.md) | Experiment | ARMv7 `/dev/fb0` text smoke probe |

## Quick start

```sh
nix profile install .

# Inside a Wayland session:
lock-wayland lock

# From another authorized session (e.g. SSH) as the same user:
unlock

# Optional local PIN/passphrase or offline OCRA key (shared by all lock frontends):
unlock pin                          # enroll ~/.config/remote-unlock/pin.hash
unlock ocra init                    # generate ~/.config/remote-unlock/ocra.key
unlock ocra respond /path/to/ocra.key 1234-5678
```

Test on a session you can recover from another terminal or SSH login.

## Roadmap / TODO

1. [lock-tmux](crates/lock-tmux/README.md): external VT wrapper to lock active console `tmux` sessions without failing open.
2. FIDO2 2FA: hardware security key unlock for the primary trusted machine (see [experiments/usb-fido2](experiments/usb-fido2/README.md)).

## Documentation

- [Architecture and threat model](docs/architecture.md)
- [Operations and runtime settings](docs/operations.md)
- [Notifications user guide](docs/notifications-guide.md)
- [Building and isolated tests](docs/building.md)
- [Passive and remote displays](docs/remote-display.md)
- [Experimental console sharing](docs/console-sharing.md)
- [Remote audio and Bluetooth media (design)](docs/remote-audio.md)
- [Direct DRM greeter prototype](docs/greeter.md)
- [Mesh input prototype](docs/mesh-input.md)
- [User UI and browser profiles](ui/README.md)
- Crate READMEs: [lock-wayland](crates/lock-wayland/README.md), [lock-console](crates/lock-console/README.md), [tmux-deck](crates/tmux-deck/README.md), [lock-tmux](crates/lock-tmux/README.md), [wayland-launch](crates/wayland-launch/README.md), [remote-notify](crates/remote-notify/README.md)
