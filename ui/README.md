# Desktop profiles

`ui/` is a standalone Nix flake (`ui/flake.nix`) packaging upstream Wayland
desktop dependencies for `x86_64-linux`: `labwc`, Chrome, Firefox, a terminal,
and desktop audio, portal, Bluetooth, and driver tools (`nix build path:ui`).

Remote Unlock binaries and session scripts ship separately from the root flake
or `scripts/build.sh`. Separate outputs provide individual browsers, Wayland
security contexts, and Intel/Mesa graphics drivers.

[Profile setup](setup.md) · [Desktop operations](../docs/desktop-operations.md)
