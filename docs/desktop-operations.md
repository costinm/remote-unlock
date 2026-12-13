# InitOS desktop: manual setup and daily use

Host6 examples use the `nixos2` root and `system` as the desktop owner.
The [InitOS](https://github.com/costinm/initos) `nixos-desktop-root` output
creates the accounts and installs the tty7/tty8 greeter, Wayland broker,
and `chrome-browser` units.

## Provision and update a host

- Keep login credentials, SSH keys, and network settings on the target. See
  `docs/3-root-nixos.md` in InitOS for host-local setup.
- Install the `ui` and `remote-unlock` profiles from this repo (see
  [ui/README.md](../ui/README.md) and `docs/4-user-profiles.md` in InitOS).
  `#hostui` now bundles `remote-unlock` directly, while `#default` can still be
  deployed separately to `/opt/remote-unlock`.
  Host6’s root links `/opt/{ui,remote-unlock}` to `/z/c/opt/{ui,remote-unlock}`.
- Keep host-local mesh-init TOMLs under `/etc/mesh-init` (or link them there).
  If migrating, point any existing `MESH_INIT_DIR` override there too. Edit the
  generated units in InitOS’s `examples/etc/nixos/desktop.nix`, then
  rebuild and stage the `nixos2` profile. For a new local unit, add
  `/etc/mesh-init/NAME.toml` and run `mesh mesh-init mesh-init reload` as the owner.
- To boot `nixos2` once or make it the default, see
  `docs/multiple-roots.md` in InitOS.

## Unlock and set the display scale

- Go to tty7 for the text greeter or tty8 for the DRM greeter; press a key.
  Test one at a time. Approve with `ssh system@host6 unlock`. If tty8 fails to
  re-arm after logout, run `mesh mesh-init mesh-init start name=greeter-drm`.
  The compositor log is `/run/user/1000/labwc.log`.
- To enroll a local PIN, run `unlock pin` as `system`; the next lock reads it.
  From the desktop, `lock-wayland lock` locks the running session.
- For 2× scaling, set a profile in `~/.config/kanshi/config` as `system`.
  Use `wlr-randr` to identify the panel. For an `eDP-1` panel:
  `profile { output eDP-1 enable scale 2 }`. The launcher starts Kanshi when
  that config is present.

## Launch Chrome as `browser`

From the running desktop or SSH, as `system`:

```sh
mesh mesh-init mesh-init start name=chrome-browser
```

For Rofi, save this as `~/.local/share/applications/google-chrome.desktop`
under `system`:

```ini
[Desktop Entry]
Type=Application
Name=Google Chrome
Exec=/opt/ssh-mesh/bin/mesh mesh-init mesh-init start name=chrome-browser
Icon=/opt/ui/share/icons/hicolor/256x256/apps/google-chrome.png
Terminal=false
Categories=Network;WebBrowser;
```

Pick **Google Chrome** in Rofi’s `drun` mode. If it’s missing, run
`rofi -show drun -drun-reload-desktop-cache`.
