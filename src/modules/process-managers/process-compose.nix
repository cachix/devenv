{ pkgs, config, lib, ... }:
let
  cfg = config.process.managers.process-compose;
  settingsFormat = pkgs.formats.yaml { };
  processManagerTypes = import ../lib/process-manager-types.nix { inherit lib; };

  parseProcessDep = import ../lib/parse-process-dep.nix { inherit lib; };

  hasProcesses = config.processes != { };
  formatArgs = lib.cli.toCommandLineShellGNU or lib.cli.toGNUCommandLineShell;
  managerArgs = config.process.manager.args;
  detachFlags = [ "D" "detached" "detached-with-tui" ];
  backgroundArgs = removeAttrs managerArgs (detachFlags ++ [ "detach-on-success" ]);

  # Compute depends_on entries from `before` lists across all processes.
  # If process A says before = ["devenv:processes:B"], then B depends_on A.
  beforeDepsMap =
    let
      allProcesses = config.processes;
      contributions = lib.concatLists (lib.mapAttrsToList
        (name: process:
          let
            beforeProcessDeps = lib.filter (x: x != null) (map parseProcessDep process.before);
          in
          map
            (dep: {
              target = dep.name;
              source = name;
              condition = dep.pcCondition;
            })
            beforeProcessDeps
        )
        allProcesses);
    in
    # Group by target process name
    lib.foldl'
      (acc: entry:
        acc // {
          ${entry.target} = (acc.${entry.target} or { }) // {
            ${entry.source} = { condition = entry.condition; };
          };
        }
      )
      { }
      contributions;
in
{
  options.process.managers.process-compose = {
    enable = lib.mkEnableOption "process-compose as the process manager" // {
      internal = true;
    };

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.process-compose;
      defaultText = lib.literalExpression "pkgs.process-compose";
      description = "The process-compose package to use.";
    };

    port = lib.mkOption {
      type = lib.types.int;
      default = 8080;
      description = ''
        The port to bind the process-compose server to.

        Not used when `unixSocket.enable` is true.
      '';
    };

    unixSocket = {
      enable = lib.mkEnableOption "running the process-compose server over unix domain sockets instead of tcp" // {
        default = true;
      };

      path = lib.mkOption {
        type = lib.types.str;
        default = "${config.devenv.runtime}/pc.sock";
        defaultText = lib.literalExpression "\${config.devenv.runtime}/pc.sock";
        description = "Override the path to the unix socket.";
      };
    };

    tui = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Enable the TUI (Terminal User Interface)";
      };
    };

    configFile = lib.mkOption {
      type = lib.types.path;
      internal = true;
    };

    settings = lib.mkOption {
      type = settingsFormat.type;
      description = ''
        Top-level process-compose.yaml options

        Example: https://github.com/F1bonacc1/process-compose/blob/main/process-compose.yaml
      '';
      default = { };
      example = {
        environment = [ "ENVVAR_FOR_THIS_PROCESS_ONLY=foobar" ];
        availability = {
          restart = "on_failure";
          backoff_seconds = 2;
          max_restarts = 5; # default: 0 (unlimited)
        };
        depends_on.some-other-process.condition =
          "process_completed_successfully";
      };
    };

    capabilities = lib.mkOption {
      type = processManagerTypes.capabilities;
      internal = true;
      readOnly = true;
      description = "Capabilities provided by the process-compose process manager.";
      default = {
        background_start = true;
        devenv_attach = false;
        wait_ready = true;
        individual_control = false;
        cold_start_subset = true;
      };
    };

    adapter = lib.mkOption {
      type = processManagerTypes.adapter;
      internal = true;
      readOnly = true;
      default = { terminal = "none"; stop = "process-scope"; client = "process-compose"; };
      description = "Runtime adapter settings of the process-compose process manager.";
    };

    stopCommand = lib.mkOption {
      type = processManagerTypes.stopCommand;
      internal = true;
      readOnly = true;
      default = null;
      description = "Manager-specific graceful stop command, if one is available.";
    };
  };

  config = lib.mkMerge [
    (lib.mkIf cfg.enable {
      env = {
        PC_CONFIG_FILES = if hasProcesses then toString cfg.configFile else null;
        PC_SOCKET_PATH = if hasProcesses && cfg.unixSocket.enable then cfg.unixSocket.path else null;
      };

      changelogs = [
        {
          date = "2026-07-29";
          title = "`PC_CONFIG_FILES` and `PC_SOCKET_PATH` are only set when processes are defined";
          when = !hasProcesses;
          description = ''
            A shell without any `processes` no longer exports `PC_CONFIG_FILES` and `PC_SOCKET_PATH`.

            Running your own `process-compose` from such a shell now picks up its own config instead of devenv's.
          '';
        }
      ];

      process.manager.detach = lib.any (flag: (managerArgs.${flag} or false) == true) detachFlags;
      process.manager.args = {
        "config" = cfg.configFile;
        "disable-dotenv" = true;
        "port" = if !cfg.unixSocket.enable then toString cfg.port else null;
        # Prevent the TUI from immediately closing if all processes fail.
        # Improves the UX by letting users inspect the logs.
        "keep-project" = cfg.tui.enable;
        "unix-socket" =
          if cfg.unixSocket.enable
          then cfg.unixSocket.path
          else null;
        # TODO: move -t (for tui) here. We need a newer nixpkgs for optionValueSeparator = "=".
      };

      process.manager.command = lib.mkDefault ''
        if [[ "''${DEVENV_PROCESS_MANAGER_BACKGROUND:-}" == 1 ]]; then
          # Devenv already detached. Keep the server in its managed scope.
          export PC_TUI_ENABLED=0
          process_compose_args=(${formatArgs { } backgroundArgs})
          # Treat names as positional arguments. A self-detaching launcher
          # on older CLIs appends -t=false, so it cannot use this separator.
          process_compose_up=(up --)
        else
          process_compose_args=(${formatArgs { } managerArgs})
          process_compose_up=(up ${lib.optionalString (!config.process.manager.detach) "--"})
        fi

        # Ensure the log directory exists
        mkdir -p "${config.devenv.state}/process-compose"

        ${lib.optionalString cfg.unixSocket.enable ''
        # Attach to an existing process-compose instance if:
        # - The unix socket is enabled
        # - The socket file exists
        # - The file is a unix socket
        # - There's an active process listening on the socket
        if ${pkgs.coreutils}/bin/timeout 1 ${lib.getExe pkgs.socat} - "UNIX-CONNECT:$PC_SOCKET_PATH" </dev/null >/dev/null 2>&1; then
          echo "Attaching to existing process-compose server at $PC_SOCKET_PATH" >&2
          exec ${lib.getExe cfg.package} --unix-socket "$PC_SOCKET_PATH" attach "$@"
        fi
        ''}

        # Start a new process-compose server
        ${lib.getExe cfg.package} "''${process_compose_args[@]}" \
          -t="''${PC_TUI_ENABLED:-${lib.boolToString cfg.tui.enable}}" \
          "''${process_compose_up[@]}" "$@" &
      '';

      packages = [ cfg.package ];

      process.managers.process-compose = {
        configFile = lib.mkDefault (settingsFormat.generate "process-compose.yaml" cfg.settings);
        settings = {
          version = lib.mkDefault "0.5";
          is_strict = lib.mkDefault true;
          log_location = lib.mkDefault "${config.devenv.state}/process-compose/process-compose.log";
          shell = {
            shell_command = lib.mkDefault (lib.getExe pkgs.bashInteractive);
            shell_argument = lib.mkDefault "-c";
            elevated_shell_command = lib.mkDefault "sudo";
            # Pass-through environment variables required by devenv-tasks when using elevated processes.
            elevated_shell_argument = lib.mkDefault (lib.concatStringsSep " " [
              "DEVENV_DOTFILE='${config.devenv.dotfile}'"
              "DEVENV_CMDLINE=\"$DEVENV_CMDLINE\""
              "DEVENV_TASK_FILE='${config.task.config}'"
              "-S"
            ]);
          };
          processes = lib.mapAttrs
            (name: value:
              let
                # Interactive and disabled processes bypass the task wrapper.
                direct = !value.start.enable || (value.process-compose.is_interactive or false);
                command =
                  if direct then value.exec
                  else if value.process-compose.is_elevated or false
                  then config.process.taskCommandsBase.${name}
                  else config.process.taskCommands.${name};
                envList = lib.mapAttrsToList (k: v: "${k}=${v}") value.env;
                pcEnv = value.process-compose.environment or [ ];

                # Translate ready -> readiness_probe
                typedProbe = lib.optionalAttrs
                  (value.ready != null && (value.ready.exec != null || value.ready.http.get != null))
                  (
                    let r = value.ready; in {
                      readiness_probe =
                        (lib.optionalAttrs (r.exec != null) { exec.command = r.exec; })
                        // (lib.optionalAttrs (r.http.get != null) { http_get = r.http.get; })
                        // {
                          initial_delay_seconds = r.initial_delay;
                          period_seconds = r.period;
                          timeout_seconds = r.probe_timeout;
                          inherit (r) success_threshold failure_threshold;
                        };
                    }
                  );

                # Translate restart -> availability
                typedAvailability = {
                  availability = {
                    restart =
                      if value.supervisionMode == "native" then "no"
                      else if value.restart.on == "never" then "no"
                      else value.restart.on;
                  } // lib.optionalAttrs (value.supervisionMode == "external" && value.restart.max != null) {
                    max_restarts = value.restart.max;
                  };
                };

                # User escape hatch. `environment` is a list and is merged
                # separately below; recursiveUpdate would replace it wholesale.
                pcAttrs = removeAttrs value.process-compose [ "environment" ];

                # Merge depends_on from `before` lists of other processes.
                # after-derived deps (existingDepsOn) take precedence over before-derived deps
                # when the same source process appears in both.
                beforeDeps = beforeDepsMap.${name} or { };
                existingDepsOn = pcAttrs.depends_on or { };
                mergedDepsOn = beforeDeps // existingDepsOn;

                # Wrapped processes receive SIGTERM; devenv-tasks translates it and
                # needs an outer margin beyond the service grace period.
                typedShutdown = {
                  shutdown = {
                    signal = if direct then value.shutdown.signal else 15;
                    timeout_seconds = value.shutdown.grace + 5;
                  };
                };

                # Derived process-compose attrs from devenv's abstractions.
                derived = { inherit command; }
                  // typedAvailability
                  // typedProbe
                  // typedShutdown;

                # User leaves win over derived defaults at any depth.
                # Without recursiveUpdate, setting `process-compose.readiness_probe.failure_threshold`
                # would replace the entire derived `readiness_probe` (losing `exec.command`).
                # Same hazard for `availability` and any other derived attrset.
                merged = lib.recursiveUpdate derived pcAttrs;
              in
              merged
              // { environment = envList ++ pcEnv; }
              // lib.optionalAttrs (mergedDepsOn != { }) { depends_on = mergedDepsOn; }
              // lib.optionalAttrs (!value.start.enable) { disabled = true; }
            )
            config.processes;
        };
      };
    })
  ];
}
