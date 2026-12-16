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

    cli-plugins = {
      url = "github:nhooey/cli-plugins";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-parts.follows = "flake-parts";
      inputs.systems.follows = "systems";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      flake-parts,
      systems,
      cli-plugins,
      crane,
      ...
    }@inputs:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import systems;

      imports = [
        inputs.flake-parts.flakeModules.partitions
      ];

      partitionedAttrs = {
        checks = "dev";
        devShells = "dev";
        formatter = "dev";
      };

      partitions.dev = {
        extraInputsFlake = ./dev;
        module = {
          imports = [ ./dev/flake-module.nix ];
        };
      };

      flake = {
        lib = {
          mkShimDir =
            {
              pkgs,
              tools,
              package ? self.packages.${pkgs.stdenv.hostPlatform.system}.default,
              name ? "resource-gate-shims",
            }:
            assert builtins.isList tools;
            pkgs.linkFarm name (
              map (
                tool:
                assert builtins.isString tool && tool != "" && tool != "resource-gate";
                {
                  name = "bin/${tool}";
                  path = "${package}/bin/resource-gate";
                }
              ) tools
            );
        };
        darwinModules = {
          default = import ./nix/modules/darwin.nix self;
          idle-maintenance = import ./nix/modules/darwin-idle-maintenance.nix self;
        };
        nixosModules = {
          idle-maintenance = import ./nix/modules/nixos-idle-maintenance.nix self;
        };
        homeManagerModules = {
          default = import ./nix/modules/home-manager.nix self;
          idle-maintenance = import ./nix/modules/home-idle-maintenance.nix self;
        };
      };

      perSystem =
        {
          lib,
          pkgs,
          ...
        }:
        let
          craneLib = crane.mkLib pkgs;
          craneChecks = import ./nix/crane.nix {
            inherit
              pkgs
              lib
              craneLib
              cli-plugins
              ;
          };

          resource-gate = craneChecks.package;
          idle-maintenance =
            pkgs.runCommand "idle-maintenance"
              {
                meta.mainProgram = "idle-maintenance";
              }
              ''
                mkdir -p $out/bin
                ln -s ${resource-gate}/bin/idle-maintenance $out/bin/idle-maintenance
              '';
        in
        {
          packages = {
            inherit resource-gate idle-maintenance;
            default = resource-gate;
          };
        };
    };
}
