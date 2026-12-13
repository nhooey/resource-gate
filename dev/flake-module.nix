{
  inputs,
  self,
  ...
}:
{
  imports = [
    inputs.devshell.flakeModule
    inputs.treefmt-nix.flakeModule
  ];

  perSystem =
    {
      lib,
      pkgs,
      system,
      ...
    }:
    let
      craneLib = inputs.crane.mkLib pkgs;
      craneChecks = import ../nix/crane.nix {
        inherit pkgs lib craneLib;
        inherit (inputs) cli-plugins;
      };
      resource-gate = self.packages.${system}.resource-gate;
      idle-maintenance = self.packages.${system}.idle-maintenance;
    in
    {
      checks = craneChecks.checks // {
        inherit resource-gate idle-maintenance;

        nix-modules-eval =
          let
            darwinEval = lib.evalModules {
              specialArgs = { inherit pkgs; };
              modules = [
                {
                  options.launchd.user.agents = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.darwinModules.default
                {
                  services.resource-gate = {
                    enable = true;
                    package = resource-gate;
                    settings = {
                      sampling = {
                        tick = "2s";
                        rate_window = "15s";
                        warmup = "5s";
                      };
                      memory.swapin_mib_per_s.elevated = {
                        enter = 6;
                        exit = 2;
                      };
                    };
                  };
                }
              ];
            };

            homeEval = lib.evalModules {
              specialArgs = { inherit pkgs; };
              modules = [
                {
                  options.home.homeDirectory = lib.mkOption {
                    type = lib.types.str;
                    default = "/Users/test";
                  };
                  options.launchd.agents = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.homeManagerModules.default
                {
                  services.resource-gate = {
                    enable = true;
                    package = resource-gate;
                    settings = { };
                  };
                }
              ];
            };

            darwinSvc = darwinEval.config.launchd.user.agents.resource-gate.serviceConfig;
            homeSvc = homeEval.config.launchd.agents.resource-gate.config;
            darwinConfigPath = builtins.elemAt darwinSvc.ProgramArguments 3;
            homeConfigPath = builtins.elemAt homeSvc.ProgramArguments 3;
          in
          assert darwinSvc.StandardOutPath == "~/Library/Logs/resource-gate.log";
          assert homeSvc.StandardOutPath == "/Users/test/Library/Logs/resource-gate.log";
          assert builtins.elemAt darwinSvc.ProgramArguments 2 == "--config";
          assert builtins.elemAt homeSvc.ProgramArguments 2 == "--config";
          pkgs.runCommand "resource-gate-nix-modules-check" { } ''
            ${lib.getExe resource-gate} config check --config ${darwinConfigPath}
            ${lib.getExe resource-gate} config check --config ${homeConfigPath}
            touch $out
          '';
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
          pkgs.cargo-nextest
          pkgs.clippy
          pkgs.rustc
          pkgs.rustfmt
        ]
        ++ lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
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
}
