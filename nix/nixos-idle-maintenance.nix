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
in
{
  options.services.idle-maintenance = common.mkOptions { };

  config = lib.mkIf cfg.enable {
    systemd.services.idle-maintenance = {
      description = "Idle-gated maintenance runner";
      path = cfg.extraPath;
      unitConfig = lib.optionalAttrs cfg.requireAcPower {
        ConditionACPower = true;
      };
      serviceConfig = {
        Type = "oneshot";
        ExecStart = lib.escapeShellArgs programArgs;
        CPUSchedulingPolicy = "idle";
        IOSchedulingClass = "idle";
        Nice = 19;
      };
    };

    systemd.timers.idle-maintenance = {
      description = "Periodic idle-gated maintenance probe";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = cfg.onBootSec;
        OnUnitActiveSec = common.systemdInterval cfg.intervalSeconds;
        Persistent = false;
      };
    };
  };
}
