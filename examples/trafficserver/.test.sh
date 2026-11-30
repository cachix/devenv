#!/usr/bin/env bash
set -euxo pipefail

# This might help if Traffic Server crashes early
onExit() {
  local status=$? logdir f
  if (( status == 0 )); then
    return
  fi

  logdir="$(traffic_layout info --json | jq -r .LOGDIR)" || return "$status"
  for f in "$logdir"/*; do
    if [[ -f "$f" ]]; then
      cat "$f" || true
    fi
  done
  return "$status"
}

trap onExit EXIT

wait_for_port "$TRAFFICSERVER_PORT"
curl -vf --max-time 60 "http://127.0.0.1:$TRAFFICSERVER_PORT/nocache/32"
