{
  lib,
  package,
  cfg,
}:
{
  enable = true;
  config = {
    ProgramArguments = [
      "${lib.getExe package}"
      "daemon"
      "--heavy-slots"
      (toString cfg.heavySlots)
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
