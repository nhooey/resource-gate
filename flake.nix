{
  description = "resource-gate: macOS-aware resource coordination daemon and heavy-command gate CLI";

  inputs = {
    # Rolling unstable for current Rust toolchain and macOS SDK crates.
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    systems.url = "github:nix-systems/default";

    crane.url = "github:ipetkov/crane";
    devshell = {
      url = "github:numtide/devshell";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-parts,
      systems,
      crane,
      devshell,
      treefmt-nix,
    }@inputs:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import systems;

      imports = [
        devshell.flakeModule
        treefmt-nix.flakeModule
      ];

      flake = {
        darwinModules.default = import ./nix/darwin-module.nix self;
        homeManagerModules.default = import ./nix/home-module.nix self;
      };

      perSystem =
        {
          pkgs,
          ...
        }:
        let
          craneLib = crane.mkLib pkgs;
          src = craneLib.cleanCargoSource ./.;

          commonArgs = {
            inherit src;
            strictDeps = true;
            buildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
              pkgs.libiconv
            ];
            LIBCLANG_PATH = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin "${pkgs.llvmPackages.libclang.lib}/lib";
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          resource-gate = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              meta.mainProgram = "resource-gate";
            }
          );
        in
        {
          packages = {
            inherit resource-gate;
            default = resource-gate;
          };

          checks = {
            inherit resource-gate;

            resource-gate-clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );

            resource-gate-test = craneLib.cargoTest (
              commonArgs
              // {
                inherit cargoArtifacts;
              }
            );
          };

          treefmt = {
            projectRootFile = "flake.nix";
            programs = {
              nixfmt.enable = true;
              rustfmt.enable = true;
            };
          };

          devshells.default = {
            name = "resource-gate";
            motd = "resource-gate devshell — run `menu` to list commands.";
            packages = [
              pkgs.cargo
              pkgs.clippy
              pkgs.rustc
              pkgs.rustfmt
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
              pkgs.libiconv
            ];
            commands = [
              # build
              {
                category = "build";
                name = "build";
                help = "Build the resource-gate crate";
                command = "cargo build";
              }

              # check
              {
                category = "check";
                name = "clippy";
                help = "Run clippy with warnings denied";
                command = "cargo clippy --all-targets -- -D warnings";
              }
              {
                category = "check";
                name = "fmt";
                help = "Format Nix and Rust files";
                command = "nix fmt";
              }
              {
                category = "check";
                name = "tests";
                help = "Run unit and integration tests";
                command = "cargo test";
              }

              # maintenance
              {
                category = "maintenance";
                name = "update-flake";
                help = "Update flake.lock inputs";
                command = "nix flake update";
              }
            ];
          };
        };
    };
}
