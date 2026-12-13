# Browser profile (user-level; NOT part of any system closure).
# The google-chrome closure is ~1.6 GB and drags its own speech stack as
# a TTS backend, so it never ships in a system image; install it per-user:
#
#   nix build path:.#chrome      # from the repo root
#   nix profile install ./result # or: '<store-path>' after nix-initos push
#
# (allowUnfree = true required in the user's nixpkgs config if importing directly.)
{ pkgs ? import <nixpkgs> { config = { allowUnfree = true; }; } }:
pkgs.symlinkJoin {
  name = "initos-browser-profile";
  paths = [ pkgs.google-chrome pkgs.gnome-keyring pkgs.upower ];
}
