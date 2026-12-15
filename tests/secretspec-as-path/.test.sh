#!/usr/bin/env bash
set -euo pipefail

. "$DEVENV_TEST_LIB"

manager_started=0
cleanup() {
  if (( manager_started )); then
    devenv processes down || devenv shell -- process-compose down || true
  fi
}
trap cleanup EXIT

load_key_path() {
  devenv "$@" print-dev-env > env.sh
  sed -n "s/^TLS_KEY_PATH='\(.*\)'$/\1/p" env.sh
}

path=$(load_key_path)
case "$(uname -s):$path" in
  Linux:/proc/*/fd/*|Darwin:*/file-lease/lease-*/memory/secret-*) ;;
  *) echo "not a process-owned memory file: $path" >&2; exit 1 ;;
esac
test "$(cat "$path")" = "test-key"

# Every resolution is independent, including reloads of the same profile.
printf 'TLS_KEY=production-key\n' > .env
production_path=$(load_key_path --secretspec-profile production)
test "$path" != "$production_path"
test "$(cat "$path")" = "test-key"
test "$(cat "$production_path")" = "production-key"
if [[ $(uname -s) == Darwin ]]; then
  test "$(dirname "$path")" = "$(dirname "$production_path")"
fi

printf 'TLS_KEY=other-store-key\n' > .env.other
other_path=$(load_key_path --secretspec-provider dotenv:.env.other)
test "$path" != "$other_path"
test "$(cat "$path")" = "test-key"
test "$(cat "$other_path")" = "other-store-key"

# exec must preserve the anonymous-file lease until the command exits.
devenv shell -- bash -c 'test "$(cat "$TLS_KEY_PATH")" = "production-key"; printf "%s\n" "$TLS_KEY_PATH" > exec-key-path'
wait_for_path_gone "$(cat exec-key-path)"

# A detached manager must take over the launching CLI's lease.
start_detached_manager() {
  # Plain up must return even when only the manager arguments request detachment.
  manager_started=1
  timeout 300 devenv "$@"
  wait_until 10 test -s daemon-key-path
}

check_and_stop_detached_manager() {
  local key_path reader_pid
  key_path=$(cat daemon-key-path)
  reader_pid=$(cat daemon-reader-pid)
  kill -0 "$reader_pid"
  test "$(cat "$key_path")" = "production-key"
  devenv processes down
  manager_started=0
  wait_for_pid_gone "$reader_pid"
  wait_for_path_gone "$key_path"
  rm daemon-key-path daemon-reader-pid
}

start_detached_manager up -d
check_and_stop_detached_manager

cat > devenv.local.nix <<'NIX'
{
  process.manager.implementation = "process-compose";
}
NIX
start_detached_manager up -d
check_and_stop_detached_manager
start_detached_manager processes start secret-reader
check_and_stop_detached_manager

# The launcher can die while process-compose and its services are still alive.
start_detached_manager up -d
launcher_pid=$(cat .devenv/processes.pid)
kill -KILL "$launcher_pid"
wait_for_pid_gone "$launcher_pid"
key_path=$(cat daemon-key-path)
for _ in {1..10}; do
  test "$(cat "$key_path")" = "production-key"
  sleep 0.1
done
check_and_stop_detached_manager

# Keep process-compose in the managed scope when it is configured to detach.
cat > devenv.local.nix <<'NIX'
{
  process.manager.implementation = "process-compose";
  process.manager.args.detached = true;
}
NIX
start_detached_manager up -d
check_and_stop_detached_manager

# When the Nix arguments alone request detachment, devenv must still
# own the start. Otherwise the server escapes and loses the file.
start_detached_manager up secret-reader
check_and_stop_detached_manager

cat > devenv.local.nix <<'NIX'
{
  process.manager.implementation = "overmind";
  process.manager.args.daemonize = true;
}
NIX
# Overmind reads this file itself, after the launcher has prepared its env.
printf 'OVERMIND_DAEMONIZE=true\n' > .overmind.env
start_detached_manager up
check_and_stop_detached_manager
rm .overmind.env

# The test shell still consumes the lease after the last service exits.
cat > devenv.local.nix <<'NIX'
{ lib, ... }:
{
  process.manager.implementation = "process-compose";
  process.managers.process-compose.tui.enable = false;
  processes.secret-reader.exec = lib.mkForce ''
    until test -s test-key-path; do sleep 0.1; done
  '';
  # Override the default enterTest hook to avoid running .test.sh recursively.
  enterTest = lib.mkForce ''
    . "$DEVENV_TEST_LIB"
    launcher_pid=$(cat .devenv/processes.pid)
    test "$(cat "$TLS_KEY_PATH")" = "production-key"
    printf '%s\n' "$TLS_KEY_PATH" > test-key-path
    wait_for_pid_gone "$launcher_pid"
    # Allow the scope watcher to observe the empty scope.
    sleep 2
    test "$(cat "$TLS_KEY_PATH")" = "production-key"
  '';
}
NIX
devenv test
wait_for_path_gone "$(cat test-key-path)"
rm devenv.local.nix

# A daemon must abort before scheduling tasks if the launcher closes its pipe.
cat > aborted-daemon.json <<'JSON'
{"tasks":[],"roots":[],"run_mode":"all"}
JSON
if devenv daemon-processes aborted-daemon.json < /dev/null > aborted-daemon.log 2>&1; then
  echo "daemon started without launcher authorization" >&2
  exit 1
fi
grep -Fq 'Launcher exited before authorizing daemon startup' aborted-daemon.log
test ! -e aborted-daemon.json

# Exercise the real direnv export path using the ordinary .envrc integration.
test_tools=$(devenv build outputs.test-tools | jq -er '."outputs.test-tools"')
export PATH="$test_tools/bin:$PATH"
# Zsh's system startup files may replace PATH even with user startup disabled.
# Pin the binaries under test before starting any consuming shell.
export DEVENV_BIN="$(command -v devenv)"
export TEST_DIRENV_BIN="$(command -v direnv)"
cat > .envrc <<'ENVRC'
eval "$("$DEVENV_BIN" direnvrc)"
use devenv
ENVRC
direnv allow

# Both exporters must tie their leases to the actual consumer, even when it
# exits without running shell traps. The keeper must not retain stdout pipes.
"$test_tools/bin/python3" - <<'PY'
import os
import subprocess
import time


def wait_for_revocation(path):
    deadline = time.monotonic() + 5
    while os.path.exists(path) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert not os.path.exists(path), f"secret outlived its owner: {path}"


scripts = [
    r"""
set -euo pipefail
load_env() { devenv "$1"; }
env_output=$(load_env "$1")
printf '%s\n' "$env_output" > child-env.sh
sed -n "s/^TLS_KEY_PATH='\(.*\)'$/\1/p" child-env.sh
printf '%s\n' "$$"
read -r _
""",
    r"""
set -euo pipefail
# Keep the command substitution alive after direnv exits, exercising a Bash
# fork between direnv and the shell whose prompt consumes the environment.
load_env() { "$TEST_DIRENV_BIN" export bash; :; }
eval "$(load_env)"
printf '%s\n' "$TLS_KEY_PATH" "$$"
read -r _
""",
]

for shell, option, script, command in [
        ("bash", "--norc", scripts[0], "print-dev-env"),
        ("bash", "--norc", scripts[0], "direnv-export"),
        ("bash", "--norc", r'''
set -euo pipefail
eval "$(timeout 30s devenv print-dev-env)"
printf '%s\n' "$TLS_KEY_PATH" "$$"
read -r _
''', "timeout"),
        ("bash", "--norc", scripts[1], "direnv"),
        ("zsh", "-f", r'''
set -eu
eval "$("$TEST_DIRENV_BIN" export zsh)"
printf '%s\n' "$TLS_KEY_PATH" "$$"
read -r _
''', "direnv"),
        ("fish", "--no-config", r'''
"$TEST_DIRENV_BIN" export fish | source
printf '%s\n' "$TLS_KEY_PATH" "$fish_pid"
read -l answer
''', "direnv"),
        ("bash", "--norc", r'''
set -euo pipefail
"$TEST_DIRENV_BIN" exec . bash -c '
  printf "%s\n" "$TLS_KEY_PATH" "$$"
  read -r _
'
read -r _
''', "direnv-exec")]:
    # A new exec'd shell must own the lease, even with a live outer shell.
    outer = r' "$3" "$4" -c "$1" lease-owner "$2"; read -r _ '
    owner = subprocess.Popen(["bash", "-c", outer, "outer-shell", script, command, shell, option],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                             start_new_session=True)
    try:
        path = owner.stdout.readline().strip()
        shell_pid = int(owner.stdout.readline().strip())
        assert path.startswith("/proc/") or "/memory/secret-" in path, path
        with open(path) as secret:
            assert secret.read() == "production-key"
        os.kill(shell_pid, 9)
        wait_for_revocation(path)
        assert owner.poll() is None, "outer shell should still be alive"
    finally:
        os.killpg(owner.pid, 9)
        owner.wait()
PY
echo "✓ memory-backed SecretSpec files follow their consuming processes"
