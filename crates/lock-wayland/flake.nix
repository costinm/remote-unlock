{
  description = "Standalone unprivileged Wayland session locker with opt-in age passphrase";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/0bb2eedc20e4739f29e8045034f2828ad7054f8f";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      each = nixpkgs.lib.genAttrs systems;
      package = system:
        let pkgs = import nixpkgs { inherit system; };
        in pkgs.rustPlatform.buildRustPackage {
          pname = "lock-wayland";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.wayland pkgs.libxkbcommon ];
          postFixup = ''
            patchelf --add-rpath ${pkgs.lib.makeLibraryPath [ pkgs.wayland pkgs.libxkbcommon ]} $out/bin/lock-wayland
          '';
        };
    in {
      packages = each (system: { default = package system; });
      apps = each (system: {
        default = { type = "app"; program = "${package system}/bin/lock-wayland"; };
      });
      devShells = each (system:
        let pkgs = import nixpkgs { inherit system; }; in {
          default = pkgs.mkShell {
            packages = [ pkgs.cargo pkgs.rustc pkgs.pkg-config pkgs.labwc pkgs.wayland-utils pkgs.wtype ];
            buildInputs = [ pkgs.wayland pkgs.libxkbcommon ];
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [ pkgs.wayland pkgs.libxkbcommon ];
          };
        });
    };
}
