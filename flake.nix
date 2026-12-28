{
  description = "Wayland bar and lock, remote input and audio, and single-user console greeter";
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
              ./examples/bar.toml
              ./examples/bar-mesh-init.toml
              (pkgs.lib.fileset.fileFilter (file: !(pkgs.lib.hasSuffix ".pyc" file.name)) ./crates)
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          cargoLock.outputHashes."fval-0.1.0" = "sha256-BDnTHF1JSB/lXQoMnG8T96sH289LCRJxNzmZiE86yt4=";
          cargoBuildFlags = [ "-p" "lock-common" "-p" "lock-console" "-p" "lock-wayland" "-p" "mesh-input" "-p" "remote-notify" "-p" "remote-audio" "-p" "mesh-mic" "-p" "mesh-bus" ];
          cargoTestFlags = cargoBuildFlags;
          # Nix blocks setgid chmod in the sandbox. Run both fixtures outside Nix.
          checkFlags = [
            "--skip=bar::broker::tests::broker_requires_protected_directory_and_recovers_stale_socket"
            "--skip=handoff::tests::numeric_broker_checks_credentials_before_accepting_a_listener"
          ];
          postInstall = ''
            install -Dm0644 ${./crates/lock-wayland/fonts/LICENSE-Liberation.txt} "$out/share/licenses/lock-wayland/LICENSE-Liberation.txt"
            install -m 0755 ${./bin/start-labwc} "$out/bin/start-labwc"
            install -Dm0644 ${./share/remote-unlock/xdg/labwc/rc.xml} "$out/share/remote-unlock/xdg/labwc/rc.xml"
            substituteInPlace "$out/bin/start-labwc" \
              --replace-fail '#!/usr/bin/env bash' '#!${pkgs.bash}/bin/bash'
            install -m 0755 ${./bin/enable-host-audio} "$out/bin/enable-host-audio"
            mkdir -p "$out/share/mesh-init/greeters" "$out/share/mesh-init/desktop-apps" "$out/share/mesh-init/audio" "$out/share/mesh/schemas/notify/1"
            install -m 0644 ${./examples/greeters/greeter-console.toml} "$out/share/mesh-init/greeters/greeter-console.toml"
            install -m 0644 ${./examples/desktop-apps}/*.toml "$out/share/mesh-init/desktop-apps/"
            install -m 0644 ${./units/audio}/*.toml "$out/share/mesh-init/audio/"
            install -m 0644 ${./proto/form.proto} "$out/share/mesh/schemas/notify/1/form.proto"
            install -m 0644 ${./proto/notify.proto} "$out/share/mesh/schemas/notify/1/notify.proto"
            install -Dm0644 -t "$out/share/mesh/schemas/bar/1" ${./proto}/*.proto
          '';
        };
      uiFlake = (import ./ui/flake.nix).outputs {
        self = ./ui;
        inherit nixpkgs;
      };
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
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") (builtins.removeAttrs uiFlake.packages.${system} [ "default" ]));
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
