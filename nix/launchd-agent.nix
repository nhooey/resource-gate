{
  lib,
  pkgs,
  package,
  cfg,
}:
let
  yamlFormat = pkgs.formats.yaml { };
  configFile = yamlFormat.generate "resource-gate.yaml" cfg.settings;
in
{
  enable = true;
  config = {
    ProgramArguments = [
      "${lib.getExe package}"
      "daemon"
      "--config"
      "${configFile}"
    ]
    ++ lib.optionals (cfg.heavySlots != null) [
      "--heavy-slots"
      (toString cfg.heavySlots)
    ]
    ++ lib.optionals (cfg.interactivePcoreReserve != null) [
      "--interactive-pcore-reserve"
      (toString cfg.interactivePcoreReserve)
    ]
    ++ lib.optionals (cfg.socketPath != null) [
      "--socket"
      cfg.socketPath
    ]
    ++ lib.optionals (cfg.statusFile != null) [
      "--status-file"
      cfg.statusFile
    ]
    ++ lib.optionals (cfg.jobserverFifo != null) [
      "--jobserver-fifo"
      cfg.jobserverFifo
    ]
    ++ cfg.extraArgs;
    RunAtLoad = true;
    KeepAlive = true;
    ProcessType = "Standard";
    StandardOutPath = cfg.logPath;
    StandardErrorPath = cfg.logPath;
  };
}
