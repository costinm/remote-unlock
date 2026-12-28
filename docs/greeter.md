# Direct DRM greeter prototype

Deferred, opt-in build. Use the [single-user console greeter](operations.md#gate-a-console-login-administrator-setup)
for a text login gate or a supervised launcher for labwc.

Prototype KMS/DRM greeter that displays a passive text stream (and optional local PIN/OCRA prompt) on a dedicated VT before launching a Wayland compositor on approval.

## Probe and run

```sh
cargo build --locked --release -p lock-greeter --target x86_64-unknown-linux-musl
target/x86_64-unknown-linux-musl/release/lock-greeter probe /dev/dri/card0
```

`probe` lists connectors without taking DRM master or setting a mode.

For a live test (use a spare machine with SSH recovery open, no compositor running on the card, and a dedicated foreground Linux VT without a `getty`):

```sh
lock-greeter lock /dev/dri/card0 /absolute/path/to/start-labwc
```

Run as the intended non-root owner with DRM/VT permissions and an existing `/run/user/<uid>`.

- **Remote approval:** Run `unlock` as the same UID over SSH. The greeter closes its sockets and DRM FDs, restores the VT to text mode, and `exec`s the launcher.
- **Local PIN / offline OCRA:** Enroll once while unlocked with `unlock pin` or `unlock ocra init` (shared with `lock-console` and `lock-wayland`). When OCRA is enrolled, the 8-digit `OCRA: XXXX-XXXX` challenge is shown above the prompt. Enter submits; Escape clears.
- **Passive display:** Listens on `$XDG_RUNTIME_DIR/seat-local/display.sock` (`unix://...`). See [Passive and remote displays](remote-display.md) to push tmux panes.

## Current limitations

- Single connected output, legacy KMS, software dumb buffer (`Xrgb8888`).
- Needs DRM master and VT `KD_GRAPHICS` permission.
- No VT switching or hotplug support (kernel may block VT switches in graphics mode; `SIGKILL` can leave the VT in graphics mode).
- No framebuffer, e-ink refresh, video, or seatd/logind integration.

## Testing with `mesh-init` units

With `/opt/remote-unlock` installed, register the example units in [examples/greeters/](../examples/greeters/) as root:

```sh
mesh --rpc-format json-rpc unix:///run/mesh/mesh-init/mesh.sock \
  mesh-init config_dir action=add dir=/opt/remote-unlock/share/mesh-init/greeters
```

- `tty7` runs `lock-console lock` ([greeter-console.toml](../examples/greeters/greeter-console.toml)); `tty8` runs `lock-greeter` ([greeter-drm.toml](../examples/greeters/greeter-drm.toml)).
- Both example units use `User = "system"` and share `/run/user/1000/seat-local/lock.sock`. Test one at a time.
- Requires a `mesh-init` build supporting `TTYActivateOnInput` and runtime directory setup. Switch to the VT and press a key to activate it, then approve from SSH:

```sh
ssh <user>@<host> unlock
```

After the desktop exits, press a key to bring back the greeter. For the packaged launcher, VT-attached compositor output and exit status are in `$XDG_RUNTIME_DIR/labwc.log`.

For persistent output settings such as laptop scaling, put a Kanshi profile in `~/.config/kanshi/config` (or under `$XDG_CONFIG_HOME`). The launcher starts Kanshi if the config and executable are present.

For a dedicated foreground VT that should show the greeter immediately on session exit, disable `TTYActivateOnInput` before using `Restart = "always"`. See [Operations and quick start](operations.md) for supervisor requirements.
