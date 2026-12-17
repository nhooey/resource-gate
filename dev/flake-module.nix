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

        idle-maintenance-modules-eval =
          let
            sampleTasks = {
              second-pass = {
                priority = 20;
                minInterval = "24h";
                lowDiskInterval = "4h";
                command = [
                  "/bin/sh"
                  "-c"
                  "echo second"
                ];
              };
              first-pass = {
                priority = 10;
                minInterval = "12h";
                command = [
                  "/bin/sh"
                  "-c"
                  "echo first"
                ];
              };
            };

            darwinMaintEval = lib.evalModules {
              specialArgs = { inherit pkgs; };
              modules = [
                {
                  options.launchd.user.agents = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.launchd.daemons = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.darwinModules.idle-maintenance
                {
                  services.idle-maintenance = {
                    enable = true;
                    package = resource-gate;
                    maintenancePackage = idle-maintenance;
                    minHumanIdle = "10m";
                    requireAcPower = true;
                    lowDiskThresholdGib = 40;
                    tasks = sampleTasks;
                  };
                }
              ];
            };

            darwinDaemonEval = lib.evalModules {
              specialArgs = { inherit pkgs; };
              modules = [
                {
                  options.launchd.user.agents = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.launchd.daemons = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.darwinModules.idle-maintenance
                {
                  services.idle-maintenance = {
                    enable = true;
                    systemDaemon = true;
                    package = resource-gate;
                    maintenancePackage = idle-maintenance;
                    lowDiskThresholdGib = 40;
                    tasks = sampleTasks;
                  };
                }
              ];
            };

            nixosMaintEval = lib.evalModules {
              specialArgs = { inherit pkgs; };
              modules = [
                {
                  options.systemd.services = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.systemd.timers = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.nixosModules.idle-maintenance
                {
                  services.idle-maintenance = {
                    enable = true;
                    package = resource-gate;
                    maintenancePackage = idle-maintenance;
                    minHumanIdle = "10m";
                    requireAcPower = true;
                    lowDiskThresholdGib = 40;
                    tasks = sampleTasks;
                  };
                }
              ];
            };

            hmDarwinEval = lib.evalModules {
              specialArgs = {
                pkgs = pkgs // {
                  stdenv = pkgs.stdenv // {
                    hostPlatform = pkgs.stdenv.hostPlatform // {
                      isDarwin = true;
                      isLinux = false;
                    };
                  };
                };
              };
              modules = [
                {
                  options.home.homeDirectory = lib.mkOption {
                    type = lib.types.str;
                    default = "/Users/example";
                  };
                  options.launchd.agents = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.systemd.user.services = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.systemd.user.timers = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.homeManagerModules.idle-maintenance
                {
                  services.idle-maintenance = {
                    enable = true;
                    package = resource-gate;
                    maintenancePackage = idle-maintenance;
                    lowDiskThresholdGib = 40;
                    tasks = sampleTasks;
                  };
                }
              ];
            };

            hmLinuxEval = lib.evalModules {
              specialArgs = {
                pkgs = pkgs // {
                  stdenv = pkgs.stdenv // {
                    hostPlatform = pkgs.stdenv.hostPlatform // {
                      isDarwin = false;
                      isLinux = true;
                    };
                  };
                };
              };
              modules = [
                {
                  options.home.homeDirectory = lib.mkOption {
                    type = lib.types.str;
                    default = "/home/example";
                  };
                  options.launchd.agents = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.systemd.user.services = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                  options.systemd.user.timers = lib.mkOption {
                    type = lib.types.attrsOf lib.types.anything;
                    default = { };
                  };
                }
                self.homeManagerModules.idle-maintenance
                {
                  services.idle-maintenance = {
                    enable = true;
                    package = resource-gate;
                    maintenancePackage = idle-maintenance;
                    requireAcPower = true;
                    lowDiskThresholdGib = 40;
                    tasks = sampleTasks;
                  };
                }
              ];
            };

            darwinSvc = darwinMaintEval.config.launchd.user.agents.idle-maintenance.serviceConfig;
            darwinDaemonSvc = darwinDaemonEval.config.launchd.daemons.idle-maintenance.serviceConfig;
            nixosSvc = nixosMaintEval.config.systemd.services.idle-maintenance;
            nixosTimer = nixosMaintEval.config.systemd.timers.idle-maintenance;
            hmDarwinSvc = hmDarwinEval.config.launchd.agents.idle-maintenance.config;
            hmLinuxSvc = hmLinuxEval.config.systemd.user.services.idle-maintenance;
            hmLinuxTimer = hmLinuxEval.config.systemd.user.timers.idle-maintenance;

            findConfigArg =
              args:
              let
                idx = lib.lists.findFirstIndex (a: a == "--config") null args;
              in
              builtins.elemAt args (idx + 1);

            darwinIr = findConfigArg darwinSvc.ProgramArguments;
            hmDarwinIr = findConfigArg hmDarwinSvc.ProgramArguments;
          in
          assert darwinSvc.StartInterval == 1800;
          assert darwinSvc.ProcessType == "Background";
          assert darwinSvc.LowPriorityIO == true;
          assert darwinSvc.LowPriorityBackgroundIO == true;
          assert darwinSvc.Nice == 20;
          assert builtins.elem "--class" darwinSvc.ProgramArguments;
          assert builtins.elem "idle" darwinSvc.ProgramArguments;
          assert builtins.elem "--try" darwinSvc.ProgramArguments;
          assert builtins.elem "--skip-exit-zero" darwinSvc.ProgramArguments;
          assert builtins.elem "--require-ac" darwinSvc.ProgramArguments;
          assert builtins.elem "drain" darwinSvc.ProgramArguments;
          assert darwinDaemonSvc.StartInterval == 1800;
          assert nixosSvc.unitConfig.ConditionACPower == true;
          assert nixosSvc.serviceConfig.CPUSchedulingPolicy == "idle";
          assert nixosSvc.serviceConfig.IOSchedulingClass == "idle";
          assert nixosSvc.serviceConfig.Nice == 19;
          assert lib.hasInfix "run --class idle --try --skip-exit-zero" nixosSvc.serviceConfig.ExecStart;
          assert nixosTimer.timerConfig.OnUnitActiveSec == "30m";
          assert nixosTimer.timerConfig.OnBootSec == "15m";
          assert nixosTimer.timerConfig.Persistent == false;
          assert hmDarwinSvc.StartInterval == 1800;
          assert hmDarwinSvc.ProcessType == "Background";
          assert hmDarwinSvc.Nice == 20;
          assert hmLinuxSvc.Unit.ConditionACPower == true;
          assert hmLinuxSvc.Service.CPUSchedulingPolicy == "idle";
          assert hmLinuxSvc.Service.IOSchedulingClass == "idle";
          assert hmLinuxSvc.Service.Nice == 19;
          assert hmLinuxTimer.Timer.OnUnitActiveSec == "30m";
          assert hmLinuxTimer.Timer.OnBootSec == "15m";
          assert hmLinuxTimer.Timer.Persistent == false;
          pkgs.runCommand "idle-maintenance-modules-check" { } ''
            ${lib.getExe idle-maintenance} config check --config ${darwinIr}
            ${lib.getExe idle-maintenance} config check --config ${hmDarwinIr}
            touch $out
          '';

        mk-shim-dir-check =
          let
            shimDir = self.lib.mkShimDir {
              inherit pkgs;
              tools = [
                "example-build"
                "example-check"
              ];
            };
          in
          pkgs.runCommand "resource-gate-mk-shim-dir-check"
            {
              env = {
                SHIM_DIR = "${shimDir}";
                RESOURCE_GATE_BIN = "${resource-gate}/bin/resource-gate";
                EXAMPLE_BUILD_FIXTURE = "${../tests/fixtures/shims/example-build.sh}";
              };
            }
            ''
              ${pkgs.runtimeShell} ${../tests/checks/mk-shim-dir-check.sh}
            '';
      };

      treefmt = {
        projectRootFile = "flake.nix";
        programs = {
          nixfmt.enable = true;
          rustfmt.enable = true;
        };
      };

      devshells = {
        default = {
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

        # Opt-in structural analysis shell kept separate from devshells.default
        # so routine direnv activation stays lean.
        analysis = {
          name = "resource-gate-analysis";
          motd = "resource-gate analysis devshell — run `menu` to list commands.";
          packages = [
            pkgs.cargo
            pkgs.rustc
          ]
          ++ lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
            pkgs.libiconv
          ];
          commands = [
            # analysis
            {
              category = "analysis";
              help = "Search code structurally by AST pattern";
              package = pkgs.ast-grep;
            }
            {
              category = "analysis";
              help = "Detect unused Cargo dependencies";
              package = pkgs.cargo-machete;
            }
            {
              category = "analysis";
              help = "Inspect Rust module trees and dependency graphs";
              package = pkgs.cargo-modules;
            }
            {
              category = "analysis";
              help = "Explore Nix derivation and runtime closures";
              package = pkgs.nix-tree;
            }
          ];
        };
      };
    };
}
