{
  description = "Standalone upstream Wayland desktop, browser, audio, portal, and driver profile";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        config.allowUnfree = true;
      };
      ui = import ./default.nix { inherit pkgs; };
    in
    {
      packages.${system} = ui // {
        default = ui.ui;
      };
    };
}
