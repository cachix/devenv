use super::{InteractiveArgs, RcfileContext, ShellDialect};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Bash shell dialect implementation.
pub struct BashDialect;

impl BashDialect {
    /// Point `HISTFILE` at the project's history file.
    ///
    /// Must run after the user's `~/.bashrc`, which commonly sets `HISTFILE`
    /// itself. Bash reads and writes the file named by `HISTFILE` once
    /// initialization finishes, so setting it here is enough.
    pub fn project_history(&self, init_dir: &Path) -> String {
        let path = super::project_history_file(init_dir, self.name());
        format!(
            "\n# Keep this project's command history in its own file.\nHISTFILE={}\n",
            shell_escape::escape(Cow::Owned(path.to_string_lossy().into_owned()))
        )
    }
}

impl ShellDialect for BashDialect {
    fn name(&self) -> &str {
        "bash"
    }

    fn interactive_args(&self) -> InteractiveArgs {
        // bash --noprofile --rcfile <path> -i
        //
        // - `--noprofile`: Skip login shell files (/etc/profile, ~/.bash_profile) to avoid PATH overrides
        // - `--rcfile <path>`: Source our custom init script
        // - `-i`: Force interactive mode (must come AFTER --rcfile due to bash argument parsing)
        InteractiveArgs {
            prefix: vec!["--noprofile".into(), "--rcfile".into()],
            suffix: vec!["-i".into()],
        }
    }

    fn rcfile_content(&self, ctx: &RcfileContext) -> String {
        format!(
            r#"# Disable history during init so devenv internal commands don't pollute history.
# Re-enabled at the end of this rcfile after initialization is complete.
set +o history

# Environment diff helpers (always defined for tracking)
{env_diff_helpers}

# Set SHELL to the target shell.
# Resolve to absolute path via PATH in case the devenv env provides the shell.
export SHELL="$(command -v bash)"

# Capture environment BEFORE sourcing devenv (for diff tracking)
_devenv_before_file=$(mktemp)
__devenv_capture_env > "$_devenv_before_file"

# Source the devenv environment
source "{env_script_path}"

# Compute and store the initial diff in _DEVENV_DIFF env var
__devenv_compute_diff "$_devenv_before_file"
rm -f "$_devenv_before_file"
unset _devenv_before_file

# Remember whether this shell was spawned by the devenv hook, then unset the
# exported marker immediately so it cannot leak into further descendants.
# The cd-out handler itself is installed after user and terminal prompt setup
# below, so their PROMPT_COMMAND configuration cannot overwrite it.
if [[ -n "${{_DEVENV_HOOK_DIR:-}}" ]]; then
    unset _DEVENV_HOOK_DIR
    __devenv_enable_exit_on_cd_out=1
fi

# Save PATH before ~/.bashrc potentially modifies it
_DEVENV_PATH="$PATH"

# Source user's bashrc for their customizations (aliases, prompt, etc.)
if [ -e "$HOME/.bashrc" ]; then
    source "$HOME/.bashrc"
fi

# Restore devenv PATH after ~/.bashrc may have modified it
export PATH="$_DEVENV_PATH"
# Note: _DEVENV_PATH is kept set for the reload hook to restore PATH after direnv

# Source terminal shell integration that was bypassed by --noprofile --rcfile.
# Ghostty injects via --posix + ENV which our launch flags override, so
# re-source its integration here. GHOSTTY_BASH_INJECT is already unset,
# so the script only defines hooks and PROMPT_COMMAND without re-sourcing
# profile/bashrc.
if [[ -n "${{GHOSTTY_RESOURCES_DIR:-}}" && -r "${{GHOSTTY_RESOURCES_DIR}}/shell-integration/bash/ghostty.bash" ]]; then
    source "${{GHOSTTY_RESOURCES_DIR}}/shell-integration/bash/ghostty.bash"
fi

# A hook-spawned shell must exit when the user leaves the project so its
# parent shell can follow. Install this after ~/.bashrc and terminal prompt
# integration so their PROMPT_COMMAND setup cannot discard the handler.
if [[ -n "${{__devenv_enable_exit_on_cd_out:-}}" ]]; then
    __devenv_exit_on_cd_out() {{
        case "$PWD" in
            "$DEVENV_ROOT"|"$DEVENV_ROOT"/*) ;;
            *)
                printf '%s' "$PWD" > "$DEVENV_ROOT/.devenv/exit-dir"
                exit
                ;;
        esac
    }}
    PROMPT_COMMAND="__devenv_exit_on_cd_out${{PROMPT_COMMAND:+;$PROMPT_COMMAND}}"
    unset __devenv_enable_exit_on_cd_out
fi

# Hot-reload hook (PROMPT_COMMAND integration)
{reload_hook}

# Set devenv prompt prefix after the user's prompt configuration.
{prompt_prefix}
{project_history}
# Re-enable history after init
set -o history
"#,
            env_diff_helpers = ctx.env_diff_helpers,
            env_script_path = ctx.env_script_path.to_string_lossy(),
            reload_hook = ctx.reload_hook,
            prompt_prefix = if ctx.prompt_prefix {
                self.prompt_prefix()
            } else {
                ""
            },
            project_history = if ctx.project_history {
                self.project_history(ctx.init_dir)
            } else {
                String::new()
            },
        )
    }

    fn env_diff_helpers(&self) -> &str {
        r#"
# Environment diff helpers (inspired by direnv)
# Diff is stored in _DEVENV_DIFF env var (not a file) so each shell has its own state
# Uses gzip+base64 encoding for compact storage

# Variables to ignore in diff (shell internals that change dynamically)
__devenv_ignored_var() {
    case "$1" in
        _*|PWD|OLDPWD|SHLVL|SHELL|SHELLOPTS|BASHOPTS|BASH_*|HISTCMD|HISTFILE)
            return 0 ;;
        PS1|PS2|PS3|PS4|PROMPT|PROMPT_COMMAND|PROMPT_DIRTRIM)
            return 0 ;;
        COMP_*|READLINE_*|MAILCHECK|COLUMNS|LINES|RANDOM|SECONDS|LINENO|EPOCHSECONDS|EPOCHREALTIME|SRANDOM)
            return 0 ;;
        STARSHIP_*|__fish*|DIRENV_*|nix_saved_*)
            return 0 ;;
        *)
            return 1 ;;
    esac
}

__devenv_capture_env() {
    # Capture exported variables using declare -p for proper escaping
    declare -p -x 2>/dev/null | LC_ALL=C sort
}

__devenv_serialize_diff() {
    # Serialize diff (stdin) to base64-encoded gzip
    gzip -c | base64 -w0
}

__devenv_deserialize_diff() {
    # Deserialize diff from base64-encoded gzip to stdout
    echo "$1" | base64 -d | gzip -d 2>/dev/null
}

__devenv_compute_diff() {
    # Compare before ($1) and current env, return diff via _DEVENV_DIFF env var
    local before_file="$1"

    # Create temp files
    local after_file diff_content
    after_file=$(mktemp)
    diff_content=$(mktemp)
    __devenv_capture_env > "$after_file"

    # Build associative arrays for before/after
    local -A before_vars after_vars
    while IFS= read -r line; do
        [[ "$line" != declare\ -x\ * ]] && continue
        local vardef="${line#declare -x }"
        local var="${vardef%%=*}"
        [[ -z "$var" ]] && continue
        __devenv_ignored_var "$var" && continue
        before_vars["$var"]="$line"
    done < "$before_file"

    while IFS= read -r line; do
        [[ "$line" != declare\ -x\ * ]] && continue
        local vardef="${line#declare -x }"
        local var="${vardef%%=*}"
        [[ -z "$var" ]] && continue
        __devenv_ignored_var "$var" && continue
        after_vars["$var"]="$line"
    done < "$after_file"

    # Find PREV entries (vars that were modified or removed)
    for var in "${!before_vars[@]}"; do
        if [[ "${after_vars[$var]}" != "${before_vars[$var]}" ]]; then
            echo "P:${before_vars[$var]}" >> "$diff_content"
        fi
    done

    # Find NEXT entries (vars that were added or modified)
    for var in "${!after_vars[@]}"; do
        if [[ -z "${before_vars[$var]+x}" ]]; then
            echo "N:$var" >> "$diff_content"
        elif [[ "${after_vars[$var]}" != "${before_vars[$var]}" ]]; then
            echo "N:$var" >> "$diff_content"
        fi
    done

    # Serialize and store in env var
    _DEVENV_DIFF=$(__devenv_serialize_diff < "$diff_content")
    export _DEVENV_DIFF

    rm -f "$after_file" "$diff_content"
}

__devenv_apply_reverse_diff() {
    # Reverse the diff: restore PREV values, unset NEXT-only vars
    [[ -z "$_DEVENV_DIFF" ]] && return

    local -A prev_vars
    local diff_content
    diff_content=$(__devenv_deserialize_diff "$_DEVENV_DIFF")

    # First pass: collect and restore PREV declarations
    while IFS= read -r line; do
        if [[ "$line" == P:declare\ * ]]; then
            local decl="${line#P:}"
            local var="${decl#declare -x }"
            var="${var%%=*}"
            prev_vars["$var"]=1
            # Use export instead of evaluating the declare statement directly,
            # because declare -x inside a function creates a local variable
            # in bash 5.0+.
            eval "export ${decl#declare -x }" 2>/dev/null
        fi
    done <<< "$diff_content"

    # Second pass: unset NEXT vars that were not in PREV (added vars)
    while IFS= read -r line; do
        if [[ "$line" == N:* ]]; then
            local var="${line#N:}"
            if [[ -z "${prev_vars[$var]+x}" ]]; then
                unset "$var"
            fi
        fi
    done <<< "$diff_content"
}
"#
    }

    fn reload_hook(
        &self,
        reload_file: &Path,
        keybindings: &crate::keybindings::ShellKeybindings,
    ) -> String {
        let reload_keybindings = keybindings
            .reload_bindings(self.name())
            .iter()
            .map(|binding| {
                format!(
                    "bind -x '\"{}\":__devenv_reload_apply'\n",
                    binding.escaped_bytes()
                )
            })
            .collect::<String>();
        format!(
            r#"
__devenv_reload_apply() {{
    # Source new environment if a reload is pending
    if [ -f "{0}" ]; then
        # Reverse previous diff to restore base environment
        __devenv_apply_reverse_diff

        # Capture env before sourcing new devenv
        local before_file
        before_file=$(mktemp)
        __devenv_capture_env > "$before_file"

        # Source new devenv environment
        source "{0}"
        rm -f "{0}"

        # Compute and store new diff (in _DEVENV_DIFF env var)
        __devenv_compute_diff "$before_file"
        rm -f "$before_file"

        # Update saved PATH for the restore hook
        _DEVENV_PATH="$PATH"
    fi
}}

__devenv_restore_path() {{
    # Restore devenv PATH (in case direnv or other tools modified it)
    export PATH="$_DEVENV_PATH"
}}

__devenv_reload_hook() {{
    __devenv_reload_apply
    __devenv_restore_path
}}

# Append hook so it runs AFTER direnv's _direnv_hook (only if not already added)
if [[ "$PROMPT_COMMAND" != *"__devenv_reload_hook"* ]]; then
    PROMPT_COMMAND="${{PROMPT_COMMAND:+$PROMPT_COMMAND;}}__devenv_reload_hook"
fi
{reload_keybindings}
"#,
            reload_file.to_string_lossy(),
            reload_keybindings = reload_keybindings,
        )
    }

    fn user_rcfile(&self) -> Option<PathBuf> {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".bashrc"))
    }

    fn prompt_prefix(&self) -> &str {
        r#"PS1="(devenv) ${PS1:-}""#
    }

    fn format_task_exports(&self, exports: &BTreeMap<String, String>) -> String {
        let mut result = String::with_capacity(exports.len() * 50);
        for (key, value) in exports {
            result.push_str("export ");
            result.push_str(&shell_escape::escape(Cow::Borrowed(key)));
            result.push('=');
            result.push_str(&shell_escape::escape(Cow::Borrowed(value)));
            result.push('\n');
        }
        result
    }

    fn format_task_messages(&self, messages: &[String]) -> String {
        let mut result = String::with_capacity(messages.len() * 40);
        for msg in messages {
            result.push_str("printf '%s\\n' ");
            result.push_str(&shell_escape::escape(Cow::Borrowed(msg)));
            result.push('\n');
        }
        result
    }
}
