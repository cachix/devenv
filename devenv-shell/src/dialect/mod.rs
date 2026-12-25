//! Shell dialect abstraction for supporting different shell types (bash, zsh, fish, etc.).
//!
//! The [`ShellDialect`] trait encapsulates shell-specific behavior for interactive
//! shell sessions, including rcfile generation, environment diff tracking, reload
//! hooks, and launch arguments.

mod bash;
mod fish;
mod nushell;
mod zsh;

pub use bash::BashDialect;
pub use fish::FishDialect;
pub use nushell::NushellDialect;
pub use zsh::ZshDialect;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::keybindings::ShellKeybindings;

/// Shell-specific behavior for interactive sessions.
pub trait ShellDialect: Send + Sync {
    /// Shell name for display/logging (e.g., "bash", "zsh", "fish").
    fn name(&self) -> &str;

    /// Arguments to launch an interactive shell with a custom init script.
    /// Returns (prefix_args, suffix_args) that go around the rcfile path.
    /// e.g. bash: (["--noprofile", "--rcfile"], ["-i"])
    fn interactive_args(&self) -> InteractiveArgs;

    /// Generate the rcfile/init script content for an interactive shell.
    fn rcfile_content(&self, ctx: &RcfileContext) -> String;

    /// Generate environment diff helper functions (for hot-reload tracking).
    fn env_diff_helpers(&self) -> &str;

    /// Generate the hot-reload hook script (prompt hook).
    fn reload_hook(&self, reload_file: &Path, keybindings: &ShellKeybindings) -> String;

    /// Path to the user's shell rc file (e.g., ~/.bashrc, ~/.zshrc).
    fn user_rcfile(&self) -> Option<PathBuf>;

    /// Generate a shell-specific PS1/prompt prefix for "(devenv)".
    fn prompt_prefix(&self) -> &str;

    /// Format task exports as shell export statements.
    ///
    /// Keys are already sorted (BTreeMap), giving deterministic output (important for direnv diffing).
    fn format_task_exports(&self, exports: &BTreeMap<String, String>) -> String;

    /// Format task messages as shell print statements.
    fn format_task_messages(&self, messages: &[String]) -> String;

    /// Write supplementary init files (e.g., zsh's ZDOTDIR .zshrc).
    /// Default implementation is a no-op (bash doesn't need extra files).
    fn write_init_files(&self, ctx: &RcfileContext) -> std::io::Result<()> {
        let _ = ctx;
        Ok(())
    }
}

/// Arguments for launching an interactive shell with a custom init script.
pub struct InteractiveArgs {
    /// Args before the rcfile path (e.g., `["--noprofile", "--rcfile"]` for bash).
    pub prefix: Vec<String>,
    /// Args after the rcfile path (e.g., `["-i"]` for bash).
    pub suffix: Vec<String>,
}

/// Look up a dialect by name, defaulting to bash if no match.
pub fn create_dialect(shell_name: &str) -> Box<dyn ShellDialect> {
    match shell_name {
        "zsh" => Box::new(ZshDialect),
        "fish" => Box::new(FishDialect),
        "nu" => Box::new(NushellDialect),
        "bash" => Box::new(BashDialect),
        other => {
            tracing::warn!(
                shell = other,
                "unrecognized shell dialect, falling back to bash"
            );
            Box::new(BashDialect)
        }
    }
}

/// Return `$XDG_CONFIG_HOME`, falling back to `$HOME/.config`.
pub(crate) fn xdg_config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// Generate the bash subprocess script used during hot-reload.
///
/// This script reverses the previous env diff, sources the new devenv
/// environment, computes a new diff, and outputs `export -p` for the
/// calling shell to parse.
///
/// The calling shell (zsh/fish) captures this script's stdout via command
/// substitution and then `eval`s it. Sourcing the devenv environment runs the
/// `shellHook` (i.e. `enterShell`), which prints to stdout. That output must
/// not leak into the captured `export -p` stream, otherwise the caller would
/// `eval` arbitrary `enterShell` output and hit shell parse errors. We redirect
/// the `source` output to the user's terminal so it is still displayed on
/// reload (matching bash's behavior), falling back to discarding it when no
/// controlling terminal is available.
pub(crate) fn bash_reload_subprocess_script(env_diff_helpers: &str, reload_file: &str) -> String {
    bash_reload_subprocess_script_with_output(env_diff_helpers, reload_file, "", "export -p")
}

/// Nushell must only import variables touched by devenv. Importing the entire
/// bash environment turns structured Nushell variables (such as DIRS_LIST)
/// into strings when they pass through the bash subprocess.
pub(crate) fn nushell_reload_subprocess_script(
    env_diff_helpers: &str,
    reload_file: &str,
) -> String {
    bash_reload_subprocess_script_with_output(
        env_diff_helpers,
        reload_file,
        r#"declare -A _devenv_reload_names=()
__devenv_collect_reload_names() {
    local line name
    while IFS= read -r line; do
        case "$line" in
            P:declare\ -x\ *)
                name="${line#P:declare -x }"
                name="${name%%=*}" ;;
            N:*) name="${line#N:}" ;;
            *) continue ;;
        esac
        [[ "$name" =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]] && _devenv_reload_names["$name"]=1
    done < <(__devenv_deserialize_diff "$1")
}
__devenv_collect_reload_names "$_DEVENV_DIFF""#,
        r#"__devenv_collect_reload_names "$_DEVENV_DIFF"
# The diff itself is needed to reverse this reload on the next one.
_devenv_reload_names[_DEVENV_DIFF]=1

while IFS= read -r _devenv_reload_line; do
    [[ "$_devenv_reload_line" == declare\ -x\ * ]] || continue
    _devenv_reload_name="${_devenv_reload_line#declare -x }"
    _devenv_reload_name="${_devenv_reload_name%%=*}"
    if [[ -n "${_devenv_reload_names[$_devenv_reload_name]+x}" ]]; then
        if [[ "$_devenv_reload_line" == *=* ]]; then
            printf '%s\n' "$_devenv_reload_line"
        else
            printf 'unset %s\n' "$_devenv_reload_name"
        fi
        unset "_devenv_reload_names[$_devenv_reload_name]"
    fi
done < <(export -p)

for _devenv_reload_name in "${!_devenv_reload_names[@]}"; do
    printf 'unset %s\n' "$_devenv_reload_name"
done"#,
    )
}

fn bash_reload_subprocess_script_with_output(
    env_diff_helpers: &str,
    reload_file: &str,
    before_reload: &str,
    output: &str,
) -> String {
    format!(
        r#"{env_diff_helpers}

{before_reload}

# Reverse previous diff
__devenv_apply_reverse_diff

# Capture env before sourcing new devenv
_before=$(mktemp)
__devenv_capture_env > "$_before"

# Send enterShell output to the terminal instead of the captured stdout.
# Probe by actually opening /dev/tty: it can exist with writable permission
# bits yet fail to open (ENXIO) when there is no controlling terminal.
if {{ : >/dev/tty; }} 2>/dev/null; then
    _devenv_reload_out=/dev/tty
else
    _devenv_reload_out=/dev/null
fi

# Source new devenv environment
source "{reload_file}" >"$_devenv_reload_out" 2>"$_devenv_reload_out"
rm -f "{reload_file}"
unset _devenv_reload_out

# Compute new diff
__devenv_compute_diff "$_before"
rm -f "$_before"

# Output environment data for the calling shell to apply
{output}"#,
        env_diff_helpers = env_diff_helpers,
        before_reload = before_reload,
        reload_file = reload_file,
        output = output,
    )
}

/// Context passed to [`ShellDialect::rcfile_content`] for generating the init script.
pub struct RcfileContext<'a> {
    /// Path to the devenv environment script to source.
    pub env_script_path: &'a Path,
    /// Environment diff helper functions.
    pub env_diff_helpers: &'a str,
    /// Reload hook script (empty if no reload).
    pub reload_hook: &'a str,
    /// Path to the target shell binary (e.g., /usr/bin/zsh). None for bash (no exec needed).
    pub target_shell_path: Option<&'a str>,
    /// Directory for writing shell init files (e.g., .devenv/).
    pub init_dir: &'a Path,
    pub shell_keybindings: &'a ShellKeybindings,
    /// Whether to add the devenv prompt prefix.
    pub prompt_prefix: bool,
    /// Whether to keep interactive command history in a per-project file
    /// under `init_dir` instead of the user's global history.
    pub project_history: bool,
}

/// Path of the per-project history file for `shell` (e.g. `.devenv/bash_history`).
/// For Nushell this is a directory that holds the history file.
///
/// Each shell gets its own file because their history formats differ.
pub fn project_history_file(init_dir: &Path, shell: &str) -> PathBuf {
    init_dir.join(format!("{shell}_history"))
}

/// Fish history session name for the project that owns `init_dir`.
///
/// Fish only accepts a session name in `fish_history` (letters, digits and
/// underscores) and keeps the file in its own data directory as
/// `<name>_history`, so derive a stable name from the project's init directory.
/// FNV-1a is used because, unlike `DefaultHasher`, its output never changes
/// between Rust releases, which would otherwise orphan the history.
pub fn fish_history_session(init_dir: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in init_dir.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("devenv_{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keybindings::{ShellAction, ShellKeyChord, ShellKeyCode};
    use std::process::Command;

    /// Regression test for https://github.com/cachix/devenv/issues/2919
    ///
    /// The non-bash reload path captures this subprocess's stdout and `eval`s it.
    /// Sourcing the devenv environment runs `enterShell` (via `eval "$shellHook"`),
    /// which prints to stdout. That output must not leak into the captured
    /// `export -p` stream, otherwise the caller `eval`s arbitrary `enterShell`
    /// output and hits a shell parse error (e.g. `(eval):6: parse error near '\n'`).
    #[test]
    fn reload_subprocess_does_not_leak_enter_shell_output() {
        // Simulate the activation script: `enterShell` prints to stdout and the
        // environment exports a variable that the reload must propagate.
        let reload_file =
            std::env::temp_dir().join(format!("devenv-reload-test-{}.sh", std::process::id()));
        std::fs::write(
            &reload_file,
            r#"echo "hello from devenv"
echo "GNU bash, version 5.3.9(1)-release (x86_64-pc-linux-gnu)"
echo ""
echo "License GPLv3+: GNU GPL version 3 or later <http://gnu.org/licenses/gpl.html>"
export DEVENV_RELOAD_TEST_VAR=reload_works
"#,
        )
        .expect("failed to write fake reload file");

        let script = bash_reload_subprocess_script(
            BashDialect.env_diff_helpers(),
            &reload_file.to_string_lossy(),
        );

        // Capture stdout exactly as the zsh/fish reload hook does (no tty here,
        // so `enterShell` output falls back to /dev/null).
        let output = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("failed to run reload subprocess script");
        let stdout = String::from_utf8_lossy(&output.stdout);

        // The exported variable must reach the captured `export -p` output.
        assert!(
            stdout.contains("DEVENV_RELOAD_TEST_VAR"),
            "reload output should propagate exported variables, got:\n{stdout}"
        );

        // `enterShell` stdout must NOT leak into the captured output, otherwise
        // the caller's `eval` would choke on it.
        assert!(
            !stdout.contains("hello from devenv"),
            "enterShell output leaked into captured reload stdout:\n{stdout}"
        );
        assert!(
            !stdout.contains("License GPLv3+"),
            "enterShell output leaked into captured reload stdout:\n{stdout}"
        );

        // The captured output must be evaluable without a parse error, which is
        // the actual symptom reported in the issue.
        let eval = Command::new("bash")
            .arg("-c")
            .arg(stdout.as_ref())
            .output()
            .expect("failed to eval captured reload output");
        assert!(
            eval.status.success(),
            "evaluating captured reload output failed: {}",
            String::from_utf8_lossy(&eval.stderr)
        );

        let _ = std::fs::remove_file(&reload_file);
    }

    #[test]
    fn nushell_reload_subprocess_only_emits_changed_variables() {
        let tmp = unique_tmp_dir("nu-reload-exports");
        let reload_file = tmp.join("reload.sh");
        std::fs::write(&reload_file, "export DEVENV_RELOAD_ADDED=added\n").unwrap();
        let initial_diff = Command::new("bash")
            .args([
                "-c",
                "printf 'N:DEVENV_RELOAD_REMOVED\\n' | gzip -c | base64 -w0",
            ])
            .output()
            .unwrap();
        assert!(initial_diff.status.success());
        let script = nushell_reload_subprocess_script(
            BashDialect.env_diff_helpers(),
            reload_file.to_str().unwrap(),
        );
        let output = Command::new("bash")
            .arg("-c")
            .arg(script)
            .env(
                "_DEVENV_DIFF",
                String::from_utf8(initial_diff.stdout).unwrap(),
            )
            .env("DEVENV_RELOAD_REMOVED", "old")
            .env("DIRS_LIST", "/tmp")
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("declare -x DEVENV_RELOAD_ADDED=\"added\""));
        assert!(stdout.contains("unset DEVENV_RELOAD_REMOVED"));
        assert!(stdout.contains("declare -x _DEVENV_DIFF="));
        assert!(!stdout.contains("DIRS_LIST"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// Regression tests for https://github.com/cachix/devenv/issues/2861
    ///
    /// A shell hook-spawned by `devenv shell` must `exit` when the user `cd`s
    /// outside `DEVENV_ROOT`, so the parent shell can follow. This must be
    /// handled directly in devenv's own generated init files (not just the
    /// user-loaded hook script), so it works regardless of whether the
    /// user's own rc file re-sources the hook for this non-login shell (a
    /// common fish idiom is to gate the whole rc behind `status is-login`,
    /// which a hook-spawned `fish -i` never satisfies).
    fn unique_tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devenv-{name}-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prompt_setting_preserves_user_prompts() {
        for shell in ["bash", "zsh", "fish", "nu"] {
            if Command::new(shell).arg("--version").output().is_err() {
                eprintln!("skipping prompt test: {shell} is unavailable");
                continue;
            }
            let tmp = unique_tmp_dir(&format!("{shell}-prompt"));
            let dialect = create_dialect(shell);
            let shell_keybindings = ShellKeybindings::default();
            std::fs::write(tmp.join(".bashrc"), "PS1='custom> '\n").unwrap();
            std::fs::write(tmp.join(".zshrc"), "PROMPT='custom> '\n").unwrap();

            for prompt_prefix in [true, false] {
                let ctx = RcfileContext {
                    env_script_path: Path::new("/dev/null"),
                    env_diff_helpers: dialect.env_diff_helpers(),
                    reload_hook: "",
                    target_shell_path: None,
                    init_dir: &tmp,
                    shell_keybindings: &shell_keybindings,
                    prompt_prefix,
                    project_history: false,
                };
                dialect.write_init_files(&ctx).unwrap();
                let script = match shell {
                    "bash" => format!("{}\nprintf '%s' \"$PS1\"", dialect.rcfile_content(&ctx)),
                    "zsh" => format!(
                        "source {:?}\nprintf '%s' \"$PROMPT\"",
                        tmp.join("zsh/.zshrc")
                    ),
                    "fish" => format!(
                        "set fish_function_path; functions -e fish_prompt; source {:?}; fish_prompt",
                        tmp.join("devenv.fish")
                    ),
                    "nu" => {
                        let path = tmp.join("nu/config.nu");
                        // Do not load the real user's config discovered during generation.
                        let config = std::fs::read_to_string(&path).unwrap();
                        let config = config
                            .lines()
                            .filter(|line| !line.starts_with("source "))
                            .collect::<Vec<_>>()
                            .join("\n");
                        std::fs::write(&path, config).unwrap();
                        format!(
                            "$env.PROMPT_COMMAND = {{|| 'custom> '}}; source {path:?}; print -n (do $env.PROMPT_COMMAND)"
                        )
                    }
                    _ => unreachable!(),
                };
                let mut command = Command::new(shell);
                match shell {
                    "bash" => {
                        command.args(["--noprofile", "--norc"]);
                    }
                    "zsh" => {
                        command.arg("-f");
                    }
                    "fish" => {
                        command.arg("--no-config");
                    }
                    "nu" => {
                        command.arg("--no-config-file");
                    }
                    _ => unreachable!(),
                }
                let output = command
                    .env("HOME", &tmp)
                    .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
                    .env_remove("_DEVENV_REAL_ZDOTDIR")
                    .env_remove("_DEVENV_HOOK_DIR")
                    .env_remove("GHOSTTY_RESOURCES_DIR")
                    .args(["-c", &script])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{shell}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let prefix = if prompt_prefix { "(devenv) " } else { "" };
                let user_prompt = if shell == "fish" { "> " } else { "custom> " };
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    format!("{prefix}{user_prompt}"),
                    "{shell}, prompt_prefix={prompt_prefix}"
                );
            }
            let _ = std::fs::remove_dir_all(tmp);
        }
    }

    #[test]
    fn disabled_fish_prompt_preserves_user_prompt_and_reload_hooks() {
        if Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        let tmp = unique_tmp_dir("fish-prompt-reload");
        let shell_keybindings = ShellKeybindings::default();
        let ctx = RcfileContext {
            env_script_path: Path::new("/dev/null"),
            env_diff_helpers: "",
            reload_hook: "function __devenv_reload_apply; echo -n RELOAD; end\nfunction __devenv_restore_path; echo -n PATH; end",
            target_shell_path: None,
            init_dir: &tmp,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: false,
            project_history: false,
        };
        FishDialect.write_init_files(&ctx).unwrap();
        let script = format!(
            "function fish_prompt; echo -n 'custom> '; end; source {:?}; fish_prompt",
            tmp.join("devenv.fish")
        );
        let output = Command::new("fish")
            .env_remove("_DEVENV_HOOK_DIR")
            .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
            .args(["--no-config", "-c", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "custom> RELOADPATH"
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn reload_hooks_preserve_defaults_and_apply_overrides() {
        let reload_file = Path::new("/tmp/devenv-reload");
        let defaults = ShellKeybindings::default();
        assert!(
            !BashDialect
                .reload_hook(reload_file, &defaults)
                .contains("bind -x")
        );
        assert!(
            FishDialect
                .reload_hook(reload_file, &defaults)
                .contains("bind (string unescape '\\x1b\\x12')")
        );
        assert!(
            ZshDialect
                .reload_hook(reload_file, &defaults)
                .contains("DEVENV_RELOAD_KEYBIND")
        );

        let mut custom = ShellKeybindings::default();
        custom.replace(
            ShellAction::Reload,
            vec![ShellKeyChord::new(
                ShellKeyCode::Function(12),
                false,
                false,
                false,
            )],
        );
        assert!(
            BashDialect
                .reload_hook(reload_file, &custom)
                .contains("bind -x '\"\\x1b\\x5b\\x32\\x34\\x7e\"")
        );
        assert!(
            FishDialect
                .reload_hook(reload_file, &custom)
                .contains("bind (string unescape '\\x1b\\x5b\\x32\\x34\\x7e')")
        );
        let zsh = ZshDialect.reload_hook(reload_file, &custom);
        assert!(zsh.contains("bindkey $'\\x1b\\x5b\\x32\\x34\\x7e'"));
        assert!(!zsh.contains("DEVENV_RELOAD_KEYBIND"));

        custom.replace(ShellAction::Reload, Vec::new());
        assert!(
            !BashDialect
                .reload_hook(reload_file, &custom)
                .contains("bind -x")
        );
        assert!(
            !FishDialect
                .reload_hook(reload_file, &custom)
                .contains("bind (")
        );
        assert!(
            !ZshDialect
                .reload_hook(reload_file, &custom)
                .contains("bindkey ")
        );
    }

    #[test]
    fn nushell_reload_hook_uses_configured_binding() {
        let tmp = unique_tmp_dir("nu-reload-keybinding");
        let mut shell_keybindings = ShellKeybindings::default();
        shell_keybindings.replace(
            ShellAction::Reload,
            vec![ShellKeyChord::new(
                ShellKeyCode::Function(12),
                false,
                false,
                false,
            )],
        );
        let ctx = RcfileContext {
            env_script_path: Path::new("/dev/null"),
            env_diff_helpers: "",
            reload_hook: "/tmp/devenv-reload",
            target_shell_path: None,
            init_dir: &tmp,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: true,
            project_history: false,
        };
        NushellDialect.write_init_files(&ctx).unwrap();
        let config = std::fs::read_to_string(tmp.join("nu/config.nu")).unwrap();
        assert!(config.contains("modifier: \"none\""));
        assert!(config.contains("keycode: \"f12\""));
        assert!(!config.contains("keycode: char_r"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Regression test for https://github.com/cachix/devenv/issues/3230.
    /// `std/dirs` exports DIRS_LIST as a string to bash, but keeps it as a list
    /// inside Nushell. A reload must leave that Nushell value intact.
    #[test]
    fn nushell_reload_preserves_structured_vars_and_removes_old_exports() {
        if Command::new("nu").arg("--version").output().is_err() {
            return;
        }

        let tmp = unique_tmp_dir("nu-reload-structured-env");
        let reload_file = tmp.join("reload.sh");
        std::fs::write(
            &reload_file,
            "export DEVENV_RELOAD_TEST_VAR=updated\nexport DEVENV_RELOAD_ADDED=added\n",
        )
        .unwrap();
        let initial_diff = Command::new("bash")
            .args([
                "-c",
                "printf 'N:DEVENV_RELOAD_TEST_VAR\\nN:DEVENV_RELOAD_REMOVED\\n' | gzip -c | base64 -w0",
            ])
            .output()
            .unwrap();
        assert!(initial_diff.status.success());

        let shell_keybindings = ShellKeybindings::default();
        let reload_file_str = reload_file.to_str().unwrap();
        let ctx = RcfileContext {
            env_script_path: Path::new("/dev/null"),
            env_diff_helpers: "",
            reload_hook: reload_file_str,
            target_shell_path: None,
            init_dir: &tmp,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: false,
            project_history: false,
        };
        NushellDialect.write_init_files(&ctx).unwrap();
        let config_nu = tmp.join("nu/config.nu");
        let config = std::fs::read_to_string(&config_nu).unwrap();
        // Avoid sourcing the developer's own Nushell configuration.
        let config = config
            .lines()
            .filter(|line| !line.starts_with("source "))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&config_nu, config).unwrap();

        let script = format!(
            "use std/dirs\nsource {config_nu:?}\n__devenv_reload_apply\nprint ($env.DIRS_LIST | describe)\nprint $env.DEVENV_RELOAD_TEST_VAR\nprint $env.DEVENV_RELOAD_ADDED\nprint ('DEVENV_RELOAD_REMOVED' in $env)\ndirs add /tmp\nprint ($env.DIRS_LIST | describe)\n"
        );
        let output = Command::new("nu")
            .arg("--no-config-file")
            .arg("-c")
            .arg(&script)
            .env(
                "_DEVENV_DIFF",
                String::from_utf8(initial_diff.stdout).unwrap(),
            )
            .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
            .env("DEVENV_RELOAD_TEST_VAR", "old")
            .env("DEVENV_RELOAD_REMOVED", "old")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Nushell reload failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .collect::<Vec<_>>(),
            ["list<string>", "updated", "added", "false", "list<string>"]
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn bash_rcfile_exits_on_cd_out_when_hook_spawned() {
        let tmp = unique_tmp_dir("bash-cdout");
        let root = tmp.join("project");
        std::fs::create_dir_all(root.join(".devenv")).unwrap();
        let empty_home = tmp.join("home");
        std::fs::create_dir_all(&empty_home).unwrap();
        // User prompt setup may replace PROMPT_COMMAND entirely. The devenv
        // cd-out handler must be installed after this bashrc is sourced.
        std::fs::write(
            empty_home.join(".bashrc"),
            "PROMPT_COMMAND='echo USER_PROMPT_COMMAND'\n",
        )
        .unwrap();

        let env_script = tmp.join("env.sh");
        std::fs::write(&env_script, format!("export DEVENV_ROOT={root:?}\n")).unwrap();

        let shell_keybindings = ShellKeybindings::default();
        let ctx = RcfileContext {
            env_script_path: &env_script,
            env_diff_helpers: BashDialect.env_diff_helpers(),
            reload_hook: "",
            target_shell_path: None,
            init_dir: &tmp,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: true,
            project_history: false,
        };
        let rcfile_path = tmp.join("rcfile.sh");
        std::fs::write(&rcfile_path, BashDialect.rcfile_content(&ctx)).unwrap();

        // PROMPT_COMMAND only runs before an interactive prompt, so evaluate
        // it explicitly under `bash -c`. This also verifies that sourcing the
        // user's bashrc above did not overwrite the devenv handler, and that
        // installing the handler did not discard the user's prompt command.
        let script = format!(
            "source {rcfile_path:?}\ncd \"$DEVENV_ROOT\"\neval \"$PROMPT_COMMAND\"\ncd /\neval \"$PROMPT_COMMAND\"\necho SHOULD_NOT_REACH\n"
        );
        let output = Command::new("bash")
            .env("HOME", &empty_home)
            .env("_DEVENV_HOOK_DIR", &root)
            .arg("-c")
            .arg(&script)
            .output()
            .expect("failed to run bash rcfile");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("USER_PROMPT_COMMAND"),
            "[bash] devenv discarded the user's PROMPT_COMMAND.\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !stdout.contains("SHOULD_NOT_REACH"),
            "[bash] hook-spawned rcfile did not exit on cd-out.\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        let exit_dir = std::fs::read_to_string(root.join(".devenv/exit-dir")).unwrap();
        assert_eq!(exit_dir, "/", "exit-dir should record cd target");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn zsh_rcfile_exits_on_cd_out_when_hook_spawned() {
        if Command::new("zsh").arg("--version").output().is_err() {
            return;
        }
        let tmp = unique_tmp_dir("zsh-cdout");
        let root = tmp.join("project");
        std::fs::create_dir_all(root.join(".devenv")).unwrap();
        let init_dir = tmp.join("init");
        std::fs::create_dir_all(&init_dir).unwrap();
        let empty_home = tmp.join("home");
        std::fs::create_dir_all(&empty_home).unwrap();
        // User prompt setup may replace the precmd hook array entirely. The
        // devenv cd-out handler must be installed after this zshrc is sourced
        // without discarding the user's hook.
        std::fs::write(
            empty_home.join(".zshrc"),
            "user_precmd() { echo USER_PRECMD; }\nprecmd_functions=(user_precmd)\n",
        )
        .unwrap();

        let shell_keybindings = ShellKeybindings::default();
        let ctx = RcfileContext {
            env_script_path: Path::new("/dev/null"),
            env_diff_helpers: "",
            reload_hook: "",
            target_shell_path: None,
            init_dir: &init_dir,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: true,
            project_history: false,
        };
        ZshDialect.write_init_files(&ctx).unwrap();
        let zsh_dir = init_dir.join("zsh");

        // `precmd` only runs before an interactive prompt, so invoke its
        // registered functions explicitly under `zsh -c`. This also verifies
        // that sourcing the user's zshrc above did not discard the handler,
        // and that installing the handler preserved the user's hook.
        let script = "cd \"$DEVENV_ROOT\"\nfor hook in \"${precmd_functions[@]}\"; do \"$hook\"; done\ncd /\nfor hook in \"${precmd_functions[@]}\"; do \"$hook\"; done\necho SHOULD_NOT_REACH\n";
        let output = Command::new("zsh")
            .env("HOME", &empty_home)
            .env("ZDOTDIR", &zsh_dir)
            .env("DEVENV_ROOT", &root)
            .env("_DEVENV_HOOK_DIR", &root)
            .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
            .arg("-i")
            .arg("-c")
            .arg(script)
            .output()
            .expect("failed to run zsh rcfile");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("USER_PRECMD"),
            "[zsh] devenv discarded the user's precmd hook.\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !stdout.contains("SHOULD_NOT_REACH"),
            "[zsh] hook-spawned rcfile did not exit on cd-out.\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        let exit_dir = std::fs::read_to_string(root.join(".devenv/exit-dir")).unwrap();
        assert_eq!(exit_dir, "/", "exit-dir should record cd target");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fish_rcfile_exits_on_cd_out_when_hook_spawned() {
        if Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        let tmp = unique_tmp_dir("fish-cdout");
        let root = tmp.join("project");
        std::fs::create_dir_all(root.join(".devenv")).unwrap();
        let init_dir = tmp.join("init");
        std::fs::create_dir_all(&init_dir).unwrap();

        let shell_keybindings = ShellKeybindings::default();
        let ctx = RcfileContext {
            env_script_path: Path::new("/dev/null"),
            env_diff_helpers: "",
            reload_hook: "",
            target_shell_path: None,
            init_dir: &init_dir,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: true,
            project_history: false,
        };
        FishDialect.write_init_files(&ctx).unwrap();
        let devenv_fish = init_dir.join("devenv.fish");

        for hook_loaded_first in [false, true] {
            // Fish runs config.fish before the -C init script. If config.fish
            // loads the hook, it consumes the exported marker first. Simulate
            // that ordering without loading user or vendor Fish configuration.
            let hook_setup = if hook_loaded_first {
                "set -g _devenv_hook_dir $_DEVENV_HOOK_DIR\nset -e _DEVENV_HOOK_DIR\n"
            } else {
                ""
            };
            let script =
                format!("{hook_setup}source {devenv_fish:?}\ncd /\necho SHOULD_NOT_REACH\n");
            let output = Command::new("fish")
                .arg("--no-config")
                .env("DEVENV_ROOT", &root)
                .env("_DEVENV_HOOK_DIR", &root)
                .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
                .arg("-c")
                .arg(&script)
                .output()
                .expect("failed to run fish rcfile");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                !stdout.contains("SHOULD_NOT_REACH"),
                "[fish] hook-spawned rcfile did not exit on cd-out (hook_loaded_first={hook_loaded_first}).\nstdout: {stdout}\nstderr: {}",
                String::from_utf8_lossy(&output.stderr),
            );
            let exit_dir_file = root.join(".devenv/exit-dir");
            let exit_dir = std::fs::read_to_string(&exit_dir_file).unwrap();
            assert_eq!(exit_dir, "/", "exit-dir should record cd target");
            std::fs::remove_file(exit_dir_file).unwrap();
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn nu_rcfile_exits_on_cd_out_when_hook_spawned() {
        if Command::new("nu").arg("--version").output().is_err() {
            return;
        }
        let tmp = unique_tmp_dir("nu-cdout");
        let root = tmp.join("project");
        std::fs::create_dir_all(root.join(".devenv")).unwrap();
        let init_dir = tmp.join("init");
        std::fs::create_dir_all(&init_dir).unwrap();

        let shell_keybindings = ShellKeybindings::default();
        let ctx = RcfileContext {
            env_script_path: Path::new("/dev/null"),
            env_diff_helpers: "",
            reload_hook: "",
            target_shell_path: None,
            init_dir: &init_dir,
            shell_keybindings: &shell_keybindings,
            prompt_prefix: true,
            project_history: false,
        };
        NushellDialect.write_init_files(&ctx).unwrap();
        let config_nu = init_dir.join("nu").join("config.nu");

        // Simulate a user config.nu replacing the PWD hook list with its own
        // callback. Do this in the generated file so the test does not depend
        // on process-global HOME/XDG_CONFIG_HOME state while files are
        // generated in parallel.
        let config = std::fs::read_to_string(&config_nu).unwrap();
        let user_config_marker =
            "# Source user's config.nu for their customizations (aliases, keybindings, etc.)\n";
        let marker_end = config.find(user_config_marker).unwrap() + user_config_marker.len();
        let source_line_end = marker_end + config[marker_end..].find('\n').unwrap() + 1;
        let mut config_with_user_hooks = String::with_capacity(config.len());
        config_with_user_hooks.push_str(&config[..marker_end]);
        config_with_user_hooks
            .push_str("$env.config.hooks.env_change.PWD = [{|| print USER_PWD_HOOK }]\n");
        config_with_user_hooks.push_str(&config[source_line_end..]);
        std::fs::write(&config_nu, config_with_user_hooks).unwrap();

        // PWD hooks only fire in truly interactive sessions, so invoke the
        // registered callback explicitly under `nu -c`. This verifies that
        // sourcing the user's config above did not discard the handler, and
        // that installing the handler preserved the user's callback.
        let script = format!(
            "source {config_nu:?}\ncd $env.DEVENV_ROOT\nfor hook in $env.config.hooks.env_change.PWD {{ do $hook }}\ncd /\nfor hook in $env.config.hooks.env_change.PWD {{ do $hook }}\nprint SHOULD_NOT_REACH\n"
        );
        let output = Command::new("nu")
            .env("DEVENV_ROOT", &root)
            .env("_DEVENV_HOOK_DIR", &root)
            .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
            .arg("-c")
            .arg(&script)
            .output()
            .expect("failed to run nu rcfile");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("USER_PWD_HOOK"),
            "[nu] devenv discarded the user's PWD hook.\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !stdout.contains("SHOULD_NOT_REACH"),
            "[nu] hook-spawned rcfile did not exit on cd-out.\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        // Not reaching the end of the script is necessary but not sufficient: a
        // bare `exit` from inside a hook throws `ShellError::Exit`, which only
        // the REPL top level handles. Under `nu -c` that unwinds the script and
        // exits 0, but a real interactive shell reports "Exit doesn't catch
        // internally" and stays alive (#3033). Only actually terminating the
        // process is faithful to what the parent hook waits for, so require
        // death by signal — which `exit` can never produce.
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            output.status.signal(),
            Some(15),
            "[nu] cd-out unwound the script instead of terminating the shell \
             process (status: {:?}).\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        let exit_dir = std::fs::read_to_string(root.join(".devenv/exit-dir")).unwrap();
        assert_eq!(exit_dir, "/", "exit-dir should record cd target");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Every Nushell shell in a project writes to
    /// `.devenv/nu/reload_helper.sh`. Since Nushell executes the file each
    /// time, the helper must not hardcode any individual shell's reload file
    /// path; otherwise, earlier shells start applying the latest shell's reload
    /// script. Also, this means old shells will error once new shells are
    /// exited.
    #[test]
    fn nushell_reload_helper_is_shared_between_shells() {
        if Command::new("nu").arg("--version").output().is_err() {
            return;
        }

        let tmp = unique_tmp_dir("nu-reload-shared-helper");
        let shell_keybindings = ShellKeybindings::default();

        let write_init = |reload_file: &Path| {
            let ctx = RcfileContext {
                env_script_path: Path::new("/dev/null"),
                env_diff_helpers: "",
                reload_hook: reload_file.to_str().unwrap(),
                target_shell_path: None,
                init_dir: &tmp,
                shell_keybindings: &shell_keybindings,
                prompt_prefix: false,
                project_history: false,
            };

            NushellDialect.write_init_files(&ctx).unwrap();

            std::fs::read_to_string(tmp.join("nu/config.nu"))
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with("source "))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Shell A starts and loads config.nu.
        let reload_a = tmp.join("reload-a.sh");
        let config_a = tmp.join("config-a.nu");
        std::fs::write(&config_a, write_init(&reload_a)).unwrap();

        // Shell B starts in the same directory
        let reload_b = tmp.join("reload-b.sh");
        write_init(&reload_b);

        // Shell A sees DEVENV_RELOAD_TEST_VAR=from_a
        std::fs::write(&reload_a, "export DEVENV_RELOAD_TEST_VAR=from_a\n").unwrap();

        let script = format!(
            r#"
            source {config_a:?}
            __devenv_reload_apply
            print $env.DEVENV_RELOAD_TEST_VAR
        "#
        );

        // If config reloaded, expect "from_a". Otherwise, var is unset and
        // we'll see "old".
        let output = Command::new("nu")
            .arg("--no-config-file")
            .arg("-c")
            .arg(&script)
            .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
            .env("DEVENV_RELOAD_TEST_VAR", "old")
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "Nushell reload failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "from_a");
        assert!(!reload_a.exists(), "shell A's reload file was not used");
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// Write an executable wrapper that runs `shell` with `args` prepended,
    /// so tests can skip system-wide startup files of the real shell.
    fn shell_wrapper(dir: &Path, shell: &str, args: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!("{shell}-wrapper"));
        std::fs::write(&path, format!("#!/bin/sh\nexec {shell} {args} \"$@\"\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Run an interactive shell through the generated rcfile, the way
    /// `devenv shell` launches it, feeding `input` on stdin.
    fn run_interactive_shell(
        dialect: &dyn ShellDialect,
        ctx: &RcfileContext,
        home: &Path,
        input: &str,
    ) -> std::process::Output {
        use std::io::Write;
        dialect.write_init_files(ctx).unwrap();
        let rcfile = ctx.init_dir.join("shell-rcfile.sh");
        std::fs::write(&rcfile, dialect.rcfile_content(ctx)).unwrap();
        let mut child = Command::new("bash")
            .args(["--noprofile", "--rcfile"])
            .arg(&rcfile)
            .arg("-i")
            .env("HOME", home)
            .env_remove("HISTFILE")
            .env_remove("ZDOTDIR")
            .env_remove("_DEVENV_REAL_ZDOTDIR")
            .env_remove("_DEVENV_HOOK_DIR")
            .env_remove("GHOSTTY_RESOURCES_DIR")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// With `project_history`, commands typed in an interactive bash or zsh
    /// session are saved to the project's own history file, even when the
    /// user's rc file names its own, and the next session in the project
    /// recalls them. Without it, the user's history file is used.
    #[test]
    fn project_history_keeps_commands_out_of_user_history() {
        const MARKER: &str = "devenv-project-history-marker";
        for shell in ["bash", "zsh"] {
            if Command::new(shell).arg("--version").output().is_err() {
                eprintln!("skipping project history test: {shell} is unavailable");
                continue;
            }
            for project_history in [true, false] {
                let tmp = unique_tmp_dir(&format!("{shell}-history-{project_history}"));
                let home = tmp.join("home");
                std::fs::create_dir_all(&home).unwrap();
                let user_history = home.join("user_history");
                std::fs::write(home.join(".bashrc"), format!("HISTFILE={user_history:?}\n"))
                    .unwrap();
                std::fs::write(
                    home.join(".zshrc"),
                    format!("HISTFILE={user_history:?}\nHISTSIZE=100\nSAVEHIST=100\n"),
                )
                .unwrap();
                // Skip system-wide zsh startup files, which may prompt (compinit).
                let target = (shell == "zsh").then(|| shell_wrapper(&tmp, shell, "-d"));
                let target = target.as_ref().map(|p| p.to_string_lossy().into_owned());
                let dialect = create_dialect(shell);
                let shell_keybindings = ShellKeybindings::default();
                let ctx = RcfileContext {
                    env_script_path: Path::new("/dev/null"),
                    env_diff_helpers: dialect.env_diff_helpers(),
                    reload_hook: "",
                    target_shell_path: target.as_deref(),
                    init_dir: &tmp,
                    shell_keybindings: &shell_keybindings,
                    prompt_prefix: false,
                    project_history,
                };
                let project_file = project_history_file(&tmp, shell);

                let output = run_interactive_shell(
                    dialect.as_ref(),
                    &ctx,
                    &home,
                    &format!("echo {MARKER}\nexit\n"),
                );
                assert!(
                    output.status.success(),
                    "{shell}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
                let (used, unused) = if project_history {
                    (&project_file, &user_history)
                } else {
                    (&user_history, &project_file)
                };
                assert!(
                    read(used).contains(MARKER),
                    "{shell}, project_history={project_history}: {used:?} lacks the command\nstderr: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    !read(unused).contains(MARKER),
                    "{shell}, project_history={project_history}: {unused:?} has the command"
                );

                if project_history {
                    let list = if shell == "zsh" { "fc -l 1" } else { "history" };
                    let output = run_interactive_shell(
                        dialect.as_ref(),
                        &ctx,
                        &home,
                        &format!("{list}\nexit\n"),
                    );
                    assert!(
                        String::from_utf8_lossy(&output.stdout).contains(MARKER),
                        "{shell}: second session does not recall the command\nstdout: {}\nstderr: {}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                let _ = std::fs::remove_dir_all(tmp);
            }
        }
    }

    /// Nushell has no way to run its REPL without a terminal, so check that
    /// the generated config points `history.path` at the project directory on
    /// versions that support it and leaves older versions alone.
    #[test]
    fn nushell_project_history_sets_history_path() {
        if Command::new("nu").arg("--version").output().is_err() {
            return;
        }
        for project_history in [true, false] {
            let tmp = unique_tmp_dir(&format!("nu-history-{project_history}"));
            let shell_keybindings = ShellKeybindings::default();
            let ctx = RcfileContext {
                env_script_path: Path::new("/dev/null"),
                env_diff_helpers: "",
                reload_hook: "",
                target_shell_path: None,
                init_dir: &tmp,
                shell_keybindings: &shell_keybindings,
                prompt_prefix: false,
                project_history,
            };
            NushellDialect.write_init_files(&ctx).unwrap();
            let path = tmp.join("nu/config.nu");
            // Do not load the real user's config discovered during generation.
            let config = std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .filter(|line| !line.starts_with("source "))
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&path, config).unwrap();
            let script = format!(
                r#"source {path:?}; if "path" in ($env.config.history | columns) {{ print -n $env.config.history.path }} else {{ print -n unsupported }}"#
            );
            let output = Command::new("nu")
                .args(["--no-config-file", "-c", &script])
                .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
                .env_remove("_DEVENV_HOOK_DIR")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            let history_dir = project_history_file(&tmp, "nu");
            if stdout != "unsupported" {
                if project_history {
                    assert_eq!(stdout, history_dir.to_string_lossy());
                    assert!(history_dir.is_dir());
                } else {
                    assert_eq!(stdout, "");
                }
            }
            let _ = std::fs::remove_dir_all(tmp);
        }
    }

    /// Fish does not save history for commands read from a pipe, so record a
    /// command with `history append` after loading the generated init file
    /// and check which history session file receives it.
    #[test]
    fn fish_project_history_uses_project_session() {
        const MARKER: &str = "echo devenv-project-history-marker";
        if Command::new("fish").arg("--version").output().is_err() {
            return;
        }
        for project_history in [true, false] {
            let tmp = unique_tmp_dir(&format!("fish-history-{project_history}"));
            let data_home = tmp.join("data");
            std::fs::create_dir_all(&data_home).unwrap();
            let shell_keybindings = ShellKeybindings::default();
            let ctx = RcfileContext {
                env_script_path: Path::new("/dev/null"),
                env_diff_helpers: "",
                reload_hook: "",
                target_shell_path: None,
                init_dir: &tmp,
                shell_keybindings: &shell_keybindings,
                prompt_prefix: false,
                project_history,
            };
            FishDialect.write_init_files(&ctx).unwrap();
            let script = format!(
                "source {:?}; history append -- '{MARKER}'; history save",
                tmp.join("devenv.fish")
            );
            let output = Command::new("fish")
                .args(["--no-config", "-c", &script])
                .env("XDG_DATA_HOME", &data_home)
                .env("_DEVENV_PATH", std::env::var("PATH").unwrap_or_default())
                .env_remove("_DEVENV_HOOK_DIR")
                // Non-interactive fish keeps no history unless a session is
                // named; use the default session of interactive shells.
                .env("fish_history", "fish")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let project_file =
                data_home.join(format!("fish/{}_history", fish_history_session(&tmp)));
            let user_file = data_home.join("fish/fish_history");
            let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
            let (used, unused) = if project_history {
                (&project_file, &user_file)
            } else {
                (&user_file, &project_file)
            };
            assert!(read(used).contains(MARKER), "{used:?} lacks the command");
            assert!(!read(unused).contains(MARKER), "{unused:?} has the command");

            let _ = std::fs::remove_dir_all(tmp);
        }
    }

    #[test]
    fn fish_history_session_is_a_stable_valid_name() {
        let name = fish_history_session(Path::new("/home/user/project/.devenv"));
        assert_eq!(
            name,
            fish_history_session(Path::new("/home/user/project/.devenv"))
        );
        assert_ne!(
            name,
            fish_history_session(Path::new("/home/user/other/.devenv"))
        );
        assert!(name.starts_with("devenv_"));
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }
}
