# Building and isolated tests

## Static Linux builds (musl)

Requires Rust 1.95+ with a musl target (`rustup target add x86_64-unknown-linux-musl` or use `nix develop`). From the repository root:

```sh
target=x86_64-unknown-linux-musl

# Default lockers + shared unlock CLI + tmux-deck
cargo build --locked --release -p lock-common -p lock-console -p lock-wayland -p tmux-deck --bins --target "$target"

# Optional crates (greeter, input router, security-context launcher)
cargo build --locked --release -p lock-greeter -p mesh-input -p wayland-launch --bins --target "$target"

# Workspace unit tests
cargo test --locked --workspace --target "$target"

# Verify fully static binaries
for bin in unlock lock-wayland lock-console tmux-deck; do
  path="target/$target/release/$bin"
  file "$path"
  readelf -lW "$path"  # must have no INTERP segment
  readelf -dW "$path"  # must have no NEEDED entries
done
```

For `aarch64-unknown-linux-musl`, set the matching cross-linker (e.g. `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER`).

Implementation notes:
- `lock-wayland` uses pure-Rust `wayland-client`, `smithay-client-toolkit`, and `kbvm` (no `libwayland-client` or `libxkbcommon` C links).
- Static musl's `getpwuid_r` does not load glibc NSS modules; ensure the locker UID exists in local `/etc/passwd` for account-name hints and shell lookup.

## Nix build and remote copy

From the repository root (builder architecture must match target):

```sh
out=$(nix build . --no-link --print-out-paths)
nix copy --to ssh-ng://TRANSFER_USER@HOST "$out"
```

On the target machine as the intended user (without `sudo`):

```sh
nix profile install --profile "$HOME/.nix-profile" "$out"
command -v unlock lock-wayland lock-console
```

Use `path:.` instead of `.` if evaluating local uncommitted changes with flakes.

Opt-in `x86_64-linux` UI and browser profiles (see [ui/README.md](../ui/README.md)):

```sh
# Full labwc + browsers + audio/portal + remote-unlock bundle:
nix build path:.#hostui -o target/profile/ui

# Standalone browsers:
nix build path:.#chrome --no-link --print-out-paths
nix build path:.#firefox --no-link --print-out-paths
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
sudo --preserve-env=PATH unshare --mount --propagation private sh -ec '
  mount -t tmpfs -o mode=0755 tmpfs /run/user
  touch /run/user/.remote-unlock-test
  install -d -m 0700 -o "$1" "/run/user/$(id -u "$1")"
  exec runuser -u "$1" -- env PATH="$PATH" \
    python3 crates/lock-wayland/tests/smoke.py "$2"
' sh "$(id -un)" "target/$target/release/lock-wayland"
```

Replace `smoke.py` with `default_smoke.py` (no `wtype` required; supports `--external-unlock`) or `timers_smoke.py` (`watch`, blanking, wake-key discard, and `LOCK_WAYLAND_EVENT_SOCKET`). Set `LOCK_WAYLAND_TEST_EVIDENCE=/path/to/dir` to retain compositor/client logs.
