#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

export CARGO_NET_OFFLINE="${CARGO_NET_OFFLINE:-true}"
export RUSTUP_AUTO_INSTALL=0
target="$(uname -m)-unknown-linux-musl"
release="target/$target/release"
bins=(
    unlock barctl xdg-open desktop-cache desktop-launch lock-console lock-wayland
    remote-notify mesh-input mesh-mic wayland-run user-portal mesh-bus bt-bus remote-audio
)

use_env() {
    local env=$1 ref=$2 check=${3:-} p
    [[ -n $check ]] && command -v "$check" >/dev/null 2>&1 && return 0
    for p in "${HOME:-}/opt/$env/bin/activate" "/mnt/$env/bin/activate" "/opt/$env/bin/activate"; do
        if [[ -r $p ]]; then . "$p"; return 0; fi
    done
    printf 'Missing %s. Setup:\n  nix build %s -o ~/opt/%s\n' "$env" "$ref" "$env" >&2
    return 1
}

build() {
    use_env rust-dev "github:costinm/ssh-mesh?dir=devenv#rust-dev" cargo
    RUSTFLAGS="${RUSTFLAGS:--C target-feature=+crt-static}" \
    CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-musl-gcc}" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-musl-gcc}" \
    cargo build --locked --release --bins --target "$target" --target-dir target
}

dist() {
    local dest="${1:-target/dist/opt/remote-unlock}" name
    rm -rf -- "$dest"
    for name in "${bins[@]}"; do
        install -Dm755 "$release/$name" "$dest/bin/$name"
    done
    install -m755 bin/start-labwc bin/enable-host-audio "$dest/bin/"
    install -Dm644 -t "$dest/share/licenses/lock-wayland" crates/lock-wayland/fonts/LICENSE-Liberation.txt
    install -Dm644 -t "$dest/share/remote-unlock/xdg/labwc" share/remote-unlock/xdg/labwc/rc.xml
    install -Dm644 -t "$dest/share/mesh-init/desktop-apps" examples/desktop-apps/*.toml
    install -Dm644 -t "$dest/share/mesh-init/audio" units/audio/*.toml
    install -Dm644 examples/greeters/greeter-console.toml \
        "$dest/share/mesh-init/greeters/greeter-console.toml"
    install -Dm644 -t "$dest/share/mesh/schemas/notify/1" proto/notify.proto proto/form.proto
    install -Dm644 -t "$dest/share/mesh/schemas/bar/1" proto/*.proto
}

cfs() {
    local image="${1:-remote-unlock}"
    dist
    PATH="$PATH:${HOME:-}/opt/cfs/bin:/mnt/cfs/bin:/opt/cfs/bin" \
        command cfs import --normalize --image "$image" target/dist/opt/remote-unlock
}

[[ $# -gt 0 ]] || set -- build
case "$1" in
    build|dist|cfs) "$@" ;;
    *) echo 'Usage: scripts/build.sh [build|dist|cfs]' >&2; exit 2 ;;
esac
