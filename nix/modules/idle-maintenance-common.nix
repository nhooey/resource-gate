{
  lib,
  pkgs,
  self,
}:
let
  yamlFormat = pkgs.formats.yaml { };
  defaultGatePkg = self.packages.${pkgs.stdenv.hostPlatform.system}.resource-gate;
  defaultMaintenancePkg = self.packages.${pkgs.stdenv.hostPlatform.system}.idle-maintenance;

  taskSubmodule = lib.types.submodule (
    { name, ... }:
    {
      options = {
        id = lib.mkOption {
          type = lib.types.str;
          default = name;
          description = "Unique ASCII task identifier used for per-task cooldown stamps.";
        };

        command = lib.mkOption {
          type = lib.types.nonEmptyListOf lib.types.str;
          description = "Command argv list executed when the task is due.";
        };

        priority = lib.mkOption {
          type = lib.types.int;
          default = 100;
          description = "Ascending execution priority (lower numbers run first).";
        };

        minInterval = lib.mkOption {
          type = lib.types.str;
          description = "Minimum interval between successful runs under normal disk space (e.g. \"24h\", \"7d\").";
        };

        lowDiskInterval = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Optional accelerated interval when free disk space drops below threshold.";
        };

        lowDiskThresholdGib = lib.mkOption {
          type = lib.types.nullOr lib.types.number;
          default = null;
          description = "Optional per-task free-space threshold in GiB triggering lowDiskInterval.";
        };

        timeout = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Optional per-task execution timeout (e.g. \"30m\").";
        };

        workingDir = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Optional working directory for the task command.";
        };

        description = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Optional human-readable task description.";
        };
      };
    }
  );

  serializeTask =
    task:
    {
      inherit (task) id command priority;
      min_interval = task.minInterval;
    }
    // lib.optionalAttrs (task.lowDiskInterval != null) {
      low_disk_interval = task.lowDiskInterval;
    }
    // lib.optionalAttrs (task.lowDiskThresholdGib != null) {
      low_disk_threshold_gib = task.lowDiskThresholdGib;
    }
    // lib.optionalAttrs (task.timeout != null) {
      inherit (task) timeout;
    }
    // lib.optionalAttrs (task.workingDir != null) {
      working_dir = task.workingDir;
    }
    // lib.optionalAttrs (task.description != null) {
      inherit (task) description;
    };

  mkOptions =
    {
      defaultLogPath ? null,
      includeSystemDaemonOption ? false,
    }:
    {
      enable = lib.mkEnableOption "idle-gated maintenance runner";

      package = lib.mkOption {
        type = lib.types.package;
        default = defaultGatePkg;
        description = "The resource-gate package providing idle admission control.";
      };

      maintenancePackage = lib.mkOption {
        type = lib.types.package;
        default = defaultMaintenancePkg;
        description = "The idle-maintenance runner package.";
      };

      intervalSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 1800;
        description = "Periodic idle probe interval in seconds (default: 1800 / 30m).";
      };

      onBootSec = lib.mkOption {
        type = lib.types.str;
        default = "15m";
        description = "Delay after boot before the first systemd timer probe (default: 15m).";
      };

      minHumanIdle = lib.mkOption {
        type = lib.types.str;
        default = "10m";
        description = "Minimum continuous human-idle duration passed to resource-gate --min-human-idle.";
      };

      requireAcPower = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Require AC power before admitting idle maintenance tasks.";
      };

      headlessIsIdle = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Treat hosts without an interactive/graphical/TTY session as idle.";
      };

      noTaskpolicy = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Pass --no-taskpolicy to resource-gate run on macOS.";
      };

      socketPath = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional override for the resource-gate daemon Unix domain socket path.";
      };

      statusFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional override for the resource-gate daemon atomic JSON status file path.";
      };

      stateDir = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional state directory for stamps/ and queue.d/ drop-in tickets.";
      };

      diskCheckPath = lib.mkOption {
        type = lib.types.str;
        default = "/";
        description = "Filesystem path checked for available GiB when evaluating low-disk intervals.";
      };

      lowDiskThresholdGib = lib.mkOption {
        type = lib.types.nullOr lib.types.number;
        default = null;
        description = "Default free-space threshold in GiB activating lowDiskInterval for tasks.";
      };

      tasks = lib.mkOption {
        type = lib.types.attrsOf taskSubmodule;
        default = { };
        description = "Declarative recurring maintenance tasks serialized into the Cleanup IR YAML.";
      };

      extraPath = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        default = [ ];
        description = "Additional packages appended to PATH for maintenance task execution.";
      };

      extraArgs = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Additional command-line arguments appended to idle-maintenance drain.";
      };
    }
    // lib.optionalAttrs (defaultLogPath != null) {
      logPath = lib.mkOption {
        type = lib.types.str;
        default = defaultLogPath;
        description = "Log file path for launchd stdout/stderr.";
      };
    }
    // lib.optionalAttrs includeSystemDaemonOption {
      systemDaemon = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Install as a root launchd.daemons unit instead of launchd.user.agents.";
      };
    };

  mkConfigFile =
    cfg:
    let
      rawTasks = lib.attrValues cfg.tasks;
      sortedTasks = lib.sort (
        a: b: if a.priority != b.priority then a.priority < b.priority else a.id < b.id
      ) rawTasks;
      irData = {
        schema_version = 1;
        disk_check_path = cfg.diskCheckPath;
        gate = {
          resource_gate_bin = lib.getExe cfg.package;
          min_human_idle = cfg.minHumanIdle;
          require_ac = cfg.requireAcPower;
          headless_is_idle = cfg.headlessIsIdle;
          no_taskpolicy = cfg.noTaskpolicy;
        }
        // lib.optionalAttrs (cfg.socketPath != null) {
          socket = cfg.socketPath;
        }
        // lib.optionalAttrs (cfg.statusFile != null) {
          status_file = cfg.statusFile;
        };
        tasks = map serializeTask sortedTasks;
      }
      // lib.optionalAttrs (cfg.stateDir != null) {
        state_dir = cfg.stateDir;
      }
      // lib.optionalAttrs (cfg.lowDiskThresholdGib != null) {
        low_disk_threshold_gib = cfg.lowDiskThresholdGib;
      };
    in
    yamlFormat.generate "idle-maintenance.yaml" irData;

  mkProgramArgs =
    cfg: configFile:
    [
      (lib.getExe cfg.package)
    ]
    ++ lib.optionals (cfg.socketPath != null) [
      "--socket"
      cfg.socketPath
    ]
    ++ lib.optionals (cfg.statusFile != null) [
      "--status-file"
      cfg.statusFile
    ]
    ++ [
      "run"
      "--class"
      "idle"
      "--try"
      "--skip-exit-zero"
      "--min-human-idle"
      cfg.minHumanIdle
    ]
    ++ lib.optionals cfg.requireAcPower [ "--require-ac" ]
    ++ [ "--headless-is-idle=${lib.boolToString cfg.headlessIsIdle}" ]
    ++ lib.optionals cfg.noTaskpolicy [ "--no-taskpolicy" ]
    ++ [
      "--"
      (lib.getExe cfg.maintenancePackage)
      "--config"
      "${configFile}"
      "--resource-gate-bin"
      (lib.getExe cfg.package)
    ]
    ++ lib.optionals (cfg.stateDir != null) [
      "--state-dir"
      cfg.stateDir
    ]
    ++ lib.optionals (cfg.socketPath != null) [
      "--socket"
      cfg.socketPath
    ]
    ++ lib.optionals (cfg.statusFile != null) [
      "--status-file"
      cfg.statusFile
    ]
    ++ [
      "drain"
      "--inside-gate"
    ]
    ++ cfg.extraArgs;

  mkLaunchdServiceConfig =
    cfg: configFile:
    {
      ProgramArguments = mkProgramArgs cfg configFile;
      StartInterval = cfg.intervalSeconds;
      ProcessType = "Background";
      LowPriorityIO = true;
      LowPriorityBackgroundIO = true;
      Nice = 20;
      StandardOutPath = cfg.logPath;
      StandardErrorPath = cfg.logPath;
    }
    // lib.optionalAttrs (cfg.extraPath != [ ]) {
      EnvironmentVariables.PATH = "${lib.makeBinPath cfg.extraPath}:/usr/bin:/bin:/usr/sbin:/sbin";
    };

  systemdInterval =
    intervalSeconds: if intervalSeconds == 1800 then "30m" else "${toString intervalSeconds}s";
in
{
  inherit
    mkOptions
    mkConfigFile
    mkProgramArgs
    mkLaunchdServiceConfig
    systemdInterval
    ;
}
