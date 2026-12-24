#!/usr/bin/env bash
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }

# `devenv-run-tests pty` can put another devenv first in PATH, without the local modules.
devenv=$(command -v devenv)

# With and without hot reload, since they build the shell separately.
for flags in "" "--no-reload"; do
  for shell in bash zsh fish; do
    name=${shell^^}
    devenv-run-tests pty "$shell.typescript" "$devenv $flags --shell $shell shell" >/dev/null <<EOF
ready:INTERACTIVE_$name
expect:STARSHIP_IN_$name
send:exit\n
EOF
  done
done

# Commands are not interactive.
output=$(devenv shell -- echo command-output)
[[ "$output" == *command-output* ]] || fail "command did not run: $output"
[[ "$output" != *INTERACTIVE_* ]] || fail "interactiveShell ran for a command: $output"
