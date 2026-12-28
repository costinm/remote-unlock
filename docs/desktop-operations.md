# InitOS desktop: manual setup and daily use

Host6 examples use the `nixos2` root and `system` as the desktop owner.
The [InitOS](https://github.com/costinm/initos) `nixos-root` output provides
the accounts and `wayland-apps` group. Install the desktop units separately
from the root.

## Provision and update a host

- Keep login credentials, SSH keys, and network settings on the target. See
  `docs/3-root-nixos.md` in InitOS for host-local setup.
- Install the upstream `ui` profile (`ui/flake.nix`) at `/opt/ui` and the
  `remote-unlock` binaries separately at `/opt/remote-unlock` (or
  `~/opt/remote-unlock`) — see [ui/README.md](../ui/README.md) and
  `docs/4-user-profiles.md` in InitOS.
  Host6’s root links `/opt/{ui,remote-unlock}` to `/z/c/opt/{ui,remote-unlock}`.
- If the root does not provide `/run/opengl-driver`, install the separate
  [graphics driver profile](../ui/setup.md#wrappers-session-and-host-responsibilities)
  before launching labwc.
- On roots using logind, arrange for the desktop owner’s runtime directory
  to exist before the greeter starts and persist across SSH logouts.
  Otherwise logind can hide or remove the active Wayland and PipeWire sockets.
- Keep local app units in `/home/admin/etc/mesh-init`; copy
  `share/mesh-init/desktop-apps/*.toml` from the profile there and reload
  mesh-init as admin. Set `MESH_DESKTOP_SOCKET=/run/mesh/mesh-init/mesh.sock.fval`
  in the desktop session. Leave the `TTYPath` units in the immutable profile: mesh-init
  requires a root-owned path for those. To arm them at boot, register
  `$(readlink -f /opt/remote-unlock/share/mesh-init/greeters)` with
  `mesh --rpc-format json-rpc unix:///run/mesh/mesh-init/mesh.sock mesh-init config_dir action=add dir=...`
  from the host’s `/home/root/etc/rc.local`, once the control socket is ready.
  The root flake does not need rebuilding to change these units.
- To boot `nixos2` once or make it the default, see
  `docs/multiple-roots.md` in InitOS.

## Unlock and set the display scale

- On tty7, press a key for the single-user text greeter. Approve with
  `ssh system@host6 unlock`. To offer **Start graphics**, configure
  `LOCK_CONSOLE_GRAPHICS=/opt/remote-unlock/bin/start-labwc` in the greeter
  environment and provision the account's desktop device permissions.
  The compositor log is `/run/user/1000/labwc.log`.
- To enroll a local PIN, run `unlock pin` as `system`; the next lock reads it.
  From the desktop or an authorized remote session, `unlock lock` requests a lock.
- For 2× scaling, set a profile in `~/.config/kanshi/config` as `system`.
  Use `wlr-randr` to identify the panel. For an `eDP-1` panel:
  `profile { output eDP-1 enable scale 2 }`. The launcher starts Kanshi when
  that config is present.

## Launch desktop applications

For a new installation use [numeric compartments](../crates/lock-wayland/launch.md#numeric-compartments).
The following setup uses the older group-based brokers and a fixed Chrome template.

### Launch Chrome as `browser`

Before starting the bar, provision `/run/wayland-apps` at each boot with
`install -d -o system -g wayland-apps -m 2750 /run/wayland-apps` as root.
Remove any old `wayland-broker.toml` from mesh-init and reload it. The
[bar now registers app listeners](../crates/lock-wayland/launch.md).
The Chrome unit also requires a [private session bus](../crates/lock-wayland/launch.md#private-session-buses).
Provision the `bus-apps` group and `/run/mesh-bus`, then start `mesh-bus`
as a dedicated account or give the desktop account ownership of that directory
before starting labwc to embed the broker in the bar.

Open **Apps** and search for Chrome. The bar recognizes the installed
Chrome desktop entries and requests the `chrome-browser` template when `/home/browser`
is provisioned. See [managed apps](../crates/lock-wayland/launch.md#managed-apps)
for the current activation requirements. Set `[[Peer]].uid` to the desktop
UID. Keep supervisor configuration and administrative
commands out of user desktop entries.
