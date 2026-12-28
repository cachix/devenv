use super::{InteractiveArgs, RcfileContext, ShellDialect};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Nushell dialect implementation.
///
/// Architecture: We always launch bash first to source the devenv environment
/// (which produces bash syntax). The bash rcfile computes the env diff, saves
/// `_DEVENV_PATH`, then execs into nushell with `--config` and `--env-config`
/// pointing to our custom init files. Nushell inherits environment variables
/// from the parent bash process, so the devenv environment carries over.
///
/// For hot-reload, nushell calls a bash helper script (written by
/// `write_init_files`) to compute env diffs, then parses `export -p` output
/// to apply changes back into the nushell environment.
pub struct NushellDialect;

impl NushellDialect {
    /// Return the nushell config directory.
    fn nu_config_dir() -> Option<PathBuf> {
        super::xdg_config_home().map(|p| p.join("nushell"))
    }

    /// Return the path to the user's nushell config.nu, if it exists.
    fn user_config_nu() -> Option<PathBuf> {
        Self::nu_config_dir()
            .map(|d| d.join("config.nu"))
            .filter(|p| p.exists())
    }

    /// Return the path to the user's nushell env.nu, if it exists.
    fn user_env_nu() -> Option<PathBuf> {
        Self::nu_config_dir()
            .map(|d| d.join("env.nu"))
            .filter(|p| p.exists())
    }
}

impl ShellDialect for NushellDialect {
    fn name(&self) -> &str {
        "nu"
    }

    fn interactive_args(&self) -> InteractiveArgs {
        // We always launch bash first, then exec into nushell from the rcfile.
        super::BashDialect.interactive_args()
    }

    fn rcfile_content(&self, ctx: &RcfileContext) -> String {
        let target_shell = ctx.target_shell_path.unwrap_or("nu");
        let nu_dir = ctx.init_dir.join("nu");
        let nu_config = nu_dir.join("config.nu");
        let nu_env = nu_dir.join("env.nu");

        format!(
            r#"# Disable history during init so devenv internal commands do not pollute history.
set +o history

# Environment diff helpers (always defined for tracking)
{env_diff_helpers}

# Capture environment BEFORE sourcing devenv (for diff tracking)
_devenv_before_file=$(mktemp)
__devenv_capture_env > "$_devenv_before_file"

# Source the devenv environment
source "{env_script_path}"

# Compute and store the initial diff in _DEVENV_DIFF env var
__devenv_compute_diff "$_devenv_before_file"
rm -f "$_devenv_before_file"
unset _devenv_before_file

# Save PATH before nushell init potentially modifies it
export _DEVENV_PATH="$PATH"

# Re-enable history before exec
set -o history

# Exec into nushell with our custom config files.
# Nushell inherits env vars from the parent process, so the devenv
# environment carries over automatically.
if [ ! -x "{target_shell}" ] && ! command -v "{target_shell}" >/dev/null 2>&1; then
    echo "devenv: error: shell '{target_shell}' not found" >&2
    echo "devenv: add nushell to your devenv.nix packages or set SHELL to an absolute path" >&2
    exit 1
fi
exec "{target_shell}" --config "{nu_config}" --env-config "{nu_env}"
echo "devenv: error: failed to exec into {target_shell}" >&2
exit 1
"#,
            env_diff_helpers = ctx.env_diff_helpers,
            env_script_path = ctx.env_script_path.to_string_lossy(),
            target_shell = target_shell,
            nu_config = nu_config.to_string_lossy(),
            nu_env = nu_env.to_string_lossy(),
        )
    }

    fn env_diff_helpers(&self) -> &str {
        // Reuse the same bash helpers; they are sourced in bash before exec to nushell
        super::BashDialect.env_diff_helpers()
    }

    fn reload_hook(
        &self,
        reload_file: &Path,
        _keybindings: &crate::keybindings::ShellKeybindings,
    ) -> String {
        // For nushell, the reload hook is generated directly in write_init_files
        // because it needs to reference the bash helper script path (init_dir).
        // We return the reload_file path as a marker so write_init_files knows
        // reload is enabled and which file to watch.
        reload_file.to_string_lossy().to_string()
    }

    fn user_rcfile(&self) -> Option<PathBuf> {
        Self::nu_config_dir().map(|d| d.join("config.nu"))
    }

    fn prompt_prefix(&self) -> &str {
        // Nushell prompt is set via $env.PROMPT_COMMAND; the actual prefix
        // is applied in the generated config.nu via write_init_files.
        ""
    }

    fn format_task_exports(&self, exports: &BTreeMap<String, String>) -> String {
        let mut result = String::with_capacity(exports.len() * 50);
        for (key, value) in exports {
            // Nushell: $env.KEY = "value"
            // Escape backslashes and double quotes for nushell strings
            // Validate key is a valid identifier to prevent injection
            result.push_str("$env.");
            if key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                result.push_str(key);
            } else {
                // Nushell does not support arbitrary env var names in $env.X syntax;
                // skip keys that are not valid identifiers.
                continue;
            }
            result.push_str(" = \"");
            result.push_str(&value.replace('\\', "\\\\").replace('"', "\\\""));
            result.push_str("\"\n");
        }
        result
    }

    fn format_task_messages(&self, messages: &[String]) -> String {
        let mut result = String::with_capacity(messages.len() * 40);
        for msg in messages {
            result.push_str("print \"");
            result.push_str(&msg.replace('\\', "\\\\").replace('"', "\\\""));
            result.push_str("\"\n");
        }
        result
    }

    fn write_init_files(&self, ctx: &RcfileContext) -> std::io::Result<()> {
        let nu_dir = ctx.init_dir.join("nu");
        std::fs::create_dir_all(&nu_dir)?;

        // Build the source line for the user's env.nu if it exists.
        // Nushell requires source paths to be known at parse time, so we
        // embed the resolved path as a literal.
        let user_env_source = match Self::user_env_nu() {
            Some(path) => format!("source \"{}\"", path.to_string_lossy()),
            None => "# No user env.nu found".to_string(),
        };

        let env_nu_content = format!(
            r#"# devenv nushell env init
# Source user's env.nu for their environment customizations
{user_env_source}
"#,
            user_env_source = user_env_source,
        );

        // Build the source line for the user's config.nu if it exists.
        let user_config_source = match Self::user_config_nu() {
            Some(path) => format!("source \"{}\"", path.to_string_lossy()),
            None => "# No user config.nu found".to_string(),
        };

        // Generate reload hook code. ctx.reload_hook contains the reload file
        // path when reload is enabled, or an empty string when disabled.
        let reload_code = if ctx.reload_hook.is_empty() {
            String::new()
        } else {
            let reload_file = ctx.reload_hook;
            let helper_script = nu_dir.join("reload_helper.sh");

            // Write the bash helper script that handles the env diff.
            // This avoids quoting issues from embedding bash code in nushell strings.
            let bash_helper = format!(
                "#!/usr/bin/env bash\n{}",
                super::nushell_reload_subprocess_script(
                    super::BashDialect.env_diff_helpers(),
                    "$1",
                )
            );
            std::fs::write(&helper_script, &bash_helper)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&helper_script, std::fs::Permissions::from_mode(0o755))?;
            }

            let helper_path_str = helper_script.to_string_lossy();
            let reload_keybindings = ctx
                .shell_keybindings
                .reload_bindings(self.name())
                .iter()
                .map(|binding| {
                    let keycode = binding
                        .nushell_keycode()
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"");
                    format!(
                        r#"$env.config.keybindings = ($env.config.keybindings? | default [] | append {{
    name: devenv_reload
    modifier: "{modifier}"
    keycode: "{keycode}"
    mode: [emacs vi_normal vi_insert]
    event: {{ send: executehostcommand cmd: "__devenv_reload_apply" }}
}})
"#,
                        modifier = binding.nushell_modifier(),
                        keycode = keycode,
                    )
                })
                .collect::<String>();

            format!(
                r#"
# --- devenv hot-reload support ---

# Apply a reload: run the bash helper script to compute the env diff,
# then apply only the variables changed by devenv.
def --env __devenv_reload_apply [] {{
    let reload_file = "{reload_file}"
    if ($reload_file | path exists) {{
        let bash_output = (bash "{helper_path}" $reload_file | complete)
        if ($bash_output.exit_code == 0) {{
            # Parse changed exports and removals from the bash helper.
            for line in ($bash_output.stdout | lines) {{
                let trimmed = ($line | str trim)
                if ($trimmed | str starts-with "unset ") {{
                    hide-env -i ($trimmed | str substring 6..)
                }} else if ($trimmed | str starts-with "declare -x ") {{
                    let vardef = ($trimmed | str substring 11..)
                    let eq_pos = ($vardef | str index-of "=")
                    if $eq_pos >= 0 {{
                        let var_name = ($vardef | str substring ..<$eq_pos)
                        let raw_value = ($vardef | str substring ($eq_pos + 1)..)
                        # Strip exactly one pair of surrounding double quotes,
                        # then unescape bash declare -x output (\" -> " and \\ -> \)
                        let value = if ($raw_value | str starts-with '"') and ($raw_value | str ends-with '"') {{
                            $raw_value | str substring 1..(-2) | str replace --all '\\"' '"' | str replace --all '\\\\' '\\'
                        }} else {{
                            $raw_value
                        }}
                        # Skip shell internal variables and nushell-auto-managed vars
                        # (PWD/FILE_PWD/CURRENT_FILE are set automatically by nushell and
                        # reject manual assignment via load-env).
                        if $var_name not-in ["BASH" "BASHOPTS" "BASH_ARGC" "BASH_ARGV" "BASH_LINENO" "BASH_SOURCE" "BASH_VERSINFO" "BASH_VERSION" "SHELLOPTS" "SHLVL" "PWD" "OLDPWD" "FILE_PWD" "CURRENT_FILE" "_" "_DEVENV_PATH"] {{
                            # PATH is a list in nushell; split colon-separated values
                            if $var_name == "PATH" {{
                                $env.PATH = ($value | split row ":")
                            }} else {{
                                load-env {{($var_name): $value}}
                            }}
                        }}
                    }}
                }}
            }}
            # Update saved PATH as colon-separated string
            $env._DEVENV_PATH = ($env.PATH | str join ":")
        }}
    }}
}}

{reload_keybindings}

# Pre-prompt hook: apply pending reloads and restore devenv PATH.
# This mirrors bash's PROMPT_COMMAND which auto-applies reloads on every prompt.
# We call __devenv_reload_apply (a `def --env` command) so all env changes
# propagate. After that, restore PATH in case other tools modified it.
$env.config.hooks.pre_prompt = ($env.config.hooks.pre_prompt? | default [] | append {{||
    __devenv_reload_apply
    $env.PATH = ($env._DEVENV_PATH | split row ":")
}})
"#,
                reload_file = reload_file,
                helper_path = helper_path_str,
                reload_keybindings = reload_keybindings,
            )
        };

        // `history.path` exists since Nushell 0.112 and is read once the
        // config has loaded. Pointing it at a directory makes Nushell pick the
        // file name for the configured format (history.txt or
        // history.sqlite3). Older versions have no such setting, so leave
        // their history alone instead of failing on an unknown option.
        let project_history = if ctx.project_history {
            let dir = super::project_history_file(ctx.init_dir, self.name());
            std::fs::create_dir_all(&dir)?;
            let dir = dir
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!(
                r#"
# Keep this project's command history in its own file.
if "path" in ($env.config.history | columns) {{
    $env.config.history.path = "{dir}"
}}
"#
            )
        } else {
            String::new()
        };

        let config_nu_content = format!(
            r#"# devenv nushell config init

# Remember whether this shell was spawned by the devenv hook, then remove the
# exported marker immediately so it cannot leak into further descendants.
# The PWD hook itself is installed after the user's config.nu below, so their
# hook configuration cannot discard it.
let __devenv_enable_exit_on_cd_out = ("_DEVENV_HOOK_DIR" in $env)
if $__devenv_enable_exit_on_cd_out {{
    hide-env -i _DEVENV_HOOK_DIR
}}

def _devenv_shell_exit_on_cd_out [] {{
    if not ($env.PWD == $env.DEVENV_ROOT or ($env.PWD | str starts-with ($env.DEVENV_ROOT + "/"))) {{
        $env.PWD | save --force ($env.DEVENV_ROOT + "/.devenv/exit-dir")
        # `exit` throws ShellError::Exit, which nushell only handles at the REPL
        # top level; from inside a hook it reports "Exit doesn't catch
        # internally" and the shell survives. Signal ourselves instead so the
        # process really terminates and the parent hook can follow us.
        ^kill $nu.pid
    }}
}}

# Source user's config.nu for their customizations (aliases, keybindings, etc.)
{user_config_source}

# A hook-spawned shell must exit when the user leaves the project so its
# parent shell can follow. Install this after config.nu so the user's hook
# configuration cannot discard it.
if $__devenv_enable_exit_on_cd_out {{
    $env.config = ($env.config | upsert hooks.env_change.PWD (
        ($env.config | get -o hooks.env_change.PWD | default []) | append {{|| _devenv_shell_exit_on_cd_out }}
    ))
}}

# Restore devenv PATH after user config may have modified it.
# _DEVENV_PATH is a colon-separated string from bash; split into a list.
$env.PATH = ($env._DEVENV_PATH | split row ":")
{project_history}
# Prepend (devenv) to the prompt.
# Save the original prompt command before overriding, then wrap it.
if {prompt_prefix} {{
    let _devenv_original_prompt = (if "PROMPT_COMMAND" in $env {{ $env.PROMPT_COMMAND }} else {{ {{|| ""}} }})
    $env.PROMPT_COMMAND = {{|| "(devenv) " + (do $_devenv_original_prompt) }}
}}

# Hot-reload hook
{reload_code}
"#,
            user_config_source = user_config_source,
            prompt_prefix = ctx.prompt_prefix,
            project_history = project_history,
            reload_code = reload_code,
        );

        std::fs::write(nu_dir.join("env.nu"), env_nu_content)?;
        std::fs::write(nu_dir.join("config.nu"), config_nu_content)?;
        Ok(())
    }
}
