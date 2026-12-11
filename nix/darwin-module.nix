self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.resource-gate;
  defaultPkg = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
in
{
  options.services.resource-gate = {
    enable = lib.mkEnableOption "resource-gate macOS resource coordination daemon";

    package = lib.mkOption {
      type = lib.types.package;
      default = defaultPkg;
      description = "The resource-gate package to run.";
    };

    heavySlots = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2;
      description = "Default maximum concurrent heavy-command slots.";
    };

    interactivePcoreReserve = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 2;
      description = "Number of performance cores reserved for interactive responsiveness.";
    };

    socketPath = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional override for the daemon Unix domain socket path.";
    };

    statusFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional override for the atomic JSON status snapshot path.";
    };

    jobserverFifo = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional override for the GNU Make 4.4 jobserver FIFO path.";
    };

    logPath = lib.mkOption {
      type = lib.types.str;
      default = "/tmp/resource-gate.log";
      description = "Log file path for launchd stdout/stderr.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Additional command-line arguments passed to resource-gate daemon.";
    };
  };

  config = lib.mkIf cfg.enable {
    launchd.user.agents.resource-gate = {
      serviceConfig =
        (import ./launchd-agent.nix {
          inherit lib cfg;
          package = cfg.package;
        }).config;
    };
  };
}
