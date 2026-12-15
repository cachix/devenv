#!/usr/bin/env bash
set -ex

wait_for_processes

redis-cli -p "$DRAGONFLY_PORT" ping | grep -x PONG
test -z "${DRAGONFLY_UNIX_SOCKET:-}"
