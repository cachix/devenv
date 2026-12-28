#!/usr/bin/env bash
set -eu

# With `project_history: true`, commands typed in an interactive shell are
# saved to the project's history file when the shell exits.
devenv-run-tests pty shell.typescript "devenv shell" >/dev/null <<'EOF2'
ready:DEVENV_SHELL_READY
send:echo devenv-history-$((40 + 2))\n
expect:devenv-history-42
send:exit\n
EOF2

if ! grep -Fxq 'echo devenv-history-$((40 + 2))' .devenv/bash_history; then
  echo "command missing from .devenv/bash_history" >&2
  cat .devenv/bash_history >&2 || true
  exit 1
fi
