{
  description = "mdroots: Markdown and org language server and CLI with zero-config root discovery.";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      mdroots-package =
        {
          lib,
          rustPlatform,
          sqlite,
          git,
        }:
        rustPlatform.buildRustPackage {
          pname = "mdroots";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./crates
              ./tools
              ./tests
              ./Cargo.toml
              ./Cargo.lock
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          strictDeps = true;

          buildInputs = [ sqlite ];

          nativeCheckInputs = [ git ];

          preCheck = ''
            export HOME="$(mktemp -d)"
            export MDROOTS_CACHE_DIR="$(mktemp -d)"
          '';

          postInstall = ''
            # zkdiff is an internal comparison tool in tools/zkdiff, not part of the CLI release.
            rm -f $out/bin/zkdiff
          '';

          meta = {
            description = "Markdown and org language server and CLI with zero-config root discovery";
            homepage = "https://github.com/martintrojer/mdroots";
            license = lib.licenses.mit;
            mainProgram = "mdroots";
            platforms = lib.platforms.unix;
          };
        };

      inherit (nixpkgs) lib;
      systems = lib.systems.flakeExposed;
      forAllSystems = lib.genAttrs systems;
      nixpkgsFor = forAllSystems (system: nixpkgs.legacyPackages.${system});
    in
    {
      checks = forAllSystems (system: {
        inherit (self.packages.${system}) mdroots mdroots-debug;
      });

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgsFor.${system};
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.clippy
              pkgs.rustfmt
              pkgs.git
            ];
          };
        }
      );

      formatter = forAllSystems (system: nixpkgsFor.${system}.nixfmt);

      packages = forAllSystems (
        system:
        let
          mdroots = nixpkgsFor.${system}.callPackage mdroots-package { };
        in
        {
          inherit mdroots;
          mdroots-debug = mdroots.overrideAttrs (
            newAttrs: oldAttrs: {
              pname = oldAttrs.pname + "-debug";
              cargoBuildType = "debug";
              cargoCheckType = newAttrs.cargoBuildType;
              dontStrip = true;
            }
          );
          default = mdroots;
        }
      );

      overlays.default = final: _: {
        mdroots = final.callPackage mdroots-package { };
      };
    };
}
