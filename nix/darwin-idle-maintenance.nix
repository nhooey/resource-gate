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
  serviceConfig = common.mkLaunchdServiceConfig cfg configFile;
in
{
  options.services.idle-maintenance = common.mkOptions {
    defaultLogPath = "~/Library/Logs/idle-maintenance.log";
    includeSystemDaemonOption = true;
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      (lib.mkIf (!cfg.systemDaemon) {
        launchd.user.agents.idle-maintenance.serviceConfig = serviceConfig;
      })
      (lib.mkIf cfg.systemDaemon {
        launchd.daemons.idle-maintenance.serviceConfig = serviceConfig;
      })
    ]
  );
}
