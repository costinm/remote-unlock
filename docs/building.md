# Building and isolated tests

## Local development

Set up the shared `rust-dev` environment once:

```sh
nix build github:costinm/ssh-mesh?dir=devenv#rust-dev -o ~/opt/rust-dev
. ~/opt/rust-dev/bin/activate
cargo build --locked --bins
cargo test --locked
```

Run debug binaries from `target/debug/` and helpers from `bin/`.

Build both headless brokers (`mesh-bus` and `bt-bus`) with `cargo build --locked -p mesh-bus`.
`remote-notify` enables the `notifications` adapter alone. `lock-wayland` enables
`tray` for the session and per-UID buses. Test all adapters with
`cargo test --locked -p mesh-bus --all-features`.

## Static Linux builds (musl)

`scripts/build.sh` auto-sources `~/opt/rust-dev` (or `/mnt`, `/opt`) when `cargo` is not already on `PATH`:

```sh
./scripts/build.sh        # build static Linux musl release binaries
./scripts/build.sh dist   # stage target/dist/opt/remote-unlock (no compile)
```

The script targets the host architecture.

Implementation notes:
- `lock-wayland` uses pure-Rust `wayland-client`, `smithay-client-toolkit`, and `kbvm` (no `libwayland-client` or `libxkbcommon` C links).
- Static musl's `getpwuid_r` does not load glibc NSS modules; ensure the locker UID exists in local `/etc/passwd` for account-name hints and shell lookup.

## ComposeFS desktop development

Run `./scripts/build.sh && ./scripts/build.sh cfs` (`cfs` stages `dist` and imports `remote-unlock` with the builder signature without recompiling). To import an existing staged release directly:

```sh
cfs import --normalize --image remote-unlock target/dist/opt/remote-unlock
```

As the desktop user, [pull the desktop over 9P](dev-user.md).

Pulling updates `~/opt/remote-unlock` without restarting the bar.
Keep `wayland-run` on an app-accessible PATH: compartment UIDs cannot
traverse a private desktop HOME.
See [numeric compartments](../crates/lock-wayland/launch.md#numeric-compartments)
for broker and supervisor requirements.
If the supervisor predates compartment support, [upgrade mesh-init](dev-system.md#upgrade-mesh-init).

## Optional builds

Build only the independent input, microphone and audio services:

```sh
cargo build --locked --release --bins -p mesh-input -p mesh-mic -p remote-audio
```

`lock-console` is the default single-user login gate. Direct DRM/KMS and
tmux session tools are separate experiments:

```sh
cargo build --locked --release --bins -p lock-greeter -p lock-tmux -p tmux-deck
cargo test --locked --workspace
```

Add `--target x86_64-unknown-linux-musl` to either build for static binaries.
The optional builds do not change the default distribution.

## Nix build and remote copy

From the repository root (builder architecture must match target):

```sh
out=$(nix build . --no-link --print-out-paths)
nix copy --to ssh-ng://TRANSFER_USER@HOST "$out"
```

On the target machine as the intended user (without `sudo`):

```sh
nix profile install --profile "$HOME/.nix-profile" "$out"
command -v unlock barctl lock-wayland lock-console
```

Use `path:.` instead of `.` if evaluating local uncommitted changes with flakes.

Opt-in `x86_64-linux` UI and browser profiles live in the standalone `ui/` flake (upstream packages only; `remote-unlock` binaries stay in `remote-unlock.cfs` or `path:.#default`; see [ui/README.md](../ui/README.md)):

```sh
# Upstream labwc + browsers + audio/portal bundle:
nix build path:ui -o target/profile/ui

# Standalone browsers:
nix build path:ui#chrome --no-link --print-out-paths
nix build path:ui#firefox --no-link --print-out-paths
```

## Signed UI image

Publish the `ui` build above for [desktop updates](dev-system.md#full-desktop).
The builder signs `/nix/var/cfs/images/refs/ui.cfs` automatically.

```sh
nix-cfs build target/profile/ui
cfs info ui
```

Verify after provisioning the signer's public key in the
[CFS trust directory](https://github.com/costinm/nix-composefs/blob/main/docs/flow.md):

```sh
cfs verify ui
```

## Standalone experiments

```sh
cargo test --locked --manifest-path experiments/ocra-demo/Cargo.toml
cargo test --locked --manifest-path experiments/kindle-fb/Cargo.toml
python3 -m unittest discover -s experiments/usb-fido2 -v
python3 crates/lock-tmux/tmux_lock_probe.py
```

## Isolated smoke tests

Never point these fixtures at an active desktop session.

### Console preview PTY smoke

```sh
python3 crates/lock-console/tests/preview_smoke.py target/debug/lock-console
```

### Wayland headless `labwc` smoke tests

Enter the dev shell (`nix develop .`) for `labwc` and `wtype`, then run inside a disposable private `/run/user` mount namespace:

```sh
cargo build --locked --release --target "$target" -p lock-wayland --example wayland-standalone
sudo --preserve-env=PATH unshare --mount --propagation private sh -ec '
  mount -t tmpfs -o mode=0755 tmpfs /run/user
  touch /run/user/.remote-unlock-test
  install -d -m 0700 -o "$1" "/run/user/$(id -u "$1")"
  exec runuser -u "$1" -- env PATH="$PATH" \
    python3 crates/lock-wayland/tests/smoke.py "$2"
' sh "$(id -un)" "target/$target/release/lock-wayland"
```

Replace `smoke.py` with `default_smoke.py` (no `wtype` required; supports `--external-unlock`) or `timers_smoke.py` (`watch`, blanking, wake-key discard, and `LOCK_WAYLAND_EVENT_SOCKET`). Add `--bar` after the binary argument to `timers_smoke.py` to exercise single-process bar locking. Set `LOCK_WAYLAND_TEST_EVIDENCE=/path/to/dir` to retain compositor/client logs.
