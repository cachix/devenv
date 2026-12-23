# Build setup-postgres with stand-in initdb/pg_ctl/psql so the interrupt
# path can be tested without a real PostgreSQL server.
{
  pkgs ? import <nixpkgs> { },
  postgresNix,
}:
let
  lib = pkgs.lib;
  mockInitdb = pkgs.writeShellScriptBin "initdb" ''
    set -eu
    mkdir -p "$PGDATA"
    # Real initdb creates a writable config before setup copies over it.
    touch "$PGDATA/PG_VERSION" "$PGDATA/postgresql.conf"
  '';
  mockPgCtl = pkgs.writeShellScriptBin "pg_ctl" ''
    set -eu
    data=""
    mode=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "-D" ]; then
        data=$arg
      fi
      case "$arg" in
        start|stop) mode=$arg ;;
      esac
      prev=$arg
    done
    printf 'pg_ctl %s\n' "$*" >> "''${MOCK_LOG:?}"
    if [ "$mode" = start ]; then
      printf '99999\n' > "$data/postmaster.pid"
    elif [ "$mode" = stop ]; then
      rm -f "$data/postmaster.pid"
    fi
  '';
  mockPsql = pkgs.writeShellScriptBin "psql" ''
    set -eu
    printf 'psql %s\n' "$*" >> "''${MOCK_LOG:?}"
    # Stay inside the window between pg_ctl start and pg_ctl stop.
    sleep "''${MOCK_PSQL_SLEEP:-60}"
  '';
  fakePostgres = pkgs.symlinkJoin {
    name = "fake-postgres";
    paths = [
      mockInitdb
      mockPgCtl
      mockPsql
    ];
  };
  eval = lib.evalModules {
    specialArgs = { inherit pkgs; };
    modules = [
      ({ ... }: {
        options.changelogs = lib.mkOption {
          type = lib.types.listOf lib.types.anything;
          default = [ ];
        };
        options.packages = lib.mkOption {
          type = lib.types.listOf lib.types.package;
          default = [ ];
        };
        options.env = lib.mkOption {
          type = lib.types.lazyAttrsOf lib.types.anything;
          default = { };
        };
        options.processes = lib.mkOption {
          type = lib.types.lazyAttrsOf lib.types.anything;
          default = { };
        };
        options.assertions = lib.mkOption {
          type = lib.types.listOf lib.types.unspecified;
          default = [ ];
        };
      })
      {
        env.DEVENV_RUNTIME = "/tmp/devenv-runtime";
        env.DEVENV_STATE = "/tmp/devenv-state";
        services.postgres.enable = true;
        services.postgres.package = fakePostgres;
        services.postgres.createDatabase = false;
        services.postgres.initialDatabases = [
          { name = "appdb"; }
        ];
      }
      postgresNix
    ];
  };
in
pkgs.writeText "start-postgres-exec" eval.config.processes.postgres.exec
