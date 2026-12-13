{
  description = "Standalone Nix flake for Music Assistant (heavy multi-protocol music server, kept separate from remote-unlock)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      each = nixpkgs.lib.genAttrs systems;
    in {
      packages = each (system:
        let pkgs = import nixpkgs { inherit system; };
        in {
          default = pkgs.music-assistant;
          music-assistant = pkgs.music-assistant;
        });

      apps = each (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.music-assistant}/bin/mass";
        };
      });
    };
}
