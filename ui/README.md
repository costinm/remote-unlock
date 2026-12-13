# User UI and browser profiles

Opt-in `x86_64-linux` Nix profiles for an unprivileged Wayland desktop (`ui` / `system` UIDs), bundled alongside the static `remote-unlock` toolkit.

## Flake outputs

| Output | Target | Contents |
|---|---|---|
| `#hostui` (alias `#ui`) | `x86_64-linux` | Full UI bundle + `remote-unlock` static binaries, scripts, and `share/mesh-init/*` units |
| `#chrome` (alias `#browser`) | `x86_64-linux` | Standalone Google Chrome + `gnome-keyring` + `upower` (`~1.6 GB`) |
| `#firefox` | `x86_64-linux` | Standalone Firefox |
| `#way-secure` | `x86_64-linux` | Standalone `way-secure` Wayland security-context helper |
| `#graphics-drivers` / `#opengl-driver` | `x86_64-linux` | Intel/Mesa `/run/opengl-driver` tree (`mesa`, VA-API, OpenCL, Level Zero) |
| `#default` (aliases `#remote-unlock`, `#lock-wayland`) | `x86_64-linux`, `aarch64-linux` | Lean static-musl `remote-unlock` suite only (no desktop/browsers) |

`hostui` includes:
- **Remote unlock suite:** `unlock`, `lock-wayland`, `lock-console`, `lock-greeter`, `tmux-deck`, `wayland-broker`, `wayland-run`, `remote-notify`, `remote-audio`, `bt-bus`, `start-labwc`, `enable-host-audio`, and `share/mesh-init/{greeters,audio,host-bluetooth}`.
- **Desktop & browsers:** `labwc`, Google Chrome, Firefox, `foot`, `waybar`, `wofi`, `fuzzel`, `rofi`, `alttab`, `d-spy`, `way-secure`.
- **Wayland, audio, portals, Bluetooth & fonts:** `libinput`, `libnotify`, `swayidle`, `wlopm`, `dunst`, `mako`, `wayland-utils`, `wlr-randr`, `wdisplays`, `pipewire`, `wireplumber` (wrapped with `ALSA_CONFIG_UCM2`), `wiremix`, `pulsemixer`, `pavucontrol`, `xdg-desktop-portal`, `xdg-desktop-portal-wlr`, `dbus`, `at-spi2-core`, `bluez`, `blueman`, `fontconfig`, Liberation fonts, and Font Awesome.

Do not install both `hostui` and an overlapping individual output (`chrome`, `browser`, `firefox`, `way-secure`, `default`) into the same Nix profile.

## Build and deploy

Build on the build host and push to `/opt/ui` (via `nix-initos`) or install per-user:

```sh
# Full UI + remote-unlock bundle (use path:. for uncommitted changes):
nix build path:.#hostui -o target/profile/ui
nix-initos push HOST ui

# Individual browser profile (e.g., for an isolated browser user):
out=$(nix build path:.#chrome --no-link --print-out-paths)
nix copy --to "ssh://$HOST" "$out"
# On target as the browser user:
nix profile install "$out"
```

## Wrappers, session, and host responsibilities

- **Fontconfig isolation:** `labwc`, `labnag`, `foot`, `footclient`, `fuzzel`, `waybar`, `wofi`, `rofi`, `d-spy`, `wdisplays`, `dunst`, `mako`, and `fc-*` are wrapped with `FONTCONFIG_FILE` and `FONTCONFIG_PATH` pointing to the bundle's `etc/fonts/fonts.conf` (preferring Liberation Mono/Sans/Serif; ignores host `/etc/fonts`). Children launched by the wrapped `labwc` inherit these variables.
- **Session launcher:** `start-labwc` resolves D-Bus `session.conf` and portal services relative to the installed profile (falling back to `/opt/ui`).
- **No host privilege or activation:** This bundle ships binaries and example unit templates only—no PAM, `seatd`, `swaylock`, `rtkit`, `keyd`, or automatic service activation. Device/seat permissions, graphics driver provisioning (`/run/opengl-driver`), and starting the session/bus/portals/audio remain host or user-session responsibilities.

## Enable desktop Bluetooth

- **Isolated `bt-bus` audio (recommended for headless/locked targets):** Use `share/mesh-init/audio/{bt-bus,bluetooth,remote-audio}.toml` as documented in [Remote audio and Bluetooth media](../docs/remote-audio.md).
- **Host system-bus Bluetooth (for `blueman-manager` / `bluetoothctl` in the desktop session):** Ensure the host D-Bus system bus includes `/opt/ui/share/dbus-1/system.d/bluetooth.conf`, link `/opt/ui` as root before the bus starts, and register the store unit directory once per supervisor start as root:

```sh
UI=$(readlink -f /opt/ui)
install -d -m 0700 /z/c/initos/bluetooth
mesh --rpc-format json-rpc unix:///run/mesh/mesh-init/mesh.sock \
  mesh-init config_dir action=add "dir=$UI/share/mesh-init/host-bluetooth"
```

Then pair as your desktop user with `/opt/ui/bin/blueman-manager` or `/opt/ui/bin/bluetoothctl`.
