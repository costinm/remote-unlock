# Music Assistant flake

Standalone flake for `music-assistant` (`~580 MiB` download / `~2.5 GiB` unpacked), kept separate from the main `remote-unlock` flake.

```sh
# Build or run locally:
nix build path:.#music-assistant
nix run path:. -- --data-dir ~/.local/share/music-assistant

# Or from repo root:
nix run path:nix/music-assistant -- --data-dir ~/.local/share/music-assistant
```
