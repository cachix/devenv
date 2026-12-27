#!/usr/bin/env bash
set -euo pipefail

# The inner test always succeeds once the expected state is observable.
if [ -f outcome ]; then
  phase=$(cat outcome)
  if [ "$phase" = no-probe ]; then phase=ready; fi
  touch release-worker
  for _ in {1..100}; do
    # Finish as soon as the unprobed replacement starts. A retry that
    # immediately fails again must not turn a crash loop into a passing test.
    if [[ "$phase" = crash-loop ]]; then
      if [ -f retried ]; then
        touch script-passed
        exit 0
      fi
      sleep 0.05
      continue
    fi
    # Don't mistake the first worker's ready state for a successful restart.
    if [[ "$phase" != ready || -f retried ]] &&
      devenv processes list | grep -Eq "^worker[[:space:]]+$phase"; then
      touch script-passed
      exit 0
    fi
    sleep 0.1
  done
  devenv processes list >&2
  exit 1
fi

for phase in exited gave_up starting ready no-probe crash-loop; do
  rm -f release-worker script-passed retried worker-ready worker-started
  echo "$phase" > outcome
  status=0
  devenv test --no-tui > test.log 2>&1 || status=$?
  cat test.log
  test -f script-passed
  case "$phase" in
    exited|ready|no-probe) test "$status" = 0 ;;
    gave_up|starting|crash-loop)
      test "$status" != 0
      grep -q 'A process failed during devenv test' test.log
      ;;
  esac
done
