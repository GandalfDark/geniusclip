{
  description = "GeniusClip: saves the last minutes of your game";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      # Only what the package is made of: a change to the site or the README is
      # no reason to build it again.
      src = pkgs.lib.fileset.toSource {
        root = ./.;
        fileset = pkgs.lib.fileset.difference ./. (
          pkgs.lib.fileset.unions [
            ./.github
            ./README.md
            ./flake.lock
            ./flake.nix
            ./packaging/arch
            ./packaging/nix
            ./site
          ]
        );
      };
      version = (fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
    in
    {
      packages.${system} = rec {
        geniusclip = pkgs.callPackage ./packaging/nix/package.nix {
          inherit src version;
        };
        default = geniusclip;
      };

      # programs.geniusclip.enable = true;
      nixosModules.default = import ./packaging/nix/module.nix self;

      devShells.${system}.default = pkgs.mkShell {
        inputsFrom = [ self.packages.${system}.geniusclip ];
        packages = [ pkgs.gpu-screen-recorder pkgs.clippy pkgs.rustfmt ];
      };

      checks.${system}.vm = import ./packaging/nix/test.nix { inherit self pkgs; };
    };
}
