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

test "$status" -eq 130
grep -q 'pg_ctl .* stop' "$MOCK_LOG"
test ! -f "$PGDATA/postmaster.pid"
test ! -f "$PGDATA/.devenv_initialized"

# Restarting must preserve the partial cluster without replaying SQL or
# claiming readiness. Avoid sleeping on a second invocation of mock psql.
export MOCK_PSQL_SLEEP=0
cp "$MOCK_LOG" "$work/before-retry"
touch "$PGDATA/user-data"
if "$setup" >"$work/retry.log" 2>&1; then
  echo "Incomplete database was accepted on restart"
  exit 1
fi
grep -F "initialization did not finish in $PGDATA" "$work/retry.log"
cmp "$work/before-retry" "$MOCK_LOG"
test -f "$PGDATA/user-data"
test ! -f "$PGDATA/.devenv_initialized"

# Moving the partial cluster aside allows a clean setup and a normal restart.
mv "$PGDATA" "$work/partial"
"$setup"
test -f "$PGDATA/.devenv_initialized"
test ! -f "$PGDATA/postmaster.pid"
cp "$MOCK_LOG" "$work/after-setup"
"$setup"
cmp "$work/after-setup" "$MOCK_LOG"

# Older installations may already have a cluster without any marker.
export PGDATA=$work/legacy
mkdir "$PGDATA"
touch "$PGDATA/PG_VERSION"
"$setup"
test -f "$PGDATA/.devenv_initialized"
cmp "$work/after-setup" "$MOCK_LOG"
