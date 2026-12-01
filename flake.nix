{
  description = "debrief: Catch up with what the agents committed, and answer back.";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      debrief-package =
        {
          lib,
          stdenv,
          rustPlatform,
          git,
          jq,
          jujutsu,
          tmux,
        }:
        rustPlatform.buildRustPackage {
          pname = "debrief";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./crates
              ./docs
              ./scripts
              ./Cargo.toml
              ./Cargo.lock
              ./README.md
              ./LICENSE
            ];
          };

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          postPatch = ''
            patchShebangs scripts/debrief-send scripts/test-debrief-send.sh
            substituteInPlace scripts/test-debrief-send.sh \
              --replace-fail '#!/usr/bin/env bash' "#!${stdenv.shell}"
          '';

          strictDeps = true;

          nativeCheckInputs = [
            git
            jq
            jujutsu
          ]
          ++ lib.optional stdenv.hostPlatform.isLinux tmux;

          preCheck = ''
            export HOME="$(mktemp -d)"
            export TMUX_TMPDIR="$(mktemp -d)"
            export TERM=xterm-256color
            git config --global user.name "nix"
            git config --global user.email "nix@example.com"
          '';

          meta = {
            description = "Catch up with what the agents committed, and answer back";
            homepage = "https://github.com/martintrojer/debrief";
            license = lib.licenses.mit;
            mainProgram = "debrief";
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
        inherit (self.packages.${system}) debrief debrief-debug;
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
              pkgs.jq
              pkgs.jujutsu
              pkgs.tmux
            ];
          };
        }
      );

      formatter = forAllSystems (system: nixpkgsFor.${system}.nixfmt-rfc-style);

      packages = forAllSystems (
        system:
        let
          debrief = nixpkgsFor.${system}.callPackage debrief-package { };
        in
        {
          inherit debrief;
          debrief-debug = debrief.overrideAttrs (
            newAttrs: oldAttrs: {
              pname = oldAttrs.pname + "-debug";
              cargoBuildType = "debug";
              cargoCheckType = newAttrs.cargoBuildType;
              dontStrip = true;
            }
          );
          default = debrief;
        }
      );

      overlays.default = final: _: {
        debrief = final.callPackage debrief-package { };
      };
    };
}
