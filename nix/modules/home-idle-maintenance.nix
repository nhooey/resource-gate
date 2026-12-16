self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.idle-maintenance;
  common = import ./idle-maintenance-common.nix { inherit lib pkgs self; };
  configFile = common.mkConfigFile cfg;
  programArgs = common.mkProgramArgs cfg configFile;
  isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
  isLinux = pkgs.stdenv.hostPlatform.isLinux;
in
{
  options.services.idle-maintenance = common.mkOptions {
    defaultLogPath = "${config.home.homeDirectory}/Library/Logs/idle-maintenance.log";
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      (lib.mkIf isDarwin {
        launchd.agents.idle-maintenance = {
          enable = true;
          config = common.mkLaunchdServiceConfig cfg configFile;
        };
      })
      (lib.mkIf isLinux {
        systemd.user.services.idle-maintenance = {
          Unit = {
            Description = "Idle-gated maintenance runner";
          }
          // lib.optionalAttrs cfg.requireAcPower {
            ConditionACPower = true;
          };
          Service = {
            Type = "oneshot";
            ExecStart = lib.escapeShellArgs programArgs;
            CPUSchedulingPolicy = "idle";
            IOSchedulingClass = "idle";
            Nice = 19;
          }
          // lib.optionalAttrs (cfg.extraPath != [ ]) {
            Environment = [ "PATH=${lib.makeBinPath cfg.extraPath}:/usr/bin:/bin" ];
          };
        };

        systemd.user.timers.idle-maintenance = {
          Unit.Description = "Periodic idle-gated maintenance probe";
          Timer = {
            OnBootSec = cfg.onBootSec;
            OnUnitActiveSec = common.systemdInterval cfg.intervalSeconds;
            Persistent = false;
          };
          Install.WantedBy = [ "timers.target" ];
        };
      })
    ]
  );
}
