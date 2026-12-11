#!/usr/bin/env bash
# SIGINT during the initial-database setup must stop the temporary postmaster.
# process-compose sends that signal when the readiness probe gives up.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
postgres_nix=$root/src/modules/services/postgres.nix
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [[ -n ${NIXPKGS:-} && -e ${NIXPKGS}/default.nix ]]; then
  nixpkgs=$NIXPKGS
elif [[ -e ${HOME}/.nix-defexpr/channels/nixpkgs/default.nix ]]; then
  nixpkgs=${HOME}/.nix-defexpr/channels/nixpkgs
else
  nixpkgs=$(nix eval --raw \
    --extra-experimental-features 'nix-command flakes' \
    --impure \
    --expr "(builtins.getFlake \"$root\").inputs.nixpkgs.outPath")
fi
export NIX_PATH="nixpkgs=$nixpkgs"

out=$(nix-build "$here/eval.nix" \
  --arg postgresNix "$postgres_nix" \
  --no-out-link)

start_bin=$(cat "$out")
setup=$(grep -o '/nix/store/[^ "]*/bin/setup-postgres' "$start_bin" | head -1)
if [[ ! -x ${setup:-} ]]; then
  echo "setup-postgres not found in $start_bin"
  exit 2
fi

export MOCK_LOG=$work/mock.log
export MOCK_PSQL_SLEEP=60
export PGDATA=$work/pgdata
export PGHOST=$work/sock
mkdir -p "$PGHOST"

set -m
"$setup" >"$work/setup.out" 2>"$work/setup.err" &
pid=$!

deadline=$((SECONDS + 20))
ready=0
while [[ $SECONDS -lt $deadline ]]; do
  if grep -q 'pg_ctl .* start' "$MOCK_LOG" 2>/dev/null && grep -q 'psql ' "$MOCK_LOG" 2>/dev/null; then
    ready=1
    break
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

if [[ $ready -ne 1 ]]; then
  echo "setup never reached the temporary server"
  echo "--- mock ---"
  cat "$MOCK_LOG" 2>/dev/null || true
  echo "--- stderr ---"
  cat "$work/setup.err" || true
  exit 2
fi

# shutdown.signal = 2 (SIGINT), the same signal process-compose uses.
kill -INT -- "-$pid" || true
set +m
status=0
wait "$pid" || status=$?

echo "SETUP_STATUS=$status"
cat "$MOCK_LOG"

fail=0
if grep -q 'pg_ctl .* stop' "$MOCK_LOG"; then
  echo "STOP=yes"
else
  echo "STOP=no"
  fail=1
fi
if [[ -f $PGDATA/postmaster.pid ]]; then
  echo "PIDFILE=left"
  fail=1
else
  echo "PIDFILE=gone"
fi
if [[ -f $PGDATA/.devenv_initialized ]]; then
  echo "MARKER=present"
  fail=1
else
  echo "MARKER=absent"
fi
exit "$fail"
