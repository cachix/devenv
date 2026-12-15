#!/usr/bin/env bash
set -euo pipefail

# The inner invocation runs as the test script. Return success only after
# the manager has recorded the worker's terminal phase.
if [ -f worker-exit ]; then
  touch release-worker
  phase=exited
  if [ "$(cat worker-exit)" != 0 ]; then
    phase=gave_up
  fi
  for _ in {1..50}; do
    if devenv processes list | grep -Eq "^worker[[:space:]]+$phase"; then
      touch script-passed
      exit 0
    fi
    sleep 0.1
  done
  devenv processes list >&2
  exit 1
fi

for code in 0 23; do
  rm -f release-worker script-passed
  echo "$code" > worker-exit
  status=0
  devenv test --no-tui > test.log 2>&1 || status=$?
  cat test.log
  test -f script-passed
  if [ "$code" = 0 ]; then
    test "$status" = 0
  else
    test "$status" != 0
    grep -q 'A process failed during devenv test' test.log
  fi
done
