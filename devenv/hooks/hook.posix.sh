# devenv hook shared function for bash/zsh.

# The project dir we last auto-activated. Lets you `exit` a devenv shell back to
# the parent shell without it immediately re-spawning; cleared once you cd
# elsewhere. `devenv hook-should-activate` is cheap (static binary), so apart
# from this guard the hook just runs it every prompt — no result caching, so
# `devenv allow`/`revoke` take effect on the next prompt without a re-`cd`.
_DEVENV_HOOK_ACTIVATED=""
# Last directory reported as untrusted, so the "not allowed" hint is shown once
# per entry rather than on every prompt.
_DEVENV_HOOK_UNTRUSTED=""

# `_DEVENV_HOOK_DIR` marks the one shell process the hook itself spawned.
# Capture it into a non-exported variable, then unset the exported copy so
# it cannot leak into further descendants (a new tmux/zellij pane, a
# manually started nested shell, ...) started from this shell later on —
# those would otherwise inherit it, wrongly conclude they too are
# hook-spawned, and `exit` on cd-out with nothing around to catch them.
if [[ -n "${_DEVENV_HOOK_DIR:-}" ]]; then
    _devenv_hook_dir="$_DEVENV_HOOK_DIR"
    unset _DEVENV_HOOK_DIR
fi

_devenv_hook() {
    local previous_exit_status=$?

    # `DEVENV_ROOT` set means a devenv shell is already active — hook does
    # nothing. Hook-spawned shells (marked by `_devenv_hook_dir`) additionally
    # `exit` when cd-ing outside the project so the parent shell can follow.
    if [[ -n "${DEVENV_ROOT:-}" ]]; then
        if [[ -n "${_devenv_hook_dir:-}" ]]; then
            case "$PWD" in
                "${DEVENV_ROOT}"|"${DEVENV_ROOT}"/*) ;;
                *)
                    printf '%s' "$PWD" > "${DEVENV_ROOT}/.devenv/exit-dir"
                    exit $previous_exit_status
                    ;;
            esac
        fi
        return $previous_exit_status
    fi

    # Following the user out of a devenv shell can land them in another
    # project. Check again whenever the directory changed, so that project
    # activates now rather than on the next prompt (#3129). A loop rather than
    # recursion, so hopping between projects doesn't grow the call stack.
    local checked_dir=""
    while [[ "$PWD" != "$checked_dir" ]]; do
        checked_dir="$PWD"
        _devenv_hook_check
    done
    return $previous_exit_status
}

# One activation check for $PWD; `_devenv_hook` repeats it after following the
# user out of a devenv shell.
_devenv_hook_check() {
    # Just exited the devenv shell for this dir — don't re-spawn until you leave.
    if [[ "$_DEVENV_HOOK_ACTIVATED" == "$PWD" ]]; then
        return
    fi
    _DEVENV_HOOK_ACTIVATED=""

    # Suppress stderr when re-checking the same untrusted PWD (hint already shown).
    local project_dir exit_code
    if [[ "$_DEVENV_HOOK_UNTRUSTED" == "$PWD" ]]; then
        project_dir=$(devenv hook-should-activate 2>/dev/null)
    else
        project_dir=$(devenv hook-should-activate)
    fi
    exit_code=$?

    if [[ $exit_code -eq 0 && -n "$project_dir" ]]; then
        _DEVENV_HOOK_UNTRUSTED=""
        # Mark activated before launching so exiting the shell (or a SIGINT/
        # failure inside it) doesn't re-launch on the next prompt redraw.
        _DEVENV_HOOK_ACTIVATED="$PWD"
        # Prompt setup can temporarily redirect zsh's standard streams. Use
        # its terminal device for the child shell while that redirect is active.
        if [[ @DEVENV_SHELL_HINT@ == zsh && -o interactive && -c "${TTY:-}" && ( ! -t 0 || ! -t 1 ) ]]; then
            _devenv_hook_start_shell "$project_dir" <"$TTY" >"$TTY" 2>&1
        else
            _devenv_hook_start_shell "$project_dir"
        fi
        local exit_dir_file="$project_dir/.devenv/exit-dir"
        if [[ -f "$exit_dir_file" ]]; then
            local target_dir
            target_dir=$(cat "$exit_dir_file")
            rm -f "$exit_dir_file"
            if [[ -d "$target_dir" ]]; then
                cd "$target_dir"
                # We followed the user out, so the "don't re-spawn" guard above
                # no longer applies: it only exists for exiting the shell and
                # staying put. Leaving it set to the project dir would silently
                # skip activation the next time the user cd's back in.
                _DEVENV_HOOK_ACTIVATED=""
            fi
        fi
    elif [[ $exit_code -eq 0 ]]; then
        # No project here.
        _DEVENV_HOOK_UNTRUSTED=""
    else
        # Untrusted project; hint already printed to stderr, suppress on retry.
        _DEVENV_HOOK_UNTRUSTED="$PWD"
    fi
}

_devenv_hook_start_shell() {
    _DEVENV_HOOK_DIR="$1" _DEVENV_CALLER=hook _DEVENV_SHELL_HINT=@DEVENV_SHELL_HINT@ devenv shell@DEVENV_SHELL_ARGS@
}
