{
  description = "Static Wayland/VT lockers, security-context launcher, and opt-in labwc/browser UI profiles";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      each = nixpkgs.lib.genAttrs systems;
      package = system:
        let pkgs = (import nixpkgs { inherit system; }).pkgsStatic;
        in pkgs.rustPlatform.buildRustPackage rec {
          pname = "lock-wayland";
          version = "0.1.0";
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              (pkgs.lib.fileset.fileFilter (file: !(pkgs.lib.hasSuffix ".pyc" file.name)) ./crates)
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "lock-common" "-p" "lock-console" "-p" "lock-tmux" "-p" "lock-wayland" "-p" "lock-greeter" "-p" "tmux-deck" "-p" "wayland-launch" "-p" "remote-notify" "-p" "remote-audio" "-p" "mesh-mic" ];
          cargoTestFlags = cargoBuildFlags;
          postInstall = ''
            install -m 0755 ${./scripts/start-labwc} "$out/bin/start-labwc"
            substituteInPlace "$out/bin/start-labwc" \
              --replace-fail '#!/usr/bin/env bash' '#!${pkgs.bash}/bin/bash'
            install -m 0755 ${./scripts/enable-host-audio.sh} "$out/bin/enable-host-audio"
            mkdir -p "$out/share/mesh-init/greeters" "$out/share/mesh-init/audio" "$out/share/mesh/schemas/notify/1"
            install -m 0644 ${./examples/greeters}/*.toml "$out/share/mesh-init/greeters/"
            install -m 0644 ${./units/audio}/*.toml "$out/share/mesh-init/audio/"
            install -m 0644 ${./crates/remote-notify/proto/notify.proto} "$out/share/mesh/schemas/notify/1/notify.proto"
            install -m 0644 ${./crates/remote-notify/schema}/* "$out/share/mesh/schemas/notify/1/"
          '';
        };
      uiPackages = system: remoteUnlock:
        let
          uiPkgs = import nixpkgs {
            inherit system;
            config.allowUnfree = true;
          };
        in import ./ui { pkgs = uiPkgs; inherit remoteUnlock; };
      voicePackages = system: remoteUnlock:
        let
          pkgs = import nixpkgs { inherit system; };
        in import ./nix/voice.nix { inherit pkgs remoteUnlock; };
    in {
      packages = each (system:
        let ru = package system;
        in {
          default = ru;
          remote-unlock = ru;
          lock-wayland = ru;
        }
        // (voicePackages system ru)
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") (uiPackages system ru));
      apps = each (system: {
        default = { type = "app"; program = "${package system}/bin/lock-wayland"; };
      });
      devShells = each (system:
        let pkgs = import nixpkgs { inherit system; }; in {
          default = pkgs.mkShell {
            packages = [ pkgs.cargo pkgs.rustc pkgs.python3 pkgs.labwc pkgs.wayland-utils pkgs.wtype ];
          };
          # Native build/runtime deps for Rust audio + librespot (Spotify Connect).
          audio = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.pkg-config
              pkgs.openssl
              pkgs.alsa-lib
              pkgs.libpulseaudio
              pkgs.librespot
              pkgs.pipewire
            ];
          };
        });
    };
}
