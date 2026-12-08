#!/usr/bin/env bash
set -euo pipefail

export ZDOTDIR="$PWD/zdot"
mkdir -p "$ZDOTDIR"
devenv hook zsh > "$ZDOTDIR/devenv-hook.zsh"

cat > "$ZDOTDIR/.zshrc" <<'EOF'
PROMPT='outer-prompt> '

# Simulate a prompt that redirects I/O during startup and restores it in precmd.
exec {input_fd}<&0 {output_fd}>&1 {error_fd}>&2 </dev/null >startup.log 2>&1
restore_stdio() {
  exec 0<&$input_fd 1>&$output_fd 2>&$error_fd
  precmd_functions=(${precmd_functions:#restore_stdio})
}
precmd_functions=(restore_stdio)

devenv() {
  case "$1" in
    hook-should-activate) print -r -- "$PWD" ;;
    shell)
      if [[ -t 0 && -t 1 && -t 2 ]]; then
        print -r -- 'devenv received terminal I/O'
      else
        print -r -- 'devenv inherited redirected I/O'
      fi
      ;;
  esac
}

source "$ZDOTDIR/devenv-hook.zsh"
EOF

# Skip system zsh startup files so completion setup on the runner cannot prompt.
devenv-run-tests pty startup.typescript 'env -u DEVENV_ROOT zsh -d -i' >/dev/null <<'EOF'
expect:outer-prompt>
send:exit\n
EOF

if ! grep -aFq 'devenv received terminal I/O' startup.typescript; then
  cat startup.typescript startup.log >&2
  exit 1
fi
