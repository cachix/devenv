#!/usr/bin/env bash
set -ex

wait_for_processes

redis-cli -s "$DRAGONFLY_UNIX_SOCKET" ping | grep -x PONG
redis-cli -s "$DRAGONFLY_UNIX_SOCKET" set devenv dragonfly
redis-cli -s "$DRAGONFLY_UNIX_SOCKET" get devenv | grep -x dragonfly
