#!/usr/bin/env bash
set -euo pipefail

. "$DEVENV_TEST_LIB"

cleanup() {
  for repo in repo2 repo1; do
    if [ -d "$repo" ]; then
      (cd "$repo" && devenv processes down >/dev/null 2>&1) || true
    fi
    if [ -f "$repo/up.pid" ]; then
      kill "$(cat "$repo/up.pid")" 2>/dev/null || true
      wait "$(cat "$repo/up.pid")" 2>/dev/null || true
      rm -f "$repo/up.pid"
    fi
    if [ -f "$repo/server.pid" ]; then
      kill "$(cat "$repo/server.pid")" 2>/dev/null || true
      rm -f "$repo/server.pid"
    fi
  done
}
trap cleanup EXIT

base_port=$(python3 - <<'PY'
import errno
import socket

def can_allocate(port):
    listeners = []
    try:
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind(("0.0.0.0", port))
        sock.listen(1)
        listeners.append(sock)

        try:
            sock6 = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
            sock6.bind(("::1", port))
            sock6.listen(1)
            listeners.append(sock6)
        except OSError as error:
            if error.errno not in {
                errno.EADDRNOTAVAIL,
                errno.EAFNOSUPPORT,
                errno.EPROTONOSUPPORT,
            }:
                return False

        return True
    except OSError:
        return False
    finally:
        for listener in listeners:
            listener.close()

for _ in range(1000):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    if port < 65436 and can_allocate(port):
        print(port)
        break
else:
    raise SystemExit("could not find an allocatable base port")
PY
)

make_repo() {
  local repo=$1
  mkdir -p "$repo"
  # While web waits for this prerequisite, another project must not be able
  # to claim its port, and TCP probes must not see a ready server yet.
  cat > "$repo/check-reservation.py" <<'PYTHON'
import errno
import socket
import sys
from pathlib import Path

address = ("127.0.0.1", int(sys.argv[1]))
with socket.socket() as sock:
    try:
        sock.bind(address)
    except OSError as error:
        if error.errno != errno.EADDRINUSE:
            raise
    else:
        raise SystemExit(f"{address} was released before launch")
with socket.socket() as sock:
    sock.settimeout(2)
    # tasks run also schedules this prerequisite when attaching to a live
    # manager. Only the server writes allocated-port, cleared before each start.
    connected = sock.connect_ex(address) == 0
    if connected != Path("allocated-port").exists():
        raise SystemExit(f"unexpected TCP readiness for {address}: {connected}")
PYTHON
  cat > "$repo/server.py" <<'PY'
import socket
import sys
import os
from pathlib import Path

port = int(sys.argv[1])

with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
    sock.bind(("127.0.0.1", port))
    Path("server.pid").write_text(f"{os.getpid()}\n")
    Path("allocated-port").write_text(f"{port}\n")
    sock.listen(16)
    while True:
        conn, _addr = sock.accept()
        conn.close()
PY
  cat > "$repo/devenv.nix" <<'NIX'
{ config, lib, pkgs, ... }:
let
  allocatedPort = config.processes.web.ports.http.value;
in
{
  imports = [ ./extra.nix ];
  env.ALLOCATED_PORT = toString allocatedPort;

  tasks."test:prepare".exec = "exec ${lib.getExe pkgs.python3} check-reservation.py ${toString allocatedPort}";
  tasks."test:unrelated".exec = ''
    ${lib.getExe pkgs.python3} -c 'import socket, sys; socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=2).close()' "$ALLOCATED_PORT"
    echo "$ALLOCATED_PORT" > unrelated-port
  '';
  tasks."test:port" = {
    wantedBy = [ ];
    after = [ "devenv:processes:web" ];
    exec = ''
      test "$ALLOCATED_PORT" = "$(cat allocated-port)"
      echo "$ALLOCATED_PORT" > task-port
    '';
  };

  processes.web = {
    after = [ "test:prepare@succeeded" ];
    ports.http.allocate = __BASE_PORT__;
    restart.on = "never";
    ready.exec = "test -s allocated-port";
    exec = ''
      exec ${lib.getExe pkgs.python3} server.py ${toString allocatedPort}
    '';
  };
}
NIX
  cat > "$repo/extra.nix" <<'NIX'
{ ... }: { }
NIX
  python3 - "$repo/devenv.nix" "$base_port" <<'PYEDIT'
from pathlib import Path
import sys

path = Path(sys.argv[1])
path.write_text(path.read_text().replace("__BASE_PORT__", sys.argv[2]))
PYEDIT
}

# These probe a TCP port rather than an HTTP endpoint, so they are local. The
# names stay clear of devenv's own `wait_for_port`, which takes a timeout and
# checks something else.
tcp_is_ready() {
  (echo > "/dev/tcp/127.0.0.1/$1") >/dev/null 2>&1
}

tcp_is_gone() {
  ! tcp_is_ready "$1"
}

port_is_allocatable() {
  local port=$1
  python3 - "$port" <<'PY' >/dev/null 2>&1
import socket
import sys
import errno

port = int(sys.argv[1])
listeners = []
try:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("0.0.0.0", port))
    sock.listen(1)
    listeners.append(sock)

    sock6 = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    sock6.bind(("::1", port))
    sock6.listen(1)
    listeners.append(sock6)
except OSError as error:
    if error.errno not in {
        errno.EADDRNOTAVAIL,
        errno.EAFNOSUPPORT,
        errno.EPROTONOSUPPORT,
    }:
        raise SystemExit(1)
finally:
    for listener in listeners:
        listener.close()
PY
}

manager_pid_file() {
  local dotfile hash
  dotfile="$(cd "$1" && pwd -P)/.devenv"
  if command -v sha256sum >/dev/null 2>&1; then
    hash=$(printf '%s' "$dotfile" | sha256sum | cut -c1-7)
  else
    hash=$(printf '%s' "$dotfile" | shasum -a 256 | cut -c1-7)
  fi
  printf '%s/devenv-%s/processes/native-manager.pid\n' "${XDG_RUNTIME_DIR:-/tmp}" "$hash"
}

start_repo() {
  local repo=$1
  rm -f "$repo/allocated-port" "$repo/server.pid" "$repo/up.log"
  (cd "$repo" && devenv --no-tui up > up.log 2>&1) &
  echo $! > "$repo/up.pid"
}

start_repo_detached() {
  local repo=$1
  rm -f "$repo/allocated-port" "$repo/server.pid" "$repo/up.log"
  (cd "$repo" && devenv --no-tui up -d > up.log 2>&1)
}

stop_repo() {
  local repo=$1
  if [ -d "$repo" ]; then
    (cd "$repo" && devenv processes down >/dev/null 2>&1) || true
  fi
  if [ -f "$repo/up.pid" ]; then
    kill "$(cat "$repo/up.pid")" 2>/dev/null || true
    wait "$(cat "$repo/up.pid")" 2>/dev/null || true
    rm -f "$repo/up.pid"
  fi
  if [ -f "$repo/server.pid" ]; then
    kill "$(cat "$repo/server.pid")" 2>/dev/null || true
    rm -f "$repo/server.pid"
  fi
}

rm -rf repo1 repo2
make_repo repo1
make_repo repo2

# Warm repo2 while the base port is free. This creates eval-cache entries that
# must be replayed/revalidated when repo2 starts again below.
start_repo_detached repo2 || { cat repo2/up.log; exit 1; }
wait_until 15 test -s "repo2/allocated-port" || { cat repo2/up.log; exit 1; }
repo2_warm_port=$(cat repo2/allocated-port)
if [ "$repo2_warm_port" != "$base_port" ]; then
  echo "Expected warm repo2 run to use free base port $base_port"
  cat repo2/up.log
  exit 1
fi
stop_repo repo2
wait_until 15 tcp_is_gone "$base_port" || { cat repo2/up.log; exit 1; }
wait_until 15 port_is_allocatable "$base_port" || { cat repo2/up.log; exit 1; }

# Foreground startup includes cold shell evaluation and builds.
start_repo repo1
wait_until 120 test -s "repo1/allocated-port" || { cat repo1/up.log; exit 1; }
repo1_process_port=$(cat repo1/allocated-port)
wait_until 15 tcp_is_ready "$repo1_process_port" || { cat repo1/up.log; exit 1; }

# A cold tasks run must revalidate the cached port, release the new
# reservation for the server, and give the task the same port.
(
  cd repo2
  rm -f allocated-port task-port
  devenv --no-tui tasks run test:port
  test -s task-port
  test "$(cat task-port)" != "$base_port"
  wait_until 15 tcp_is_gone "$(cat task-port)"

  rm -f allocated-port task-port
  # An ordinary client must still reach repo1, even after a run that moved web.
  devenv --no-tui tasks run test:unrelated
  test "$(cat unrelated-port)" = "$base_port"
  test ! -f allocated-port

  # No two ports are available at or above 65535. Serializing this process
  # must not try to reserve either port, even when web itself needs to move.
  cat > extra.nix <<'NIX'
{ ... }: {
  processes.unused = {
    exec = "sleep 60";
    ports.first.allocate = 65535;
    ports.second.allocate = 65535;
  };
}
NIX
  rm unrelated-port
  devenv --no-tui tasks run test:unrelated
  test "$(cat unrelated-port)" = "$base_port"
  test ! -f allocated-port
  devenv --no-tui tasks run test:port
  test "$(cat task-port)" != "$base_port"
  wait_until 15 tcp_is_gone "$(cat task-port)"
  echo '{ ... }: { }' > extra.nix

  rm -f allocated-port task-port unrelated-port
  echo 'strict_ports: true' > devenv.local.yaml
  devenv --no-tui tasks run test:unrelated
  test "$(cat unrelated-port)" = "$base_port"
  test ! -f allocated-port
  if devenv --no-tui tasks run test:port > strict.log 2>&1; then
    echo "Expected strict port allocation to fail before starting web"
    exit 1
  fi
  grep -F "Port $base_port is already in use" strict.log || { cat strict.log; exit 1; }
  grep -F "disable strict port mode" strict.log || { cat strict.log; exit 1; }
  test ! -f allocated-port
  rm devenv.local.yaml

  # The test runner must also keep the port while web waits for test:prepare.
  devenv --no-tui test
  test -s allocated-port
  test "$(cat allocated-port)" != "$base_port"
  wait_until 15 tcp_is_gone "$(cat allocated-port)"
)

start_repo repo2
wait_until 120 test -s "repo2/allocated-port" || { cat repo2/up.log; exit 1; }
repo2_process_port=$(cat repo2/allocated-port)
wait_until 15 tcp_is_ready "$repo2_process_port" || { cat repo2/up.log; exit 1; }

echo "base port: $base_port"
echo "repo2 warm port: $repo2_warm_port"
echo "repo1 process port: $repo1_process_port"
echo "repo2 process port: $repo2_process_port"

if [ "$repo1_process_port" != "$base_port" ]; then
  echo "Expected first repo to use free base port $base_port"
  exit 1
fi

if [ "$repo2_process_port" = "$base_port" ]; then
  echo "Expected second repo to dynamically skip occupied base port $base_port"
  cat repo2/up.log
  exit 1
fi

if [ "$repo1_process_port" = "$repo2_process_port" ]; then
  echo "Expected two running repos to have distinct process ports"
  exit 1
fi

repo2_pid_file=$(manager_pid_file repo2)
wait_until 15 test -s "$repo2_pid_file" || { cat repo2/up.log; exit 1; }

# Only the repo that had to move reports both ports.
moved="uses port $repo2_process_port for 'http' instead of the declared $base_port"
grep -F "Process 'web' $moved" repo2/up.log || { cat repo2/up.log; exit 1; }
if grep -F "instead of the declared" repo1/up.log; then
  exit 1
fi
(cd repo2 && devenv processes list) > repo2/list.log
grep -F "http:$repo2_process_port (declared $base_port)" repo2/list.log || { cat repo2/list.log; exit 1; }
(cd repo1 && devenv processes list) > repo1/list.log
grep -F "http:$base_port" repo1/list.log || { cat repo1/list.log; exit 1; }
if grep -F "(declared" repo1/list.log; then
  exit 1
fi

# Reuse the running manager's assignment and leave its server running.
(
  cd repo2
  for strict in false true; do
    echo "strict_ports: $strict" > devenv.local.yaml
    rm -f task-port
    devenv --no-tui tasks run test:port
    test "$(cat task-port)" = "$repo2_process_port"
    tcp_is_ready "$repo2_process_port"
  done
  rm devenv.local.yaml
)

repo2_shell_port=$(cd repo2 && devenv --no-tui shell -- printenv ALLOCATED_PORT | tail -n 1 | tr -d '[:space:]')
if [ "$repo2_shell_port" != "$repo2_process_port" ]; then
  echo "Expected repo2 shell to report allocated port $repo2_process_port, got $repo2_shell_port"
  exit 1
fi

# direnv reloads when the manager starts or stops, since its ports change.
if ! grep -qxF "$repo2_pid_file" repo2/.devenv/input-paths.txt; then
  echo "Expected repo2 input-paths.txt to watch $repo2_pid_file"
  cat repo2/.devenv/input-paths.txt
  exit 1
fi

# A command that only reads the environment must not allocate a port for a
# process added after the manager started. Its base port is already occupied.
cat > repo2/extra.nix <<'NIX'
{ config, ... }: {
  env.UNSTARTED_PORT = toString config.processes.unstarted.ports.http.value;
  processes.unstarted = {
    ports.http.allocate = __BASE_PORT__;
    start.enable = false;
    exec = "sleep 60";
  };
}
NIX
python3 - repo2/extra.nix "$base_port" <<'PYEDIT'
from pathlib import Path
import sys

path = Path(sys.argv[1])
path.write_text(path.read_text().replace("__BASE_PORT__", sys.argv[2]))
PYEDIT
unstarted_shell_port=$(cd repo2 && devenv --no-tui shell -- printenv UNSTARTED_PORT | tail -n 1 | tr -d '[:space:]')
if [ "$unstarted_shell_port" != "$base_port" ]; then
  echo "Expected shell to leave unstarted process at base port $base_port, got $unstarted_shell_port"
  exit 1
fi

echo "Two devenv projects with the same base port run concurrently."
