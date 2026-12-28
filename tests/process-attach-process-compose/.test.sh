#!/usr/bin/env bash

# Attach, status, logs, and individual control must fail without disturbing
# process-compose. list and wait talk to the running process-compose server.

set -eux

. "$DEVENV_TEST_LIB"

export DEVENV_NO_AI_AGENT=1

PORT=18661
PID_FILE="$PWD/.devenv/processes.pid"
STATE_FILE=

manager_pid() {
  jq -r '.scope.leader.pid' "$STATE_FILE"
}

cleanup() {
  status=$?
  trap - EXIT INT TERM
  if [ "$status" -ne 0 ]; then
    ps -o pid,ppid,stat,command -u "$(id -u)" | grep -E 'devenv|process-compose|http.server' >&2 || true
    if [ -f .devenv/processes.log ]; then
      tail -n 100 .devenv/processes.log >&2 || true
    fi
  fi
  devenv processes down >/dev/null 2>&1 || true
  wait_for_http_gone "$PORT" 30 || status=1
  exit "$status"
}
trap cleanup EXIT INT TERM

devenv up -d
wait_for_http_ready "$PORT" 60
test -L "$PID_FILE"
RUNTIME_PROCESS_DIR=$(dirname "$(readlink "$PID_FILE")")
STATE_FILE="$RUNTIME_PROCESS_DIR/external-manager.json"
test -s "$STATE_FILE"
jq -e '
  .manager_id == "process-compose"
  and .capabilities_source == "nix"
  and .adapter_source == "nix"
  and .capabilities == {
    "background_start": true,
    "devenv_attach": false,
    "wait_ready": true,
    "individual_control": false,
    "cold_start_subset": true
  }
  and .adapter == {
    "terminal": "none",
    "stop": "process-scope",
    "client": "process-compose"
  }
' "$STATE_FILE" >/dev/null
MANAGER_PID=$(manager_pid)
test "$(sed -n '1p' "$PID_FILE")" = "$MANAGER_PID"
kill -0 "$MANAGER_PID"

if devenv processes attach >attach.txt 2>&1; then
  echo "attach unexpectedly accepted process-compose" >&2
  exit 1
fi
grep -Fq "process manager 'process-compose' does not support devenv attach" attach.txt

for command in \
  "status alpha" \
  "logs alpha"
do
  if devenv processes $command >native-only.txt 2>&1; then
    echo "native-only command unexpectedly accepted process-compose: $command" >&2
    exit 1
  fi
  grep -q "only supported with the native process manager" native-only.txt
  test "$(manager_pid)" = "$MANAGER_PID"
  kill -0 "$MANAGER_PID"
  http_is_ready "$PORT"
done

for command in \
  "start alpha" \
  "stop alpha" \
  "restart alpha"
do
  if devenv processes $command >unsupported-operation.txt 2>&1; then
    echo "unsupported command unexpectedly accepted process-compose: $command" >&2
    exit 1
  fi
  grep -Fq "process manager 'process-compose' does not support individual process control" \
    unsupported-operation.txt
  test "$(manager_pid)" = "$MANAGER_PID"
  kill -0 "$MANAGER_PID"
  http_is_ready "$PORT"
done

devenv processes wait --timeout 60
list_output=$(devenv processes list)
echo "$list_output"
grep -q '^alpha[[:space:]]' <<<"$list_output"

test "$(manager_pid)" = "$MANAGER_PID"
kill -0 "$MANAGER_PID"
http_is_ready "$PORT"

devenv processes down
wait_for_http_gone "$PORT" 30

# A foreground launcher must propagate the manager's exit status.
cat > devenv.local.nix <<'NIX'
{ pkgs, ... }:
{
  process.managers.process-compose.package = pkgs.writeShellScriptBin "process-compose" "exit 23";
}
NIX
status=0
devenv up || status=$?
test "$status" -eq 23

# A synchronous manager can also fail. An earlier job from the before
# hook must not supply the launcher's exit status.
cat > devenv.local.nix <<'NIX'
{ lib, ... }:
{
  process.manager.before = "(exit 17) &";
  process.manager.command = lib.mkForce "(exit 29)";
}
NIX
status=0
devenv up || status=$?
test "$status" -eq 29

echo "All process-compose compatibility tests passed!"
