{ pkgs, lib, config, ... }:

let
  cfg = config.services.dragonfly;
  types = lib.types;

  # Port allocation (port 0 means unix socket only)
  basePort = cfg.port;
  allocatedPort = if cfg.port == 0 then 0 else config.processes.dragonfly.ports.main.value;

  DRAGONFLY_UNIX_SOCKET = "${config.env.DEVENV_RUNTIME}/dragonfly.sock";

  args = [
    "--logtostderr"
    "--port=${toString allocatedPort}"
    "--dir=${config.env.DRAGONFLY_DATA}"
  ]
  ++ lib.optional (cfg.bind != null) "--bind=${cfg.bind}"
  ++ lib.optionals (allocatedPort == 0) [
    "--unixsocket=${DRAGONFLY_UNIX_SOCKET}"
    "--unixsocketperm=700"
  ]
  ++ cfg.extraArgs;
in
{
  options.services.dragonfly = {
    enable = lib.mkEnableOption "Dragonfly process";

    package = lib.mkOption {
      type = types.package;
      description = "Which package of Dragonfly to use";
      default = pkgs.dragonflydb;
      defaultText = lib.literalExpression "pkgs.dragonflydb";
    };

    bind = lib.mkOption {
      type = types.nullOr types.str;
      default = "127.0.0.1";
      description = ''
        The IP interface to bind to.
        `null` means "all interfaces".
      '';
      example = "127.0.0.1";
    };

    port = lib.mkOption {
      type = types.port;
      default = 0;
      example = 6379;
      description = ''
        The TCP port to accept connections.
        With the default, 0, Dragonfly does not listen on TCP and a unix socket file will be found at $DRAGONFLY_UNIX_SOCKET.
      '';
    };

    extraArgs = lib.mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "--maxmemory=1gb" ];
      description = ''
        Additional arguments passed to `dragonfly`.
        See <https://www.dragonflydb.io/docs/managing-dragonfly/flags>.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    packages = [ cfg.package ];

    env = {
      DRAGONFLY_DATA = config.env.DEVENV_STATE + "/dragonfly";
      DRAGONFLY_PORT = if allocatedPort == 0 then null else allocatedPort;
      DRAGONFLY_UNIX_SOCKET = if allocatedPort == 0 then DRAGONFLY_UNIX_SOCKET else null;
    };

    processes.dragonfly = {
      ports = lib.mkIf (cfg.port != 0) {
        main.allocate = basePort;
      };
      exec = "exec ${cfg.package}/bin/dragonfly ${lib.escapeShellArgs args}";

      # An allocated TCP port is probed automatically; the unix socket is not.
      ready = lib.mkIf (cfg.port == 0) {
        exec = "${pkgs.redis}/bin/redis-cli -s ${DRAGONFLY_UNIX_SOCKET} ping";
      };
    };
  };
}
